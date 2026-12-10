//! Reports Discord's own window to `phoenix_ui_desktop` from GPUI's mouse-move
//! events, for Linux, where nothing else answers it: a native Wayland surface
//! hands out no geometry, X cannot see it, and GPUI keeps the size in `Window`
//! fields no locator reaches. The listener rides on the overlay a floating
//! panel is drawn in, which spans the window and is rebuilt every frame one is
//! shown.
//!
//! The pointer is not read here. [`crate::shortcuts::linux`]'s Wayland and XCB
//! detours already track one (`ad03d8d`) and are the single source, since a
//! mouse move is the only event GPUI reports a held button with: a release
//! without one left a drag live, where the detours see every press and release
//! whether the pointer moved or not.

use std::{
   ffi::c_void,
   sync::OnceLock,
};

use phoenix_sigs::locate::scroll::MouseMove;

use crate::gpui::{
   RawDiv,
   RcFnVtbl,
};

type PushFn = unsafe extern "C" fn(*mut c_void, *mut u8, *const RcFnVtbl);

/// Where GPUI keeps mouse-move listeners and how it hands them a hitbox.
static MOVES: OnceLock<MouseMove> = OnceLock::new();

static WINDOW_VTBL: RcFnVtbl = RcFnVtbl::zst(on_window_move as *const c_void);

/// Locates the mouse-move layout once. Linux only: the other systems ask the
/// OS for the window, so nothing here runs on them.
pub fn install(ix: &crate::located::LazyIndex<'_>) {
   if !cfg!(target_os = "linux") {
      return;
   }
   let moves = crate::located::get("scroll::mouse_move", || {
      phoenix_sigs::locate::scroll::mouse_move(ix)
   });
   match moves {
      Ok(moves) => {
         let _ = MOVES.set(moves);
      },
      Err(err) => log::warn!("window: {err}, the window's size stays unknown"),
   }
}

/// `hitbox`'s bounds: left, top, width, then height, in the points GPUI lays
/// out in.
///
/// # Safety
///
/// `hitbox` is the live `&Hitbox` GPUI handed a listener, or null.
const unsafe fn bounds(moves: MouseMove, hitbox: *const c_void) -> Option<[f32; 4]> {
   if hitbox.is_null() {
      return None;
   }
   // SAFETY: the caller's live hitbox, whose `bounds` is an origin then a
   // size, two `f32` each, at the offset `sigs` decoded.
   Some(unsafe {
      hitbox
         .cast::<u8>()
         .add(moves.hitbox_bounds)
         .cast::<[f32; 4]>()
         .read_unaligned()
   })
}

/// Reports `div`'s own bounds as Discord's window, for a div that spans it.
/// Measured from the layout for want of a query that answers it, and refreshed
/// with every move the listener hears, so a resize lands on the next one.
pub fn track(div: &mut RawDiv) {
   let Some(moves) = MOVES.get().copied() else {
      return;
   };
   let Some(interactivity) = crate::modal::interactivity(div) else {
      return;
   };
   // The listener reads nothing through its `self`, but a `Box<dyn Fn>` holds
   // a non-null pointer, so it gets one that is never dereferenced.
   let data = std::ptr::without_provenance_mut::<u8>(1);
   // SAFETY: `interactivity` is the div's live `Interactivity` and `listeners`
   // is a `Vec` inside it, which `sigs` checked against the struct's size;
   // `push` is Discord's own push for that `Vec`, and `WINDOW_VTBL` is
   // zero-sized, so GPUI neither reads nor frees `data`.
   unsafe {
      std::mem::transmute::<usize, PushFn>(moves.push)(
         interactivity.add(moves.listeners).cast::<c_void>(),
         data,
         &raw const WINDOW_VTBL,
      );
   }
}

/// A mouse move, read only for the bounds of the div that spans the window.
///
/// # Safety
///
/// Called by GPUI with the live hitbox of the div this was pushed onto.
unsafe fn on_window_move(
   _data: *const u8,
   _event: *const u8,
   _phase: u8,
   hitbox: *const c_void,
   _window: *const c_void,
   _app: *mut u8,
) {
   let _ = std::panic::catch_unwind(|| {
      let Some(moves) = MOVES.get().copied() else {
         return;
      };
      // SAFETY: this listener's own live hitbox, as GPUI passed it.
      let Some([left, top, width, height]) = (unsafe { bounds(moves, hitbox) }) else {
         return;
      };
      // The div starts at the window's own origin, so its far edge, which is
      // what a caller holds a corner against, is also the window's size.
      phoenix_ui_desktop::note_window(left + width, top + height);
   });
}
