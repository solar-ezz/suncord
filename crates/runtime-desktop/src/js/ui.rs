//! Desktop `phoenix.ui` bindings backed by [`phoenix_ui_desktop`] and native
//! GPUI message accessories ([`crate::accessories`]).
//!
//! Native clipboard, toasts, notifications, and `addMessageAccessory` run live
//! on Desktop Phoenix. Remaining mobile-only UI-op slot hooks return harmless
//! no-op removers so cross-platform plugins load cleanly without throwing.

use std::{
   cell::RefCell,
   collections::HashMap,
   rc::Rc,
   sync::{
      Arc,
      atomic::{
         AtomicU64,
         Ordering,
      },
   },
   time::Duration,
};

use phoenix_runtime::{
   ChoiceSpec,
   IconSpec,
   MenuTarget,
   arguments::Input,
   discord::RequestAction,
   js::{
      Engine,
      Registry,
      background::{
         Settlement,
         in_background,
      },
      checked_icon,
      granted,
      restart_budget,
   },
   permissions::url_host,
   store::{
      self,
      Cell,
   },
};
use phoenix_runtime::ShortcutSpec as Shortcut;
use rquickjs::{
   Array,
   CatchResultExt,
   Ctx,
   Exception,
   Function,
   Object,
   Value,
   function::{
      Opt,
      This,
   },
};

use crate::{
   accessories::{
      self,
      RenderedAccessory,
      Side,
   },
   call_idle::Timer,
   composer,
   context_menu::{
      self,
      ActionMeta,
   },
   counts::Count,
   double_click,
   emoji,
   forward,
   holds::{
      self,
      Hold,
   },
   icons,
   js::{
      Desktop,
      commands::{
         self,
         Outcome,
      },
   },
   members::Place,
   modal::{
      self,
      ModalButton,
      ModalSection,
      PageModalSpec,
      Prompt,
   },
   notices::{
      self,
      Notice,
   },
   server_list,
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

#[derive(Clone)]
pub struct DesktopAccessory<'js> {
   pub id:       u64,
   pub plugin:   String,
   pub priority: i32,
   pub render:   Function<'js>,
}

/// A `phoenix.ui.addMemberDecoration` or `addMessageHeaderDecoration`
/// callback.
#[derive(Clone)]
pub struct DesktopMember<'js> {
   pub id:       u64,
   pub plugin:   String,
   pub priority: i32,
   pub render:   Function<'js>,
   /// Where a channel decoration draws in its row.
   pub side:     Side,
}

#[derive(Clone)]
pub struct DesktopAction<'js> {
   pub id:       u64,
   pub plugin:   String,
   pub label:    String,
   pub icon:     Option<String>,
   pub danger:   bool,
   pub priority: i32,
   pub visible:  Option<Function<'js>>,
   /// Asked as the row's submenu opens, for rows whose label depends on what
   /// the menu is on.
   pub relabel:  Option<Function<'js>>,
   pub on_press: Function<'js>,
   /// The action whose submenu this one sits in.
   pub parent:   Option<u64>,
   /// Which context menu the row is in.
   pub kind:     MenuTarget,
}

impl DesktopAction<'_> {
   pub fn meta(&self) -> ActionMeta {
      ActionMeta {
         id:          self.id,
         label:       self.label.clone(),
         icon:        self.icon.clone(),
         danger:      self.danger,
         priority:    self.priority,
         has_visible: self.visible.is_some(),
         parent:      self.parent,
         owner:       context_menu::Owner::Js,
         kind:        self.kind,
      }
   }
}

fn noop_handle<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<Function<'js>> {
   let remove = Function::new(ctx.clone(), || {})?;
   remove.set("update", Function::new(ctx.clone(), || {})?)?;
   remove.set("close", Function::new(ctx.clone(), || {})?)?;
   Ok(remove)
}

/// Whether a render's icon may draw the image at a `uri`, checked against its
/// plugin's permissions.
type MayLoad<'a> = &'a dyn Fn(&str) -> bool;

/// For results drawn where images are not, which keep only their SVGs.
const NO_IMAGES: MayLoad<'static> = &|_| false;

/// Whether an icon of `plugin` may draw the `http(s)` image at `uri`. GPUI
/// hands any other string to Discord's asset loader, so those keep the SVG.
fn web_image(ctx: &Ctx<'_>, plugin: &str, uri: &str) -> bool {
   let web = ["https://", "http://"].iter().any(|scheme| {
      uri.get(..scheme.len())
         .is_some_and(|start| start.eq_ignore_ascii_case(scheme))
   });
   web && phoenix_runtime::js::image_allowed(ctx, plugin, uri)
}

fn parse_rendered(
   value: &Value<'_>,
   priority: i32,
   may_load: MayLoad<'_>,
) -> Option<RenderedAccessory> {
   if value.is_null() || value.is_undefined() || value.as_bool() == Some(false) {
      return None;
   }
   if let Some(s) = value.as_string() {
      let text = s.to_string().ok()?;
      if text.is_empty() {
         return None;
      }
      return Some(RenderedAccessory {
         priority,
         text,
         color: None,
         tint: None,
         icons: Vec::new(),
         side: Side::Start,
         header: false,
      });
   }
   if let Some(obj) = value.as_object() {
      let text = obj
         .get::<_, Option<String>>("text")
         .ok()
         .flatten()
         .unwrap_or_default();
      let color = obj
         .get::<_, Option<f64>>("color")
         .ok()
         .flatten()
         .map(to_argb);
      let tint = obj
         .get::<_, Option<f64>>("tint")
         .ok()
         .flatten()
         .map(to_argb);
      let icons = parse_icons(obj, may_load);
      if text.is_empty() && tint.is_none() && icons.is_empty() {
         return None;
      }
      return Some(RenderedAccessory {
         priority,
         text,
         color,
         tint,
         icons,
         side: Side::Start,
         header: false,
      });
   }
   None
}

/// `icons: [{ svg | frames, frameMs, color, uri }]`, registered for drawing,
/// with each `uri` kept where `may_load` allows it. Empty where icons cannot
/// be drawn, which leaves the text.
fn parse_icons(obj: &Object<'_>, may_load: MayLoad<'_>) -> Vec<crate::gpui::Icon> {
   /// Frames an animated icon keeps, so one plugin cannot fill the icon store.
   const MAX_FRAMES: usize = 60;
   let Ok(Some(list)) = obj.get::<_, Option<Array<'_>>>("icons") else {
      return Vec::new();
   };
   list
      .iter::<Object<'_>>()
      .filter_map(Result::ok)
      .take(8)
      .filter_map(|icon| {
         let frames = match icon.get::<_, Option<Vec<String>>>("frames").ok().flatten() {
            Some(frames) => frames,
            None => vec![icon.get::<_, String>("svg").ok()?],
         };
         let frames = frames
            .iter()
            .take(MAX_FRAMES)
            .map(|svg| icons::register(svg))
            .collect::<Option<std::sync::Arc<[_]>>>()
            .filter(|frames| !frames.is_empty())?;
         let color = icon
            .get::<_, Option<f64>>("color")
            .ok()
            .flatten()
            .map(to_argb);
         #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "clamped to 16..=10000 ms first"
         )]
         let frame_ms = icon
            .get::<_, Option<f64>>("frameMs")
            .ok()
            .flatten()
            .map_or(100, |ms| ms.clamp(16.0, 10_000.0) as u32);
         let uri = icon
            .get::<_, Option<String>>("uri")
            .ok()
            .flatten()
            .filter(|uri| may_load(uri))
            .map(std::sync::Arc::from);
         #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "clamped to 0..=64 px first"
         )]
         let radius = icon
            .get::<_, Option<f64>>("radius")
            .ok()
            .flatten()
            .filter(|radius| radius.is_finite())
            .map_or(0, |radius| radius.clamp(0.0, 64.0) as u8);
         Some(crate::gpui::Icon {
            frames,
            frame_ms,
            color,
            uri,
            radius,
         })
      })
      .collect()
}

fn evaluate_accessories_in_ctx<'js>(
   ctx: &Ctx<'js>,
   message_id: u64,
   revision: u64,
) -> Vec<RenderedAccessory> {
   let Some(registry) = ctx.userdata::<Desktop<'js>>() else {
      return Vec::new();
   };
   let snapshot: Vec<DesktopAccessory<'js>> = registry.accessories.borrow().clone();
   drop(registry);
   if snapshot.is_empty() {
      return Vec::new();
   }

   let id_str = message_id.to_string();
   let Ok(arg) = Object::new(ctx.clone()) else {
      return Vec::new();
   };
   let _ = arg.set("messageId", id_str.as_str());
   let _ = arg.set("channelId", Value::new_null(ctx.clone()));
   let _ = arg.set("currentUserId", Value::new_null(ctx.clone()));
   if let Ok(reply) = Function::new(ctx.clone(), String::new) {
      let _ = arg.set("reply", reply);
   }

   let mut out = Vec::new();
   for acc in snapshot {
      match acc.render.call::<_, Value<'_>>((arg.clone(),)).catch(ctx) {
         Ok(val) if val.is_promise() => {
            if let Some(promise) = val.as_object()
               && let Ok(then) = promise.get::<_, Function<'_>>("then")
            {
               let mid = message_id;
               let prio = acc.priority;
               if let Ok(on_resolve) =
                  Function::new(ctx.clone(), move |ctx: Ctx<'js>, resolved: Value<'js>| {
                     if accessories::is_current(mid, revision)
                        && let Some(item) = parse_rendered(&resolved, prio, NO_IMAGES)
                     {
                        accessories::add_resolved(mid, item, revision, || {
                           evaluate_sync_only(&ctx, mid)
                        });
                     }
                  })
               {
                  let _ = then.call::<_, Value<'_>>((This(promise.clone()), on_resolve));
               }
            }
         },
         Ok(val) => {
            if let Some(rendered) = parse_rendered(&val, acc.priority, NO_IMAGES) {
               out.push(rendered);
            }
         },
         Err(err) => {
            log::error!("[{}] addMessageAccessory render: {err}", acc.plugin);
         },
      }
   }
   out
}

fn evaluate_sync_only<'js>(ctx: &Ctx<'js>, message_id: u64) -> Vec<RenderedAccessory> {
   let mut out = Vec::new();
   let Some(registry) = ctx.userdata::<Desktop<'js>>() else {
      return out;
   };
   let snapshot: Vec<DesktopAccessory<'js>> = registry.accessories.borrow().clone();
   drop(registry);

   let id_str = message_id.to_string();
   let Ok(arg) = Object::new(ctx.clone()) else {
      return out;
   };
   let _ = arg.set("messageId", id_str.as_str());
   let _ = arg.set("channelId", Value::new_null(ctx.clone()));
   let _ = arg.set("currentUserId", Value::new_null(ctx.clone()));

   for acc in snapshot {
      if let Ok(val) = acc.render.call::<_, Value<'_>>((arg.clone(),)).catch(ctx)
         && !val.is_promise()
         && let Some(rendered) = parse_rendered(&val, acc.priority, NO_IMAGES)
         && !out.contains(&rendered)
      {
         out.push(rendered);
      }
   }
   out
}

/// Evaluates every registered desktop `addMessageAccessory` for `message_id`.
pub fn render_accessories(
   engine: &Engine,
   message_id: u64,
   revision: u64,
) -> Vec<RenderedAccessory> {
   engine.with(|ctx| evaluate_accessories_in_ctx(&ctx, message_id, revision))
}

/// The plugin API name registering `place`'s decorations.
const fn api_name(place: Place) -> &'static str {
   match place {
      Place::Members => "addMemberDecoration",
      Place::Headers => "addMessageHeaderDecoration",
      Place::Channels => "addChannelDecoration",
   }
}

/// Calls every decoration registered for `place` with `user_id`.
fn evaluate_decorations_in_ctx<'js>(
   ctx: &Ctx<'js>,
   place: Place,
   user_id: u64,
) -> Vec<RenderedAccessory> {
   let Some(registry) = ctx.userdata::<Desktop<'js>>() else {
      return Vec::new();
   };
   let snapshot: Vec<DesktopMember<'js>> = registry.decorations(place).borrow().clone();
   drop(registry);
   let key = if place == Place::Channels { "channelId" } else { "userId" };

   let mut out = Vec::new();
   for decoration in &snapshot {
      // Each render gets its own object, so one changing it can't reach the next.
      let Ok(arg) = Object::new(ctx.clone()) else {
         return out;
      };
      let _ = arg.set(key, user_id.to_string());
      match decoration
         .render
         .call::<_, Value<'_>>((arg,))
         .catch(ctx)
      {
         Ok(val) => {
            // Member and message header rows draw only the SVG.
            let web: MayLoad<'_> = &|uri| web_image(ctx, &decoration.plugin, uri);
            let may_load = if place == Place::Channels { web } else { NO_IMAGES };
            out.extend(parse_rendered(&val, decoration.priority, may_load).map(|rendered| {
               RenderedAccessory {
                  side: decoration.side,
                  ..rendered
               }
            }));
         },
         Err(err) => log::error!("[{}] {} render: {err}", decoration.plugin, api_name(place)),
      }
   }
   out
}

/// Evaluates every decoration registered for `place` with `user_id`.
pub fn render_decorations(engine: &Engine, place: Place, user_id: u64) -> Vec<RenderedAccessory> {
   engine.with(|ctx| evaluate_decorations_in_ctx(&ctx, place, user_id))
}

/// Calls every `addServerTooltip` render with `guild_id`: each returns one
/// piece or a list of them, which make one row, rows by priority.
fn evaluate_server_tooltips_in_ctx(ctx: &Ctx<'_>, guild_id: u64) -> Vec<Vec<crate::gpui::Piece>> {
   let Some(registry) = ctx.userdata::<Desktop<'_>>() else {
      return Vec::new();
   };
   let snapshot = registry.server_tooltips.borrow().clone();
   drop(registry);

   let mut rows = Vec::new();
   for tooltip in &snapshot {
      // Each render gets its own, so one changing it never misleads the next.
      let Ok(arg) = Object::new(ctx.clone()) else {
         break;
      };
      let _ = arg.set("guildId", guild_id.to_string());
      let val = match tooltip.render.call::<_, Value<'_>>((arg,)).catch(ctx) {
         Ok(val) => val,
         Err(err) => {
            log::error!("[{}] addServerTooltip render: {err}", tooltip.plugin);
            continue;
         },
      };
      let may_load = &|uri: &str| web_image(ctx, &tooltip.plugin, uri);
      let pieces = val.as_array().map_or_else(
         || {
            parse_rendered(&val, tooltip.priority, may_load)
               .map(|item| item.piece())
               .into_iter()
               .collect::<Vec<_>>()
         },
         |list| {
            list
               .iter::<Value<'_>>()
               .filter_map(Result::ok)
               .filter_map(|item| parse_rendered(&item, tooltip.priority, may_load))
               .map(|item| item.piece())
               .collect::<Vec<_>>()
         },
      );
      if !pieces.is_empty() {
         rows.push((tooltip.priority, pieces));
      }
   }
   rows.sort_by_key(|&(priority, _)| priority);
   rows.into_iter().map(|(_, pieces)| pieces).collect()
}

/// What every `addServerTooltip` adds to `guild_id`'s tooltip.
pub fn render_server_tooltip(engine: &Engine, guild_id: u64) -> Vec<Vec<crate::gpui::Piece>> {
   engine.with(|ctx| evaluate_server_tooltips_in_ctx(&ctx, guild_id))
}

/// `addServerTooltip`: rows at the bottom of a server's tooltip.
fn add_server_tooltip<'js>(
   ctx: &Ctx<'js>,
   plugin: &str,
   options: &Object<'js>,
) -> rquickjs::Result<Function<'js>> {
   static NEXT_ID: AtomicU64 = AtomicU64::new(1);

   let render = options.get::<_, Function<'js>>("render")?;
   let priority = options.get::<_, Option<i32>>("priority")?.unwrap_or(0);
   let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
   let count = {
      let registry = ctx
         .userdata::<Desktop<'js>>()
         .ok_or_else(|| Exception::throw_internal(ctx, "no registry"))?;
      let mut list = registry.server_tooltips.borrow_mut();
      list.push(DesktopMember {
         id,
         plugin: plugin.to_owned(),
         priority,
         render,
         side: Side::Start,
      });
      list.len()
   };
   server_tooltip::set_active_count(count);
   server_tooltip::clear_cache();

   let remove = Function::new(ctx.clone(), move |ctx: Ctx<'js>| {
      if let Some(registry) = ctx.userdata::<Desktop<'js>>() {
         let mut list = registry.server_tooltips.borrow_mut();
         list.retain(|entry| entry.id != id);
         server_tooltip::set_active_count(list.len());
         server_tooltip::clear_cache();
      }
   })?;
   remove.set(
      "update",
      Function::new(ctx.clone(), move |ctx: Ctx<'js>, guild_id: Opt<Option<String>>| {
         if let Some(guild) = guild_id.0.flatten().and_then(|s| s.parse::<u64>().ok()) {
            let generation = server_tooltip::generation();
            let rows = evaluate_server_tooltips_in_ctx(&ctx, guild);
            server_tooltip::set_rendered(guild, rows, generation);
         } else {
            server_tooltip::clear_cache();
         }
      })?,
   )?;
   remove.set(
      "isLatest",
      Function::new(ctx.clone(), |guild_id: String| {
         guild_id.parse::<u64>().is_ok_and(server_tooltip::is_latest)
      })?,
   )?;
   Ok(remove)
}

/// `addMemberDecoration` and `addMessageHeaderDecoration`, which differ only
/// in where they draw.
fn add_decoration<'js>(
   ctx: &Ctx<'js>,
   place: Place,
   plugin: &str,
   options: &Object<'js>,
) -> rquickjs::Result<Function<'js>> {
   static NEXT_ID: AtomicU64 = AtomicU64::new(1);

   let render = options.get::<_, Function<'js>>("render")?;
   let priority = options.get::<_, Option<i32>>("priority")?.unwrap_or(0);
   let side = match options.get::<_, Option<String>>("side")?.as_deref() {
      None | Some("start") => Side::Start,
      Some("leading") if place == Place::Channels => Side::Leading,
      Some("end") if place == Place::Channels => Side::End,
      Some(other) => {
         return Err(Exception::throw_type(
            ctx,
            &format!(
               "{}: side {other:?} is not \"start\", \"leading\" or \"end\"",
               api_name(place)
            ),
         ));
      },
   };
   let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
   let decorations = place.decorations();
   let count = {
      let registry = ctx
         .userdata::<Desktop<'js>>()
         .ok_or_else(|| Exception::throw_internal(ctx, "no registry"))?;
      let mut list = registry.decorations(place).borrow_mut();
      list.push(DesktopMember {
         id,
         plugin: plugin.to_owned(),
         priority,
         render,
         side,
      });
      list.len()
   };
   decorations.set_active_count(count);
   decorations.clear_cache();
   place.redraw();

   let remove = Function::new(ctx.clone(), move |ctx: Ctx<'js>| {
      if let Some(registry) = ctx.userdata::<Desktop<'js>>() {
         let mut list = registry.decorations(place).borrow_mut();
         list.retain(|entry| entry.id != id);
         decorations.set_active_count(list.len());
         decorations.clear_cache();
         place.redraw();
      }
   })?;
   remove.set(
      "update",
      Function::new(ctx.clone(), move |ctx: Ctx<'js>, user_id: Opt<Option<String>>| {
         if let Some(uid) = user_id.0.flatten().and_then(|s| s.parse::<u64>().ok()) {
            let items = evaluate_decorations_in_ctx(&ctx, place, uid);
            decorations.set_rendered(uid, items);
         } else {
            decorations.clear_cache();
            place.redraw();
         }
      })?,
   )?;
   Ok(remove)
}

#[expect(
   clippy::cast_possible_truncation,
   clippy::cast_sign_loss,
   reason = "ARGB colors are 0..=0xFFFFFFFF, and `as` saturates the rest"
)]
const fn to_argb(color: f64) -> u32 {
   color as u32
}

fn add_message_accessory<'js>(
   ctx: &Ctx<'js>,
   plugin: &str,
   options: &Object<'js>,
) -> rquickjs::Result<Function<'js>> {
   static NEXT_ID: AtomicU64 = AtomicU64::new(1);

   let render = options.get::<_, Function<'js>>("render")?;
   let priority = options.get::<_, Option<i32>>("priority")?.unwrap_or(0);
   let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);

   let count = {
      let registry = ctx
         .userdata::<Desktop<'js>>()
         .ok_or_else(|| Exception::throw_internal(ctx, "no registry"))?;
      let mut list = registry.accessories.borrow_mut();
      list.push(DesktopAccessory {
         id,
         plugin: plugin.to_owned(),
         priority,
         render,
      });
      list.len()
   };
   accessories::set_active_count(count);
   accessories::clear_cache();

   let remove = Function::new(ctx.clone(), move |ctx: Ctx<'js>| {
      if let Some(registry) = ctx.userdata::<Desktop<'js>>() {
         let mut list = registry.accessories.borrow_mut();
         list.retain(|entry| entry.id != id);
         accessories::set_active_count(list.len());
         accessories::clear_cache();
         accessories::redraw();
      }
   })?;
   remove.set(
      "update",
      Function::new(ctx.clone(), |ctx: Ctx<'js>, message_id: Opt<Option<String>>| {
         if let Some(mid) = message_id.0.flatten().and_then(|s| s.parse::<u64>().ok()) {
            if let Some(revision) = accessories::begin_render(mid) {
               let items = evaluate_accessories_in_ctx(&ctx, mid, revision);
               accessories::set_rendered(mid, items, revision);
            }
         } else {
            accessories::clear_cache();
            accessories::redraw();
         }
      })?,
   )?;
   Ok(remove)
}

/// The author of `message_id` in Phoenix's message store.
pub fn cached_author(message_id: u64) -> Option<u64> {
   let json = cached_message_and_me(0, message_id).0?;
   let message = serde_json::from_str::<serde_json::Value>(&json).ok()?;
   message.get("author")?.get("id")?.as_str()?.parse().ok()
}

fn me_id_in(db: &std::path::Path) -> Option<String> {
   let raw = store::meta(db, "me").ok().flatten()?;
   serde_json::from_str::<serde_json::Value>(&raw)
      .ok()?
      .get("id")
      .and_then(serde_json::Value::as_str)
      .map(str::to_owned)
}

fn me_id() -> Option<String> {
   let state = phoenix_runtime::state()?;
   let db = store::database(&state.files_dir()).ok()?;
   me_id_in(&db)
}

fn cached_message_and_me(channel_id: u64, message_id: u64) -> (Option<String>, Option<String>) {
   let Some(state) = phoenix_runtime::state() else {
      return (None, None);
   };
   let Ok(db) = store::database(&state.files_dir()) else {
      return (None, None);
   };
   // Phoenix keys messages `<channel>:<message>`, each zero-padded to 20
   // digits.
   let rows = if channel_id != 0 {
      store::query(&db, "SELECT v FROM messages WHERE k = ?", &[format!(
         "{channel_id:020}:{message_id:020}"
      )])
   } else {
      store::query(&db, "SELECT v FROM messages WHERE k LIKE ? LIMIT 1", &[
         format!("%:{message_id:020}"),
      ])
   };
   let msg_json = rows
      .ok()
      .and_then(|rows| rows.first("v").and_then(Cell::text).map(str::to_owned));
   (msg_json, me_id_in(&db))
}

/// The channel and author of message `message_id`, and whether the current
/// user wrote it, from the last menu's message or Phoenix's message cache.
pub fn message_origin(message_id: u64) -> Option<(u64, u64, bool)> {
   #[derive(serde::Deserialize)]
   struct Author {
      id: String,
   }
   #[derive(serde::Deserialize)]
   struct Message {
      channel_id: String,
      author:     Author,
   }
   let (cached, me) = cached_message_and_me(0, message_id);
   let json = context_menu::menu_message(message_id)
      .or_else(|| crate::rows::json(message_id).map(|json| json.to_string()))
      .or(cached)?;
   let message: Message = serde_json::from_str(&json).ok()?;
   Some((
      message.channel_id.parse().ok()?,
      message.author.id.parse().ok()?,
      me.as_deref() == Some(message.author.id.as_str()),
   ))
}
fn build_message_context<'js>(
   ctx: &Ctx<'js>,
   message_id: u64,
   channel_id: u64,
   include_message: bool,
) -> rquickjs::Result<Object<'js>> {
   let arg = Object::new(ctx.clone())?;
   let id_str = message_id.to_string();
   arg.set("messageId", id_str.as_str())?;
   if channel_id != 0 {
      let ch_str = channel_id.to_string();
      arg.set("channelId", ch_str.as_str())?;
   } else {
      arg.set("channelId", Value::new_null(ctx.clone()))?;
   }
   let (msg_json, me_id) = if include_message {
      let memory = context_menu::menu_message(message_id)
         .or_else(|| crate::rows::json(message_id).map(|json| json.to_string()));
      let (cached, me) = cached_message_and_me(channel_id, message_id);
      (memory.or(cached), me)
   } else {
      (None, None)
   };
   if let Some(json) = msg_json
      && let Ok(parsed) = ctx.json_parse(json)
   {
      arg.set("message", parsed)?;
   } else {
      arg.set("message", Value::new_null(ctx.clone()))?;
   }
   if let Some(me) = me_id {
      arg.set("currentUserId", me.as_str())?;
   } else {
      arg.set("currentUserId", Value::new_null(ctx.clone()))?;
   }
   if let Ok(reply) = Function::new(ctx.clone(), String::new) {
      arg.set("reply", reply)?;
   }
   Ok(arg)
}

fn check_visible<'js>(
   ctx: &Ctx<'js>,
   action_id: u64,
   api: &str,
   arg: impl FnOnce(&Ctx<'js>) -> rquickjs::Result<Object<'js>>,
) -> bool {
   let Some((plugin, visible)) = ctx.userdata::<Desktop<'_>>().and_then(|registry| {
      let list = registry.actions.borrow();
      let entry = list.iter().find(|entry| entry.id == action_id)?;
      Some((entry.plugin.clone(), entry.visible.clone()?))
   }) else {
      return true;
   };
   let Ok(arg) = arg(ctx) else {
      return true;
   };
   match visible.call::<_, Value<'_>>((arg,)).catch(ctx) {
      // Nothing can wait on a promise while Discord draws the menu.
      Ok(val) if val.is_promise() => true,
      Ok(val) => val.as_bool().unwrap_or(true),
      Err(err) => {
         log::error!("[{plugin}] {api} visible: {err}");
         false
      },
   }
}

fn invoke_action<'js>(
   ctx: &Ctx<'js>,
   action_id: u64,
   api: &str,
   arg: impl FnOnce(&Ctx<'js>) -> rquickjs::Result<Object<'js>>,
) {
   let Some((plugin, on_press)) = ctx.userdata::<Desktop<'_>>().and_then(|registry| {
      let list = registry.actions.borrow();
      let entry = list.iter().find(|entry| entry.id == action_id)?;
      Some((entry.plugin.clone(), entry.on_press.clone()))
   }) else {
      return;
   };
   let Ok(arg) = arg(ctx) else {
      return;
   };
   if let Err(err) = on_press.call::<_, Value<'_>>((arg,)).catch(ctx) {
      log::error!("[{plugin}] {api} onPress: {err}");
   }
}

/// Evaluates an `addMessageAction`'s synchronous `visible(ctx)` predicate.
pub fn check_action_visible(
   engine: &Engine,
   action_id: u64,
   message_id: u64,
   channel_id: u64,
) -> bool {
   engine.with(|ctx| {
      check_visible(&ctx, action_id, "addMessageAction", |ctx| {
         build_message_context(ctx, message_id, channel_id, true)
      })
   })
}

/// Invokes a registered `addMessageAction`'s `onPress(ctx)` callback.
pub fn invoke_message_action(engine: &Engine, action_id: u64, message_id: u64, channel_id: u64) {
   engine.with(|ctx| {
      invoke_action(&ctx, action_id, "addMessageAction", |ctx| {
         build_message_context(ctx, message_id, channel_id, true)
      });
   });
}

/// The `ctx` a menu row's callbacks get: the id of the thing the menu is on,
/// under `id` and under the name its own kind carries, like `userId`.
fn build_menu_context<'js>(
   ctx: &Ctx<'js>,
   target: MenuTarget,
   id: u64,
) -> rquickjs::Result<Object<'js>> {
   let arg = Object::new(ctx.clone())?;
   let (kind, named) = match target {
      MenuTarget::User => ("user", "userId"),
      MenuTarget::Channel => ("channel", "channelId"),
      MenuTarget::Guild => ("guild", "guildId"),
      // Message rows are called with `build_message_context` instead.
      MenuTarget::Message => ("message", "messageId"),
   };
   arg.set("target", kind)?;
   arg.set("id", id.to_string())?;
   arg.set(named, id.to_string())?;
   match me_id() {
      Some(me) => arg.set("currentUserId", me.as_str())?,
      None => arg.set("currentUserId", Value::new_null(ctx.clone()))?,
   }
   Ok(arg)
}

/// Evaluates an `addMenuAction`'s synchronous `visible(ctx)` predicate.
pub fn check_menu_visible(engine: &Engine, action_id: u64, target: MenuTarget, id: u64) -> bool {
   engine.with(|ctx| {
      check_visible(&ctx, action_id, "addMenuAction", |ctx| {
         build_menu_context(ctx, target, id)
      })
   })
}

/// Invokes a registered `addMenuAction`'s `onPress(ctx)` callback.
pub fn invoke_menu_action(engine: &Engine, action_id: u64, target: MenuTarget, id: u64) {
   engine.with(|ctx| {
      invoke_action(&ctx, action_id, "addMenuAction", |ctx| {
         build_menu_context(ctx, target, id)
      });
   });
}

/// One row of a `relabel` answer: a label on its own, or `{ label, icon,
/// danger }`.
fn menu_row(ctx: &Ctx<'_>, plugin: &str, row: &Value<'_>) -> Option<ChoiceSpec> {
   if let Some(label) = row.as_string() {
      return Some(ChoiceSpec {
         label:  label.to_string().ok()?,
         icon:   None,
         danger: false,
      });
   }
   let row = row.as_object()?;
   Some(ChoiceSpec {
      label:  row.get::<_, String>("label").ok()?,
      icon:   checked_icon(ctx, plugin, row.get::<_, Option<String>>("icon").ok()?)
         .ok()?
         .map(IconSpec::Mana),
      danger: row.get::<_, Option<bool>>("danger").ok()?.unwrap_or(false),
   })
}

/// Asks an `addMenuAction`'s `relabel(ctx)` what its submenu rows should say
/// for the thing this menu is on. Nothing leaves the registered rows standing.
pub fn menu_children(
   engine: &Engine,
   action_id: u64,
   target: MenuTarget,
   id: u64,
) -> Option<Vec<ChoiceSpec>> {
   engine.with(|ctx| {
      let (plugin, relabel) = ctx.userdata::<Desktop<'_>>().and_then(|registry| {
         let list = registry.actions.borrow();
         let entry = list.iter().find(|entry| entry.id == action_id)?;
         Some((entry.plugin.clone(), entry.relabel.clone()?))
      })?;
      let arg = build_menu_context(&ctx, target, id).ok()?;
      match relabel.call::<_, Vec<Value<'_>>>((arg,)).catch(&ctx) {
         Ok(rows) => rows
            .iter()
            .map(|row| menu_row(&ctx, &plugin, row))
            .collect::<Option<Vec<_>>>(),
         Err(err) => {
            log::error!("[{plugin}] addMenuAction relabel: {err}");
            None
         },
      }
   })
}

static NEXT_ACTION: AtomicU64 = AtomicU64::new(1);

fn register_actions<'js>(
   ctx: &Ctx<'js>,
   parent: DesktopAction<'js>,
   children: Vec<DesktopAction<'js>>,
) -> rquickjs::Result<()> {
   let registry = ctx
      .userdata::<Desktop<'js>>()
      .ok_or_else(|| Exception::throw_internal(ctx, "no registry"))?;
   let mut list = registry.actions.borrow_mut();
   list.push(parent);
   list.extend(children);
   context_menu::sync_actions(list.iter().map(DesktopAction::meta).collect());
   Ok(())
}

fn remove_action(ctx: &Ctx<'_>, id: u64) {
   if let Some(registry) = ctx.userdata::<Desktop<'_>>() {
      let mut list = registry.actions.borrow_mut();
      list.retain(|entry| entry.id != id && entry.parent != Some(id));
      context_menu::sync_actions(list.iter().map(DesktopAction::meta).collect());
   }
}

fn add_action<'js>(
   ctx: &Ctx<'js>,
   plugin: &str,
   options: &Object<'js>,
   kind: MenuTarget,
   api: &str,
) -> rquickjs::Result<Function<'js>> {
   let label = options.get::<_, String>("label")?;
   let icon = checked_icon(ctx, plugin, options.get::<_, Option<String>>("icon")?)?;
   let danger = options.get::<_, Option<bool>>("danger")?.unwrap_or(false);
   let priority = options.get::<_, Option<i32>>("priority")?.unwrap_or(0);
   let visible = options.get::<_, Option<Function<'js>>>("visible")?;
   let relabel = if kind == MenuTarget::Message {
      None
   } else {
      options.get::<_, Option<Function<'js>>>("relabel")?
   };
   let children = options.get::<_, Option<Vec<Object<'js>>>>("children")?;
   let on_press = match (
      options.get::<_, Option<Function<'js>>>("onPress")?,
      &children,
   ) {
      (Some(on_press), _) => on_press,
      (None, Some(_)) => Function::new(ctx.clone(), || {})?,
      (None, None) => {
         return Err(Exception::throw_type(
            ctx,
            &format!("{api} needs onPress or children"),
         ));
      },
   };
   let id = NEXT_ACTION.fetch_add(1, Ordering::Relaxed);
   // Read every child before registering anything, so a bad one leaves no
   // half-built submenu behind.
   let children = children
      .into_iter()
      .flatten()
      .enumerate()
      .map(|(order, child)| {
         Ok(DesktopAction {
            id: NEXT_ACTION.fetch_add(1, Ordering::Relaxed),
            plugin: plugin.to_owned(),
            label: child.get("label")?,
            icon: checked_icon(ctx, plugin, child.get("icon")?)?,
            danger: child.get::<_, Option<bool>>("danger")?.unwrap_or(false),
            priority: i32::try_from(order).unwrap_or(i32::MAX),
            visible: None,
            relabel: None,
            on_press: child.get("onPress")?,
            parent: Some(id),
            kind,
         })
      })
      .collect::<rquickjs::Result<Vec<_>>>()?;
   register_actions(
      ctx,
      DesktopAction {
         id,
         plugin: plugin.to_owned(),
         label,
         icon,
         danger,
         priority,
         visible,
         relabel,
         on_press,
         parent: None,
         kind,
      },
      children,
   )?;
   let remove = Function::new(ctx.clone(), move |ctx: Ctx<'js>| remove_action(&ctx, id))?;
   remove.set("update", Function::new(ctx.clone(), || {})?)?;
   Ok(remove)
}

fn add_message_action<'js>(
   ctx: &Ctx<'js>,
   plugin: &str,
   options: &Object<'js>,
) -> rquickjs::Result<Function<'js>> {
   add_action(ctx, plugin, options, MenuTarget::Message, "addMessageAction")
}

/// Which menu a row asked for, as `target` names it.
fn menu_target(ctx: &Ctx<'_>, name: &str) -> rquickjs::Result<MenuTarget> {
   match name {
      "user" => Ok(MenuTarget::User),
      "channel" => Ok(MenuTarget::Channel),
      "guild" => Ok(MenuTarget::Guild),
      _ => Err(Exception::throw_type(
         ctx,
         "addMenuAction target must be user, channel or guild",
      )),
   }
}

/// `addMessageAction`'s shape for the menus about one thing, which name it
/// in `target` and hand their callbacks that thing's id.
fn add_menu_action<'js>(
   ctx: &Ctx<'js>,
   plugin: &str,
   options: &Object<'js>,
) -> rquickjs::Result<Function<'js>> {
   let kind = menu_target(ctx, &options.get::<_, String>("target")?)?;
   add_action(ctx, plugin, options, kind, "addMenuAction")
}

static NEXT_PAGE: AtomicU64 = AtomicU64::new(1);
static NEXT_BTN: AtomicU64 = AtomicU64::new(1);
static NEXT_TOGGLE: AtomicU64 = AtomicU64::new(1);
static NEXT_CHANGE: AtomicU64 = AtomicU64::new(1);

/// Callback registered by `phoenix.ui.openPage` for a button, switch, field
/// `onChange`, or close handler.
pub struct PageCallback<'js> {
   pub page_id:          u64,
   pub plugin:           String,
   pub handler:          Function<'js>,
   pub created_at_epoch: u64,
   pub retired_at_epoch: Option<u64>,
}

/// Retained slot assignments and anonymous field layout for an open JS page.
#[derive(Clone, Default)]
pub struct PageLayout {
   pub switch_slots:  HashMap<String, usize>,
   pub select_slots:  HashMap<String, usize>,
   /// Stable default-toggle tokens keyed by select control key; retained only
   /// while a select remains on the page without a plugin `onToggle`.
   pub select_tokens: HashMap<String, u64>,
   /// Ordered `(section_index, label)` of anonymous fields in the last spec.
   pub anon_shape:    Vec<(usize, String)>,
   /// Generated native field keys matching `anon_shape` 1:1.
   pub anon_keys:     Vec<String>,
   /// Next monotonic anonymous-field key counter for this page.
   pub anon_gen:      u64,
}

/// Live `phoenix.ui.openPage` handle tracked for unload and update checks.
pub struct OpenPage {
   pub page_id:    u64,
   pub modal_id:   u64,
   /// Shared slot holding `modal_id` for default custom-dropdown toggles.
   pub modal_slot: Arc<AtomicU64>,
   pub plugin:     String,
   pub layout:     PageLayout,
   /// Monotonically incremented on each committed `handle.update()` so an outer
   /// update rejects itself if a JS property getter committed another update.
   pub revision:   u64,
}

/// Keeps `modal`'s fast-path flag in sync with whether any superseded page
/// callbacks are waiting for post-frame pruning.
pub fn sync_superseded_flag(registry: &Desktop<'_>) {
   let any = registry
      .page_buttons
      .borrow()
      .values()
      .any(|cb| cb.retired_at_epoch.is_some())
      || registry
         .page_toggles
         .borrow()
         .values()
         .any(|cb| cb.retired_at_epoch.is_some())
      || registry
         .page_changes
         .borrow()
         .values()
         .any(|cb| cb.retired_at_epoch.is_some());
   modal::set_has_superseded_callbacks(any);
}

/// Drops superseded page callbacks from frames older than `rendered_epoch`
/// once the page worker has drained all presses accepted before that frame.
/// Returns `true` if the JS registry was visited and pruned.
pub fn prune_superseded_page_callbacks(rendered_epoch: u64) -> bool {
   let Some(engine) = phoenix_runtime::engine() else {
      return false;
   };
   engine.with(|ctx| {
      let Some(registry) = ctx.userdata::<Desktop<'_>>() else {
         return false;
      };
      registry.page_buttons.borrow_mut().retain(|_, cb| {
         cb.retired_at_epoch
            .is_none_or(|retired| retired >= rendered_epoch)
      });
      registry.page_toggles.borrow_mut().retain(|_, cb| {
         cb.retired_at_epoch
            .is_none_or(|retired| retired >= rendered_epoch)
      });
      registry.page_changes.borrow_mut().retain(|_, cb| {
         cb.retired_at_epoch
            .is_none_or(|retired| retired >= rendered_epoch)
      });
      sync_superseded_flag(&registry);
      true
   })
}

/// Runs a page button's callback, with the submitted text for an input.
fn invoke_page_button(button_id: u64, text: Option<String>) {
   let Some(engine) = phoenix_runtime::engine() else {
      return;
   };
   engine.with(|ctx| {
      let Some((plugin, on_press)) = ctx.userdata::<Desktop<'_>>().and_then(|registry| {
         let map = registry.page_buttons.borrow();
         let cb = map.get(&button_id)?;
         Some((cb.plugin.clone(), cb.handler.clone()))
      }) else {
         return;
      };
      if let Err(err) = on_press.call::<_, Value<'_>>((text,)).catch(&ctx) {
         log::error!("[{plugin}] openPage button onPress: {err}");
      }
   });
}

fn invoke_page_toggle(toggle_id: u64, checked: bool) {
   let Some(engine) = phoenix_runtime::engine() else {
      return;
   };
   engine.with(|ctx| {
      let Some((plugin, on_toggle)) = ctx.userdata::<Desktop<'_>>().and_then(|registry| {
         let map = registry.page_toggles.borrow();
         let cb = map.get(&toggle_id)?;
         Some((cb.plugin.clone(), cb.handler.clone()))
      }) else {
         return;
      };
      if let Err(err) = on_toggle.call::<_, Value<'_>>((checked,)).catch(&ctx) {
         log::error!("[{plugin}] openPage switch onToggle: {err}");
      }
   });
}

fn invoke_page_change(change_id: u64, text: String) {
   let Some(engine) = phoenix_runtime::engine() else {
      return;
   };
   engine.with(|ctx| {
      let Some((plugin, on_change)) = ctx.userdata::<Desktop<'_>>().and_then(|registry| {
         let map = registry.page_changes.borrow();
         let cb = map.get(&change_id)?;
         Some((cb.plugin.clone(), cb.handler.clone()))
      }) else {
         return;
      };
      if let Err(err) = on_change.call::<_, Value<'_>>((text,)).catch(&ctx) {
         log::error!("[{plugin}] openPage field onChange: {err}");
      }
   });
}

fn cleanup_page_callbacks(ctx: &Ctx<'_>, page_id: u64) {
   if let Some(registry) = ctx.userdata::<Desktop<'_>>() {
      registry
         .page_buttons
         .borrow_mut()
         .retain(|_, cb| cb.page_id != page_id);
      registry
         .page_toggles
         .borrow_mut()
         .retain(|_, cb| cb.page_id != page_id);
      registry
         .page_changes
         .borrow_mut()
         .retain(|_, cb| cb.page_id != page_id);
      sync_superseded_flag(&registry);
   }
}

/// Retires previously rendered callbacks for `page_id` until a newer frame has
/// painted and drained on the page worker, while immediately dropping callbacks
/// from intermediate updates that were never rendered.
fn retire_superseded_callbacks(ctx: &Ctx<'_>, page_id: u64, superseded_epoch: u64) {
   let Some(registry) = ctx.userdata::<Desktop<'_>>() else {
      return;
   };
   let retire_map = |map: &mut HashMap<u64, PageCallback<'_>>| {
      map.retain(|_, cb| {
         if cb.page_id != page_id || cb.retired_at_epoch.is_some() {
            return true;
         }
         if cb.created_at_epoch < superseded_epoch {
            cb.retired_at_epoch = Some(superseded_epoch);
            true
         } else {
            false
         }
      });
   };
   retire_map(&mut registry.page_buttons.borrow_mut());
   retire_map(&mut registry.page_toggles.borrow_mut());
   retire_map(&mut registry.page_changes.borrow_mut());
   sync_superseded_flag(&registry);
   drop(registry);
   modal::refresh_overlays();
}

fn invoke_page_close(page_id: u64) {
   let Some(engine) = phoenix_runtime::engine() else {
      return;
   };
   engine.with(|ctx| {
      cleanup_page_callbacks(&ctx, page_id);
      let close = ctx.userdata::<Desktop<'_>>().and_then(|registry| {
         registry
            .open_pages
            .borrow_mut()
            .retain(|page| page.page_id != page_id);
         registry.page_closes.borrow_mut().remove(&page_id)
      });
      if let Some(cb) = close
         && let Err(err) = cb.handler.call::<_, Value<'_>>(()).catch(&ctx)
      {
         log::error!("[{}] openPage onClose: {err}", cb.plugin);
      }
   });
}

struct ParsedPage<'js> {
   spec:    PageModalSpec,
   buttons: Vec<(u64, Function<'js>)>,
   toggles: Vec<(u64, Function<'js>)>,
   changes: Vec<(u64, Function<'js>)>,
   layout:  PageLayout,
}

/// Maps JS switch or select sections to bounded GPUI element slots (`0..N`)
/// so plugin-controlled IDs are never passed to the process-lifetime string
/// interner. Reserves retained controls' existing slots before assigning slots
/// to new controls so inserting a control ahead of an existing one never steals
/// its slot.
fn assign_control_slots(
   prev: &HashMap<String, usize>,
   keys: &[String],
) -> (Vec<usize>, HashMap<String, usize>) {
   let mut assigned = vec![None; keys.len()];
   let mut used = std::collections::HashSet::with_capacity(keys.len());
   let mut next = HashMap::with_capacity(keys.len());
   for (idx, key) in keys.iter().enumerate() {
      if let Some(&slot) = prev.get(key)
         && used.insert(slot)
      {
         assigned[idx] = Some(slot);
         next.insert(key.clone(), slot);
      }
   }
   let mut cursor = 0usize;
   for (idx, key) in keys.iter().enumerate() {
      if assigned[idx].is_some() {
         continue;
      }
      while used.contains(&cursor) {
         cursor += 1;
      }
      let slot = cursor;
      used.insert(slot);
      assigned[idx] = Some(slot);
      next.entry(key.clone()).or_insert(slot);
   }
   let slots = assigned
      .into_iter()
      .map(|slot| slot.unwrap_or(0))
      .collect();
   (slots, next)
}

/// Resolves native field keys for anonymous fields in a page spec. Reuses the
/// previous keys only when the ordered `(section_index, label)` shape is
/// unchanged; otherwise mints fresh monotonic keys so a newly inserted or
/// reordered anonymous field never inherits another field's draft.
fn resolve_anon_field_keys(
   page_id: u64,
   prev: &PageLayout,
   next_shape: &[(usize, String)],
) -> (Vec<String>, u64) {
   if !next_shape.is_empty()
      && next_shape == prev.anon_shape.as_slice()
      && prev.anon_keys.len() == next_shape.len()
   {
      return (prev.anon_keys.clone(), prev.anon_gen);
   }
   let mut generation = prev.anon_gen;
   let keys = (0..next_shape.len())
      .map(|_| {
         let key = format!("sunbird-js-{page_id}-anon-{generation}");
         generation = generation.wrapping_add(1);
         key
      })
      .collect();
   (keys, generation)
}

fn parse_modal_buttons<'js>(
   arr: &Array<'js>,
   buttons_out: &mut Vec<(u64, Function<'js>)>,
) -> rquickjs::Result<Vec<ModalButton>> {
   let mut buttons = Vec::new();
   for item in arr.iter::<Object<'js>>() {
      let btn = item?;
      let label = btn.get::<_, String>("label")?;
      let danger = btn.get::<_, Option<bool>>("danger")?.unwrap_or(false);
      let primary = btn.get::<_, Option<bool>>("primary")?.unwrap_or(false);
      let disabled = btn.get::<_, Option<bool>>("disabled")?.unwrap_or(false);
      let on_press = btn.get::<_, Option<Function<'js>>>("onPress")?;
      let disabled = disabled || on_press.is_none();
      let btn_id = NEXT_BTN.fetch_add(1, Ordering::Relaxed);
      if !disabled
         && let Some(func) = on_press
      {
         buttons_out.push((btn_id, func));
      }
      buttons.push(ModalButton {
         label,
         danger,
         primary,
         disabled,
         on_press: Arc::new(move || {
            if !disabled {
               invoke_page_button(btn_id, None);
            }
         }),
      });
   }
   Ok(buttons)
}

#[expect(
   clippy::too_many_lines,
   reason = "one arm per native GPUI modal section type"
)]
fn parse_page_spec<'js>(
   ctx: &Ctx<'js>,
   page_id: u64,
   modal_slot: &Arc<AtomicU64>,
   prev: &PageLayout,
   options: &Object<'js>,
) -> rquickjs::Result<ParsedPage<'js>> {
   let title = options
      .get::<_, Option<String>>("title")?
      .unwrap_or_else(|| "Sunbird".to_owned());
   let sections_js = options.get::<_, Option<Array<'js>>>("sections")?;

   let mut sections = Vec::new();
   let mut new_buttons = Vec::new();
   let mut new_toggles = Vec::new();
   let mut new_changes = Vec::new();
   let mut seen_field_ids = std::collections::HashSet::new();
   let mut seen_select_ids = std::collections::HashSet::new();
   let mut pending_switches: Vec<(usize, String)> = Vec::new();
   let mut pending_selects: Vec<(usize, String)> = Vec::new();
   let mut next_select_tokens: HashMap<String, u64> = HashMap::new();
   let mut pending_anon_fields: Vec<(usize, usize, String)> = Vec::new();
   if let Some(arr) = sections_js {
      for (sec_idx, entry) in arr.iter::<Object<'js>>().enumerate() {
         let sec = entry?;
         let kind = sec.get::<_, Option<String>>("type")?.unwrap_or_default();
         let sec_title = sec.get::<_, Option<String>>("title")?;
         match kind.as_str() {
            "buttons" => {
               let buttons = match sec.get::<_, Option<Array<'js>>>("buttons")? {
                  Some(btns) => parse_modal_buttons(&btns, &mut new_buttons)?,
                  None => Vec::new(),
               };
               sections.push(ModalSection::Buttons {
                  title: sec_title,
                  buttons,
               });
            },
            "footer" => {
               if let Some(btns) = sec.get::<_, Option<Array<'js>>>("buttons")? {
                  let buttons = parse_modal_buttons(&btns, &mut new_buttons)?;
                  if !buttons.is_empty() {
                     sections.push(ModalSection::Footer(buttons));
                  }
               }
            },
            "pills" => {
               let mut pills = Vec::new();
               if let Some(items) = sec.get::<_, Option<Array<'js>>>("pills")? {
                  for item in items.iter::<Value<'js>>() {
                     let item = item?;
                     if let Some(s) = item.as_string() {
                        let label = s.to_string()?;
                        if !label.is_empty() {
                           pills.push((label, None));
                        }
                     } else if let Some(obj) = item.as_object() {
                        let label = obj.get::<_, String>("label")?;
                        if !label.is_empty() {
                           let color = obj.get::<_, Option<f64>>("color")?.map(to_argb);
                           pills.push((label, color));
                        }
                     }
                  }
               }
               if !pills.is_empty() {
                  sections.push(ModalSection::Pills(pills));
               }
            },
            "switch" => {
               let raw_id = sec.get::<_, Option<String>>("id")?;
               let control_key = raw_id
                  .as_deref()
                  .map_or_else(|| format!("idx:{sec_idx}"), |id| format!("id:{id}"));
               let label = sec.get::<_, String>("label")?;
               let description = sec.get::<_, Option<String>>("description")?;
               let checked = sec.get::<_, Option<bool>>("checked")?.unwrap_or(false);
               let on_toggle: Arc<dyn Fn(bool) + Send + Sync> =
                  if let Some(func) = sec.get::<_, Option<Function<'js>>>("onToggle")? {
                     let toggle_id = NEXT_TOGGLE.fetch_add(1, Ordering::Relaxed);
                     new_toggles.push((toggle_id, func));
                     Arc::new(move |on| invoke_page_toggle(toggle_id, on))
                  } else {
                     Arc::new(|_| {})
                  };
               pending_switches.push((sections.len(), control_key));
               sections.push(ModalSection::Switch {
                  id: String::new(),
                  label,
                  description,
                  checked,
                  on_toggle,
               });
            },
            "field" => {
               // Namespace every JS field id under `page_id` so two pages or
               // plugins supplying the same id never share a native draft.
               let raw_id = sec.get::<_, Option<String>>("id")?;
               let label = sec.get::<_, String>("label")?;
               let description = sec.get::<_, Option<String>>("description")?;
               let initial = sec.get::<_, Option<String>>("initial")?.unwrap_or_default();
               let placeholder = sec.get::<_, Option<String>>("placeholder")?;
               let multiline = sec.get::<_, Option<bool>>("multiline")?.unwrap_or(false);
               let on_change = sec.get::<_, Option<Function<'js>>>("onChange")?;
               let id = if let Some(raw) = raw_id.as_deref() {
                  if !seen_field_ids.insert(raw.to_owned()) {
                     return Err(Exception::throw_type(
                        ctx,
                        &format!("openPage: duplicate field id {raw:?}"),
                     ));
                  }
                  page_field_key(page_id, raw)
               } else {
                  pending_anon_fields.push((sections.len(), sec_idx, label.clone()));
                  String::new()
               };
               let on_change = on_change.map(|func| {
                  let change_id = NEXT_CHANGE.fetch_add(1, Ordering::Relaxed);
                  new_changes.push((change_id, func));
                  Arc::new(move |text| invoke_page_change(change_id, text))
                     as Arc<dyn Fn(String) + Send + Sync>
               });
               sections.push(ModalSection::Field {
                  id,
                  label,
                  description,
                  initial,
                  placeholder,
                  multiline,
                  on_change,
               });
            },
            "select" => {
               let raw_id = sec.get::<_, Option<String>>("id")?;
               if let Some(raw) = raw_id.as_deref()
                  && !seen_select_ids.insert(raw.to_owned())
               {
                  return Err(Exception::throw_type(
                     ctx,
                     &format!("openPage: duplicate select id {raw:?}"),
                  ));
               }
               let control_key = raw_id
                  .as_deref()
                  .map_or_else(|| format!("idx:{sec_idx}"), |id| format!("id:{id}"));
               let label = sec.get::<_, String>("label")?;
               let description = sec.get::<_, Option<String>>("description")?;
               let mut chosen = sec.get::<_, Option<String>>("chosen")?.unwrap_or_default();
               let open = sec.get::<_, Option<bool>>("open")?.unwrap_or(false);
               let checks = sec.get::<_, Option<bool>>("checks")?.unwrap_or(false);
               let toggle_id = NEXT_BTN.fetch_add(1, Ordering::Relaxed);
               let on_toggle = sec.get::<_, Option<Function<'js>>>("onToggle")?;
               let has_plugin_toggle = on_toggle.is_some();
               if let Some(func) = on_toggle {
                  new_buttons.push((toggle_id, func));
               }
               let mut options_out = Vec::new();
               if let Some(opts) = sec.get::<_, Option<Array<'js>>>("options")? {
                  for item in opts.iter::<Object<'js>>() {
                     let item = item?;
                     let opt_label = item.get::<_, String>("label")?;
                     let is_chosen = item.get::<_, Option<bool>>("chosen")?.unwrap_or(false);
                     let on_press: modal::OnPress =
                        if let Some(func) = item.get::<_, Option<Function<'js>>>("onPress")? {
                           let opt_id = NEXT_BTN.fetch_add(1, Ordering::Relaxed);
                           new_buttons.push((opt_id, func));
                           Arc::new(move || invoke_page_button(opt_id, None))
                        } else {
                           Arc::new(|| {})
                        };
                     options_out.push((opt_label, is_chosen, on_press));
                  }
               }
               if chosen.is_empty()
                  && let Some((opt_label, _, _)) = options_out.iter().find(|(_, picked, _)| *picked)
               {
                  chosen.clone_from(opt_label);
               } else if !chosen.is_empty() && !options_out.iter().any(|(_, picked, _)| *picked) {
                  for (opt_label, picked, _) in &mut options_out {
                     if *opt_label == chosen {
                        *picked = true;
                        break;
                     }
                  }
               }
               let picked_label = options_out
                  .iter()
                  .find(|(_, picked, _)| *picked)
                  .map(|(opt_label, _, _)| opt_label.as_str());
               let custom_display = !chosen.is_empty() && picked_label != Some(chosen.as_str());
               let custom_toggle = has_plugin_toggle || open || custom_display;
               let toggle_token = (!has_plugin_toggle).then(|| {
                  let token = prev
                     .select_tokens
                     .get(&control_key)
                     .copied()
                     .unwrap_or(toggle_id);
                  next_select_tokens.insert(control_key.clone(), token);
                  token
               });
               let toggle: modal::OnPress = if let Some(token) = toggle_token {
                  let target_modal = Arc::clone(modal_slot);
                  Arc::new(move || {
                     let modal_id = target_modal.load(Ordering::Acquire);
                     if modal_id != 0 {
                        modal::toggle_select(modal_id, token);
                     }
                  })
               } else {
                  Arc::new(move || invoke_page_button(toggle_id, None))
               };
               pending_selects.push((sections.len(), control_key));
               sections.push(ModalSection::Select {
                  id: String::new(),
                  label,
                  description,
                  chosen,
                  open,
                  checks,
                  custom_toggle,
                  toggle_token,
                  toggle,
                  options: options_out,
               });
            },
            "code" => {
               let text = sec.get::<_, Option<String>>("text")?.unwrap_or_default();
               let monospace = sec.get::<_, Option<bool>>("monospace")?.unwrap_or(true);
               let highlight = sec.get::<_, Option<bool>>("highlight")?.unwrap_or(false);
               sections.push(ModalSection::Code {
                  title: sec_title,
                  text,
                  monospace,
                  highlight,
               });
            },
            "text" => {
               let text = sec.get::<_, Option<String>>("text")?.unwrap_or_default();
               sections.push(ModalSection::Text {
                  title: sec_title,
                  text,
               });
            },
            _ => {},
         }
      }
   }

   let switch_keys: Vec<String> = pending_switches
      .iter()
      .map(|(_, key)| key.clone())
      .collect();
   let (assigned_switches, switch_slots) = assign_control_slots(&prev.switch_slots, &switch_keys);
   for ((section_pos, _), slot) in pending_switches.into_iter().zip(assigned_switches) {
      if let Some(ModalSection::Switch { id, .. }) = sections.get_mut(section_pos) {
         *id = format!("sunbird-js-sw-{slot}");
      }
   }

   let select_keys: Vec<String> = pending_selects
      .iter()
      .map(|(_, key)| key.clone())
      .collect();
   let (assigned_selects, select_slots) = assign_control_slots(&prev.select_slots, &select_keys);
   for ((section_pos, _), slot) in pending_selects.into_iter().zip(assigned_selects) {
      if let Some(ModalSection::Select { id, .. }) = sections.get_mut(section_pos) {
         *id = format!("sunbird-js-sel-{slot}");
      }
   }

   let anon_shape: Vec<(usize, String)> = pending_anon_fields
      .iter()
      .map(|(_, sec_idx, label)| (*sec_idx, label.clone()))
      .collect();
   let (anon_keys, anon_gen) = resolve_anon_field_keys(page_id, prev, &anon_shape);
   for ((section_pos, _, _), key) in pending_anon_fields.into_iter().zip(&anon_keys) {
      if let Some(ModalSection::Field { id, .. }) = sections.get_mut(section_pos) {
         key.clone_into(id);
      }
   }

   Ok(ParsedPage {
      spec:    PageModalSpec { title, sections },
      buttons: new_buttons,
      toggles: new_toggles,
      changes: new_changes,
      layout:  PageLayout {
         switch_slots,
         select_slots,
         select_tokens: next_select_tokens,
         anon_shape,
         anon_keys,
         anon_gen,
      },
   })
}

fn store_page_callbacks<'js>(
   ctx: &Ctx<'js>,
   page_id: u64,
   plugin: &str,
   created_at_epoch: u64,
   buttons_in: Vec<(u64, Function<'js>)>,
   toggles_in: Vec<(u64, Function<'js>)>,
   changes_in: Vec<(u64, Function<'js>)>,
) {
   if let Some(registry) = ctx.userdata::<Desktop<'js>>() {
      let mut buttons = registry.page_buttons.borrow_mut();
      for (btn_id, handler) in buttons_in {
         buttons.insert(btn_id, PageCallback {
            page_id,
            plugin: plugin.to_owned(),
            handler,
            created_at_epoch,
            retired_at_epoch: None,
         });
      }
      let mut toggles = registry.page_toggles.borrow_mut();
      for (toggle_id, handler) in toggles_in {
         toggles.insert(toggle_id, PageCallback {
            page_id,
            plugin: plugin.to_owned(),
            handler,
            created_at_epoch,
            retired_at_epoch: None,
         });
      }
      let mut changes = registry.page_changes.borrow_mut();
      for (change_id, handler) in changes_in {
         changes.insert(change_id, PageCallback {
            page_id,
            plugin: plugin.to_owned(),
            handler,
            created_at_epoch,
            retired_at_epoch: None,
         });
      }
   }
}

/// Page-scoped native field key for an explicit JS field ID so two pages or
/// plugins supplying the same ID cannot collide in `PAGE_FIELDS`.
fn page_field_key(page_id: u64, raw: &str) -> String {
   format!("sunbird-js-{page_id}-id-{raw}")
}

fn cleanup_page_registration(page_id: u64) {
   let Some(engine) = phoenix_runtime::engine() else {
      return;
   };
   engine.with(|ctx| {
      cleanup_page_callbacks(&ctx, page_id);
      if let Some(registry) = ctx.userdata::<Desktop<'_>>() {
         registry.page_closes.borrow_mut().remove(&page_id);
      }
   });
}

/// Retires JS-side state for `page_id` while ordering callback removal through
/// the single page worker so edits, button presses, toggles, selects, and user
/// dismissals already accepted for `modal_id` drain before its callbacks are
/// removed.
fn retire_page_registration(ctx: &Ctx<'_>, page_id: u64, modal_id: u64, cancel_close: bool) {
   if let Some(registry) = ctx.userdata::<Desktop<'_>>() {
      registry
         .open_pages
         .borrow_mut()
         .retain(|page| page.page_id != page_id);
      if cancel_close {
         registry.page_closes.borrow_mut().remove(&page_id);
      }
   }
   modal::defer_page_cleanup(modal_id, move || cleanup_page_registration(page_id));
}

/// Retires JS-side state for any open page backed by `modal_id` when a native
/// modal replaces it on screen. Runs on the single page worker after all work
/// already accepted for `modal_id` has drained.
pub fn retire_modal_page(engine: &Engine, modal_id: u64) {
   engine.with(|ctx| {
      let page_ids = ctx.userdata::<Desktop<'_>>().map(|registry| {
         registry
            .open_pages
            .borrow()
            .iter()
            .filter(|page| page.modal_id == modal_id)
            .map(|page| page.page_id)
            .collect::<Vec<_>>()
      });
      for page_id in page_ids.into_iter().flatten() {
         if let Some(registry) = ctx.userdata::<Desktop<'_>>() {
            registry
               .open_pages
               .borrow_mut()
               .retain(|page| page.page_id != page_id);
            registry.page_closes.borrow_mut().remove(&page_id);
         }
         cleanup_page_callbacks(&ctx, page_id);
      }
   });
}

fn update_open_page<'js>(
   ctx: &Ctx<'js>,
   plugin_name: &str,
   page_id: u64,
   modal_id: u64,
   next: &Object<'js>,
) -> rquickjs::Result<bool> {
   if granted(ctx, plugin_name).is_none() {
      return Ok(false);
   }
   let Some((prev_layout, modal_slot, expected_revision)) =
      ctx.userdata::<Desktop<'js>>().and_then(|registry| {
         registry
            .open_pages
            .borrow()
            .iter()
            .find(|page| page.page_id == page_id)
            .map(|page| (page.layout.clone(), Arc::clone(&page.modal_slot), page.revision))
      })
   else {
      return Ok(false);
   };
   let parsed = parse_page_spec(ctx, page_id, &modal_slot, &prev_layout, next)?;
   let refill = match next.get::<_, Option<Value<'js>>>("refillFields")? {
      Some(val) if val.as_bool() == Some(true) => modal::PageRefill::All,
      Some(val) => {
         if let Some(arr) = val.as_array() {
            let mut ids = Vec::new();
            for item in arr.iter::<String>() {
               let raw = item?;
               ids.push(page_field_key(page_id, &raw));
            }
            modal::PageRefill::Fields(ids)
         } else {
            modal::PageRefill::None
         }
      },
      None => modal::PageRefill::None,
   };
   // Re-check after JS property getters ran: a getter could have unloaded the
   // plugin, closed the page, or committed a nested `handle.update()` that
   // invalidated the layout snapshot parsed above.
   let still_live = granted(ctx, plugin_name).is_some()
      && ctx.userdata::<Desktop<'js>>().is_some_and(|registry| {
         registry
            .open_pages
            .borrow()
            .iter()
            .any(|page| page.page_id == page_id && page.revision == expected_revision)
      });
   if !still_live {
      return Ok(false);
   }
   let ParsedPage {
      spec,
      buttons,
      toggles,
      changes,
      layout,
   } = parsed;
   let superseded_epoch = match modal::replace_page_refilling(modal_id, spec, &refill) {
      modal::ReplacePageOutcome::Updated(epoch) => epoch,
      modal::ReplacePageOutcome::Dismissing => {
         // A user dismissal is capturing edits for this still-open page. Keep
         // its JS registration and callbacks intact so an interrupted dismissal
         // restores a working page; a committed dismissal still retires it via
         // `invoke_page_close`.
         return Ok(false);
      },
      modal::ReplacePageOutcome::NotActive => {
         // The native modal is already gone; reclaim stale JS registrations now
         // while preserving accepted edits and `onClose` if a user dismissal is
         // queued to drain them.
         retire_page_registration(ctx, page_id, modal_id, false);
         return Ok(false);
      },
   };
   retire_superseded_callbacks(ctx, page_id, superseded_epoch);
   store_page_callbacks(
      ctx,
      page_id,
      plugin_name,
      superseded_epoch,
      buttons,
      toggles,
      changes,
   );
   if let Some(registry) = ctx.userdata::<Desktop<'js>>()
      && let Some(page) = registry
         .open_pages
         .borrow_mut()
         .iter_mut()
         .find(|page| page.page_id == page_id)
   {
      page.layout = layout;
      page.revision = page.revision.wrapping_add(1);
   }
   Ok(true)
}

fn inert_page_handle<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<Object<'js>> {
   let obj = Object::new(ctx.clone())?;
   obj.set("update", Function::new(ctx.clone(), || false)?)?;
   obj.set("close", Function::new(ctx.clone(), || {})?)?;
   Ok(obj)
}

fn open_page<'js>(
   ctx: &Ctx<'js>,
   plugin: &str,
   options: &Object<'js>,
) -> rquickjs::Result<Object<'js>> {
   if granted(ctx, plugin).is_none() {
      return inert_page_handle(ctx);
   }
   if !modal::hooked() {
      log::warn!("[{plugin}] openPage: desktop modal overlay hook unavailable");
      return inert_page_handle(ctx);
   }
   let page_id = NEXT_PAGE.fetch_add(1, Ordering::Relaxed);
   let modal_slot = Arc::new(AtomicU64::new(0));
   let parsed = parse_page_spec(ctx, page_id, &modal_slot, &PageLayout::default(), options)?;
   let on_close = options.get::<_, Option<Function<'js>>>("onClose")?;
   // Re-check after JS property getters ran: a getter could have unloaded the
   // plugin before the page opened.
   if granted(ctx, plugin).is_none() {
      return inert_page_handle(ctx);
   }
   let ParsedPage {
      spec,
      buttons,
      toggles,
      changes,
      layout,
   } = parsed;
   let created_epoch = modal::snapshot_epoch();
   store_page_callbacks(
      ctx,
      page_id,
      plugin,
      created_epoch,
      buttons,
      toggles,
      changes,
   );
   let modal_id = modal::open_js_page_closing(
      spec,
      Some(Arc::new(move || invoke_page_close(page_id))),
   );
   modal_slot.store(modal_id, Ordering::Release);
   // Opening a new page replaces any prior native page modal, so retire
   // superseded JS page registrations immediately (preserving accepted edits
   // and `onClose` if an earlier user dismissal is already queued).
   let superseded: Vec<(u64, u64)> = ctx
      .userdata::<Desktop<'js>>()
      .map_or_default(|registry| {
         registry
            .open_pages
            .borrow()
            .iter()
            .map(|p| (p.page_id, p.modal_id))
            .collect()
      });
   for (old_page_id, old_modal_id) in superseded {
      retire_page_registration(ctx, old_page_id, old_modal_id, false);
   }
   if let Some(registry) = ctx.userdata::<Desktop<'js>>() {
      registry.open_pages.borrow_mut().push(OpenPage {
         page_id,
         modal_id,
         modal_slot,
         plugin: plugin.to_owned(),
         layout,
         revision: 0,
      });
      if let Some(handler) = on_close {
         registry.page_closes.borrow_mut().insert(page_id, PageCallback {
            page_id,
            plugin: plugin.to_owned(),
            handler,
            created_at_epoch: created_epoch,
            retired_at_epoch: None,
         });
      }
   }

   let obj = Object::new(ctx.clone())?;
   let plugin_name = plugin.to_owned();
   obj.set(
      "update",
      Function::new(
         ctx.clone(),
         move |ctx: Ctx<'js>, next: Object<'js>| {
            update_open_page(&ctx, &plugin_name, page_id, modal_id, &next)
         },
      )?,
   )?;
   obj.set(
      "close",
      Function::new(ctx.clone(), move |ctx: Ctx<'js>| {
         let closed_live = modal::close_page(modal_id);
         retire_page_registration(&ctx, page_id, modal_id, closed_live);
      })?,
   )?;
   Ok(obj)
}

/// A `phoenix.ui.addProfileTab`. Desktop has no profile tabs, so it is a
/// message action that shows the tab for the message's author in a page.
struct ProfileTab<'js> {
   plugin: String,
   title:  String,
   render: Function<'js>,
   shown:  RefCell<Option<ShownTab>>,
}

/// The page a [`ProfileTab`] is on, the key its page buttons are under, and
/// whose profile it shows.
#[derive(Clone)]
struct ShownTab {
   page:  u64,
   owner: u64,
   user:  String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TabShow {
   Open,
   /// Redraws the page on screen, and leaves a closed one closed.
   Refresh,
}

fn add_profile_tab<'js>(
   ctx: &Ctx<'js>,
   plugin: &str,
   options: &Object<'js>,
) -> rquickjs::Result<Function<'js>> {
   let tab = Rc::new(ProfileTab {
      plugin: plugin.to_owned(),
      title:  options.get("title")?,
      render: options.get("render")?,
      shown:  RefCell::new(None),
   });
   let priority = options.get::<_, Option<i32>>("priority")?.unwrap_or(0);
   let id = NEXT_ACTION.fetch_add(1, Ordering::Relaxed);

   let opener = Rc::clone(&tab);
   let on_press = Function::new(ctx.clone(), move |ctx: Ctx<'js>, arg: Object<'js>| {
      let author = arg
         .get::<_, Option<Object<'js>>>("message")
         .ok()
         .flatten()
         .and_then(|message| message.get::<_, Object<'js>>("author").ok())
         .and_then(|author| author.get::<_, String>("id").ok());
      match author {
         Some(user) => show_tab(&ctx, &opener, user, TabShow::Open),
         None => phoenix_ui_desktop::toast("This message has no author to show"),
      }
   })?;
   register_actions(
      ctx,
      DesktopAction {
         id,
         plugin: plugin.to_owned(),
         label: tab.title.clone(),
         icon: None,
         danger: false,
         priority,
         visible: None,
         relabel: None,
         on_press,
         parent: None,
         kind: MenuTarget::Message,
      },
      Vec::new(),
   )?;

   let closer = Rc::clone(&tab);
   let remove = Function::new(ctx.clone(), move |ctx: Ctx<'js>| {
      remove_action(&ctx, id);
      if let Some(shown) = closer.shown.borrow_mut().take() {
         modal::close_page(shown.page);
         drop_page_buttons(&ctx, shown.owner);
      }
   })?;
   remove.set(
      "update",
      Function::new(ctx.clone(), move |ctx: Ctx<'js>, user: Opt<Option<String>>| {
         let Some(shown) = tab.shown.borrow().clone() else {
            return;
         };
         if user.0.flatten().is_none_or(|user| user == shown.user) {
            show_tab(&ctx, &tab, shown.user, TabShow::Refresh);
         }
      })?,
   )?;
   Ok(remove)
}

fn show_tab<'js>(ctx: &Ctx<'js>, tab: &Rc<ProfileTab<'js>>, user: String, how: TabShow) {
   let rendered = Object::new(ctx.clone())
      .and_then(|arg| {
         arg.set("userId", user.as_str())?;
         tab.render.call::<_, Value<'js>>((arg,))
      })
      .catch(ctx);
   let blocks = match rendered {
      Ok(blocks) => blocks,
      Err(err) => {
         log::error!("[{}] addProfileTab render: {err}", tab.plugin);
         return;
      },
   };
   let Some(promise) = blocks.as_promise() else {
      present_tab(ctx, tab, user, how, &blocks);
      return;
   };
   let owner = Rc::clone(tab);
   let plugin = tab.plugin.clone();
   let settled = Function::new(ctx.clone(), move |ctx: Ctx<'js>, blocks: Value<'js>| {
      present_tab(&ctx, &owner, user.clone(), how, &blocks);
   })
   .and_then(|on_resolve| {
      let on_reject = Function::new(ctx.clone(), move |err: Value<'js>| {
         log::error!("[{plugin}] addProfileTab render: {err:?}");
      })?;
      promise
         .then()?
         .call::<_, Value<'js>>((This(promise.clone()), on_resolve, on_reject))
   });
   if let Err(err) = settled.catch(ctx) {
      log::error!("[{}] addProfileTab render: {err}", tab.plugin);
   }
}

fn present_tab<'js>(
   ctx: &Ctx<'js>,
   tab: &Rc<ProfileTab<'js>>,
   user: String,
   how: TabShow,
   blocks: &Value<'js>,
) {
   let owner = NEXT_PAGE.fetch_add(1, Ordering::Relaxed);
   let mut buttons = Vec::new();
   let sections = match profile_sections(ctx, tab, &user, blocks, &mut buttons) {
      Ok(sections) => sections,
      Err(err) => {
         log::error!("[{}] addProfileTab blocks: {}", tab.plugin, err);
         return;
      },
   };
   let spec = PageModalSpec {
      title: tab.title.clone(),
      sections,
   };

   let previous = tab.shown.borrow().clone();
   let page = match (how, &previous) {
      (TabShow::Refresh, Some(shown)) if shown.user == user => {
         match modal::replace_page(shown.page, spec) {
            modal::ReplacePageOutcome::Updated(_) => shown.page,
            modal::ReplacePageOutcome::Dismissing => return,
            modal::ReplacePageOutcome::NotActive => {
               drop_page_buttons(ctx, shown.owner);
               *tab.shown.borrow_mut() = None;
               return;
            },
         }
      },
      (TabShow::Refresh, _) => return,
      (TabShow::Open, _) => modal::open_page(spec),
   };
   if let Some(shown) = previous {
      drop_page_buttons(ctx, shown.owner);
   }
   if let Some(registry) = ctx.userdata::<Desktop<'js>>() {
      let epoch = modal::snapshot_epoch();
      let mut map = registry.page_buttons.borrow_mut();
      for (btn_id, handler) in buttons {
         map.insert(btn_id, PageCallback {
            page_id: owner,
            plugin: tab.plugin.clone(),
            handler,
            created_at_epoch: epoch,
            retired_at_epoch: None,
         });
      }
   }
   *tab.shown.borrow_mut() = Some(ShownTab { page, owner, user });
}

/// A page button that runs `func`.
fn page_button<'js>(
   label: String,
   danger: bool,
   func: Function<'js>,
   buttons: &mut Vec<(u64, Function<'js>)>,
) -> ModalButton {
   let btn_id = NEXT_BTN.fetch_add(1, Ordering::Relaxed);
   buttons.push((btn_id, func));
   ModalButton {
      label,
      danger,
      primary: false,
      disabled: false,
      on_press: Arc::new(move || invoke_page_button(btn_id, None)),
   }
}

/// A `ProfileAction` list as page buttons. Actions without `onPress` are
/// labels, returned joined.
fn profile_actions<'js>(
   list: Option<&Array<'js>>,
   out: &mut Vec<ModalButton>,
   buttons: &mut Vec<(u64, Function<'js>)>,
) -> rquickjs::Result<Vec<String>> {
   let mut labels = Vec::new();
   for action in list.into_iter().flat_map(Array::iter::<Object<'js>>) {
      let action = action?;
      let label = action.get::<_, String>("label")?;
      match action.get::<_, Option<Function<'js>>>("onPress")? {
         Some(func) => {
            let danger = action.get::<_, Option<bool>>("danger")?.unwrap_or(false);
            out.push(page_button(label, danger, func, buttons));
         },
         None => labels.push(label),
      }
   }
   Ok(labels)
}

/// Lays out a profile tab's blocks as page sections. An entry is a text
/// section and a row of its actions, and an input is a button that asks for
/// the text, then opens the tab again.
#[expect(clippy::too_many_lines, reason = "one arm per block type")]
fn profile_sections<'js>(
   ctx: &Ctx<'js>,
   tab: &Rc<ProfileTab<'js>>,
   user: &str,
   blocks: &Value<'js>,
   buttons: &mut Vec<(u64, Function<'js>)>,
) -> rquickjs::Result<Vec<ModalSection>> {
   let Some(blocks) = blocks.as_array() else {
      return Err(Exception::throw_type(
         ctx,
         "render must return an array of blocks",
      ));
   };
   let mut sections = Vec::new();
   for block in blocks.iter::<Object<'js>>() {
      let block = block?;
      let kind = block.get::<_, String>("type")?;
      match kind.as_str() {
         "text" => {
            sections.push(ModalSection::Text {
               title: block.get("title")?,
               text:  block.get("text")?,
            });
         },
         "entry" => {
            let mut row = Vec::new();
            let side = profile_actions(
               block.get::<_, Option<Array<'js>>>("side")?.as_ref(),
               &mut row,
               buttons,
            )?;
            let actions = profile_actions(
               block.get::<_, Option<Array<'js>>>("actions")?.as_ref(),
               &mut row,
               buttons,
            )?;
            if let Some(func) = block.get::<_, Option<Function<'js>>>("onLongPress")? {
               row.push(page_button("More".to_owned(), false, func, buttons));
            }
            let mut title = block.get::<_, String>("title")?;
            for part in block
               .get::<_, Option<String>>("subtitle")?
               .into_iter()
               .chain(side)
               .chain(actions)
            {
               title.push_str(" · ");
               title.push_str(&part);
            }
            let mut text = block.get::<_, String>("text")?;
            for image in block
               .get::<_, Option<Vec<String>>>("images")?
               .into_iter()
               .flatten()
            {
               if !text.is_empty() {
                  text.push('\n');
               }
               text.push_str(&image);
            }
            sections.push(ModalSection::Text {
               title: Some(title),
               text,
            });
            if !row.is_empty() {
               sections.push(ModalSection::Buttons {
                  title:   None,
                  buttons: row,
               });
            }
         },
         "input" => {
            let on_submit = block.get::<_, Function<'js>>("onSubmit")?;
            let label = block
               .get::<_, Option<String>>("placeholder")?
               .unwrap_or_else(|| "Write".to_owned());
            let reopen = Rc::clone(tab);
            let user = user.to_owned();
            let submit = Function::new(ctx.clone(), move |ctx: Ctx<'js>, text: String| {
               if let Err(err) = on_submit.call::<_, Value<'js>>((text,)).catch(&ctx) {
                  log::error!("[{}] addProfileTab onSubmit: {err}", reopen.plugin);
               }
               show_tab(&ctx, &reopen, user.clone(), TabShow::Open);
            })?;
            let btn_id = NEXT_BTN.fetch_add(1, Ordering::Relaxed);
            buttons.push((btn_id, submit));
            let title = label.clone();
            sections.push(ModalSection::Buttons {
               title:   None,
               buttons: vec![ModalButton {
                  label,
                  danger: false,
                  primary: false,
                  disabled: false,
                  on_press: Arc::new(move || {
                     modal::open_prompt(Prompt {
                        title:     title.clone(),
                        on_submit: Arc::new(move |text| invoke_page_button(btn_id, Some(text))),
                     });
                  }),
               }],
            });
         },
         "button" => {
            let label = block.get::<_, String>("label")?;
            let danger = block.get::<_, Option<bool>>("danger")?.unwrap_or(false);
            let func = block.get::<_, Function<'js>>("onPress")?;
            sections.push(ModalSection::Buttons {
               title:   None,
               buttons: vec![page_button(label, danger, func, buttons)],
            });
         },
         "buttons" => {
            let mut row = Vec::new();
            profile_actions(
               block.get::<_, Option<Array<'js>>>("buttons")?.as_ref(),
               &mut row,
               buttons,
            )?;
            sections.push(ModalSection::Buttons {
               title:   None,
               buttons: row,
            });
         },
         _ => {},
      }
   }
   Ok(sections)
}

/// `phoenix.ui.hide`. `dm.call` hides the voice and video buttons together,
/// since one function builds both.
fn hide<'js>(ctx: &Ctx<'js>, plugin: &str, id: &str) -> rquickjs::Result<Function<'js>> {
   // A promise job of an unloaded plugin can still get here.
   if granted(ctx, plugin).is_none() {
      return noop_handle(ctx);
   }
   match id {
      "composer.gift" => hold_handle(ctx, plugin, Hold::HiddenGift),
      "dm.call" => hold_handle(ctx, plugin, Hold::HiddenCalls),
      _ => {
         let Some(row) = crate::composer::Row::named(id) else {
            return noop_handle(ctx);
         };
         hold_handle(ctx, plugin, Hold::HiddenRow(row))
      },
   }
}

/// A remover for `hold`, or one that does nothing where this build lacks it.
fn hold_handle<'js>(ctx: &Ctx<'js>, plugin: &str, hold: Hold) -> rquickjs::Result<Function<'js>> {
   let Some(id) = holds::take(plugin, hold) else {
      return noop_handle(ctx);
   };
   Function::new(ctx.clone(), move || holds::release(id))
}

/// `phoenix.ui.collapseChannels`: the channel sidebar stays collapsed while
/// any plugin holds it.
fn collapse_channels<'js>(ctx: &Ctx<'js>, plugin: &str) -> rquickjs::Result<Function<'js>> {
   hold_handle(ctx, plugin, Hold::CollapsedChannels)
}

/// `phoenix.ui.stayAfterForward`: forwarding to one destination stays in the
/// current channel while any plugin holds it.
fn stay_after_forward<'js>(ctx: &Ctx<'js>, plugin: &str) -> rquickjs::Result<Function<'js>> {
   hold_handle(ctx, plugin, Hold::StayAfterForward)
}

fn spotify_object<'js>(ctx: &Ctx<'js>, plugin: &str) -> rquickjs::Result<Object<'js>> {
   let object = Object::new(ctx.clone())?;
   for (name, tweak) in [
      ("keepPlayingInVoice", Tweak::NoAutoPause),
      ("keepActivityWhenIdle", Tweak::IdleActivity),
   ] {
      if spotify::ready(tweak) {
         let owner = plugin.to_owned();
         object.set(
            name,
            Function::new(ctx.clone(), move |ctx: Ctx<'js>| {
               hold_handle(&ctx, &owner, Hold::Spotify(tweak))
            })?,
         )?;
      }
   }
   Ok(object)
}

/// `phoenix.ui.addHeaderButton`: a button after the member list toggle in the
/// channel header toolbar. `update` changes its icon or label.
fn add_header_button<'js>(
   ctx: &Ctx<'js>,
   plugin: &str,
   options: &Object<'js>,
) -> rquickjs::Result<Function<'js>> {
   static NEXT_BUTTON: AtomicU64 = AtomicU64::new(1);

   let icon = options.get::<_, Option<String>>("icon")?;
   let label = options
      .get::<_, Option<String>>("label")?
      .unwrap_or_default();
   let priority = options.get::<_, Option<i32>>("priority")?.unwrap_or(0);
   let on_press = options.get::<_, Function<'js>>("onPress")?;
   let Some(registry) = ctx.userdata::<Desktop<'js>>() else {
      return noop_handle(ctx);
   };
   let Some(icon) = context_menu::map_icon(icon.as_deref()).filter(|_| toolbar::ready()) else {
      return noop_handle(ctx);
   };
   let id = NEXT_BUTTON.fetch_add(1, Ordering::Relaxed);
   registry
      .header_buttons
      .borrow_mut()
      .push((id, plugin.to_owned(), on_press));
   drop(registry);
   toolbar::set(id, icon, label, priority);

   let remove = Function::new(ctx.clone(), move |ctx: Ctx<'js>| {
      let Some(registry) = ctx.userdata::<Desktop<'js>>() else {
         return;
      };
      registry
         .header_buttons
         .borrow_mut()
         .retain(|(held, ..)| *held != id);
      toolbar::remove(id);
   })?;
   remove.set(
      "update",
      Function::new(
         ctx.clone(),
         move |patch: Object<'js>| -> rquickjs::Result<()> {
            let Some(mut button) = toolbar::get(id) else {
               return Ok(());
            };
            if let Some(icon) = patch.get::<_, Option<String>>("icon")? {
               button.icon = context_menu::map_icon(Some(&icon)).unwrap_or(button.icon);
            }
            if let Some(label) = patch.get::<_, Option<String>>("label")? {
               button.label = label;
            }
            toolbar::set(id, button.icon, button.label, button.priority);
            Ok(())
         },
      )?,
   )?;
   Ok(remove)
}

/// Runs the `onPress` of header button `id`.
pub fn press_header_button(engine: &Engine, id: u64) {
   engine.with(|ctx| {
      let Some(registry) = ctx.userdata::<Desktop<'_>>() else {
         return;
      };
      let found = registry
         .header_buttons
         .borrow()
         .iter()
         .find(|(held, ..)| *held == id)
         .map(|(_, plugin, press)| (plugin.clone(), press.clone()));
      drop(registry);
      let Some((plugin, press)) = found else {
         return;
      };
      let Ok(arg) = build_message_context(&ctx, 0, 0, false) else {
         return;
      };
      if let Err(err) = press.call::<_, Value<'_>>((arg,)).catch(&ctx) {
         log::error!("[{plugin}] addHeaderButton onPress: {err}");
      }
   });
}

/// `phoenix.ui.addComposerButton`: a button ahead of the chat bar's own, or
/// `phoenix.ui.addAccountButton`, ahead of Mute in the account row, by
/// `place`. `update` changes its label, tint or icon until it is removed.
/// Where the account row isn't hooked, and for a plugin no longer loaded, it
/// returns a handle that does nothing.
fn add_composer_button<'js>(
   ctx: &Ctx<'js>,
   plugin: &str,
   options: &Object<'js>,
   place: composer::buttons::Place,
) -> rquickjs::Result<Function<'js>> {
   use composer::buttons::{
      self,
      Button,
   };

   enum Tint {
      Keep,
      Clear,
      Set(u32),
   }

   static NEXT_BUTTON: AtomicU64 = AtomicU64::new(1);

   let label = options.get::<_, String>("label")?;
   let tint = options.get::<_, Option<u32>>("tint")?;
   let icon = composer_icon(options.get::<_, Option<String>>("icon")?);
   let on_press = options.get::<_, Function<'js>>("onPress")?;
   if place == buttons::Place::Account && !buttons::account_hooked() {
      log::warn!("[{plugin}] addAccountButton: the account row isn't hooked on this build");
      return noop_handle(ctx);
   }
   // A promise job of an unloaded plugin can still get here.
   if granted(ctx, plugin).is_none() {
      return noop_handle(ctx);
   }
   let Some(registry) = ctx.userdata::<Desktop<'js>>() else {
      return noop_handle(ctx);
   };
   let id = NEXT_BUTTON.fetch_add(1, Ordering::Relaxed);
   registry
      .composer_buttons
      .borrow_mut()
      .push((id, plugin.to_owned(), on_press));
   drop(registry);
   let state = Rc::new(RefCell::new((label.clone(), tint, icon)));
   buttons::set(place, Button {
      id,
      label,
      tint,
      background: None,
      icon,
   });

   let remove = Function::new(ctx.clone(), move |ctx: Ctx<'js>| {
      let Some(registry) = ctx.userdata::<Desktop<'js>>() else {
         return;
      };
      registry
         .composer_buttons
         .borrow_mut()
         .retain(|(held, ..)| *held != id);
      buttons::remove(&[id]);
   })?;
   remove.set(
      "update",
      Function::new(
         ctx.clone(),
         move |ctx: Ctx<'js>, patch: Object<'js>| -> rquickjs::Result<()> {
            // Reading the patch runs its getters, which can update or remove
            // this button, so it is read in full before anything is borrowed.
            let label = patch.get::<_, Option<String>>("label")?;
            // `tint: null` resets the tint, and no `tint` keeps it.
            let tint = if patch.contains_key("tint")? {
               patch
                  .get::<_, Option<u32>>("tint")?
                  .map_or(Tint::Clear, Tint::Set)
            } else {
               Tint::Keep
            };
            let icon = patch.get::<_, Option<String>>("icon")?;
            // A removed button stays removed, so an update can't draw it back
            // without its press.
            let Some(registry) = ctx.userdata::<Desktop<'js>>() else {
               return Ok(());
            };
            let live = registry
               .composer_buttons
               .borrow()
               .iter()
               .any(|(held, ..)| *held == id);
            drop(registry);
            if !live {
               return Ok(());
            }
            buttons::set(place, {
               let mut state = state.borrow_mut();
               if let Some(label) = label {
                  state.0 = label;
               }
               match tint {
                  Tint::Keep => {},
                  Tint::Clear => state.1 = None,
                  Tint::Set(tint) => state.1 = Some(tint),
               }
               if let Some(icon) = icon {
                  state.2 = composer_icon(Some(icon));
               }
               Button {
                  id,
                  label: state.0.clone(),
                  tint: state.1,
                  background: None,
                  icon: state.2,
               }
            });
            Ok(())
         },
      )?,
   )?;
   Ok(remove)
}

/// A composer button's icon when it is SVG source, which Desktop draws. A
/// `res://` Mana icon has no SVG to draw, so the button shows its label.
fn composer_icon(icon: Option<String>) -> Option<&'static str> {
   icon
      .filter(|icon| icon.contains("<svg"))
      .and_then(|svg| crate::icons::register(&svg))
}

/// A press of a `phoenix.ui.addUserPanel` button, kept until its panel is
/// drawn anew, hidden or removed.
pub struct UserPanelPress<'js> {
   pub button:   u64,
   pub panel:    u64,
   pub plugin:   String,
   pub on_press: Function<'js>,
}

/// A panel's text and its buttons' labels, icons and presses, as a plugin
/// passed them.
struct PanelSpec<'js> {
   image:    Option<String>,
   title:    String,
   subtitle: String,
   progress: Option<crate::user_panel::Progress>,
   buttons:  Vec<ButtonSpec<'js>>,
}

struct ButtonSpec<'js> {
   label:    String,
   icon:     Option<&'static str>,
   active:   bool,
   on_press: Function<'js>,
}

/// An image `plugin` may not draw is left out.
fn read_panel<'js>(
   ctx: &Ctx<'js>,
   plugin: &str,
   panel: &Object<'js>,
) -> rquickjs::Result<PanelSpec<'js>> {
   let mut buttons = Vec::new();
   if let Some(list) = panel.get::<_, Option<Array<'js>>>("buttons")? {
      for button in list.iter::<Object<'js>>() {
         let button = button?;
         buttons.push(ButtonSpec {
            label:    button.get::<_, String>("label")?,
            icon:     composer_icon(button.get::<_, Option<String>>("icon")?),
            active:   button.get::<_, Option<bool>>("active")?.unwrap_or(false),
            on_press: button.get::<_, Function<'js>>("onPress")?,
         });
      }
   }
   let progress = match panel.get::<_, Option<Object<'js>>>("progress")? {
      Some(progress) => {
         #[expect(clippy::cast_possible_truncation, reason = "a fraction from 0 to 1")]
         let value = progress.get::<_, f64>("value")?.clamp(0.0, 1.0) as f32;
         Some(crate::user_panel::Progress {
            value,
            start: progress.get::<_, Option<String>>("start")?.unwrap_or_default(),
            end: progress.get::<_, Option<String>>("end")?.unwrap_or_default(),
         })
      },
      None => None,
   };
   Ok(PanelSpec {
      image: panel
         .get::<_, Option<String>>("image")?
         .filter(|uri| phoenix_runtime::js::image_allowed(ctx, plugin, uri)),
      title: panel.get::<_, String>("title")?,
      subtitle: panel.get::<_, Option<String>>("subtitle")?.unwrap_or_default(),
      progress,
      buttons,
   })
}

/// Draws `spec` as panel `id`, replacing its buttons' presses.
fn show_panel<'js>(registry: &Desktop<'js>, plugin: &str, id: u64, spec: PanelSpec<'js>) {
   static NEXT_BUTTON: AtomicU64 = AtomicU64::new(1);

   let mut presses = registry.user_panel_buttons.borrow_mut();
   presses.retain(|press| press.panel != id);
   let mut buttons = Vec::with_capacity(spec.buttons.len());
   for spec in spec.buttons {
      let button = NEXT_BUTTON.fetch_add(1, Ordering::Relaxed);
      presses.push(UserPanelPress {
         button,
         panel: id,
         plugin: plugin.to_owned(),
         on_press: spec.on_press,
      });
      buttons.push(crate::user_panel::Button {
         id:     button,
         label:  spec.label,
         icon:   spec.icon,
         active: spec.active,
      });
   }
   drop(presses);
   crate::user_panel::set(crate::user_panel::Panel {
      id,
      image: spec.image,
      title: spec.title,
      subtitle: spec.subtitle,
      progress: spec.progress,
      buttons,
   });
}

/// Takes panel `id` and its presses away.
fn hide_panel(registry: &Desktop<'_>, id: u64) {
   registry
      .user_panel_buttons
      .borrow_mut()
      .retain(|press| press.panel != id);
   crate::user_panel::remove(&[id]);
}

/// `phoenix.ui.addUserPanel`: a panel above the account row until the
/// returned remover runs, which `update` redraws (or hides, given `null`).
/// `{ before, after, hidden }`, the rows drawn around a view and whether the
/// view itself is.
fn view_spec(patch: &Object<'_>) -> crate::views::Spec {
   let pieces = |key: &str| {
      patch
         .get::<_, Value<'_>>(key)
         .ok()
         .and_then(|value| parse_rendered(&value, 0, NO_IMAGES))
         .map_or_default(|rendered| vec![rendered.piece()])
   };
   crate::views::Spec {
      before: pieces("before"),
      after:  pieces("after"),
      hidden: patch
         .get::<_, Option<bool>>("hidden")
         .ok()
         .flatten()
         .unwrap_or(false),
   }
}

fn patch_view<'js>(
   ctx: &Ctx<'js>,
   plugin: &str,
   name: &str,
   patch: &Object<'js>,
) -> rquickjs::Result<Function<'js>> {
   let id = crate::views::add(plugin, name, view_spec(patch))
      .map_err(|err| Exception::throw_message(ctx, &format!("patchView: {err}")))?;
   let owner = plugin.to_owned();
   let remove = Function::new(ctx.clone(), move || crate::views::remove(Some(id), &owner))?;
   remove.set(
      "update",
      Function::new(ctx.clone(), move |patch: Object<'js>| {
         crate::views::update(id, view_spec(&patch));
      })?,
   )?;
   Ok(remove)
}

fn add_user_panel<'js>(
   ctx: &Ctx<'js>,
   plugin: &str,
   panel: &Object<'js>,
) -> rquickjs::Result<Function<'js>> {
   static NEXT_PANEL: AtomicU64 = AtomicU64::new(1);

   let spec = read_panel(ctx, plugin, panel)?;
   let id = NEXT_PANEL.fetch_add(1, Ordering::Relaxed);
   let remove = Function::new(ctx.clone(), move |ctx: Ctx<'js>| {
      let Some(registry) = ctx.userdata::<Desktop<'js>>() else {
         return;
      };
      registry.user_panels.borrow_mut().retain(|&(held, _)| held != id);
      hide_panel(&registry, id);
   })?;
   let owner = plugin.to_owned();
   remove.set(
      "update",
      Function::new(
         ctx.clone(),
         move |ctx: Ctx<'js>, panel: Value<'js>| -> rquickjs::Result<()> {
            let Some(registry) = ctx.userdata::<Desktop<'js>>() else {
               return Ok(());
            };
            if !registry.user_panels.borrow().iter().any(|&(held, _)| held == id) {
               return Ok(());
            }
            let Some(panel) = panel.as_object() else {
               hide_panel(&registry, id);
               return Ok(());
            };
            let spec = read_panel(&ctx, &owner, panel)?;
            // Reading the panel runs its getters, which can remove it.
            if registry.user_panels.borrow().iter().any(|&(held, _)| held == id) {
               show_panel(&registry, &owner, id, spec);
            }
            Ok(())
         },
      )?,
   )?;
   // A promise job of an unloaded plugin can still get here.
   if granted(ctx, plugin).is_none() {
      return Ok(remove);
   }
   let Some(registry) = ctx.userdata::<Desktop<'js>>() else {
      return Ok(remove);
   };
   registry.user_panels.borrow_mut().push((id, plugin.to_owned()));
   show_panel(&registry, plugin, id, spec);
   Ok(remove)
}

/// Runs the press of panel button `id`.
pub fn press_user_panel_button(engine: &Engine, id: u64) {
   engine.with(|ctx| {
      let Some(registry) = ctx.userdata::<Desktop<'_>>() else {
         return;
      };
      let found = registry
         .user_panel_buttons
         .borrow()
         .iter()
         .find(|press| press.button == id)
         .map(|press| (press.plugin.clone(), press.on_press.clone()));
      drop(registry);
      let Some((plugin, press)) = found else {
         return;
      };
      if let Err(err) = press.call::<_, Value<'_>>(()).catch(&ctx) {
         log::error!("[{plugin}] addUserPanel onPress: {err}");
      }
   });
}

/// Drops the user panels `plugin` added.
pub fn unload_user_panels(registry: &Desktop<'_>, plugin: &str) {
   let mut gone = Vec::new();
   registry.user_panels.borrow_mut().retain(|(id, owner)| {
      let held = owner == plugin;
      if held {
         gone.push(*id);
      }
      !held
   });
   registry
      .user_panel_buttons
      .borrow_mut()
      .retain(|press| press.plugin != plugin);
   crate::user_panel::remove(&gone);
}

/// Drops the composer and account buttons `plugin` added.
pub fn unload_composer_buttons(registry: &Desktop<'_>, plugin: &str) {
   let mut gone = Vec::new();
   registry
      .composer_buttons
      .borrow_mut()
      .retain(|&(id, ref owner, _)| {
         let held = owner == plugin;
         if held {
            gone.push(id);
         }
         !held
      });
   composer::buttons::remove(&gone);
}

/// Runs the `onPress` of composer or account button `id`.
pub fn press_composer_button(engine: &Engine, id: u64) {
   engine.with(|ctx| {
      let Some(registry) = ctx.userdata::<Desktop<'_>>() else {
         return;
      };
      let found = registry
         .composer_buttons
         .borrow()
         .iter()
         .find(|(held, ..)| *held == id)
         .map(|(_, plugin, press)| (plugin.clone(), press.clone()));
      drop(registry);
      let Some((plugin, press)) = found else {
         return;
      };
      let Ok(arg) = build_message_context(&ctx, 0, 0, false) else {
         return;
      };
      if let Err(err) = press.call::<_, Value<'_>>((arg,)).catch(&ctx) {
         log::error!("[{plugin}] button onPress: {err}");
      }
   });
}

/// `phoenix.ui.addServerListButton`: a button under Home in the server list.
/// `update` changes its label until it is removed. Where the server list was
/// not hooked, it returns a handle that does nothing.
fn add_server_list_button<'js>(
   ctx: &Ctx<'js>,
   plugin: &str,
   options: &Object<'js>,
) -> rquickjs::Result<Function<'js>> {
   use server_list::Button;

   static NEXT_BUTTON: AtomicU64 = AtomicU64::new(1);

   let label = options.get::<_, String>("label")?;
   let on_press = options.get::<_, Function<'js>>("onPress")?;
   if !server_list::ready() || ctx.userdata::<Desktop<'js>>().is_none() {
      return noop_handle(ctx);
   }
   let id = NEXT_BUTTON.fetch_add(1, Ordering::Relaxed);
   // Whether the button is still registered, read before drawing anew.
   let held = move |ctx: &Ctx<'js>| {
      ctx.userdata::<Desktop<'js>>().is_some_and(|registry| {
         registry
            .rail_buttons
            .borrow()
            .iter()
            .any(|(known, ..)| *known == id)
      })
   };

   // The handle is whole before the button shows, so a failure leaves none.
   let remove = Function::new(ctx.clone(), move |ctx: Ctx<'js>| {
      let Some(registry) = ctx.userdata::<Desktop<'js>>() else {
         return;
      };
      registry
         .rail_buttons
         .borrow_mut()
         .retain(|(known, ..)| *known != id);
      drop(registry);
      server_list::remove(&[id]);
   })?;
   remove.set(
      "update",
      Function::new(
         ctx.clone(),
         move |ctx: Ctx<'js>, patch: Object<'js>| -> rquickjs::Result<()> {
            // Read first: a `label` getter may remove the button.
            let label = patch.get::<_, Option<String>>("label")?;
            if let Some(label) = label
               && held(&ctx)
            {
               server_list::set(Button { id, label });
            }
            Ok(())
         },
      )?,
   )?;

   let Some(registry) = ctx.userdata::<Desktop<'js>>() else {
      return noop_handle(ctx);
   };
   registry
      .rail_buttons
      .borrow_mut()
      .push((id, plugin.to_owned(), on_press));
   drop(registry);
   server_list::set(Button { id, label });
   Ok(remove)
}

/// Drops the server list buttons `plugin` added.
pub fn unload_rail_buttons(registry: &Desktop<'_>, plugin: &str) {
   let mut gone = Vec::new();
   registry
      .rail_buttons
      .borrow_mut()
      .retain(|&(id, ref owner, _)| {
         let held = owner == plugin;
         if held {
            gone.push(id);
         }
         !held
      });
   server_list::remove(&gone);
}

/// Runs the `onPress` of server list button `id`.
pub fn press_server_list_button(engine: &Engine, id: u64) {
   engine.with(|ctx| {
      let Some(registry) = ctx.userdata::<Desktop<'_>>() else {
         return;
      };
      let found = registry
         .rail_buttons
         .borrow()
         .iter()
         .find(|(held, ..)| *held == id)
         .map(|(_, plugin, press)| (plugin.clone(), press.clone()));
      drop(registry);
      let Some((plugin, press)) = found else {
         return;
      };
      if let Err(err) = press.call::<_, Value<'_>>(()).catch(&ctx) {
         log::error!("[{plugin}] addServerListButton onPress: {err}");
      }
   });
}

/// `phoenix.ui.addShortcut`: consumes a modified key while Discord is focused.
fn add_shortcut<'js>(
   ctx: &Ctx<'js>,
   plugin: &str,
   options: &Object<'js>,
) -> rquickjs::Result<Function<'js>> {
   static NEXT_SHORTCUT: AtomicU64 = AtomicU64::new(1);

   let key = options.get::<_, String>("key")?;
   let key = shortcuts::key_name(&key)
      .ok_or_else(|| Exception::throw_type(ctx, "this shortcut key is unavailable on this build"))?;
   let flag = |name: &str| -> rquickjs::Result<bool> {
      Ok(options.get::<_, Option<bool>>(name)?.unwrap_or(false))
   };
   let shortcut = Shortcut {
      key,
      ctrl:  flag("ctrl")?,
      shift: flag("shift")?,
      alt:   flag("alt")?,
   };
   if !shortcut.ctrl && !shortcut.alt {
      return Err(Exception::throw_type(
         ctx,
         "a shortcut needs ctrl or alt, or it would take typed text",
      ));
   }
   let run = options.get::<_, Function<'js>>("run")?;
   let Some(registry) = ctx.userdata::<Desktop<'js>>() else {
      return noop_handle(ctx);
   };
   let id = NEXT_SHORTCUT.fetch_add(1, Ordering::Relaxed);
   registry
      .shortcuts
      .borrow_mut()
      .push((id, plugin.to_owned(), shortcut.clone(), run));
   shortcuts::hold(&shortcut);
   Function::new(ctx.clone(), move |ctx: Ctx<'js>| {
      let Some(registry) = ctx.userdata::<Desktop<'js>>() else {
         return;
      };
      let mut held = registry.shortcuts.borrow_mut();
      let before = held.len();
      held.retain(|(existing, ..)| *existing != id);
      if held.len() != before {
         shortcuts::release(&shortcut);
      }
   })
}

/// Runs the `phoenix.ui.addShortcut` handlers for `shortcut`.
pub fn run_shortcut(engine: &Engine, shortcut: &Shortcut) {
   engine.with(|ctx| {
      let Some(registry) = ctx.userdata::<Desktop<'_>>() else {
         return;
      };
      let handlers = registry
         .shortcuts
         .borrow()
         .iter()
         .filter(|(_, _, key, _)| key == shortcut)
         .map(|(_, plugin, _, run)| (plugin.clone(), run.clone()))
         .collect::<Vec<_>>();
      drop(registry);
      for (plugin, run) in handlers {
         if let Err(err) = run.call::<_, Value<'_>>(()).catch(&ctx) {
            log::error!("[{plugin}] shortcut: {err}");
         }
      }
   });
}

/// `phoenix.ui.onEvent`. Desktop sends `rowDoubleTap`, on message rows.
fn on_event<'js>(
   ctx: &Ctx<'js>,
   plugin: &str,
   event: &str,
   handler: Function<'js>,
) -> rquickjs::Result<Function<'js>> {
   static NEXT_TAP: AtomicU64 = AtomicU64::new(1);

   let Some(registry) = ctx.userdata::<Desktop<'js>>() else {
      return noop_handle(ctx);
   };
   if event != "rowDoubleTap" {
      return noop_handle(ctx);
   }
   let id = NEXT_TAP.fetch_add(1, Ordering::Relaxed);
   let mut taps = registry.double_taps.borrow_mut();
   taps.push((id, plugin.to_owned(), handler));
   double_click::set_active(true);
   drop(taps);
   Function::new(ctx.clone(), move |ctx: Ctx<'js>| {
      if let Some(registry) = ctx.userdata::<Desktop<'js>>() {
         let mut taps = registry.double_taps.borrow_mut();
         taps.retain(|(held, ..)| *held != id);
         double_click::set_active(!taps.is_empty());
      }
   })
}

/// Runs the `rowDoubleTap` handlers for a double click on `message_id`, and
/// returns the message menu item one pressed with `ev.press`.
pub fn double_tap(engine: &Engine, message_id: u64) -> Option<String> {
   engine.with(|ctx| {
      let handlers = ctx
         .userdata::<Desktop<'_>>()?
         .double_taps
         .borrow()
         .iter()
         .map(|(_, plugin, handler)| (plugin.clone(), handler.clone()))
         .collect::<Vec<_>>();
      let pressed = Rc::new(RefCell::new(None::<String>));
      for (plugin, handler) in handlers {
         let ev = build_message_context(&ctx, message_id, 0, true).ok()?;
         let into = Rc::clone(&pressed);
         let press = Function::new(ctx.clone(), move |action: String| {
            let item = action.strip_prefix("message.actions.").unwrap_or(&action);
            *into.borrow_mut() = Some(item.to_owned());
         })
         .ok()?;
         ev.set("press", press).ok()?;
         if let Err(err) = handler.call::<_, Value<'_>>((ev,)).catch(&ctx) {
            log::error!("[{plugin}] onEvent rowDoubleTap: {err}");
         }
         if pressed.borrow().is_some() {
            break;
         }
      }
      pressed.take()
   })
}

fn drop_page_buttons(ctx: &Ctx<'_>, owner: u64) {
   if let Some(registry) = ctx.userdata::<Desktop<'_>>() {
      registry
         .page_buttons
         .borrow_mut()
         .retain(|_, cb| cb.page_id != owner);
   }
}

/// `phoenix.ui.toast`, as a banner named after the plugin.
fn toast(plugin: &str, message: &str) {
   if notices::show(Notice::plain(plugin, message, None)).is_some() {
      log::info!("[toast] {plugin}: {message}");
   } else {
      phoenix_ui_desktop::toast(message);
   }
}

/// `phoenix.ui.notify`, as a banner named after the plugin. Returns a function
/// that dismisses it.
fn notify<'js>(
   ctx: &Ctx<'js>,
   plugin: &str,
   options: &Object<'js>,
) -> rquickjs::Result<Function<'js>> {
   let title = options
      .get::<_, Option<String>>("title")?
      .unwrap_or_default();
   let body = options.get::<_, Option<String>>("body")?;
   let accent = options.get::<_, Option<f64>>("accent")?.map(to_argb);
   let duration = match options.get::<_, Option<f64>>("durationMs")? {
      Some(ms) if ms <= 0.0 => None,
      Some(ms) => Some(Duration::try_from_secs_f64(ms / 1000.0).unwrap_or(notices::DURATION)),
      None => Some(notices::DURATION),
   };
   let on_press = options.get::<_, Option<Function<'js>>>("onPress")?;
   let round = options.get::<_, Option<String>>("imageShape")?.as_deref() != Some("square");
   let picture = options
      .get::<_, Option<String>>("image")?
      .filter(|url| {
         let allowed =
            url.starts_with("https://") && phoenix_runtime::js::image_allowed(ctx, plugin, url);
         if !allowed {
            log::warn!(
               "[{plugin}] notify: no picture from {}",
               url_host(url).as_deref().unwrap_or("that URL")
            );
         }
         allowed
      })
      .map(|url| notices::Picture { url, round });
   let Some(id) = notices::show(Notice {
      source: plugin.to_owned(),
      title: title.clone(),
      body: body.clone(),
      accent,
      duration,
      pressable: on_press.is_some(),
      picture,
      actions: Vec::new(),
   }) else {
      phoenix_ui_desktop::notify(&title, body.as_deref());
      return noop_handle(ctx);
   };
   log::info!("[notify] {plugin}: {title}");
   if let Some(on_press) = on_press
      && let Some(registry) = ctx.userdata::<Desktop<'js>>()
   {
      let mut presses = registry.notices.borrow_mut();
      presses.retain(|shown, _| notices::is_shown(*shown));
      presses.insert(id, (plugin.to_owned(), on_press));
   }
   let dismiss = Function::new(ctx.clone(), move || notices::dismiss(id))?;
   dismiss.set(
      "close",
      Function::new(ctx.clone(), move || notices::dismiss(id))?,
   )?;
   Ok(dismiss)
}

/// Runs the `onPress` of banner `id`, whose Open button was pressed.
pub fn press_notice(id: u64) {
   let Some(engine) = phoenix_runtime::engine() else {
      return;
   };
   engine.with(|ctx| {
      let Some((plugin, on_press)) = ctx
         .userdata::<Desktop<'_>>()
         .and_then(|registry| registry.notices.borrow_mut().remove(&id))
      else {
         return;
      };
      if let Err(err) = on_press.call::<_, Value<'_>>(()).catch(&ctx) {
         log::error!("[{plugin}] notify onPress: {err}");
      }
   });
}

/// Wires desktop `phoenix.ui`, `phoenix.messages.onSend` / `onEmojiPick` /
/// `onStickerPick`, and `phoenix.commands` onto the plugin's API objects.
pub fn desktop_patch_api<'js>(
   ctx: &Ctx<'js>,
   plugin: &str,
   api: &Object<'js>,
   messages: &Object<'js>,
) -> rquickjs::Result<()> {
   let name = plugin.to_owned();
   messages.set(
      "onSend",
      Function::new(
         ctx.clone(),
         move |ctx: Ctx<'js>, function: Function<'js>| on_send(&ctx, &name, function),
      )?,
   )?;
   let name = plugin.to_owned();
   messages.set(
      "onEmojiPick",
      Function::new(
         ctx.clone(),
         move |ctx: Ctx<'js>, _function: Opt<Value<'js>>| on_emoji_pick(&ctx, &name),
      )?,
   )?;
   let name = plugin.to_owned();
   messages.set(
      "onStickerPick",
      Function::new(
         ctx.clone(),
         move |ctx: Ctx<'js>, function: Function<'js>| on_sticker_pick(&ctx, &name, function),
      )?,
   )?;
   api.set("commands", commands::object(ctx, plugin)?)?;
   api.set("fonts", crate::js::fonts::object(ctx, plugin)?)?;
   api.set("themes", crate::js::themes::object(ctx, plugin)?)?;
   api.set("spotify", spotify_object(ctx, plugin)?)?;
   api.set("ui", desktop_ui_object(ctx, plugin)?)
}

#[expect(
   clippy::too_many_lines,
   reason = "one binding per `phoenix.ui` function"
)]
pub fn desktop_ui_object<'js>(ctx: &Ctx<'js>, plugin: &str) -> rquickjs::Result<Object<'js>> {
   let ui = Object::new(ctx.clone())?;
   let toast_owner = plugin.to_owned();
   ui.set(
      "toast",
      Function::new(ctx.clone(), move |message: String| {
         toast(&toast_owner, &message);
      })?,
   )?;
   ui.set(
      "copy",
      Function::new(ctx.clone(), |ctx: Ctx<'js>, text: String| {
         phoenix_ui_desktop::copy(&text)
            .map_err(|err| Exception::throw_message(&ctx, &err.to_string()))
      })?,
   )?;
   let link_owner = plugin.to_owned();
   ui.set(
      "openUrl",
      Function::new(ctx.clone(), move |ctx: Ctx<'js>, url: String| {
         if !granted(&ctx, &link_owner).is_some_and(|permissions| permissions.link(&url)) {
            return Err(Exception::throw_message(
               &ctx,
               &format!(
                  "{}: links off Discord need http on the plugin's // @permissions line",
                  url_host(&url).as_deref().unwrap_or("openUrl")
               ),
            ));
         }
         phoenix_ui_desktop::open_url(&url)
            .map_err(|err| Exception::throw_message(&ctx, &err.to_string()))
      })?,
   )?;
   let notify_owner = plugin.to_owned();
   ui.set(
      "notify",
      Function::new(ctx.clone(), move |ctx: Ctx<'js>, options: Object<'js>| {
         notify(&ctx, &notify_owner, &options)
      })?,
   )?;

   let count_owner = plugin.to_owned();
   ui.set(
      "hideCount",
      Function::new(ctx.clone(), move |ctx: Ctx<'js>, name: String| {
         hide_count(&ctx, &count_owner, &name)
      })?,
   )?;

   let idle_owner = plugin.to_owned();
   ui.set(
      "disableCallIdle",
      Function::new(ctx.clone(), move |ctx: Ctx<'js>, name: String| {
         disable_call_idle(&ctx, &idle_owner, &name)
      })?,
   )?;

   let panel_owner = plugin.to_owned();
   ui.set(
      "addUserPanel",
      Function::new(ctx.clone(), move |ctx: Ctx<'js>, panel: Object<'js>| {
         add_user_panel(&ctx, &panel_owner, &panel)
      })?,
   )?;

   let view_owner = plugin.to_owned();
   ui.set(
      "patchView",
      Function::new(
         ctx.clone(),
         move |ctx: Ctx<'js>, name: String, patch: Object<'js>| {
            patch_view(&ctx, &view_owner, &name, &patch)
         },
      )?,
   )?;

   for (name, hold) in [
      ("unlockAvatarViewer", Hold::AvatarViewer),
      ("unlockStreamQuality", Hold::StreamQuality),
   ] {
      let owner = plugin.to_owned();
      ui.set(
         name,
         Function::new(ctx.clone(), move |ctx: Ctx<'js>| hold_handle(&ctx, &owner, hold))?,
      )?;
   }

   let owner = plugin.to_owned();
   ui.set(
      "addMessageAccessory",
      Function::new(ctx.clone(), move |ctx: Ctx<'js>, options: Object<'js>| {
         add_message_accessory(&ctx, &owner, &options)
      })?,
   )?;

   for place in [Place::Members, Place::Headers, Place::Channels] {
      let owner = plugin.to_owned();
      ui.set(
         api_name(place),
         Function::new(ctx.clone(), move |ctx: Ctx<'js>, options: Object<'js>| {
            add_decoration(&ctx, place, &owner, &options)
         })?,
      )?;
   }

   let tooltip_owner = plugin.to_owned();
   ui.set(
      "addServerTooltip",
      Function::new(ctx.clone(), move |ctx: Ctx<'js>, options: Object<'js>| {
         add_server_tooltip(&ctx, &tooltip_owner, &options)
      })?,
   )?;
   let rail_owner = plugin.to_owned();
   ui.set(
      "addServerListButton",
      Function::new(ctx.clone(), move |ctx: Ctx<'js>, options: Object<'js>| {
         add_server_list_button(&ctx, &rail_owner, &options)
      })?,
   )?;

   let action_owner = plugin.to_owned();
   ui.set(
      "addMessageAction",
      Function::new(ctx.clone(), move |ctx: Ctx<'js>, options: Object<'js>| {
         add_message_action(&ctx, &action_owner, &options)
      })?,
   )?;

   if context_menu::supports_target_menus() {
      let menu_owner = plugin.to_owned();
      ui.set(
         "addMenuAction",
         Function::new(ctx.clone(), move |ctx: Ctx<'js>, options: Object<'js>| {
            add_menu_action(&ctx, &menu_owner, &options)
         })?,
      )?;
   }

   let page_owner = plugin.to_owned();
   ui.set(
      "openPage",
      Function::new(ctx.clone(), move |ctx: Ctx<'js>, options: Object<'js>| {
         open_page(&ctx, &page_owner, &options)
      })?,
   )?;

   let tab_owner = plugin.to_owned();
   ui.set(
      "addProfileTab",
      Function::new(ctx.clone(), move |ctx: Ctx<'js>, options: Object<'js>| {
         add_profile_tab(&ctx, &tab_owner, &options)
      })?,
   )?;

   let hide_owner = plugin.to_owned();
   ui.set(
      "hide",
      Function::new(ctx.clone(), move |ctx: Ctx<'js>, id: String| {
         hide(&ctx, &hide_owner, &id)
      })?,
   )?;
   if sidebar::ready() {
      let collapse_owner = plugin.to_owned();
      ui.set(
         "collapseChannels",
         Function::new(ctx.clone(), move |ctx: Ctx<'js>| {
            collapse_channels(&ctx, &collapse_owner)
         })?,
      )?;
   }
   if forward::ready() {
      let stay_owner = plugin.to_owned();
      ui.set(
         "stayAfterForward",
         Function::new(ctx.clone(), move |ctx: Ctx<'js>| {
            stay_after_forward(&ctx, &stay_owner)
         })?,
      )?;
   }
   let shortcut_owner = plugin.to_owned();
   ui.set(
      "addShortcut",
      Function::new(ctx.clone(), move |ctx: Ctx<'js>, options: Object<'js>| {
         add_shortcut(&ctx, &shortcut_owner, &options)
      })?,
   )?;
   let event_owner = plugin.to_owned();
   ui.set(
      "onEvent",
      Function::new(
         ctx.clone(),
         move |ctx: Ctx<'js>, event: String, handler: Function<'js>| {
            on_event(&ctx, &event_owner, &event, handler)
         },
      )?,
   )?;

   // Graceful no-op shims for remaining mobile UI-op surfaces so cross-platform
   // plugins load without throwing on desktop.
   let header_owner = plugin.to_owned();
   ui.set(
      "addHeaderButton",
      Function::new(ctx.clone(), move |ctx: Ctx<'js>, options: Object<'js>| {
         add_header_button(&ctx, &header_owner, &options)
      })?,
   )?;
   let composer_owner = plugin.to_owned();
   ui.set(
      "addComposerButton",
      Function::new(ctx.clone(), move |ctx: Ctx<'js>, options: Object<'js>| {
         add_composer_button(
            &ctx,
            &composer_owner,
            &options,
            composer::buttons::Place::Composer,
         )
      })?,
   )?;
   let account_owner = plugin.to_owned();
   ui.set(
      "addAccountButton",
      Function::new(ctx.clone(), move |ctx: Ctx<'js>, options: Object<'js>| {
         add_composer_button(
            &ctx,
            &account_owner,
            &options,
            composer::buttons::Place::Account,
         )
      })?,
   )?;
   for slot_fn in [
      "addProfileSection",
      "patchProps",
      "onNode",
      "mount",
      "dispatch",
      "update",
      "disableHaptics",
   ] {
      ui.set(
         slot_fn,
         Function::new(ctx.clone(), |ctx: Ctx<'js>| noop_handle(&ctx))?,
      )?;
   }
   for query_fn in ["find", "findDown"] {
      ui.set(
         query_fn,
         Function::new(ctx.clone(), |ctx: Ctx<'js>| rquickjs::Array::new(ctx))?,
      )?;
   }
   for nullable_fn in ["node", "root"] {
      ui.set(
         nullable_fn,
         Function::new(ctx.clone(), |ctx: Ctx<'js>| Value::new_null(ctx))?,
      )?;
   }
   let dialog_owner = plugin.to_owned();
   ui.set(
      "choose",
      Function::new(ctx.clone(), move |ctx: Ctx<'js>, options: Object<'js>| {
         choose_dialog(&ctx, &dialog_owner, &options)
      })?,
   )?;
   let sheet_owner = plugin.to_owned();
   ui.set(
      "showSheet",
      Function::new(ctx.clone(), move |ctx: Ctx<'js>, options: Object<'js>| {
         sheet_dialog(&ctx, &sheet_owner, &options)
      })?,
   )?;
   Ok(ui)
}

/// `phoenix.ui.choose` as a native Mana modal; the picked index, or -1 when it
/// was dismissed.
fn choose_dialog<'js>(
   ctx: &Ctx<'js>,
   plugin: &str,
   options: &Object<'js>,
) -> rquickjs::Result<rquickjs::Promise<'js>> {
   let title = options.get::<_, Option<String>>("title")?;
   let message = options.get::<_, Option<String>>("message")?;
   let items = parse_choice_options(options)?;
   if message.is_none() && items.is_empty() {
      return Err(Exception::throw_type(
         ctx,
         "choose needs options or a message",
      ));
   }
   let body = message.map(|text| ModalSection::Text { title: None, text });
   let title = title.unwrap_or_else(|| "Sunbird".to_owned());
   in_background(ctx, plugin, move || answer(title, body, items))
}

/// `phoenix.ui.showSheet` as a native Mana modal with the code viewer.
fn sheet_dialog<'js>(
   ctx: &Ctx<'js>,
   plugin: &str,
   options: &Object<'js>,
) -> rquickjs::Result<rquickjs::Promise<'js>> {
   let title = options.get::<_, Option<String>>("title")?;
   let text = options.get::<_, String>("text")?;
   let monospace = options
      .get::<_, Option<bool>>("monospace")?
      .unwrap_or_default();
   let highlight = options
      .get::<_, Option<bool>>("highlight")?
      .unwrap_or_default();
   let items = parse_choice_options(options)?;
   let body = ModalSection::Code {
      title: None,
      text,
      monospace,
      highlight,
   };
   let title = title.unwrap_or_else(|| "Sunbird".to_owned());
   in_background(ctx, plugin, move || answer(title, Some(body), items))
}

/// Opens a choose dialog and waits for the picked index, -1 when it is
/// dismissed or left open for ten minutes.
fn answer(
   title: String,
   body: Option<ModalSection>,
   items: Vec<modal::ChoiceOption>,
) -> Settlement {
   Settlement::Int(Ok(modal::ask(title, body, items, Duration::from_secs(600))))
}

fn parse_choice_options<'js>(options: &Object<'js>) -> rquickjs::Result<Vec<modal::ChoiceOption>> {
   Ok(options
      .get::<_, Option<Vec<Value<'js>>>>("options")?
      .unwrap_or_default()
      .into_iter()
      .filter_map(|option| {
         if let Some(label) = option.as_string() {
            return Some(modal::ChoiceOption {
               label:  label.to_string().ok()?,
               danger: false,
            });
         }
         let option = option.as_object()?;
         Some(modal::ChoiceOption {
            label:  option.get::<_, Option<String>>("label").ok().flatten()?,
            danger: option
               .get::<_, Option<bool>>("danger")
               .ok()
               .flatten()
               .unwrap_or_default(),
         })
      })
      .collect())
}

/// Runs a plugin command the message types out, then the
/// `phoenix.messages.onSend` hooks and slash commands, against the JSON payload
/// of an outgoing `POST /channels/<channel_id>/messages` request on desktop.
pub fn intercept_send_body(
   engine: Option<&Engine>,
   channel_id: &str,
   body: &[u8],
) -> RequestAction {
   let run_body = |ctx: Option<&Ctx<'_>>| {
      let hooked = ctx.is_some_and(|ctx| {
         ctx.userdata::<Registry<'_>>()
            .is_some_and(|registry| !registry.interceptors.borrow().is_empty())
      });
      let commanded = ctx.is_some_and(|ctx| {
         ctx.userdata::<Desktop<'_>>()
            .is_some_and(|registry| !registry.commands.borrow().is_empty())
      });
      if !hooked
         && !commanded
         && !phoenix_runtime::wasm_intercepts_sends()
         && !phoenix_runtime::wasm::commands::has_commands()
      {
         return RequestAction::Pass;
      }
      let Ok(mut payload) = serde_json::from_slice::<serde_json::Value>(body) else {
         return RequestAction::Pass;
      };
      let Some(original) = payload
         .get("content")
         .and_then(serde_json::Value::as_str)
         .map(str::to_owned)
      else {
         return RequestAction::Pass;
      };
      let typed = match commands::typed(&original) {
         Some((name, args)) => commands::run_any(ctx, name, Input::Typed(args), channel_id),
         None => Outcome::Unknown,
      };
      let value = match typed {
         Outcome::Unknown => original.clone(),
         Outcome::Nothing => return RequestAction::Drop,
         Outcome::Send(text) => text,
      };
      let value = match ctx {
         Some(ctx) => intercept_text(ctx, channel_id, value),
         None => Some(value),
      };
      let Some(value) = value.and_then(|value| phoenix_runtime::wasm_on_send(value, Some(channel_id)))
      else {
         return RequestAction::Drop;
      };
      if value == original {
         return RequestAction::Pass;
      }
      if let Some(obj) = payload.as_object_mut() {
         obj.insert("content".to_owned(), serde_json::Value::String(value));
      }
      serde_json::to_vec(&payload).map_or(RequestAction::Pass, RequestAction::Replace)
   };
   engine.map_or_else(|| run_body(None), |engine| engine.with(|ctx| run_body(Some(&ctx))))
}

/// The context `onSend` hooks and commands get for a message to `channel_id`.
pub fn send_context<'js>(ctx: &Ctx<'js>, channel_id: &str) -> rquickjs::Result<Object<'js>> {
   let argument = Object::new(ctx.clone())?;
   argument.set("channelId", channel_id)?;
   argument.set("currentUserId", Value::new_null(ctx.clone()))?;
   // Desktop shows a wasm command's reply the same way.
   argument.set(
      "reply",
      Function::new(ctx.clone(), |text: String| phoenix_runtime::toast(&text))?,
   )?;
   Ok(argument)
}

/// `text` after every `phoenix.messages.onSend` hook, or `None` when one
/// cancels the send.
pub fn intercept_text(ctx: &Ctx<'_>, channel_id: &str, text: String) -> Option<String> {
   let interceptors = ctx.userdata::<Registry<'_>>().map_or_default(|registry| {
      registry
         .interceptors
         .borrow()
         .iter()
         .map(|(_, plugin, function)| (plugin.clone(), function.clone()))
         .collect::<Vec<_>>()
   });
   if interceptors.is_empty() {
      return Some(text);
   }
   let argument = send_context(ctx, channel_id).ok()?;
   let mut value = text;
   for (plugin, function) in interceptors {
      restart_budget(ctx);
      match function
         .call::<_, Value<'_>>((value.clone(), argument.clone()))
         .catch(ctx)
      {
         Ok(result) if result.as_bool() == Some(false) => return None,
         Ok(result) => {
            if let Some(text) = result.as_string().and_then(|text| text.to_string().ok()) {
               value = text;
            }
         },
         Err(err) => log::error!("[{plugin}] onSend: {err}"),
      }
   }
   Some(value)
}

/// Counts the handler toward the emoji unlock. Desktop has no picker presses
/// to give it: the unlocked picker inserts the emoji itself.
fn on_emoji_pick<'js>(ctx: &Ctx<'js>, plugin: &str) -> rquickjs::Result<Function<'js>> {
   static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

   let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
   let registry = ctx
      .userdata::<Desktop<'js>>()
      .ok_or_else(|| Exception::throw_internal(ctx, "no registry"))?;
   registry
      .emoji_pickers
      .borrow_mut()
      .push((id, plugin.to_owned()));
   emoji::unlock(true);
   drop(registry);
   Function::new(ctx.clone(), move |ctx: Ctx<'js>| {
      if let Some(registry) = ctx.userdata::<Desktop<'js>>() {
         let mut pickers = registry.emoji_pickers.borrow_mut();
         pickers.retain(|(existing, _)| *existing != id);
         emoji::unlock(!pickers.is_empty());
      }
   })
}

fn on_sticker_pick<'js>(
   ctx: &Ctx<'js>,
   plugin: &str,
   function: Function<'js>,
) -> rquickjs::Result<Function<'js>> {
   static NEXT: AtomicU64 = AtomicU64::new(0);

   let id = NEXT.fetch_add(1, Ordering::Relaxed);
   let registry = ctx
      .userdata::<Desktop<'js>>()
      .ok_or_else(|| Exception::throw_internal(ctx, "no registry"))?;
   registry
      .sticker_pickers
      .borrow_mut()
      .push((id, plugin.to_owned(), function));
   sticker::set_active(true);
   drop(registry);
   Function::new(ctx.clone(), move |ctx: Ctx<'js>| {
      if let Some(registry) = ctx.userdata::<Desktop<'js>>() {
         let mut pickers = registry.sticker_pickers.borrow_mut();
         pickers.retain(|(existing, ..)| *existing != id);
         sticker::set_active(!pickers.is_empty());
      }
   })
}

/// Offers sticker `sticker_id`, chosen in `channel_id`, to the
/// `onStickerPick` handlers, and whether one took it.
pub fn pick_sticker(engine: &Engine, sticker_id: u64, channel_id: u64) -> bool {
   engine.with(|ctx| {
      let Some(registry) = ctx.userdata::<Desktop<'_>>() else {
         return false;
      };
      let handlers = registry
         .sticker_pickers
         .borrow()
         .iter()
         .map(|(_, plugin, handler)| (plugin.clone(), handler.clone()))
         .collect::<Vec<_>>();
      drop(registry);
      let Ok(context) = Object::new(ctx.clone()) else {
         return false;
      };
      let _ = context.set("channelId", channel_id.to_string());
      if let Ok(reply) = Function::new(ctx.clone(), String::new) {
         let _ = context.set("reply", reply);
      }
      let id = sticker_id.to_string();
      for (plugin, handler) in handlers {
         restart_budget(&ctx);
         match handler
            .call::<_, Value<'_>>((id.as_str(), context.clone()))
            .catch(&ctx)
         {
            Ok(taken) if taken.as_bool() == Some(true) => return true,
            Ok(_) => {},
            Err(err) => log::error!("[{plugin}] onStickerPick: {err}"),
         }
      }
      false
   })
}

/// `phoenix.ui.hideCount`, until the returned remover runs.
fn hide_count<'js>(ctx: &Ctx<'js>, plugin: &str, name: &str) -> rquickjs::Result<Function<'js>> {
   let count = name.parse::<Count>().map_err(|()| {
      Exception::throw_type(
         ctx,
         &format!("unknown count {name:?}, expected \"friendRequests\" or \"messageRequests\""),
      )
   })?;
   hold_handle(ctx, plugin, Hold::HiddenCount(count))
}

/// `phoenix.ui.disableCallIdle`, until the returned remover runs.
fn disable_call_idle<'js>(
   ctx: &Ctx<'js>,
   plugin: &str,
   name: &str,
) -> rquickjs::Result<Function<'js>> {
   let timer = name.parse::<Timer>().map_err(|()| {
      Exception::throw_type(
         ctx,
         &format!("unknown call idle timer {name:?}, expected \"dmCall\" or \"guildAfk\""),
      )
   })?;
   hold_handle(ctx, plugin, Hold::CallIdleOff(timer))
}

pub fn on_send<'js>(
   ctx: &Ctx<'js>,
   plugin: &str,
   function: Function<'js>,
) -> rquickjs::Result<Function<'js>> {
   static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

   let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
   let registry = ctx
      .userdata::<Registry<'js>>()
      .ok_or_else(|| Exception::throw_internal(ctx, "no registry"))?;
   registry
      .interceptors
      .borrow_mut()
      .push((id, plugin.to_owned(), function));
   drop(registry);
   Function::new(ctx.clone(), move |ctx: Ctx<'js>| {
      if let Some(registry) = ctx.userdata::<Registry<'js>>() {
         registry
            .interceptors
            .borrow_mut()
            .retain(|(existing, ..)| *existing != id);
      }
   })
}

#[cfg(test)]
mod tests {
   use std::collections::HashMap;

   use super::{
      PageLayout,
      assign_control_slots,
      resolve_anon_field_keys,
   };

   #[test]
   fn control_slots_reserve_retained_ids_before_new_controls() {
      let prev = HashMap::from([("id:A".to_owned(), 0)]);
      let (slots, next) = assign_control_slots(&prev, &["id:B".to_owned(), "id:A".to_owned()]);
      assert_eq!(slots, vec![1, 0]);
      assert_eq!(next.get("id:A"), Some(&0));
      assert_eq!(next.get("id:B"), Some(&1));
   }

   #[test]
   fn anonymous_field_keys_reset_when_layout_or_labels_change() {
      let initial_shape = vec![(0, "Name".to_owned())];
      let (keys0, gen0) = resolve_anon_field_keys(7, &PageLayout::default(), &initial_shape);
      assert_eq!(keys0, vec!["sunbird-js-7-anon-0"]);
      assert_eq!(gen0, 1);

      let prev = PageLayout {
         anon_shape: initial_shape.clone(),
         anon_keys: keys0.clone(),
         anon_gen: gen0,
         ..PageLayout::default()
      };
      // Unchanged position and label keeps the existing key and draft.
      let (same_keys, same_gen) = resolve_anon_field_keys(7, &prev, &initial_shape);
      assert_eq!(same_keys, keys0);
      assert_eq!(same_gen, gen0);

      // Inserting a new anonymous field ahead mints fresh keys for both so the
      // new field never inherits the previous occupant's draft.
      let inserted_shape = vec![(0, "City".to_owned()), (1, "Name".to_owned())];
      let (new_keys, new_gen) = resolve_anon_field_keys(7, &prev, &inserted_shape);
      assert_eq!(new_keys, vec!["sunbird-js-7-anon-1", "sunbird-js-7-anon-2"]);
      assert_eq!(new_gen, 3);
      assert!(!new_keys.contains(&keys0[0]));
   }
}
