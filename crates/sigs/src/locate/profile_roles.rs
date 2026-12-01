//! The profile popout's role list, which the `expand-profile-roles` tweak
//! draws whole.

use iced_x86::Mnemonic;
use phoenix_hook::arm64::Insn;

use crate::{
   Found,
   index::{
      Index,
      Isa,
      Native,
      Op,
      Step,
   },
   locate::{
      CodePatch,
      arm64_b,
   },
   one,
};

/// The most steps between a value and its use here. The button's branch is 3
/// steps before the second read on Windows, 1 on Linux x86-64 and 4 on macOS,
/// and Linux arm64 moves the offset 4 steps before its read.
const NEAR: usize = 6;

/// Two patches that draw every role and leave out the toggle under them.
///
/// The builder reads the popout's expanded byte twice. The first read flips
/// it into a collapsed flag, which the first patch holds at the byte itself,
/// 0 while no toggle can set it. The second read sits past a branch that
/// skips the "View All Roles" button when every role fits, which the second
/// patch always takes.
pub fn expand_roles(ix: &Index<'_>) -> Found<[CodePatch; 2]> {
   let func = ix.literal(b"Collapse Roles").one("profile roles")?;
   let steps = func.steps();
   let reads = steps
      .iter()
      .enumerate()
      .filter_map(|(at, step)| byte_read(ix, &steps, at, step).map(|offset| (at, offset)))
      .collect::<Vec<_>>();
   let mut twice = reads
      .iter()
      .map(|&(_, offset)| offset)
      .filter(|&offset| reads.iter().filter(|&&(_, other)| other == offset).count() == 2)
      .collect::<Vec<_>>();
   twice.sort_unstable();
   twice.dedup();
   let expanded = one("profile roles expanded byte", &twice)?;
   let [first, second] = reads
      .iter()
      .filter(|&&(_, offset)| offset == expanded)
      .map(|&(at, _)| at)
      .collect::<Vec<_>>()[..]
   else {
      return Err("profile roles expanded byte is not read twice".into());
   };
   let read_at = steps[second].at;
   let guard = steps[second.saturating_sub(NEAR)..second]
      .iter()
      .rfind(|step| matches!(step.op, Op::Branch(target) if target > read_at))
      .ok_or_else(|| format!("no branch skips the roles button before {read_at:#x}"))?;
   Ok([collapsed_off(ix, &steps, first)?, always_skip(ix, guard)?])
}

/// The offset of the byte `step` reads off a non-stack base, or on arm64 the
/// offset the step before moved into the index register.
fn byte_read(ix: &Index<'_>, steps: &[Step], at: usize, step: &Step) -> Option<isize> {
   match (ix.isa, step.op, step.native) {
      (_, Op::Load { base, offset, size: 1, .. }, _) if base != ix.isa.sp() && offset > 0 => {
         Some(offset)
      },
      (_, _, Native::Arm64(Insn::LoadReg { rm, size: 1, .. })) => {
         match last_write(steps, at, rm)?.op {
            Op::Imm { value, .. } => isize::try_from(value).ok(),
            _ => None,
         }
      },
      _ => None,
   }
}

/// Patches the `xor r8, 1` after the first read at `read` to `xor r8, 0`, or
/// the `mov w, #1` that arm64's `bic` after it takes to `mov w, #0`.
fn collapsed_off(ix: &Index<'_>, steps: &[Step], read: usize) -> Found<CodePatch> {
   let mut after = read + 1..steps.len().min(read + 1 + NEAR);
   let at = if ix.isa == Isa::Aarch64 {
      after.find(|&at| {
         matches!(steps[at].native, Native::Arm64(Insn::Bic { .. }))
      })
   } else {
      after.next()
   }
   .ok_or_else(|| format!("no flip follows the expanded read at {:#x}", steps[read].at))?;
   let flip = &steps[at];
   match flip.native {
      Native::X86(Mnemonic::Xor) => {
         let last = flip.at + usize::from(flip.len) - 1;
         if ix.image.read(last, 1) != Some(&[1][..]) {
            return Err(format!("the collapsed flip at {:#x} is no xor with 1", flip.at));
         }
         CodePatch::at(ix, last, &[0])
      },
      Native::Arm64(Insn::Bic { rn: one, .. }) => {
         let mov = last_write(steps, at, one)
            .filter(|step| {
               matches!((step.native, step.op), (Native::Arm64(Insn::MovZ { .. }), Op::Imm {
                  value: 1,
                  ..
               }))
            })
            .ok_or_else(|| format!("the bic at {:#x} takes no 1", flip.at))?;
         let word = ix
            .image
            .read(mov.at, 4)
            .and_then(|bytes| bytes.try_into().ok())
            .map(u32::from_le_bytes)
            .ok_or_else(|| format!("{:#x} is unmapped", mov.at))?;
         CodePatch::at(ix, mov.at, &(word & !(0xFFFF << 5)).to_le_bytes())
      },
      _ => Err(format!("the collapsed flip at {:#x} is no xor or bic", flip.at)),
   }
}

/// The last of the [`NEAR`] steps before `at` that writes `reg`.
fn last_write(steps: &[Step], at: usize, reg: u8) -> Option<&Step> {
   steps[at.saturating_sub(NEAR)..at]
      .iter()
      .rfind(|step| step.writes & 1 << reg != 0)
}

/// Turns the `je` or `b.eq` that skips the button when every role fits into a
/// jump.
fn always_skip(ix: &Index<'_>, guard: &Step) -> Found<CodePatch> {
   let site = guard.at;
   if let Native::Arm64(insn) = guard.native {
      return match insn {
         Insn::BCond { cond: 0, target } => {
            CodePatch::at(ix, site, &arm64_b(site, target)?.to_le_bytes())
         },
         _ => Err(format!("the roles button branch at {site:#x} is no b.eq")),
      };
   }
   // A `je rel32` patch writes two bytes, so they must share an aligned word
   // for a thread to run the old or the new jump whole.
   match ix.image.read(site, 2) {
      Some([0x74, _]) => CodePatch::at(ix, site, &[0xEB]),
      Some([0x0F, 0x84]) if site % 8 != 7 => CodePatch::at(ix, site, &[0x90, 0xE9]),
      _ => Err(format!("the roles button branch at {site:#x} is no patchable je")),
   }
}
