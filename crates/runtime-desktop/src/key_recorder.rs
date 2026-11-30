//! Lets Discord Phoenix's keybind recorder bind Caps Lock on macOS and Linux.
//!
//! On macOS (`AppKit` `flagsChanged:`) and Linux (xkb `ModLock`), GPUI reports
//! Caps Lock presses only through `ModifiersChangedEvent` (byte 5 =
//! `capslock.on`) and never emits a `KeyDownEvent`. Discord's
//! `ModifiersChangedEvent` adapter only extracts the four standard modifiers
//! (`control`, `alt`, `shift`, `platform`), so pressing Caps Lock while
//! recording a Push-to-Talk or custom keybind is silently dropped.
//!
//! We hook that adapter, call the original first so Discord's own modifier
//! state stays current, and when only `capslock.on` toggled we forward a
//! borrowed `"caps_lock"` `Keystroke` into the keybind recorder's own
//! `on_key_down` handler (which is a no-op when not recording).

#![cfg(any(target_os = "macos", target_os = "linux"))]

use std::{
   ffi::c_void,
   sync::{
      Mutex,
      OnceLock,
      PoisonError,
   },
};

use phoenix_hook::image::Image;
use phoenix_sigs::locate::key_recorder::{
   self,
   KeyRecorder,
};

/// GPUI's `ModifiersChangedEvent`: 5 bytes of `Modifiers` (`control`, `alt`,
/// `shift`, `platform`, `function`) followed by `Capslock { on: bool }`.
#[repr(C)]
#[derive(Clone, Copy)]
struct RawModifiersChanged {
   modifiers: [u8; 4],
   function:  u8,
   capslock:  u8,
}

/// Borrowed layout of GPUI's `Keystroke` as read by `key_recorder::on_key_down`.
///
/// The recorder takes `&Keystroke` by shared reference, reads `key` (`ptr` at
/// `+0x08`, `len` at `+0x10`) and `modifiers` (`+0x30..+0x35`), and never drops
/// or mutates the borrowed struct.
#[repr(C)]
struct RawKeystroke {
   key_cap:      usize,
   key_ptr:      *const u8,
   key_len:      usize,
   key_char:     [usize; 3],
   modifiers:    [u8; 4],
   function:     u8,
   _pad:         [u8; 11],
}

impl RawKeystroke {
   const CAPS_LOCK: &[u8] = b"caps_lock";

   const fn caps_lock(modifiers: [u8; 4], function: u8) -> Self {
      Self {
         key_cap: 0,
         key_ptr: Self::CAPS_LOCK.as_ptr(),
         key_len: Self::CAPS_LOCK.len(),
         key_char: [0; 3],
         modifiers,
         function,
         _pad: [0; 11],
      }
   }
}

type OnModifiersChangedFn = unsafe extern "C" fn(
   *mut c_void,
   *const RawModifiersChanged,
   *mut c_void,
   *mut c_void,
);
type ExtractHeldFn =
   unsafe extern "C" fn(*const RawModifiersChanged, *mut c_void, *mut c_void) -> u64;
type RecorderOnKeyDownFn = unsafe extern "C" fn(*const RawKeystroke, u64, *mut c_void) -> bool;

static ORIGINAL: OnceLock<OnModifiersChangedFn> = OnceLock::new();
static TARGETS: OnceLock<(ExtractHeldFn, RecorderOnKeyDownFn)> = OnceLock::new();

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct LastModState {
   mods:     u32,
   capslock: bool,
}

static LAST_STATE: Mutex<Option<LastModState>> = Mutex::new(None);

/// Hooks Discord's `ModifiersChangedEvent` adapter from [`crate::prepare`].
pub fn install(image: &Image<'static>, ix: &crate::located::LazyIndex<'_>) {
   let found = match crate::located::get("key_recorder::key_recorder", || {
      key_recorder::key_recorder(ix)
   }) {
      Ok(found) => found,
      Err(err) => {
         log::warn!("key recorder: {err}, Caps Lock recording stays unpatched");
         return;
      },
   };
   install_found(image, found);
}

fn install_found(image: &Image<'static>, found: KeyRecorder) {
   // SAFETY: both addresses were located inside Discord's executable image and
   // match the C/Rust ABIs verified on macOS arm64 and Linux x86-64.
   let extract_held = unsafe { std::mem::transmute::<usize, ExtractHeldFn>(found.extract_held) };
   let on_key_down =
      unsafe { std::mem::transmute::<usize, RecorderOnKeyDownFn>(found.recorder_on_key_down) };
   let _ = TARGETS.set((extract_held, on_key_down));

   // SAFETY: runs before Discord's threads reach `on_modifiers_changed`, and
   // `on_modifiers_changed_detour` matches its 4-argument ABI.
   if let Some(original) = unsafe {
      crate::hook::<OnModifiersChangedFn>(
         image,
         found.on_modifiers_changed,
         on_modifiers_changed_detour as *const () as usize,
         "key recorder",
      )
   } {
      let _ = ORIGINAL.set(original);
      log::info!(
         "key recorder: hooked ModifiersChanged @ {:#x} (extract_held {:#x}, on_key_down {:#x})",
         found.on_modifiers_changed,
         found.extract_held,
         found.recorder_on_key_down,
      );
   }
}

/// Returns `true` when `capslock` toggled without any of the 4 standard
/// modifiers changing.
const fn capslock_only_toggled(state: &mut Option<LastModState>, mods: u32, capslock: bool) -> bool {
   let toggled = match *state {
      Some(prev) => prev.mods == mods && prev.capslock != capslock,
      None => mods == 0 && capslock,
   };
   *state = Some(LastModState { mods, capslock });
   toggled
}

extern "C" fn on_modifiers_changed_detour(
   self_ptr: *mut c_void,
   event: *const RawModifiersChanged,
   window: *mut c_void,
   app: *mut c_void,
) {
   let original = *ORIGINAL.wait();
   // SAFETY: forwards Discord's own arguments to the original handler.
   unsafe { original(self_ptr, event, window, app) };

   if event.is_null() || app.is_null() {
      return;
   }
   let _ = std::panic::catch_unwind(|| {
      // SAFETY: `event` is a live `&ModifiersChangedEvent` for this callback.
      let ev = unsafe { *event };
      let mods = u32::from_ne_bytes(ev.modifiers);
      let capslock = ev.capslock != 0;
      let toggled = {
         let mut guard = LAST_STATE.lock().unwrap_or_else(PoisonError::into_inner);
         capslock_only_toggled(&mut guard, mods, capslock)
      };
      if !toggled {
         return;
      }
      let Some(&(extract_held, on_key_down)) = TARGETS.get() else {
         return;
      };
      // SAFETY: `event`, `window`, and `app` are live GPUI handles on the UI
      // thread; `keystroke` is a valid borrowed `Keystroke` that `on_key_down`
      // only reads.
      unsafe {
         let held = extract_held(event, window, app);
         let keystroke = RawKeystroke::caps_lock(ev.modifiers, ev.function);
         let _ = on_key_down(&raw const keystroke, held, app);
      }
   });
}

#[cfg(test)]
mod tests {
   use std::mem::offset_of;

   use super::{
      LastModState,
      RawKeystroke,
      capslock_only_toggled,
   };

   #[test]
   fn raw_keystroke_matches_gpui_offsets() {
      assert_eq!(offset_of!(RawKeystroke, key_cap), 0x00);
      assert_eq!(offset_of!(RawKeystroke, key_ptr), 0x08);
      assert_eq!(offset_of!(RawKeystroke, key_len), 0x10);
      assert_eq!(offset_of!(RawKeystroke, key_char), 0x18);
      assert_eq!(offset_of!(RawKeystroke, modifiers), 0x30);
      assert_eq!(offset_of!(RawKeystroke, function), 0x34);
   }

   #[test]
   fn detects_pure_capslock_toggle_and_chords() {
      let mut state: Option<LastModState> = None;
      // First event turning Caps Lock on with no other modifiers triggers.
      assert!(capslock_only_toggled(&mut state, 0, true));
      // Repeated identical state does not retrigger.
      assert!(!capslock_only_toggled(&mut state, 0, true));
      // Turning Caps Lock off triggers too (keybind recorder can bind either edge).
      assert!(capslock_only_toggled(&mut state, 0, false));
      // Holding Shift alone does not trigger.
      let shift = u32::from_ne_bytes([0, 0, 1, 0]);
      assert!(!capslock_only_toggled(&mut state, shift, false));
      // Pressing Caps Lock while holding Shift triggers Shift+CapsLock.
      assert!(capslock_only_toggled(&mut state, shift, true));
      // Releasing Shift while Caps Lock stays on does not trigger.
      assert!(!capslock_only_toggled(&mut state, 0, true));
   }
}
