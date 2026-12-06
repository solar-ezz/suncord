//! The limits that stop a long message on Desktop.
//!
//! One is the paste check that turns a long paste into a `message.txt` upload.
//! The other is the account's message length limit, which the send check, its
//! "too long" modal and the counter all read.

use phoenix_hook::pattern::Pattern;

use crate::{
   Found,
   index::{
      Index,
      Isa,
   },
   locate::CodePatch,
   one,
};

/// The patches that take both limits out of the way, written together.
///
/// Each sets one byte of an immediate, the third, to `0xFF`. That is a single
/// atomic write, so a thread loading the number sees the old limit or a new
/// one of about 16 million, never a torn mix. The remainder the counter shows
/// stays positive at that size.
#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
pub struct LongMessages {
   /// The paste check's `4001`.
   pub paste: CodePatch,
   /// The limit with Nitro, 4000, and the one without, 2000.
   pub nitro: CodePatch,
   pub base:  CodePatch,
}

/// `sub rsp, 28h; call count; cmp rax, 0FA1h; setae al; add rsp, 28h; ret`:
/// the check that a paste of 4001 characters or more is a file.
const PASTE: &str = "48 83 EC 28 E8 ?? ?? ?? ?? 48 3D A1 0F 00 00 0F 93 C0 48 83 C4 28 C3";
/// Where the `0FA1` is, and its third byte.
const PASTE_THIRD_BYTE: usize = 13;

/// `mov r32, 0FA0h; mov r32, 7D0h; cmovne`: how the perks builder turns the
/// premium flag into 4000 or 2000.
const LIMITS: &str = "?? A0 0F 00 00 ?? D0 07 00 00 0F 45 ??";
/// Where the two `mov`s are, and the third byte of each immediate.
const NITRO_MOV: usize = 0;
const BASE_MOV: usize = 5;
const THIRD_BYTE: usize = 3;
const LIFTED: u8 = 0xFF;

/// Where Phoenix decides a paste is too long to type and what a message may
/// be, both found by the instructions that hold the numbers.
///
/// x86-64 Windows only for now: the other builds were not read. Each pattern
/// must match once, and a mismatch leaves the limits alone.
pub fn long_messages(ix: &Index<'_>) -> Found<LongMessages> {
   if !matches!(ix.isa, Isa::X86_64 { win64: true }) {
      return Err("the long message limits are only located on x86-64 Windows".to_owned());
   }
   let paste = one("paste limit", &ix.image.scan(Pattern::new(PASTE)))?;
   let limits = one("message limit", &ix.image.scan(Pattern::new(LIMITS)))?;
   // The `mov`s are `B8+r`, so a pattern that matched something else is out.
   let is_mov = |site: usize| {
      ix.image
         .read(site, 1)
         .is_some_and(|byte| byte[0] & 0xF8 == 0xB8)
   };
   if !is_mov(limits + NITRO_MOV) || !is_mov(limits + BASE_MOV) {
      return Err(format!("message limit at {limits:#x} does not load immediates"));
   }
   Ok(LongMessages {
      paste: CodePatch::at(ix, paste + PASTE_THIRD_BYTE, &[LIFTED])?,
      nitro: CodePatch::at(ix, limits + NITRO_MOV + THIRD_BYTE, &[LIFTED])?,
      base:  CodePatch::at(ix, limits + BASE_MOV + THIRD_BYTE, &[LIFTED])?,
   })
}
