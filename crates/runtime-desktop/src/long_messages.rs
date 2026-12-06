//! Phoenix's two limits on long text, held out of the way for
//! `phoenix.ui.allowLongMessages`. A paste of more than 4000 characters stays
//! text instead of becoming a `message.txt` upload, and a message past the
//! account's limit (2000, 4000 with Nitro) goes to `onSend` without the "too
//! long" modal, so a plugin can split it.

use std::sync::{
   Mutex,
   OnceLock,
   PoisonError,
};

use phoenix_sigs::locate::{
   CodePatch,
   apply_all,
   long_messages::{
      self,
      LongMessages,
   },
};

static PATCHES: OnceLock<LongMessages> = OnceLock::new();
/// Plugins holding the patches in.
static HOLDERS: Mutex<usize> = Mutex::new(0);

pub fn install(ix: &crate::located::LazyIndex<'_>) {
   match crate::located::get("long_messages::long_messages", || {
      long_messages::long_messages(ix)
   }) {
      Ok(found) => {
         let _ = PATCHES.set(found);
      },
      Err(err) => log::warn!("long messages: {err}, Phoenix keeps its limits"),
   }
}

pub fn ready() -> bool {
   PATCHES.get().is_some()
}

/// Takes a hold, patching on the first one. False when this build's limits
/// were not found or not writable.
pub fn acquire() -> bool {
   let Some(found) = PATCHES.get() else {
      return false;
   };
   let mut holders = HOLDERS.lock().unwrap_or_else(PoisonError::into_inner);
   if *holders == 0 && !write(found, true) {
      return false;
   }
   *holders += 1;
   true
}

/// Drops a hold [`acquire`] took, restoring Discord's code after the last.
pub fn release() {
   let Some(found) = PATCHES.get() else {
      return;
   };
   let mut holders = HOLDERS.lock().unwrap_or_else(PoisonError::into_inner);
   *holders = holders.saturating_sub(1);
   if *holders == 0 {
      write(found, false);
   }
   // Held through the write, so an acquire cannot patch in between.
   drop(holders);
}

fn write(found: &LongMessages, on: bool) -> bool {
   let Some(state) = phoenix_runtime::state() else {
      return false;
   };
   let patches: [CodePatch; 3] = [found.paste, found.nitro, found.base];
   // SAFETY: each patch is one byte, written whole, and a thread reading the
   // limit sees the old one or the new one.
   unsafe { apply_all(&state.image, &patches, on) }
      .inspect_err(|err| log::error!("long messages: {err}"))
      .is_ok()
}
