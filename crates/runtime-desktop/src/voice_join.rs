//! Voice channel join interception for `ui.on-voice-join`.
//!
//! Hooks both user-initiated `"join voice"` paths:
//! 1. Direct `join_voice_channel` functions called by the sidebar channel
//!    click handler (`arg4` is `channel_id: u64`, returns `()`, takes no owned
//!    heap values).
//! 2. Monomorphized `select_voice_channel` wrappers (`arg1` is
//!    `channel_id: u64`) and their shared pre-join gate (returning `1` makes
//!    Discord drop the wrapper's owned callback cleanly and return `false`).

use std::{
   cell::Cell,
   sync::{
      OnceLock,
      atomic::{
         AtomicBool,
         Ordering,
      },
   },
};

use phoenix_hook::image::Image;
use phoenix_sigs::locate::voice_join;

/// Maximum number of detour slots per group.
const MAX_SLOTS: usize = 8;

/// Shared pre-join gate called by every `select_voice_channel` wrapper.
type GateFn = unsafe extern "C" fn(usize, usize, usize) -> u8;

/// Monomorphized `"join voice"` `select_voice_channel` wrapper (`arg1` is
/// `channel_id`).
type WrapperFn =
   unsafe extern "C" fn(usize, u64, usize, usize, usize, usize, usize, usize) -> u8;

/// Direct `"join voice"` `join_voice_channel` function (`arg4` is
/// `channel_id`).
type JoinFn = unsafe extern "C" fn(usize, usize, usize, usize, u64, usize);

static WASM_ACTIVE: AtomicBool = AtomicBool::new(false);
static READY: AtomicBool = AtomicBool::new(false);
static ORIG_GATE: OnceLock<GateFn> = OnceLock::new();
static ORIG_WRAPPERS: [OnceLock<WrapperFn>; MAX_SLOTS] = [const { OnceLock::new() }; MAX_SLOTS];
static ORIG_JOINS: [OnceLock<JoinFn>; MAX_SLOTS] = [const { OnceLock::new() }; MAX_SLOTS];

thread_local! {
   static CURRENT_CHANNEL: Cell<Option<u64>> = const { Cell::new(None) };
}

/// Hooks the `"join voice"` entry points and their shared pre-join gate from
/// [`crate::prepare`], before Discord's threads run.
pub fn install(image: &Image<'static>, ix: &crate::located::LazyIndex<'_>) {
   let found = match crate::located::get("voice_join::voice_join", || voice_join::voice_join(ix)) {
      Ok(found) => found,
      Err(err) => {
         log::warn!("voice join: {err}");
         return;
      },
   };
   if found.wrappers.len() > MAX_SLOTS || found.joins.len() > MAX_SLOTS {
      log::warn!(
         "voice join: {} wrappers / {} joins exceed {MAX_SLOTS} slots, skipping",
         found.wrappers.len(),
         found.joins.len()
      );
      return;
   }
   // SAFETY: runs before Discord's threads, and `gate_detour` matches the
   // pre-join gate's three-argument `extern "C"` ABI.
   if let Some(orig_gate) = unsafe {
      crate::hook::<GateFn>(
         image,
         found.gate,
         gate_detour as *const () as usize,
         "voice join gate",
      )
   } {
      let _ = ORIG_GATE.set(orig_gate);
   }

   let mut hooked_wrappers = 0;
   for (slot, &addr) in found.wrappers.iter().enumerate() {
      // SAFETY: runs before Discord's threads, and each wrapper detour forwards
      // all eight argument words of the wrapper's `extern "C"` ABI.
      if let Some(orig) = unsafe {
         crate::hook::<WrapperFn>(image, addr, WRAPPER_DETOURS[slot] as usize, "voice join wrapper")
      } {
         let _ = ORIG_WRAPPERS[slot].set(orig);
         hooked_wrappers += 1;
      }
   }

   let mut hooked_joins = 0;
   for (slot, &addr) in found.joins.iter().enumerate() {
      // SAFETY: runs before Discord's threads, and each join detour forwards
      // all six argument words of the direct `join_voice_channel` ABI.
      if let Some(orig) = unsafe {
         crate::hook::<JoinFn>(image, addr, JOIN_DETOURS[slot] as usize, "voice join direct")
      } {
         let _ = ORIG_JOINS[slot].set(orig);
         hooked_joins += 1;
      }
   }

   let complete = ORIG_GATE.get().is_some()
      && hooked_wrappers == found.wrappers.len()
      && hooked_joins == found.joins.len();
   if !complete {
      log::warn!(
         "voice join: incomplete hook install (gate={}, {hooked_wrappers}/{} wrappers, {hooked_joins}/{} direct joins), leaving disabled",
         ORIG_GATE.get().is_some(),
         found.wrappers.len(),
         found.joins.len()
      );
      return;
   }
   READY.store(true, Ordering::Release);
   log::info!(
      "voice join: hooked gate @ {:#x}, {hooked_wrappers}/{} wrappers, {hooked_joins}/{} direct joins",
      found.gate,
      found.wrappers.len(),
      found.joins.len()
   );
}

pub fn ready() -> bool {
   READY.load(Ordering::Acquire)
}

pub fn set_wasm_active(active: bool) {
   WASM_ACTIVE.store(active, Ordering::Release);
}

fn allow(channel_id: u64) -> bool {
   if !WASM_ACTIVE.load(Ordering::Acquire) {
      return true;
   }
   std::panic::catch_unwind(|| phoenix_runtime::wasm_voice_join(channel_id)).unwrap_or(true)
}

extern "C" fn gate_detour(a0: usize, a1: usize, a2: usize) -> u8 {
   let original = *ORIG_GATE.wait();
   if let Some(channel_id) = CURRENT_CHANNEL.get()
      && !allow(channel_id)
   {
      return 1;
   }
   // SAFETY: the trampoline runs the original gate with Phoenix's arguments.
   unsafe { original(a0, a1, a2) }
}

#[expect(clippy::too_many_arguments, reason = "forwards all eight ABI words of the hooked wrapper")]
fn run_wrapper(
   slot: usize,
   a0: usize,
   channel_id: u64,
   a2: usize,
   a3: usize,
   a4: usize,
   a5: usize,
   a6: usize,
   a7: usize,
) -> u8 {
   struct Reset(Option<u64>);
   impl Drop for Reset {
      fn drop(&mut self) {
         CURRENT_CHANNEL.set(self.0);
      }
   }
   let original = *ORIG_WRAPPERS[slot].wait();
   let _guard = Reset(CURRENT_CHANNEL.replace(Some(channel_id)));
   // SAFETY: the trampoline runs the wrapper with Phoenix's arguments.
   unsafe { original(a0, channel_id, a2, a3, a4, a5, a6, a7) }
}

fn run_join(slot: usize, a0: usize, a1: usize, a2: usize, a3: usize, channel_id: u64, a5: usize) {
   let original = *ORIG_JOINS[slot].wait();
   if !allow(channel_id) {
      return;
   }
   // SAFETY: the trampoline runs the direct join with Phoenix's arguments.
   unsafe { original(a0, a1, a2, a3, channel_id, a5) }
}

macro_rules! detours {
   ($($wrapper:ident / $join:ident => $slot:expr),+ $(,)?) => {
      $(
         extern "C" fn $wrapper(
            a0: usize,
            channel_id: u64,
            a2: usize,
            a3: usize,
            a4: usize,
            a5: usize,
            a6: usize,
            a7: usize,
         ) -> u8 {
            run_wrapper($slot, a0, channel_id, a2, a3, a4, a5, a6, a7)
         }

         extern "C" fn $join(
            a0: usize,
            a1: usize,
            a2: usize,
            a3: usize,
            channel_id: u64,
            a5: usize,
         ) {
            run_join($slot, a0, a1, a2, a3, channel_id, a5);
         }
      )+

      const WRAPPER_DETOURS: [*const (); MAX_SLOTS] = [
         $($wrapper as *const (),)+
      ];

      const JOIN_DETOURS: [*const (); MAX_SLOTS] = [
         $($join as *const (),)+
      ];
   };
}

detours! {
   wrapper_0 / join_0 => 0,
   wrapper_1 / join_1 => 1,
   wrapper_2 / join_2 => 2,
   wrapper_3 / join_3 => 3,
   wrapper_4 / join_4 => 4,
   wrapper_5 / join_5 => 5,
   wrapper_6 / join_6 => 6,
   wrapper_7 / join_7 => 7,
}
