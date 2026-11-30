//! Locators for the Android and iOS hosts, one Rust tree.

use crate::{
   Found,
   index::{
      Func,
      Index,
      Op,
      Step,
      flow,
   },
   one,
};

/// The access gate's two evaluators, which open it when both return
/// `Some(true)`. They share a body: compare the gate state with 2, read a
/// flag byte off the first argument, and return 2 (`None`) early.
pub fn access_gate(ix: &Index<'_>) -> Found<[usize; 2]> {
   const HEAD: usize = 12;
   let this = ix.isa.arg(0).ok_or("no first argument register")?;
   let ret = ix.isa.ret();
   let shaped = |head: &[Step]| {
      let mut ops = head.iter().map(|step| step.op);
      ops.any(|op| matches!(op, Op::Cmp { value: 2, .. }))
         && ops.any(|op| matches!(op, Op::Load { base, size: 1, .. } if base == this))
         && ops.any(|op| matches!(op, Op::Imm { reg, value: 2 } if reg == ret))
         && ops.next() == Some(Op::Ret)
   };
   let mut evaluators = ix
      .heads(HEAD, shaped)
      .into_iter()
      .map(|func| func.start)
      .collect::<Vec<usize>>();
   evaluators.sort_unstable();
   match evaluators[..] {
      [first, second] => Ok([first, second]),
      _ => {
         Err(format!(
            "access gate matched {} evaluators",
            evaluators.len()
         ))
      },
   }
}

/// The iOS build expiry check, which writes `Valid` (0), `ExpiringSoon` (1)
/// or `Expired` (2) to its `sret` return slot.
///
/// Anchored from the disconnect helper that logs `"build expired:
/// disconnecting"`: its first call is the expiry coordinator, which evaluates
/// the current status into its own `sret` slot by calling this leaf evaluator.
pub fn build_expiry(ix: &Index<'_>) -> Found<usize> {
   let disconnect = ix
      .literal(b"build expired: disconnecting")
      .one("build expiry disconnect")?;
   let check = disconnect.call(0)?;
   let sret = ix.isa.sret();
   let mut forwarded = Vec::new();
   flow::follow(ix.isa, &check.flat_steps(), sret, |step, holds| {
      if let Op::Call(target) = step.op
         && holds(sret)
      {
         forwarded.push(target);
      }
   });
   forwarded.sort_unstable();
   forwarded.dedup();
   let evaluator = if forwarded.is_empty() {
      // If the coordinator stops forwarding its own `sret` directly (for
      // example by evaluating into a stack temp), pick the unique leaf callee
      // that writes a discriminant to `[sret]`.
      let mut leaves = check.calls();
      leaves.sort_unstable();
      leaves.dedup();
      leaves.retain(|&target| {
         ix.func(target)
            .is_ok_and(|func| is_leaf(&func) && writes_discriminant(ix, &func))
      });
      one("build expiry check", &leaves)?
   } else {
      one("build expiry check", &forwarded)?
   };
   let func = ix.func(evaluator)?;
   if !writes_discriminant(ix, &func) {
      return Err(format!(
         "build expiry check at {evaluator:#x} does not write its return slot"
      ));
   }
   Ok(evaluator)
}

fn is_leaf(func: &Func<'_>) -> bool {
   func.calls().is_empty() && !func.steps().iter().any(flow::calls)
}

/// Whether `func` stores a 1- or 4-byte discriminant at offset 0 of its `sret`
/// slot (matching the `str wzr, [x8]; ret` patch).
fn writes_discriminant(ix: &Index<'_>, func: &Func<'_>) -> bool {
   let sret = ix.isa.sret();
   let mut writes = false;
   flow::follow(ix.isa, &func.flat_steps(), sret, |step, holds| {
      match step.op {
         Op::Store {
            base,
            offset: 0,
            size: 1 | 4,
            ..
         }
         | Op::StorePair {
            base,
            offset: 0,
            size: 4,
            ..
         } if holds(base) => writes = true,
         _ => {},
      }
   });
   writes
}
