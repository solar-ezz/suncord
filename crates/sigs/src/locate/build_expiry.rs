//! The build-expiry killswitch: `types-foundation`'s `build_expiry` state,
//! the one answer every consumer of the build stamp reads.
//!
//! From the connection that drops the socket once the stamp is 14 days old
//! to the "This build expires in 7 days" nag and the "Build expired"
//! screen.

use phoenix_hook::pattern::Pattern;

use crate::{
   Found,
   index::{
      Index,
      Isa,
      Op,
      Reg,
      Step,
      Value,
   },
   one,
};

/// `0x48190800` on x86-64, as the `add`'s immediate: the stamp in
/// milliseconds plus 14 days, the expiry instant.
const EXPIRY: &[u8] = &[0x00, 0x08, 0x19, 0x48];
/// `movk w?, #0x4819, lsl #16` on arm64, the same constant's high half.
const EXPIRY_ARM: Pattern = Pattern::new("?? 03 A9 72");
/// `0x240C8400`: 7 days in milliseconds, when the nag starts, as the x86-64
/// `cmp`'s immediate.
const NAG: &[u8] = &[0x00, 0x84, 0x0C, 0x24];
/// `movk w?, #0x240C, lsl #16`: the same 7-day constant's high half.
const NAG_ARM: Pattern = Pattern::new("?? 81 A4 72");
/// `movk w?, #0x31B5, lsl #16`: the high half of the magic the remaining
/// days are divided by.
const DAYS_ARM: Pattern = Pattern::new("?? 36 A6 72");
const RAX: Reg = 0;
/// arm64 passes the hidden return slot in `x8`.
const SLOT_ARM: Reg = 8;

/// Where `build_expiry` answers the build stamp's state, the function whose
/// entry the runtime rewrites to its own "not expiring" tail.
///
/// The candidates are the functions holding the 14-day constant, and the
/// channel dispatch, the 7-day constant and the tail are checked through the
/// typed layer inside the candidate's bounds: the tail is the very
/// store-and-return the rewrite installs, so the result slot, the store
/// width and the return are read from the shipped bytes instead of assumed.
pub fn state(ix: &Index<'_>) -> Found<usize> {
   let hits = match ix.isa {
      Isa::X86_64 { .. } => ix.image.find_bytes(EXPIRY),
      Isa::Aarch64 => ix
         .image
         .scan(EXPIRY_ARM)
         .into_iter()
         .filter(|hit| hit.is_multiple_of(4))
         .collect(),
      Isa::Thumb2 => Vec::new(),
   };
   let mut states = hits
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
   let opens = match ix.isa {
      Isa::X86_64 { .. } => opens_x86(&steps),
      Isa::Aarch64 => opens_arm(&steps),
      Isa::Thumb2 => false,
   };
   if !opens {
      return false;
   }
   let body = ix.image.read(state, end - state).unwrap_or_default();
   match ix.isa {
      Isa::X86_64 { .. } => holds_x86(ix, &steps, body),
      Isa::Aarch64 => holds_arm(&steps, body),
      Isa::Thumb2 => false,
   }
}

/// The release channel at `+0x11` or, on the newer struct, `+0x12`, against
/// 3; the checkpoint function beside it compares 1 and 2.
fn opens_x86(steps: &[Step]) -> bool {
   steps.windows(3).any(|steps| {
      matches!(
         steps,
         [
            Step {
               op: Op::Load {
                  offset: 0x11 | 0x12,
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
   })
}

/// The release channel at `+0x11` against 1, 2 and 3.
fn opens_arm(steps: &[Step]) -> bool {
   matches!(
      steps.get(..7),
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
                  value: 1,
                  ..
               },
               ..
            },
            Step {
               op: Op::Branch(_),
               ..
            },
            Step {
               op: Op::Cmp {
                  value: 2,
                  ..
               },
               ..
            },
            Step {
               op: Op::Branch(_),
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
   )
}

/// The 7-day constant, and the tail that stores the zero tag through the
/// hidden result slot and returns it.
fn holds_x86(ix: &Index<'_>, steps: &[Step], body: &[u8]) -> bool {
   body.windows(NAG.len())
      .any(|window| window == NAG)
      && returns_slot(ix, steps)
}

/// The 7-day and days constants, and the tail that stores the zero tag
/// through the `x8` result slot and returns it.
fn holds_arm(steps: &[Step], body: &[u8]) -> bool {
   if NAG_ARM.find_in(body).is_empty() || DAYS_ARM.find_in(body).is_empty() {
      return false;
   }
   steps.windows(2).any(|steps| {
      matches!(
         steps,
         [
            Step {
               op: Op::Store {
                  value: Value::Reg(_),
                  base,
                  offset: 0,
                  size: 4,
               },
               ..
            },
            Step {
               op: Op::Ret,
               ..
            },
         ] if *base == SLOT_ARM
      )
   })
}

/// Whether the "not expiring" arm stores the zero tag through the hidden
/// result slot and returns it: the very `mov [slot], eax; mov rax, slot;
/// ret` the rewrite installs at the entry.
fn returns_slot(ix: &Index<'_>, steps: &[Step]) -> bool {
   let Some(slot) = ix.isa.arg(0) else {
      return false;
   };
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
