//! The chat's message rows: `MessageRow::render`, the body builder it calls,
//! and the fields their arguments keep the message in.

use std::{
   cmp::Reverse,
   ops::Range,
};

use phoenix_hook::arm64::{
   self,
   Insn,
};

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
      flow,
   },
   locate::{
      Val,
      header,
      rows,
   },
};

/// Where a row or a message keeps a field the locators read.
const FIELD: Range<isize> = 0x100..0x2000;

/// How far before a `message-content-` load its id argument is formed. The
/// `&message.id` helper on Linux branches between two templates in between.
const ARG_REACH: usize = 32;

/// `MessageRow::render`, and both paths from its row to the message id.
#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
pub struct MessageRow {
   pub func:       usize,
   /// `row + id` holds the row's own copy of the id.
   pub id:         usize,
   /// `row + rc` holds the message's `Rc`.
   pub rc:         usize,
   /// The message inside the `Rc` allocation.
   pub value:      usize,
   /// `message + message_id` holds the id.
   pub message_id: usize,
   /// Whether `func` hands back an `AnyElement`, which the runtime may wrap.
   /// The row's helper, which `func` falls back to when no render is found,
   /// builds the row's own 0x260-byte element in place instead.
   pub any_element: bool,
   pub redraw:      Option<super::gpui::RenderArgs>,
}

/// The one caller of every helper formatting `message-content-{id}`. One
/// helper takes the row, opens with `message = row.rc + value` and formats
/// `&row.id`. The others take the message and format `&message.id`.
pub fn message_row(ix: &Index<'_>) -> Found<MessageRow> {
   const NEEDLE: &[u8] = b"\x10message-content-";
   let templates = ix.text(NEEDLE);
   let helpers = ix.literal(NEEDLE);
   if helpers.len() < 2 {
      return Err(format!("{} message-content helpers", helpers.len()));
   }
   let common = helpers
      .iter()
      .map(Func::callers)
      .reduce(|common, parents| common.and(&parents))
      .ok_or("no message-content helper")?;

   let (mut row, mut message, mut inlined) = (None, None, None);
   for helper in helpers.iter() {
      // Flattened: arm64 ELF builds form the field address inside outlined
      // stubs.
      let steps = helper.flat_steps();
      let id = formatted(ix, &steps, &templates)
         .ok_or_else(|| format!("message-content helper {helper:?} formats no field"))?;
      match (rc_deref(ix, &steps), row) {
         (Some(path), None) => {
            row = Some((id, path));
            inlined = Some(*helper);
         },
         (Some(_), Some(_)) => return Err("two helpers take the row".to_owned()),
         (None, _) if message.is_some_and(|known| known != id) => {
            return Err("the message helpers format different fields".to_owned());
         },
         (None, _) => message = Some(id),
      }
   }
   let (id, (rc, value)) = row.ok_or("no message-content helper takes the row")?;
   // The render alone loads the visit id template. Build 2383 reaches the
   // helpers only through a function pointer, and 2.0.3 through a closure
   // that becomes their one common caller, so that caller is a fallback.
   let render = ix
      .literal(b"chat-visit-")
      .one("MessageRow::render")
      .or_else(|err| common.one("MessageRow::render").map_err(|_| err));
   let (func, any_element, redraw) = match render {
      Ok(func) => (func.start, true, super::gpui::render_args(ix, &func)),
      // Then only a table of renderers reaches the row's helper.
      Err(err) => {
         let helper = inlined
            .filter(|helper| helper.callers().is_empty() && takes_row(ix, helper, rc))
            .ok_or(err)?;
         (helper.start, false, None)
      },
   };
   Ok(MessageRow {
      func,
      id,
      rc,
      value,
      message_id: message.ok_or("no message-content helper takes the message")?,
      any_element,
      redraw,
   })
}

/// Whether `render` reads `row.rc` straight off the row, its first argument
/// besides the hidden return pointer, as `MessageRow::render` does.
fn takes_row(ix: &Index<'_>, render: &Func<'_>, rc: usize) -> bool {
   const HEAD: usize = 64;
   let (Some(row), Ok(rc)) = (ix.isa.slot_arg(0), isize::try_from(rc)) else {
      return false;
   };
   render.flat_steps().iter().take(HEAD).any(|step| {
      matches!(step.op, Op::Load { base, offset, size: 8, .. } if base == row && offset == rc)
   })
}

/// The stack pointer and the frame pointers the prologue sets from it, like
/// Win64's `lea rbp, [rsp + n]` and arm64's `add x29, sp, #n`.
pub(crate) fn frame(ix: &Index<'_>, steps: &[Step]) -> Vec<Reg> {
   const PROLOGUE: usize = 16;
   let sp = ix.isa.sp();
   let mut regs = vec![sp];
   regs.extend(steps.iter().take(PROLOGUE).filter_map(|step| {
      match step.op {
         Op::Offset { reg, base, .. }
         | Op::Move {
            dst: reg,
            src: base,
         } if base == sp => Some(reg),
         _ => None,
      }
   }));
   regs
}

/// The field whose address is formed last before a load of `templates`.
fn formatted(ix: &Index<'_>, steps: &[Step], templates: &[usize]) -> Option<usize> {
   let frame = frame(ix, steps);
   steps
      .iter()
      .enumerate()
      .filter(|(_, step)| matches!(step.op, Op::Addr { target, .. } if templates.contains(&target)))
      .find_map(|(at, _)| {
         steps[at.saturating_sub(ARG_REACH)..at]
            .iter()
            .rev()
            .find_map(|step| {
               match step.op {
                  Op::Offset { base, offset, .. }
                     if !frame.contains(&base) && FIELD.contains(&offset) =>
                  {
                     usize::try_from(offset).ok()
                  },
                  _ => None,
               }
            })
      })
}

/// `(rc, value)` from a head that loads `row.rc` and takes `value` past the
/// pointer within twelve instructions (arm64 ELF builds put an outlined
/// stub's register moves in between, and Windows arm64 2.0.100825 nine steps
/// spilling its arguments and setting drop flags).
fn rc_deref(ix: &Index<'_>, steps: &[Step]) -> Option<(usize, usize)> {
   const HEAD: usize = 64;
   const NEXT: usize = 12;
   let frame = frame(ix, steps);
   let head = &steps[..steps.len().min(HEAD)];
   head.iter().enumerate().find_map(|(at, step)| {
      let Op::Load {
         reg,
         base,
         offset: rc,
         size: 8,
      } = step.op
      else {
         return None;
      };
      if frame.contains(&base) || !FIELD.contains(&rc) {
         return None;
      }
      // macOS inlines a thunk that loads `[[x0] + rc]`, a field of another
      // object than the row.
      let chased = head[..at]
         .iter()
         .rev()
         .find(|prev| prev.writes & (1 << base) != 0)
         .is_some_and(|prev| matches!(prev.op, Op::Load { .. }));
      if chased {
         return None;
      }
      // Up to the first step that writes `reg` or calls out.
      let mut value = None;
      for next in &head[at + 1..head.len().min(at + 1 + NEXT)] {
         match next.op {
            Op::Offset { base, offset, .. } if base == reg && (1..0x40).contains(&offset) => {
               value = Some(offset);
               break;
            },
            Op::Call(_) | Op::Jump(_) | Op::Ret => break,
            _ if next.writes & (1 << reg) != 0 => break,
            _ => {},
         }
      }
      let value = value?;
      Some((usize::try_from(rc).ok()?, usize::try_from(value).ok()?))
   })
}

/// `build_message_body(&MessageViewData, &mut config, ..)`, and where the
/// message keeps its id and the config its text colors.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct MessageBody {
   pub func:       usize,
   pub message_id: usize,
   /// `&config.row_colors`, a block of `u32` colors.
   pub row_colors: usize,
}

/// The function `render_row` calls that loads the `message-edited-` template.
///
/// Its head loads the id off the first argument, and the colors' address is
/// taken off the second, or a copy of it reloaded from the stack.
pub fn message_body(ix: &Index<'_>, render_row: usize) -> Found<MessageBody> {
   const HEAD: usize = 0x60;
   const BLOCK: usize = 0x100;
   const COLORS: Range<u64> = 0x100..0x400;
   let (message, config) = (
      ix.isa.arg(0).ok_or("no first argument register")?,
      ix.isa.arg(1).ok_or("no second argument register")?,
   );
   let called = |func: &Func<'_>| {
      func
         .callers()
         .iter()
         .any(|caller| caller.start == render_row)
   };
   let loaders = ix.literal(b"\x0fmessage-edited-");
   // Build 2383 reaches the builder only through its dispatch table, like the
   // render itself, and 2.0.3 through a wrapper. The builder's helper loads
   // the template too, so the builder is the loader no other loader calls.
   let func = if loaders.iter().any(called) {
      loaders.filter(called).one("message body builder")?
   } else {
      let starts = loaders.iter().map(|func| func.start).collect::<Vec<_>>();
      loaders
         .filter(|func| {
            func
               .callers()
               .iter()
               .all(|caller| !starts.contains(&caller.start))
         })
         .one("message body builder")?
   };
   let flat = func.flat_steps();
   let head = &flat[..flat.len().min(HEAD)];

   let mut message_id = None;
   flow::follow(ix.isa, head, message, |step, holds| {
      if let Op::Load {
         base,
         offset,
         size: 8,
         ..
      } = step.op
         && message_id.is_none()
         && holds(base)
         && (0x100..0x800).contains(&offset)
      {
         message_id = usize::try_from(offset).ok();
      }
   });
   let message_id = message_id.ok_or("message body id load not found")?;

   let mut row_colors = None;
   flow::follow(
      ix.isa,
      &without_restores(ix.isa, &flat[..flat.len().min(BLOCK)]),
      config,
      |step, holds| {
         if let Op::Offset { base, offset, .. } = step.op
            && row_colors.is_none()
            && holds(base)
         {
            row_colors = u64::try_from(offset)
               .ok()
               .filter(|offset| COLORS.contains(offset))
               .and_then(|offset| usize::try_from(offset).ok());
         }
      },
   );
   Ok(MessageBody {
      func: func.start,
      message_id,
      row_colors: row_colors.ok_or("message body colors not found")?,
   })
}

/// `steps` without the loads that put a register back from the slot the
/// prologue saved it in. macOS 100825 returns early before taking the colors'
/// address, and its epilogue would otherwise end the copy the body keeps of
/// an argument in a callee-saved register.
fn without_restores(isa: Isa, steps: &[Step]) -> Vec<Step> {
   const PROLOGUE: usize = 16;
   let sp = isa.sp();
   let mut saves = Vec::<(Reg, isize)>::new();
   for step in steps.iter().take(PROLOGUE) {
      match step.op {
         Op::Store {
            value: Value::Reg(reg),
            base,
            offset,
            size: 8,
         } if base == sp => saves.push((reg, offset)),
         Op::StorePair {
            values: [first, second],
            base,
            offset,
            size: 8,
         } if base == sp => saves.extend([(first, offset), (second, offset + 8)]),
         _ => {},
      }
   }
   let restores = |step: &Step| {
      match step.op {
         Op::Load {
            reg,
            base,
            offset,
            size: 8,
         } => base == sp && saves.contains(&(reg, offset)),
         Op::LoadPair {
            regs: [first, second],
            base,
            offset,
            size: 8,
         } => {
            base == sp && saves.contains(&(first, offset)) && saves.contains(&(second, offset + 8))
         },
         _ => false,
      }
   };
   steps
      .iter()
      .filter(|step| !restores(step))
      .copied()
      .collect()
}

/// The `call render_markdown` mounting a normal message's body text, plus the
/// `Node` builders and style setters needed to substitute translated text
/// cleanly without mutating Discord's message store.
#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
pub struct MessageText {
   /// Normal message content callback (`when(should_render_content, ...)`).
   pub content_fn:      usize,
   /// `call render_markdown` site inside `content_fn`.
   pub site:            usize,
   /// Target of `site` (`render_markdown` taking parsed, ctx, theme, style,
   /// suffix, prefix, and `prefix_width`).
   pub render_markdown: usize,
   /// `node_new() -> Rc<Node>`.
   pub node_new:        usize,
   /// `child_node(parent, child) -> parent`.
   pub child_node:      usize,
   /// `push_text(node, &SmolStr) -> node`.
   pub push_text:       usize,
   /// `flex(node) -> node`.
   pub flex:            usize,
   /// `flex_col(node) -> node`.
   pub flex_col:        usize,
   /// `min_w_0(node) -> node`.
   pub min_w_0:         usize,
   /// `scale(px) -> px` (applies font scale and zoom).
   pub scale:           usize,
   /// `text_size(node, px) -> node`.
   pub text_size:       usize,
   /// `line_height(node, px) -> node`.
   pub line_height:     usize,
   /// `text_color(node, &Hsla) -> node`.
   pub text_color:      usize,
}

/// Locates [`MessageText`] from `build_message_body` (`body_fn`).
///
/// `body_fn` splits system messages from normal messages. Its normal-message
/// wrapper is the one callee referencing `"automod-notice-row"`; that wrapper
/// invokes a content callback (`content_fn`, via a `when` thunk) which builds a
/// `MarkdownStyle` with 16px text, 22px line height, and 14px code size and
/// calls `render_markdown`. Inside `render_markdown`'s body sits the single
/// `Node` container helper that chains `node_new`, `flex`, `flex_col`,
/// `min_w_0`, `scale`, `text_size`, `line_height`, and `text_color`.
pub fn message_text(ix: &Index<'_>, body_fn: usize) -> Found<MessageText> {
   if !matches!(ix.isa, Isa::X86_64 { .. }) {
      return Err("arm64 not supported yet".to_owned());
   }
   let hdr = header::message_header(ix)?;
   let node_text = header::node_text(ix, &hdr)?;
   let name_style = header::name_style(ix, &hdr)?;
   let content_fn = find_content_fn(ix, body_fn, hdr.child_node)?;
   let (call, render_markdown, container) = find_render_markdown(
      ix,
      &content_fn,
      node_text.new,
      name_style.scale,
      name_style.line_height,
   )?;

   if !rows::hookable(ix, &call)
      || call.len != 5
      || ix.image.read(call.at, 1) != Some(&[0xE8])
   {
      return Err(format!(
         "message render_markdown call at {:#x} is not a 5-byte direct relative call",
         call.at
      ));
   }

   let (flex, flex_col, min_w_0, text_size, text_color) = extract_text_styles(
      ix,
      container,
      node_text.new,
      name_style.scale,
      name_style.line_height,
   )?;
   Ok(MessageText {
      content_fn: content_fn.start,
      site: call.at,
      render_markdown,
      node_new: node_text.new,
      child_node: hdr.child_node,
      push_text: node_text.push,
      flex,
      flex_col,
      min_w_0,
      scale: name_style.scale,
      text_size,
      line_height: name_style.line_height,
      text_color,
   })
}

/// Byte width of the memory operand read by x86-64 `step`.
fn global_load_size(ix: &Index<'_>, step: &Step) -> Option<usize> {
   let code = ix.image.read(step.at, usize::from(step.len))?;
   let insn = iced_x86::Decoder::with_ip(
      64,
      code,
      step.at as u64,
      iced_x86::DecoderOptions::NONE,
   )
   .decode();
   let size = insn.memory_size().size();
   (size > 0).then_some(size)
}

/// Whether `steps` embeds the normal message `MarkdownStyle` metrics
/// (`16.0f` text size, `22.0f` line height, `14.0f` code size), either as
/// immediates or loaded from `.rodata` float constants.
fn has_body_metrics(ix: &Index<'_>, steps: &[Step]) -> bool {
   const FONT_16: u32 = 0x4180_0000;
   const LINE_22: u32 = 0x41B0_0000;
   const CODE_14: u32 = 0x4160_0000;
   let (mut has_16, mut has_22, mut has_14) = (false, false, false);
   let mut record = |bits: u32| {
      has_16 |= bits == FONT_16;
      has_22 |= bits == LINE_22;
      has_14 |= bits == CODE_14;
   };
   for step in steps {
      match step.op {
         Op::Imm { value: imm, .. }
         | Op::Store {
            value: Value::Imm(imm),
            ..
         } => {
            record(u32::try_from(imm & 0xFFFF_FFFF).unwrap_or(0));
            record(u32::try_from(imm >> 32).unwrap_or(0));
         },
         Op::Global {
            target,
            store: false,
            ..
         } => {
            if let Some(width) = global_load_size(ix, step)
               && width >= 4
               && let Some(bytes) = ix.image.read(target, width)
            {
               for &chunk in bytes.as_chunks::<4>().0 {
                  record(u32::from_le_bytes(chunk));
               }
            }
         },
         _ => {},
      }
   }
   has_16 && has_22 && has_14
}

/// Finds the normal message content callback reached from `body_fn` through
/// the `"automod-notice-row"` body wrapper.
fn find_content_fn<'a>(ix: &'a Index<'a>, body_fn: usize, child_node: usize) -> Found<Func<'a>> {
   let body_calls = ix.func(body_fn)?.calls();
   let wrapper = ix
      .literal(b"automod-notice-row")
      .filter(|func| body_calls.contains(&func.start))
      .one("normal message body wrapper")?;

   let mut candidates = Vec::new();
   for callee in wrapper.calls() {
      let Ok(func) = ix.func(callee) else {
         continue;
      };
      candidates.push(func.start);
      if func.size() <= 0x80 {
         candidates.extend(func.calls());
      }
   }
   candidates.sort_unstable();
   candidates.dedup();
   let matches: Vec<Func<'a>> = candidates
      .into_iter()
      .filter_map(|addr| ix.func(addr).ok())
      .filter(|func| has_body_metrics(ix, &func.steps()) && func.calls().contains(&child_node))
      .collect();
   match matches.as_slice() {
      [only] => Ok(*only),
      _ => {
         Err(format!(
            "normal message content callback matched {} candidates",
            matches.len()
         ))
      },
   }
}

/// Unwraps a straight-line single-call forwarding thunk (up to two hops) that
/// preserves the register arguments (`parsed`, `ctx`, `theme`, `style`, plus
/// `suffix`/`prefix` on `SysV`) and, on Win64, forwards the caller's stack
/// arguments `[rsp+0x20..0x34]` verbatim.
fn unwrap_thunk(ix: &Index<'_>, mut addr: usize) -> usize {
   let reg_count = match ix.isa {
      Isa::X86_64 { win64: false } => 6,
      _ => 4,
   };
   let arg_mask = (0..reg_count)
      .filter_map(|index| ix.isa.arg(index))
      .fold(0u32, |mask, reg| mask | (1 << reg));
   for _ in 0..2 {
      let Ok(func) = ix.func(addr) else {
         break;
      };
      if func.size() > 0x50 {
         break;
      }
      let steps = func.steps();
      let Some(next) = forwarded_thunk_target(ix, &func, &steps, arg_mask) else {
         break;
      };
      if next == addr {
         break;
      }
      addr = next;
   }
   addr
}

/// Verifies that a Win64 forwarding thunk either tail-jumps with caller stack
/// arguments 5..7 (`[entry_sp + 0x28 .. +0x3c)`) untouched, or calls with a
/// fresh frame copying `[entry_sp + 0x28 .. +0x3c)` byte-for-byte in exact
/// order into `[callee_sp + 0x20 .. +0x34)` without swapping or substituting.
#[expect(
   clippy::too_many_lines,
   reason = "tracks exact register-to-stack-arg byte origins across x86-64 instructions"
)]
fn win64_forwards_stack_args(
   ix: &Index<'_>,
   steps: &[Step],
   call_idx: usize,
   sp: Reg,
) -> bool {
   use iced_x86::{
      Decoder,
      DecoderOptions,
      InstructionInfoFactory,
      OpAccess,
      Register,
   };

   let mut sp_at = Vec::with_capacity(steps.len());
   flow::walk(ix.isa, steps, |_, _, regs| {
      sp_at.push(match regs[usize::from(sp)] {
         Val::Stack(off) => Some(off),
         _ => None,
      });
   });
   let Some(callee_sp) = sp_at[call_idx] else {
      return false;
   };
   let is_tail_jump = matches!(steps[call_idx].op, Op::Jump(_));
   if is_tail_jump {
      if callee_sp != 0 {
         return false;
      }
      let mut factory = InstructionInfoFactory::new();
      for (step, sp_now) in steps[..call_idx].iter().zip(&sp_at[..call_idx]) {
         let Some(cur_sp) = *sp_now else {
            return false;
         };
         let Some(code) = ix.image.read(step.at, usize::from(step.len)) else {
            return false;
         };
         let insn = Decoder::with_ip(64, code, step.at as u64, DecoderOptions::NONE).decode();
         let info = factory.info(&insn);
         for used in info.used_memory() {
            let is_write = matches!(
               used.access(),
               OpAccess::Write
                  | OpAccess::ReadWrite
                  | OpAccess::CondWrite
                  | OpAccess::ReadCondWrite
            );
            if !is_write {
               continue;
            }
            if used.base() != Register::RSP || used.index() != Register::None {
               return false;
            }
            let Ok(disp) = isize::try_from(used.displacement().cast_signed()) else {
               return false;
            };
            let Some(abs_start) = cur_sp.checked_add(disp) else {
               return false;
            };
            let Ok(len) = isize::try_from(used.memory_size().size()) else {
               return false;
            };
            let Some(abs_end) = abs_start.checked_add(len) else {
               return false;
            };
            if abs_start < 0x28 + 20 && abs_end > 0x28 {
               return false;
            }
         }
      }
      return true;
   }
   if callee_sp >= 0 {
      return false;
   }
   let mut reg_src = std::collections::HashMap::<Register, (isize, usize)>::new();
   let mut copied = [false; 20];
   let mut factory = InstructionInfoFactory::new();
   for (step, sp_now) in steps[..call_idx].iter().zip(&sp_at[..call_idx]) {
      let Some(cur_sp) = *sp_now else {
         return false;
      };
      let Some(code) = ix.image.read(step.at, usize::from(step.len)) else {
         return false;
      };
      let insn = Decoder::with_ip(64, code, step.at as u64, DecoderOptions::NONE).decode();
      let info = factory.info(&insn);
      let mut loaded_from: Option<(isize, usize)> = None;
      for used in info.used_memory() {
         let is_write = matches!(
            used.access(),
            OpAccess::Write
               | OpAccess::ReadWrite
               | OpAccess::CondWrite
               | OpAccess::ReadCondWrite
         );
         if used.base() != Register::RSP || used.index() != Register::None {
            if is_write {
               return false;
            }
            continue;
         }
         let Ok(disp) = isize::try_from(used.displacement().cast_signed()) else {
            return false;
         };
         let Some(abs_start) = cur_sp.checked_add(disp) else {
            return false;
         };
         let size = used.memory_size().size();
         let Ok(len) = isize::try_from(size) else {
            return false;
         };
         let Some(abs_end) = abs_start.checked_add(len) else {
            return false;
         };
         if is_write {
            // Never allow modifying the caller's incoming stack args before copying.
            if abs_start < 0x28 + 20 && abs_end > 0x28 {
               return false;
            }
            let out_base = callee_sp + 0x20;
            if abs_end <= out_base || abs_start >= out_base + 20 {
               continue;
            }
            if used.access() != OpAccess::Write
               || abs_start < out_base
               || abs_end > out_base + 20
            {
               return false;
            }
            let out_rel = abs_start - out_base;
            let src_reg = info
               .used_registers()
               .iter()
               .filter(|used_reg| {
                  matches!(used_reg.access(), OpAccess::Read | OpAccess::CondRead)
                     && used_reg.register() != Register::RSP
               })
               .map(iced_x86::UsedRegister::register)
               .collect::<Vec<_>>();
            let [src] = src_reg.as_slice() else {
               return false;
            };
            if reg_src.get(&src.full_register()) != Some(&(out_rel, size)) {
               return false;
            }
            let Ok(start_idx) = usize::try_from(out_rel) else {
               return false;
            };
            for slot in &mut copied[start_idx..start_idx + size] {
               *slot = true;
            }
         } else if used.access() == OpAccess::Read && abs_start >= 0x28 && abs_end <= 0x28 + 20 {
            loaded_from = Some((abs_start - 0x28, size));
         }
      }
      let pure_write_regs: Vec<Register> = info
         .used_registers()
         .iter()
         .filter(|used_reg| {
            used_reg.access() == OpAccess::Write && used_reg.register() != Register::RSP
         })
         .map(iced_x86::UsedRegister::register)
         .collect();
      let has_non_rsp_read = info.used_registers().iter().any(|used_reg| {
         matches!(
            used_reg.access(),
            OpAccess::Read | OpAccess::ReadWrite | OpAccess::CondRead
         ) && used_reg.register() != Register::RSP
      });
      for used_reg in info.used_registers() {
         if matches!(
            used_reg.access(),
            OpAccess::Write | OpAccess::ReadWrite | OpAccess::CondWrite | OpAccess::ReadCondWrite
         ) && used_reg.register() != Register::RSP
         {
            reg_src.remove(&used_reg.register().full_register());
         }
      }
      if !has_non_rsp_read
         && let (Some(src_slice), [dst]) = (loaded_from, pure_write_regs.as_slice())
      {
         reg_src.insert(dst.full_register(), src_slice);
      }
   }
   copied.iter().all(|&byte| byte)
}

/// Returns the sole callee of `func` when `steps` is a straight-line forwarding
/// wrapper that preserves `arg_mask` (and Win64 stack arguments 5..7).
fn forwarded_thunk_target(
   ix: &Index<'_>,
   func: &Func<'_>,
   steps: &[Step],
   arg_mask: u32,
) -> Option<usize> {
   let sp = ix.isa.sp();
   let mut call_index = None;
   let mut target = None;
   for (index, step) in steps.iter().enumerate() {
      if matches!(step.op, Op::Branch(_)) || flow::jumps_away(step) {
         return None;
      }
      if target.is_none() && (matches!(step.op, Op::Ret) || is_trap_step(step)) {
         return None;
      }
      match step.op {
         Op::Call(callee) => {
            if target.is_some() {
               return None;
            }
            call_index = Some(index);
            target = Some(callee);
         },
         Op::Jump(callee) if !(func.start..func.end).contains(&callee) => {
            if target.is_some() {
               return None;
            }
            call_index = Some(index);
            target = Some(callee);
         },
         Op::Jump(_) => return None,
         _ if flow::calls(step) => return None,
         _ => {},
      }
   }
   let call_idx = call_index?;
   let target = target?;
   if steps[..call_idx]
      .iter()
      .any(|step| step.writes & arg_mask != 0)
   {
      return None;
   }
   if matches!(ix.isa, Isa::X86_64 { win64: false })
      && steps[..call_idx].iter().any(|step| writes_xmm0(ix, step))
   {
      return None;
   }
   if matches!(ix.isa, Isa::X86_64 { win64: true })
      && !win64_forwards_stack_args(ix, steps, call_idx, sp)
   {
      return None;
   }
   if matches!(steps[call_idx].op, Op::Call(_)) {
      let ret = ix.isa.ret();
      let mut ret_regs = 1u32 << ret;
      let mut saw_ret = false;
      for step in &steps[call_idx + 1..] {
         if !saw_ret && is_trap_step(step) {
            return None;
         }
         match step.op {
            Op::Ret => {
               saw_ret = true;
               if ret_regs & (1 << ret) == 0 {
                  return None;
               }
            },
            Op::Move { dst, src } if is_full_width_move(ix, step) => {
               let carries = ret_regs & (1 << src) != 0;
               ret_regs &= !step.writes;
               if carries {
                  ret_regs |= 1 << dst;
               }
            },
            _ => {
               ret_regs &= !step.writes;
            },
         }
         if let Some((reg, _)) = step.writeback {
            ret_regs &= !(1 << reg);
         }
      }
      if !saw_ret {
         return None;
      }
   }
   Some(target)
}

/// Whether `step` is a full 64-bit register-to-register move that preserves
/// all 64 bits of a pointer (rejecting 32-bit `mov eax, ecx` or `mov w0, w1`).
fn is_full_width_move(ix: &Index<'_>, step: &Step) -> bool {
   if !matches!(step.op, Op::Move { .. }) {
      return false;
   }
   match ix.isa {
      Isa::X86_64 { .. } => {
         use iced_x86::{
            Decoder,
            DecoderOptions,
            Mnemonic,
            OpKind,
         };
         ix.image
            .read(step.at, usize::from(step.len))
            .is_some_and(|code| {
               let insn =
                  Decoder::with_ip(64, code, step.at as u64, DecoderOptions::NONE).decode();
               insn.mnemonic() == Mnemonic::Mov
                  && insn.op0_kind() == OpKind::Register
                  && insn.op1_kind() == OpKind::Register
                  && insn.op0_register().is_gpr64()
                  && insn.op1_register().is_gpr64()
            })
      },
      Isa::Aarch64 => {
         ix.image
            .read(step.at, 4)
            .and_then(|bytes| bytes.try_into().ok())
            .is_some_and(|bytes| u32::from_le_bytes(bytes) >> 31 != 0)
      },
      Isa::Thumb2 => false,
   }
}

const fn is_trap_step(step: &Step) -> bool {
   match step.native {
      Native::X86(iced_x86::Mnemonic::Ud2 | iced_x86::Mnemonic::Int3) => true,
      Native::Arm64(Insn::Other(word)) => word & 0xFFE0_001F == 0xD420_0000,
      _ => false,
   }
}

#[derive(Clone, PartialEq, Eq)]
struct HolderState {
   reachable: bool,
   copies:    u32,
   spills:    std::collections::BTreeSet<isize>,
}

impl HolderState {
   const fn unreachable() -> Self {
      Self {
         reachable: false,
         copies:    0,
         spills:    std::collections::BTreeSet::new(),
      }
   }

   fn meet_from(&mut self, other: &Self) -> bool {
      if !other.reachable {
         return false;
      }
      if !self.reachable {
         *self = other.clone();
         return true;
      }
      let next_copies = self.copies & other.copies;
      let mut changed = next_copies != self.copies;
      self.copies = next_copies;
      let before_len = self.spills.len();
      self.spills.retain(|slot| other.spills.contains(slot));
      changed |= self.spills.len() != before_len;
      changed
   }
}

/// Reachability and bitmask of registers carrying the full 64-bit value of
/// `entry` on every control-flow path reaching each step in `steps`. Rejects
/// narrow moves, unresolved-base memory writes, indirect jumps, and unmapped
/// branches.
#[expect(
   clippy::too_many_lines,
   reason = "fixed-point CFG dataflow over full-width register copies and stack spills"
)]
fn full_width_holders(ix: &Index<'_>, steps: &[Step], entry: Reg) -> Option<Vec<(bool, u32)>> {
   const MAX_PASSES: usize = 64;
   if steps.is_empty() {
      return Some(Vec::new());
   }
   let mut by_addr = std::collections::HashMap::with_capacity(steps.len());
   for (idx, step) in steps.iter().enumerate() {
      by_addr.insert(step.at, idx);
   }
   let regs = super::regs_of(ix, steps);
   let caller_saved = ix.isa.caller_saved();
   let mut in_states = vec![HolderState::unreachable(); steps.len()];
   in_states[0] = HolderState {
      reachable: true,
      copies:    1u32 << entry,
      spills:    std::collections::BTreeSet::new(),
   };
   let mut converged = false;
   for _ in 0..MAX_PASSES {
      let mut changed = false;
      for (at, step) in steps.iter().enumerate() {
         if !in_states[at].reachable {
            continue;
         }
         if flow::jumps_away(step) {
            return None;
         }
         let mut out = in_states[at].clone();
         let before = out.copies;
         out.copies &= !step.writes;
         if flow::calls(step) {
            out.copies &= !caller_saved;
            out.spills.clear();
         } else {
            let mut handled_write = false;
            match step.op {
               Op::Move { dst, src } if is_full_width_move(ix, step) => {
                  if before & (1 << src) != 0 {
                     out.copies |= 1 << dst;
                  }
               },
               Op::Store {
                  value,
                  base,
                  offset,
                  size,
               } => {
                  handled_write = true;
                  if let Val::Stack(base_off) = regs[at][usize::from(base)]
                     && let Some(slot) = base_off.checked_add(offset)
                  {
                     let len = isize::from(size);
                     out.spills
                        .retain(|&existing| !stack_ranges_overlap(existing, 8, slot, len));
                     if size == 8
                        && let Value::Reg(src) = value
                        && before & (1 << src) != 0
                     {
                        out.spills.insert(slot);
                     }
                  } else if !matches!(regs[at][usize::from(base)], Val::Addr(_))
                     && before & (1 << base) == 0
                  {
                     out.spills.clear();
                  }
               },
               Op::StorePair {
                  values: [first, second],
                  base,
                  offset,
                  size,
               } => {
                  handled_write = true;
                  if let Val::Stack(base_off) = regs[at][usize::from(base)]
                     && let Some(slot) = base_off.checked_add(offset)
                  {
                     let len = isize::from(size).saturating_mul(2);
                     out.spills
                        .retain(|&existing| !stack_ranges_overlap(existing, 8, slot, len));
                     if size == 8 {
                        if before & (1 << first) != 0 {
                           out.spills.insert(slot);
                        }
                        if before & (1 << second) != 0
                           && let Some(hi) = slot.checked_add(8)
                        {
                           out.spills.insert(hi);
                        }
                     }
                  } else if !matches!(regs[at][usize::from(base)], Val::Addr(_))
                     && before & (1 << base) == 0
                  {
                     out.spills.clear();
                  }
               },
               Op::Load {
                  reg,
                  base,
                  offset,
                  size: 8,
               } => {
                  if let Val::Stack(base_off) = regs[at][usize::from(base)]
                     && let Some(slot) = base_off.checked_add(offset)
                     && out.spills.contains(&slot)
                  {
                     out.copies |= 1 << reg;
                  }
               },
               Op::LoadPair {
                  regs: [first, second],
                  base,
                  offset,
                  size: 8,
               } => {
                  if let Val::Stack(base_off) = regs[at][usize::from(base)]
                     && let Some(slot) = base_off.checked_add(offset)
                  {
                     if out.spills.contains(&slot) {
                        out.copies |= 1 << first;
                     }
                     if let Some(hi) = slot.checked_add(8)
                        && out.spills.contains(&hi)
                     {
                        out.copies |= 1 << second;
                     }
                  }
               },
               _ => {},
            }
            if !handled_write {
               match step.mem_write {
                  crate::index::MemWrite::None => {
                     if matches!(step.op, Op::Atomic { .. }) {
                        out.spills.clear();
                     }
                  },
                  crate::index::MemWrite::Base { base, offset, size } => {
                     if let Val::Stack(base_off) = regs[at][usize::from(base)]
                        && let Some(slot) = base_off.checked_add(offset)
                     {
                        out.spills.retain(|&existing| {
                           !stack_ranges_overlap(existing, 8, slot, isize::from(size))
                        });
                     } else if !matches!(regs[at][usize::from(base)], Val::Addr(_))
                        && before & (1 << base) == 0
                     {
                        out.spills.clear();
                     }
                  },
                  crate::index::MemWrite::Unknown => out.spills.clear(),
               }
            }
            if let Some((reg, _)) = step.writeback {
               out.copies &= !(1 << reg);
            }
         }
         match step.op {
            Op::Ret => {},
            _ if is_trap_step(step) => {},
            Op::Jump(target) => {
               let &tidx = by_addr.get(&target)?;
               changed |= in_states[tidx].meet_from(&out);
            },
            Op::Branch(target) => {
               let &tidx = by_addr.get(&target)?;
               changed |= in_states[tidx].meet_from(&out);
               if at + 1 < steps.len() {
                  changed |= in_states[at + 1].meet_from(&out);
               }
            },
            _ => {
               if at + 1 < steps.len() {
                  changed |= in_states[at + 1].meet_from(&out);
               }
            },
         }
      }
      if !changed {
         converged = true;
         break;
      }
   }
   converged.then(|| {
      in_states
         .into_iter()
         .map(|state| (state.reachable, state.copies))
         .collect()
   })
}

/// Bitmask of XMM/YMM/ZMM register numbers (0..32) written by `insn`.
fn written_vector_mask(
   factory: &mut iced_x86::InstructionInfoFactory,
   insn: &iced_x86::Instruction,
) -> u32 {
   use iced_x86::OpAccess;
   let mut mask = 0u32;
   for used in factory.info(insn).used_registers() {
      if matches!(
         used.access(),
         OpAccess::Write | OpAccess::CondWrite | OpAccess::ReadWrite | OpAccess::ReadCondWrite
      ) && used.register().is_vector_register()
      {
         let num = used.register().number();
         if num < 32 {
            mask |= 1u32 << num;
         }
      }
   }
   mask
}

/// Whether `step` writes the x86-64 `xmm0`/`ymm0`/`zmm0` register (which
/// carries the seventh `f32` `prefix_width` argument under `SysV` ABI).
fn writes_xmm0(ix: &Index<'_>, step: &Step) -> bool {
   use iced_x86::{
      Decoder,
      DecoderOptions,
      InstructionInfoFactory,
      OpAccess,
   };

   let Some(code) = ix.image.read(step.at, usize::from(step.len)) else {
      return false;
   };
   let insn = Decoder::with_ip(64, code, step.at as u64, DecoderOptions::NONE).decode();
   let mut factory = InstructionInfoFactory::new();
   factory.info(&insn).used_registers().iter().any(|used| {
      matches!(
         used.access(),
         OpAccess::Write | OpAccess::ReadWrite | OpAccess::CondWrite | OpAccess::ReadCondWrite
      ) && used.register().is_vector_register()
         && used.register().number() == 0
   })
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct StyleInitState {
   reachable:  bool,
   hsla_mask:  u16,
   font_ok:    bool,
   line_ok:    bool,
   stack_args: u8,
}

impl StyleInitState {
   const fn unreachable() -> Self {
      Self {
         reachable:  false,
         hsla_mask:  0,
         font_ok:    false,
         line_ok:    false,
         stack_args: 0,
      }
   }

   const fn meet_from(&mut self, other: Self) -> bool {
      if !other.reachable {
         return false;
      }
      if !self.reachable {
         *self = other;
         return true;
      }
      let next_hsla = self.hsla_mask & other.hsla_mask;
      let next_font = self.font_ok && other.font_ok;
      let next_line = self.line_ok && other.line_ok;
      let next_args = self.stack_args & other.stack_args;
      let changed = next_hsla != self.hsla_mask
         || next_font != self.font_ok
         || next_line != self.line_ok
         || next_args != self.stack_args;
      self.hsla_mask = next_hsla;
      self.font_ok = next_font;
      self.line_ok = next_line;
      self.stack_args = next_args;
      changed
   }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StyleVal {
   Unset,
   /// Known constant offset from entry `sp`.
   Stack(isize),
   /// Known constant immediate value.
   Imm(u64),
   /// Proven disjoint from the local stack frame.
   Disjoint,
   /// May alias the local stack frame (e.g. indexed `lea` or escaped reload).
   MayAliasStack,
}

impl StyleVal {
   const fn meet(self, other: Self) -> Self {
      match (self, other) {
         (Self::Unset, x) | (x, Self::Unset) => x,
         (Self::Stack(a), Self::Stack(b)) if a == b => Self::Stack(a),
         (Self::Imm(a), Self::Imm(b)) if a == b => Self::Imm(a),
         (Self::Disjoint | Self::Imm(_), Self::Disjoint | Self::Imm(_)) => Self::Disjoint,
         _ => Self::MayAliasStack,
      }
   }

   const fn offset(self, delta: isize) -> Self {
      match self {
         Self::Stack(slot) => match slot.checked_add(delta) {
            Some(next) => Self::Stack(next),
            None => Self::MayAliasStack,
         },
         Self::Imm(v) => Self::Imm(v.wrapping_add(delta.cast_unsigned() as u64)),
         Self::Disjoint => Self::Disjoint,
         Self::MayAliasStack | Self::Unset => Self::MayAliasStack,
      }
   }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct StyleRegState {
   reachable:     bool,
   stack_escaped: bool,
   regs:          [StyleVal; 32],
}

impl StyleRegState {
   const fn unreachable() -> Self {
      Self {
         reachable:     false,
         stack_escaped: false,
         regs:          [StyleVal::Unset; 32],
      }
   }

   fn entry(isa: Isa) -> Self {
      let mut regs = [StyleVal::Disjoint; 32];
      regs[usize::from(isa.sp())] = StyleVal::Stack(0);
      Self {
         reachable: true,
         stack_escaped: false,
         regs,
      }
   }

   fn meet_from(&mut self, other: Self) -> bool {
      if !other.reachable {
         return false;
      }
      if !self.reachable {
         *self = other;
         return true;
      }
      let esc_changed = other.stack_escaped && !self.stack_escaped;
      if esc_changed {
         self.stack_escaped = true;
      }
      let mut changed = esc_changed;
      for (dst, src) in self.regs.iter_mut().zip(other.regs) {
         let joined = dst.meet(src);
         if joined != *dst {
            *dst = joined;
            changed = true;
         }
      }
      changed
   }
}

const fn style_imm_of(value: Value, regs: &[StyleVal; 32]) -> Option<u64> {
   match value {
      Value::Imm(v) => Some(v),
      Value::Reg(r) => match regs[r as usize] {
         StyleVal::Imm(v) => Some(v),
         _ => None,
      },
   }
}

/// Forward CFG MUST-dataflow resolving register stack offsets, immediates, and
/// stack-alias provenance across all paths (including backedges) so callers do
/// not rely on linear first-visit `flow::walk`.
#[expect(
   clippy::too_many_lines,
   reason = "fixed-point CFG register-value and stack-alias dataflow for MarkdownStyle validation"
)]
fn style_cfg_regs(ix: &Index<'_>, steps: &[Step]) -> Option<Vec<StyleRegState>> {
   use iced_x86::{
      Decoder,
      DecoderOptions,
      InstructionInfoFactory,
      Mnemonic,
      OpAccess,
      OpKind,
   };
   const MAX_PASSES: usize = 64;

   if steps.is_empty() {
      return None;
   }
   let isa = ix.isa;
   let caller_saved = isa.caller_saved();
   let mut by_addr = std::collections::HashMap::with_capacity(steps.len());
   for (idx, step) in steps.iter().enumerate() {
      by_addr.insert(step.at, idx);
   }
   let mut in_states = vec![StyleRegState::unreachable(); steps.len()];
   in_states[0] = StyleRegState::entry(isa);
   let mut factory = InstructionInfoFactory::new();
   let mut converged = false;

   for _ in 0..MAX_PASSES {
      let mut changed = false;
      for (idx, step) in steps.iter().enumerate() {
         let before = in_states[idx];
         if !before.reachable {
            continue;
         }
         if flow::jumps_away(step) {
            return None;
         }
         let mut out = before;
         if flow::calls(step) {
            for reg in std::iter::once(isa.sret()).chain((0..8).filter_map(|i| isa.arg(i))) {
               if matches!(
                  before.regs[usize::from(reg)],
                  StyleVal::Stack(_) | StyleVal::MayAliasStack | StyleVal::Unset
               ) {
                  out.stack_escaped = true;
               }
            }
            let clobber_val = if out.stack_escaped {
               StyleVal::MayAliasStack
            } else {
               StyleVal::Disjoint
            };
            for (r, slot) in out.regs.iter_mut().enumerate() {
               if caller_saved & (1 << r) != 0 {
                  *slot = clobber_val;
               }
            }
         } else {
            let mut default_def = StyleVal::MayAliasStack;
            match isa {
               Isa::X86_64 { .. } => {
                  if let Some(code) = ix.image.read(step.at, usize::from(step.len)) {
                     let insn =
                        Decoder::with_ip(64, code, step.at as u64, DecoderOptions::NONE).decode();
                     let info = factory.info(&insn);
                     let zero_idiom = matches!(insn.mnemonic(), Mnemonic::Xor | Mnemonic::Sub)
                        && insn.op0_kind() == OpKind::Register
                        && insn.op1_kind() == OpKind::Register
                        && insn.op0_register() == insn.op1_register()
                        && (insn.op0_register().is_gpr32() || insn.op0_register().is_gpr64());
                     let is_lea = insn.mnemonic() == Mnemonic::Lea;
                     let mut mem_addr_mask = 0u32;
                     let mut reads_mem = false;
                     let mut writes_mem = false;
                     for used in info.used_memory() {
                        if matches!(
                           used.access(),
                           OpAccess::Read
                              | OpAccess::ReadWrite
                              | OpAccess::CondRead
                              | OpAccess::ReadCondWrite
                        ) {
                           reads_mem = true;
                        }
                        if matches!(
                           used.access(),
                           OpAccess::Write
                              | OpAccess::ReadWrite
                              | OpAccess::CondWrite
                              | OpAccess::ReadCondWrite
                        ) {
                           writes_mem = true;
                        }
                        if used.base().full_register().is_gpr64() {
                           mem_addr_mask |= 1u32 << used.base().full_register().number();
                        }
                        if used.index().full_register().is_gpr64() {
                           mem_addr_mask |= 1u32 << used.index().full_register().number();
                        }
                     }
                     let mut reg_ops = 0u32;
                     for op_i in 0..insn.op_count() {
                        if insn.op_kind(op_i) == OpKind::Register
                           && insn.op_register(op_i).full_register().is_gpr64()
                        {
                           reg_ops |= 1u32 << insn.op_register(op_i).full_register().number();
                        }
                     }
                     let mut reads_stack = false;
                     for used in info.used_registers() {
                        if matches!(
                           used.access(),
                           OpAccess::Read
                              | OpAccess::ReadWrite
                              | OpAccess::CondRead
                              | OpAccess::ReadCondWrite
                        ) && used.register().full_register().is_gpr64()
                        {
                           let r = used.register().full_register().number();
                           let only_addr = !is_lea
                              && mem_addr_mask & (1u32 << r) != 0
                              && reg_ops & (1u32 << r) == 0;
                           if !only_addr
                              && matches!(
                                 before.regs[r],
                                 StyleVal::Stack(_) | StyleVal::MayAliasStack | StyleVal::Unset
                              )
                           {
                              reads_stack = true;
                           }
                        }
                     }
                     if writes_mem && reads_stack {
                        out.stack_escaped = true;
                     }
                     default_def = if zero_idiom {
                        StyleVal::Imm(0)
                     } else if reads_stack || (reads_mem && before.stack_escaped) {
                        StyleVal::MayAliasStack
                     } else {
                        StyleVal::Disjoint
                     };
                  }
               },
               Isa::Aarch64 => {
                  if let Some(raw) = ix.image.read(step.at, 4) {
                     let word = u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]);
                     let is_mem = ((word >> 25) & 0b0101) == 0b0100;
                     if is_mem && step.mem_write == crate::index::MemWrite::None {
                        default_def = if before.stack_escaped {
                           StyleVal::MayAliasStack
                        } else {
                           StyleVal::Disjoint
                        };
                     } else if !is_mem {
                        let rn = ((word >> 5) & 0x1F) as usize;
                        let rm = ((word >> 16) & 0x1F) as usize;
                        let ra = ((word >> 10) & 0x1F) as usize;
                        let reads_stack = [rn, rm, ra].into_iter().any(|r| {
                           r < 31
                              && matches!(
                                 before.regs[r],
                                 StyleVal::Stack(_) | StyleVal::MayAliasStack | StyleVal::Unset
                              )
                        });
                        default_def = if reads_stack {
                           StyleVal::MayAliasStack
                        } else {
                           StyleVal::Disjoint
                        };
                     } else if step.mem_write != crate::index::MemWrite::None {
                        let rt = (word & 0x1F) as usize;
                        let rt2 = ((word >> 10) & 0x1F) as usize;
                        if (rt < 31
                           && matches!(
                              before.regs[rt],
                              StyleVal::Stack(_) | StyleVal::MayAliasStack | StyleVal::Unset
                           ))
                           || (word & 0x3A00_0000 == 0x2800_0000
                              && rt2 < 31
                              && matches!(
                                 before.regs[rt2],
                                 StyleVal::Stack(_) | StyleVal::MayAliasStack | StyleVal::Unset
                              ))
                        {
                           out.stack_escaped = true;
                        }
                     }
                  }
               },
               Isa::Thumb2 => {},
            }
            for (r, slot) in out.regs.iter_mut().enumerate() {
               if step.writes & (1 << r) != 0 {
                  *slot = default_def;
               }
            }
            match step.op {
               Op::Move { dst, src } => {
                  out.regs[usize::from(dst)] = if !step.narrow {
                     before.regs[usize::from(src)]
                  } else if matches!(
                     before.regs[usize::from(src)],
                     StyleVal::Disjoint | StyleVal::Imm(_)
                  ) {
                     StyleVal::Disjoint
                  } else {
                     StyleVal::MayAliasStack
                  };
               },
               Op::Offset { reg, base, offset } => {
                  out.regs[usize::from(reg)] = if !step.narrow {
                     before.regs[usize::from(base)].offset(offset)
                  } else if matches!(
                     before.regs[usize::from(base)],
                     StyleVal::Disjoint | StyleVal::Imm(_)
                  ) {
                     StyleVal::Disjoint
                  } else {
                     StyleVal::MayAliasStack
                  };
               },
               Op::Imm { reg, value } => {
                  out.regs[usize::from(reg)] = if !step.narrow {
                     StyleVal::Imm(value)
                  } else if matches!(
                     before.regs[usize::from(reg)],
                     StyleVal::Disjoint | StyleVal::Imm(_)
                  ) {
                     StyleVal::Disjoint
                  } else {
                     StyleVal::MayAliasStack
                  };
               },
               Op::Addr { reg, .. } => {
                  out.regs[usize::from(reg)] = StyleVal::Disjoint;
               },
               Op::Load { reg, .. } => {
                  if isa != Isa::Aarch64 || reg != 31 {
                     out.regs[usize::from(reg)] = if before.stack_escaped {
                        StyleVal::MayAliasStack
                     } else {
                        StyleVal::Disjoint
                     };
                  }
               },
               Op::LoadPair { regs: [a, b], .. } => {
                  let loaded = if before.stack_escaped {
                     StyleVal::MayAliasStack
                  } else {
                     StyleVal::Disjoint
                  };
                  if isa != Isa::Aarch64 || a != 31 {
                     out.regs[usize::from(a)] = loaded;
                  }
                  if isa != Isa::Aarch64 || b != 31 {
                     out.regs[usize::from(b)] = loaded;
                  }
               },
               Op::Store { value, .. } => {
                  if let Value::Reg(src) = value
                     && (isa != Isa::Aarch64 || src != 31)
                     && matches!(
                        before.regs[usize::from(src)],
                        StyleVal::Stack(_) | StyleVal::MayAliasStack | StyleVal::Unset
                     )
                  {
                     out.stack_escaped = true;
                  }
               },
               Op::StorePair { values: [a, b], .. } => {
                  for src in [a, b] {
                     if (isa != Isa::Aarch64 || src != 31)
                        && matches!(
                           before.regs[usize::from(src)],
                           StyleVal::Stack(_) | StyleVal::MayAliasStack | StyleVal::Unset
                        )
                     {
                        out.stack_escaped = true;
                     }
                  }
               },
               _ => {},
            }
         }
         if let Some((reg, delta)) = step.writeback {
            out.regs[usize::from(reg)] = before.regs[usize::from(reg)].offset(delta);
         }
         match step.op {
            Op::Ret => {},
            _ if is_trap_step(step) => {},
            Op::Jump(target) => {
               if let Some(&tidx) = by_addr.get(&target) {
                  changed |= in_states[tidx].meet_from(out);
               }
            },
            Op::Branch(target) => {
               if let Some(&tidx) = by_addr.get(&target) {
                  changed |= in_states[tidx].meet_from(out);
               }
               if idx + 1 < steps.len() {
                  changed |= in_states[idx + 1].meet_from(out);
               }
            },
            _ => {
               if idx + 1 < steps.len() {
                  changed |= in_states[idx + 1].meet_from(out);
               }
            },
         }
      }
      if !changed {
         converged = true;
         break;
      }
   }
   converged.then_some(in_states)
}

/// Verifies via forward MUST-dataflow that `content_fn` initializes the stack
/// `MarkdownStyle` at `style_slot` on every control-flow path reaching
/// `site_idx`: 16-byte HSLA at `+0x00`, `16.0_f32` (`font_size`) at `+0x10`,
/// and `22.0_f32` (`line_height`) at `+0x14`, and on Win64 (`call_sp = Some`)
/// writes all three stack arguments (`+0x20` 8B, `+0x28` 8B, `+0x30` 4B) on
/// every path since the last call.
#[expect(
   clippy::too_many_lines,
   reason = "fixed-point CFG MUST-dataflow verifying MarkdownStyle and Win64 stack-arg initialization"
)]
fn validates_markdown_style_layout(
   ix: &Index<'_>,
   steps: &[Step],
   regs_at: &[StyleRegState],
   site_idx: usize,
   style_slot: isize,
   call_sp: Option<isize>,
) -> bool {
   const FONT_BITS: u32 = 16.0_f32.to_bits();
   const LINE_BITS: u32 = 22.0_f32.to_bits();
   const MAX_PASSES: usize = 64;

   if site_idx >= steps.len() || steps.len() != regs_at.len() {
      return false;
   }
   let mut by_addr = std::collections::HashMap::with_capacity(steps.len());
   for (idx, step) in steps.iter().enumerate() {
      by_addr.insert(step.at, idx);
   }
   let mut in_states = vec![StyleInitState::unreachable(); steps.len()];
   in_states[0] = StyleInitState {
      reachable:  true,
      hsla_mask:  0,
      font_ok:    false,
      line_ok:    false,
      stack_args: 0,
   };
   let invalidate_range = |out: &mut StyleInitState, slot: isize, len: isize| {
      if let Some(rel_end) = (slot - style_slot).checked_add(len) {
         let rel = slot - style_slot;
         if rel < 0x14 && rel_end > 0x10 {
            out.font_ok = false;
         }
         if rel < 0x18 && rel_end > 0x14 {
            out.line_ok = false;
         }
      } else {
         out.font_ok = false;
         out.line_ok = false;
      }
      if let Some(csp) = call_sp {
         if let Some(rel_end) = (slot - csp).checked_add(len) {
            let rel = slot - csp;
            if rel < 0x28 && rel_end > 0x20 {
               out.stack_args &= !(1 << 0);
            }
            if rel < 0x30 && rel_end > 0x28 {
               out.stack_args &= !(1 << 1);
            }
            if rel < 0x34 && rel_end > 0x30 {
               out.stack_args &= !(1 << 2);
            }
         } else {
            out.stack_args = 0;
         }
      }
   };
   let clear_all = |out: &mut StyleInitState| {
      out.hsla_mask = 0;
      out.font_ok = false;
      out.line_ok = false;
      out.stack_args = 0;
   };
   let mut converged = false;
   for _ in 0..MAX_PASSES {
      let mut changed = false;
      for (idx, (step, reg_state)) in steps.iter().zip(regs_at).enumerate() {
         if !in_states[idx].reachable || !reg_state.reachable {
            continue;
         }
         if flow::jumps_away(step) {
            return false;
         }
         let regs = &reg_state.regs;
         let mut out = in_states[idx];
         if flow::calls(step) {
            out.stack_args = 0;
         } else {
            // Invalidate proofs on any write effect that may overlap the style
            // or Win64 stack-arg slots (including indexed writes or unresolved
            // base pointers) before re-checking exact stores.
            match step.mem_write {
               crate::index::MemWrite::None => {
                  if matches!(step.op, Op::Atomic { .. }) {
                     clear_all(&mut out);
                  }
               },
               crate::index::MemWrite::Base { base, offset, size } => {
                  match regs[usize::from(base)] {
                     StyleVal::Stack(base_off) => {
                        if let Some(slot) = base_off.checked_add(offset) {
                           invalidate_range(&mut out, slot, isize::from(size));
                        } else {
                           clear_all(&mut out);
                        }
                     },
                     StyleVal::Disjoint | StyleVal::Imm(_) => {},
                     StyleVal::MayAliasStack | StyleVal::Unset => {
                        clear_all(&mut out);
                     },
                  }
               },
               crate::index::MemWrite::Unknown => {
                  clear_all(&mut out);
               },
            }
            for acc in super::selectable::accesses(ix, step) {
               if !acc.write {
                  continue;
               }
               let StyleVal::Stack(base_off) = regs[usize::from(acc.base)] else {
                  continue;
               };
               let Some(slot) = base_off.checked_add(acc.offset) else {
                  continue;
               };
               let Ok(len) = isize::try_from(acc.size) else {
                  continue;
               };
               invalidate_range(&mut out, slot, len);
               let rel = slot - style_slot;
               if rel >= 0
                  && let Ok(start) = usize::try_from(rel)
                  && start < 16
               {
                  let end = start.saturating_add(acc.size).min(16);
                  for bit in start..end {
                     out.hsla_mask |= 1u16 << bit;
                  }
               }
               if let Some(csp) = call_sp {
                  match (slot - csp, acc.size) {
                     (0x20, 8) => out.stack_args |= 1 << 0,
                     (0x28, 8) => out.stack_args |= 1 << 1,
                     (0x30, 4) => out.stack_args |= 1 << 2,
                     _ => {},
                  }
               }
            }
            if let Op::Store {
               value,
               base,
               offset,
               size,
            } = step.op
               && let StyleVal::Stack(base_off) = regs[usize::from(base)]
               && let Some(slot) = base_off.checked_add(offset)
               && let Some(imm) = style_imm_of(value, regs)
            {
               match (slot - style_slot, size) {
                  (0x10, 8) => {
                     out.font_ok = (imm & 0xFFFF_FFFF) == u64::from(FONT_BITS);
                     out.line_ok = (imm >> 32) == u64::from(LINE_BITS);
                  },
                  (0x10, 4) => out.font_ok = (imm & 0xFFFF_FFFF) == u64::from(FONT_BITS),
                  (0x14, 4) => out.line_ok = (imm & 0xFFFF_FFFF) == u64::from(LINE_BITS),
                  _ => {},
               }
            }
         }
         match step.op {
            Op::Ret => {},
            _ if is_trap_step(step) => {},
            Op::Jump(target) => {
               if let Some(&tidx) = by_addr.get(&target) {
                  changed |= in_states[tidx].meet_from(out);
               }
            },
            Op::Branch(target) => {
               if let Some(&tidx) = by_addr.get(&target) {
                  changed |= in_states[tidx].meet_from(out);
               }
               if idx + 1 < steps.len() {
                  changed |= in_states[idx + 1].meet_from(out);
               }
            },
            _ => {
               if idx + 1 < steps.len() {
                  changed |= in_states[idx + 1].meet_from(out);
               }
            },
         }
      }
      if !changed {
         converged = true;
         break;
      }
   }
   converged
      && in_states[site_idx].reachable
      && in_states[site_idx].hsla_mask == u16::MAX
      && in_states[site_idx].font_ok
      && in_states[site_idx].line_ok
      && (call_sp.is_none() || in_states[site_idx].stack_args == 0b111)
}

/// Verifies that the call at `site_at` in `content_fn` matches
/// `RenderMarkdownFn`'s seven-argument layout and passes a live stack
/// `MarkdownStyle` pointer in the fourth argument (`arg(3)`).
fn validates_render_markdown_call(ix: &Index<'_>, content_fn: &Func<'_>, site_at: usize) -> bool {
   let Some(style_arg) = ix.isa.arg(3) else {
      return false;
   };
   let steps = content_fn.steps();
   let Some(site_idx) = steps.iter().position(|step| step.at == site_at) else {
      return false;
   };
   let Some(regs_at) = style_cfg_regs(ix, &steps) else {
      return false;
   };
   if !regs_at[site_idx].reachable {
      return false;
   }
   let StyleVal::Stack(style_slot) = regs_at[site_idx].regs[usize::from(style_arg)] else {
      return false;
   };
   let call_sp = if matches!(ix.isa, Isa::X86_64 { win64: true }) {
      let StyleVal::Stack(sp_off) = regs_at[site_idx].regs[usize::from(ix.isa.sp())] else {
         return false;
      };
      Some(sp_off)
   } else {
      None
   };
   if !validates_markdown_style_layout(ix, &steps, &regs_at, site_idx, style_slot, call_sp) {
      return false;
   }
   let start_idx = steps[..site_idx]
      .iter()
      .rposition(flow::calls)
      .map_or(0, |idx| idx + 1);
   let reg_count = match ix.isa {
      Isa::X86_64 { win64: false } => 6,
      _ => 4,
   };
   let want_regs = (0..reg_count)
      .filter_map(|index| ix.isa.arg(index))
      .fold(0u32, |mask, reg| mask | (1 << reg));
   let written_regs = steps[start_idx..site_idx]
      .iter()
      .fold(0u32, |mask, step| mask | step.writes);
   if written_regs & want_regs != want_regs {
      return false;
   }
   if matches!(ix.isa, Isa::X86_64 { win64: false })
      && !steps[start_idx..site_idx]
         .iter()
         .any(|step| writes_xmm0(ix, step))
   {
      return false;
   }
   true
}

/// Finds the `call render_markdown` inside `content_fn` and the styled `Node`
/// container helper inside `render_markdown`.
fn find_render_markdown(
   ix: &Index<'_>,
   content_fn: &Func<'_>,
   node_new: usize,
   scale: usize,
   line_height: usize,
) -> Found<(Step, usize, usize)> {
   let mut found = Vec::new();
   for step in content_fn.steps() {
      let Op::Call(callee) = step.op else {
         continue;
      };
      if !validates_render_markdown_call(ix, content_fn, step.at) {
         continue;
      }
      let inner = unwrap_thunk(ix, callee);
      let Ok(inner_fn) = ix.func(inner) else {
         continue;
      };
      for container_addr in inner_fn.calls() {
         let Ok(container) = ix.func(container_addr) else {
            continue;
         };
         let calls = container.calls();
         if calls.contains(&node_new) && calls.contains(&scale) && calls.contains(&line_height) {
            found.push((step, callee, container.start));
         }
      }
   }
   match found.as_slice() {
      [only] => Ok(*only),
      _ => {
         Err(format!(
            "message render_markdown site matched {} candidates",
            found.len()
         ))
      },
   }
}

/// Whether `[a..a+len_a)` and `[b..b+len_b)` overlap.
const fn stack_ranges_overlap(a: isize, len_a: isize, b: isize, len_b: isize) -> bool {
   a < b + len_b && b < a + len_a
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct SavedNodeState {
   reachable:  bool,
   slot_valid: bool,
   node_regs:  u32,
   style_regs: u32,
}

impl SavedNodeState {
   const fn unreachable() -> Self {
      Self {
         reachable:  false,
         slot_valid: false,
         node_regs:  0,
         style_regs: 0,
      }
   }

   const fn meet_from(&mut self, other: Self) -> bool {
      if !other.reachable {
         return false;
      }
      if !self.reachable {
         *self = other;
         return true;
      }
      let next_valid = self.slot_valid && other.slot_valid;
      let next_node = self.node_regs & other.node_regs;
      let next_style = self.style_regs & other.style_regs;
      let changed = next_valid != self.slot_valid
         || next_node != self.node_regs
         || next_style != self.style_regs;
      self.slot_valid = next_valid;
      self.node_regs = next_node;
      self.style_regs = next_style;
      changed
   }
}

/// Checks that `slot` holding the saved `Node` pointer is not overwritten
/// between `save_at` and its reload after `call_at` (including via unresolved
/// bases that may alias the stack), that no unresolved or external tail exit
/// escapes the setter, and that every reachable `Op::Ret` after `call_at`
/// returns that reloaded `Node` in `ret`.
#[expect(
   clippy::too_many_arguments,
   reason = "internal helper passing decoded function metadata and save/call indices"
)]
#[expect(
   clippy::too_many_lines,
   reason = "fixed-point CFG MUST-dataflow validating saved Node slot preservation and return"
)]
fn returns_saved_node(
   ix: &Index<'_>,
   func_range: std::ops::Range<usize>,
   steps: &[Step],
   regs: &[flow::Regs],
   held_arg: &[(bool, u32)],
   save_at: usize,
   call_at: usize,
   slot: isize,
) -> bool {
   const MAX_PASSES: usize = 64;
   let ret = ix.isa.ret();
   let caller_saved = ix.isa.caller_saved();
   if steps.iter().any(|step| {
      flow::jumps_away(step)
         || matches!(
            step.op,
            Op::Jump(target) | Op::Branch(target) if !func_range.contains(&target)
         )
   }) {
      return false;
   }
   let pre_window: std::collections::HashSet<usize> =
      steps[save_at + 1..=call_at].iter().map(|s| s.at).collect();
   if steps.iter().any(|step| {
      matches!(step.op, Op::Branch(target) | Op::Jump(target) if pre_window.contains(&target))
   }) {
      return false;
   }
   let write_may_alias = |at: usize, step: &Step, disjoint_mask: u32| -> bool {
      match step.mem_write {
         crate::index::MemWrite::None => matches!(step.op, Op::Atomic { .. }),
         crate::index::MemWrite::Base { base, offset, size } => {
            match regs[at][usize::from(base)] {
               Val::Stack(b) => {
                  b.checked_add(offset)
                     .is_none_or(|start| stack_ranges_overlap(start, isize::from(size), slot, 8))
               },
               Val::Addr(_) => false,
               _ => disjoint_mask & (1 << base) == 0,
            }
         },
         crate::index::MemWrite::Unknown => true,
      }
   };
   for (at, step) in steps.iter().enumerate().take(call_at).skip(save_at + 1) {
      if flow::calls(step)
         || matches!(step.op, Op::Ret | Op::Jump(_) | Op::Branch(_))
         || write_may_alias(at, step, held_arg[at].1)
      {
         return false;
      }
   }
   // Require `save_at` to dominate `call_at` and `call_at` to dominate every
   // reachable `Op::Ret` from function entry so no early branch can bypass
   // `style_mut` and return an unvalidated value.
   let mut all_by_addr = std::collections::HashMap::with_capacity(steps.len());
   for (idx, step) in steps.iter().enumerate() {
      all_by_addr.insert(step.at, idx);
   }
   let reaches_avoiding = |barrier: usize| -> Option<Vec<bool>> {
      let mut seen = vec![false; steps.len()];
      let mut work = vec![0usize];
      while let Some(cur) = work.pop() {
         if seen[cur] {
            continue;
         }
         seen[cur] = true;
         if cur == barrier {
            continue;
         }
         let step = &steps[cur];
         if is_trap_step(step) {
            continue;
         }
         match step.op {
            Op::Ret => {},
            Op::Jump(target) => {
               let &next = all_by_addr.get(&target)?;
               work.push(next);
            },
            Op::Branch(target) => {
               let &next = all_by_addr.get(&target)?;
               work.push(next);
               if cur + 1 < steps.len() {
                  work.push(cur + 1);
               }
            },
            _ => {
               if cur + 1 < steps.len() {
                  work.push(cur + 1);
               }
            },
         }
      }
      Some(seen)
   };
   let Some(without_call) = reaches_avoiding(call_at) else {
      return false;
   };
   if !without_call[call_at]
      || steps
         .iter()
         .enumerate()
         .any(|(idx, step)| without_call[idx] && step.op == Op::Ret)
   {
      return false;
   }
   let Some(without_save) = reaches_avoiding(save_at) else {
      return false;
   };
   if without_save[call_at] {
      return false;
   }
   let suffix = &steps[call_at + 1..];
   if suffix.is_empty() {
      return false;
   }
   let mut by_addr = std::collections::HashMap::with_capacity(suffix.len());
   for (idx, step) in suffix.iter().enumerate() {
      by_addr.insert(step.at, idx);
   }
   let mut in_states = vec![SavedNodeState::unreachable(); suffix.len()];
   in_states[0] = SavedNodeState {
      reachable:  true,
      slot_valid: true,
      node_regs:  0,
      style_regs: 1u32 << ret,
   };
   let mut converged = false;
   for _ in 0..MAX_PASSES {
      let mut changed = false;
      for (rel_at, step) in suffix.iter().enumerate() {
         if !in_states[rel_at].reachable {
            continue;
         }
         let at = call_at + 1 + rel_at;
         let before = in_states[rel_at];
         let mut out = before;
         if flow::calls(step) {
            out.node_regs = 0;
            out.style_regs &= !caller_saved;
            out.slot_valid = false;
         } else {
            if write_may_alias(at, step, before.style_regs) {
               out.slot_valid = false;
            }
            out.node_regs &= !step.writes;
            out.style_regs &= !step.writes;
            match step.op {
               Op::Load {
                  reg,
                  base,
                  offset,
                  size: 8,
               } if out.slot_valid
                  && matches!(
                     regs[at][usize::from(base)],
                     Val::Stack(b) if b.checked_add(offset) == Some(slot)
                  ) =>
               {
                  out.node_regs |= 1 << reg;
               },
               Op::Move { dst, src } if is_full_width_move(ix, step) => {
                  if before.node_regs & (1 << src) != 0 {
                     out.node_regs |= 1 << dst;
                  }
                  if before.style_regs & (1 << src) != 0 {
                     out.style_regs |= 1 << dst;
                  }
               },
               Op::Offset { reg, base, .. }
                  if !step.narrow && before.style_regs & (1 << base) != 0 =>
               {
                  out.style_regs |= 1 << reg;
               },
               _ => {},
            }
            if let Some((reg, _)) = step.writeback {
               out.node_regs &= !(1 << reg);
               out.style_regs &= !(1 << reg);
            }
         }
         match step.op {
            Op::Ret => {},
            _ if is_trap_step(step) => {},
            Op::Jump(target) => {
               let Some(&tidx) = by_addr.get(&target) else {
                  return false;
               };
               changed |= in_states[tidx].meet_from(out);
            },
            Op::Branch(target) => {
               let Some(&tidx) = by_addr.get(&target) else {
                  return false;
               };
               changed |= in_states[tidx].meet_from(out);
               if rel_at + 1 >= suffix.len() {
                  return false;
               }
               changed |= in_states[rel_at + 1].meet_from(out);
            },
            _ => {
               if rel_at + 1 >= suffix.len() {
                  return false;
               }
               changed |= in_states[rel_at + 1].meet_from(out);
            },
         }
      }
      if !changed {
         converged = true;
         break;
      }
   }
   if !converged {
      return false;
   }
   let mut saw_ret = false;
   for (rel_at, step) in suffix.iter().enumerate() {
      if in_states[rel_at].reachable && step.op == Op::Ret {
         saw_ret = true;
         if in_states[rel_at].node_regs & (1 << ret) == 0 {
            return false;
         }
      }
   }
   saw_ret
}

/// Extracts `Node::style_mut(&mut Node) -> &mut StyleRefinement` from a known
/// `Node` style setter (`line_height`), verifying it passes a stack slot
/// holding `arg(0)` (`node`) and returns that saved `Node` at every return.
fn node_style_mut(ix: &Index<'_>, setter: usize) -> Option<usize> {
   let func = ix.func(setter).ok()?;
   let steps = func.steps();
   let first = ix.isa.arg(0)?;
   let regs = super::regs_of(ix, &steps);
   let held_arg = full_width_holders(ix, &steps, first)?;
   let mut saved_slot = None;
   let mut calls = Vec::new();
   for (at, step) in steps.iter().enumerate() {
      if !held_arg[at].0 {
         continue;
      }
      match step.op {
         Op::Store {
            value: Value::Reg(reg),
            base,
            offset,
            size: 8,
         } if held_arg[at].1 & (1 << reg) != 0 => {
            if let Val::Stack(base_slot) = regs[at][usize::from(base)] {
               saved_slot = Some((at, base_slot + offset));
            }
         },
         Op::Call(callee) => {
            if let Some((save_at, slot)) = saved_slot
               && regs[at][usize::from(first)] == Val::Stack(slot)
            {
               calls.push((save_at, at, callee, slot));
            }
         },
         _ => {},
      }
   }
   let [(save_at, call_at, style_mut, slot)] = calls[..] else {
      return None;
   };
   returns_saved_node(
      ix,
      func.start..func.end,
      &steps,
      &regs,
      &held_arg,
      save_at,
      call_at,
      slot,
   )
   .then_some(style_mut)
}

/// Validates that a tiny `Node` style setter takes `node` in `arg(0)`, either
/// calls `style_mut(&mut node)` and returns `node` at every return (returning
/// the suffix after `style_mut` with register masks holding `style_mut`'s
/// returned `&mut StyleRefinement`), or mutates `node` directly without calls
/// and returns `node` in `ret` at every return.
fn style_setter_writes(
   ix: &Index<'_>,
   addr: usize,
   max_size: usize,
   style_mut: Option<usize>,
) -> Option<(Vec<Step>, Vec<u32>)> {
   let func = ix.func(addr).ok()?;
   if func.size() > max_size {
      return None;
   }
   let steps = func.steps();
   let first = ix.isa.arg(0)?;
   let ret = ix.isa.ret();
   let regs = super::regs_of(ix, &steps);
   let held_arg = full_width_holders(ix, &steps, first)?;
   let mut saved_slot = None;
   let mut style_call = None;
   for (at, step) in steps.iter().enumerate() {
      if !held_arg[at].0 {
         continue;
      }
      match step.op {
         Op::Store {
            value: Value::Reg(reg),
            base,
            offset,
            size: 8,
         } if held_arg[at].1 & (1 << reg) != 0 => {
            if let Val::Stack(base_slot) = regs[at][usize::from(base)] {
               saved_slot = Some((at, base_slot + offset));
            }
         },
         Op::Call(callee) => {
            if Some(callee) == style_mut
               && let Some((save_at, slot)) = saved_slot
               && regs[at][usize::from(first)] == Val::Stack(slot)
               && style_call.is_none()
            {
               style_call = Some((save_at, at, slot));
            } else {
               return None;
            }
         },
         _ if flow::calls(step) => return None,
         _ => {},
      }
   }
   if let Some((save_at, call_at, slot)) = style_call {
      if !returns_saved_node(
         ix,
         func.start..func.end,
         &steps,
         &regs,
         &held_arg,
         save_at,
         call_at,
         slot,
      ) {
         return None;
      }
      let suffix = steps[call_at + 1..].to_vec();
      let masks = full_width_holders(ix, &suffix, ret)?
         .into_iter()
         .map(|(reachable, mask)| if reachable { mask } else { 0 })
         .collect();
      return Some((suffix, masks));
   }
   // Direct inlined `style_mut` fallback: no calls, no external/indirect tail
   // exits, and every reachable `ret` returns `arg(0)` in `ret`.
   let func_range = func.start..func.end;
   let mut saw_ret = false;
   for (at, step) in steps.iter().enumerate() {
      if !held_arg[at].0 {
         continue;
      }
      if flow::jumps_away(step)
         || matches!(
            step.op,
            Op::Jump(target) | Op::Branch(target) if !func_range.contains(&target)
         )
      {
         return None;
      }
      if at + 1 == steps.len() && !matches!(step.op, Op::Ret | Op::Jump(_)) && !is_trap_step(step) {
         return None;
      }
      if step.op == Op::Ret {
         saw_ret = true;
         if held_arg[at].1 & (1 << ret) == 0 {
            return None;
         }
      }
   }
   let masks = held_arg
      .into_iter()
      .map(|(reachable, mask)| if reachable { mask } else { 0 })
      .collect();
   saw_ret.then_some((steps, masks))
}

/// Whether an `Op::Imm { value: 1 }` step writes the low `width` bytes of its
/// destination register to `1` (rejecting high-byte writes such as `mov ah, 1`
/// and writes narrower than `width`).
fn imm_one_matches_width(ix: &Index<'_>, step: &Step, width: u8) -> bool {
   use iced_x86::{
      Decoder,
      DecoderOptions,
      OpKind,
      Register,
   };

   match ix.isa {
      Isa::X86_64 { .. } => {
         let Some(code) = ix.image.read(step.at, usize::from(step.len)) else {
            return false;
         };
         let insn = Decoder::with_ip(64, code, step.at as u64, DecoderOptions::NONE).decode();
         if insn.op0_kind() != OpKind::Register {
            return false;
         }
         let reg = insn.op0_register();
         if reg.is_gpr32() || reg.is_gpr64() {
            true
         } else if reg.is_gpr16() {
            width <= 2
         } else if reg.is_gpr8() {
            width == 1 && !matches!(reg, Register::AH | Register::BH | Register::CH | Register::DH)
         } else {
            false
         }
      },
      Isa::Aarch64 => true,
      Isa::Thumb2 => width <= 4,
   }
}

/// Whether an `Op::Store { value: Value::Reg(_), size: width }` stores from the
/// low lane of its source register (rejecting `mov [base+off], ah`).
fn store_reg_is_low_lane(ix: &Index<'_>, step: &Step, width: u8) -> bool {
   use iced_x86::{
      Decoder,
      DecoderOptions,
      OpKind,
      Register,
   };

   if width != 1 || !matches!(ix.isa, Isa::X86_64 { .. }) {
      return true;
   }
   let Some(code) = ix.image.read(step.at, usize::from(step.len)) else {
      return false;
   };
   let insn = Decoder::with_ip(64, code, step.at as u64, DecoderOptions::NONE).decode();
   insn.op1_kind() == OpKind::Register
      && !matches!(
         insn.op1_register(),
         Register::AH | Register::BH | Register::CH | Register::DH
      )
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct OneStoreState {
   reachable: bool,
   ones:      u32,
   offset:    Option<isize>,
}

impl OneStoreState {
   const fn unreachable() -> Self {
      Self {
         reachable: false,
         ones:      0,
         offset:    None,
      }
   }

   fn meet_from(&mut self, other: Self) -> bool {
      if !other.reachable {
         return false;
      }
      if !self.reachable {
         *self = other;
         return true;
      }
      let next_ones = self.ones & other.ones;
      let next_off = match (self.offset, other.offset) {
         (Some(a), Some(b)) if a == b => Some(a),
         _ => None,
      };
      let changed = next_ones != self.ones || next_off != self.offset;
      self.ones = next_ones;
      self.offset = next_off;
      changed
   }
}

/// Offset of a `= 1` store of `width` bytes into the `Node` receiver's style
/// struct on every path through a tiny `Node` style setter.
#[expect(
   clippy::too_many_lines,
   reason = "fixed-point CFG MUST-dataflow verifying width-exact constant 1 stores"
)]
fn const_one_store(
   ix: &Index<'_>,
   addr: usize,
   width: u8,
   style_mut: Option<usize>,
) -> Option<isize> {
   const MAX_PASSES: usize = 64;
   let (steps, held) = style_setter_writes(ix, addr, 0x60, style_mut)?;
   if steps.is_empty() {
      return None;
   }
   let mut by_addr = std::collections::HashMap::with_capacity(steps.len());
   for (idx, step) in steps.iter().enumerate() {
      by_addr.insert(step.at, idx);
   }
   let mut in_states = vec![OneStoreState::unreachable(); steps.len()];
   in_states[0] = OneStoreState {
      reachable: true,
      ones:      0,
      offset:    None,
   };
   let mut converged = false;
   for _ in 0..MAX_PASSES {
      let mut changed = false;
      for (idx, (step, &mask)) in steps.iter().zip(&held).enumerate() {
         if !in_states[idx].reachable {
            continue;
         }
         if flow::jumps_away(step) {
            return None;
         }
         let mut out = in_states[idx];
         match step.op {
            Op::Store {
               value: Value::Imm(1),
               base,
               offset,
               size,
            } if size == width && offset > 0 && (mask & (1 << base)) != 0 => {
               out.offset = Some(offset);
            },
            Op::Store {
               value: Value::Reg(reg),
               base,
               offset,
               size,
            } if size == width
               && offset > 0
               && (mask & (1 << base)) != 0
               && usize::from(reg) < 32
               && (out.ones & (1 << reg)) != 0
               && store_reg_is_low_lane(ix, step, width) =>
            {
               out.offset = Some(offset);
            },
            _ => {},
         }
         out.ones &= !step.writes;
         if flow::calls(step) {
            out.ones = 0;
         }
         if let Op::Imm { reg, value: 1 } = step.op
            && usize::from(reg) < 32
            && imm_one_matches_width(ix, step, width)
         {
            out.ones |= 1 << reg;
         }
         match step.op {
            Op::Ret => {},
            _ if is_trap_step(step) => {},
            Op::Jump(target) => {
               let &tidx = by_addr.get(&target)?;
               changed |= in_states[tidx].meet_from(out);
            },
            Op::Branch(target) => {
               let &tidx = by_addr.get(&target)?;
               changed |= in_states[tidx].meet_from(out);
               if idx + 1 < steps.len() {
                  changed |= in_states[idx + 1].meet_from(out);
               }
            },
            _ => {
               if idx + 1 < steps.len() {
                  changed |= in_states[idx + 1].meet_from(out);
               }
            },
         }
      }
      if !changed {
         converged = true;
         break;
      }
   }
   if !converged {
      return None;
   }
   let mut ret_off = None;
   for (idx, step) in steps.iter().enumerate() {
      if in_states[idx].reachable && step.op == Op::Ret {
         let off = in_states[idx].offset?;
         if let Some(prev) = ret_off {
            if prev != off {
               return None;
            }
         } else {
            ret_off = Some(off);
         }
      }
   }
   ret_off
}

/// Whether `addr` is a tiny `Node` style setter that zeroes an 8-byte field on
/// the `Node` receiver's style struct (e.g. `min_w_0`).
fn clears_qword(ix: &Index<'_>, addr: usize, style_mut: Option<usize>) -> bool {
   let Some((steps, held)) = style_setter_writes(ix, addr, 0x60, style_mut) else {
      return false;
   };
   steps.iter().zip(held).any(|(step, mask)| {
      matches!(
         step.op,
         Op::Store {
            value: Value::Imm(0),
            base,
            offset,
            size: 8,
         } if offset > 0 && (mask & (1 << base)) != 0
      ) || super::clears(ix, step)
         .is_some_and(|(base, offset, size)| offset > 0 && size == 8 && (mask & (1 << base)) != 0)
   })
}

#[derive(Clone, PartialEq, Eq)]
struct FloatSetterState {
   reachable:  bool,
   xmms:       u32,
   slots:      std::collections::BTreeSet<isize>,
   stored_off: Option<u64>,
}

impl FloatSetterState {
   const fn unreachable() -> Self {
      Self {
         reachable:  false,
         xmms:       0,
         slots:      std::collections::BTreeSet::new(),
         stored_off: None,
      }
   }

   fn meet_from(&mut self, other: &Self) -> bool {
      if !other.reachable {
         return false;
      }
      if !self.reachable {
         *self = other.clone();
         return true;
      }
      let next_xmms = self.xmms & other.xmms;
      let next_stored = if self.stored_off == other.stored_off {
         self.stored_off
      } else {
         None
      };
      let mut changed = next_xmms != self.xmms || next_stored != self.stored_off;
      self.xmms = next_xmms;
      self.stored_off = next_stored;
      let before_len = self.slots.len();
      self.slots.retain(|slot| other.slots.contains(slot));
      changed |= self.slots.len() != before_len;
      changed
   }
}

/// Whether `addr` is a `Node::text_size(node, px: f32) -> Node` setter: calls
/// `style_mut` on `node` (and returns `node`), and stores the incoming float
/// argument (`xmm1` on Win64, `xmm0` on `SysV`, including across stack spills
/// and reloads) into a 4-byte field of the returned style struct on every
/// control-flow path to return.
#[expect(
   clippy::too_many_lines,
   reason = "fixed-point CFG MUST-dataflow tracking XMM copies and stack spills across style_mut"
)]
fn is_text_size_setter(ix: &Index<'_>, addr: usize, style_mut: Option<usize>) -> bool {
   use iced_x86::{
      Decoder,
      DecoderOptions,
      InstructionInfoFactory,
      Mnemonic,
      OpAccess,
      OpKind,
      Register,
   };

   const MAX_PASSES: usize = 64;
   let Some(func) = ix.func(addr).ok().filter(|f| f.size() <= 0x80) else {
      return false;
   };
   let Some((suffix, held)) = style_setter_writes(ix, addr, 0x80, style_mut) else {
      return false;
   };
   let float_param = match ix.isa {
      Isa::X86_64 { win64: true } => 1usize,
      Isa::X86_64 { win64: false } => 0usize,
      _ => return false,
   };
   let is_xmm_copy = |mn: Mnemonic| {
      matches!(
         mn,
         Mnemonic::Movaps
            | Mnemonic::Movups
            | Mnemonic::Movss
            | Mnemonic::Movd
            | Mnemonic::Movdqa
            | Mnemonic::Movdqu
            | Mnemonic::Vmovaps
            | Mnemonic::Vmovups
            | Mnemonic::Vmovss
            | Mnemonic::Vmovd
            | Mnemonic::Vmovdqa
            | Mnemonic::Vmovdqu
      )
   };
   let steps = func.steps();
   if steps.is_empty() {
      return false;
   }
   let mut by_addr = std::collections::HashMap::with_capacity(steps.len());
   for (idx, step) in steps.iter().enumerate() {
      by_addr.insert(step.at, idx);
   }
   let regs_at = super::regs_of(ix, &steps);
   let sp = ix.isa.sp();
   let first_arg = ix.isa.arg(0);
   let suffix_start = steps.len().saturating_sub(suffix.len());
   let mut in_states = vec![FloatSetterState::unreachable(); steps.len()];
   in_states[0] = FloatSetterState {
      reachable:  true,
      xmms:       1u32 << float_param,
      slots:      std::collections::BTreeSet::new(),
      stored_off: None,
   };
   let mut factory = InstructionInfoFactory::new();
   let mut converged = false;
   for _ in 0..MAX_PASSES {
      let mut changed = false;
      for (idx, step) in steps.iter().enumerate() {
         if !in_states[idx].reachable {
            continue;
         }
         if flow::jumps_away(step) {
            return false;
         }
         let mut out = in_states[idx].clone();
         let Some(code) = ix.image.read(step.at, usize::from(step.len)) else {
            return false;
         };
         let insn = Decoder::with_ip(64, code, step.at as u64, DecoderOptions::NONE).decode();
         if idx >= suffix_start {
            let mask = held[idx - suffix_start];
            let tracked_float_store = matches!(
               insn.mnemonic(),
               Mnemonic::Movss | Mnemonic::Movd | Mnemonic::Vmovss | Mnemonic::Vmovd
            ) && insn.op0_kind() == OpKind::Memory
               && insn.op1_kind() == OpKind::Register
               && insn.op1_register().is_xmm()
               && insn.memory_index() == Register::None
               && insn.memory_base().is_gpr64()
               && insn.memory_displacement64() > 0
               && (mask & (1 << insn.memory_base().number())) != 0
               && (out.xmms & (1 << insn.op1_register().number())) != 0;
            if tracked_float_store {
               out.stored_off = Some(insn.memory_displacement64());
            } else if let Some(prev_off) = out.stored_off {
               let info = factory.info(&insn);
               for used in info.used_memory() {
                  let is_write = matches!(
                     used.access(),
                     OpAccess::Write
                        | OpAccess::ReadWrite
                        | OpAccess::CondWrite
                        | OpAccess::ReadCondWrite
                  );
                  if !is_write {
                     continue;
                  }
                  if used.index() != Register::None {
                     out.stored_off = None;
                     break;
                  }
                  if used.base().is_gpr64() && (mask & (1 << used.base().number())) != 0 {
                     let start = used.displacement();
                     let end = start.saturating_add(used.memory_size().size() as u64);
                     if start < prev_off.saturating_add(4) && end > prev_off {
                        out.stored_off = None;
                        break;
                     }
                  }
               }
            }
         }
         if flow::calls(step) {
            // Win64 preserves xmm6..xmm15 across calls; SysV clobbers all xmm.
            out.xmms = match ix.isa {
               Isa::X86_64 { win64: true } => out.xmms & 0xFFC0,
               _ => 0,
            };
            // Drop spills below the active stack pointer (or inside Win64 home
            // space) and any slot whose address was passed to the callee.
            if let Val::Stack(sp_off) = regs_at[idx][usize::from(sp)] {
               let min_safe = if matches!(ix.isa, Isa::X86_64 { win64: true }) {
                  sp_off.checked_add(0x20)
               } else {
                  Some(sp_off)
               };
               if let Some(min_safe) = min_safe {
                  out.slots.retain(|&slot| slot >= min_safe);
               } else {
                  out.slots.clear();
               }
            } else {
               out.slots.clear();
            }
            if let Some(arg0) = first_arg
               && let Val::Stack(escaped) = regs_at[idx][usize::from(arg0)]
            {
               out.slots.retain(|&slot| {
                  slot.saturating_add(4) <= escaped || slot >= escaped.saturating_add(8)
               });
            }
         } else {
            // Track stack spills of the incoming float and invalidate overwritten slots.
            let info = factory.info(&insn);
            for used in info.used_memory() {
               let is_write = matches!(
                  used.access(),
                  OpAccess::Write
                     | OpAccess::ReadWrite
                     | OpAccess::CondWrite
                     | OpAccess::ReadCondWrite
               );
               if !is_write {
                  continue;
               }
               if used.base() == Register::RIP && used.index() == Register::None {
                  continue;
               }
               if used.index() != Register::None || !used.base().is_gpr64() {
                  out.slots.clear();
                  continue;
               }
               let base = used.base().number();
               if let Val::Stack(base_off) = regs_at[idx][base]
                  && let Ok(disp) = isize::try_from(used.displacement().cast_signed())
                  && let Some(slot) = base_off.checked_add(disp)
                  && let Ok(len) = isize::try_from(used.memory_size().size())
                  && let Some(end) = slot.checked_add(len)
               {
                  out.slots
                     .retain(|&existing| existing.saturating_add(4) <= slot || existing >= end);
                  if is_xmm_copy(insn.mnemonic())
                     && insn.op0_kind() == OpKind::Memory
                     && insn.op1_kind() == OpKind::Register
                     && insn.op1_register().is_xmm()
                     && len >= 4
                     && (out.xmms & (1 << insn.op1_register().number())) != 0
                  {
                     out.slots.insert(slot);
                  }
               } else if idx < suffix_start || (held[idx - suffix_start] & (1 << base)) == 0 {
                  out.slots.clear();
               }
            }
            let before_xmms = out.xmms;
            out.xmms &= !written_vector_mask(&mut factory, &insn);
            if insn.op0_kind() == OpKind::Register && insn.op0_register().is_xmm() {
               let dst = insn.op0_register().number();
               let restored = is_xmm_copy(insn.mnemonic())
                  && if insn.mnemonic() == Mnemonic::Vmovss && insn.op_count() == 3 {
                     insn.op2_kind() == OpKind::Register
                        && insn.op2_register().is_xmm()
                        && (before_xmms & (1 << insn.op2_register().number())) != 0
                  } else {
                     match insn.op1_kind() {
                        OpKind::Register => {
                           insn.op1_register().is_xmm()
                              && (before_xmms & (1 << insn.op1_register().number())) != 0
                        },
                        OpKind::Memory => {
                           insn.memory_index() == Register::None
                              && insn.memory_base().is_gpr64()
                              && matches!(
                                 regs_at[idx][insn.memory_base().number()],
                                 Val::Stack(base_off)
                                    if isize::try_from(insn.memory_displacement64().cast_signed())
                                       .ok()
                                       .and_then(|disp| base_off.checked_add(disp))
                                       .is_some_and(|slot| out.slots.contains(&slot))
                              )
                        },
                        _ => false,
                     }
                  };
               if restored {
                  out.xmms |= 1 << dst;
               }
            }
         }
         match step.op {
            Op::Ret => {},
            _ if is_trap_step(step) => {},
            Op::Jump(target) => {
               let Some(&tidx) = by_addr.get(&target) else {
                  return false;
               };
               changed |= in_states[tidx].meet_from(&out);
            },
            Op::Branch(target) => {
               let Some(&tidx) = by_addr.get(&target) else {
                  return false;
               };
               changed |= in_states[tidx].meet_from(&out);
               if idx + 1 >= steps.len() {
                  return false;
               }
               changed |= in_states[idx + 1].meet_from(&out);
            },
            _ => {
               if idx + 1 >= steps.len() {
                  return false;
               }
               changed |= in_states[idx + 1].meet_from(&out);
            },
         }
      }
      if !changed {
         converged = true;
         break;
      }
   }
   if !converged {
      return false;
   }
   let mut agreed_off: Option<u64> = None;
   for (idx, step) in steps.iter().enumerate() {
      if in_states[idx].reachable && step.op == Op::Ret {
         let Some(off) = in_states[idx].stored_off else {
            return false;
         };
         match agreed_off {
            None => agreed_off = Some(off),
            Some(prev) if prev != off => return false,
            Some(_) => {},
         }
      }
   }
   agreed_off.is_some()
}

/// Verifies at the call site inside `container` that `text_size` at
/// `steps[text_at]` receives the live `Node` in `arg(0)` and the scaled float
/// returned by `scale` (`steps[scale_at]`) in its float argument register, and
/// that its returned `Node` flows into `line_height` (`steps[lh_at]`) in
/// `arg(0)`.
fn validates_text_size_call(
   ix: &Index<'_>,
   steps: &[Step],
   new_at: usize,
   scale_at: usize,
   text_at: usize,
   lh_at: usize,
   style_mut: Option<usize>,
) -> bool {
   let Some(first) = ix.isa.arg(0) else {
      return false;
   };
   let ret = ix.isa.ret();
   // Check that `text_size`'s float argument carries `scale`'s `xmm0` return.
   let want_xmm = match ix.isa {
      Isa::X86_64 { win64: true } => 1usize,
      Isa::X86_64 { win64: false } => 0usize,
      _ => return false,
   };
   // Reject any control-flow edge that can enter `(scale_at + 1)..=text_at`
   // without first executing `scale` at `scale_at`.
   if steps.iter().any(flow::jumps_away) {
      return false;
   }
   let window_addrs: std::collections::HashSet<usize> =
      steps[scale_at + 1..=text_at].iter().map(|s| s.at).collect();
   if steps.iter().any(|step| {
      matches!(step.op, Op::Branch(target) | Op::Jump(target) if window_addrs.contains(&target))
   }) {
      return false;
   }
   let mut factory = iced_x86::InstructionInfoFactory::new();
   let mut scaled_xmms = 1u32 << 0;
   for step in &steps[scale_at + 1..text_at] {
      if flow::calls(step) {
         return false;
      }
      let Some(code) = ix.image.read(step.at, usize::from(step.len)) else {
         return false;
      };
      let insn = iced_x86::Decoder::with_ip(
         64,
         code,
         step.at as u64,
         iced_x86::DecoderOptions::NONE,
      )
      .decode();
      if insn.flow_control() != iced_x86::FlowControl::Next {
         return false;
      }
      let before_xmms = scaled_xmms;
      scaled_xmms &= !written_vector_mask(&mut factory, &insn);
      if insn.op0_kind() == iced_x86::OpKind::Register && insn.op0_register().is_xmm() {
         let dst = insn.op0_register().number();
         let copied = if insn.mnemonic() == iced_x86::Mnemonic::Vmovss && insn.op_count() == 3 {
            insn.op2_kind() == iced_x86::OpKind::Register
               && insn.op2_register().is_xmm()
               && (before_xmms & (1 << insn.op2_register().number())) != 0
         } else {
            matches!(
               insn.mnemonic(),
               iced_x86::Mnemonic::Movaps
                  | iced_x86::Mnemonic::Movups
                  | iced_x86::Mnemonic::Movss
                  | iced_x86::Mnemonic::Vmovaps
                  | iced_x86::Mnemonic::Vmovups
                  | iced_x86::Mnemonic::Vmovss
            ) && insn.op1_kind() == iced_x86::OpKind::Register
               && insn.op1_register().is_xmm()
               && (before_xmms & (1 << insn.op1_register().number())) != 0
         };
         if copied {
            scaled_xmms |= 1 << dst;
         }
      }
   }
   if scaled_xmms & (1 << want_xmm) == 0 {
      return false;
   }
   // Check on every control-flow path that the live `Node` flows from
   // `node_new` into `text_size(arg0)`, and from `text_size`'s return into
   // `line_height(arg0)`.
   live_node_reaches_call(ix, &steps[text_at + 1..=lh_at], ret, first, style_mut)
      && live_node_reaches_call(ix, &steps[new_at + 1..=text_at], ret, first, style_mut)
}

/// Fixed-point forward meet over `span` proving the live `Node` created in
/// `ret` reaches `first` at the last step of `span` on every control-flow path.
fn live_node_reaches_call(
   ix: &Index<'_>,
   span: &[Step],
   ret: Reg,
   first: Reg,
   style_mut: Option<usize>,
) -> bool {
   if span.is_empty() || span.iter().any(flow::jumps_away) {
      return false;
   }
   let mut by_addr = std::collections::HashMap::with_capacity(span.len());
   for (idx, step) in span.iter().enumerate() {
      by_addr.insert(step.at, idx);
   }
   let mut in_mask: Vec<Option<u32>> = vec![None; span.len()];
   in_mask[0] = Some(1u32 << ret);
   let meet = |slot: &mut Option<u32>, val: u32| -> bool {
      match *slot {
         None => {
            *slot = Some(val);
            true
         },
         Some(cur) if (cur & val) != cur => {
            *slot = Some(cur & val);
            true
         },
         Some(_) => false,
      }
   };
   let mut converged = false;
   for _ in 0..32 {
      let mut changed = false;
      for (idx, step) in span.iter().enumerate().take(span.len() - 1) {
         let Some(mask) = in_mask[idx] else {
            continue;
         };
         let out = if flow::calls(step) {
            let returns_node = match step.op {
               Op::Call(callee) => {
                  mask & (1 << first) != 0
                     && style_setter_writes(ix, callee, 0x80, style_mut).is_some()
               },
               _ => false,
            };
            let mut next = mask & !ix.isa.caller_saved();
            if returns_node {
               next |= 1 << ret;
            }
            next
         } else {
            match step.op {
               Op::Move { dst, src } if is_full_width_move(ix, step) => {
                  if mask & (1 << src) != 0 {
                     mask | (1 << dst)
                  } else {
                     mask & !(1 << dst)
                  }
               },
               _ => mask & !step.writes,
            }
         };
         match step.op {
            Op::Branch(target) => {
               changed |= meet(&mut in_mask[idx + 1], out);
               let Some(&target_idx) = by_addr.get(&target) else {
                  return false;
               };
               changed |= meet(&mut in_mask[target_idx], out);
            },
            Op::Jump(target) => {
               let Some(&target_idx) = by_addr.get(&target) else {
                  return false;
               };
               changed |= meet(&mut in_mask[target_idx], out);
            },
            Op::Ret => {},
            _ => {
               changed |= meet(&mut in_mask[idx + 1], out);
            },
         }
      }
      if !changed {
         converged = true;
         break;
      }
   }
   converged && in_mask[span.len() - 1].is_some_and(|mask| mask & (1 << first) != 0)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HslaPtr {
   Unset,
   /// Exact byte offset from entry `arg(1)` (`&Hsla`).
   Offset(isize),
   /// Derived from `arg(1)` with an unknown or conflicting displacement.
   UnknownOffset,
   /// Proven unrelated to `arg(1)`.
   Other,
}

impl HslaPtr {
   const fn meet(self, other: Self) -> Self {
      match (self, other) {
         (Self::Unset, x) | (x, Self::Unset) => x,
         (Self::Offset(a), Self::Offset(b)) if a == b => Self::Offset(a),
         (Self::Other, Self::Other) => Self::Other,
         _ => Self::UnknownOffset,
      }
   }

   const fn offset(self, delta: isize) -> Self {
      match self {
         Self::Offset(base) => match base.checked_add(delta) {
            Some(next) => Self::Offset(next),
            None => Self::UnknownOffset,
         },
         Self::UnknownOffset => Self::UnknownOffset,
         Self::Other | Self::Unset => Self::Other,
      }
   }
}

/// Whether `callee` reads a full 16-byte `[f32; 4]` HSLA struct through its
/// second argument (`arg(1)`), distinguishing `text_color(node, &Hsla)` from a
/// setter taking a packed `u32` value. Tracks derived aliases with exact byte
/// displacements across the CFG and rejects any write, indexed access,
/// unbounded derived access, or read leaving `0..16`.
#[expect(
   clippy::too_many_lines,
   reason = "CFG pointer-offset dataflow validating all direct and derived accesses through &Hsla stay within 0..16"
)]
fn reads_hsla_arg(ix: &Index<'_>, callee: usize, style_mut: Option<usize>) -> bool {
   use iced_x86::{
      Decoder,
      DecoderOptions,
      InstructionInfoFactory,
      Mnemonic,
      OpAccess,
      OpKind,
      Register,
   };
   const MAX_PASSES: usize = 64;

   #[derive(Clone, Copy, PartialEq, Eq)]
   struct HslaState {
      reachable: bool,
      escaped:   bool,
      regs:      [HslaPtr; 32],
   }

   impl HslaState {
      const fn unreachable() -> Self {
         Self {
            reachable: false,
            escaped:   false,
            regs:      [HslaPtr::Unset; 32],
         }
      }

      fn entry(arg1: Reg) -> Self {
         let mut regs = [HslaPtr::Other; 32];
         regs[usize::from(arg1)] = HslaPtr::Offset(0);
         Self {
            reachable: true,
            escaped:   false,
            regs,
         }
      }

      fn meet_from(&mut self, other: Self) -> bool {
         if !other.reachable {
            return false;
         }
         if !self.reachable {
            *self = other;
            return true;
         }
         let esc_changed = other.escaped && !self.escaped;
         if esc_changed {
            self.escaped = true;
         }
         let mut changed = esc_changed;
         for (dst, src) in self.regs.iter_mut().zip(other.regs) {
            let joined = dst.meet(src);
            if joined != *dst {
               *dst = joined;
               changed = true;
            }
         }
         changed
      }
   }

   let Some(arg1) = ix.isa.arg(1) else {
      return false;
   };
   let Ok(func) = ix.func(callee) else {
      return false;
   };
   let steps = func.steps();
   if steps.is_empty() {
      return false;
   }
   let isa = ix.isa;
   let caller_saved = isa.caller_saved();
   let mut by_addr = std::collections::HashMap::with_capacity(steps.len());
   for (idx, step) in steps.iter().enumerate() {
      by_addr.insert(step.at, idx);
   }
   let mut in_states = vec![HslaState::unreachable(); steps.len()];
   in_states[0] = HslaState::entry(arg1);
   let mut factory = InstructionInfoFactory::new();
   let mut converged = false;

   for _ in 0..MAX_PASSES {
      let mut changed = false;
      for (idx, step) in steps.iter().enumerate() {
         let before = in_states[idx];
         if !before.reachable {
            continue;
         }
         if flow::jumps_away(step) {
            return false;
         }
         let mut out = before;
         if flow::calls(step) {
            let is_style_mut = matches!(step.op, Op::Call(sub) if Some(sub) == style_mut);
            if is_style_mut {
               // `Node::style_mut(&mut node)` takes only `arg(0)`; the caller
               // may leave `&Hsla` untouched in `arg(1)` while preserving it in
               // a callee-saved register.
               if ix
                  .isa
                  .arg(0)
                  .is_none_or(|a0| before.regs[usize::from(a0)] != HslaPtr::Other)
               {
                  return false;
               }
            } else {
               for reg in std::iter::once(isa.sret()).chain((0..8).filter_map(|i| isa.arg(i))) {
                  if before.regs[usize::from(reg)] != HslaPtr::Other {
                     return false;
                  }
               }
            }
            let clobber = if out.escaped {
               HslaPtr::UnknownOffset
            } else {
               HslaPtr::Other
            };
            for (r, slot) in out.regs.iter_mut().enumerate() {
               if caller_saved & (1 << r) != 0 {
                  *slot = clobber;
               }
            }
         } else {
            let mut default_def = HslaPtr::UnknownOffset;
            match isa {
               Isa::X86_64 { .. } => {
                  let Some(code) = ix.image.read(step.at, usize::from(step.len)) else {
                     return false;
                  };
                  let insn =
                     Decoder::with_ip(64, code, step.at as u64, DecoderOptions::NONE).decode();
                  let info = factory.info(&insn);
                  let zero_idiom = matches!(insn.mnemonic(), Mnemonic::Xor | Mnemonic::Sub)
                     && insn.op0_kind() == OpKind::Register
                     && insn.op1_kind() == OpKind::Register
                     && insn.op0_register() == insn.op1_register()
                     && (insn.op0_register().is_gpr32() || insn.op0_register().is_gpr64());
                  let is_lea = insn.mnemonic() == Mnemonic::Lea;
                  let mut mem_addr_mask = 0u32;
                  let mut reads_mem = false;
                  let mut writes_mem = false;
                  for used in info.used_memory() {
                     if matches!(
                        used.access(),
                        OpAccess::Read
                           | OpAccess::ReadWrite
                           | OpAccess::CondRead
                           | OpAccess::ReadCondWrite
                     ) {
                        reads_mem = true;
                     }
                     if matches!(
                        used.access(),
                        OpAccess::Write
                           | OpAccess::ReadWrite
                           | OpAccess::CondWrite
                           | OpAccess::ReadCondWrite
                     ) {
                        writes_mem = true;
                     }
                     if used.base().full_register().is_gpr64() {
                        mem_addr_mask |= 1u32 << used.base().full_register().number();
                     }
                     if used.index().full_register().is_gpr64() {
                        mem_addr_mask |= 1u32 << used.index().full_register().number();
                     }
                  }
                  let mut reg_ops = 0u32;
                  for op_i in 0..insn.op_count() {
                     if insn.op_kind(op_i) == OpKind::Register
                        && insn.op_register(op_i).full_register().is_gpr64()
                     {
                        reg_ops |= 1u32 << insn.op_register(op_i).full_register().number();
                     }
                  }
                  let mut reads_hsla = false;
                  for used in info.used_registers() {
                     if matches!(
                        used.access(),
                        OpAccess::Read
                           | OpAccess::ReadWrite
                           | OpAccess::CondRead
                           | OpAccess::ReadCondWrite
                     ) && used.register().full_register().is_gpr64()
                     {
                        let r = used.register().full_register().number();
                        let only_addr = !is_lea
                           && mem_addr_mask & (1u32 << r) != 0
                           && reg_ops & (1u32 << r) == 0;
                        if !only_addr && before.regs[r] != HslaPtr::Other {
                           reads_hsla = true;
                        }
                     }
                  }
                  if writes_mem && reads_hsla {
                     out.escaped = true;
                  }
                  default_def = if zero_idiom {
                     HslaPtr::Other
                  } else if reads_hsla || (reads_mem && before.escaped) {
                     HslaPtr::UnknownOffset
                  } else {
                     HslaPtr::Other
                  };
               },
               Isa::Aarch64 => {
                  let Some(raw) = ix.image.read(step.at, 4) else {
                     return false;
                  };
                  let word = u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]);
                  let is_mem = ((word >> 25) & 0b0101) == 0b0100;
                  if is_mem && step.mem_write == crate::index::MemWrite::None {
                     default_def = if before.escaped {
                        HslaPtr::UnknownOffset
                     } else {
                        HslaPtr::Other
                     };
                  } else if !is_mem {
                     let rn = ((word >> 5) & 0x1F) as usize;
                     let rm = ((word >> 16) & 0x1F) as usize;
                     let ra = ((word >> 10) & 0x1F) as usize;
                     let reads_hsla = [rn, rm, ra]
                        .into_iter()
                        .any(|r| r < 31 && before.regs[r] != HslaPtr::Other);
                     default_def = if reads_hsla {
                        HslaPtr::UnknownOffset
                     } else {
                        HslaPtr::Other
                     };
                  } else if step.mem_write != crate::index::MemWrite::None {
                     let rt = (word & 0x1F) as usize;
                     let rt2 = ((word >> 10) & 0x1F) as usize;
                     if (rt < 31 && before.regs[rt] != HslaPtr::Other)
                        || (word & 0x3A00_0000 == 0x2800_0000
                           && rt2 < 31
                           && before.regs[rt2] != HslaPtr::Other)
                     {
                        out.escaped = true;
                     }
                  }
               },
               Isa::Thumb2 => {},
            }
            for (r, slot) in out.regs.iter_mut().enumerate() {
               if step.writes & (1 << r) != 0 {
                  *slot = default_def;
               }
            }
            match step.op {
               Op::Move { dst, src } => {
                  out.regs[usize::from(dst)] = if !step.narrow {
                     before.regs[usize::from(src)]
                  } else if before.regs[usize::from(src)] == HslaPtr::Other {
                     HslaPtr::Other
                  } else {
                     HslaPtr::UnknownOffset
                  };
               },
               Op::Offset { reg, base, offset } => {
                  out.regs[usize::from(reg)] = if !step.narrow {
                     before.regs[usize::from(base)].offset(offset)
                  } else if before.regs[usize::from(base)] == HslaPtr::Other {
                     HslaPtr::Other
                  } else {
                     HslaPtr::UnknownOffset
                  };
               },
               Op::Imm { reg, .. } | Op::Addr { reg, .. } => {
                  out.regs[usize::from(reg)] = HslaPtr::Other;
               },
               Op::Load { reg, .. } => {
                  if isa != Isa::Aarch64 || reg != 31 {
                     out.regs[usize::from(reg)] = if before.escaped {
                        HslaPtr::UnknownOffset
                     } else {
                        HslaPtr::Other
                     };
                  }
               },
               Op::LoadPair { regs: [a, b], .. } => {
                  let loaded = if before.escaped {
                     HslaPtr::UnknownOffset
                  } else {
                     HslaPtr::Other
                  };
                  if isa != Isa::Aarch64 || a != 31 {
                     out.regs[usize::from(a)] = loaded;
                  }
                  if isa != Isa::Aarch64 || b != 31 {
                     out.regs[usize::from(b)] = loaded;
                  }
               },
               Op::Store { value, .. } => {
                  if let Value::Reg(src) = value
                     && (isa != Isa::Aarch64 || src != 31)
                     && before.regs[usize::from(src)] != HslaPtr::Other
                  {
                     out.escaped = true;
                  }
               },
               Op::StorePair { values: [a, b], .. } => {
                  for src in [a, b] {
                     if (isa != Isa::Aarch64 || src != 31)
                        && before.regs[usize::from(src)] != HslaPtr::Other
                     {
                        out.escaped = true;
                     }
                  }
               },
               _ => {},
            }
         }
         if let Some((reg, delta)) = step.writeback {
            out.regs[usize::from(reg)] = before.regs[usize::from(reg)].offset(delta);
         }
         match step.op {
            Op::Ret => {},
            _ if is_trap_step(step) => {},
            Op::Jump(target) => {
               if let Some(&tidx) = by_addr.get(&target) {
                  changed |= in_states[tidx].meet_from(out);
               } else if std::iter::once(isa.sret())
                  .chain((0..8).filter_map(|i| isa.arg(i)))
                  .any(|r| out.regs[usize::from(r)] != HslaPtr::Other)
               {
                  return false;
               }
            },
            Op::Branch(target) => {
               if let Some(&tidx) = by_addr.get(&target) {
                  changed |= in_states[tidx].meet_from(out);
               } else if std::iter::once(isa.sret())
                  .chain((0..8).filter_map(|i| isa.arg(i)))
                  .any(|r| out.regs[usize::from(r)] != HslaPtr::Other)
               {
                  return false;
               }
               if idx + 1 < steps.len() {
                  changed |= in_states[idx + 1].meet_from(out);
               }
            },
            _ => {
               if idx + 1 < steps.len() {
                  changed |= in_states[idx + 1].meet_from(out);
               }
            },
         }
      }
      if !changed {
         converged = true;
         break;
      }
   }
   if !converged {
      return false;
   }

   let mut read_bytes = [false; 16];
   for (step, state) in steps.iter().zip(&in_states) {
      if !state.reachable {
         continue;
      }
      let decoded = super::selectable::accesses(ix, step);
      match isa {
         Isa::X86_64 { .. } => {
            let Some(code) = ix.image.read(step.at, usize::from(step.len)) else {
               return false;
            };
            let insn = Decoder::with_ip(64, code, step.at as u64, DecoderOptions::NONE).decode();
            let info = factory.info(&insn);
            for used in info.used_memory() {
               let base_ptr = if used.base().is_gpr64() {
                  state.regs[used.base().number()]
               } else {
                  HslaPtr::Other
               };
               let idx_ptr = if used.index().is_gpr64() {
                  state.regs[used.index().number()]
               } else {
                  HslaPtr::Other
               };
               if idx_ptr != HslaPtr::Other {
                  return false;
               }
               match base_ptr {
                  HslaPtr::Other => {},
                  HslaPtr::UnknownOffset | HslaPtr::Unset => return false,
                  HslaPtr::Offset(base_disp) => {
                     if used.index() != Register::None {
                        return false;
                     }
                     if matches!(
                        used.access(),
                        OpAccess::Write
                           | OpAccess::ReadWrite
                           | OpAccess::CondWrite
                           | OpAccess::ReadCondWrite
                     ) {
                        return false;
                     }
                     let Ok(disp) = isize::try_from(used.displacement().cast_signed()) else {
                        return false;
                     };
                     let Some(total_off) = base_disp.checked_add(disp) else {
                        return false;
                     };
                     let Ok(start) = usize::try_from(total_off) else {
                        return false;
                     };
                     let size = used.memory_size().size();
                     if size == 0 || start.checked_add(size).is_none_or(|end| end > 16) {
                        return false;
                     }
                  },
               }
            }
         },
         Isa::Aarch64 => {
            let Some(raw) = ix.image.read(step.at, 4) else {
               return false;
            };
            let word = u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]);
            if ((word >> 25) & 0b0101) == 0b0100 {
               let rn = ((word >> 5) & 0x1F) as usize;
               let rm = ((word >> 16) & 0x1F) as usize;
               let base_ptr = if rn < 31 {
                  state.regs[rn]
               } else {
                  HslaPtr::Other
               };
               let idx_ptr = if rm < 31 {
                  state.regs[rm]
               } else {
                  HslaPtr::Other
               };
               // Reject register-offset (indexed) loads/stores or any other
               // load/store through an HSLA-derived pointer not decoded by `accesses`.
               if (word & 0x3B20_0C00 == 0x3820_0800
                  && (base_ptr != HslaPtr::Other || idx_ptr != HslaPtr::Other))
                  || matches!(base_ptr, HslaPtr::UnknownOffset | HslaPtr::Unset)
                  || (matches!(base_ptr, HslaPtr::Offset(_)) && decoded.is_empty())
               {
                  return false;
               }
            }
         },
         Isa::Thumb2 => {},
      }
      for acc in decoded {
         let base_ptr = state.regs[usize::from(acc.base)];
         let HslaPtr::Offset(base_disp) = base_ptr else {
            if base_ptr != HslaPtr::Other {
               return false;
            }
            continue;
         };
         if acc.write {
            return false;
         }
         let Some(total_off) = base_disp.checked_add(acc.offset) else {
            return false;
         };
         let Ok(start) = usize::try_from(total_off) else {
            return false;
         };
         let Some(end) = start.checked_add(acc.size) else {
            return false;
         };
         if end > 16 {
            return false;
         }
         for byte in &mut read_bytes[start..end] {
            *byte = true;
         }
      }
   }
   read_bytes.iter().all(|&b| b)
}

/// Extracts `(flex, flex_col, min_w_0, text_size, text_color)` from the styled
/// `Node` container helper inside `render_markdown`.
fn extract_text_styles(
   ix: &Index<'_>,
   container_addr: usize,
   node_new: usize,
   scale: usize,
   line_height: usize,
) -> Found<(usize, usize, usize, usize, usize)> {
   let container = ix.func(container_addr)?;
   let steps = container.steps();
   let calls: Vec<(usize, usize)> = steps
      .iter()
      .enumerate()
      .filter_map(|(at, step)| {
         match step.op {
            Op::Call(callee) => Some((at, callee)),
            _ => None,
         }
      })
      .collect();

   let style_mut = node_style_mut(ix, line_height);
   let new_pos = calls
      .iter()
      .position(|&(_, c)| c == node_new)
      .ok_or("styled container does not call node_new")?;
   let lh_pos = calls[new_pos + 1..]
      .iter()
      .position(|&(_, c)| c == line_height)
      .map(|off| new_pos + 1 + off)
      .ok_or("styled container does not call line_height")?;

   let scale_positions: Vec<usize> = calls[new_pos + 1..lh_pos]
      .iter()
      .enumerate()
      .filter_map(|(off, &(_, c))| (c == scale).then_some(new_pos + 1 + off))
      .collect();
   if scale_positions.is_empty() {
      return Err("styled container does not call scale".to_owned());
   }
   let mut text_size_matches: Vec<(usize, usize)> = Vec::new();
   for &scale_pos in &scale_positions {
      for &(step_at, callee) in &calls[scale_pos + 1..lh_pos] {
         if callee != scale
            && callee != line_height
            && is_text_size_setter(ix, callee, style_mut)
            && validates_text_size_call(
               ix,
               &steps,
               calls[new_pos].0,
               calls[scale_pos].0,
               step_at,
               calls[lh_pos].0,
               style_mut,
            )
         {
            text_size_matches.push((scale_pos, callee));
         }
      }
   }
   let [(text_scale_pos, text_size)] = text_size_matches[..] else {
      return Err(format!(
         "message text_size setter matched {} candidates",
         text_size_matches.len()
      ));
   };
   let text_color = calls
      .get(lh_pos + 1)
      .map(|&(_, c)| c)
      .filter(|&c| const_one_store(ix, c, 4, style_mut).is_some() && reads_hsla_arg(ix, c, style_mut))
      .ok_or("message text_color setter not found")?;

   let pre = &calls[new_pos + 1..text_scale_pos];
   let flex_pairs: Vec<(usize, usize, usize)> = pre
      .windows(2)
      .enumerate()
      .filter_map(|(idx, pair)| {
         let a = const_one_store(ix, pair[0].1, 1, style_mut)?;
         let b = const_one_store(ix, pair[1].1, 1, style_mut)?;
         (b == a + 1).then_some((idx, pair[0].1, pair[1].1))
      })
      .collect();
   let [(flex_idx, flex, flex_col)] = flex_pairs[..] else {
      return Err(format!(
         "message flex/flex_col setters matched {} candidates",
         flex_pairs.len()
      ));
   };
   let min_w_0_matches: Vec<usize> = pre[flex_idx + 2..]
      .iter()
      .map(|&(_, c)| c)
      .filter(|&c| clears_qword(ix, c, style_mut))
      .collect();
   let [min_w_0] = min_w_0_matches[..] else {
      return Err(format!(
         "message min_w_0 setter matched {} candidates",
         min_w_0_matches.len()
      ));
   };

   Ok((flex, flex_col, min_w_0, text_size, text_color))
}

/// `serde_json::to_value::<Message>`, which Phoenix runs to store a message,
/// and `drop_in_place::<serde_json::Value>`, which frees what it returns.
#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
pub struct MessageJson {
   /// `fn(out: *mut Result<Value, Error>, message: *const Message)`.
   pub to_value:   usize,
   /// `fn(value: *mut Value)`.
   pub drop_value: usize,
}

/// Locates [`MessageJson`].
///
/// `to_value` is the one function loading `"mention_everyone"` whose first string is
/// the struct name `Message` and whose next are the fields `id`, `channel_id`
/// and `guild_id`, with a `type` key and no `kind` (another `Message` model's).
pub fn message_json(ix: &Index<'_>) -> Found<MessageJson> {
   let to_value = ix
      .literal(b"mention_everyone")
      .filter(|func| {
         // An arm64 `adrp` is the page of the `add` after it: only the pair's
         // address counts.
         let strings = func
            .flat_steps()
            .windows(2)
            .filter_map(|pair| {
               match (pair[0].op, pair[1].op) {
                  (Op::Addr { reg, .. }, Op::Addr { reg: next, .. }) if next == reg => None,
                  (Op::Addr { target, .. }, _) => ix.image.read(target, 16),
                  _ => None,
               }
            })
            .collect::<Vec<&[u8]>>();
         let [first, id, channel, guild, ..] = strings.as_slice() else {
            return false;
         };
         first.starts_with(b"Message")
            && id.starts_with(b"id")
            && channel.starts_with(b"channel_id")
            && guild.starts_with(b"guild_id")
            && strings.iter().any(|s| s.starts_with(b"type"))
            && !strings.iter().any(|s| s.starts_with(b"kind"))
      })
      .one("Message to_value")?;
   Ok(MessageJson {
      to_value:   entry(ix, &to_value)?,
      drop_value: value_drop(ix, &to_value)?,
   })
}

/// Where callers enter `serialize`. 100825 serializes with a third argument,
/// a flag its one wrapper computes from the message before tail-jumping in
/// with the other two untouched, so that wrapper takes the two arguments
/// [`MessageJson::to_value`] and [`MessageWriter::serialize`] are called with.
fn entry(ix: &Index<'_>, serialize: &Func<'_>) -> Found<usize> {
   const WRAPPER: usize = 0x20;
   let (Some(first), Some(second), Some(flag)) = (ix.isa.arg(0), ix.isa.arg(1), ix.isa.arg(2))
   else {
      return Err("no argument registers".to_owned());
   };
   let wrappers = serialize
      .callers()
      .filter(|func| {
         let steps = func.steps();
         let Some((last, body)) = steps.split_last() else {
            return false;
         };
         let writes = body.iter().fold(0_u32, |mask, step| mask | step.writes);
         func.size() <= WRAPPER
            && last.op == Op::Jump(serialize.start)
            && !body.iter().any(flow::calls)
            && writes & 1 << flag != 0
            && writes & (1 << first | 1 << second) == 0
      })
      .iter()
      .map(|func| func.start)
      .collect::<Vec<_>>();
   match wrappers.as_slice() {
      [] => Ok(serialize.start),
      [wrapper] => Ok(*wrapper),
      _ => {
         Err(format!(
            "the Message serializer has {} flag wrappers",
            wrappers.len()
         ))
      },
   }
}

/// `<Message as Serialize>::serialize` into a `serde_json` writer, and the
/// allocator's free for the bytes it writes, which arm64 builds call in place
/// of [`MessageJson`].
#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
pub struct MessageWriter {
   /// `fn(x0 &Message, x1 &mut Serializer<&mut Vec<u8>>) -> x0
   /// Option<Box<Error>>`.
   pub serialize:  usize,
   /// `__rust_dealloc(x0 ptr, x1 size, x2 align)`.
   pub dealloc:    usize,
   /// The message's id, the first field it writes.
   pub message_id: usize,
}

/// Locates [`MessageWriter`].
///
/// The serializer is the one function loading `"mention_everyone"` whose
/// first strings are `{` and the `id` key, with `channel_id` and `guild_id`
/// keys and no `kind`. It moves its base once (`ldr xT, [xB, #w]!`)
/// and passes `&message.id` as `add x3, xB, #id`.
pub fn message_writer(ix: &Index<'_>) -> Found<MessageWriter> {
   let mut loaders = ix
      .text(b"mention_everyone")
      .into_iter()
      .flat_map(|hit| ix.flat_loaders(hit..hit + 1))
      .collect::<Vec<_>>();
   loaders.sort_unstable_by_key(|func| func.start);
   loaders.dedup_by_key(|func| func.start);
   let found = loaders
      .iter()
      .filter_map(|func| serializer(ix, func))
      .collect::<Vec<_>>();
   let &[(serialize, message_id)] = found.as_slice() else {
      return Err(format!("{} Message serializers", found.len()));
   };
   Ok(MessageWriter {
      serialize: entry(ix, &ix.func(serialize)?)?,
      dealloc: dealloc(ix).or_else(|err| {
         // Newer macOS builds' string drops don't single it out.
         let gpui = super::gpui::gpui(ix).map_err(|_| err)?;
         super::http::host_allocator(ix, gpui.alloc_or_oom).map(|(_, dealloc)| dealloc)
      })?,
      message_id,
   })
}

/// `(func, message_id)` when `func` is the serializer.
fn serializer(ix: &Index<'_>, func: &Func<'_>) -> Option<(usize, usize)> {
   let code = func.flat_steps();
   let loads = code
      .iter()
      .enumerate()
      .filter_map(|(at, step)| {
         match (step.op, step.native) {
            (Op::Addr { target, .. }, Native::Arm64(Insn::AddImm { .. })) => Some((at, target)),
            _ => None,
         }
      })
      .collect::<Vec<_>>();
   let strings = loads
      .iter()
      .filter_map(|&(at, target)| Some((at, ix.image.read(target, 16)?)))
      .collect::<Vec<_>>();
   let [(_, open), (id_at, id), ..] = strings.as_slice() else {
      return None;
   };
   let has = |key: &[u8]| strings.iter().any(|(_, text)| text.starts_with(key));
   if !(open.starts_with(b"{")
      && id.starts_with(b"id")
      && has(b"channel_id")
      && has(b"guild_id")
      && !has(b"kind"))
   {
      return None;
   }
   let (moved, base) = code.iter().take(16).find_map(|step| {
      match step.native {
         Native::Arm64(Insn::Writeback {
            rn,
            imm,
            load: true,
            ..
         }) => Some((usize::try_from(imm).ok()?, rn)),
         _ => None,
      }
   })?;
   let field = code[*id_at..].iter().take(6).find_map(|step| {
      match step.op {
         Op::Offset {
            reg: 3,
            base: from,
            offset,
         } if from == base => usize::try_from(offset).ok(),
         _ => None,
      }
   })?;
   Some((func.start, moved.checked_add(field)?))
}

/// `__rust_dealloc`, the call `String` drops end in, `mov w2, #1; b dealloc`,
/// some through a `b dealloc` thunk.
fn dealloc(ix: &Index<'_>) -> Found<usize> {
   let insn = |at: usize| ix.image.read_u32(at).map(|word| arm64::decode(word, at));
   let mut targets = ix
      .all_calls()
      .filter(|&(site, _)| {
         matches!(insn(site), Some(Insn::B { .. }))
            && matches!(
               site.checked_sub(4).and_then(insn),
               Some(Insn::MovZ { rd: 2, imm: 1, .. })
            )
      })
      .map(|(_, target)| {
         match insn(target) {
            Some(Insn::B { target: tail }) => tail,
            _ => target,
         }
      })
      .collect::<Vec<_>>();
   targets.sort_unstable();
   let mut ranked = targets
      .chunk_by(|left, right| left == right)
      .map(|run| (run[0], run.len()))
      .collect::<Vec<_>>();
   ranked.sort_unstable_by_key(|&(_, count)| Reverse(count));
   // 613 against 60 for the runner-up on 2233, but 53 against 28 on 100825,
   // where the winner has to free like the host's allocator.
   let frees = |func: usize| {
      ix.image
         .function_bounds(func)
         .is_some_and(|(start, end)| start == func && super::http::frees(ix, start, end))
   };
   match ranked[..] {
      [(dealloc, most), (_, next), ..] if most >= next * 4 || frees(dealloc) => Ok(dealloc),
      _ => Err("__rust_dealloc not found".to_owned()),
   }
}

/// `drop_in_place::<serde_json::Value>`, which the field serializers
/// `to_value` calls (or the ones their wrappers call) run on the value a map
/// insert replaces, and its callers on what it returns.
///
/// It loads the tag word from its argument, decodes the niche (`word ^ 1 <<
/// 63` when negative, `5` for an object otherwise), compares it with only `3`
/// and `4` (`String` and `Array`), and frees an object's index table of 8-byte
/// slots aligned to 16. ELF builds fold no identical functions, so every match
/// must be a copy of the same code.
fn value_drop(ix: &Index<'_>, to_value: &Func<'_>) -> Found<usize> {
   const NICHE: u64 = 1 << 63;
   const OBJECT: u64 = 5;
   const LONGEST: usize = 0x200;
   let (Some(value), Some(slot), Some(align)) = (ix.isa.arg(0), ix.isa.arg(2), ix.isa.arg(3))
   else {
      return Err("no argument registers".to_owned());
   };
   let calls_of = |func: usize| ix.function(func).map_or_default(|func| func.calls());
   let serializers = to_value.calls();
   let fields = serializers
      .iter()
      .copied()
      .flat_map(calls_of)
      .collect::<Vec<usize>>();
   // 100825 serializes each field through a wrapper, a level further down.
   let mut near = fields
      .iter()
      .copied()
      .flat_map(calls_of)
      .collect::<Vec<usize>>();
   near.extend(fields);
   near.extend(serializers);
   near.extend(to_value.callers().iter().flat_map(Func::calls));
   near.sort_unstable();
   near.dedup();

   let is_drop = |func: &Func<'_>| {
      let steps = func.steps();
      let mut tag = false;
      flow::follow(ix.isa, &steps, value, |step, holds| {
         tag |= matches!(step.op, Op::Load { base, offset: 0, size: 8, .. } if holds(base));
      });
      let imm = |want: u64| {
         steps
            .iter()
            .any(|step| matches!(step.op, Op::Imm { value, .. } if value == want))
      };
      // `Option<Value>`'s drop glue tests its own niche (`-1`) first.
      let mut cmps = steps
         .iter()
         .filter_map(|step| {
            match step.op {
               Op::Cmp { value, .. } => Some(value),
               _ => None,
            }
         })
         .collect::<Vec<u64>>();
      cmps.sort_unstable();
      cmps.dedup();
      let mut table = false;
      flow::walk(ix.isa, &steps, |_, step, regs| {
         table |= flow::calls(step)
            && regs[usize::from(slot)] == flow::Val::Imm(8)
            && regs[usize::from(align)] == flow::Val::Imm(16);
      });
      tag && imm(NICHE) && imm(OBJECT) && cmps == [3, 4] && table
   };
   let drops = near
      .into_iter()
      .filter_map(|start| ix.function(start).filter(|func| func.start == start))
      .filter(|func| func.size() <= LONGEST && is_drop(func))
      .collect::<Vec<Func<'_>>>();
   let (first, rest) = drops
      .split_first()
      .ok_or_else(|| format!("serde_json::Value drop glue not found near {to_value:?}"))?;
   if let Some(other) = rest.iter().find(|other| shape(other) != shape(first)) {
      return Err(format!(
         "serde_json::Value drop glue is ambiguous ({first:?}, {other:?})"
      ));
   }
   Ok(first.start)
}

/// `func`'s instructions with branches inside it relative to its start and
/// calls out of it masked, equal for two copies of the same code. Windows
/// keeps copies apart that tail-call different but identical `String` drops.
fn shape(func: &Func<'_>) -> Vec<(u8, Op)> {
   let local = func.start..func.end;
   func
      .steps()
      .iter()
      .map(|step| {
         let op = match step.op {
            Op::Branch(target) | Op::Jump(target) if local.contains(&target) => {
               Op::Branch(target - func.start)
            },
            Op::Call(_) | Op::Jump(_) => Op::Call(0),
            op => op,
         };
         (step.len, op)
      })
      .collect()
}

#[cfg(test)]
mod tests {
   use std::borrow::Cow;

   use phoenix_hook::image::{
      DataHits,
      Format,
      Image,
      Pdata,
      Segment,
   };

   use super::*;

   fn pe64_image<'a>(
      base: usize,
      code: &'a [u8],
      funcs: &[(usize, usize)],
      pdata_buf: &'a mut Vec<u8>,
   ) -> Image<'a> {
      pdata_buf.clear();
      for &(start, end) in funcs {
         let s = u32::try_from(start - base).unwrap();
         let e = u32::try_from(end - base).unwrap();
         pdata_buf.extend_from_slice(&s.to_le_bytes());
         pdata_buf.extend_from_slice(&e.to_le_bytes());
         pdata_buf.extend_from_slice(&0u32.to_le_bytes());
      }
      let pdata_addr = base + 0x8000;
      let pdata = Pdata::new(0x8664, base, pdata_addr, pdata_buf.len());
      Image {
         path:            String::new(),
         format:          Format::Pe,
         build_id:        None,
         segments:        vec![
            Segment {
               addr:       base + 0x1000,
               bytes:      Cow::Borrowed(code),
               executable: true,
               writable:   false,
            },
            Segment {
               addr:       pdata_addr,
               bytes:      Cow::Borrowed(pdata_buf.as_slice()),
               executable: false,
               writable:   false,
            },
         ],
         eh_frame_hdr:    None,
         arm_exidx:       None,
         pdata,
         pointer_width:   8,
         function_starts: None,
         data_hits:       DataHits::default(),
      }
   }

   #[test]
   fn win64_thunk_forwards_eax_prefix_width_and_verifies_return() {
      let win64 = Isa::X86_64 { win64: true };
      let base = 0x1_0000;
      let mut code = vec![0xCCu8; 0x120];
      let arg_mask = (0..4)
         .filter_map(|i| win64.arg(i))
         .fold(0u32, |m, r| m | (1 << r));

      // 0x1000: valid call-wrapper forwarding args 5..7 (arg 7 via `eax`) and returning `rax`.
      let good: &[u8] = &[
         0x48, 0x83, 0xEC, 0x38, // sub rsp, 0x38
         0x48, 0x8B, 0x44, 0x24, 0x60, // mov rax, [rsp+0x60]
         0x48, 0x89, 0x44, 0x24, 0x20, // mov [rsp+0x20], rax
         0x48, 0x8B, 0x44, 0x24, 0x68, // mov rax, [rsp+0x68]
         0x48, 0x89, 0x44, 0x24, 0x28, // mov [rsp+0x28], rax
         0x8B, 0x44, 0x24, 0x70, // mov eax, [rsp+0x70]
         0x89, 0x44, 0x24, 0x30, // mov [rsp+0x30], eax
         0xE8, 0xDB, 0x00, 0x00, 0x00, // call 0x1100
         0x48, 0x83, 0xC4, 0x38, // add rsp, 0x38
         0xC3, // ret
      ];
      code[..good.len()].copy_from_slice(good);

      // 0x1060: replaces `rax` with `rcx` before returning -> must be rejected.
      let bad: &[u8] = &[
         0x48, 0x83, 0xEC, 0x38, // sub rsp, 0x38
         0x48, 0x8B, 0x44, 0x24, 0x60, // mov rax, [rsp+0x60]
         0x48, 0x89, 0x44, 0x24, 0x20, // mov [rsp+0x20], rax
         0x48, 0x8B, 0x44, 0x24, 0x68, // mov rax, [rsp+0x68]
         0x48, 0x89, 0x44, 0x24, 0x28, // mov [rsp+0x28], rax
         0x8B, 0x44, 0x24, 0x70, // mov eax, [rsp+0x70]
         0x89, 0x44, 0x24, 0x30, // mov [rsp+0x30], eax
         0xE8, 0x7B, 0x00, 0x00, 0x00, // call 0x1100
         0x48, 0x89, 0xC8, // mov rax, rcx (overwrites renderer return!)
         0x48, 0x83, 0xC4, 0x38, // add rsp, 0x38
         0xC3, // ret
      ];
      code[0x60..0x60 + bad.len()].copy_from_slice(bad);
      code[0x100] = 0xC3;

      let funcs = [
         (base + 0x1000, base + 0x1000 + good.len()),
         (base + 0x1060, base + 0x1060 + bad.len()),
         (base + 0x1100, base + 0x1101),
      ];
      let mut pdata_buf = Vec::new();
      let img = pe64_image(base, &code, &funcs, &mut pdata_buf);
      let ix = Index::new(&img, win64);

      let good_fn = ix.func(base + 0x1000).unwrap();
      assert_eq!(
         forwarded_thunk_target(&ix, &good_fn, &good_fn.steps(), arg_mask),
         Some(base + 0x1100)
      );

      let bad_fn = ix.func(base + 0x1060).unwrap();
      assert_eq!(forwarded_thunk_target(&ix, &bad_fn, &bad_fn.steps(), arg_mask), None);
   }

   #[test]
   fn style_setter_requires_full_width_node_return() {
      let win64 = Isa::X86_64 { win64: true };
      let base = 0x1_0000;
      let mut code = vec![0xCCu8; 0x60];

      // 0x1000: 32-bit `mov eax, ecx; ret` truncates upper 32 bits -> rejected.
      let narrow: &[u8] = &[0x89, 0xC8, 0xC3];
      code[..narrow.len()].copy_from_slice(narrow);

      // 0x1020: 64-bit `mov rax, rcx; ret` preserves full pointer -> accepted.
      let wide: &[u8] = &[0x48, 0x89, 0xC8, 0xC3];
      code[0x20..0x20 + wide.len()].copy_from_slice(wide);

      let funcs = [
         (base + 0x1000, base + 0x1000 + narrow.len()),
         (base + 0x1020, base + 0x1020 + wide.len()),
      ];
      let mut pdata_buf = Vec::new();
      let img = pe64_image(base, &code, &funcs, &mut pdata_buf);
      let ix = Index::new(&img, win64);

      assert!(style_setter_writes(&ix, base + 0x1000, 0x60, None).is_none());
      assert!(style_setter_writes(&ix, base + 0x1020, 0x60, None).is_some());
   }

   #[test]
   fn written_vector_mask_and_text_size_window_reject_aliases_and_bypasses() {
      let mut factory = iced_x86::InstructionInfoFactory::new();
      // `vmovaps ymm0, ymm2` writes vector register 0 and must invalidate `xmm0`.
      let vmovaps: &[u8] = &[0xC5, 0xFC, 0x28, 0xC2];
      let insn = iced_x86::Decoder::with_ip(64, vmovaps, 0x1000, iced_x86::DecoderOptions::NONE)
         .decode();
      assert_eq!(written_vector_mask(&mut factory, &insn), 1 << 0);

      // Branch placed before `scale` jumping into `(scale_at + 1)..=text_at`
      // must be rejected by `validates_text_size_call`.
      let win64 = Isa::X86_64 { win64: true };
      let base = 0x1_0000;
      let mut code = vec![0xCCu8; 0x120];
      let container: &[u8] = &[
         0xE8, 0x7B, 0x00, 0x00, 0x00, // 0x1000: call node_new (0x1080)
         0x48, 0x89, 0xC3, // 0x1005: mov rbx, rax
         0x74, 0x05, // 0x1008: je 0x100F (bypasses scale!)
         0xE8, 0x71, 0x00, 0x00, 0x00, // 0x100A: call scale (0x1080)
         0x0F, 0x28, 0xC8, // 0x100F: movaps xmm1, xmm0
         0x48, 0x89, 0xD9, // 0x1012: mov rcx, rbx
         0xE8, 0x66, 0x00, 0x00, 0x00, // 0x1015: call text_size (0x1080)
         0x48, 0x89, 0xC1, // 0x101A: mov rcx, rax
         0xE8, 0x5E, 0x00, 0x00, 0x00, // 0x101D: call line_height (0x1080)
         0xC3, // 0x1022: ret
      ];
      code[..container.len()].copy_from_slice(container);
      code[0x80] = 0xC3;
      let funcs = [
         (base + 0x1000, base + 0x1000 + container.len()),
         (base + 0x1080, base + 0x1081),
      ];
      let mut pdata_buf = Vec::new();
      let img = pe64_image(base, &code, &funcs, &mut pdata_buf);
      let ix = Index::new(&img, win64);
      let func = ix.func(base + 0x1000).unwrap();
      let steps = func.steps();
      // steps: 0=call node_new, 1=mov rbx, 2=je, 3=call scale, 4=movaps, 5=mov rcx, 6=call text_size, 7=mov rcx, 8=call lh
      assert!(!validates_text_size_call(&ix, &steps, 0, 3, 6, 8, None));

      // Accepted control: replacing `je +5` with a 2-byte NOP (`66 90`) keeps
      // step indices identical and proves `validates_text_size_call` accepts.
      code[0x08] = 0x66;
      code[0x09] = 0x90;
      let mut pdata_ok = Vec::new();
      let img_ok = pe64_image(base, &code, &funcs, &mut pdata_ok);
      let ix_ok = Index::new(&img_ok, win64);
      let func_ok = ix_ok.func(base + 0x1000).unwrap();
      let steps_ok = func_ok.steps();
      assert!(validates_text_size_call(&ix_ok, &steps_ok, 0, 3, 6, 8, None));
   }

   #[test]
   #[expect(
      clippy::too_many_lines,
      reason = "end-to-end CFG MUST-dataflow fixture covering all five message locator guards"
   )]
   fn message_cfg_must_dataflow_rejects_bypasses_unresolved_writes_and_high_byte_ones() {
      let win64 = Isa::X86_64 { win64: true };
      let base = 0x1_0000;
      let mut code = vec![0xCCu8; 0x300];

      // 0x1000: MarkdownStyle layout with branch skipping 16.0/22.0 stores -> rejected.
      let md_skip: &[u8] = &[
         0x48, 0x83, 0xEC, 0x40, // 0x1000: sub rsp, 0x40
         0x0F, 0x11, 0x44, 0x24, 0x20, // 0x1004: movups [rsp+0x20], xmm0 (16B HSLA)
         0x74, 0x10, // 0x1009: je 0x101B (skip 16.0 and 22.0 stores)
         0xC7, 0x44, 0x24, 0x30, 0x00, 0x00, 0x80, 0x41, // 0x100B: mov dword [rsp+0x30], 16.0f
         0xC7, 0x44, 0x24, 0x34, 0x00, 0x00, 0xB0, 0x41, // 0x1013: mov dword [rsp+0x34], 22.0f
         0xC3, // 0x101B: site
      ];
      // 0x1040: Straight-line MarkdownStyle layout -> accepted.
      let mut md_ok = md_skip.to_vec();
      md_ok[9] = 0x66;
      md_ok[10] = 0x90;

      // 0x1080: style_mut stub (ret).
      let stub: &[u8] = &[0xC3];

      // 0x10A0: Setter saving Node at [rsp+0x20], calling style_mut (0x1080),
      // then overwriting [rsp+0x20] via indexed `lea rdx, [rsp + r8 + 0x20]; mov [rdx], r9` -> rejected.
      let alias_overwrite: &[u8] = &[
         0x48, 0x83, 0xEC, 0x28, // 0x10A0: sub rsp, 0x28
         0x48, 0x89, 0x4C, 0x24, 0x20, // 0x10A4: mov [rsp+0x20], rcx
         0x48, 0x8D, 0x4C, 0x24, 0x20, // 0x10A9: lea rcx, [rsp+0x20]
         0xE8, 0xCD, 0xFF, 0xFF, 0xFF, // 0x10AE: call 0x1080 (0x1080 - 0x10B3 = -0x33)
         0x4A, 0x8D, 0x54, 0x04, 0x20, // 0x10B3: lea rdx, [rsp+r8+0x20]
         0x4C, 0x89, 0x0A, // 0x10B8: mov [rdx], r9
         0x48, 0x8B, 0x44, 0x24, 0x20, // 0x10BB: mov rax, [rsp+0x20]
         0x48, 0x83, 0xC4, 0x28, // 0x10C0: add rsp, 0x28
         0xC3, // 0x10C4: ret
      ];
      // 0x10E0: Setter saving Node at [rsp+0x20], calling style_mut (0x1080),
      // writing through returned `rax` (disjoint) -> accepted.
      let disjoint_style_write: &[u8] = &[
         0x48, 0x83, 0xEC, 0x28, // 0x10E0: sub rsp, 0x28
         0x48, 0x89, 0x4C, 0x24, 0x20, // 0x10E4: mov [rsp+0x20], rcx
         0x48, 0x8D, 0x4C, 0x24, 0x20, // 0x10E9: lea rcx, [rsp+0x20]
         0xE8, 0x8D, 0xFF, 0xFF, 0xFF, // 0x10EE: call 0x1080 (0x1080 - 0x10F3 = -0x73)
         0xC7, 0x40, 0x20, 0x01, 0x00, 0x00, 0x00, // 0x10F3: mov dword [rax+0x20], 1
         0x48, 0x8B, 0x44, 0x24, 0x20, // 0x10FA: mov rax, [rsp+0x20]
         0x48, 0x83, 0xC4, 0x28, // 0x10FF: add rsp, 0x28
         0xC3, // 0x1103: ret
      ];

      // 0x1120: Direct setter branching over `mov rax, rcx` to common `ret` -> rejected.
      let skip_ret_copy: &[u8] = &[
         0xC7, 0x41, 0x20, 0x01, 0x00, 0x00, 0x00, // 0x1120: mov dword [rcx+0x20], 1
         0x74, 0x03, // 0x1127: je 0x112C
         0x48, 0x89, 0xC8, // 0x1129: mov rax, rcx
         0xC3, // 0x112C: ret
      ];

      // 0x1140: Direct setter using `xor eax, eax; mov ah, 1; mov [rcx+0x20], eax` -> rejected.
      let high_byte_one: &[u8] = &[
         0x31, 0xC0, // xor eax, eax
         0xB4, 0x01, // mov ah, 1
         0x89, 0x41, 0x20, // mov [rcx+0x20], eax
         0x48, 0x89, 0xC8, // mov rax, rcx
         0xC3, // ret
      ];
      // 0x1160: Direct setter using `mov eax, 1; mov [rcx+0x20], eax` -> accepted.
      let full_one: &[u8] = &[
         0xB8, 0x01, 0x00, 0x00, 0x00, // mov eax, 1
         0x89, 0x41, 0x20, // mov [rcx+0x20], eax
         0x48, 0x89, 0xC8, // mov rax, rcx
         0xC3, // ret
      ];

      // 0x1180: Text-size setter skipping `movaps xmm2, xmm1` on one branch -> rejected.
      let skip_float_copy: &[u8] = &[
         0x0F, 0x57, 0xD2, // 0x1180: xorps xmm2, xmm2
         0x74, 0x03, // 0x1183: je 0x1188
         0x0F, 0x28, 0xD1, // 0x1185: movaps xmm2, xmm1
         0xF3, 0x0F, 0x11, 0x51, 0x20, // 0x1188: movss [rcx+0x20], xmm2
         0x48, 0x89, 0xC8, // 0x118D: mov rax, rcx
         0xC3, // 0x1190: ret
      ];
      // 0x11A0: Unconditional `movaps xmm2, xmm1; movss [rcx+0x20], xmm2` -> accepted.
      let mut ok_float_copy = skip_float_copy.to_vec();
      ok_float_copy[3] = 0x66;
      ok_float_copy[4] = 0x90;

      code[0x00..md_skip.len()].copy_from_slice(md_skip);
      code[0x40..0x40 + md_ok.len()].copy_from_slice(&md_ok);
      code[0x80..0x80 + stub.len()].copy_from_slice(stub);
      code[0xA0..0xA0 + alias_overwrite.len()].copy_from_slice(alias_overwrite);
      code[0xE0..0xE0 + disjoint_style_write.len()].copy_from_slice(disjoint_style_write);
      code[0x120..0x120 + skip_ret_copy.len()].copy_from_slice(skip_ret_copy);
      code[0x140..0x140 + high_byte_one.len()].copy_from_slice(high_byte_one);
      code[0x160..0x160 + full_one.len()].copy_from_slice(full_one);
      code[0x180..0x180 + skip_float_copy.len()].copy_from_slice(skip_float_copy);
      code[0x1A0..0x1A0 + ok_float_copy.len()].copy_from_slice(&ok_float_copy);

      let funcs = [
         (base + 0x1000, base + 0x1000 + md_skip.len()),
         (base + 0x1040, base + 0x1040 + md_ok.len()),
         (base + 0x1080, base + 0x1080 + stub.len()),
         (base + 0x10A0, base + 0x10A0 + alias_overwrite.len()),
         (base + 0x10E0, base + 0x10E0 + disjoint_style_write.len()),
         (base + 0x1120, base + 0x1120 + skip_ret_copy.len()),
         (base + 0x1140, base + 0x1140 + high_byte_one.len()),
         (base + 0x1160, base + 0x1160 + full_one.len()),
         (base + 0x1180, base + 0x1180 + skip_float_copy.len()),
         (base + 0x11A0, base + 0x11A0 + ok_float_copy.len()),
      ];
      let mut pdata_buf = Vec::new();
      let img = pe64_image(base, &code, &funcs, &mut pdata_buf);
      let ix = Index::new(&img, win64);

      let f_skip = ix.func(base + 0x1000).unwrap();
      let s_skip = f_skip.steps();
      let r_skip = style_cfg_regs(&ix, &s_skip).unwrap();
      assert!(!validates_markdown_style_layout(
         &ix,
         &s_skip,
         &r_skip,
         s_skip.len() - 1,
         -0x20,
         None,
      ));

      let f_ok = ix.func(base + 0x1040).unwrap();
      let s_ok = f_ok.steps();
      let r_ok = style_cfg_regs(&ix, &s_ok).unwrap();
      assert!(validates_markdown_style_layout(
         &ix,
         &s_ok,
         &r_ok,
         s_ok.len() - 1,
         -0x20,
         None,
      ));

      let style_mut = Some(base + 0x1080);
      assert!(style_setter_writes(&ix, base + 0x10A0, 0x60, style_mut).is_none());
      assert_eq!(const_one_store(&ix, base + 0x10E0, 4, style_mut), Some(0x20));
      assert!(style_setter_writes(&ix, base + 0x1120, 0x60, None).is_none());
      assert_eq!(const_one_store(&ix, base + 0x1140, 4, None), None);
      assert_eq!(const_one_store(&ix, base + 0x1160, 4, None), Some(0x20));
      assert!(!is_text_size_setter(&ix, base + 0x1180, None));
      assert!(is_text_size_setter(&ix, base + 0x11A0, None));
   }

   #[test]
   #[expect(
      clippy::too_many_lines,
      reason = "tests indexed style overwrite, Win64 stack args, early-ret bypass, float offset mismatch, and indexed HSLA"
   )]
   fn message_locators_reject_indexed_overwrite_skipped_stack_arg_bypass_ret_diff_off_and_indexed_hsla() {
      let win64 = Isa::X86_64 { win64: true };
      let base = 0x1_0000usize;
      let mut code = vec![0xCCu8; 0x240];

      // 0x1000: Initializes HSLA + 16.0 + 22.0, then overwrites font via indexed store `[rsp+r8+0x10]`.
      let md_indexed_ow: &[u8] = &[
         0x0F, 0x11, 0x04, 0x24, // movups [rsp], xmm0
         0xC7, 0x44, 0x24, 0x10, 0x00, 0x00, 0x80, 0x41, // mov dword ptr [rsp+0x10], 16.0
         0xC7, 0x44, 0x24, 0x14, 0x00, 0x00, 0xB0, 0x41, // mov dword ptr [rsp+0x14], 22.0
         0x42, 0xC7, 0x44, 0x04, 0x10, 0x00, 0x00, 0xB0, 0x41, // mov dword ptr [rsp+r8+0x10], 22.0
         0xE8, 0x00, 0x00, 0x00, 0x00, // call
         0xC3, // ret
      ];

      // 0x1040: Branch skips Win64 stack arg `[rsp+0x20]` before call.
      let md_win64_skip: &[u8] = &[
         0x0F, 0x11, 0x04, 0x24, // movups [rsp], xmm0
         0xC7, 0x44, 0x24, 0x10, 0x00, 0x00, 0x80, 0x41, // mov dword ptr [rsp+0x10], 16.0
         0xC7, 0x44, 0x24, 0x14, 0x00, 0x00, 0xB0, 0x41, // mov dword ptr [rsp+0x14], 22.0
         0x85, 0xC9, // test ecx, ecx
         0x74, 0x05, // je +5 (skips [rsp+0x20] store!)
         0x48, 0x89, 0x4C, 0x24, 0x20, // mov [rsp+0x20], rcx
         0x48, 0x89, 0x54, 0x24, 0x28, // mov [rsp+0x28], rdx
         0xC7, 0x44, 0x24, 0x30, 0x00, 0x00, 0x00, 0x00, // mov dword ptr [rsp+0x30], 0
         0xE8, 0x00, 0x00, 0x00, 0x00, // call
         0xC3, // ret
      ];
      // 0x1080: Straight-line version writing all 3 Win64 stack args unconditionally.
      let mut md_win64_ok = md_win64_skip.to_vec();
      md_win64_ok[0x16] = 0x66;
      md_win64_ok[0x17] = 0x90;

      // 0x10C0: Setter with early branch bypassing `style_mut` (0x1140) and returning 0.
      // Sets `lea rcx, [rsp+0x20]` so it passes the call-arg check and reaches `returns_saved_node`.
      let bypass_style_mut: &[u8] = &[
         0x48, 0x83, 0xEC, 0x28, // 0x00: sub rsp, 0x28
         0x85, 0xD2, // 0x04: test edx, edx
         0x74, 0x19, // 0x06: je +0x19 -> 0x21 (xor eax, eax; add rsp, 0x28; ret)
         0x48, 0x89, 0x4C, 0x24, 0x20, // 0x08: mov [rsp+0x20], rcx
         0x48, 0x8D, 0x4C, 0x24, 0x20, // 0x0D: lea rcx, [rsp+0x20]
         0xE8, 0x69, 0x00, 0x00, 0x00, // 0x12: call 0x1140 (style_mut, next=0x10D7)
         0x48, 0x8B, 0x44, 0x24, 0x20, // 0x17: mov rax, [rsp+0x20]
         0x48, 0x83, 0xC4, 0x28, // 0x1C: add rsp, 0x28
         0xC3, // 0x20: ret
         0x31, 0xC0, // 0x21: xor eax, eax
         0x48, 0x83, 0xC4, 0x28, // 0x23: add rsp, 0x28
         0xC3, // 0x27: ret
      ];
      // 0x11C0: Identical fixture with the bypass branch NOPped -> must pass `style_setter_writes`.
      let mut no_bypass_style_mut = bypass_style_mut.to_vec();
      no_bypass_style_mut[0x06] = 0x66;
      no_bypass_style_mut[0x07] = 0x90;
      no_bypass_style_mut[0x13..0x17]
         .copy_from_slice(&(0x1140i32 - 0x11D7).to_le_bytes());

      // 0x1100: Float setter writing `xmm1` to `+0x20` on one path and `+0x24` on the other.
      let diff_float_off: &[u8] = &[
         0x85, 0xD2, // test edx, edx
         0x74, 0x09, // je +9
         0xF3, 0x0F, 0x11, 0x49, 0x20, // movss [rcx+0x20], xmm1
         0x48, 0x89, 0xC8, // mov rax, rcx
         0xC3, // ret
         0xF3, 0x0F, 0x11, 0x49, 0x24, // movss [rcx+0x24], xmm1
         0x48, 0x89, 0xC8, // mov rax, rcx
         0xC3, // ret
      ];
      // 0x1140: `style_mut` stub.
      let stub: &[u8] = &[0x48, 0x89, 0xC8, 0xC3];
      // 0x1160: Reads 16-byte HSLA then performs an indexed write `[rdx+r8]`.
      let hsla_indexed: &[u8] = &[
         0x0F, 0x10, 0x02, // movups xmm0, [rdx]
         0x42, 0x89, 0x04, 0x02, // mov [rdx+r8], eax
         0xC3, // ret
      ];
      // 0x1180: Pure 16-byte direct HSLA read.
      let hsla_ok: &[u8] = &[0x0F, 0x10, 0x02, 0xC3];

      code[0x00..md_indexed_ow.len()].copy_from_slice(md_indexed_ow);
      code[0x40..0x40 + md_win64_skip.len()].copy_from_slice(md_win64_skip);
      code[0x80..0x80 + md_win64_ok.len()].copy_from_slice(&md_win64_ok);
      code[0xC0..0xC0 + bypass_style_mut.len()].copy_from_slice(bypass_style_mut);
      code[0x100..0x100 + diff_float_off.len()].copy_from_slice(diff_float_off);
      code[0x140..0x140 + stub.len()].copy_from_slice(stub);
      code[0x160..0x160 + hsla_indexed.len()].copy_from_slice(hsla_indexed);
      code[0x180..0x180 + hsla_ok.len()].copy_from_slice(hsla_ok);
      code[0x1C0..0x1C0 + no_bypass_style_mut.len()].copy_from_slice(&no_bypass_style_mut);

      let funcs = [
         (base + 0x1000, base + 0x1000 + md_indexed_ow.len()),
         (base + 0x1040, base + 0x1040 + md_win64_skip.len()),
         (base + 0x1080, base + 0x1080 + md_win64_ok.len()),
         (base + 0x10C0, base + 0x10C0 + bypass_style_mut.len()),
         (base + 0x1100, base + 0x1100 + diff_float_off.len()),
         (base + 0x1140, base + 0x1140 + stub.len()),
         (base + 0x1160, base + 0x1160 + hsla_indexed.len()),
         (base + 0x1180, base + 0x1180 + hsla_ok.len()),
         (base + 0x11C0, base + 0x11C0 + no_bypass_style_mut.len()),
      ];
      let mut pdata_buf = Vec::new();
      let img = pe64_image(base, &code, &funcs, &mut pdata_buf);
      let ix = Index::new(&img, win64);

      let f_idx = ix.func(base + 0x1000).unwrap();
      let s_idx = f_idx.steps();
      let r_idx = style_cfg_regs(&ix, &s_idx).unwrap();
      assert!(!validates_markdown_style_layout(
         &ix,
         &s_idx,
         &r_idx,
         s_idx.len() - 2,
         0,
         None,
      ));

      let f_ws = ix.func(base + 0x1040).unwrap();
      let s_ws = f_ws.steps();
      let r_ws = style_cfg_regs(&ix, &s_ws).unwrap();
      assert!(!validates_markdown_style_layout(
         &ix,
         &s_ws,
         &r_ws,
         s_ws.len() - 2,
         0,
         Some(0),
      ));

      let ok_fn = ix.func(base + 0x1080).unwrap();
      let ok_steps = ok_fn.steps();
      let ok_regs = style_cfg_regs(&ix, &ok_steps).unwrap();
      assert!(validates_markdown_style_layout(
         &ix,
         &ok_steps,
         &ok_regs,
         ok_steps.len() - 2,
         0,
         Some(0),
      ));

      assert!(style_setter_writes(&ix, base + 0x10C0, 0x60, Some(base + 0x1140)).is_none());
      assert!(style_setter_writes(&ix, base + 0x11C0, 0x60, Some(base + 0x1140)).is_some());
      assert!(!is_text_size_setter(&ix, base + 0x1100, None));
      assert!(!reads_hsla_arg(&ix, base + 0x1160, None));
      assert!(reads_hsla_arg(&ix, base + 0x1180, None));
   }

   #[test]
   #[expect(
      clippy::too_many_lines,
      reason = "regression suite for dead tail jumps, aliasing base stores, backedge style ptrs, and derived HSLA reads"
   )]
   fn message_validators_reject_dead_tail_jumps_aliasing_bases_backedge_ptrs_and_derived_hsla_overreads() {
      let win64 = Isa::X86_64 { win64: true };
      let sysv = Isa::X86_64 { win64: false };
      let base = 0x1_0000;
      let mut code = vec![0xCCu8; 0x300];

      // 0x1000: `ret; jmp 0x1200` (dead tail jump after early return -> must reject).
      let dead_tail: &[u8] = &[0xC3, 0xE9, 0xFA, 0x01, 0x00, 0x00];
      // 0x1020: `jmp 0x1200` (reachable plain tail jump -> must accept).
      let live_tail: &[u8] = &[0xE9, 0xDB, 0x01, 0x00, 0x00];
      // 0x1040: `lea rax, [rsp+r8+0x10]; mov dword ptr [rax], 22.0` -> MemWrite::Base on MayAliasStack.
      let lea_alias_ow: &[u8] = &[
         0x0F, 0x11, 0x04, 0x24, // movups [rsp], xmm0
         0xC7, 0x44, 0x24, 0x10, 0x00, 0x00, 0x80, 0x41, // mov dword ptr [rsp+0x10], 16.0
         0xC7, 0x44, 0x24, 0x14, 0x00, 0x00, 0xB0, 0x41, // mov dword ptr [rsp+0x14], 22.0
         0x4A, 0x8D, 0x44, 0x04, 0x10, // lea rax, [rsp+r8+0x10]
         0xC7, 0x00, 0x00, 0x00, 0xB0, 0x41, // mov dword ptr [rax], 22.0
         0xE8, 0x00, 0x00, 0x00, 0x00, // call
         0xC3, // ret
      ];
      // 0x1080: Disjoint store `mov dword ptr [rcx+0x10], 22.0` leaves stack style intact.
      let disjoint_store_ok: &[u8] = &[
         0x0F, 0x11, 0x04, 0x24, // movups [rsp], xmm0
         0xC7, 0x44, 0x24, 0x10, 0x00, 0x00, 0x80, 0x41, // mov dword ptr [rsp+0x10], 16.0
         0xC7, 0x44, 0x24, 0x14, 0x00, 0x00, 0xB0, 0x41, // mov dword ptr [rsp+0x14], 22.0
         0xC7, 0x41, 0x10, 0x00, 0x00, 0xB0, 0x41, // mov dword ptr [rcx+0x10], 22.0
         0xE8, 0x00, 0x00, 0x00, 0x00, // call
         0xC3, // ret
      ];
      // 0x10C0: SysV function whose backedge changes `rcx` (`arg(3)`) to `rdi` before re-entering call.
      let backedge_rcx: &[u8] = &[
         0x48, 0x83, 0xEC, 0x20, // 0x00: sub rsp, 0x20
         0x0F, 0x11, 0x04, 0x24, // 0x04: movups [rsp], xmm0
         0xC7, 0x44, 0x24, 0x10, 0x00, 0x00, 0x80, 0x41, // 0x08: mov dword ptr [rsp+0x10], 16.0
         0xC7, 0x44, 0x24, 0x14, 0x00, 0x00, 0xB0, 0x41, // 0x10: mov dword ptr [rsp+0x14], 22.0
         0x48, 0x89, 0xE1, // 0x18: mov rcx, rsp (style_arg on SysV)
         0x31, 0xFF, // 0x1B: xor edi, edi
         0x31, 0xF6, // 0x1D: xor esi, esi
         0x31, 0xD2, // 0x1F: xor edx, edx
         0x45, 0x31, 0xC0, // 0x21: xor r8d, r8d
         0x45, 0x31, 0xC9, // 0x24: xor r9d, r9d
         0x0F, 0x57, 0xC0, // 0x27: xorps xmm0, xmm0
         // 0x2A: call site!
         0xE8, 0x11, 0x01, 0x00, 0x00, // 0x2A: call 0x1200 (next=0x10EF)
         0x85, 0xC0, // 0x2F: test eax, eax
         0x74, 0x05, // 0x31: je +5 -> 0x38 (exit)
         0x48, 0x89, 0xF9, // 0x33: mov rcx, rdi (different style ptr!)
         0xEB, 0xF2, // 0x36: jmp -14 -> 0x2A (backedge to call!)
         0x48, 0x83, 0xC4, 0x20, // 0x38: add rsp, 0x20
         0xC3, // 0x3C: ret
      ];
      // 0x1110: Same SysV function without the backedge -> must pass `validates_render_markdown_call`.
      let mut backedge_rcx_ok = backedge_rcx.to_vec();
      backedge_rcx_ok[0x31] = 0xEB; // jmp +5 -> exit unconditionally (backedge dead)
      backedge_rcx_ok[0x2B..0x2F].copy_from_slice(&(0x1200i32 - 0x113F).to_le_bytes());

      // 0x1160: Win64 HSLA setter reading 16B at `[rdx]` then 16B at `lea rax, [rdx+8]` -> overread!
      let hsla_derived_overread: &[u8] = &[
         0x0F, 0x10, 0x02, // movups xmm0, [rdx]
         0x48, 0x8D, 0x42, 0x08, // lea rax, [rdx+8]
         0x0F, 0x10, 0x08, // movups xmm1, [rax] (reads 8..24!)
         0xC3, // ret
      ];
      // 0x1180: Win64 HSLA setter reading via unbounded indexed `lea rax, [rdx+r8]`.
      let hsla_derived_indexed: &[u8] = &[
         0x0F, 0x10, 0x02, // movups xmm0, [rdx]
         0x4A, 0x8D, 0x04, 0x02, // lea rax, [rdx+r8]
         0x8B, 0x00, // mov eax, [rax]
         0xC3, // ret
      ];
      // 0x11A0: Win64 HSLA setter reading `0..8` from `[rdx]` and `8..16` via `lea rax, [rdx+8]`.
      let hsla_derived_ok: &[u8] = &[
         0xF2, 0x0F, 0x10, 0x02, // movsd xmm0, [rdx]
         0x48, 0x8D, 0x42, 0x08, // lea rax, [rdx+8]
         0xF2, 0x0F, 0x10, 0x08, // movsd xmm1, [rax]
         0xC3, // ret
      ];
      // 0x1200: stub target.
      code[0x00..dead_tail.len()].copy_from_slice(dead_tail);
      code[0x20..0x20 + live_tail.len()].copy_from_slice(live_tail);
      code[0x40..0x40 + lea_alias_ow.len()].copy_from_slice(lea_alias_ow);
      code[0x80..0x80 + disjoint_store_ok.len()].copy_from_slice(disjoint_store_ok);
      code[0xC0..0xC0 + backedge_rcx.len()].copy_from_slice(backedge_rcx);
      code[0x110..0x110 + backedge_rcx_ok.len()].copy_from_slice(&backedge_rcx_ok);
      code[0x160..0x160 + hsla_derived_overread.len()].copy_from_slice(hsla_derived_overread);
      code[0x180..0x180 + hsla_derived_indexed.len()].copy_from_slice(hsla_derived_indexed);
      code[0x1A0..0x1A0 + hsla_derived_ok.len()].copy_from_slice(hsla_derived_ok);
      code[0x200] = 0xC3;

      let funcs = [
         (base + 0x1000, base + 0x1000 + dead_tail.len()),
         (base + 0x1020, base + 0x1020 + live_tail.len()),
         (base + 0x1040, base + 0x1040 + lea_alias_ow.len()),
         (base + 0x1080, base + 0x1080 + disjoint_store_ok.len()),
         (base + 0x10C0, base + 0x10C0 + backedge_rcx.len()),
         (base + 0x1110, base + 0x1110 + backedge_rcx_ok.len()),
         (base + 0x1160, base + 0x1160 + hsla_derived_overread.len()),
         (base + 0x1180, base + 0x1180 + hsla_derived_indexed.len()),
         (base + 0x11A0, base + 0x11A0 + hsla_derived_ok.len()),
         (base + 0x1200, base + 0x1201),
      ];
      let mut pdata_buf = Vec::new();
      let img = pe64_image(base, &code, &funcs, &mut pdata_buf);
      let ix_win = Index::new(&img, win64);
      let ix_sysv = Index::new(&img, sysv);
      let sysv_args = (0..6)
         .filter_map(|i| sysv.arg(i))
         .fold(0u32, |m, r| m | (1 << r));

      let f_dead = ix_sysv.func(base + 0x1000).unwrap();
      assert_eq!(forwarded_thunk_target(&ix_sysv, &f_dead, &f_dead.steps(), sysv_args), None);
      let f_live = ix_sysv.func(base + 0x1020).unwrap();
      assert_eq!(
         forwarded_thunk_target(&ix_sysv, &f_live, &f_live.steps(), sysv_args),
         Some(base + 0x1200)
      );

      let f_lea = ix_win.func(base + 0x1040).unwrap();
      let s_lea = f_lea.steps();
      let r_lea = style_cfg_regs(&ix_win, &s_lea).unwrap();
      assert!(!validates_markdown_style_layout(&ix_win, &s_lea, &r_lea, s_lea.len() - 2, 0, None));

      let f_disj = ix_win.func(base + 0x1080).unwrap();
      let s_disj = f_disj.steps();
      let r_disj = style_cfg_regs(&ix_win, &s_disj).unwrap();
      assert!(validates_markdown_style_layout(&ix_win, &s_disj, &r_disj, s_disj.len() - 2, 0, None));

      let f_be = ix_sysv.func(base + 0x10C0).unwrap();
      assert!(!validates_render_markdown_call(&ix_sysv, &f_be, base + 0x10EA));
      let f_be_ok = ix_sysv.func(base + 0x1110).unwrap();
      assert!(validates_render_markdown_call(&ix_sysv, &f_be_ok, base + 0x113A));

      assert!(!reads_hsla_arg(&ix_win, base + 0x1160, None));
      assert!(!reads_hsla_arg(&ix_win, base + 0x1180, None));
      assert!(reads_hsla_arg(&ix_win, base + 0x11A0, None));
   }
}
