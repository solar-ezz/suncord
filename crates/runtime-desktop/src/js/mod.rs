//! The desktop share of the `phoenix` object: `phoenix.ui` and message
//! accessories, and `phoenix.native` for the console.

pub mod commands;
pub mod fonts;
pub mod native;
pub mod themes;
pub mod ui;

use std::{
   cell::RefCell,
   collections::HashMap,
};

use phoenix_ui_desktop::Shortcut;
use rquickjs::{
   Ctx,
   Function,
   JsLifetime,
};

use crate::{
   accessories,
   avatar_viewer,
   call_idle::{
      self,
      Timer,
   },
   composer,
   context_menu,
   counts::{
      self,
      Count,
   },
   double_click,
   emoji,
   forward,
   js::{
      commands::Registered,
      ui::{
         DesktopAccessory,
         DesktopAction,
         DesktopMember,
      },
   },
   members::Place,
   server_tooltip,
   shortcuts,
   sidebar,
   spotify::{
      self,
      Tweak,
   },
   sticker,
   toolbar,
};

/// What plugins registered with the desktop UI, kept in the runtime's userdata
/// next to the core's registry.
#[derive(Default)]
pub struct Desktop<'js> {
   /// `phoenix.ui.addMessageAccessory` callbacks.
   pub accessories:      RefCell<Vec<DesktopAccessory<'js>>>,
   /// `phoenix.ui.addMemberDecoration` callbacks.
   pub members:          RefCell<Vec<DesktopMember<'js>>>,
   /// `phoenix.ui.addMessageHeaderDecoration` callbacks.
   pub headers:          RefCell<Vec<DesktopMember<'js>>>,
   /// `phoenix.ui.addServerTooltip` callbacks.
   pub server_tooltips:  RefCell<Vec<DesktopMember<'js>>>,
   /// `phoenix.ui.addChannelDecoration` callbacks.
   pub channels:         RefCell<Vec<DesktopMember<'js>>>,
   /// `phoenix.ui.addMessageAction` callbacks.
   pub actions:          RefCell<Vec<DesktopAction<'js>>>,
   /// Active `phoenix.ui.openPage` button callbacks, keyed by button ID.
   pub page_buttons:     RefCell<HashMap<u64, (u64, String, Function<'js>)>>,
   /// `phoenix.ui.notify` `onPress` callbacks, keyed by banner ID.
   pub notices:          RefCell<HashMap<u64, (String, Function<'js>)>>,
   /// `phoenix.messages.onEmojiPick` handlers by id and plugin. Desktop has
   /// no picker presses to give them, only the unlock they turn on.
   pub emoji_pickers:    RefCell<Vec<(u64, String)>>,
   /// `phoenix.messages.onStickerPick` handlers by id and plugin.
   pub sticker_pickers:  RefCell<Vec<(u64, String, Function<'js>)>>,
   /// `phoenix.ui.onEvent("rowDoubleTap")` handlers by id and plugin.
   pub double_taps:      RefCell<Vec<(u64, String, Function<'js>)>>,
   /// `phoenix.ui.hide` holds by id and plugin.
   pub hides:            RefCell<Vec<(u64, String)>>,
   /// `phoenix.ui.collapseChannels` holds by id and plugin.
   pub collapses:        RefCell<Vec<(u64, String)>>,
   /// `phoenix.ui.stayAfterForward` holds by id and plugin.
   pub forward_stays:    RefCell<Vec<(u64, String)>>,
   /// `phoenix.spotify` holds by id, plugin and tweak.
   pub spotify:          RefCell<Vec<(u64, String, Tweak)>>,
   /// `phoenix.ui.addHeaderButton` handlers by id and plugin.
   pub header_buttons:   RefCell<Vec<(u64, String, Function<'js>)>>,
   /// `phoenix.ui.addComposerButton` presses by id and plugin.
   pub composer_buttons: RefCell<Vec<(u64, String, Function<'js>)>>,
   /// `phoenix.ui.addServerListButton` presses by id and plugin.
   pub rail_buttons:     RefCell<Vec<(u64, String, Function<'js>)>>,
   /// `phoenix.ui.addShortcut` handlers by id and plugin.
   pub shortcuts:        RefCell<Vec<(u64, String, Shortcut, Function<'js>)>>,
   /// `phoenix.ui.hideCount` holds by id and plugin.
   pub hidden_counts:    RefCell<Vec<(u64, String, Count)>>,
   /// `phoenix.ui.disableCallIdle` holds by id and plugin.
   pub idle_off:         RefCell<Vec<(u64, String, Timer)>>,
   /// `phoenix.ui.addUserPanel` panels by id and plugin.
   pub user_panels:      RefCell<Vec<(u64, String)>>,
   /// The presses of those panels' buttons.
   pub user_panel_buttons: RefCell<Vec<ui::UserPanelPress<'js>>>,
   /// `phoenix.ui.unlockAvatarViewer` holds by id and plugin.
   pub avatar_unlocks:   RefCell<Vec<(u64, String)>>,
   /// `phoenix.commands.register` commands by lowercase name.
   pub commands:         RefCell<HashMap<String, Registered<'js>>>,
}

impl<'js> Desktop<'js> {
   /// The decorations `place` draws.
   pub const fn decorations(&self, place: Place) -> &RefCell<Vec<DesktopMember<'js>>> {
      match place {
         Place::Members => &self.members,
         Place::Headers => &self.headers,
         Place::Channels => &self.channels,
      }
   }
}

// SAFETY: every field is bound to 'js, and Changed swaps exactly that lifetime.
unsafe impl<'js> JsLifetime<'js> for Desktop<'js> {
   type Changed<'to> = Desktop<'to>;
}

/// Drops the server tooltip lines `name` added, and repaints the tooltip on
/// screen without them.
fn unload_server_tooltips(registry: &Desktop<'_>, name: &str) {
   let mut tooltips = registry.server_tooltips.borrow_mut();
   let before = tooltips.len();
   tooltips.retain(|entry| entry.plugin != name);
   if tooltips.len() != before {
      server_tooltip::set_active_count(tooltips.len());
      server_tooltip::clear_cache();
   }
}

/// Drops the accessories, member decorations, server tooltip lines, context
/// menu actions, open page callbacks, banners, emoji pick handlers, hidden
/// counts, call idle holds, avatar viewer unlocks, sidebar collapses, forward
/// stays, header, composer and server list buttons and shortcuts `name`
/// registered and redraws Discord without them.
#[expect(clippy::too_many_lines, reason = "one cleanup per kind of registration")]
pub fn unload(ctx: &Ctx<'_>, name: &str) {
   let Some(registry) = ctx.userdata::<Desktop<'_>>() else {
      return;
   };
   let mut list = registry.accessories.borrow_mut();
   let before = list.len();
   list.retain(|entry| entry.plugin != name);
   if list.len() != before {
      accessories::set_active_count(list.len());
      accessories::clear_cache();
      accessories::invalidate_discord_windows();
   }
   drop(list);

   unload_server_tooltips(&registry, name);

   for place in [Place::Members, Place::Headers, Place::Channels] {
      let mut decorations = registry.decorations(place).borrow_mut();
      let before = decorations.len();
      decorations.retain(|entry| entry.plugin != name);
      if decorations.len() != before {
         place.decorations().set_active_count(decorations.len());
         place.decorations().clear_cache();
         accessories::invalidate_discord_windows();
      }
   }

   let mut actions = registry.actions.borrow_mut();
   let before_actions = actions.len();
   actions.retain(|entry| entry.plugin != name);
   if actions.len() != before_actions {
      let meta = actions.iter().map(DesktopAction::meta).collect();
      context_menu::sync_actions(meta);
   }
   drop(actions);

   registry
      .page_buttons
      .borrow_mut()
      .retain(|_, (_, plugin, _)| plugin != name);
   registry
      .notices
      .borrow_mut()
      .retain(|_, (plugin, _)| plugin != name);
   crate::notices::remove_plugin(name);

   let mut pickers = registry.emoji_pickers.borrow_mut();
   pickers.retain(|(_, plugin)| plugin != name);
   emoji::unlock(!pickers.is_empty());
   drop(pickers);

   registry.sticker_pickers.borrow_mut().retain(|(_, plugin, _)| plugin != name);
   sticker::set_active(!registry.sticker_pickers.borrow().is_empty());

   let mut taps = registry.double_taps.borrow_mut();
   taps.retain(|(_, plugin, _)| plugin != name);
   double_click::set_active(!taps.is_empty());
   drop(taps);

   registry.hides.borrow_mut().retain(|(_, plugin)| {
      let held = plugin == name;
      if held {
         composer::hide_gift(false);
      }
      !held
   });

   registry.collapses.borrow_mut().retain(|(_, plugin)| {
      let held = plugin == name;
      if held {
         sidebar::collapse(false);
      }
      !held
   });

   registry.forward_stays.borrow_mut().retain(|(_, plugin)| {
      let held = plugin == name;
      if held {
         forward::release();
      }
      !held
   });

   registry.spotify.borrow_mut().retain(|&(_, ref plugin, tweak)| {
      let held = plugin == name;
      if held {
         spotify::release(tweak);
      }
      !held
   });

   registry
      .header_buttons
      .borrow_mut()
      .retain(|(id, plugin, _)| {
         let held = plugin == name;
         if held {
            toolbar::remove(*id);
         }
         !held
      });

   ui::unload_composer_buttons(&registry, name);
   ui::unload_rail_buttons(&registry, name);

   registry
      .shortcuts
      .borrow_mut()
      .retain(|(_, plugin, shortcut, _)| {
         let held = plugin == name;
         if held {
            shortcuts::release(*shortcut);
         }
         !held
      });

   let mut hidden = registry.hidden_counts.borrow_mut();
   hidden.retain(|(_, plugin, _)| plugin != name);
   counts::hide(hidden.iter().map(|&(.., count)| count));

   let mut off = registry.idle_off.borrow_mut();
   off.retain(|(_, plugin, _)| plugin != name);
   call_idle::turn_off(off.iter().map(|&(.., timer)| timer));

   ui::unload_user_panels(&registry, name);

   let mut unlocks = registry.avatar_unlocks.borrow_mut();
   unlocks.retain(|(_, plugin)| plugin != name);
   avatar_viewer::unlock(!unlocks.is_empty());

   commands::unload(&registry, name);
   fonts::unload(name);
   themes::unload(name);
}
