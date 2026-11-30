//! Hardware video decoder support check on Windows (`Media Foundation` / `DXVA`),
//! used to keep H.265 DXVA decoding disabled on drivers that corrupt frames.

use crate::{
   Found,
   index::{
      Index,
      Isa,
      Native,
      Op,
   },
   locate::CodePatch,
};

/// `VideoCodec::H265` discriminant tested inside DXVA `supports_codec`.
const CODEC_H265: u64 = 1;
/// `VideoCodec::VP9` variant tested inside `hw_decode_supported`.
const CODEC_VP9: u64 = 4;
/// Offset in `DecoderFactory` vtable from `supports_codec` (`+0x20`) to
/// `open_decoder` (`+0x38`).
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
         .any(|step| matches!(step.op, Op::Cmp { value: CODEC_VP9, .. }));
      if checks_vp9 {
         candidates.push(caller.start);
      }
   }
   let func = crate::one("Windows hw decode support callback", &candidates)?;
   crate::locate::entry_hookable(ix, func)?;
   Ok(func)
}

/// The `codec != H265` branch inside Windows DXVA `DecoderFactory::supports_codec`,
/// patched unconditionally to return `false` so `dxva-decode-h265` is never offered.
///
/// Located from `"dxva-decode-h265"` -> `open_decoder` -> vtable slot `- 0x18`
/// (`supports_codec`), then the unique `cmp reg, 1` + `jne` pair inside it.
pub fn dxva_h265_branch(ix: &Index<'_>) -> Found<CodePatch> {
   let open = ix
      .literal(b"dxva-decode-h265")
      .one("DXVA H.265 decoder open")?;
   let offset = OPEN_TO_SUPPORTS_SLOTS * ix.image.pointer_width;
   let mut funcs = Vec::new();
   for slot in ix.image.pointers_to(open.start) {
      let Some(supports_slot) = slot.checked_sub(offset) else {
         continue;
      };
      let Some(addr) = ix.image.read_usize(supports_slot) else {
         continue;
      };
      let Some(func) = ix.function(addr) else {
         continue;
      };
      let has_h265_check = func.steps().windows(2).any(|pair| {
         matches!(
            (pair[0].op, pair[1].op),
            (Op::Cmp { value: CODEC_H265, .. }, Op::Branch(_))
         )
      });
      if has_h265_check {
         funcs.push(func.start);
      }
   }
   funcs.sort_unstable();
   funcs.dedup();
   let supports_addr = crate::one("DXVA H.265 support check", &funcs)?;
   let supports = ix
      .function(supports_addr)
      .ok_or_else(|| format!("{supports_addr:#x} not indexed"))?;
   let steps = supports.steps();
   let mut branches = steps
      .windows(2)
      .filter_map(|pair| match (pair[0].op, pair[1].op) {
         (Op::Cmp { value: CODEC_H265, .. }, Op::Branch(_)) => Some(pair[1]),
         _ => None,
      })
      .collect::<Vec<_>>();
   branches.dedup_by_key(|step| step.at);
   let branch = crate::one("DXVA H.265 support branch", &branches)?;
   match ix.isa {
      #[cfg(desktop_locators)]
      Isa::X86_64 { .. } => {
         let Native::X86(mnemonic) = branch.native else {
            return Err(format!("{:#x} is not x86", branch.at));
         };
         if mnemonic != iced_x86::Mnemonic::Jne {
            return Err(format!("{:#x} is {mnemonic:?}, expected Jne", branch.at));
         }
         match ix.image.read(branch.at, 2) {
            Some(&[0x75, _]) => CodePatch::at(ix, branch.at, &[0xEB]),
            Some(&[0x0F, 0x85]) => CodePatch::at(ix, branch.at, &[0x90, 0xE9]),
            _ => Err(format!("{:#x} has unexpected Jne encoding", branch.at)),
         }
      },
      _ => Err("DXVA H.265 branch is only supported on x86-64 Windows builds".into()),
   }
}
