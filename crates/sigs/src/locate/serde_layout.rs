//! Field offsets and enum discriminants from Discord's serde impls.
//!
//! A derived `Serialize` passes each field's exact name and address. Types
//! Discord never serializes have no such metadata, so lookups fail closed.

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
      Value,
   },
};

/// Where serde's arguments arrive: `serialize` returns through a slot, then
/// each call takes the serializer, a key as pointer and length, and a value.
#[derive(Clone, Copy)]
struct Abi {
   isa:     Isa,
   root:    Reg,
   key:     Reg,
   key_len: Reg,
   value:   Reg,
}

impl Abi {
   const fn of(isa: Isa) -> Option<Self> {
      let (Some(root), Some(key), Some(key_len), Some(value)) =
         (isa.slot_arg(0), isa.arg(1), isa.arg(2), isa.arg(3))
      else {
         return None;
      };
      Some(Self {
         isa,
         root,
         key,
         key_len,
         value,
      })
   }
}

fn abi(ix: &Index<'_>) -> Found<Abi> {
   Abi::of(ix.isa).ok_or_else(|| format!("no serde ABI for {:?}", ix.isa))
}

/// Every serializer of type `name` naming each of `fields`.
pub fn serializers<'a>(ix: &'a Index<'a>, name: &[u8], fields: &[&[u8]]) -> Found<Vec<Func<'a>>> {
   let abi = abi(ix)?;
   let mut funcs = ix
      .text(name)
      .into_iter()
      .flat_map(|hit| ix.loaders(hit..hit + 1))
      .filter(|func| {
         let steps = func.steps();
         names(&steps, abi, |at, len| ix.image.read(at, len) == Some(name))
            && fields.iter().all(|field| offset(ix, &steps, field).is_ok())
      })
      .collect::<Vec<_>>();
   funcs.sort_unstable_by_key(|f| f.start);
   funcs.dedup_by_key(|f| f.start);
   Ok(funcs)
}

/// The one function that serializes type `name` with each of `fields`.
pub fn serializer<'a>(ix: &'a Index<'a>, name: &[u8], fields: &[&[u8]]) -> Found<Func<'a>> {
   match serializers(ix, name, fields)?[..] {
      [one] => Ok(one),
      ref many => {
         Err(format!(
            "{} {} serializers",
            many.len(),
            String::from_utf8_lossy(name)
         ))
      },
   }
}

/// Field `name`'s offset in what `steps` serialize.
pub fn offset(ix: &Index<'_>, steps: &[Step], name: &[u8]) -> Found<usize> {
   let abi = abi(ix)?;
   offset_in(steps, abi, |at, len| ix.image.read(at, len) == Some(name))
      .ok_or_else(|| format!("field {} was not serialized", String::from_utf8_lossy(name)))
}

/// The function serializing field `name`'s value.
pub fn field_serializer(ix: &Index<'_>, steps: &[Step], name: &[u8]) -> Found<usize> {
   let abi = abi(ix)?;
   keyed_calls(steps, abi, |at, len| ix.image.read(at, len) == Some(name))
      .next()
      .map(|(call, _)| call)
      .ok_or_else(|| format!("no serializer call for {}", String::from_utf8_lossy(name)))
}

/// The discriminant a unit-variant serializer passes for variant `name`.
pub fn variant(ix: &Index<'_>, func: Func<'_>, name: &[u8]) -> Found<u64> {
   let abi = abi(ix)?;
   if ix.isa == (Isa::X86_64 { win64: false }) {
      return sysv_variant(ix, func, name);
   }
   variant_in(&func.steps(), abi, |at, len| {
      ix.image.read(at, len) == Some(name)
   })
   .ok_or_else(|| {
      format!(
         "no discriminant for variant {}",
         String::from_utf8_lossy(name)
      )
   })
}

/// System V serializers jump from each arm's `lea r8, name` into tails the
/// arms share, loading the length and discriminant with `push imm; pop reg`
/// on either side of the jump, so each arm is followed to its call.
fn sysv_variant(ix: &Index<'_>, func: Func<'_>, name: &[u8]) -> Found<u64> {
   use iced_x86::{
      Decoder,
      DecoderOptions,
      FlowControl,
      Mnemonic,
      OpKind,
      Register,
   };

   let bytes = ix
      .image
      .read(func.start, func.size())
      .ok_or("unit-variant serializer is unreadable")?;
   let code = Decoder::with_ip(64, bytes, func.start as u64, DecoderOptions::NONE)
      .into_iter()
      .collect::<Vec<_>>();
   let follow = |mut at: usize| -> Option<u64> {
      let mut regs = std::collections::HashMap::new();
      let mut stack = Vec::new();
      for _ in 0..64 {
         let insn = code.get(at)?;
         match insn.flow_control() {
            FlowControl::Call | FlowControl::IndirectCall => {
               let len = u64::try_from(name.len()).ok()?;
               return (regs.get(&Register::R9) == Some(&len))
                  .then(|| regs.get(&Register::RCX).copied())
                  .flatten();
            },
            FlowControl::UnconditionalBranch => {
               let target = insn.near_branch_target();
               at = code.iter().position(|i| i.ip() == target)?;
               continue;
            },
            FlowControl::Next => {},
            _ => return None,
         }
         let reg = insn.op0_register().full_register();
         let imm = !matches!(insn.op1_kind(), OpKind::Register | OpKind::Memory);
         match insn.mnemonic() {
            Mnemonic::Push => {
               stack.push(
                  (insn.op0_kind() != OpKind::Register && insn.op0_kind() != OpKind::Memory)
                     .then(|| insn.immediate(0)),
               );
            },
            Mnemonic::Pop => {
               match stack.pop().flatten() {
                  Some(value) => regs.insert(reg, value),
                  None => regs.remove(&reg),
               };
            },
            Mnemonic::Mov if insn.op0_kind() == OpKind::Register && imm => {
               regs.insert(reg, insn.immediate(1));
            },
            Mnemonic::Xor
               if insn.op0_kind() == OpKind::Register
                  && insn.op1_kind() == OpKind::Register
                  && insn.op0_register() == insn.op1_register() =>
            {
               regs.insert(reg, 0);
            },
            _ if insn.op0_kind() == OpKind::Register => {
               regs.remove(&reg);
            },
            _ => {},
         }
         at += 1;
      }
      None
   };
   let mut found = code
      .iter()
      .enumerate()
      .filter(|(_, insn)| {
         insn.mnemonic() == Mnemonic::Lea
            && insn.op0_register() == Register::R8
            && insn.is_ip_rel_memory_operand()
            && usize::try_from(insn.ip_rel_memory_address())
               .is_ok_and(|at| ix.image.read(at, name.len()) == Some(name))
      })
      .filter_map(|(at, _)| follow(at))
      .collect::<Vec<_>>();
   found.sort_unstable();
   found.dedup();
   crate::one(
      &format!(
         "discriminants for variant {}",
         String::from_utf8_lossy(name)
      ),
      &found,
   )
}

/// Whether `func` serializes a `String { cap, ptr, len }`.
pub fn serializes_string(ix: &Index<'_>, func: usize) -> Found<bool> {
   let abi = abi(ix)?;
   let steps = ix
      .function(func)
      .ok_or("String serializer is not a function")?
      .steps();
   Ok(steps.windows(2).any(|pair| {
      matches!((pair[0].op, pair[1].op),
         (Op::Load { reg: ptr, base, offset: 8, size: 8 },
          Op::Load { reg: len, base: other, offset: 16, size: 8 })
         if base == other && ptr == abi.key && len == abi.key_len)
   }))
}

/// The steps up to each call that names a key through `is_name(at, len)`,
/// with exactly that length, as `(callee, steps before the call)`.
fn keyed_calls<'s>(
   steps: &'s [Step],
   abi: Abi,
   is_name: impl Fn(usize, usize) -> bool + 's,
) -> impl Iterator<Item = (usize, &'s [Step])> + 's {
   let mut from = 0;
   steps.iter().enumerate().filter_map(move |(at, step)| {
      let Op::Call(callee) = step.op else {
         return None;
      };
      let window = &steps[from..at];
      from = at + 1;
      named(window, abi, &is_name).then_some((callee, &steps[..at]))
   })
}

/// Whether `window`, the steps since the last call, loads a key whose length
/// it also passes and whose text `is_name` accepts.
fn named(window: &[Step], abi: Abi, is_name: impl Fn(usize, usize) -> bool) -> bool {
   let target = window.iter().rev().find_map(|s| {
      match s.op {
         Op::Addr { reg, target } if reg == abi.key => Some(target),
         _ => None,
      }
   });
   let len = window.iter().rev().find_map(|s| {
      match s.op {
         Op::Imm { reg, value } if reg == abi.key_len => usize::try_from(value).ok(),
         _ => None,
      }
   });
   matches!((target, len), (Some(target), Some(len)) if is_name(target, len))
}

fn names(steps: &[Step], abi: Abi, is_name: impl Fn(usize, usize) -> bool) -> bool {
   keyed_calls(steps, abi, is_name).next().is_some()
}

/// The offset of the named field: the value argument's distance from the
/// serialized struct's pointer at the named `serialize_field` call.
fn offset_in(steps: &[Step], abi: Abi, is_name: impl Fn(usize, usize) -> bool) -> Option<usize> {
   let (_, before) = keyed_calls(steps, abi, is_name).next()?;
   let mut offsets = [None::<isize>; 32];
   offsets[usize::from(abi.root)] = Some(0);
   for s in before {
      if restores(s) {
         continue;
      }
      if let Op::Call(_) = s.op {
         for (r, value) in offsets.iter_mut().enumerate() {
            if abi.isa.caller_saved() & (1 << r) != 0 {
               *value = None;
            }
         }
         continue;
      }
      let next = match s.op {
         Op::Move { dst, src } => Some((dst, offsets.get(usize::from(src)).copied().flatten())),
         Op::Offset { reg, base, offset } => {
            Some((
               reg,
               offsets
                  .get(usize::from(base))
                  .copied()
                  .flatten()
                  .and_then(|n| n.checked_add(offset)),
            ))
         },
         _ => None,
      };
      for (r, value) in offsets.iter_mut().enumerate() {
         if s.writes & (1 << r) != 0 {
            *value = None;
         }
      }
      if let Some((reg, value)) = next
         && let Some(slot) = offsets.get_mut(usize::from(reg))
      {
         *slot = value;
      }
   }
   offsets
      .get(usize::from(abi.value))
      .copied()
      .flatten()
      .and_then(|n| usize::try_from(n).ok())
}

/// A return block's `pop`s restore saved registers before the next branch's
/// code, so they do not end what a register holds there.
const fn restores(step: &Step) -> bool {
   matches!(step.native, Native::X86(iced_x86::Mnemonic::Pop))
}

/// A unit-variant serializer passes the type name as the key, the variant's
/// index as the value argument and the variant's name after it, in the next
/// two argument registers or on the stack. The named variant's index is the
/// one passed with its exact name and length.
fn variant_in(steps: &[Step], abi: Abi, is_name: impl Fn(usize, usize) -> bool) -> Option<u64> {
   let (ptr, len) = (abi.isa.arg(4), abi.isa.arg(5));
   let sp = abi.isa.sp();
   let mut from = 0;
   for (at, step) in steps.iter().enumerate() {
      if !matches!(step.op, Op::Call(_)) {
         continue;
      }
      let window = &steps[from..at];
      from = at + 1;
      let targets = window.iter().filter_map(|s| {
         match s.op {
            Op::Addr { reg, target } if Some(reg) == ptr || ptr.is_none() => Some(target),
            _ => None,
         }
      });
      let lens = window
         .iter()
         .filter_map(|s| {
            match s.op {
               Op::Imm { reg, value } if Some(reg) == len => Some(value),
               Op::Store {
                  value: Value::Imm(value),
                  base,
                  ..
               } if base == sp && len.is_none() => Some(value),
               _ => None,
            }
         })
         .collect::<Vec<_>>();
      let exact = targets.into_iter().any(|target| {
         lens
            .iter()
            .any(|&n| usize::try_from(n).is_ok_and(|n| is_name(target, n)))
      });
      if exact {
         return window.iter().rev().find_map(|s| {
            match s.op {
               Op::Imm { reg, value } if reg == abi.value => Some(value),
               _ => None,
            }
         });
      }
   }
   None
}

#[cfg(test)]
mod tests {
   use super::{
      Abi,
      Isa,
      Native,
      Op,
      Step,
      Value,
      offset_in,
      variant_in,
   };

   const WIN64: Isa = Isa::X86_64 { win64: true };
   const URL: usize = 0x1000;
   const URLS: usize = 0x2000;

   const fn step(op: Op, writes: u32) -> Step {
      Step {
         at: 0,
         len: 1,
         op,
         writeback: None,
         writes,
         native: Native::X86(iced_x86::Mnemonic::Nop),
      }
   }

   /// `"url"` at `URL`; `"urls"` at `URLS`.
   fn text(at: usize, len: usize) -> &'static [u8] {
      match at {
         URL => &b"url"[..len.min(3)],
         URLS => &b"urls"[..len.min(4)],
         _ => b"",
      }
   }

   /// `serialize_field(state, key, len, &value.field)` with the struct in the
   /// root register, as Win64 passes it.
   fn field(key: usize, len: u64, field: isize) -> Vec<Step> {
      vec![
         step(
            Op::Addr {
               reg:    2,
               target: key,
            },
            1 << 2,
         ),
         step(
            Op::Imm {
               reg:   8,
               value: len,
            },
            1 << 8,
         ),
         step(
            Op::Offset {
               reg:    9,
               base:   3,
               offset: field,
            },
            1 << 9,
         ),
         step(Op::Call(0x9000), 0),
      ]
   }

   const fn win64() -> Abi {
      Abi::of(WIN64).unwrap()
   }

   #[test]
   fn field_offsets_follow_the_struct_pointer() {
      let mut steps = vec![step(Op::Move { dst: 3, src: 2 }, 1 << 3)];
      steps.extend(field(URLS, 4, 0x40));
      steps.extend(field(URL, 3, 0x20));
      let is = |name: &'static [u8]| move |at, len| text(at, len) == name && len == name.len();
      assert_eq!(offset_in(&steps, win64(), is(b"url")), Some(0x20));
      assert_eq!(offset_in(&steps, win64(), is(b"urls")), Some(0x40));
   }

   #[test]
   fn keys_match_exactly_or_not_at_all() {
      // A key whose length is not passed, or differs, is not this field.
      let mut steps = vec![step(Op::Move { dst: 3, src: 2 }, 1 << 3)];
      steps.extend(field(URL, 4, 0x20));
      let url = |at, len| text(at, len) == b"url" && len == 3;
      assert_eq!(offset_in(&steps, win64(), url), None);
      let mut unpassed = field(URL, 3, 0x20);
      unpassed.remove(1);
      assert_eq!(offset_in(&unpassed, win64(), url), None);
   }

   #[test]
   fn calls_and_overflow_drop_tracked_pointers() {
      // The struct pointer in a caller-saved register dies at a call.
      let mut steps = vec![
         step(Op::Move { dst: 10, src: 2 }, 1 << 10),
         step(Op::Call(0x8000), 0),
      ];
      steps.extend(field(URL, 3, 0x20));
      steps[4] = step(
         Op::Offset {
            reg:    9,
            base:   10,
            offset: 0x20,
         },
         1 << 9,
      );
      let url = |at, len| text(at, len) == b"url" && len == 3;
      assert_eq!(offset_in(&steps, win64(), url), None);
      let mut far = vec![step(
         Op::Offset {
            reg:    3,
            base:   2,
            offset: isize::MAX,
         },
         1 << 3,
      )];
      far.extend(field(URL, 3, 1));
      assert_eq!(offset_in(&far, win64(), url), None);
   }

   #[test]
   fn variants_need_their_exact_name() {
      // Win64 passes the variant's name and length on the stack.
      let steps = vec![
         step(Op::Imm { reg: 9, value: 3 }, 1 << 9),
         step(
            Op::Addr {
               reg:    0,
               target: URLS,
            },
            1,
         ),
         step(
            Op::Store {
               value:  Value::Imm(4),
               base:   4,
               offset: 0x28,
               size:   8,
            },
            0,
         ),
         step(Op::Call(0x9000), 0),
      ];
      let urls = |at, len| text(at, len) == b"urls" && len == 4;
      let url = |at, len| text(at, len) == b"url" && len == 3;
      assert_eq!(variant_in(&steps, win64(), urls), Some(3));
      assert_eq!(variant_in(&steps, win64(), url), None);
   }
}
