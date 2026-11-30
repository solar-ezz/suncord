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
      Isa,
      Op,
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
/// `(self_ptr, event, window, app)` and validates its `extract_held` callee.
///
/// On Linux and Windows x86-64 the GPUI callback calls `extract_held` before
/// `mod_handler` directly (1 hop). On macOS arm64 the GPUI callback calls
/// `extract_held` and tail-calls an intermediate handler that calls
/// `mod_handler` (2 hops).
fn find_modifiers_adapter(ix: &Index<'_>, mod_handler: Func<'_>) -> Found<(usize, usize)> {
   let hop1 = unique_caller(ix, mod_handler)?;
   let calls1 = hop1.calls();
   if let Some(pos) = calls1.iter().position(|&target| target == mod_handler.start) {
      let valid: Vec<usize> = calls1[..pos]
         .iter()
         .copied()
         .filter(|&target| validate_extract_held(ix, target))
         .collect();
      if let [extract_held] = valid.as_slice() {
         return Ok((hop1.start, *extract_held));
      }
   }

   let hop2 = unique_caller(ix, hop1)?;
   let valid: Vec<usize> = hop2
      .calls()
      .into_iter()
      .filter(|&target| target != hop1.start && validate_extract_held(ix, target))
      .collect();
   match valid.as_slice() {
      [extract_held] => Ok((hop2.start, *extract_held)),
      [] => Err(format!("no validated extract_held call in {hop2:?}")),
      many => Err(format!(
         "{} extract_held candidates in {hop2:?}: {many:x?}",
         many.len()
      )),
   }
}

/// Validates that `addr` has the exact shape of `extract_held(event, window, app)`:
/// a small helper (<= 256 bytes) that loads the 4-byte `Modifiers` prefix from
/// `arg0` (`offset 0, size 4`), reads an 8-byte state field from `arg1`
/// (`offset >= 0x1000, size 8`), and compares against the `Option` niche `2`.
fn validate_extract_held(ix: &Index<'_>, addr: usize) -> bool {
   let Ok(func) = ix.func(addr) else {
      return false;
   };
   if func.size() > 256 {
      return false;
   }
   let (arg0, arg1) = match ix.isa {
      Isa::Aarch64 => (0, 1),
      Isa::X86_64 { win64: true } => (1, 2),
      Isa::X86_64 { win64: false } => (7, 6),
      Isa::Thumb2 => return false,
   };
   let mut loads_arg0_mods = false;
   let mut loads_arg1_state = false;
   let mut compares_niche_two = false;
   for step in func.steps() {
      match step.op {
         Op::Load {
            base,
            offset: 0,
            size: 4,
            ..
         } if base == arg0 => loads_arg0_mods = true,
         Op::Load {
            base,
            offset,
            size: 8,
            ..
         } if base == arg1 && offset >= 0x1000 => loads_arg1_state = true,
         Op::Cmp { value: 2, .. } => compares_niche_two = true,
         _ => {},
      }
   }
   loads_arg0_mods && loads_arg1_state && compares_niche_two
}

/// Returns the unique caller of `func` across both direct calls and
/// GOT/pointer-indirect calls, preserving ambiguity if both sets together yield
/// more than one distinct caller.
fn unique_caller<'ix>(ix: &'ix Index<'ix>, func: Func<'ix>) -> Found<Func<'ix>> {
   let mut found: Vec<Func<'ix>> = Vec::new();
   for caller in func.callers().iter() {
      if !found.iter().any(|existing| existing.start == caller.start) {
         found.push(*caller);
      }
   }
   for ptr in ix.image.pointers_to(func.start) {
      for caller in ix.loaders(ptr..ptr + 1).iter() {
         if !found.iter().any(|existing| existing.start == caller.start) {
            found.push(*caller);
         }
      }
   }
   match found.as_slice() {
      [only] => Ok(*only),
      [] => Err(format!("no direct or GOT caller of {func:?}")),
      many => Err(format!("{} callers of {func:?}: {many:?}", many.len())),
   }
}
