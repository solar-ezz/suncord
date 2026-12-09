//! Hardware video decoder support check on Windows (`Media Foundation` / `DXVA`),
//! used to keep H.265 DXVA decoding disabled on drivers that corrupt frames.

use crate::{
   Found,
   index::{
      Index,
      Op,
   },
   locate::CodePatch,
};

/// Offset in `DecoderFactory` vtable from `supports_codec` to `open_decoder`.
/// On 100825 and later `open_decoder` sits three pointer slots after
/// `supports_codec`.
const OPEN_TO_SUPPORTS_SLOTS: usize = 3;

/// Host callback queried for each `VideoCodec` (`0 = AV1, 1 = H265, 2 = H264,
/// 3 = VP8, 4 = VP9`) before WebRTC negotiates hardware decoders.
///
/// Located as the unique vtable method (referenced by a data pointer and having
/// no direct code callers) that calls the function logging
/// `"Media Foundation hardware decode probed"` and compares against
/// `VideoCodec::VP9` (`4`).
pub fn hw_decode_supported(ix: &Index<'_>) -> Found<usize> {
   let probe = ix
      .literal(b"Media Foundation hardware decode probed")
      .one("Media Foundation hardware decode probe")?;
   let mut candidates = Vec::new();
   for caller in probe.callers() {
      if caller.callers().iter().next().is_some() {
         continue;
      }
      if ix.image.pointers_to(caller.start).is_empty() {
         continue;
      }
      let checks_vp9 = caller
         .steps()
         .iter()
         .any(|step| matches!(step.op, Op::Cmp { value: 4, .. }));
      if checks_vp9 {
         candidates.push(caller.start);
      }
   }
   let func = crate::one("Windows hw decode support callback", &candidates)?;
   crate::locate::entry_hookable(ix, func)?;
   Ok(func)
}

/// The decoder's own `supports_codec`, which answers `codec == H265` and then
/// asks the real DXVA check, patched to answer false always:
///
/// ```text
/// cmp dl, 1
/// jne  <false>     ->  jmp <false>   (75 xx -> eb xx, or 0f 85 -> 90 e9)
/// ```
///
/// The factory builds one of these per DXVA decoder (`"dxva-decode-h265"` is
/// the H.265 one's open function) and calls it before offering the decoder, so
/// patching it keeps `dxva-decode-h265` out of the host's decoder list.
///
/// The instruction is read as bytes rather than decoded through the index:
/// these shims are leaf functions, and a leaf missing from the unwind tables
/// is not always in the index.
pub fn dxva_h265_branch(ix: &Index<'_>) -> Found<CodePatch> {
   let open = ix
      .literal(b"dxva-decode-h265")
      .one("DXVA H.265 decoder open")?;
   let offset = OPEN_TO_SUPPORTS_SLOTS * ix.image.pointer_width;
   let mut patches = Vec::new();
   for slot in ix.image.pointers_to(open.start) {
      let Some(supports_slot) = slot.checked_sub(offset) else {
         continue;
      };
      let Some(addr) = ix.image.read_usize(supports_slot) else {
         continue;
      };
      if let Some(patch) = h265_false_branch(ix, addr) {
         patches.push(patch);
      }
   }
   patches.sort_by_key(|patch| patch.site);
   patches.dedup_by_key(|patch| patch.site);
   crate::one("DXVA H.265 support branch", &patches)
}

/// The `jne` that skips `supports_codec`'s H.265 check, rewritten to always take
/// its false path. `None` when `addr` does not open with `cmp reg, 1`.
fn h265_false_branch(ix: &Index<'_>, addr: usize) -> Option<CodePatch> {
   let bytes = ix.image.read(addr, 16)?;
   let cmp_len = 3;
   let compare = bytes.get(..cmp_len)?;
   let compares_one = matches!(compare, [op, modrm, 1] if (op == &0x80 || op == &0x83) && (modrm >> 3) & 7 == 7);
   if !compares_one {
      return None;
   }
   let branch = &bytes[cmp_len..];
   let site = addr + cmp_len;
   match branch {
      [0x75, ..] => CodePatch::at(ix, site, &[0xEB]).ok(),
      [0x0F, 0x85, ..] => CodePatch::at(ix, site, &[0x90, 0xE9]).ok(),
      _ => None,
   }
}
