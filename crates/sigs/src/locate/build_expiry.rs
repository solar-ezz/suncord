//! The build-expiry killswitch: `types-foundation`'s `build_expiry` state,
//! the one answer every consumer of the build stamp reads.
//!
//! From the connection that drops the socket once the stamp is 14 days old
//! to the "This build expires in 7 days" nag and the "Build expired"
//! screen.

use crate::{
   Found,
   index::{
      Func,
      Index,
      Op,
      Step,
      Value,
      flow::{
         self,
         Val,
      },
   },
};

/// 14 days in milliseconds, added to the build stamp for the expiry instant.
const EXPIRY: u64 = 14 * 86_400_000;
/// 7 days in milliseconds, when the nag starts.
const NAG: u64 = 7 * 86_400_000;
/// The release channel the function dispatches on first, `+0x11` or `+0x12`
/// on the newer struct.
const CHANNEL: [isize; 2] = [0x11, 0x12];
/// Its alpha value, the channel builds expire on.
const ALPHA: u64 = 3;
/// How far into the function the channel compare sits: x86 tests only 3, arm64
/// walks 1, 2 and 3.
const OPENING: usize = 8;

/// `build_expiry`'s state function and its own "not expiring" tail.
#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
pub struct BuildExpiry {
   /// The function the runtime rewrites.
   pub state: usize,
   /// Where the tail storing the "not expiring" tag and returning starts. It
   /// reads nothing relative to where it runs, so its bytes work at `state`.
   pub tail:  usize,
   pub len:   usize,
}

/// Finds [`BuildExpiry`] among what the functions panicking in
/// `build_expiry.rs` call, two calls deep.
///
/// The state function opens on the release channel against alpha, holds the
/// 14- and 7-day constants, and ends one arm storing the zero tag through the
/// return slot and returning: that arm is the tail the rewrite copies to its
/// entry, read from the shipped code rather than assumed.
pub fn state(ix: &Index<'_>) -> Found<BuildExpiry> {
   let callees = |func: &Func<'_>| {
      func
         .calls()
         .into_iter()
         .filter_map(|callee| ix.function(callee).filter(|func| func.start == callee))
         .collect::<Vec<_>>()
   };
   let mut near = ix
      .source("build_expiry.rs")
      .iter()
      .flat_map(callees)
      .collect::<Vec<_>>();
   near.extend(near.iter().flat_map(callees).collect::<Vec<_>>());
   near.sort_unstable_by_key(|func| func.start);
   near.dedup_by_key(|func| func.start);
   let found = near
      .iter()
      .filter(|func| opens(&func.head(OPENING)))
      .filter_map(|func| expiry(ix, func))
      .collect::<Vec<_>>();
   crate::one("build expiry state", &found)
}

/// A one-byte load of the channel, then a compare against alpha.
fn opens(head: &[Step]) -> bool {
   let Some(load) = head.iter().position(|step| {
      matches!(step.op, Op::Load { offset, size: 1, .. } if CHANNEL.contains(&offset))
   }) else {
      return false;
   };
   head[load..]
      .iter()
      .any(|step| matches!(step.op, Op::Cmp { value: ALPHA, .. }))
}

fn expiry(ix: &Index<'_>, func: &Func<'_>) -> Option<BuildExpiry> {
   let steps = func.steps();
   // x86 adds the 14 days to a register and compares with the 7; arm64 builds
   // both with `mov` and `movk`.
   let holds = |want: u64| {
      steps.iter().any(|step| {
         match step.op {
            Op::Imm { value, .. } | Op::Cmp { value, .. } => value == want,
            Op::Offset { offset, .. } => u64::try_from(offset).is_ok_and(|offset| offset == want),
            _ => false,
         }
      })
   };
   if !holds(EXPIRY) || !holds(NAG) {
      return None;
   }
   let slot = ix.isa.slot()?;
   let mut tails = Vec::new();
   flow::walk(ix.isa, &steps, |at, step, regs| {
      let zero = match step.op {
         Op::Store {
            value,
            base,
            offset: 0,
            size: 4,
         } if base == slot => {
            match value {
               Value::Imm(value) => value == 0,
               Value::Reg(reg) => {
                  ix.isa.zero() == Some(reg) || regs[usize::from(reg)] == Val::Imm(0)
               },
            }
         },
         _ => false,
      };
      if zero {
         tails.push(at);
      }
   });
   let zero = ix.isa.zero();
   tails.into_iter().find_map(|at| tail(&steps, at, slot, zero)).map(|(tail, len)| {
      BuildExpiry {
         state: func.start,
         tail,
         len,
      }
   })
}

/// The tail around the zero store at `steps[at]`: the zeroing of its register
/// right before it unless it stores the zero register, then nothing but
/// moving the slot into the return register until the return.
fn tail(steps: &[Step], at: usize, slot: u8, zero: Option<u8>) -> Option<(usize, usize)> {
   let start = match (at.checked_sub(1).map(|before| steps[before].op), steps[at].op) {
      (_, Op::Store { value: Value::Imm(0), .. }) => at,
      (_, Op::Store { value: Value::Reg(stored), .. }) if zero == Some(stored) => at,
      (Some(Op::Imm { reg, value: 0 }), Op::Store { value: Value::Reg(stored), .. })
         if reg == stored =>
      {
         at - 1
      },
      _ => return None,
   };
   let after = steps.get(at + 1..)?;
   let ret = after.iter().position(|step| step.op == Op::Ret)?;
   let moves_slot = after[..ret]
      .iter()
      .all(|step| matches!(step.op, Op::Move { dst: 0, src } if src == slot));
   if ret > 1 || !moves_slot {
      return None;
   }
   let end = after[ret].at + usize::from(after[ret].len);
   Some((steps[start].at, end - steps[start].at))
}
