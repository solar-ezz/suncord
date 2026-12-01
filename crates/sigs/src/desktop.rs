//! Where Desktop Phoenix (`Discord.exe` on Windows, `discord-phoenix` on
//! Linux) keeps what the runtime patches.
//!
//! Found from strings, call graphs and instruction shapes, never fixed
//! addresses. The runtime installs from these, and `sigscan check` runs them on
//! a new build before anyone ships against it.
//!
//! Both builds compile the same Rust, so every locator runs on both. What
//! differs is isolated here: argument registers come from the image's ABI,
//! and [`call_target`] follows the GOT calls ELF builds make.

use crate::Found;

/// What the runtime fixes at compile time. Every Mana and GPUI struct it builds
/// is decoded from the binary instead, and must fit the scratch buffer it is
/// built in.
pub mod layout {
   /// Bytes reserved for a `gpui::Div`, which is moved by value everywhere.
   pub const DIV_CAP: usize = 0x100;
   /// Bytes reserved for a `mana_gpui::components::motion::effects::ScaleFade`.
   pub const SCALE_FADE_CAP: usize = 0x200;
   /// Bytes reserved for each other Mana struct (`Switch`, `Button`, `Modal`,
   /// `TextInput`, `TextArea`, `MenuItem`).
   pub const SCRATCH_CAP: usize = 0x800;
   /// Bytes reserved for a `gpui::Svg`: its `Interactivity`, paths and
   /// transformation.
   pub const SVG_CAP: usize = 0x800;
   /// Bytes reserved for a `gpui::Img`: its `Interactivity`, source and
   /// image style.
   pub const IMG_CAP: usize = 0x800;
   /// `gpui::AnyElement`, a boxed element and its vtable.
   pub const ANY_ELEMENT: usize = 0x20;
   /// `gpui::Entity<T>`: id, `Weak` and `TypeId`.
   pub const ENTITY: usize = 0x20;
   /// `MenuItem::Separator`, a variant with no payload.
   pub const MENU_ITEM_SEPARATOR_TAG: u64 = 4;
}

/// Decoded layout of `mana_gpui::components::motion::effects::ScaleFade` and
/// its `ElementId` field.
#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
pub struct ScaleFadeLayout {
   pub size:               usize,
   pub child:              usize,
   pub opacity_range:      usize,
   pub label_none:         usize,
   pub element_id:         usize,
   pub element_id_tag_off: usize,
   pub element_id_tag:     u8,
   pub element_id_key:     usize,
   pub element_id_str:     usize,
   pub progress:           usize,
   pub scale_from:         usize,
   pub origin:             usize,
   pub fade:               usize,
}

/// Discord's `ScaleFade::into_any_element`, its `Location` static, and its
/// decoded struct layout.
#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
pub struct ScaleFade {
   pub into_any:   usize,
   /// `None` where `into_any` takes no `Location` (Linux arm64).
   pub caller_loc: Option<usize>,
   pub layout:     ScaleFadeLayout,
}

pub(crate) fn validate_scale_fade_layout(layout: ScaleFadeLayout) -> Found<ScaleFadeLayout> {
   const ELEMENT_ID_SIZE: usize = 0x28;
   if !(0x40..=layout::SCALE_FADE_CAP).contains(&layout.size) {
      return Err(format!("ScaleFade size {:#x} out of bounds", layout.size));
   }
   let check_spans = |what: &str, cap: usize, spans: &[(usize, usize)]| -> Found<()> {
      for (i, &(off, len)) in spans.iter().enumerate() {
         let end = off
            .checked_add(len)
            .filter(|&end| end <= cap)
            .ok_or_else(|| format!("{what} field +{off:#x}..+{len:#x} exceeds {cap:#x}"))?;
         for &(other_off, other_len) in &spans[i + 1..] {
            let other_end = other_off.saturating_add(other_len);
            if off < other_end && other_off < end {
               return Err(format!(
                  "{what} fields +{off:#x} and +{other_off:#x} overlap"
               ));
            }
         }
      }
      Ok(())
   };
   check_spans("ElementId", ELEMENT_ID_SIZE, &[
      (layout.element_id_tag_off, 1),
      (layout.element_id_key, 8),
      (layout.element_id_str, 24),
   ])?;
   check_spans("ScaleFade", layout.size, &[
      (layout.child, layout::ANY_ELEMENT),
      (layout.opacity_range, 8),
      (layout.label_none, 1),
      (layout.element_id, ELEMENT_ID_SIZE),
      (layout.progress, 4),
      (layout.scale_from, 4),
      (layout.origin, 4),
      (layout.fade, 1),
   ])?;
   Ok(layout)
}
