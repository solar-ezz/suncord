//! Keybind recorder entry points for Caps Lock recording on macOS and Linux.
//!
//! On macOS and Linux, GPUI delivers Caps Lock presses exclusively through
//! `ModifiersChangedEvent` (byte 5 = `capslock.on`) rather than `KeyDownEvent`,
//! and Discord's `ModifiersChangedEvent` adapter only extracts the 4 standard
//! modifiers (`control`, `alt`, `shift`, `platform`). Locating the adapter, its
//! `HeldModifiers` extractor, and the recorder's `on_key_down` handler lets the
//! runtime feed a borrowed `"caps_lock"` keystroke into the recorder when Caps
//! Lock toggles while recording.

use crate::{
   Found,
   index::{
      Func,
      Index,
   },
};

/// Functions used to forward Caps Lock toggles into Discord's keybind recorder.
#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
pub struct KeyRecorder {
   /// GPUI `ModifiersChangedEvent` callback: `(self_ptr, event, window, app)`.
   pub on_modifiers_changed: usize,
   /// Extracts `HeldModifiers` from `(event, window, app)`.
   pub extract_held:         usize,
   /// Key recorder's key-down handler: `(keystroke, held, app) -> bool`.
   pub recorder_on_key_down: usize,
}

/// Locates the keybind recorder's modifier callback, held-modifier extractor,
/// and key-down handler.
pub fn key_recorder(ix: &Index<'_>) -> Found<KeyRecorder> {
   let recorder_on_key_down = ix
      .literal(b"key recorder: modifier keystroke left to the modifier change")
      .one("key recorder on_key_down")?
      .start;
   let mod_handler = ix
      .literal(b"key recorder: modifiers changed while recording")
      .one("key recorder on_modifiers_changed")?;
   let (on_modifiers_changed, extract_held) = find_modifiers_adapter(ix, mod_handler)?;
   Ok(KeyRecorder {
      on_modifiers_changed,
      extract_held,
      recorder_on_key_down,
   })
}

/// Walks up from `key_recorder::on_modifiers_changed` to the GPUI callback
/// `(self_ptr, event, window, app)` whose first call is `extract_held`.
///
/// On Linux x86-64 the GPUI callback calls `extract_held` then `mod_handler`
/// directly (1 hop). On macOS arm64 the GPUI callback calls `extract_held` and
/// tail-calls an intermediate handler that calls `mod_handler` (2 hops).
fn find_modifiers_adapter(ix: &Index<'_>, mod_handler: Func<'_>) -> Found<(usize, usize)> {
   let hop1 = direct_or_got_caller(ix, mod_handler)?;
   let calls1 = hop1.calls();
   if calls1.len() >= 2 && calls1[1] == mod_handler.start {
      return Ok((hop1.start, calls1[0]));
   }
   let hop2 = direct_or_got_caller(ix, hop1)?;
   let calls2 = hop2.calls();
   let extract_held = calls2
      .first()
      .copied()
      .ok_or_else(|| format!("no extract_held call in {hop2:?}"))?;
   Ok((hop2.start, extract_held))
}

/// Returns the unique caller of `func`, checking both direct calls and
/// GOT/pointer-indirect calls (used on Linux ELF binaries).
fn direct_or_got_caller<'ix>(ix: &'ix Index<'ix>, func: Func<'ix>) -> Found<Func<'ix>> {
   let direct = func.callers();
   if let Ok(caller) = direct.one(&format!("caller of {func:?}")) {
      return Ok(caller);
   }
   let mut found = Vec::new();
   for ptr in ix.image.pointers_to(func.start) {
      for caller in ix.loaders(ptr..ptr + 1).iter() {
         if !found.iter().any(|f: &Func<'_>| f.start == caller.start) {
            found.push(*caller);
         }
      }
   }
   match found.as_slice() {
      [only] => Ok(*only),
      [] => Err(format!("no direct or GOT caller of {func:?}")),
      many => Err(format!(
         "{} callers of {func:?}: {many:?}",
         many.len()
      )),
   }
}
