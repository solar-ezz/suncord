//! Discord's native modal overlay and GPUI's next-frame scheduler.

use std::collections::{
   BTreeSet,
   HashSet,
   VecDeque,
};

use iced_x86::{
   Decoder,
   FlowControl,
   Mnemonic,
};
use phoenix_hook::arm64::Insn;

use crate::{
   Found,
   index::{
      Index,
      Native,
      Op,
      Step,
      flow::{
         Val,
         walk,
      },
   },
   one,
};

/// GPUI's next-frame scheduler, `fn(window, app)`: the short caller of
/// `on_next_frame_notify` (which boxes a 12-byte closure) reached from the
/// `modal-layer-scrim` calls.
pub fn animation_frame(ix: &Index<'_>) -> Found<usize> {
   const ROOT_STEPS: usize = 28;
   const DEPTH: usize = 4;
   const VISITS: usize = 96;
   let scrim = one("modal-layer-scrim", &ix.text(b"modal-layer-scrim"))?;
   let roots = ix
      .loads_of(scrim..scrim + 1)
      .into_iter()
      .filter_map(|(site, _)| Some((ix.function(site)?.steps(), site)))
      .flat_map(|(steps, site)| {
         let after = steps
            .into_iter()
            .skip_while(move |step| step.at != site)
            .skip(1);
         after.take(ROOT_STEPS).filter_map(|step| {
            match step.op {
               Op::Call(callee) => Some(callee),
               _ => None,
            }
         })
      })
      .filter(|&callee| ix.func(callee).is_ok())
      .collect::<BTreeSet<usize>>();
   let targets = |start: usize| {
      let mut calls = ix
         .func(start)
         .map_or_else(|_| Vec::new(), |func| func.calls());
      calls.retain(|&callee| callee != start && ix.func(callee).is_ok());
      calls.sort_unstable();
      calls.dedup();
      calls
   };

   let mut queue = roots.iter().map(|&root| (root, 0)).collect::<VecDeque<_>>();
   let mut visited = roots.into_iter().collect::<HashSet<usize>>();
   let mut edges = Vec::new();
   while let Some((func, depth)) = queue.pop_front() {
      if depth >= DEPTH || visited.len() > VISITS {
         continue;
      }
      for callee in targets(func) {
         if notifies(ix, callee) {
            edges.push((func, callee));
         } else if visited.insert(callee) {
            queue.push_back((callee, depth + 1));
         }
      }
   }
   let notifiers = edges
      .iter()
      .map(|&(_, callee)| callee)
      .collect::<BTreeSet<_>>();
   let notify = one(
      "on_next_frame_notify",
      &notifiers.into_iter().collect::<Vec<_>>(),
   )?;
   let parents = edges
      .iter()
      .filter(|&&(_, callee)| callee == notify)
      .map(|&(parent, _)| parent)
      .collect::<HashSet<usize>>();
   let siblings = parents
      .iter()
      .flat_map(|&parent| targets(parent))
      .collect::<HashSet<usize>>();
   let frames = ix
      .func(notify)?
      .callers()
      .filter(|caller| {
         let calls = targets(caller.start);
         !parents.contains(&caller.start)
            && caller.size() <= 260
            && (3..=5).contains(&calls.len())
            && calls.contains(&notify)
            && calls.iter().all(|callee| siblings.contains(callee))
      })
      .into_iter()
      .map(|caller| caller.start)
      .collect::<Vec<_>>();
   one("animation_frame", &frames)
}

/// Whether `start` is `on_next_frame_notify`: it boxes a 12-byte closure
/// (`alloc(12, 4)`) and calls through a pointer.
fn notifies(ix: &Index<'_>, start: usize) -> bool {
   let (Some(size_arg), Some(align_arg)) = (ix.isa.arg(0), ix.isa.arg(1)) else {
      return false;
   };
   let Ok(func) = ix.func(start) else {
      return false;
   };
   if !(80..=640).contains(&func.size()) {
      return false;
   }
   let steps = func.flat_steps();
   let mut boxes = false;
   walk(ix.isa, &steps, |_, step, regs| {
      boxes |= matches!(step.op, Op::Call(_))
         && regs[usize::from(size_arg)] == Val::Imm(12)
         && regs[usize::from(align_arg)] == Val::Imm(4);
   });
   let indirect = |step: &Step| {
      match step.native {
         Native::X86(Mnemonic::Call) => {
            ix.image
               .read(step.at, usize::from(step.len))
               .is_some_and(|code| {
                  let insn = Decoder::with_ip(64, code, step.at as u64, 0).decode();
                  insn.flow_control() == FlowControl::IndirectCall
               })
         },
         Native::Arm64(Insn::Blr { .. }) => true,
         _ => false,
      }
   };
   boxes && steps.iter().any(indirect)
}
