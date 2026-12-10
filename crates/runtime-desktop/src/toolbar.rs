//! Plugin buttons in the channel header toolbar, for
//! `phoenix.ui.addHeaderButton`.
//!
//! The toolbar's member list button is built by Discord's own icon button
//! builder and added with `append`. Building the member list button hands
//! [`button_detour`] the `App`, and the next `append` on that thread adds it,
//! after which [`append_detour`] builds each plugin button the same way, with
//! a click handler of ours, and adds it after. The toolbar has no member list
//! button where Discord shows no member list, and plugin buttons follow it
//! there.

use std::{
   cell::Cell,
   ffi::c_void,
   ptr,
   sync::{
      OnceLock,
      PoisonError,
      RwLock,
      atomic::{
         AtomicBool,
         AtomicUsize,
         Ordering,
      },
      mpsc,
   },
};

use phoenix_hook::image::Image;
use phoenix_sigs::{
   layout,
   locate::channel,
};

use crate::gpui::{
   self,
   RcFnVtbl,
   Scratch,
   SharedString,
};

/// `button(out, id, id_len, icon, tooltip, selected, _, cx) -> out`.
type ButtonFn = unsafe extern "C" fn(
   *mut u8,
   *const u8,
   usize,
   u32,
   *mut SharedString,
   u8,
   u8,
   *mut c_void,
) -> *mut u8;
/// `append(out, &mut toolbar, &mut button) -> out`.
type AppendFn = unsafe extern "C" fn(*mut u8, *mut u8, *mut u8) -> *mut u8;

/// Accent highlight used when a custom GPUI header button has `selected: true`
/// without an explicit `tint`.
const SELECTED_ACCENT: u32 = 0xFF58_65F2;
/// Translucent pill background applied when a custom GPUI header button has
/// `selected: true`, so selection remains visible alongside a configured `tint`.
const SELECTED_BG: u32 = 0x2E58_65F2;

/// A plugin's header button, as drawn.
#[derive(Clone)]
pub struct HeaderButton {
   pub id:               u64,
   pub icon:             u16,
   /// Registered custom SVG path, drawn via `push_any` instead of a Mana preset.
   pub svg:              Option<&'static str>,
   /// Resolved `icons/<Name>.svg` asset path for Mana icons when tinted.
   pub mana_svg:         Option<&'static str>,
   /// Optional ARGB tint for custom SVG and tinted Mana header buttons.
   pub tint:             Option<u32>,
   /// Active highlight state for header buttons.
   pub selected:         bool,
   /// Whether the button handles right-clicks (routes through GPUI mouse listener).
   pub has_context_menu: bool,
   pub label:            String,
   pub priority:         i32,
   /// Element id, `sunbird-header-{id}`.
   element:              &'static str,
}

static BUTTON: OnceLock<ButtonFn> = OnceLock::new();
static APPEND: OnceLock<AppendFn> = OnceLock::new();
static TOOLBAR_IS_DIV: AtomicBool = AtomicBool::new(false);
static MEMBERS_ID: AtomicUsize = AtomicUsize::new(0);
static ON_CLICK: AtomicUsize = AtomicUsize::new(0);
static TOOLBAR_SIZE: AtomicUsize = AtomicUsize::new(0);
static READY: AtomicBool = AtomicBool::new(false);
static BUTTONS: RwLock<Vec<HeaderButton>> = RwLock::new(Vec::new());
static WORKER: OnceLock<mpsc::Sender<(u64, bool)>> = OnceLock::new();

thread_local! {
   /// The `App` the member list button was built with, until it is added.
   static APP: Cell<usize> = const { Cell::new(0) };
}

static CLICK_VTBL: RcFnVtbl = RcFnVtbl {
   drop_in_place: ptr::null(),
   size:          size_of::<u64>(),
   align:         align_of::<u64>(),
   call_once:     on_click as *const c_void,
   call_mut:      on_click as *const c_void,
   call:          on_click as *const c_void,
   extra:         ptr::null(),
};

static MOUSE_VTBL: RcFnVtbl = RcFnVtbl::zst(on_mouse_down as *const c_void);

/// Right-click-only listener attached to a wrapper `Div` around a native Mana
/// toolbar button so the native button keeps its icon, tooltip, selected state,
/// and left-click handler while `onContextMenu` still fires on right-click.
static RIGHT_VTBL: RcFnVtbl = RcFnVtbl::zst(on_right_mouse_down as *const c_void);

/// Hooks the toolbar icon button builder and `append` from
/// [`crate::prepare`], before Discord's threads run.
pub fn install(image: &Image<'static>, ix: &crate::located::LazyIndex<'_>) {
   let found =
      match crate::located::get("channel::channel_toolbar", || channel::channel_toolbar(ix)) {
         Ok(found) => found,
         Err(err) => {
            log::warn!("header buttons: {err}, none are drawn");
            return;
         },
      };
   MEMBERS_ID.store(found.members_id, Ordering::Release);
   ON_CLICK.store(found.on_click, Ordering::Release);
   TOOLBAR_SIZE.store(found.toolbar_size, Ordering::Release);
   let is_div = gpui::div_push_any_info().is_some_and(|(div_size, div_children, push_addr)| {
      crate::located::get("channel::toolbar_is_div", || {
         Ok(channel::toolbar_is_div(
            ix,
            found.append,
            found.toolbar_size,
            div_size,
            div_children,
            push_addr,
         ))
      })
      .unwrap_or(false)
   });
   TOOLBAR_IS_DIV.store(is_div, Ordering::Release);
   if is_div {
      log::info!("header buttons: verified toolbar Div push path");
   } else {
      log::warn!(
         "header buttons: toolbar Div push unavailable, custom SVG, tint, and onContextMenu \
          header buttons fall back to native Mana buttons"
      );
   }
   let hooked = hook(
      image,
      &BUTTON,
      found.button,
      button_detour as *const () as usize,
   ) && hook(
      image,
      &APPEND,
      found.append,
      append_detour as *const () as usize,
   );
   READY.store(hooked, Ordering::Release);
}

/// Hooks `target` with `detour` and stores its original in `slot`.
fn hook<F: Copy>(image: &Image<'static>, slot: &OnceLock<F>, target: usize, detour: usize) -> bool {
   // SAFETY: runs from `prepare` before Discord's threads; each detour has its
   // target's signature as `F`, the return slot first, and waits for `slot`
   // before it calls the original.
   let Some(original) = (unsafe { crate::hook_sret::<F>(image, target, detour, "header buttons") })
   else {
      return false;
   };
   let _ = slot.set(original);
   log::info!("header buttons: hooked @ {target:#x}");
   true
}

/// Whether header buttons can be drawn on this build.
pub fn ready() -> bool {
   READY.load(Ordering::Acquire)
}

/// Whether custom GPUI header buttons (`onContextMenu` wrapper, SVG/tint) can
/// be appended and have left/right clicks distinguished on this build.
pub fn supports_custom() -> bool {
   TOOLBAR_IS_DIV.load(Ordering::Acquire)
      && crate::modal::supports_mouse_buttons()
      && gpui::supports_push_any()
}

/// Whether SVG-rendered header buttons (inline SVG or tinted Mana icons) can
/// be drawn on this build without falling back to native Mana buttons. Labeled
/// custom cells also require `Clickable` tooltips so hovering still shows the
/// button label.
pub fn supports_svg_custom(labeled: bool) -> bool {
   supports_custom()
      && gpui::supports_svg()
      && (!labeled || crate::composer::buttons::supports_tooltips())
}

/// Configuration for [`set`].
#[derive(Clone)]
pub struct HeaderButtonConfig {
   pub icon:             u16,
   pub svg:              Option<&'static str>,
   pub mana_svg:         Option<&'static str>,
   pub tint:             Option<u32>,
   pub selected:         bool,
   pub has_context_menu: bool,
   pub label:            String,
   pub priority:         i32,
}

/// Draws `id`'s button with `config`, or changes it.
pub fn set(id: u64, config: HeaderButtonConfig) {
   let mut buttons = BUTTONS.write().unwrap_or_else(PoisonError::into_inner);
   match buttons.iter_mut().find(|button| button.id == id) {
      Some(button) => {
         button.icon = config.icon;
         button.svg = config.svg;
         button.mana_svg = config.mana_svg;
         button.tint = config.tint;
         button.selected = config.selected;
         button.has_context_menu = config.has_context_menu;
         button.label = config.label;
         button.priority = config.priority;
      },
      None => {
         buttons.push(HeaderButton {
            id,
            icon: config.icon,
            svg: config.svg,
            mana_svg: config.mana_svg,
            tint: config.tint,
            selected: config.selected,
            has_context_menu: config.has_context_menu,
            label: config.label,
            priority: config.priority,
            element: gpui::intern_str(&format!("sunbird-header-{id}")),
         });
      },
   }
   buttons.sort_by_key(|button| button.priority);
   drop(buttons);
   crate::accessories::invalidate_discord_windows();
}

/// The button `id` draws, if any.
pub fn get(id: u64) -> Option<HeaderButton> {
   BUTTONS
      .read()
      .unwrap_or_else(PoisonError::into_inner)
      .iter()
      .find(|button| button.id == id)
      .cloned()
}

/// Stops drawing `id`'s button.
pub fn remove(id: u64) {
   BUTTONS
      .write()
      .unwrap_or_else(PoisonError::into_inner)
      .retain(|button| button.id != id);
   crate::accessories::invalidate_discord_windows();
}

unsafe extern "C" fn button_detour(
   out: *mut u8,
   id: *const u8,
   id_len: usize,
   icon: u32,
   tooltip: *mut SharedString,
   selected: u8,
   flag: u8,
   cx: *mut c_void,
) -> *mut u8 {
   if id as usize == MEMBERS_ID.load(Ordering::Acquire) {
      APP.set(cx as usize);
   }
   let button = *BUTTON.wait();
   // SAFETY: forwards the builder's own arguments.
   unsafe { button(out, id, id_len, icon, tooltip, selected, flag, cx) }
}

unsafe extern "C" fn append_detour(out: *mut u8, toolbar: *mut u8, button: *mut u8) -> *mut u8 {
   let append = *APPEND.wait();
   // SAFETY: forwards the append's own arguments.
   let toolbar = unsafe { append(out, toolbar, button) };
   let cx = APP.replace(0);
   if cx == 0 || toolbar.is_null() || !ready() {
      return toolbar;
   }
   let buttons = BUTTONS
      .read()
      .unwrap_or_else(PoisonError::into_inner)
      .clone();
   for button in &buttons {
      let _ = std::panic::catch_unwind(|| add(toolbar, button, cx as *mut c_void));
   }
   toolbar
}

/// Builds `button` like the member list button and adds it to `toolbar`,
/// which `append` pushes into in place before moving it to a separate return
/// slot. Custom SVG icons and tinted Mana icons go through `push_any` as a
/// styled GPUI icon button; untinted Mana icons keep native button rendering
/// (wrapped in a right-click-listening `Div` when `onContextMenu` is set and
/// mouse-button decoding is available).
fn add(toolbar: *mut u8, button: &HeaderButton, cx: *mut c_void) {
   let custom_tint = button
      .tint
      .or_else(|| button.selected.then_some(SELECTED_ACCENT));
   let custom_icon = button.svg.or_else(|| button.tint.and(button.mana_svg));
   if custom_icon.is_some()
      && supports_svg_custom(!button.label.is_empty())
      && let Some(mut cell) = crate::composer::buttons::styled_icon_button(
         custom_icon,
         &button.label,
         custom_tint,
         0.25,
         1.25,
         button.id as *mut u8,
         &MOUSE_VTBL,
      )
   {
      if button.selected {
         let pill_bg = button
            .tint
            .map_or(SELECTED_BG, |tint| (tint & 0x00FF_FFFF) | 0x2E00_0000);
         gpui::style_div(&mut cell, |s| {
            s.solid_background(gpui::argb_to_hsla(pill_bg));
            s.lengths(&s.at.corner_radii, gpui::gpui_px(4.0));
         });
      }
      if let Some(mut elem) = crate::composer::buttons::tooltip_element(
         cell,
         &button.label,
         button.id,
         "sunbird-header",
         true,
      )
      // SAFETY: `TOOLBAR_IS_DIV` verified that `toolbar` is a live GPUI `Div`
      // matching `gpui`'s layout, and `push_any_div_ptr` moves `elem` into it.
      && unsafe { gpui::push_any_div_ptr(toolbar, &mut elem) }
      {
         return;
      }
   }
   let (Some(build), Some(append)) = (BUTTON.get(), APPEND.get()) else {
      return;
   };
   let on_click = ON_CLICK.load(Ordering::Acquire);
   let toolbar_size = TOOLBAR_SIZE.load(Ordering::Acquire);
   let mut raw = Scratch::<{ layout::SCRATCH_CAP }>::zeroed();
   let mut tooltip = SharedString::from_str(&button.label);
   // SAFETY: Discord's builder with the member list button's argument
   // shapes; it moves `tooltip` into the button and writes at most the
   // decoded button size, which fits `raw`.
   unsafe {
      build(
         raw.as_mut_ptr(),
         button.element.as_ptr(),
         button.element.len(),
         u32::from(button.icon),
         &raw mut tooltip,
         u8::from(button.selected),
         0,
         cx,
      );
   }
   // `tooltip` now belongs to the button, which has no Drop of ours to run.
   // SAFETY: `on_click` is inside the decoded button, which `raw` holds.
   let handler = unsafe {
      raw.as_mut_ptr()
         .add(on_click)
         .cast::<usize>()
         .read_unaligned()
   };
   // Leave ownership with the native button if it already has a handler.
   if handler == 0
      && let Some(rc) = gpui::alloc_rc_u64(button.id)
   {
      raw.put(on_click, [rc as usize, ptr::from_ref(&CLICK_VTBL) as usize]);
   }
   if button.has_context_menu
      && supports_custom()
      && let Some(mut wrap) = gpui::raw_div()
   {
      let mut wrapped = gpui::RawDiv::zeroed();
      // SAFETY: `TOOLBAR_IS_DIV` verified that `toolbar` has `gpui`'s exact
      // `Div` layout, so `append` moves the native button into `wrapped`, and
      // `div_any` + `push_any_div_ptr` moves `wrapped` into `toolbar`.
      unsafe { append(wrapped.as_mut_ptr(), wrap.as_mut_ptr(), raw.as_mut_ptr()) };
      crate::modal::listen_mouse_down(&mut wrapped, button.id as *mut u8, &RIGHT_VTBL);
      if let Some(mut elem) = gpui::div_any(wrapped) {
         // SAFETY: `toolbar` is the live GPUI `Div` `append` just returned.
         let _ = unsafe { gpui::push_any_div_ptr(toolbar, &mut elem) };
      }
      return;
   }
   let mut out = Scratch::<{ layout::SCRATCH_CAP }>::zeroed();
   // SAFETY: `toolbar` is the live toolbar `append` just returned, and `raw`
   // holds a whole button, which `append` moves out of.
   unsafe {
      append(out.as_mut_ptr(), toolbar, raw.as_mut_ptr());
      ptr::copy_nonoverlapping(out.as_mut_ptr(), toolbar, toolbar_size);
   }
}

/// The `Fn::call` slot of the click handler, shaped like Sunbird's own
/// buttons' (`gpui::button_callback`).
unsafe extern "C" fn on_click(
   data: *const u64,
   _event: *const c_void,
   _window: *mut c_void,
   _app: *mut c_void,
) {
   if data.is_null() {
      return;
   }
   // SAFETY: `data` is the `u64` in the `RcBox` `add` made.
   let id = unsafe { data.read() };
   let _ = worker().send((id, false));
}

/// Rust ABI like the `Fn::call` slot it fills, see `modal::scrim_press`.
unsafe fn on_mouse_down(
   data: *const u8,
   event: *mut u8,
   phase: u8,
   hitbox: *const c_void,
   window: *const c_void,
   _app: *mut u8,
) {
   let _ = std::panic::catch_unwind(|| {
      if phase != crate::modal::PHASE_BUBBLE || !crate::modal::hovered(hitbox, window) {
         return;
      }
      // SAFETY: `event` is GPUI's live `MouseDownEvent`.
      match unsafe { crate::modal::mouse_button(event) } {
         Some(crate::modal::MouseButton::Left) => {
            let _ = worker().send((data as u64, false));
         },
         Some(crate::modal::MouseButton::Right) => {
            let _ = worker().send((data as u64, true));
         },
         Some(crate::modal::MouseButton::Other) | None => {},
      }
   });
}

/// Rust ABI like the `Fn::call` slot it fills, see `modal::scrim_press`.
unsafe fn on_right_mouse_down(
   data: *const u8,
   event: *mut u8,
   phase: u8,
   hitbox: *const c_void,
   window: *const c_void,
   _app: *mut u8,
) {
   let _ = std::panic::catch_unwind(|| {
      if phase != crate::modal::PHASE_BUBBLE || !crate::modal::hovered(hitbox, window) {
         return;
      }
      // SAFETY: `event` is GPUI's live `MouseDownEvent`.
      if unsafe { crate::modal::mouse_button(event) } == Some(crate::modal::MouseButton::Right) {
         let _ = worker().send((data as u64, true));
      }
   });
}

fn worker() -> &'static mpsc::Sender<(u64, bool)> {
   WORKER.get_or_init(|| {
      let (tx, rx) = mpsc::channel::<(u64, bool)>();
      let _ = std::thread::Builder::new()
         .name("sunbird-header".to_owned())
         .spawn(move || {
            while let Ok((id, right)) = rx.recv() {
               if id & phoenix_runtime::wasm::OWNED != 0 {
                  if !right {
                     phoenix_runtime::wasm_button_pressed(id);
                  }
               } else if let Some(engine) = phoenix_runtime::engine() {
                  crate::js::ui::press_header_button(&engine, id, right);
               }
            }
         });
      tx
   })
}
