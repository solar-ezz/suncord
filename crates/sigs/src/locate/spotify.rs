//! Spotify behaviors `phoenix.spotify` turns off, each a one-instruction
//! rewrite of `libdiscord/crates/ops-spotify` and the presence builder.

use std::collections::BTreeSet;

use phoenix_hook::{
   arm64::Insn,
   pattern::Pattern,
};

use crate::{
   Found,
   index::{
      Func,
      Index,
      Isa,
      Native,
      Op,
      Reg,
      Step,
   },
   locate::{
      CodePatch,
      arm64_b,
   },
};

const NO_THUMB: &str = "Desktop Phoenix has no Thumb-2 build";

/// The entry of the function that pauses Spotify after 30 s of talking in
/// voice, which logs `spotify: playback auto paused`, made to return at once.
///
/// Every caller is its timer's poll, which passes the address of its own
/// `Arc` and reaches that slot again after the call to drop it, so the callee
/// only borrows and returning early leaves nothing behind. The check requires
/// that shape at every call site.
pub fn auto_pause(ix: &Index<'_>) -> Found<CodePatch> {
   const ARM64_RET: [u8; 4] = 0xD65F_03C0_u32.to_le_bytes();
   // Room for a `nop` after a call that may unwind, and for an inlined drop's
   // first load.
   const REACH: usize = 3;

   let func = ix
      .literal(b"spotify: playback auto paused")
      .one("spotify auto pause")?;
   let this = ix.isa.arg(0).ok_or("no first argument register")?;
   let sites = ix.call_sites(func.start);
   if sites.is_empty() {
      return Err(format!("spotify auto pause at {func:?} has no callers"));
   }
   for site in sites {
      let caller = ix
         .function(site)
         .ok_or_else(|| format!("spotify auto pause call {site:#x} is outside a function"))?;
      let steps = caller.steps();
      let at = steps
         .iter()
         .position(|step| step.at == site)
         .ok_or_else(|| format!("spotify auto pause call {site:#x} does not decode"))?;
      let Some(Op::Offset { reg, base, offset }) = at.checked_sub(1).map(|lend| steps[lend].op)
      else {
         return Err(format!("spotify auto pause call {site:#x} passes no local's address"));
      };
      let kept = steps[at + 1..]
         .iter()
         .take(REACH)
         .any(|step| takes_slot(step.op, base, offset) || outlined_takes(ix, step.op, base, offset));
      if reg != this || !kept {
         return Err(format!("spotify auto pause call {site:#x} gives its argument away"));
      }
   }
   match ix.isa {
      #[cfg(desktop_locators)]
      Isa::X86_64 { .. } => CodePatch::at(ix, func.start, &[0xC3]),
      Isa::Aarch64 => CodePatch::at(ix, func.start, &ARM64_RET),
      Isa::Thumb2 => Err(NO_THUMB.into()),
   }
}

const fn takes_slot(op: Op, base: Reg, offset: isize) -> bool {
   matches!(
      op,
      Op::Offset { base: b, offset: o, .. } | Op::Load { base: b, offset: o, .. }
         if b == base && o == offset
   )
}

/// Whether `op` calls an arm64 outlined stub (a few frameless instructions
/// ending in `b` or `ret`) that takes the slot, as both callers' drops do.
fn outlined_takes(ix: &Index<'_>, op: Op, base: Reg, offset: isize) -> bool {
   const MOST: usize = 6;
   let Op::Call(target) = op else {
      return false;
   };
   // Through a linker veneer too, on ELF builds.
   if ix
      .outlined(target, MOST)
      .is_some_and(|stub| stub.iter().any(|step| takes_slot(step.op, base, offset)))
   {
      return true;
   }
   ix.isa == Isa::Aarch64
      && ix.func(target).is_ok_and(|stub| {
         stub
            .steps()
            .iter()
            .take(MOST)
            .take_while(|step| !matches!(step.op, Op::Jump(_) | Op::Ret | Op::Call(_)))
            .any(|step| takes_slot(step.op, base, offset))
      })
}

/// The idle test that hides the Spotify activity while you are idle.
///
/// The presence builder returns its activity through a hidden slot and takes
/// the user's state first (`idle: bool` at +0, `idle_since: u64` at +8) and
/// whether Spotify is shown fifth. It keeps Spotify activities only when
/// `idle_since == 0 && shown`:
///
/// - x86-64 computes `test since, since; sete r8; and r8, shown`, with `shown`
///   in `r9b` on System V or the second stack argument on Win64. Turning the
///   `test` (`85`) into `cmp` (`39`) on the same register sets ZF.
/// - arm64 computes `cmp since, #0; csel wD, wzr, w4, ne; strb wD, [sp, #n]`.
///   `mov wD, w4` in place of the `csel` sets no flags either.
///
/// Either way the flag becomes `shown` alone and presence keeps its `since`.
pub fn idle_activity(ix: &Index<'_>) -> Found<CodePatch> {
   let state = arg_after_return_slot(ix.isa, 0).ok_or("no state argument register")?;
   let shown = arg_after_return_slot(ix.isa, 4);
   let candidates = match ix.isa {
      #[cfg(desktop_locators)]
      Isa::X86_64 { win64 } => {
         ix.image
            .scan(Pattern::new("?? 85 ?? 0F 94 ??"))
            .into_iter()
            .filter(|&site| x86::tests_since_and_shown(ix, site, win64, shown))
            .map(|site| (site, site + 1))
            .collect::<Vec<_>>()
      },
      Isa::Aarch64 => {
         let shown = shown.ok_or("no fifth argument register")?;
         let mut sites = ix
            .image
            .scan(Pattern::new("?? ?? 00 F1 ?? 13 ?? 1A ?? ?? ?? 39"))
            .into_iter()
            .filter(|&site| arm64::tests_since_and_shown(ix, site, shown))
            .map(|site| (site, site + 4))
            .collect::<Vec<_>>();
         // ELF builds schedule other instructions between the three, and an
         // unscheduled test matches both searches.
         if ix.image.function_starts.is_none() {
            sites.extend(arm64::scheduled_since_and_shown(ix, shown));
            sites.sort_unstable();
            sites.dedup();
         }
         sites
      },
      Isa::Thumb2 => return Err(NO_THUMB.into()),
   };
   let sites = candidates
      .into_iter()
      .filter(|&(site, _)| {
         ix.function(site)
            .is_some_and(|func| reads_idle_state(&func, site, state))
      })
      .collect::<Vec<_>>();
   // The test and the instruction patched: the `test` byte on x86-64, the
   // `csel` on arm64.
   let (_, patch_at) = crate::one("spotify idle flag", &sites)?;
   match ix.isa {
      #[cfg(desktop_locators)]
      Isa::X86_64 { .. } => CodePatch::at(ix, patch_at, &[0x39]),
      Isa::Thumb2 => Err(NO_THUMB.into()),
      Isa::Aarch64 => {
         let csel = ix
            .image
            .read_u32(patch_at)
            .ok_or_else(|| format!("{patch_at:#x} is unmapped"))?;
         CodePatch::at(ix, patch_at, &arm64::mov_from_shown(csel).to_le_bytes())
      },
   }
}

/// The cached-premium check at the start of every listen-along entry point,
/// rewritten to take its "already premium" branch unconditionally.
///
/// Each listen-along flow checks the cached `Option<bool>` (`0 = Some(false)`,
/// `1 = Some(true)`, `2 = None`) for `== 1` and jumps straight to the
/// playback start (just before calling the active-device lookup shared with
/// `spotify: listen along`). When that branch falls through, it fetches
/// `/v1/me`, checks `product == "premium"`, and branches past the start on
/// `!= 1` to return `NotPremium`.
///
/// - x86-64 compares the cached byte with `1` (clearing OF for 0, 1 and 2)
///   and branches with `je`; changing the condition nibble to `jno` (`0x1`)
///   always takes the jump in one byte.
/// - arm64 branches with `b.eq`; rewriting it to `b target` always takes it.
pub fn free_listen_along(ix: &Index<'_>) -> Found<Vec<CodePatch>> {
   // The active-device lookup is shared by `spotify: listen along` and the
   // listen-along entry points, and nothing else.
   const MAX_CALLERS: usize = 16;

   let listen_along = ix
      .literal(b"spotify: listen along")
      .one("spotify listen along")?;
   let mut seen = BTreeSet::new();
   let mut matched = Vec::new();
   for callee in listen_along.calls() {
      if !seen.insert(callee) {
         continue;
      }
      let Ok(helper) = ix.func(callee) else {
         continue;
      };
      let callers = helper.flat_callers();
      if !(2..=MAX_CALLERS).contains(&callers.len()) {
         continue;
      }
      let entries = callers
         .into_iter()
         .filter(|caller| caller.start != listen_along.start)
         .collect::<Vec<_>>();
      if entries.is_empty() {
         continue;
      }
      let mut patches = Vec::with_capacity(entries.len());
      let mut all_ok = true;
      for entry in &entries {
         if let Some(patch) = listen_along_patch(ix, entry, callee)? {
            patches.push(patch);
         } else {
            all_ok = false;
            break;
         }
      }
      if all_ok {
         matched.push(patches);
      }
   }
   let mut patches = match matched.len() {
      1 => matched.pop().unwrap_or_default(),
      count => {
         return Err(format!(
            "spotify free listen along helper matched {count} times"
         ));
      },
   };
   patches.sort_unstable_by_key(|patch| patch.site);
   Ok(patches)
}

/// The cached-premium `je` / `b.eq` skip in one listen-along entry function
/// `entry` calling `active_account`, verified against the post-`/me` reject
/// guard right before its target.
fn listen_along_patch(
   ix: &Index<'_>,
   entry: &Func<'_>,
   active_account: usize,
) -> Found<Option<CodePatch>> {
   // Instructions between the start-of-sync join point and `active_account`,
   // and between a compare and its conditional branch.
   const START_TO_CALL: usize = 48;
   const CMP_REACH: usize = 2;
   const GUARD_REACH: usize = 3;

   let steps = entry.steps();
   let call_indices = steps
      .iter()
      .enumerate()
      .filter_map(|(idx, step)| {
         let callee = match step.op {
            Op::Call(target) => entry.through_outlined(target),
            Op::Jump(target) if !(entry.start..entry.end).contains(&target) => {
               entry.through_outlined(target)
            },
            _ => None,
         };
         (callee == Some(active_account)).then_some(idx)
      })
      .collect::<Vec<_>>();
   let mut branches = Vec::new();
   for call_idx in call_indices {
      let call_at = steps[call_idx].at;
      for cmp_idx in 0..call_idx {
         if !is_cmp_one(steps[cmp_idx]) {
            continue;
         }
         let mut branch = None;
         for &step in &steps[cmp_idx + 1..call_idx.min(cmp_idx + 1 + CMP_REACH)] {
            if is_branch_eq(ix, step) {
               branch = Some(step);
               break;
            }
            if !preserves_flags(ix, step) {
               break;
            }
         }
         let Some(branch) = branch else {
            continue;
         };
         let Op::Branch(target) = branch.op else {
            continue;
         };
         if !(branch.at < target && target < call_at) {
            continue;
         }
         let Some(target_idx) = steps.iter().position(|step| step.at == target) else {
            continue;
         };
         if call_idx.saturating_sub(target_idx) > START_TO_CALL {
            continue;
         }
         let guard_start = target_idx.saturating_sub(GUARD_REACH);
         if has_reject_guard(ix, &steps, guard_start, target_idx, target) {
            branches.push((branch, target));
         }
      }
   }
   branches.sort_unstable_by_key(|&(branch, _)| branch.at);
   branches.dedup_by_key(|(branch, _)| branch.at);
   match branches[..] {
      [] => Ok(None),
      [(branch, target)] => patch_always_take(ix, branch, target).map(Some),
      _ => {
         Err(format!(
            "spotify listen along premium check matched {} times in {entry:?}",
            branches.len()
         ))
      },
   }
}

const fn is_cmp_one(step: Step) -> bool {
   matches!(
      step.op,
      Op::CmpMem {
         size: 1,
         value: 1,
         ..
      } | Op::Cmp { value: 1, .. }
   )
}

fn is_branch_eq(ix: &Index<'_>, step: Step) -> bool {
   if !matches!(step.op, Op::Branch(_)) {
      return false;
   }
   match (ix.isa, step.native) {
      #[cfg(desktop_locators)]
      (Isa::X86_64 { .. }, Native::X86(mnemonic)) => mnemonic == iced_x86::Mnemonic::Je,
      (Isa::Aarch64, Native::Arm64(Insn::BCond { cond: 0, .. })) => true,
      _ => false,
   }
}

fn preserves_flags(ix: &Index<'_>, step: Step) -> bool {
   match (ix.isa, step.native) {
      #[cfg(desktop_locators)]
      (Isa::X86_64 { .. }, Native::X86(_)) => {
         ix.image.read(step.at, usize::from(step.len)).is_some_and(|code| {
            let insn =
               iced_x86::Decoder::new(64, code, iced_x86::DecoderOptions::NONE).decode();
            insn.rflags_modified() == 0
         })
      },
      (
         Isa::Aarch64,
         Native::Arm64(
            Insn::Adrp { .. }
            | Insn::Adr { .. }
            | Insn::AddImm { .. }
            | Insn::Load { .. }
            | Insn::LoadReg { .. }
            | Insn::Store { .. }
            | Insn::MovZ { .. }
            | Insn::MovK { .. }
            | Insn::MovN { .. }
            | Insn::Bic { .. }
            | Insn::MovReg { .. }
            | Insn::Cset { .. }
            | Insn::Csinc { .. },
         ),
      ) => true,
      _ => false,
   }
}

fn precedes_cmp_one(ix: &Index<'_>, steps: &[Step], branch_idx: usize) -> bool {
   for &step in steps[branch_idx.saturating_sub(2)..branch_idx].iter().rev() {
      if is_cmp_one(step) {
         return true;
      }
      if !preserves_flags(ix, step) {
         return false;
      }
   }
   false
}

fn has_reject_guard(
   ix: &Index<'_>,
   steps: &[Step],
   guard_start: usize,
   target_idx: usize,
   target: usize,
) -> bool {
   (guard_start..target_idx).any(|idx| {
      let step = steps[idx];
      let Op::Branch(reject) = step.op else {
         return false;
      };
      if reject <= target {
         return false;
      }
      match (ix.isa, step.native) {
         #[cfg(desktop_locators)]
         (Isa::X86_64 { .. }, Native::X86(mnemonic)) if mnemonic == iced_x86::Mnemonic::Jne => {
            precedes_cmp_one(ix, steps, idx)
         },
         (
            Isa::Aarch64,
            Native::Arm64(
               Insn::Cbz { nonzero: false, .. }
               | Insn::Tbz {
                  bit: 0,
                  nonzero: false,
                  ..
               },
            ),
         ) => true,
         (Isa::Aarch64, Native::Arm64(Insn::BCond { cond: 1, .. })) => {
            precedes_cmp_one(ix, steps, idx)
         },
         _ => false,
      }
   })
}

fn patch_always_take(ix: &Index<'_>, branch: Step, target: usize) -> Found<CodePatch> {
   match ix.isa {
      #[cfg(desktop_locators)]
      Isa::X86_64 { .. } => {
         match ix.image.read(branch.at, 2) {
            Some(&[0x0F, 0x84]) => CodePatch::at(ix, branch.at + 1, &[0x81]),
            Some(&[0x74, _]) => CodePatch::at(ix, branch.at, &[0x71]),
            _ => Err(format!("{:#x} is no je branch", branch.at)),
         }
      },
      Isa::Aarch64 => CodePatch::at(ix, branch.at, &arm64_b(branch.at, target)?.to_le_bytes()),
      Isa::Thumb2 => Err(NO_THUMB.into()),
   }
}

/// Integer argument `index` of a function returning through a hidden slot,
/// which x86-64 passes first and arm64 in `x8`.
const fn arg_after_return_slot(isa: Isa, index: usize) -> Option<Reg> {
   match isa {
      #[cfg(desktop_locators)]
      Isa::X86_64 { .. } => isa.arg(index + 1),
      Isa::Aarch64 | Isa::Thumb2 => isa.arg(index),
   }
}

/// Whether `func` reads the state's `idle` tag (a byte on x86-64, a word on
/// arm64) and loads its `idle_since` before `site`.
fn reads_idle_state(func: &Func<'_>, site: usize, state: Reg) -> bool {
   const IDLE: isize = 0;
   const SINCE: isize = 8;
   let steps = func.steps();
   let before = steps.iter().take_while(|step| step.at < site);
   let reads_idle = before.clone().any(|step| {
      matches!(
         step.op,
         Op::CmpMem { base, offset: IDLE, size: 1 | 4, value: 0 }
            | Op::Load { base, offset: IDLE, size: 1 | 4, .. } if base == state
      )
   });
   let loads_since = before.clone().any(|step| {
      matches!(step.op, Op::Load { base, offset: SINCE, size: 8, .. } if base == state)
   });
   reads_idle && loads_since
}

mod arm64 {
   use crate::index::{
      Index,
      Op,
      Reg,
      Value,
      op,
   };

   const CSEL_W: u32 = 0x1A80_0000;
   const NE: u32 = 1;
   const ZR: u32 = 31;

   const fn field(word: u32, at: u32) -> u32 {
      (word >> at) & 0x1F
   }

   /// `cmp xS, #0; csel wD, wzr, w(shown), ne; strb wD, [sp, #n]`.
   pub(super) fn tests_since_and_shown(ix: &Index<'_>, site: usize, shown: Reg) -> bool {
      if !site.is_multiple_of(4) {
         return false;
      }
      let [Some(cmp), Some(csel), Some(strb)] = [0, 4, 8].map(|off| ix.image.read_u32(site + off))
      else {
         return false;
      };
      let flag = field(csel, 0);
      let csel_shown = CSEL_W | u32::from(shown) << 16 | NE << 12 | ZR << 5;
      cmp & 0xFFFF_FC1F == 0xF100_001F
         && field(cmp, 5) != ZR
         && csel & !0x1F == csel_shown
         && strb & 0xFFC0_03E0 == 0x3900_03E0
         && field(strb, 0) == flag
   }

   /// [`tests_since_and_shown`] as ELF builds schedule it: each `csel wD,
   /// wzr, w(shown), ne` with its `cmp xS, #0` up to two instructions before
   /// (only loads and stores, which set no flags, between) and its `strb wD,
   /// [sp, #n]` up to eight after, with nothing between writing `wD` or
   /// leaving the block. Gives `(cmp, csel)` addresses.
   pub(super) fn scheduled_since_and_shown(ix: &Index<'_>, shown: Reg) -> Vec<(usize, usize)> {
      let csel_shown = CSEL_W | u32::from(shown) << 16 | NE << 12 | ZR << 5;
      // The destination is in the low byte, so match the other three.
      let csel = csel_shown.to_le_bytes();
      let is_cmp = |word: u32| word & 0xFFFF_FC1F == 0xF100_001F && field(word, 5) != ZR;
      // Loads and stores (op0 `x1x0`) leave the flags alone.
      let keeps_flags = |word: u32| (word >> 25) & 0b0101 == 0b0100;
      ix.image
         .find_bytes(&csel[1..])
         .into_iter()
         .filter_map(|high| high.checked_sub(1))
         .filter(|at| at.is_multiple_of(4) && ix.image.is_code(*at))
         .filter_map(|at| {
            let word = ix.image.read_u32(at)?;
            if word & !0x1F != csel_shown {
               return None;
            }
            let flag = Reg::try_from(field(word, 0)).ok()?;
            let cmp = (1..=2).find_map(|back| {
               let before = at.checked_sub(back * 4)?;
               let between =
                  (1..back).all(|gap| ix.image.read_u32(at - gap * 4).is_some_and(keeps_flags));
               (between && ix.image.read_u32(before).is_some_and(is_cmp)).then_some(before)
            })?;
            let sp = ix.isa.sp();
            let after = op::decode(ix.image, ix.isa, at + 4, at + 4 + 8 * 4);
            let stores = after.iter().find_map(|step| {
               match step.op {
                  Op::Store {
                     value: Value::Reg(value),
                     base,
                     size: 1,
                     ..
                  } if value == flag && base == sp => Some(true),
                  Op::Call(_) | Op::Jump(_) | Op::Branch(_) | Op::Ret => Some(false),
                  _ if step.writes & (1 << flag) != 0 => Some(false),
                  _ => None,
               }
            });
            (stores == Some(true)).then_some((cmp, at))
         })
         .collect()
   }

   /// `mov wD, w(shown)` (`orr wD, wzr, w(shown)`) for `csel wD, wzr, w(shown),
   /// ne`.
   pub(super) const fn mov_from_shown(csel: u32) -> u32 {
      const ORR_W_ZR: u32 = 0x2A00_03E0;
      ORR_W_ZR | (csel & (0x1F << 16)) | (csel & 0x1F)
   }
}

#[cfg(desktop_locators)]
mod x86 {
   use iced_x86::{
      Decoder,
      DecoderOptions,
      Instruction,
      Mnemonic,
      OpKind,
      Register,
   };

   use crate::index::{
      Index,
      Reg,
   };

   // Above the return address, the 32-byte shadow space and the fifth argument.
   const WIN64_SIXTH: u64 = 0x30;

   fn decode<const N: usize>(ix: &Index<'_>, at: usize) -> Option<[Instruction; N]> {
      const LONGEST: usize = 15;
      let code = ix.image.read(at, N * LONGEST)?;
      let mut decoder = Decoder::with_ip(64, code, at as u64, DecoderOptions::NONE);
      let insns = std::array::from_fn(|_| decoder.decode());
      insns.iter().all(|insn| !insn.is_invalid()).then_some(insns)
   }

   /// `test r64, r64` on one register, `sete r8`, `and r8, shown`, where
   /// `shown` is the register the ABI names or, on Win64, the stack slot of
   /// the sixth argument.
   pub(super) fn tests_since_and_shown(
      ix: &Index<'_>,
      site: usize,
      win64: bool,
      shown: Option<Reg>,
   ) -> bool {
      let Some([test, set, and]) = decode::<3>(ix, site) else {
         return false;
      };
      let since = test.op0_register();
      let flag = set.op0_register();
      let shape = test.mnemonic() == Mnemonic::Test
         && since.is_gpr64()
         && test.op1_kind() == OpKind::Register
         && test.op1_register() == since
         && set.mnemonic() == Mnemonic::Sete
         && flag.is_gpr8()
         && and.mnemonic() == Mnemonic::And
         && and.op0_kind() == OpKind::Register
         && and.op0_register() == flag;
      if !shape {
         return false;
      }
      if win64 {
         and.op1_kind() == OpKind::Memory
            && and.memory_base() == Register::RSP
            && and.memory_index() == Register::None
            && ix.function(site).is_some_and(|func| {
               frame_below_return(ix, func.start)
                  .is_some_and(|frame| and.memory_displacement64() == frame + WIN64_SIXTH)
            })
      } else {
         and.op1_kind() == OpKind::Register
            && and.op1_register().is_gpr8()
            && u8::try_from(and.op1_register().full_register().number()).ok() == shown
      }
   }

   fn frame_below_return(ix: &Index<'_>, start: usize) -> Option<u64> {
      let mut pushed = 0;
      for insn in decode::<12>(ix, start)? {
         match (insn.mnemonic(), insn.op0_kind(), insn.op1_kind()) {
            (Mnemonic::Push, OpKind::Register, _) => pushed += 8,
            (Mnemonic::Sub, OpKind::Register, OpKind::Immediate8to64 | OpKind::Immediate32to64)
               if insn.op0_register() == Register::RSP =>
            {
               return Some(pushed + insn.immediate(1));
            },
            _ => return None,
         }
      }
      None
   }
}
