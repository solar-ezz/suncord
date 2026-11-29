//! What draws the server list's entries.

use crate::{
   Found,
   index::{
      Index,
      Isa,
      Native,
      Op,
      Reg,
      Step,
      Value,
      flow,
   },
   one,
};

/// Home's element id, the server list's first entry.
pub const HOME: &[u8] = b"rail-home";
/// A server folder's element id.
pub const FOLDER: &[u8] = b"rail-folder";
/// The list's element id, which the server list's render names it with.
pub const LIST: &[u8] = b"rail-list";
/// How far around the list's other methods its `remeasure` is looked for.
const NEAR: usize = 0x4000;
/// The places that draw an entry, all in the server list's own code with its
/// `Rail`: the list's closure and two others that look an entry up first.
const ENTRY_CALLERS: usize = 3;
/// What a hashbrown table's control bytes span past its bucket mask: one, and
/// a 16-byte SSE2 group.
const CTRL_TAIL: isize = 17;

/// The server list's `ListState`, and the method that forgets the heights it
/// measured for its entries.
#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
pub struct List {
   /// `fn(out: &mut Div, &Rail, window, cx) -> out`, the server list's render.
   pub render:    usize,
   /// Where `Rail` keeps its `ListState`, a pointer to the box of an
   /// `Rc<RefCell<_>>`.
   pub field:     isize,
   /// Where that box keeps the `RefCell`'s borrow count.
   pub borrow:    isize,
   /// `ListState::remeasure(&self)`, which lays every entry out anew.
   pub remeasure: usize,
}

/// `fn(out: &mut AnyElement, &Rail, index: usize, u32, bool, window, cx) ->
/// out`, which draws the server list's entry `index`: Home first, then the
/// notifications, the servers and the folders.
///
/// It is the one function that loads both Home's and a folder's element ids,
/// with [`ENTRY_CALLERS`] callers.
pub fn item(ix: &Index<'_>) -> Found<usize> {
   let home = loader(ix, HOME)?;
   let folder = loader(ix, FOLDER)?;
   if home != folder {
      return Err(format!(
         "Home is drawn by {home:#x} and folders by {folder:#x}"
      ));
   }
   let callers = ix.func(home)?.callers().len();
   if callers != ENTRY_CALLERS {
      return Err(format!(
         "the server list entries have {callers} callers, not {ENTRY_CALLERS}"
      ));
   }
   crate::locate::entry_hookable(ix, home)?;
   Ok(home)
}

/// The server list's render, the field its `ListState` sits in and the
/// method that forgets the heights it measured.
///
/// The render calls a few of the list's methods with the field's address.
/// Each opens with the `RefCell`'s borrow check. Among the functions around
/// them, `remeasure` is the one that borrows the state mutably and fills a
/// table's control bytes with `0xFF`, emptying the heights it keeps.
///
/// arm64 code checks a borrow with other instructions than the ones read
/// here, so arm64 builds have no match and get no server list buttons.
pub fn list(ix: &Index<'_>) -> Found<List> {
   if ix.isa == Isa::Aarch64 {
      return Err("the server list's remeasure is only read from x86-64 code".to_owned());
   }
   let render = loader(ix, LIST)?;
   ix.func(render)?
      .callers()
      .one("the server list render's caller")?;
   let this = ix.isa.slot_arg(0).ok_or("no register for self")?;
   let first = ix.isa.arg(0).ok_or("no register for the first argument")?;
   // `first = &self.field`, then a call with it.
   let mut field_arg = None;
   let mut methods = Vec::new();
   flow::follow(ix.isa, &ix.func(render)?.steps(), this, |step, holds| {
      match step.op {
         Op::Offset { reg, base, offset } if reg == first && holds(base) => {
            field_arg = Some(offset);
         },
         Op::Call(target) => {
            if let Some(field) = field_arg.take()
               && let Some((borrow, ..)) = borrows(ix, target)
            {
               methods.push((field, borrow, target));
            }
         },
         _ if flow::calls(step) || step.writes & 1 << first != 0 => field_arg = None,
         _ => {},
      }
   });
   let mut fields = methods.iter().map(|m| (m.0, m.1)).collect::<Vec<_>>();
   fields.sort_unstable();
   fields.dedup();
   let (field, borrow) = one("the server list's list field", &fields)?;
   let low = methods.iter().map(|m| m.2).min().unwrap_or_default();
   let high = methods.iter().map(|m| m.2).max().unwrap_or_default();

   let mut found = Vec::new();
   let mut at = low.saturating_sub(NEAR);
   while at < high + NEAR {
      let Some(func) = ix.function(at) else {
         at += 1;
         continue;
      };
      at = func.end;
      if let Some((offset, true, state)) = borrows(ix, func.start)
         && offset == borrow
         && clears(ix, &func.steps(), state)
      {
         found.push(func.start);
      }
   }
   let remeasure = one("the server list's remeasure", &found)?;
   crate::locate::entry_hookable(ix, render)?;
   Ok(List {
      render,
      field,
      borrow,
      remeasure,
   })
}

/// Where a method of a `ListState` keeps its `RefCell`'s borrow count,
/// whether it borrows mutably, and the register holding the state: `s =
/// [self]`, then `[s+b]` checked against 0 and set to -1, or loaded and
/// checked against `isize::MAX`. Both checks read through `s`, so they stop at
/// its first write or call.
fn borrows(ix: &Index<'_>, func: usize) -> Option<(isize, bool, Reg)> {
   let first = ix.isa.arg(0)?;
   let head = ix.func(func).ok()?.head(24);
   let at = head.iter().position(
      |step| matches!(step.op, Op::Load { base, offset: 0, size: 8, .. } if base == first),
   )?;
   let Op::Load { reg: state, .. } = head[at].op else {
      return None;
   };
   let rest = until_written(&head[at + 1..head.len().min(at + 6)], state);
   match rest.first()?.op {
      Op::CmpMem {
         base,
         offset,
         size: 8,
         value: 0,
      } if base == state
         && rest.iter().any(|step| {
            step.op
               == Op::Store {
                  value: Value::Imm(u64::MAX),
                  base: state,
                  offset,
                  size: 8,
               }
         }) =>
      {
         Some((offset, true, state))
      },
      Op::Load {
         reg: count,
         base,
         offset,
         size: 8,
      } if base == state && compared_to_max(ix, &rest[1..], count) => Some((offset, false, state)),
      _ => None,
   }
}

/// Whether `count` is compared with `isize::MAX` loaded into another register,
/// before either changes.
fn compared_to_max(ix: &Index<'_>, steps: &[Step], count: Reg) -> bool {
   let steps = until_written(steps, count);
   steps.iter().enumerate().any(|(at, step)| {
      matches!(step.op, Op::Imm { reg: max, value } if value == isize::MAX as u64
         && until_written(&steps[at + 1..], max)
            .iter()
            .any(|step| compares(ix, step, count, max)))
   })
}

/// Whether `step` is a `cmp` of registers `a` and `b`, either way round.
fn compares(ix: &Index<'_>, step: &Step, a: Reg, b: Reg) -> bool {
   use iced_x86::{
      Decoder,
      DecoderOptions,
      Mnemonic,
      Register,
   };
   if !matches!(step.native, Native::X86(Mnemonic::Cmp)) {
      return false;
   }
   let Some(code) = ix.image.read(step.at, usize::from(step.len)) else {
      return false;
   };
   let insn = Decoder::with_ip(64, code, step.at as u64, DecoderOptions::NONE).decode();
   let gpr = |register: Register| {
      let full = register.full_register();
      Some(full)
         .filter(|full| full.is_gpr64())
         .and_then(|full| Reg::try_from(full.number()).ok())
   };
   let operands = (gpr(insn.op0_register()), gpr(insn.op1_register()));
   operands == (Some(a), Some(b)) || operands == (Some(b), Some(a))
}

/// Whether `steps` empty a hashbrown table kept in the state, as
/// `RawTable::clear` does: `memset(ctrl, 0xFF, bucket_mask + 17)` with `ctrl =
/// [s + c]` and `bucket_mask = [s + c + 8]`, `s` the borrowed state. `s` holds
/// the state from the borrow to the call, with no call before it, and each
/// argument keeps its value until the call.
fn clears(ix: &Index<'_>, steps: &[Step], state: Reg) -> bool {
   let (Some(first), Some(table), Some(fill), Some(len)) =
      (ix.isa.arg(0), ix.isa.arg(0), ix.isa.arg(1), ix.isa.arg(2))
   else {
      return false;
   };
   let Some(borrow) = steps.iter().position(|step| {
      matches!(step.op, Op::Load { reg, base, offset: 0, size: 8 } if reg == state && base == first)
   }) else {
      return false;
   };
   let kept = |from: usize, to: usize, reg: Reg| {
      steps[from + 1..to]
         .iter()
         .all(|step| step.writes & 1 << reg == 0)
   };
   steps.iter().enumerate().skip(borrow + 1).any(|(at, step)| {
      if !matches!(step.op, Op::Imm { reg, value: 0xFF } if reg == fill) {
         return false;
      }
      let Some(call) = steps[at + 1..steps.len().min(at + 5)]
         .iter()
         .position(flow::calls)
         .map(|after| at + 1 + after)
      else {
         return false;
      };
      if steps[borrow + 1..call].iter().any(flow::calls) || !kept(borrow, call, state) {
         return false;
      }
      let from = at.saturating_sub(8).max(borrow + 1);
      let find = |want: &dyn Fn(Op) -> bool| (from..call).rev().find(|&i| want(steps[i].op));
      let Some(ctrl_at) = find(
         &|op| matches!(op, Op::Load { reg, base, size: 8, .. } if reg == table && base == state),
      ) else {
         return false;
      };
      let Op::Load { offset: ctrl, .. } = steps[ctrl_at].op else {
         return false;
      };
      let Some(len_at) = find(
         &|op| matches!(op, Op::Offset { reg, offset, .. } if reg == len && offset == CTRL_TAIL),
      ) else {
         return false;
      };
      let Op::Offset { base: mask, .. } = steps[len_at].op else {
         return false;
      };
      let Some(mask_at) = (from..len_at).rev().find(|&i| {
         steps[i].op
            == Op::Load {
               reg:    mask,
               base:   state,
               offset: ctrl + 8,
               size:   8,
            }
      }) else {
         return false;
      };
      kept(ctrl_at, call, table)
         && kept(len_at, call, len)
         && kept(at, call, fill)
         && kept(mask_at, len_at, mask)
   })
}

/// `steps` up to the first call or write to `reg`.
fn until_written(steps: &[Step], reg: Reg) -> &[Step] {
   let end = steps
      .iter()
      .position(|step| flow::calls(step) || step.writes & 1 << reg != 0)
      .unwrap_or(steps.len());
   &steps[..end]
}

/// The one function loading `key`. Ids sit back to back without a NUL, so
/// this counts loads of the id's first byte, as `counts` does.
fn loader(ix: &Index<'_>, key: &[u8]) -> Found<usize> {
   let name = String::from_utf8_lossy(key);
   let mut funcs = ix
      .text(key)
      .into_iter()
      .flat_map(|at| ix.loads_of(at..at + 1))
      .map(|(site, _)| {
         ix.function(site)
            .map(|func| func.start)
            .ok_or_else(|| format!("the {name} load at {site:#x} is in no function"))
      })
      .collect::<Found<Vec<_>>>()?;
   funcs.sort_unstable();
   funcs.dedup();
   one(&format!("{name} loader"), &funcs)
}
