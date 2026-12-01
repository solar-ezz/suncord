//! Locators for macOS Phoenix, the arm64 desktop client.

use std::collections::HashMap;

use phoenix_hook::{
   arm64::{
      self,
      Insn,
      Reg,
      decode_at,
   },
   image::{
      Format,
      Image,
   },
   pattern::Pattern,
};

use crate::{
   Found,
   http::{
      DesktopHttpTransport,
      RequestLayout,
      ResponseLayout,
      find_vtable_method_slots,
   },
   one,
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

/// The shell script Discord's updater runs to start Discord again once it has
/// quit: it waits for the old pid, opens the app bundle and removes the old
/// build.
pub const RELAUNCH_SCRIPT: &[u8] =
   br#"while kill -0 "$0" 2>/dev/null; do sleep 0.2; done; /usr/bin/open -n "$1"; rm -rf "$2""#;

pub fn relaunch_script(image: &Image<'_>) -> Found<usize> {
   one("relaunch script", &image.find_data(RELAUNCH_SCRIPT))
}

fn words(code: &[u8]) -> impl Iterator<Item = u32> {
   code
      .as_chunks::<4>()
      .0
      .iter()
      .map(|&word| u32::from_le_bytes(word))
}

fn code_words(image: &Image<'_>) -> impl Iterator<Item = (usize, u32)> {
   let segments = image.segments.iter().filter(|segment| segment.executable);
   segments.flat_map(|segment| {
      words(&segment.bytes)
         .enumerate()
         .map(|(index, word)| (segment.addr + index * 4, word))
   })
}

fn sorted<T: Ord>(mut values: Vec<T>) -> Vec<T> {
   values.sort_unstable();
   values.dedup();
   values
}

fn refs_to(image: &Image<'_>, anchors: &[usize]) -> Vec<(usize, usize)> {
   let mut ranges = anchors.iter().map(|&at| at..at + 1).collect::<Vec<_>>();
   ranges.sort_unstable_by_key(|range| range.start);
   arm64::code_refs(image, &ranges)
}

/// The functions that load or call any of `anchors`, each once, in address
/// order.
fn loaders(image: &Image<'_>, anchors: &[usize]) -> Vec<usize> {
   let elf = image.function_starts.is_none();
   let mut found = Vec::new();
   for (site, _) in refs_to(image, anchors) {
      let Some(func) = image.function_containing(site) else {
         continue;
      };
      // ELF builds outline a template load with its call (`adrp x0; add x0;
      // .. b format`), so the stub's callers are the loaders.
      let outlined = elf
         && image
            .function_bounds(func)
            .is_some_and(|(start, end)| end - start <= 12 * 4)
         && stub(image, func).is_some();
      if outlined {
         found.extend(
            refs_to(image, &[func])
               .into_iter()
               .filter_map(|(caller, _)| image.function_containing(caller)),
         );
      } else {
         found.push(func);
      }
   }
   let mut found = sorted(found);
   found.dedup();
   found
}

/// `mov w0, #2; ret`: the access function's "no gate".
pub const NO_GATE: [u8; 8] = [0x40, 0x00, 0x80, 0x52, 0xC0, 0x03, 0x5F, 0xD6];

/// `mov w0, #0; ret`: `enforced` answering false.
pub const NOT_ENFORCED: [u8; 8] = [0x00, 0x00, 0x80, 0x52, 0xC0, 0x03, 0x5F, 0xD6];

/// [`DesktopHttpTransport::locate`] for arm64.
///
/// It finds `send` by the anchor string it loads, its `dyn Transport` slots by
/// value, and the `SendFuture` vtable by the `adrp` pair that loads it in
/// `send` or a small callee that boxes the future. The host allocator is not
/// located, so response bodies keep Discord's own buffers.
pub fn http_transport(image: &Image<'_>) -> Found<DesktopHttpTransport> {
   let anchors = image.find_data(crate::http::HOST_FILE_ANCHOR);
   let anchor = one("transport anchor", &anchors)?;
   let sites = refs_to(image, &[anchor])
      .into_iter()
      .filter_map(|(site, _)| image.function_containing(site))
      .collect::<Vec<_>>();
   let send_fn = one("transport anchor load", &sites)?;
   let send_slots = find_vtable_method_slots(image, send_fn, 1..=0x2000);
   if send_slots.is_empty() {
      return Err("no Transport vtable holds ReqwestTransport::send".to_owned());
   }
   let (_, body) = arm64::function(image, send_fn).ok_or("send has no bounds")?;
   let send_bounds = image.function_bounds(send_fn).ok_or("send has no bounds")?;
   let small = |at: usize| {
      image
         .function_bounds(at)
         .filter(|&(start, end)| start == at && end - start <= 0x80)
   };
   let boxers = body
      .iter()
      .filter_map(pick!(&(_, Insn::Bl { target }) => small(target)?))
      .collect::<Vec<_>>();
   let mut found = future_vtables(image, &boxers);
   if found.is_empty() {
      found = future_vtables(image, &[send_bounds]);
   }
   let [(vtable, poll_fn)] = found[..] else {
      return Err(format!("{} SendFuture vtable candidates", found.len()));
   };
   let mut poll_slots = find_vtable_method_slots(image, poll_fn, 0x100..=0x4000);
   if !poll_slots.contains(&(vtable + 24)) {
      poll_slots.push(vtable + 24);
   }
   Ok(DesktopHttpTransport {
      send_slots,
      send_fn,
      request: request_layout(image, send_fn)?,
      poll_slots,
      poll_fn,
      response: poll_response_layout(image, poll_fn),
      host_alloc: None,
      host_dealloc: None,
   })
}

/// Decodes `send`'s request layout (`body`, `url`, `method`) on arm64 by
/// following `x1` through `Client::request`, the `HeaderMap` copy, and the body
/// tag jump table.
fn request_layout(image: &Image<'_>, send_fn: usize) -> Found<RequestLayout> {
   request_layout_in(&flattened(image, send_fn))
}

#[expect(
   clippy::too_many_lines,
   reason = "tracks request registers, stack copies and jump-table dispatch in one pass"
)]
fn request_layout_in(code: &[Insn]) -> Found<RequestLayout> {
   use crate::http::{
      BODY_SIZE,
      HEADER_MAP_SIZE,
      STRING_SIZE,
   };

   #[derive(Clone, Copy)]
   enum Val {
      Req(usize),
      Stack(usize),
      Field(usize),
      Table(usize),
      Imm(usize),
   }

   let mut regs = [None::<Val>; 32];
   let mut qregs = [None::<usize>; 32];
   let mut stack_copies = HashMap::<usize, usize>::new();
   regs[1] = Some(Val::Req(0));

   let resolve_arg = |val: Option<Val>, copies: &HashMap<usize, usize>| {
      match val {
         Some(Val::Req(off)) => Some(off),
         Some(Val::Stack(slot)) => copies.get(&slot).copied(),
         _ => None,
      }
   };

   let mut prev_call: Option<(Option<usize>, Option<usize>)> = None;
   let mut method_url: Option<(Option<usize>, Option<usize>)> = None;
   let mut dispatches = Vec::new();

   for &insn in code {
      if let Some((load, rt, rn, off)) = simd_q(insn) {
         if load {
            qregs[usize::from(rt)] = match regs[usize::from(rn)] {
               Some(Val::Req(base)) => base.checked_add_signed(off),
               _ => None,
            };
         } else if let Some(field) = qregs[usize::from(rt)] {
            let slot = if rn == 31 {
               usize::try_from(off).ok()
            } else if let Some(Val::Stack(base)) = regs[usize::from(rn)] {
               base.checked_add_signed(off)
            } else {
               None
            };
            if let Some(slot) = slot {
               stack_copies.insert(slot, field);
            }
         }
         continue;
      }
      if let Some((load, rt, rt2, rn, off)) = pair(insn) {
         if load {
            let base = match regs[usize::from(rn)] {
               Some(Val::Req(base)) => Some(base),
               _ => None,
            };
            regs[usize::from(rt)] = base.and_then(|b| b.checked_add_signed(off)).map(Val::Field);
            regs[usize::from(rt2)] = base
               .and_then(|b| b.checked_add_signed(off + 8))
               .map(Val::Field);
         }
         continue;
      }
      if let Some((rt, rn, rm)) = indexed_load(insn) {
         regs[usize::from(rt)] = match (regs[usize::from(rn)], regs[usize::from(rm)]) {
            (_, Some(Val::Field(off))) | (Some(Val::Field(off)), _) => Some(Val::Table(off)),
            _ => None,
         };
         continue;
      }
      if let Some((rd, rn, rm)) = add_reg(insn) {
         regs[usize::from(rd)] = match (regs[usize::from(rn)], regs[usize::from(rm)]) {
            (_, Some(Val::Table(off) | Val::Field(off)))
            | (Some(Val::Table(off) | Val::Field(off)), _) => Some(Val::Table(off)),
            _ => None,
         };
         continue;
      }

      match insn {
         Insn::MovReg { rd, rm, .. } => regs[usize::from(rd)] = regs[usize::from(rm)],
         Insn::MovZ { rd, imm, .. } => {
            regs[usize::from(rd)] = usize::try_from(imm).ok().map(Val::Imm);
         },
         Insn::AddImm { rd, rn, imm } => {
            if rd != 31 {
               regs[usize::from(rd)] = if rn == 31 {
                  Some(Val::Stack(imm))
               } else {
                  match regs[usize::from(rn)] {
                     Some(Val::Req(base)) => Some(Val::Req(base + imm)),
                     Some(Val::Stack(base)) => Some(Val::Stack(base + imm)),
                     _ => None,
                  }
               };
            }
         },
         Insn::Load { rt, rn, offset, .. } => {
            regs[usize::from(rt)] = match regs[usize::from(rn)] {
               Some(Val::Req(base)) => Some(Val::Field(base + offset)),
               _ => None,
            };
         },
         Insn::Writeback {
            rt,
            rn,
            imm,
            load: true,
         } => {
            let next = match regs[usize::from(rn)] {
               Some(Val::Req(base)) => base.checked_add_signed(imm),
               _ => None,
            };
            regs[usize::from(rn)] = next.map(Val::Req);
            regs[usize::from(rt)] = next.map(Val::Field);
         },
         Insn::Store { rt, rn, offset, .. } => {
            if let Some(Val::Field(field)) = regs[usize::from(rt)] {
               let slot = if rn == 31 {
                  Some(offset)
               } else if let Some(Val::Stack(base)) = regs[usize::from(rn)] {
                  Some(base + offset)
               } else {
                  None
               };
               if let Some(slot) = slot {
                  stack_copies.insert(slot, field);
               }
            }
         },
         Insn::Br { rn } => {
            if let Some(Val::Table(off)) = regs[usize::from(rn)] {
               dispatches.push(off);
            }
         },
         Insn::Bl { .. } => {
            if method_url.is_none()
               && matches!(regs[1], Some(Val::Req(0)))
               && matches!(regs[2], Some(Val::Imm(HEADER_MAP_SIZE)))
            {
               method_url = prev_call;
            }
            prev_call = Some((
               resolve_arg(regs[1], &stack_copies),
               resolve_arg(regs[2], &stack_copies),
            ));
            for slot in &mut regs[..=18] {
               *slot = None;
            }
            qregs = [None; 32];
         },
         Insn::Adrp { rd, .. }
         | Insn::Adr { rd, .. }
         | Insn::MovN { rd, .. }
         | Insn::Cset { rd, .. } => {
            regs[usize::from(rd)] = None;
         },
         _ => {},
      }
   }

   let Some((Some(method), Some(url))) = method_url else {
      return Err(format!(
         "the request call takes {method_url:x?}, not a method and URL"
      ));
   };
   let dispatches = sorted(dispatches);
   let [body] = dispatches[..] else {
      return Err(format!("{dispatches:#x?} could each be the body's tag"));
   };
   let mut fields = [
      (0, HEADER_MAP_SIZE),
      (body, BODY_SIZE),
      (url, STRING_SIZE),
      (method, STRING_SIZE),
   ];
   fields.sort_unstable();
   if fields
      .windows(2)
      .any(|pair| pair[0].0 + pair[0].1 > pair[1].0)
      || fields.iter().any(|&(offset, _)| !offset.is_multiple_of(8))
   {
      return Err(format!(
         "body {body:#x}, url {url:#x} and method {method:#x} overlap"
      ));
   }
   Ok(RequestLayout { body, url, method })
}

/// Measures `SendFuture::poll`'s return size and decodes its `ResponseLayout`.
fn poll_response_layout(image: &Image<'_>, poll_fn: usize) -> Found<ResponseLayout> {
   let code = flattened(image, poll_fn);
   let size = poll_result_size_in(&code);
   if size <= crate::http::BUFFERED_RESULT_SIZE {
      return Ok(ResponseLayout::Buffered);
   }
   stream_response_layout_in(&code, size, |vtable| is_stream_vtable(image, vtable))
      .ok_or_else(|| format!("poll writes {size:#x} bytes of its result"))
}

fn is_stream_vtable(image: &Image<'_>, vtable: usize) -> bool {
   let read = |at: usize| image.read_usize(vtable + at);
   let (Some(drop_fn), Some(size), Some(align), Some(poll_next), Some(size_hint)) =
      (read(0), read(8), read(16), read(24), read(32))
   else {
      return false;
   };
   image.is_function(drop_fn)
      && image.is_function(poll_next)
      && image.is_function(size_hint)
      && (1..=0x1000).contains(&size)
      && align.is_power_of_two()
      && align <= 64
}

fn stream_response_layout_in(
   code: &[Insn],
   size: usize,
   valid_vtable: impl Fn(usize) -> bool,
) -> Option<ResponseLayout> {
   let mut regs: Regs = [None; 32];
   regs[8] = Some(Held::SelfAt(0));

   let mut body = None::<usize>;
   let mut status = None::<usize>;
   let mut err_tag = None::<u64>;
   let mut pending_tag = None::<u64>;
   let mut stream_tag_off = None::<usize>;

   for &insn in code {
      if let Some((false, rt, _, rn, off)) = pair(insn)
         && let Some(Held::SelfAt(base)) = regs[usize::from(rn)]
         && let Some(at) = base.checked_add_signed(off)
         && let Some(Held::Imm(tag)) = regs[usize::from(rt)]
      {
         if at == 0 && tag < 16 {
            err_tag = Some(tag);
         } else if tag == 1 {
            stream_tag_off = Some(at);
         }
      } else if let Insn::Store {
         rt,
         rn,
         offset,
         size: store_size,
      } = insn
         && let Some(Held::SelfAt(base)) = regs[usize::from(rn)]
      {
         let at = base + offset;
         if store_size == 8
            && at == 0
            && let Some(Held::Imm(tag)) = regs[usize::from(rt)]
         {
            if tag == u64::MAX {
               pending_tag = Some(tag);
            } else if tag < 16 {
               err_tag = Some(tag);
            }
         } else if store_size == 8
            && let Some(Held::Addr(vtable) | Held::Page(vtable)) = regs[usize::from(rt)]
            && let Some(tag_off) = stream_tag_off
            && at == tag_off + 0x10
            && valid_vtable(vtable)
         {
            body = Some(tag_off);
         } else if store_size == 2
            && let Some(body_off) = body
            && at >= body_off + 0x28
            && status.is_none()
         {
            status = Some(at);
         }
      }
      step(&mut regs, insn);
   }

   let (Some(body), Some(status), Some(err_tag), Some(pending_tag)) =
      (body, status, err_tag, pending_tag)
   else {
      return None;
   };
   if body != crate::http::STREAMED_BODY
      || size > crate::http::STREAMED_RESULT_SIZE
      || err_tag != 2
      || pending_tag != u64::MAX
      || status + 2 > size
      || !status.is_multiple_of(2)
   {
      return None;
   }
   Some(ResponseLayout::Streamed { status })
}

fn poll_result_size_in(code: &[Insn]) -> usize {
   let mut regs: Regs = [None; 32];
   regs[8] = Some(Held::SelfAt(0));
   let mut max = 0usize;

   for &insn in code {
      if let Some((false, _, rn, off)) = simd_q(insn) {
         if let Some(Held::SelfAt(base)) = regs[usize::from(rn)]
            && let Some(end) = base.checked_add_signed(off + 16)
         {
            max = max.max(end);
         }
      } else if let Some((rn, off)) = simd_q_pair_store(insn) {
         if let Some(Held::SelfAt(base)) = regs[usize::from(rn)]
            && let Some(end) = base.checked_add_signed(off + 32)
         {
            max = max.max(end);
         }
      } else if let Some((false, _, _, rn, off)) = pair(insn) {
         if let Some(Held::SelfAt(base)) = regs[usize::from(rn)]
            && let Some(end) = base.checked_add_signed(off + 16)
         {
            max = max.max(end);
         }
      } else if let Insn::Store {
         rn, offset, size, ..
      } = insn
      {
         if let Some(Held::SelfAt(base)) = regs[usize::from(rn)] {
            max = max.max(base + offset + size);
         }
      } else if let Insn::Bl { .. } = insn
         && let (Some(Held::SelfAt(base)), Some(Held::Imm(len))) = (regs[0], regs[2])
         && let Ok(len) = usize::try_from(len)
      {
         max = max.max(base + len);
      }
      step(&mut regs, insn);
   }
   (max + 7) & !7
}

const fn simd_q(insn: Insn) -> Option<(bool, u8, u8, isize)> {
   let Insn::Other(word) = insn else {
      return None;
   };
   let rt = (word & 31) as u8;
   let rn = ((word >> 5) & 31) as u8;
   match word {
      _ if word & 0xFFC0_0000 == 0x3D80_0000 => {
         Some((
            false,
            rt,
            rn,
            (((word >> 10) & 0xFFF).cast_signed() as isize) * 16,
         ))
      },
      _ if word & 0xFFC0_0000 == 0x3DC0_0000 => {
         Some((
            true,
            rt,
            rn,
            (((word >> 10) & 0xFFF).cast_signed() as isize) * 16,
         ))
      },
      _ if word & 0xFFE0_0C00 == 0x3C80_0000 => {
         let imm = (((word >> 12) & 0x1FF) << 23).cast_signed() >> 23;
         Some((false, rt, rn, imm as isize))
      },
      _ if word & 0xFFE0_0C00 == 0x3CC0_0000 => {
         let imm = (((word >> 12) & 0x1FF) << 23).cast_signed() >> 23;
         Some((true, rt, rn, imm as isize))
      },
      _ => None,
   }
}

const fn simd_q_pair_store(insn: Insn) -> Option<(u8, isize)> {
   let Insn::Other(word) = insn else {
      return None;
   };
   if word & 0xFFC0_0000 != 0xAD00_0000 {
      return None;
   }
   let rn = ((word >> 5) & 31) as u8;
   let imm = (((word >> 15) & 0x7F) << 25).cast_signed() >> 25;
   Some((rn, imm as isize * 16))
}

const fn indexed_load(insn: Insn) -> Option<(u8, u8, u8)> {
   let Insn::Other(word) = insn else {
      return None;
   };
   if word & 0x3F20_0C00 != 0x3820_0800 || word & 0x00C0_0000 == 0 {
      return None;
   }
   Some((
      (word & 31) as u8,
      ((word >> 5) & 31) as u8,
      ((word >> 16) & 31) as u8,
   ))
}

const fn add_reg(insn: Insn) -> Option<(u8, u8, u8)> {
   let Insn::Other(word) = insn else {
      return None;
   };
   if word & 0x7F20_0000 != 0x0B00_0000 && word & 0x7FE0_0000 != 0x0B20_0000 {
      return None;
   }
   Some((
      (word & 31) as u8,
      ((word >> 5) & 31) as u8,
      ((word >> 16) & 31) as u8,
   ))
}

/// Host `(__rust_alloc, __rust_dealloc)` from `alloc_or_oom`: its first call
/// reaches `__rust_alloc`, and `__rust_dealloc` sits right after it (negating
/// the size for its live-bytes counter with an atomic `ldadd`).
pub fn host_allocator(image: &Image<'_>, alloc_or_oom: usize) -> Found<(usize, usize)> {
   let alloc = flattened_at(image, alloc_or_oom)
      .into_iter()
      .find_map(pick!((_, Insn::Bl { target }) if image.is_function(target) => target))
      .ok_or("alloc_or_oom calls no allocator")?;
   let (_, end) = image
      .function_bounds(alloc)
      .ok_or("__rust_alloc has no bounds")?;
   let (dealloc, dealloc_end) = image
      .function_bounds(end)
      .ok_or("nothing follows __rust_alloc")?;
   let code = image
      .read(dealloc, dealloc_end - dealloc)
      .ok_or("__rust_dealloc is unmapped")?;
   let negates = words(code).any(|word| word & 0xFFE0_FFE0 == 0xCB00_03E0);
   let ldadd = |at: usize, code: &[u8]| {
      arm64::decode_all(code, at).any(|(_, insn)| matches!(insn, Insn::LdAdd { .. }))
   };
   // Linux builds use outline atomics: the `ldadd` sits in an
   // `__aarch64_ldadd8_*` helper the dealloc reaches through a stub.
   let counts = ldadd(dealloc, code)
      || flattened_at(image, dealloc).into_iter().any(|(_, insn)| {
         matches!(insn, Insn::Bl { target } | Insn::B { target }
            if image.read(target, 12 * 4).is_some_and(|code| ldadd(target, code)))
      });
   if dealloc != end || !negates || !counts {
      return Err(format!(
         "no __rust_dealloc after __rust_alloc {alloc:#x} (next {dealloc:#x})"
      ));
   }
   Ok((alloc, dealloc))
}

/// `(vtable, poll_fn)` for each address one of `bounds` builds that reads as a
/// boxed future's vtable: `[drop, size, align 8, poll]`.
fn future_vtables(image: &Image<'_>, bounds: &[(usize, usize)]) -> Vec<(usize, usize)> {
   let mut found = Vec::new();
   for &(start, end) in bounds {
      let code = image.read(start, end - start).unwrap_or_default();
      for (_, vtable) in loaded(&arm64::decode_all(code, start).collect::<Vec<_>>())
         .into_iter()
         .flatten()
      {
         let read = |at: usize| image.read_usize(vtable + at);
         if let (Some(drop_fn), Some(size), Some(8), Some(poll_fn)) =
            (read(0), read(8), read(16), read(24))
            && image.is_function(drop_fn)
            && image.is_function(poll_fn)
            && (0x100..=0x4000).contains(&size)
         {
            found.push((vtable, poll_fn));
         }
      }
   }
   sorted(found)
}

/// `cmp wN, #0xe`, written over the visibility guard's `cmp wN, #0xf`.
#[must_use]
pub const fn lowered_guard(cmp: u32) -> u32 {
   (cmp & !(0xFFF << 10)) | (0xE << 10)
}

/// What a register holds while a function body is read: an offset into a base
/// pointer (`x0`, `x8`, or `sp`), an `adrp` page, an absolute address, or a
/// constant.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Held {
   SelfAt(usize),
   Page(usize),
   Addr(usize),
   Imm(u64),
}

type Regs = [Option<Held>; 32];

fn step(regs: &mut Regs, insn: Insn) {
   match insn {
      Insn::Adrp { rd, page } if rd != 31 => regs[usize::from(rd)] = Some(Held::Page(page)),
      Insn::Adr { rd, target } if rd != 31 => regs[usize::from(rd)] = Some(Held::Addr(target)),
      Insn::AddImm { rd, rn, imm } if rd != 31 => {
         regs[usize::from(rd)] = pick!(in regs[usize::from(rn)],
            Some(Held::SelfAt(at)) => Held::SelfAt(at + imm),
            Some(Held::Page(at) | Held::Addr(at)) => Held::Addr(at + imm),
         );
      },
      Insn::MovReg { rd, rm, wide: true } if rd != 31 => {
         regs[usize::from(rd)] = regs[usize::from(rm)];
      },
      Insn::MovReg {
         rd,
         rm,
         wide: false,
      } if rd != 31 => {
         regs[usize::from(rd)] = match regs[usize::from(rm)] {
            Some(Held::Imm(v)) => Some(Held::Imm(v & u64::from(u32::MAX))),
            _ => None,
         };
      },
      Insn::MovZ { rd, imm, .. } if rd != 31 => regs[usize::from(rd)] = Some(Held::Imm(imm)),
      Insn::MovN { rd, imm, wide } if rd != 31 => {
         regs[usize::from(rd)] = Some(Held::Imm(if wide {
            !imm
         } else {
            !imm & u64::from(u32::MAX)
         }));
      },
      // Calls keep only the callee-saved registers.
      Insn::Bl { .. } | Insn::Blr { .. } => regs[..19].fill(None),
      Insn::Load { rt, .. } | Insn::Cset { rd: rt, .. } if rt != 31 => {
         regs[usize::from(rt)] = None;
      },
      Insn::Writeback { rt, rn, imm, load } => {
         if rn != 31 {
            regs[usize::from(rn)] = match regs[usize::from(rn)] {
               Some(Held::SelfAt(at)) => at.checked_add_signed(imm).map(Held::SelfAt),
               _ => None,
            };
         }
         if load && rt != 31 {
            regs[usize::from(rt)] = None;
         }
      },
      // Anything else that writes an integer register forgets it.
      Insn::Other(word) => {
         if let Some((load, rt, rt2, _, _)) = pair(insn) {
            if load {
               if rt != 31 {
                  regs[usize::from(rt)] = None;
               }
               if rt2 != 31 {
                  regs[usize::from(rt2)] = None;
               }
            }
         } else if simd_q(insn).is_none() && simd_q_pair_store(insn).is_none() {
            let dst = (word & 0x1F) as usize;
            if dst != 31 {
               regs[dst] = None;
            }
         }
      },
      _ => {},
   }
}

/// Whether `insn` changes what `reg` holds, calls clobbering the
/// caller-saved registers, as [`step`] tracks it.
fn overwrites(insn: Insn, reg: Reg) -> bool {
   let mark = |at: usize| Some(Held::SelfAt((at + 1) << 32));
   let mut regs: Regs = std::array::from_fn(mark);
   step(&mut regs, insn);
   regs[usize::from(reg)] != mark(usize::from(reg))
}

/// Whether straight-line `code` reads `reg` as an argument before anything
/// overwrites it.
fn reads_before_write(code: &[(usize, Insn)], reg: Reg) -> bool {
   code
      .iter()
      .take_while(|&&(_, insn)| !overwrites(insn, reg))
      .any(|&(_, insn)| match insn {
         Insn::MovReg { rm, .. } => rm == reg,
         Insn::AddImm { rn, .. } | Insn::Load { rn, .. } => rn == reg,
         Insn::Store { rt, rn, .. } => rt == reg || rn == reg,
         _ => pair(insn).is_some_and(|(_, rt, rt2, rn, _)| reg == rt || reg == rt2 || reg == rn),
      })
}

fn flattened(image: &Image<'_>, func: usize) -> Vec<Insn> {
   flattened_at(image, func)
      .into_iter()
      .map(|(_, insn)| insn)
      .collect()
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

/// `stp`/`ldp` of 64-bit registers at a signed offset: `(load, rt, rt2, rn,
/// offset)`.
fn pair(insn: Insn) -> Option<(bool, u8, u8, u8, isize)> {
   let Insn::Other(word) = insn else {
      return None;
   };
   let load = match word & 0xFFC0_0000 {
      0xA900_0000 => false,
      0xA940_0000 => true,
      _ => return None,
   };
   let field = |shift: u32| ((word >> shift) & 31) as u8;
   let imm = (((word >> 15) & 0x7F) << 25).cast_signed() >> 25;
   Some((load, field(0), field(10), field(5), imm as isize * 8))
}

/// An address loaded by an `adrp`/`add` pair, at each instruction that
/// completes one, in a [`flattened_at`] stream.
fn loaded(insns: &[(usize, Insn)]) -> Vec<Option<(u8, usize)>> {
   let mut regs: Regs = [None; 32];
   insns
      .iter()
      .map(|&(_, insn)| {
         let out = match insn {
            Insn::AddImm { rd, rn, imm } if rn != 31 => {
               pick!(in regs[usize::from(rn)], Some(Held::Page(page)) => (rd, page + imm))
            },
            _ => None,
         };
         step(&mut regs, insn);
         out
      })
      .collect()
}

/// `<Message as Serialize>::serialize` into a `serde_json` writer, and the
/// allocator's free for the bytes it writes.
#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
pub struct MessageWriter {
   /// `fn(x0 &Message, x1 &mut Serializer<&mut Vec<u8>>) -> x0
   /// Option<Box<Error>>`.
   pub serialize:  usize,
   /// `__rust_dealloc(x0 ptr, x1 size, x2 align)`.
   pub dealloc:    usize,
   /// The message's id, the first field it writes.
   pub message_id: usize,
}

/// [`MessageWriter`].
///
/// The serializer is the one function loading `"mention_everyone"` whose
/// first strings are `{` and the `id` key, with `channel_id` and `guild_id`
/// keys and no `kind`. It moves its base once (`ldr xT, [xB, #w]!`)
/// and passes `&message.id` as `add x3, xB, #id`. The free is the call
/// `String` drops end in, `mov w2, #1; b dealloc`.
pub fn message_writer(image: &Image<'_>) -> Found<MessageWriter> {
   let found = loaders(image, &image.find_data(b"mention_everyone"))
      .into_iter()
      .filter_map(|func| {
         let code = flattened_at(image, func);
         let loads = loaded(&code);
         let strings = loads
            .iter()
            .flatten()
            .filter_map(|&(_, addr)| image.read(addr, 16))
            .collect::<Vec<_>>();
         let [open, id, ..] = strings.as_slice() else {
            return None;
         };
         let has = |key: &[u8]| strings.iter().any(|text| text.starts_with(key));
         if !(open.starts_with(b"{")
            && id.starts_with(b"id")
            && has(b"channel_id")
            && has(b"guild_id")
            && !has(b"kind"))
         {
            return None;
         }
         let (moved, base) = code.iter().take(16).find_map(pick!(
            &(_, Insn::Writeback { rn, imm, load: true, .. }) => (usize::try_from(imm).ok()?, rn)
         ))?;
         let (id_at, _) = loads
            .iter()
            .enumerate()
            .filter(|(_, load)| load.is_some())
            .nth(1)?;
         let field = code[id_at..]
            .iter()
            .take(6)
            .find_map(pick!(&(_, Insn::AddImm { rd: 3, rn, imm }) if rn == base => imm))?;
         Some((func, moved + field))
      })
      .collect::<Vec<_>>();
   let &[(serialize, message_id)] = found.as_slice() else {
      return Err(format!("{} Message serializers", found.len()));
   };

   let mut tails = HashMap::<usize, usize>::new();
   // `mov w2, #1` or `mov x2, #1`.
   for (pc, _) in code_words(image).filter(|&(_, word)| word & 0x7FFF_FFFF == 0x5280_0022) {
      if let Some(Insn::B { target }) = decode_at(image, pc + 4) {
         *tails.entry(target).or_default() += 1;
      }
   }
   let mut ranked = tails.into_iter().collect::<Vec<_>>();
   ranked.sort_unstable_by_key(|&(_, count)| std::cmp::Reverse(count));
   // 613 against 60 for the runner-up on 2233.
   let dealloc = match ranked[..] {
      [(dealloc, most), (_, next), ..] if most >= next * 4 => dealloc,
      _ => return Err("__rust_dealloc not found".to_owned()),
   };
   Ok(MessageWriter {
      serialize,
      dealloc,
      message_id,
   })
}

fn calls(code: &[Insn]) -> impl Iterator<Item = usize> + '_ {
   code
      .iter()
      .filter_map(pick!(&Insn::Bl { target } => target))
}

/// The body of `<ClientAccessGate as ClientSelector>::read` after its
/// prologue: `mov x19, x2; mov x20, x0; bl enforced; cbz w0, open; ldr x1,
/// [x19, #ready]; add x8, sp, #8; mov x0, x20; mov w2, #1; bl access_at; ldrb
/// w20, [sp, #8]`, then the drop and `open: mov w20, #2; mov x0, x20`.
///
/// Read on build 2233. The `ldr`'s field offset and the calls are wildcards.
const ACCESS_GATE: Pattern = Pattern::new(
   "F3 03 02 AA F4 03 00 AA ?? ?? ?? ?? ?? ?? 00 34 61 ?? ?? F9 E8 23 00 91 E0 03 14 AA 22 00 80 \
    52 ?? ?? ?? ?? F4 23 40 39 E8 13 40 B9 ?? ?? ?? 36 E1 0F 40 F9 ?? ?? ?? ?? ?? ?? ?? 14 54 00 \
    80 52 E0 03 14 AA",
);

/// The prologue's four instructions before [`ACCESS_GATE`].
const PROLOGUE_LEN: usize = 16;

/// `<ClientAccessGate as ClientSelector>::read`, `u8 read(..)` where 2 is
/// "no gate", the value it answers when access is not enforced.
pub fn access_read(image: &Image<'_>) -> Found<usize> {
   let body = one("access read", &image.scan(ACCESS_GATE))?;
   let entry = body
      .checked_sub(PROLOGUE_LEN)
      .ok_or("access gate: the body has no prologue")?;
   // `sub sp, sp, #imm` opens the frame.
   match image.read(entry, 4) {
      Some(&[a, b, c, d]) if u32::from_le_bytes([a, b, c, d]) & 0xFFC0_03FF == 0xD100_03FF => {
         Ok(entry)
      },
      _ => Err(format!("access gate at {entry:#x} does not open a frame")),
   }
}

/// `client_access::enforced` after its frame: `ldr x8, [x0]; add x0, x8,
/// #state; bl; ldrb w8, [x0, #flag]; mov w9, #1; bic w0, w9, w8`, then the
/// frame's `ldp` and `ret`.
///
/// Read on build 2233. The two offsets and the call are wildcards.
const ENFORCED: Pattern = Pattern::new(
   "FD 7B BF A9 FD 03 00 91 08 00 40 F9 00 ?? ?? 91 ?? ?? ?? ?? 08 ?? ?? 39 29 00 80 52 20 01 28 \
    0A FD 7B C1 A8 C0 03 5F D6",
);

/// [`ENFORCED`]'s length in bytes.
const ENFORCED_LEN: usize = 40;

/// Offset of `bl enforced` in [`ACCESS_GATE`].
const ENFORCED_CALL: usize = 8;

/// `client_access::enforced`, `bool enforced(..)`, the first call of the
/// [`access_read`] function. `push_access` reads it too, without
/// going through `read`, and drops every message alert while it is true.
pub fn access_enforced(image: &Image<'_>, read: usize) -> Found<usize> {
   let call = read + PROLOGUE_LEN + ENFORCED_CALL;
   let enforced = image
      .read_u32(call)
      .filter(|bl| bl & 0xFC00_0000 == 0x9400_0000)
      .map(|bl| {
         // imm26 counts instructions, sign-extended.
         let words = ((bl << 6).cast_signed() >> 6) as isize;
         call.wrapping_add_signed(words * 4)
      })
      .ok_or_else(|| format!("access gate at {read:#x} does not call enforced"))?;
   match image.read(enforced, ENFORCED_LEN) {
      Some(body) if ENFORCED.find_in(body) == [0] => Ok(enforced),
      _ => Err(format!("enforced at {enforced:#x} has changed")),
   }
}

/// `mov w0, #0; ret`: returns `false` from `pages_under_frame`.
pub const PAGES_OVER_FRAME: [u8; 8] = [0x00, 0x00, 0x80, 0x52, 0xC0, 0x03, 0x5F, 0xD6];

/// `discord_desktop_platform::webview::pages_under_frame` on macOS.
///
/// Release builds ignore `LIBDISCORD_MAC_PAGES_OVER_FRAME`, so callers of the
/// helper that logs `"webview: ordered under the window's frame"` gate it with
/// `bl pages_under_frame; tbz w0, #0, ...`.
pub fn pages_under_frame(image: &Image<'_>) -> Found<usize> {
   const ANCHOR: &[u8] = b"webview: ordered under the window's frame";
   const LOOKBACK: usize = 8;

   let anchor = one("webview under-frame anchor", &image.find_data(ANCHOR))?;
   let helper = one("webview under-frame helper", &loaders(image, &[anchor]))?;

   let mut found = Vec::new();
   for (site, _) in refs_to(image, &[helper]) {
      if decode_at(image, site) != Some(Insn::Bl { target: helper }) {
         continue;
      }
      for back in 1..=LOOKBACK {
         let Some(call_pc) = site.checked_sub(back * 4) else {
            break;
         };
         let Some(Insn::Bl { target }) = decode_at(image, call_pc) else {
            continue;
         };
         let branches_on_false = matches!(
            decode_at(image, call_pc + 4),
            Some(
               Insn::Tbz {
                  rt: 0,
                  bit: 0,
                  nonzero: false,
                  ..
               } | Insn::Cbz {
                  rt: 0,
                  nonzero: false,
                  ..
               }
            )
         );
         if branches_on_false && image.is_function(target) {
            found.push(target);
            break;
         }
      }
   }
   one("pages_under_frame", &sorted(found))
}

/// Locates `libdiscord_gateway`'s `SocketSink::start_send` vtable slot and
/// `Ok(())` niche tag on macOS arm64.
pub fn gateway_send(image: &Image<'_>) -> Found<crate::gateway_send::DesktopGatewaySend> {
   use crate::gateway_send::{
      DesktopGatewaySend,
      START_SEND_SLOT_OFFSET,
      find_sink_slots,
   };

   let (vtable, start_send_fn, ok_tag) = gateway_sink(image)?;
   let mut start_send_slots = find_sink_slots(image, start_send_fn);
   let direct = vtable + START_SEND_SLOT_OFFSET;
   if !start_send_slots.contains(&direct) {
      start_send_slots.push(direct);
   }
   start_send_slots.sort_unstable();

   Ok(DesktopGatewaySend {
      start_send_slots,
      start_send_fn,
      ok_tag,
   })
}

/// [`crate::gateway_send::DesktopGatewayRecv`] on macOS arm64: each function
/// boxing the `SocketSink` loads the stream's vtable next.
pub fn gateway_recv(image: &Image<'_>) -> Found<crate::gateway_send::DesktopGatewayRecv> {
   use crate::gateway_send::{
      stream_vtable_poll_next,
      streams,
   };

   let (sink, ..) = gateway_sink(image)?;
   let polls = refs_to(image, &[sink])
      .into_iter()
      .filter_map(|(site, _)| {
         let (_, code) = arm64::function(image, site)?;
         let (_, target) = code
            .iter()
            .zip(loaded(&code))
            .filter(|&(&(at, _), _)| at > site)
            .find_map(|(_, load)| load.filter(|&(_, target)| target != sink))?;
         stream_vtable_poll_next(image, target)
      })
      .collect();
   streams(image, polls)
}

/// `(vtable, start_send, ok_tag)` of the `SocketSink` the gateway connect
/// function boxes.
fn gateway_sink(image: &Image<'_>) -> Found<(usize, usize, u64)> {
   use crate::gateway_send::{
      ADOPT_ANCHOR,
      START_SEND_PANIC,
      sink_vtable_start_send,
   };

   if image.pointer_width != 8 {
      return Err("not a 64-bit image".to_owned());
   }
   let anchor = one("gateway adopt anchor", &image.find_data(ADOPT_ANCHOR))?;
   // Linux arm64 loads the anchor twice (the connect and its error path), so
   // every loading function is read and only one SocketSink vtable may match.
   let sites = refs_to(image, &[anchor]);
   if sites.is_empty() {
      return Err("gateway adopt anchor load matched 0 times".to_owned());
   }
   let mut open_code = Vec::new();
   for (site, _) in sites {
      let (start, body) =
         arm64::function(image, site).ok_or("gateway connect_adopting has no unwind entry")?;
      if open_code.iter().all(|&(at, _)| at != start) {
         open_code.push((start, body));
      }
   }

   let panic_addrs = image.find_data(START_SEND_PANIC);
   if panic_addrs.is_empty() {
      return Err("start_send panic string not found".to_owned());
   }

   let mut matches = Vec::new();
   let vtables = open_code
      .iter()
      .flat_map(|(_, code)| loaded(code))
      .flatten()
      .collect::<Vec<_>>();
   for (_, vtable) in vtables {
      let Some(start_send) = sink_vtable_start_send(image, vtable) else {
         continue;
      };
      let Some((_, ss_code)) = arm64::function(image, start_send) else {
         continue;
      };
      if !loaded(&ss_code)
         .into_iter()
         .flatten()
         .any(|(_, target)| panic_addrs.contains(&target))
      {
         continue;
      }
      let Some(ok_tag) = arm64_start_send_ok_tag(&ss_code) else {
         continue;
      };
      matches.push((vtable, start_send, ok_tag));
   }
   matches.sort_unstable();
   matches.dedup_by_key(|&mut (_, start_send, _)| start_send);
   one("SocketSink vtable", &matches)
}

/// Decodes the `Ok(())` niche discriminant (`u64::MAX - 1` or `u64::MAX`) that
/// `SocketSink::start_send` writes to `[sret, #0]` before returning.
fn arm64_start_send_ok_tag(code: &[(usize, Insn)]) -> Option<u64> {
   let sret = code
      .iter()
      .take(16)
      .find_map(pick!(&(_, Insn::MovReg { rd, rm: 8, wide: true }) => rd))
      .unwrap_or(8);
   let mut known = [None::<u64>; 32];
   for &(_, insn) in code {
      match insn {
         Insn::MovN {
            rd,
            imm,
            wide: true,
         } => {
            known[usize::from(rd)] = Some(!imm);
         },
         Insn::Store {
            rt,
            rn,
            offset: 0,
            size: 8,
         } if rn == sret => {
            if let Some(tag @ (0xFFFF_FFFF_FFFF_FFFE | 0xFFFF_FFFF_FFFF_FFFF)) =
               known[usize::from(rt)]
            {
               return Some(tag);
            }
         },
         Insn::Load { rt, .. } | Insn::MovZ { rd: rt, .. } | Insn::MovReg { rd: rt, .. } => {
            known[usize::from(rt)] = None;
         },
         _ => {},
      }
   }
   None
}

/// Decodes `ScaleFade`'s byte size from the `[x0 + off]` copies in
/// `ScaleFade::into_any_element`.
fn arm64_scale_fade_size(image: &Image<'_>, into_any: usize) -> Found<usize> {
   let (_, body) = arm64::function(image, into_any).ok_or("ScaleFade::into_any did not decode")?;
   let mut max_end = 0usize;
   for &(_, insn) in &body {
      match insn {
         Insn::Load {
            rn: 0,
            offset,
            size,
            ..
         } => max_end = max_end.max(offset + size),
         Insn::Other(w) if w & 0xFFC0_03E0 == 0xAD40_0000 => {
            let imm7 = ((w >> 15) & 0x7F) as usize;
            if imm7 & 0x40 == 0 {
               max_end = max_end.max(imm7 * 16 + 32);
            }
         },
         Insn::Other(w) if w & 0xFFC0_03E0 == 0x3DC0_0000 => {
            let imm12 = ((w >> 10) & 0xFFF) as usize;
            max_end = max_end.max(imm12 * 16 + 16);
         },
         _ => {},
      }
   }
   if max_end == 0 {
      max_end = body
         .windows(2)
         .find_map(|pair| {
            match (pair[0].1, pair[1].1) {
               (
                  Insn::MovZ {
                     rd: 2,
                     imm,
                     wide: false,
                  },
                  Insn::Bl { .. },
               ) => usize::try_from(imm).ok(),
               _ => None,
            }
         })
         .unwrap_or(0);
   }
   if max_end == 0 {
      return Err("ScaleFade size not found in into_any".to_owned());
   }
   Ok(max_end)
}

/// Discord's `mana_gpui::components::motion::effects::ScaleFade::into_any_element`
/// and its decoded struct layout from `mana_modal_layer`.
#[expect(
   clippy::too_many_lines,
   reason = "decodes all ScaleFade and ElementId field offsets from mana_modal_layer"
)]
pub fn scale_fade(image: &Image<'_>) -> Found<crate::desktop::ScaleFade> {
   const MODAL_SCALE: &[u8] = b"modal-scale";
   let anchor = one("modal-scale", &image.find_data(MODAL_SCALE))?;
   let mut parents = Vec::new();
   for (site, _) in refs_to(image, &[anchor]) {
      if let Some(func) = image.function_containing(site) {
         parents.push(func);
      }
   }
   let parent = one("mana_modal_layer", &sorted(parents))?;
   let (_, body) = arm64::function(image, parent).ok_or("mana_modal_layer did not decode")?;
   let callees = sorted(
      body
         .iter()
         .filter_map(|&(_, insn)| match insn {
            Insn::Bl { target } if image.is_function(target) => Some(target),
            _ => None,
         })
         .collect(),
   );

   let type_names = image.find_data(b"mana_gpui::components::motion::effects::ScaleFade");
   let type_users: std::collections::HashSet<usize> = refs_to(image, &type_names)
      .into_iter()
      .filter_map(|(site, _)| image.function_containing(site))
      .collect();
   let candidates: Vec<usize> = callees
      .into_iter()
      .filter(|callee| type_users.contains(callee))
      .collect();
   let into_any = one("scale_fade", &candidates)?;
   let size = arm64_scale_fade_size(image, into_any)?;

   let loads = loaded(&body);
   let (anchor_at, call_at) = body
      .iter()
      .enumerate()
      .filter(|&(_, &(_, insn))| insn == Insn::Bl { target: into_any })
      .find_map(|(call_at, _)| {
         let start = call_at.saturating_sub(48);
         let anchor_at = (start..call_at)
            .rev()
            .find(|&idx| loads[idx].is_some_and(|(_, addr)| addr == anchor))?;
         Some((anchor_at, call_at))
      })
      .ok_or("ScaleFade call after modal-scale not found")?;

   let base = body[call_at.saturating_sub(8)..call_at]
      .iter()
      .rev()
      .find_map(pick!(&(_, Insn::AddImm { rd: 0, rn: 31, imm }) => imm))
      .ok_or("ScaleFade stack base (x0) not found")?;
   let caller_loc = loads[call_at.saturating_sub(8)..call_at]
      .iter()
      .rev()
      .find_map(|load| load.and_then(pick!((1, addr) => addr)));
   if caller_loc.is_none() && reads_before_write(&flattened_at(image, into_any), 1) {
      return Err("ScaleFade caller_loc (x1) not found".to_owned());
   }

   let mut clamped_fp = [false; 32];
   for &(_, insn) in &body[..call_at] {
      // `fcmp sN, #0.0` clamps `progress` for the modal scrim.
      if let Insn::Other(w) = insn
         && w & 0xFFFF_FC1F == 0x1E20_2008
      {
         clamped_fp[((w >> 5) & 0x1F) as usize] = true;
      }
   }

   let win_start = anchor_at.saturating_sub(6);
   let mut imm_val: [Option<u64>; 32] = [None; 32];
   let mut adrp_page: [Option<usize>; 32] = [None; 32];
   let mut ptr_reg: [Option<usize>; 32] = [None; 32];
   let mut q_src: [Option<usize>; 32] = [None; 32];
   let mut d_opacity = [false; 32];
   let mut pending_sret: Option<usize> = None;
   let mut child_tmp: Option<usize> = None;
   let mut ptr_slot: Option<usize> = None;
   let mut byte_imm_stores: Vec<(usize, u8)> = Vec::new();
   let mut qword_stores: Vec<(usize, Option<u64>)> = Vec::new();
   let mut vec_copies: Vec<(usize, usize)> = Vec::new();
   let mut opacity_range: Option<usize> = None;
   let mut fp_stores: Vec<(u8, usize)> = Vec::new();
   let mut origin: Option<usize> = None;

   for &(_, insn) in &body[win_start..call_at] {
      match insn {
         Insn::Adrp { rd, page } => {
            let r = usize::from(rd);
            adrp_page[r] = Some(page);
            imm_val[r] = None;
            ptr_reg[r] = None;
         },
         Insn::Adr { rd, target } => {
            let r = usize::from(rd);
            ptr_reg[r] = Some(target);
            adrp_page[r] = None;
            imm_val[r] = None;
         },
         Insn::AddImm { rd, rn, imm } => {
            let r = usize::from(rd);
            if rd == 8 && rn == 31 {
               pending_sret = Some(imm);
            }
            ptr_reg[r] = adrp_page[usize::from(rn)].map(|page| page.wrapping_add(imm));
            adrp_page[r] = None;
            imm_val[r] = None;
         },
         Insn::MovZ { rd, imm, .. } => {
            let r = usize::from(rd);
            imm_val[r] = Some(imm);
            adrp_page[r] = None;
            ptr_reg[r] = None;
         },
         Insn::MovN { rd, imm, .. } => {
            let r = usize::from(rd);
            imm_val[r] = Some(!imm);
            adrp_page[r] = None;
            ptr_reg[r] = None;
         },
         Insn::MovReg { rd, rm, .. } => {
            let (d, s) = (usize::from(rd), usize::from(rm));
            imm_val[d] = imm_val[s];
            adrp_page[d] = adrp_page[s];
            ptr_reg[d] = ptr_reg[s];
         },
         Insn::Load { rt, .. } => {
            let r = usize::from(rt);
            imm_val[r] = None;
            adrp_page[r] = None;
            ptr_reg[r] = None;
         },
         Insn::Store {
            rt,
            rn: 31,
            offset,
            size: store_size,
         } => {
            let r = usize::from(rt);
            match store_size {
               1 => {
                  if let Some(v) = imm_val[r].and_then(|v| u8::try_from(v).ok()) {
                     byte_imm_stores.push((offset, v));
                  }
               },
               4 => {
                  if rt == 31 && (base..base + size).contains(&offset) {
                     origin = Some(offset - base);
                  }
               },
               8 => {
                  if ptr_reg[r] == Some(anchor) {
                     ptr_slot = Some(offset);
                  }
                  qword_stores.push((offset, imm_val[r]));
               },
               _ => {},
            }
         },
         Insn::Bl { .. } => {
            if let Some(slot) = pending_sret.take() {
               child_tmp = Some(slot);
            }
            for r in 0..19 {
               imm_val[r] = None;
               adrp_page[r] = None;
               ptr_reg[r] = None;
            }
         },
         Insn::Other(w) => {
            // `ldr qT, [sp, #imm12*16]`
            if w & 0xFFC0_03E0 == 0x3DC0_03E0 {
               let rt = (w & 0x1F) as usize;
               let off = (((w >> 10) & 0xFFF) as usize) * 16;
               q_src[rt] = Some(off);
            // `stp qA, qB, [sp, #imm7*16]`
            } else if w & 0xFFC0_03E0 == 0xAD00_03E0 {
               let rt1 = (w & 0x1F) as usize;
               let imm7 = ((w >> 15) & 0x7F) as usize;
               if imm7 & 0x40 == 0
                  && let Some(src) = q_src[rt1]
               {
                  vec_copies.push((src, imm7 * 16));
               }
            // `str qT, [sp, #imm12*16]`
            } else if w & 0xFFC0_03E0 == 0x3D80_03E0 {
               let rt = (w & 0x1F) as usize;
               let dst = (((w >> 10) & 0xFFF) as usize) * 16;
               if let Some(src) = q_src[rt] {
                  vec_copies.push((src, dst));
               }
            // `ldr dT, [xN, #imm12*8]`
            } else if w & 0xFFC0_0000 == 0xFD40_0000 {
               let rt = (w & 0x1F) as usize;
               let rn = ((w >> 5) & 0x1F) as usize;
               let off = (((w >> 10) & 0xFFF) as usize) * 8;
               d_opacity[rt] = adrp_page[rn]
                  .and_then(|page| image.read(page.wrapping_add(off), 8))
                  .is_some_and(|b| {
                     u32::from_le_bytes([b[0], b[1], b[2], b[3]]) == 0.0f32.to_bits()
                        && u32::from_le_bytes([b[4], b[5], b[6], b[7]]) == 1.0f32.to_bits()
                  });
            // `str dT, [sp, #imm12*8]`
            } else if w & 0xFFC0_03E0 == 0xFD00_03E0 {
               let rt = (w & 0x1F) as usize;
               let dst = (((w >> 10) & 0xFFF) as usize) * 8;
               if d_opacity[rt] && (base..base + size).contains(&dst) {
                  opacity_range = Some(dst - base);
               }
            // `str sT, [sp, #imm12*4]`
            } else if w & 0xFFC0_03E0 == 0xBD00_03E0 {
               let rt = (w & 0x1F) as u8;
               let dst = (((w >> 10) & 0xFFF) as usize) * 4;
               if (base..base + size).contains(&dst) {
                  fp_stores.push((rt, dst - base));
               }
            } else {
               let rd = (w & 0x1F) as usize;
               imm_val[rd] = None;
               adrp_page[rd] = None;
               ptr_reg[rd] = None;
            }
         },
         _ => {},
      }
   }

   let ptr_slot = ptr_slot.ok_or("modal-scale ptr slot not found")?;
   let ss_slot = ptr_slot
      .checked_sub(8)
      .ok_or("modal-scale SharedString slot underflow")?;
   if !byte_imm_stores.contains(&(ss_slot, 0x18))
      || !qword_stores.contains(&(ptr_slot + 8, Some(MODAL_SCALE.len() as u64)))
   {
      return Err("modal-scale SharedString shape changed".to_owned());
   }
   let (id_tmp, element_id) = vec_copies
      .iter()
      .find_map(|&(src, dst)| {
         (src <= ss_slot && ss_slot < src + 32 && (base..base + size).contains(&dst))
            .then_some((src, dst - base))
      })
      .ok_or("ScaleFade element_id copy not found")?;
   let element_id_str = ss_slot - id_tmp;
   let (element_id_tag_off, element_id_tag) = byte_imm_stores
      .iter()
      .find_map(|&(slot, val)| {
         ((id_tmp..id_tmp + 0x28).contains(&slot) && slot != ss_slot)
            .then_some((slot - id_tmp, val))
      })
      .ok_or("ScaleFade ElementId tag not found")?;
   let element_id_key = qword_stores
      .iter()
      .find_map(|&(slot, _)| {
         ((id_tmp..id_tmp + 0x28).contains(&slot) && slot != ptr_slot && slot != ptr_slot + 8)
            .then_some(slot - id_tmp)
      })
      .ok_or("ScaleFade ElementId key slot not found")?;

   let child_tmp = child_tmp.ok_or("ScaleFade child sret slot not found")?;
   let child = vec_copies
      .iter()
      .find_map(|&(src, dst)| {
         (src == child_tmp && (base..base + size).contains(&dst)).then_some(dst - base)
      })
      .ok_or("ScaleFade child copy not found")?;
   let opacity_range = opacity_range.ok_or("ScaleFade opacity_range not found")?;
   let label_none = byte_imm_stores
      .iter()
      .find_map(|&(dst, val)| {
         (val == 0xFF && (base..base + size).contains(&dst)).then_some(dst - base)
      })
      .ok_or("ScaleFade label_none not found")?;
   let fade = byte_imm_stores
      .iter()
      .find_map(|&(dst, val)| {
         (val == 1 && (base..base + size).contains(&dst)).then_some(dst - base)
      })
      .ok_or("ScaleFade fade flag not found")?;
   let origin = origin.ok_or("ScaleFade origin not found")?;

   let [(r0, o0), (r1, o1)] = fp_stores.as_slice() else {
      return Err(format!(
         "ScaleFade expected 2 float stores, got {}",
         fp_stores.len()
      ));
   };
   let (progress, scale_from) = match (
      clamped_fp[usize::from(*r0)],
      clamped_fp[usize::from(*r1)],
   ) {
      (true, false) => (*o0, *o1),
      (false, true) => (*o1, *o0),
      _ => return Err("ScaleFade progress/scale_from ambiguous".to_owned()),
   };

   let layout = crate::desktop::validate_scale_fade_layout(crate::desktop::ScaleFadeLayout {
      size,
      child,
      opacity_range,
      label_none,
      element_id,
      element_id_tag_off,
      element_id_tag,
      element_id_key,
      element_id_str,
      progress,
      scale_from,
      origin,
      fade,
   })?;
   Ok(crate::desktop::ScaleFade {
      into_any,
      caller_loc,
      layout,
   })
}

#[cfg(test)]
mod tests {
   use super::*;

   fn decode_words(words: &[u32]) -> Vec<Insn> {
      words
         .iter()
         .enumerate()
         .map(|(i, &w)| arm64::decode(w, 0x1000 + i * 4))
         .collect()
   }

   // Build 2233 ReqwestTransport::send request call, header copy, and body tag dispatch.
   const SEND_2233: &[u32] = &[
      0xAA01_03F3, // mov x19, x1
      0x9123_C3FC, // add x28, sp, #0x8f0
      0x3CCF_8260, // ldur q0, [x19, #0xf8]
      0xF940_8668, // ldr x8, [x19, #0x108]
      0xF904_83E8, // str x8, [sp, #0x900]
      0x3D80_0380, // str q0, [x28]
      0x9123_C3E1, // add x1, sp, #0x8f0
      0x9102_C262, // add x2, x19, #0xb0
      0x9400_0010, // bl Client::request
      0x9123_C3E0, // add x0, sp, #0x8f0
      0xAA13_03E1, // mov x1, x19
      0x5280_0C02, // mov w2, #0x60
      0x9400_0020, // bl memcpy
      0xAA13_03F6, // mov x22, x19
      0xF847_8EC8, // ldr x8, [x22, #0x78]!
      0x3868_692B, // ldrb w11, [x9, x8]
      0x8B0B_094A, // add x10, x10, x11, lsl #2
      0xD61F_0140, // br x10
   ];

   #[test]
   fn rejects_overlapping_arm64_request_fields() {
      let mut words = SEND_2233.to_vec();
      // Point body tag inside the header map (0x58 instead of 0x78).
      words[14] = 0xF845_8EC8;
      assert!(request_layout_in(&decode_words(&words)).is_err());
   }
}

