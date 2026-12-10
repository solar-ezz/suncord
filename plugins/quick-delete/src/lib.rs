use std::{
   cell::RefCell,
   collections::{
      HashMap,
      HashSet,
   },
};

use sunbird::plugin::{
   discord_write::{
      Write,
      WriteMethod,
      send,
   },
   entities::Message,
   host::{
      current_user,
      defer,
   },
   log::{
      Level,
      write,
   },
   types::Icon,
   ui::{
      Action,
      Choice,
      MessageAction,
      Mounted,
      UiError,
      add_message_action,
      add_message_click,
      keys_held,
      toast,
   },
};

#[derive(sunbird_sdk::Settings)]
struct Options {
   #[setting(
      key = "showSuccessToast",
      title = "Show success notification",
      description = "Show a notification after a message is deleted",
      default = false
   )]
   show_success_toast: bool,
   #[setting(
      key = "backspaceClick",
      title = "Backspace click to delete",
      description = "Hold Backspace and click your message to delete it (Desktop only)",
      default = true
   )]
   backspace_click:    bool,
   #[setting(
      key = "menuAction",
      title = "Show in message menu",
      description = "Add Quick Delete to the message menu",
      default = true
   )]
   menu_action:        bool,
}

const CLICK: u32 = 1;

thread_local! {
   static ACTION: RefCell<Option<Action>> = const { RefCell::new(None) };
   static CLICKS: RefCell<Option<Mounted>> = const { RefCell::new(None) };
   static IN_FLIGHT: RefCell<HashSet<u64>> = RefCell::new(HashSet::new());
   static CLICKED: RefCell<HashMap<u64, u64>> = RefCell::new(HashMap::new());
}

/// Only your own messages, since checking Manage Messages for others needs the
/// full permission overwrite walk.
fn own(message: &Message) -> bool {
   let me = current_user();
   me.is_some() && message.author().and_then(|author| author.id()) == me
}

async fn delete(channel: u64, id: u64) -> Result<(), String> {
   let request = Write {
      method: WriteMethod::Delete,
      path:   format!("/channels/{channel}/messages/{id}"),
      body:   None,
   };
   match send(request).await {
      Ok(response) if (200..300).contains(&response.status) => Ok(()),
      // Already gone, as when a click lands twice.
      Ok(response) if response.status == 404 => Ok(()),
      Ok(response) => Err(format!("Discord returned HTTP {}", response.status)),
      Err(err) => Err(format!("{err:?}")),
   }
}

struct QuickDelete;

#[sunbird_sdk::plugin(
   settings: Options,
   grants: [discord_write],
   description: "Adds a message action that deletes your message without asking to confirm",
   version: "1.1.0",
   author: "UX-ZERO, amaanq",
)]
impl Plugin for QuickDelete {
   async fn init() -> Result<(), String> {
      let action = add_message_action(0, &MessageAction {
         row:         Choice {
            label:  "Quick Delete".to_owned(),
            icon:   Some(Icon::Mana("Trash".to_owned())),
            danger: true,
         },
         priority:    0,
         conditional: true,
         children:    vec![],
      })
      .map_err(|err| err.name())?;
      ACTION.set(Some(action));
      // Phones have no single click to hook, so the action alone stays there.
      match add_message_click(CLICK) {
         Ok(clicks) => CLICKS.set(Some(clicks)),
         Err(UiError::NotOnThisPlatform) => {},
         Err(err) => {
            write(Level::Warn, &format!("quick-delete: no backspace click: {}", err.name()));
         },
      }
      Ok(())
   }

   fn message_clicked(_tag: u32, message: &Message) -> bool {
      if !Options::load().backspace_click
         || !keys_held().is_some_and(|keys| keys.backspace)
         || !own(message)
      {
         return false;
      }
      let (Some(channel), Some(id)) = (message.channel(), message.id()) else {
         return false;
      };
      CLICKED.with_borrow_mut(|clicked| clicked.insert(id, channel));
      defer(CLICK, id);
      true
   }

   async fn deferred(_tag: u32, id: u64) {
      let Some(channel) = CLICKED.with_borrow_mut(|clicked| clicked.remove(&id)) else {
         return;
      };
      remove(channel, id).await;
   }

   fn action_visible(_tag: u32, message: &Message) -> bool {
      Options::load().menu_action && own(message)
   }

   async fn message_action(_tag: u32, _child: Option<u32>, message: &Message) {
      let (Some(channel), Some(id)) = (message.channel(), message.id()) else {
         toast("Unable to identify message");
         return;
      };
      remove(channel, id).await;
   }
}

async fn remove(channel: u64, id: u64) {
   if !IN_FLIGHT.with_borrow_mut(|pending| pending.insert(id)) {
      return;
   }
   let result = delete(channel, id).await;
   IN_FLIGHT.with_borrow_mut(|pending| pending.remove(&id));
   match result {
      Ok(()) if Options::load().show_success_toast => toast("Message deleted"),
      Ok(()) => {},
      Err(reason) => {
         write(Level::Warn, &format!("quick-delete: {reason}"));
         toast(&format!("Delete failed: {reason}"));
      },
   }
}
