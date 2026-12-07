//! Register values through a function's steps, walked forward once.
//!
//! - A call clobbers the ISA's caller-saved registers, through a register or a
//!   slot too.
//! - A register an instruction writes without its [`Op`] saying how becomes
//!   [`Val::Unknown`].
//! - A branch target starts from what every earlier branch to it agrees on, met
//!   with the fall-through unless a jump or return ends it. Back edges and jump
//!   tables end the fall-through but are not followed.

use std::collections::HashMap;

use crate::index::{
   Isa,
   Native,
   Op,
   Reg,
   Step,
   Value,
};

/// What a register holds before a step, as far as the walk can tell.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Val {
   #[default]
   Unknown,
   /// The stack pointer at entry plus this.
   Stack(isize),
   /// The word loaded from the stack slot at entry `sp` plus `slot`, plus
   /// `bias`.
   Spilled {
      slot: isize,
      bias: isize,
   },
   Addr(usize),
   Imm(u64),
}

impl Val {
   const fn offset(self, by: isize) -> Self {
      match self {
         Self::Stack(at) => Self::Stack(at + by),
         Self::Spilled { slot, bias } => {
            Self::Spilled {
               slot,
               bias: bias + by,
            }
         },
         Self::Addr(at) => Self::Addr(at.wrapping_add_signed(by)),
         Self::Unknown | Self::Imm(_) => Self::Unknown,
      }
   }

   const fn loaded(self, offset: isize) -> Self {
      match self {
         Self::Stack(at) => {
            Self::Spilled {
               slot: at + offset,
               bias: 0,
            }
         },
         _ => Self::Unknown,
      }
   }
}

/// Each register's value, indexed by [`Reg`].
pub type Regs = [Val; 32];

/// The immediate a store of `value` writes, as far as `regs` tell.
#[cfg(desktop_locators)]
pub(crate) fn imm_of(value: Value, regs: &Regs) -> Option<u64> {
   match value {
      Value::Imm(imm) => Some(imm),
      Value::Reg(reg) => {
         match regs[usize::from(reg)] {
            Val::Imm(imm) => Some(imm),
            _ => None,
         }
      },
   }
}

/// A direct call, or one [`Op`] leaves as [`Op::Other`] since its target
/// is only in a register or memory.
#[must_use]
pub const fn calls(step: &Step) -> bool {
   match step.native {
      _ if matches!(step.op, Op::Call(_)) => true,
      #[cfg(desktop_locators)]
      Native::X86(iced_x86::Mnemonic::Call) => true,
      Native::Arm64(phoenix_hook::arm64::Insn::Blr { .. }) => true,
      // `blx rm`.
      Native::Thumb(word) => word >> 16 == 0 && word & 0xFF87 == 0x4780,
      _ => false,
   }
}

/// An indirect jump, a jump table or a tail call through a register, which
/// [`Op`] leaves as [`Op::Other`].
const fn jumps_away(step: &Step) -> bool {
   match step.native {
      #[cfg(desktop_locators)]
      Native::X86(iced_x86::Mnemonic::Jmp) => matches!(step.op, Op::Other),
      Native::Arm64(phoenix_hook::arm64::Insn::Br { .. }) => true,
      // `bx rm`.
      Native::Thumb(word) => word >> 16 == 0 && word & 0xFF87 == 0x4700,
      _ => false,
   }
}

fn meet(into: &mut Regs, other: &Regs) {
   for (mine, theirs) in into.iter_mut().zip(other) {
      if mine != theirs {
         *mine = Val::Unknown;
      }
   }
}

/// Calls `visit(index, step, regs)` for each step with the registers before
/// it, `sp` starting at `Val::Stack(0)`.
pub fn walk(isa: Isa, steps: &[Step], mut visit: impl FnMut(usize, &Step, &Regs)) {
   let sp = usize::from(isa.sp());
   let mut regs = [Val::Unknown; 32];
   regs[sp] = Val::Stack(0);
   let mut incoming = HashMap::<usize, Regs>::new();
   let mut ended = false;
   for (index, step) in steps.iter().enumerate() {
      if let Some(joined) = incoming.remove(&step.at) {
         if ended {
            regs = joined;
         } else {
            meet(&mut regs, &joined);
         }
      }
      ended = false;
      visit(index, step, &regs);

      let before = regs;
      for (reg, val) in regs.iter_mut().enumerate() {
         if step.writes & 1 << reg != 0 {
            *val = Val::Unknown;
         }
      }
      let mut set = |reg: Reg, val: Val| regs[usize::from(reg)] = val;
      let of = |reg: Reg| before[usize::from(reg)];
      match step.op {
         Op::Addr { reg, target } => set(reg, Val::Addr(target)),
         Op::Imm { reg, value } => set(reg, Val::Imm(value)),
         Op::Move { dst, src } => set(dst, of(src)),
         Op::Offset { reg, base, offset } => set(reg, of(base).offset(offset)),
         Op::Load {
            reg, base, offset, ..
         } => set(reg, of(base).loaded(offset)),
         Op::LoadIndexed { reg, .. } => set(reg, Val::Unknown),
         Op::LoadPair {
            regs: [first, second],
            base,
            offset,
            size,
         } => {
            set(first, of(base).loaded(offset));
            set(second, of(base).loaded(offset + isize::from(size)));
         },
         Op::Branch(target) => {
            incoming
               .entry(target)
               .and_modify(|joined| meet(joined, &regs))
               .or_insert(regs);
         },
         Op::Jump(target) => {
            incoming
               .entry(target)
               .and_modify(|joined| meet(joined, &regs))
               .or_insert(regs);
            ended = true;
         },
         Op::Ret => ended = true,
         _ => ended = jumps_away(step),
      }
      if calls(step) && !probes_stack(isa, steps, index) {
         for (reg, val) in regs.iter_mut().enumerate() {
            if isa.caller_saved() & 1 << reg != 0 {
               *val = Val::Unknown;
            }
         }
      }
      if let Some((reg, by)) = step.writeback {
         regs[usize::from(reg)] = before[usize::from(reg)].offset(by);
      }
   }
}

/// Calls `visit(step, holds)` for each step with what carries `entry`'s value.
///
/// `holds(reg)` tells whether `reg` carries the value `entry` held on entry: a
/// copy of it, or a reload of a slot it was spilled to through a base register
/// left alone since (pairs included). A call clobbers the caller-saved copies.
pub fn follow(
   isa: Isa,
   steps: &[Step],
   entry: Reg,
   visit: impl FnMut(&Step, &dyn Fn(Reg) -> bool),
) {
   follow_from(isa, steps, 1_u32 << entry, visit);
}

/// [`follow`] for a value several registers carry on entry.
///
/// `carriers` has a bit per [`Reg`]. Returns the registers that still carry
/// the value after the last step, so a walk can resume where a straight-line
/// run of code ends.
///
/// Spill slots do not carry over: a resumed walk only sees the registers.
pub fn follow_from(
   isa: Isa,
   steps: &[Step],
   carriers: u32,
   mut visit: impl FnMut(&Step, &dyn Fn(Reg) -> bool),
) -> u32 {
   let mut copies = carriers;
   let mut spills = Vec::<(Reg, isize)>::new();
   for (index, step) in steps.iter().enumerate() {
      let holds = |reg: Reg| copies & 1 << reg != 0;
      visit(step, &holds);
      let (spill, alias) = match step.op {
         Op::Store {
            value: Value::Reg(value),
            base,
            offset,
            size: 8,
         } if holds(value) => (Some((base, offset)), None),
         Op::StorePair {
            values: [first, second],
            base,
            offset,
            size: 8,
         } if holds(first) || holds(second) => {
            (
               Some((base, if holds(first) { offset } else { offset + 8 })),
               None,
            )
         },
         Op::Move { dst, src } if holds(src) => (None, Some(dst)),
         Op::Load {
            reg,
            base,
            offset,
            size: 8,
         } if spills.contains(&(base, offset)) => (None, Some(reg)),
         Op::LoadPair {
            regs: [first, second],
            base,
            offset,
            size: 8,
         } => {
            let slot = |at| spills.contains(&(base, at));
            let reg = if slot(offset) {
               Some(first)
            } else {
               slot(offset + 8).then_some(second)
            };
            (None, reg)
         },
         _ => (None, None),
      };
      copies &= !step.writes;
      if calls(step) && !probes_stack(isa, steps, index) {
         copies &= !isa.caller_saved();
      }
      spills.retain(|&(base, _)| step.writes & 1 << base == 0);

      // A store over a tracked slot replaces what it held, so a later reload
      // from it must not count as the value. This runs before the new spill
      // is recorded, so a store of the value itself still tracks its slot.
      if let Some((base, at, len)) = stored_span(step.op) {
         spills.retain(|&(slot_base, slot)| {
            slot_base != base || slot + 8 <= at || at + len <= slot
         });
      }
      spills.extend(spill);
      // A push, pop, or pre- or post-indexed access moves its base without
      // listing it in `writes`. The slot stays where it was, so its offset
      // from the moved base shifts by the same amount; a reload from the old
      // offset reads a different slot. Offsets above are relative to the base
      // before this step, so the shift comes last.
      if let Some((moved, by)) = step.writeback {
         for (base, offset) in &mut spills {
            if *base == moved {
               *offset -= by;
            }
         }
      }
      if let Some(dst) = alias {
         copies |= 1 << dst;
      }
   }
   copies
}

/// The bytes a store writes: its base register, offset, and length.
fn stored_span(op: Op) -> Option<(Reg, isize, isize)> {
   match op {
      Op::Store {
         base,
         offset,
         size,
         ..
      } => Some((base, offset, isize::from(size))),
      Op::StorePair {
         base,
         offset,
         size,
         ..
      } => Some((base, offset, 2 * isize::from(size))),
      _ => None,
   }
}

/// Whether the call at `steps[index]` is Windows' `__chkstk`, which a frame
/// over a page opens with as `mov eax, size; call __chkstk` on x86-64 (keeping
/// every register but `rax`) and `mov x15, size / 16; bl __chkstk` on arm64
/// (keeping all but `x16` and `x17`).
#[cfg(desktop_locators)]
pub(crate) fn probes_stack(isa: Isa, steps: &[Step], index: usize) -> bool {
   let size = match isa {
      Isa::X86_64 { win64: true } => isa.ret(),
      Isa::Aarch64 => 15,
      _ => return false,
   };
   index
      .checked_sub(1)
      .and_then(|at| steps.get(at))
      .is_some_and(|before| matches!(before.op, Op::Imm { reg, .. } if reg == size))
}

#[cfg(not(desktop_locators))]
pub(crate) const fn probes_stack(_isa: Isa, _steps: &[Step], _index: usize) -> bool {
   false
}

#[cfg(test)]
mod tests {
   use super::*;

   fn step(op: Op, writes: u32) -> Step {
      Step {
         at: 0,
         len: 4,
         op,
         writeback: None,
         writes,
         native: Native::Thumb(0),
      }
   }

   fn spill(value: Reg) -> Step {
      step(
         Op::Store {
            value: Value::Reg(value),
            base: 13,
            offset: 0x10,
            size: 8,
         },
         0,
      )
   }

   fn reload(reg: Reg) -> Step {
      step(
         Op::Load {
            reg,
            base: 13,
            offset: 0x10,
            size: 8,
         },
         1 << reg,
      )
   }

   #[test]
   fn a_reload_from_an_untouched_spill_carries_the_value() {
      let steps = [spill(1), step(Op::Imm { reg: 1, value: 0 }, 1 << 1), reload(3)];
      let carried = follow_from(Isa::Thumb2, &steps, 1 << 1, |_, _| {});
      assert_eq!(carried, 1 << 3);
   }

   #[test]
   fn a_moved_base_shifts_the_spill_slot() {
      let mut moved = step(Op::Other, 0);
      moved.writeback = Some((13, -0x10));
      // The same offset after the move is a different slot.
      let steps = [spill(1), moved, reload(3)];
      let carried = follow_from(Isa::Thumb2, &steps, 1 << 1, |_, _| {});
      assert_eq!(carried & 1 << 3, 0);
      // The slot itself, now 0x10 further from the base, still holds it.
      let shifted = step(
         Op::Load {
            reg:    3,
            base:   13,
            offset: 0x20,
            size:   8,
         },
         1 << 3,
      );
      let steps = [spill(1), moved, shifted];
      let carried = follow_from(Isa::Thumb2, &steps, 1 << 1, |_, _| {});
      assert_eq!(carried, 1 << 1 | 1 << 3);
   }

   #[test]
   fn a_store_over_the_spill_slot_ends_it() {
      let steps = [spill(1), spill(2), reload(3)];
      let carried = follow_from(Isa::Thumb2, &steps, 1 << 1, |_, _| {});
      assert_eq!(carried & 1 << 3, 0);
      // A store that only touches a neighbouring slot leaves it alone.
      let beside = step(
         Op::Store {
            value: Value::Reg(2),
            base: 13,
            offset: 0x18,
            size: 8,
         },
         0,
      );
      let steps = [spill(1), beside, reload(3)];
      let carried = follow_from(Isa::Thumb2, &steps, 1 << 1, |_, _| {});
      assert_ne!(carried & 1 << 3, 0);
   }
}
