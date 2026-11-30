//! The build-expiry killswitch: `types-foundation`'s `build_expiry` state,
//! the one answer every consumer of the build stamp reads.
//!
//! From the connection that drops the socket once the stamp is 14 days old
//! to the "This build expires in 7 days" nag and the "Build expired"
//! screen.

use crate::{
   Found,
   index::{
      Index,
      Op,
      Reg,
      Step,
      Value,
   },
   one,
};

/// `0x48190800`: the stamp in milliseconds plus 14 days, the expiry instant.
const EXPIRY: &[u8] = &[0x00, 0x08, 0x19, 0x48];
/// `0x240C8400`: 7 days in milliseconds, when the nag starts.
const NAG: &[u8] = &[0x00, 0x84, 0x0C, 0x24];
const RAX: Reg = 0;

/// Where `build_expiry` answers the build stamp's state, the function whose
/// entry the runtime rewrites to its own "not expiring" tail.
///
/// The candidates are the functions holding the 14-day constant, and the
/// channel dispatch, the 7-day constant and the tail are checked through the
/// typed layer inside the candidate's bounds: the tail is the very
/// store-and-return the rewrite installs, so the result slot, the store
/// width and the return are read from the shipped bytes instead of assumed.
pub fn state(ix: &Index<'_>) -> Found<usize> {
   let mut states = ix
      .image
      .find_bytes(EXPIRY)
      .into_iter()
      .filter_map(|hit| ix.function(hit).map(|func| (func.start, func.end)))
      .filter(|&(state, end)| is_state(ix, state, end))
      .collect::<Vec<_>>();
   states.sort_unstable();
   states.dedup();
   let (state, _) = one("build expiry state", &states)?;
   Ok(state)
}

/// Whether the function at `state..end` answers the build stamp's state.
fn is_state(ix: &Index<'_>, state: usize, end: usize) -> bool {
   let steps = ix.func(state).map_or(Vec::new(), |func| func.steps());
   // The release channel at `+0x11` against 3 opens the function; the
   // checkpoint function beside it compares 1 and 2.
   let opens = matches!(
      steps.get(..3),
      Some(
         [
            Step {
               op: Op::Load {
                  offset: 0x11,
                  size: 1,
                  ..
               },
               ..
            },
            Step {
               op: Op::Cmp {
                  value: 3,
                  ..
               },
               ..
            },
            Step {
               op: Op::Branch(_),
               ..
            },
         ]
      )
   );
   if !opens {
      return false;
   }
   let body = ix.image.read(state, end - state).unwrap_or_default();
   let has = |needle: &[u8]| body.windows(needle.len()).any(|window| window == needle);
   if !has(NAG) {
      return false;
   }
   // The hidden result slot is the ABI's first argument register, and the
   // "not expiring" arm stores the zero tag through it and returns it.
   let slot = ix.isa.arg(0).unwrap_or(u8::MAX);
   steps.windows(3).any(|steps| {
      matches!(
         steps,
         [
            Step {
               op: Op::Store {
                  value: Value::Reg(value),
                  base,
                  offset: 0,
                  size: 4,
               },
               ..
            },
            Step {
               op: Op::Move {
                  dst,
                  src,
               },
               ..
            },
            Step {
               op: Op::Ret,
               ..
            },
         ] if *value == RAX && *base == slot && *dst == RAX && *src == slot
      )
   })
}
