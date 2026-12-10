use std::{
   sync::{
      Condvar,
      LazyLock,
      Mutex,
      OnceLock,
      PoisonError,
   },
   time::{
      Duration,
      Instant,
   },
};

use phoenix_sigs::locate::{
   CodePatch,
   spotify,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tweak {
   NoAutoPause,
   IdleActivity,
   FreeListenAlong,
}

impl Tweak {
   const fn index(self) -> usize {
      match self {
         Self::NoAutoPause => 0,
         Self::IdleActivity => 1,
         Self::FreeListenAlong => 2,
      }
   }
}

const MAX_RESTORE_RETRIES: u8 = 5;
const RESTORE_RETRY_DELAY: Duration = Duration::from_millis(200);

#[derive(Default)]
struct TweakState {
   holders:    usize,
   applied:    Vec<bool>,
   retry_left: u8,
   next_retry: Option<Instant>,
}

struct RestoreState {
   tweaks:         [TweakState; 3],
   worker_started: bool,
}

static PATCHES: [OnceLock<Vec<CodePatch>>; 3] = [OnceLock::new(), OnceLock::new(), OnceLock::new()];
static STATE_PER_TWEAK: LazyLock<Mutex<RestoreState>> = LazyLock::new(|| {
   Mutex::new(RestoreState {
      tweaks:         std::array::from_fn(|_| TweakState::default()),
      worker_started: false,
   })
});
static RESTORE_CVAR: Condvar = Condvar::new();

fn valid_patches(patches: &[CodePatch]) -> bool {
   !patches.is_empty()
      && patches.iter().all(|patch| {
         patch.len > 0
            && patch.len <= patch.patched.len()
            && patch.len <= patch.shipped.len()
            && (!cfg!(target_arch = "aarch64")
               || (patch.len == 4 && patch.site.is_multiple_of(4)))
      })
}

fn load_patches(
   tweak: Tweak,
   key: &'static str,
   locate: impl Fn() -> Result<Vec<CodePatch>, String>,
) -> Result<Vec<CodePatch>, String> {
   let cached = crate::located::get(key, &locate)?;
   if valid_patches(&cached) {
      return Ok(cached);
   }
   log::warn!("spotify {tweak:?}: cached patch set failed shape check, re-locating");
   let fresh = locate()?;
   if valid_patches(&fresh) {
      Ok(fresh)
   } else {
      Err("located patch set failed shape check".to_owned())
   }
}

pub fn install(ix: &crate::located::LazyIndex<'_>) {
   let found = [
      (
         Tweak::NoAutoPause,
         load_patches(Tweak::NoAutoPause, "spotify::auto_pause", || {
            spotify::auto_pause(ix).map(|patch| vec![patch])
         }),
      ),
      (
         Tweak::IdleActivity,
         load_patches(Tweak::IdleActivity, "spotify::idle_activity", || {
            spotify::idle_activity(ix).map(|patch| vec![patch])
         }),
      ),
      (
         Tweak::FreeListenAlong,
         load_patches(Tweak::FreeListenAlong, "spotify::free_listen_along", || {
            spotify::free_listen_along(ix)
         }),
      ),
   ];
   for (tweak, patches) in found {
      match patches {
         Ok(patches) => {
            let _ = PATCHES[tweak.index()].set(patches);
         },
         Err(err) => log::warn!("spotify {tweak:?}: {err}, left as Discord ships it"),
      }
   }
}

pub fn ready(tweak: Tweak) -> bool {
   PATCHES[tweak.index()].get().is_some()
}

/// Takes a hold on `tweak`, patching it in on the first one. False when this
/// build's site was not found or not writable.
pub fn acquire(tweak: Tweak) -> bool {
   let Some(patches) = PATCHES[tweak.index()].get() else {
      return false;
   };
   let mut guard = STATE_PER_TWEAK
      .lock()
      .unwrap_or_else(PoisonError::into_inner);
   let state = &mut guard.tweaks[tweak.index()];
   if state.applied.len() != patches.len() {
      state.applied.resize(patches.len(), false);
   }
   if state.holders == 0 {
      if !ensure_restore_worker(&mut guard.worker_started) {
         return false;
      }
      let state = &mut guard.tweaks[tweak.index()];
      if !write_all(tweak, patches, &mut state.applied, true) {
         if state.applied.iter().any(|&a| a) && state.retry_left == 0 {
            state.retry_left = MAX_RESTORE_RETRIES;
            state.next_retry = Some(Instant::now() + RESTORE_RETRY_DELAY);
            RESTORE_CVAR.notify_one();
         }
         return false;
      }
   }
   let state = &mut guard.tweaks[tweak.index()];
   state.holders += 1;
   state.retry_left = 0;
   state.next_retry = None;
   drop(guard);
   true
}

/// Drops a hold [`acquire`] took, restoring Discord's code after the last.
pub fn release(tweak: Tweak) {
   let Some(patches) = PATCHES[tweak.index()].get() else {
      return;
   };
   let mut guard = STATE_PER_TWEAK
      .lock()
      .unwrap_or_else(PoisonError::into_inner);
   let state = &mut guard.tweaks[tweak.index()];
   if state.applied.len() != patches.len() {
      state.applied.resize(patches.len(), false);
   }
   state.holders = state.holders.saturating_sub(1);
   if state.holders == 0
      && !write_all(tweak, patches, &mut state.applied, false)
      && ensure_restore_worker(&mut guard.worker_started)
   {
      let state = &mut guard.tweaks[tweak.index()];
      state.retry_left = MAX_RESTORE_RETRIES;
      state.next_retry = Some(Instant::now() + RESTORE_RETRY_DELAY);
      RESTORE_CVAR.notify_one();
   }
   // Held through the write, so an acquire cannot patch in between.
   drop(guard);
}

/// Single event-driven worker retrying any tweak whose sites stayed patched
/// after a failed restore or rollback, synchronized under `STATE_PER_TWEAK`.
fn ensure_restore_worker(worker_started: &mut bool) -> bool {
   if *worker_started {
      return true;
   }
   match std::thread::Builder::new()
      .name("sunbird-spotify-restore".to_owned())
      .spawn(restore_worker_loop)
   {
      Ok(_) => {
         *worker_started = true;
         true
      },
      Err(err) => {
         log::error!("spotify: failed to start restore worker: {err}");
         false
      },
   }
}

fn restore_worker_loop() {
   const ALL: [Tweak; 3] = [
      Tweak::NoAutoPause,
      Tweak::IdleActivity,
      Tweak::FreeListenAlong,
   ];
   loop {
      let mut guard = STATE_PER_TWEAK
         .lock()
         .unwrap_or_else(PoisonError::into_inner);
      let earliest = guard
         .tweaks
         .iter()
         .filter(|s| s.retry_left > 0 && s.holders == 0 && s.applied.iter().any(|&a| a))
         .filter_map(|s| s.next_retry)
         .min();
      let Some(deadline) = earliest else {
         drop(
            RESTORE_CVAR
               .wait(guard)
               .unwrap_or_else(PoisonError::into_inner),
         );
         continue;
      };
      let now = Instant::now();
      if deadline > now {
         drop(
            RESTORE_CVAR
               .wait_timeout(guard, deadline - now)
               .unwrap_or_else(PoisonError::into_inner),
         );
         continue;
      }
      for tweak in ALL {
         let state = &mut guard.tweaks[tweak.index()];
         if state.retry_left == 0 {
            continue;
         }
         if state.holders > 0 || !state.applied.iter().any(|&a| a) {
            state.retry_left = 0;
            state.next_retry = None;
            continue;
         }
         if state.next_retry.is_some_and(|when| when > now) {
            continue;
         }
         let Some(patches) = PATCHES[tweak.index()].get() else {
            state.retry_left = 0;
            state.next_retry = None;
            continue;
         };
         if write_all(tweak, patches, &mut state.applied, false) {
            state.retry_left = 0;
            state.next_retry = None;
         } else {
            state.retry_left -= 1;
            state.next_retry =
               (state.retry_left > 0).then(|| Instant::now() + RESTORE_RETRY_DELAY);
         }
      }
      drop(guard);
   }
}

fn write_one(
   image: &phoenix_hook::image::Image<'static>,
   patch: &CodePatch,
   on: bool,
) -> Result<(), phoenix_hook::Error> {
   let bytes = if on { patch.patched } else { patch.shipped };
   // SAFETY: each locator patches one x86 opcode byte or one aligned arm64
   // instruction, so a thread at any site runs the old or the new instruction
   // whole.
   unsafe { image.write_code(patch.site, &bytes[..patch.len]) }
}

fn write_all(tweak: Tweak, patches: &[CodePatch], applied: &mut [bool], on: bool) -> bool {
   let Some(state) = phoenix_runtime::state() else {
      return false;
   };
   if on {
      for (idx, patch) in patches.iter().enumerate() {
         if applied[idx] {
            continue;
         }
         if let Err(err) = write_one(&state.image, patch, true) {
            log::error!("spotify {tweak:?}: {err}");
            // Roll back any sites written so far in reverse order; keep any
            // site whose rollback also fails marked applied for later retry.
            for rev in (0..idx).rev() {
               if applied[rev] {
                  match write_one(&state.image, &patches[rev], false) {
                     Ok(()) => applied[rev] = false,
                     Err(rollback) => {
                        log::error!("spotify {tweak:?} rollback {rev}: {rollback}");
                     },
                  }
               }
            }
            return false;
         }
         applied[idx] = true;
      }
      true
   } else {
      let mut ok = true;
      for rev in (0..patches.len()).rev() {
         if !applied[rev] {
            continue;
         }
         match write_one(&state.image, &patches[rev], false) {
            Ok(()) => applied[rev] = false,
            Err(err) => {
               log::error!("spotify {tweak:?}: {err}");
               ok = false;
            },
         }
      }
      ok
   }
}
