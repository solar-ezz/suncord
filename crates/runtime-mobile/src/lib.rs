//! phoenix on Phoenix's mobile clients: the UI-op bridge, the settings pages
//! and the UI patches. Android adds JNI for HTTP, SQL and the installer, iOS
//! uses Foundation and a bundled SQLite.

#![cfg(any(target_os = "android", target_os = "ios"))]

mod bridge;
mod debug;
mod discord;
#[cfg(target_os = "android")] mod discord_update;
#[cfg(target_os = "android")] mod favorite_media;
#[cfg(target_os = "android")] mod fetch;
#[cfg(target_os = "android")] mod fonts;
#[cfg(target_os = "ios")] mod foundation;
mod host;
#[cfg(target_os = "android")] mod install;
mod js;
#[cfg(target_os = "android")] mod jvm;
#[cfg(target_os = "android")] mod loader;
mod patches;
mod picker;
mod settings;
mod socket;
#[cfg(target_os = "android")] mod staff;
#[cfg(target_os = "android")] mod store;

pub(crate) use phoenix_runtime::highlight;

#[cfg(target_os = "android")]
use std::sync::{
   Arc,
   Mutex,
   PoisonError,
};
use std::{
   ffi::c_void,
   path::{
      Path,
      PathBuf,
   },
   str::FromStr,
};

use phoenix_hook::image::Image;
#[cfg(target_os = "android")]
use phoenix_runtime::update::{
   Slot,
   Update,
};
use phoenix_runtime::{
   ButtonSpec,
   ChoiceSpec,
   Error,
   Here,
   Holding,
   MountBefore,
   MountNodeSpec,
   MountSlot,
   NodeInfo,
   NodeMatch,
   Notice,
   PageSpec,
   PatchTarget,
   PropPatchSpec,
   Platform,
   Plugin,
   Started,
   Tweak,
   UiRefusal,
   WasmAction,
   WasmDecorator,
   WasmTab,
   discord::{
      Authorization,
      DiscordError,
   },
   fetch::{
      FetchError,
      Request,
      Response,
   },
   permissions::{
      Permission,
      Permissions,
   },
   remote,
   store::{
      Rows,
      StoreError,
   },
};
#[cfg(target_os = "android")]
use phoenix_sigs::index::{
   Index,
   Isa,
};
use rquickjs::{
   Ctx,
   Object,
};

use crate::patches::banners::{
   self,
   BannerAction,
};

struct Mobile;

/// The index the emoji, staff and viewer star locators share, built by
/// whichever runs first and freed once all have, since it holds tens of MB.
#[cfg(target_os = "android")]
static INDEX: Mutex<(Option<Arc<Index<'static>>>, usize)> = Mutex::new((None, 0));

/// Runs `locate` on the shared index of `image`.
#[cfg(target_os = "android")]
fn with_index<T>(
   image: &'static Image<'static>,
   locate: impl FnOnce(&Index<'static>) -> phoenix_sigs::Found<T>,
) -> phoenix_sigs::Found<T> {
   const USERS: usize = 3;
   let index = {
      let mut shared = INDEX.lock().unwrap_or_else(PoisonError::into_inner);
      Arc::clone(
         shared
            .0
            .get_or_insert_with(|| Arc::new(Index::new(image, Isa::HOST))),
      )
   };
   let found = locate(&index);
   let mut shared = INDEX.lock().unwrap_or_else(PoisonError::into_inner);
   shared.1 += 1;
   if shared.1 >= USERS {
      shared.0 = None;
   }
   found
}

/// Starts phoenix inside Phoenix's mobile client.
pub fn start(home: PathBuf, bundled: Vec<Plugin>) -> Result<Started, Error> {
   phoenix_runtime::start(&Mobile, home, bundled)
}

/// Phoenix Unlock's green, for update banners.
pub(crate) const ACCENT: i64 = 0xFF23_A55A;

impl Platform for Mobile {
   fn send(&self, request: &Request) -> Result<Response, FetchError> {
      #[cfg(target_os = "android")]
      return fetch::send(request);
      #[cfg(target_os = "ios")]
      return foundation::send(request);
   }

   fn query(&self, database: &Path, sql: &str, args: &[String]) -> Result<Rows, StoreError> {
      #[cfg(target_os = "android")]
      return store::query(database, sql, args);
      #[cfg(target_os = "ios")]
      return phoenix_runtime::store::sqlite(database, sql, args);
   }

   fn discord(
      &self,
      method: &str,
      path: &str,
      headers: Vec<(String, String)>,
      body: Vec<u8>,
   ) -> Result<Response, DiscordError> {
      discord::send(method, path, headers, body)
   }

   fn authorize(&self, request: &Authorization) -> Result<String, DiscordError> {
      discord::authorize(request)
   }

   fn init(&self, ctx: &Ctx<'_>) -> rquickjs::Result<()> {
      ctx.store_userdata(js::Mobile::default())
         .map_err(|err| rquickjs::Exception::throw_internal(ctx, &err.to_string()))?;
      Ok(())
   }

   fn api<'js>(
      &self,
      ctx: &Ctx<'js>,
      plugin: &str,
      permissions: &Permissions,
      api: &Object<'js>,
      messages: &Object<'js>,
   ) -> rquickjs::Result<()> {
      js::messages::patch_api(ctx, plugin, permissions, api, messages)?;
      if permissions.allows(Permission::Hooks) {
         api.set("bridge", js::bridge::bridge_object(ctx)?)?;
      }
      Ok(())
   }

   fn unload(&self, ctx: &Ctx<'_>, plugin: &str) {
      js::unload(ctx, plugin);
   }

   #[cfg(target_os = "android")]
   fn staff(&self, image: &'static Image<'static>) {
      staff::start(image);
   }

   #[cfg(target_os = "ios")]
   fn staff(&self, _image: &'static Image<'static>) {}

   #[cfg(target_os = "android")]
   fn gateway(&self, store: *mut c_void) {
      bridge::jni::attach();
      // SAFETY: every registry handler takes the store state first, and this
      // runs inside one.
      unsafe { staff::apply(store) };
   }

   #[cfg(target_os = "ios")]
   fn gateway(&self, _store: *mut c_void) {}

   fn rewritten(&self, original: String, shown: String) {
      patches::remember_original(shown, original);
   }

   #[cfg(target_os = "android")]
   fn before_plugins(&self, home: &Path) {
      phoenix_runtime::update::adopt_staged(home, &home.join("plugins"));
   }

   #[cfg(target_os = "ios")]
   fn before_plugins(&self, _home: &Path) {
      if let Some(state) = phoenix_runtime::state() {
         bridge::ios::start(&state.image);
      }
   }

   fn started(&self, _first_run: bool, _plugins: &[String]) {
      // The shell is a saved setting here, so it comes back on at launch.
      phoenix_runtime::remote::ensure_started();
      #[cfg(target_os = "android")]
      if let Some(state) = phoenix_runtime::state() {
         loader::forget_update(&state.files_dir());
      }
      std::thread::spawn(|| {
         if let Err(err) = host::load() {
            log::error!("host names: {err}");
         }
      });
      settings::start();
      patches::start();
      patches::commands::add_command(patches::commands::Command {
         name:        phoenix_runtime::debug::COMMAND.to_owned(),
         description: phoenix_runtime::debug::DESCRIPTION.to_owned(),
         icon:        None,
         plugin:      "Sunbird".to_owned(),
      });
      bridge::install(Box::new(socket::Socket));
   }

   fn refresh(&self) {
      settings::refresh();
   }

   fn logged(&self, target: &str) {
      // A warning from refreshing the page would refresh it again, forever.
      if !target.starts_with(concat!(module_path!(), "::settings")) {
         settings::log_changed();
      }
   }

   fn toast(&self, message: &str) {
      let _ = picker::toast(message);
   }

   fn banner(
      &self,
      _plugin: &str,
      title: &str,
      body: Option<&str>,
      sticky: bool,
      _picture: Option<phoenix_runtime::BannerPicture<'_>>,
   ) {
      patches::banners::show_banner(
         title.to_owned(),
         body.map(str::to_owned),
         None,
         None,
         if sticky { 0 } else { 5000 },
         patches::banners::BannerAction::None,
      );
   }

   fn here(&self) -> Here {
      patches::here()
   }

   fn take(&self, plugin: &str, tweak: Tweak) -> Result<Holding, UiRefusal> {
      match tweak {
         Tweak::NoHaptics => Ok(Holding::Tweak(bridge::disable_haptics(plugin.to_owned()))),
         #[cfg(target_os = "android")]
         Tweak::FavoriteMedia => favorite_media::take().map(Holding::Tweak),
         #[cfg(not(target_os = "android"))]
         Tweak::FavoriteMedia => Err(UiRefusal::NotOnThisPlatform),
         Tweak::HideFriendRequestCount
         | Tweak::HideMessageRequestCount
         | Tweak::KeepDmCalls
         | Tweak::NoAfkMove
         | Tweak::SaveAvatars
         | Tweak::CollapseChannels
         | Tweak::ExpandProfileRoles
         | Tweak::StayAfterForward
         | Tweak::QuickReactions(_)
         | Tweak::SpotifyKeepPlayingInVoice
         | Tweak::SpotifyKeepActivityWhenIdle
         | Tweak::UnlockStreamQuality
         | Tweak::WheelLineHeight => Err(UiRefusal::NotOnThisPlatform),
      }
   }

   fn hide(&self, plugin: &str, id: &str) -> Result<Holding, UiRefusal> {
      Ok(Holding::Hidden(patches::hidden::hide(plugin.to_owned(), id.to_owned())))
   }

   fn let_go(&self, holding: Holding) {
      match holding {
         #[cfg(target_os = "android")]
         Holding::Tweak(id) if favorite_media::release(id) => {},
         Holding::Tweak(id) => bridge::enable_haptics(id),
         Holding::Hidden(id) => patches::hidden::unhide(id),
      }
   }

   fn pickers(&self, picker: phoenix_runtime::Picker, on: bool) {
      patches::set_wasm_picker(picker, on);
   }

   fn double_taps(&self, on: bool) -> Result<(), UiRefusal> {
      patches::double_tap::set(on);
      Ok(())
   }

   #[cfg(target_os = "android")]
   fn import_font(&self, plugin: &str) -> Result<bool, phoenix_runtime::LookError> {
      fonts::import(plugin).map_err(phoenix_runtime::LookError::Failed)
   }

   #[cfg(target_os = "android")]
   fn set_face(
      &self,
      plugin: &str,
      face: phoenix_runtime::Face,
   ) -> Result<(), phoenix_runtime::LookError> {
      let face = match face {
         phoenix_runtime::Face::Discord => return Ok(()),
         phoenix_runtime::Face::System => fonts::Face::System,
         phoenix_runtime::Face::Imported => fonts::Face::Imported,
      };
      fonts::apply(plugin, face).map_err(phoenix_runtime::LookError::Failed)
   }

   #[cfg(target_os = "android")]
   fn restart(&self) -> Result<(), phoenix_runtime::LookError> {
      install::restart().map_err(phoenix_runtime::LookError::Failed)
   }

   fn copy(&self, text: &str) -> Result<(), UiRefusal> {
      picker::copy(text).map_err(|err| {
         log::warn!("copy: {err}");
         UiRefusal::Failed
      })
   }

   fn open_url(&self, url: &str) -> Result<(), UiRefusal> {
      picker::open(url).map_err(|err| {
         log::warn!("open {url}: {err}");
         UiRefusal::Failed
      })
   }

   fn notify(&self, notice: Notice<'_>) {
      match notice {
         Notice::UpdateAvailable(update) => {
            // The IPA is signed, so iOS takes a new loader only from a
            // reinstall, and applying one in-app can only say so.
            let action = if cfg!(target_os = "ios") && update.loader.is_some() {
               BannerAction::OpenSite
            } else {
               BannerAction::ApplyUpdate
            };
            let body = update.loader.as_ref().map_or_else(
               || {
                  format!(
                     "Updated plugins: {}, tap to update now",
                     update.plugins.join(", ")
                  )
               },
               |version| {
                  if cfg!(target_os = "ios") {
                     format!("Build {version}, patch a new IPA on the site")
                  } else {
                     format!("Build {version}, tap to update in-app")
                  }
               },
            );
            banners::show_banner(
               "Sunbird update available".to_owned(),
               Some(body),
               Some("res://ic_mana_puzzle_piece_retry".to_owned()),
               Some(ACCENT),
               8000,
               action,
            );
         },
         Notice::PluginsUpdated(names) => {
            banners::show_banner(
               "Plugins updated".to_owned(),
               Some(format!("Reloaded: {}", names.join(", "))),
               Some("res://ic_mana_checkmark_large".to_owned()),
               Some(ACCENT),
               4500,
               BannerAction::None,
            );
         },
      }
   }

   #[cfg(target_os = "android")]
   fn updates_loader(&self) -> bool {
      true
   }

   #[cfg(target_os = "ios")]
   fn loader_update_hint(&self) -> &'static str {
      "patch a new IPA on sunbird.tools and install it over this one"
   }

   #[cfg(target_os = "android")]
   fn update_loader(&self, slot: Slot, version: &str, update: &Update) {
      loader::install(slot, version, update);
   }

   fn route(&self, request: &remote::Request) -> Option<remote::Reply> {
      debug::route(request)
   }

   fn routes(&self) -> &'static str {
      debug::ROUTES
   }

   fn about(&self) -> Vec<(&'static str, String)> {
      #[cfg(target_os = "android")]
      {
         let property = |name| discord_update::property(name).unwrap_or_default();
         vec![
            (
               "System",
               format!(
                  "Android {} (SDK {}, {})",
                  property(c"ro.build.version.release"),
                  property(c"ro.build.version.sdk"),
                  property(c"ro.product.cpu.abi"),
               ),
            ),
            (
               "Device",
               format!(
                  "{} {}",
                  property(c"ro.product.manufacturer"),
                  property(c"ro.product.model")
               ),
            ),
            (
               "Discord",
               discord_update::running().unwrap_or_else(|| "unknown".to_owned()),
            ),
         ]
      }
      #[cfg(not(target_os = "android"))]
      vec![("System", format!("iOS ({})", std::env::consts::ARCH))]
   }

   fn mount_button(
      &self,
      plugin: &str,
      slot: MountSlot,
      id: u64,
      button: &ButtonSpec,
   ) -> Result<(), UiRefusal> {
      patches::wasm::mount_button(plugin, slot, id, button)
   }

   fn update_button(&self, id: u64, button: &ButtonSpec) {
      patches::wasm::update_mounted(id, button);
   }

   fn unmount(&self, id: u64) {
      patches::wasm::unmount(id);
   }

   fn open_page(&self, id: u64, page: &PageSpec) -> Result<(), UiRefusal> {
      patches::tree::open(id, page);
      Ok(())
   }

   fn update_page(&self, id: u64, page: &PageSpec) {
      patches::tree::update(id, page);
   }

   fn close_page(&self, id: u64) {
      patches::tree::close(id);
   }

   fn find(&self, matched: &NodeMatch) -> Vec<i32> {
      patches::nodes::find_nodes(&matched.clone().into())
   }

   fn find_down(&self, root: i32, matched: &NodeMatch, max_depth: usize) -> Option<i32> {
      patches::nodes::find_down(root, &matched.clone().into(), max_depth)
   }

   fn node(&self, id: i32) -> Option<NodeInfo> {
      patches::nodes::node_info(id).map(Into::into)
   }

   fn root(&self) -> Option<i32> {
      patches::root_id()
   }

   fn patch_props(&self, plugin: &str, spec: &PropPatchSpec) -> Result<u64, UiRefusal> {
      let props = crate::js::wire::json_to_props(
         &serde_json::from_str(&spec.props).map_err(|_| UiRefusal::Failed)?,
      )
      .map_err(|_| UiRefusal::Failed)?;
      let target = match spec.target {
         PatchTarget::Node => patches::props::PatchTarget::Node,
         PatchTarget::Sheet => patches::props::PatchTarget::Sheet,
         PatchTarget::List => patches::props::PatchTarget::List,
      };
      Ok(patches::props::add_prop_patch(
         plugin.to_owned(),
         spec.matcher.clone().into(),
         target,
         props,
         spec.add_on.clone(),
         spec.once,
         spec.timeout_ms
            .map(|ms| std::time::Duration::from_millis(u64::from(ms))),
      ))
   }

   fn remove_prop_patch(&self, id: u64) {
      patches::props::remove_prop_patch(id);
   }

   fn update_node(&self, id: i32, props: &str) -> Result<(), UiRefusal> {
      let props = crate::js::wire::json_to_props(
         &serde_json::from_str(props).map_err(|_| UiRefusal::Failed)?,
      )
      .map_err(|_| UiRefusal::Failed)?;
      patches::nodes::update_node(id, props);
      Ok(())
   }

   fn dispatch_view(&self, id: i32, event: &str, payload: &str) -> bool {
      let Ok(event) = phoenix_ui_mobile::Prop::from_str(event) else {
         return false;
      };
      let Some(payload) = serde_json::from_str(payload).ok() else {
         return false;
      };
      let Ok(payload) = crate::js::wire::json_to_wire(&payload) else {
         return false;
      };
      patches::events::dispatch_event(id, event.key(), &payload)
   }

   fn mount_raw(
      &self,
      id: u64,
      parent: Option<i32>,
      before: MountBefore,
      node: &MountNodeSpec,
   ) -> Result<(), UiRefusal> {
      fn spec(node: &MountNodeSpec) -> Result<patches::mount::MountNode, UiRefusal> {
         let mut props = crate::js::wire::json_to_props(
            &serde_json::from_str(&node.props).map_err(|_| UiRefusal::Failed)?,
         )
         .map_err(|_| UiRefusal::Failed)?;
         if node.press.is_some() {
            let mut on = props
               .iter()
               .find(|(key, _)| *key == phoenix_ui_mobile::Prop::ON)
               .and_then(|(_, value)| match value {
                  phoenix_wire::Value::Arr(items) => Some(items.clone()),
                  _ => None,
               })
               .unwrap_or_default();
            if !on.iter().any(|item| item.as_str() == Some("press")) {
               on.push(phoenix_wire::Value::Str("press".to_owned()));
               phoenix_ui_mobile::set_prop(
                  &mut props,
                  phoenix_ui_mobile::Prop::ON,
                  Some(phoenix_wire::Value::Arr(on)),
               );
            }
         }
         Ok(patches::mount::MountNode {
            kind: node.kind.clone().into(),
            props,
            kids: node
               .children
               .iter()
               .map(spec)
               .collect::<Result<_, _>>()?,
            on_press: node.press,
            on_dismiss: None,
         })
      }
      let id = u32::try_from(id).map_err(|_| UiRefusal::Failed)?;
      let before = match before {
         MountBefore::Start => patches::mount::MountBefore::Start,
         MountBefore::End => patches::mount::MountBefore::End,
         MountBefore::Before(node) => patches::mount::MountBefore::Node(node),
      };
      patches::mount::mount(id, parent, before, spec(node)?);
      Ok(())
   }

   fn unmount_raw(&self, id: u64) {
      if let Ok(id) = u32::try_from(id) {
         patches::mount::unmount(id);
      }
   }

   fn invoke_host(
      &self,
      module: u16,
      method: u16,
      args: &str,
      body: Option<&str>,
   ) -> bool {
      let Some(args) = serde_json::from_str(args).ok() else {
         return false;
      };
      let Ok(args) = crate::js::wire::json_to_wire(&args) else {
         return false;
      };
      let call = phoenix_wire::HostCall {
         module,
         method,
         args,
         body: body.map_or_else(Vec::new, |body| body.as_bytes().to_vec()),
      };
      crate::bridge::invoke(&call.encode())
   }

   fn choose(
      &self,
      title: Option<&str>,
      message: Option<&str>,
      options: &[ChoiceSpec],
   ) -> Result<Option<u32>, UiRefusal> {
      patches::wasm::choose(title, message, options)
   }

   fn action_added(&self, action: &WasmAction) {
      patches::wasm::action_added(action);
   }

   fn action_removed(&self, action: &WasmAction) {
      patches::wasm::action_removed(action);
   }

   fn decorator_added(&self, decorator: &WasmDecorator) {
      patches::wasm::decorator_added(decorator);
   }

   fn decorator_removed(&self, decorator: &WasmDecorator) {
      patches::wasm::decorator_removed(decorator);
   }

   fn tab_added(&self, tab: &WasmTab) -> Result<(), UiRefusal> {
      patches::wasm::tab_added(tab);
      Ok(())
   }

   fn tab_removed(&self, tab: &WasmTab) {
      patches::wasm::tab_removed(tab);
   }

   fn show_tab(
      &self,
      tab: &WasmTab,
      user: u64,
      id: u64,
      page: &PageSpec,
   ) -> Result<(), UiRefusal> {
      let contribution =
         patches::wasm::tab_contribution(tab.id).ok_or(UiRefusal::NotOnThisPlatform)?;
      patches::tree::show_tab(contribution, user, id, page);
      Ok(())
   }

   fn redecorate(&self, decorator: &WasmDecorator, id: Option<u64>) {
      patches::wasm::redecorate(decorator, id);
   }
}
