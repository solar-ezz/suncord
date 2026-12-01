//! Locators for macOS Phoenix, the arm64 desktop client.

use phoenix_hook::{
   arm64::{
      self,
      Insn,
   },
   image::{
      Format,
      Image,
   },
};

/// `Some(out)` for the first arm `value` matches, else `None`, or without
/// `in value` a closure doing that to its argument.
macro_rules! pick {
   (in $value:expr, $($pat:pat $(if $guard:expr)? => $out:expr),+ $(,)?) => {
      match $value {
         $($pat $(if $guard)? => Some($out),)+
         _ => None,
      }
   };
   ($($arms:tt)+) => {
      |value| pick!(in value, $($arms)+)
   };
}

/// `cmp wN, #0xe`, written over the visibility guard's `cmp wN, #0xf`.
#[must_use]
pub const fn lowered_guard(cmp: u32) -> u32 {
   (cmp & !(0xFFF << 10)) | (0xE << 10)
}

/// `fn`'s instructions with each outlined stub inlined: a `bl` to a short
/// frameless stub becomes the stub's instructions, and its tail `b T` a `bl T`.
/// A stub's instructions carry its call's address.
#[must_use]
pub fn flattened_at(image: &Image<'_>, func: usize) -> Vec<(usize, Insn)> {
   let Some((_, body)) = arm64::function(image, func) else {
      return Vec::new();
   };
   let mut out = Vec::with_capacity(body.len());
   let span = body.first().map_or(0, |&(pc, _)| pc)..body.last().map_or(0, |&(pc, _)| pc + 4);
   // Linux builds also leave a function through a tail `b` into an outlined
   // epilogue (`mov w2, #size; add sp, ..; b memcpy`).
   let elf = image.format == Format::Elf;
   for (pc, insn) in body {
      if elf
         && let Insn::B { target } = insn
         && !span.contains(&target)
         && let Some((prefix, tail)) = stub(image, target)
      {
         out.extend(prefix.into_iter().map(|insn| (pc, insn)));
         out.push((pc, tail.map_or(Insn::Ret, |tail| Insn::B { target: tail })));
         continue;
      }
      let Some((prefix, tail)) = calls(&[insn]).next().and_then(|target| stub(image, target))
      else {
         out.push((pc, insn));
         continue;
      };
      out.extend(prefix.into_iter().map(|insn| (pc, insn)));
      out.extend(tail.map(|tail| (pc, Insn::Bl { target: tail })));
   }
   out
}

/// A stub's instructions before its `b T` (with `T`) or `ret` (without).
fn stub(image: &Image<'_>, at: usize) -> Option<(Vec<Insn>, Option<usize>)> {
   // Linux arm64 builds outline longer runs, such as a handler setter's
   // stores, epilogue and `mov w2, #size; b memcpy` in one 9-instruction stub.
   let elf = image.format == Format::Elf;
   let most = if elf { 12 } else { 6 };
   let mut prefix = Vec::new();
   let code = image.read(at, most * 4).or_else(|| image.read(at, 6 * 4))?;
   for (_, insn) in arm64::decode_all(code, at) {
      match insn {
         // A lone `b` is a linker veneer, which ELF builds past the 128 MB
         // `bl` reach put in front of far stubs.
         Insn::B { target } if elf && prefix.is_empty() && target != at => {
            return stub_behind_veneer(image, target).or(Some((prefix, Some(target))));
         },
         Insn::B { target } => return Some((prefix, Some(target))),
         Insn::Ret => return Some((prefix, None)),
         Insn::Bl { .. }
         | Insn::BCond { .. }
         | Insn::Cbz { .. }
         | Insn::Tbz { .. }
         | Insn::Br { .. }
         | Insn::Blr { .. }
         | Insn::Writeback { .. } => return None,
         other => prefix.push(other),
      }
   }
   None
}

/// The stub a veneer jumps to, unless that is itself another veneer.
fn stub_behind_veneer(image: &Image<'_>, at: usize) -> Option<(Vec<Insn>, Option<usize>)> {
   let first = arm64::decode_all(image.read(at, 4)?, at).next()?.1;
   if matches!(first, Insn::B { .. }) {
      return None;
   }
   stub(image, at)
}

fn calls(code: &[Insn]) -> impl Iterator<Item = usize> + '_ {
   code
      .iter()
      .filter_map(pick!(&Insn::Bl { target } => target))
}

