//! Message headers, where `phoenix.ui.addMessageHeaderDecoration` draws.
//!
//! Headers are Discord's own node trees. Each display mode's row builder loads
//! the `header-app-tag-` element id template and adds the author's name with
//! one `child_node(node, child)` call, passing what a producer only the
//! builders call returned. Decorations are drawn as Discord's node SVG leaves.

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
      flow::{
         self,
         Regs,
         Val,
      },
   },
   one,
};

/// The app tag's element id template, loaded by every header row builder.
const HEADER_APP_TAG: &[u8] = b"\x0fheader-app-tag-\xc0\x00";
/// The most header row builders a build has had.
pub const MAX_HEADER_BUILDERS: usize = 3;
/// A bundled icon drawn as a node SVG leaf.
const NODE_SVG: &[u8] = b"features_ui/partner.svg";
/// How many steps before the template its id argument is stored.
const ID_REACH: usize = 8;
/// How many steps after `svg_new` the leaf is pushed.
const PUSH_REACH: usize = 24;

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct MessageHeader {
   /// The calls adding the name, one per display mode.
   pub sites:      Vec<HeaderSite>,
   /// `child_node(node, child) -> node`, adding a node as a child.
   pub child_node: usize,
   pub svg:        NodeSvg,
}

impl MessageHeader {
   /// The name producer the most display modes share.
   #[must_use]
   pub fn shared_producer(&self) -> Option<usize> {
      let users = |producer: usize| {
         self
            .sites
            .iter()
            .filter(|site| site.producer == producer)
            .count()
      };
      self
         .sites
         .iter()
         .map(|site| site.producer)
         .max_by_key(|&producer| users(producer))
   }
}

/// A `child_node` call adding the name wrapper to a header row.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct HeaderSite {
   pub site:     usize,
   /// The row builder making the call.
   pub builder:  usize,
   /// The function whose result is the name wrapper.
   pub producer: usize,
   /// The message id sits at this offset from the frame at the call: `rbp` on
   /// Win64, the stack pointer elsewhere.
   pub slot:     usize,
}

/// Discord's node SVG leaf, drawn from an asset path.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct NodeSvg {
   /// `svg_new(out, path ptr, path len, size: f32)`.
   pub new:   usize,
   /// `push_svg(node, &leaf) -> node`, moving the leaf into a boxed child.
   pub push:  usize,
   /// The leaf's color tag (`1` when set); the packed color follows it.
   pub color: usize,
   /// The leaf's size, which `push_svg` copies.
   pub size:  usize,
}

/// The register frame slots are addressed from.
const fn frame_reg(isa: Isa) -> Reg {
   match isa {
      Isa::X86_64 { win64: true } => 5,
      _ => isa.sp(),
   }
}

/// Each step of `steps` with the registers before it.
fn regs_at(isa: Isa, steps: &[Step]) -> Vec<Regs> {
   let mut all = Vec::with_capacity(steps.len());
   flow::walk(isa, steps, |_, _, regs| all.push(*regs));
   all
}

/// Whether `value` stores zero.
fn zero(isa: Isa, value: Value) -> bool {
   match value {
      Value::Imm(imm) => imm == 0,
      Value::Reg(reg) => isa.zero() == Some(reg),
   }
}

/// Locates [`MessageHeader`].
pub fn message_header(ix: &Index<'_>) -> Found<MessageHeader> {
   let anchor = one("header-app-tag template", &ix.text(HEADER_APP_TAG))?;
   let builders = ix.flat_loaders(anchor..anchor + 1);
   if !(2..=MAX_HEADER_BUILDERS).contains(&builders.len()) {
      return Err(format!(
         "the app tag template is loaded by {} functions",
         builders.len()
      ));
   }
   let starts = builders.iter().map(|func| func.start).collect::<Vec<_>>();
   let flat = builders
      .iter()
      .map(|func| (func.start, func.flat_steps()))
      .collect::<Vec<_>>();

   let mut child_nodes = flat
      .iter()
      .flat_map(|(_, steps)| steps)
      .filter_map(|step| {
         match step.op {
            Op::Call(callee) => Some(callee),
            _ => None,
         }
      })
      .filter(|&callee| is_child_node(ix, callee))
      .collect::<Vec<_>>();
   child_nodes.sort_unstable();
   child_nodes.dedup();
   let child_node = one("header child_node", &child_nodes)?;

   let sites = flat
      .iter()
      .map(|(builder, steps)| name_site(ix, *builder, steps, &starts, child_node, anchor))
      .collect::<Found<Vec<_>>>()?;
   Ok(MessageHeader {
      sites,
      child_node,
      svg: node_svg(ix, child_node)?,
   })
}

/// Whether `func` wraps its second argument as a node child: a zero tag and
/// the handle 8 bytes after it, both on the stack.
fn is_child_node(ix: &Index<'_>, func: usize) -> bool {
   const HEAD: usize = 8;
   let Some(child) = ix.isa.arg(1) else {
      return false;
   };
   let Ok(func) = ix.func(func) else {
      return false;
   };
   let steps = func.head(HEAD);
   let regs = regs_at(ix.isa, &steps);
   let stack = |at: usize, base: Reg| {
      match regs[at][usize::from(base)] {
         Val::Stack(sp) => Some(sp),
         _ => None,
      }
   };
   let mut tags = Vec::new();
   let mut handles = Vec::new();
   for (at, step) in steps.iter().enumerate() {
      let (value, base, offset, size) = if let Op::Store {
         value,
         base,
         offset,
         size,
      } = step.op
      {
         (value, base, offset, size)
      } else {
         let Some((base, offset, size)) = clears(ix, step) else {
            continue;
         };
         (Value::Imm(0), base, offset, size)
      };
      let Some(sp) = stack(at, base) else {
         continue;
      };
      if size == 4 && zero(ix.isa, value) {
         tags.push(sp + offset);
      } else if size == 8 && value == Value::Reg(child) {
         handles.push(sp + offset);
      }
   }
   tags.iter().any(|tag| handles.contains(&(tag + 8)))
}

/// `(base, offset, size)` of an x86 `and [base + offset], 0`, which clears
/// the field as a store of zero would.
fn clears(ix: &Index<'_>, step: &Step) -> Option<(Reg, isize, u8)> {
   use iced_x86::{
      Decoder,
      DecoderOptions,
      Mnemonic,
      OpKind,
      Register,
   };
   if !matches!(step.native, Native::X86(Mnemonic::And)) {
      return None;
   }
   let code = ix.image.read(step.at, usize::from(step.len))?;
   let insn = Decoder::with_ip(64, code, step.at as u64, DecoderOptions::NONE).decode();
   let base = insn.memory_base().full_register();
   let clears = insn.op0_kind() == OpKind::Memory
      && insn.op1_kind() != OpKind::Register
      && insn.immediate(1) == 0
      && insn.memory_index() == Register::None
      && base.is_gpr64();
   if !clears {
      return None;
   }
   Some((
      Reg::try_from(base.number()).ok()?,
      isize::try_from(insn.memory_displacement64().cast_signed()).ok()?,
      u8::try_from(insn.memory_size().size()).ok()?,
   ))
}

/// The one call in `steps`, `builder`'s, adding what a producer called only by
/// `builders` returned with `child_node`.
fn name_site(
   ix: &Index<'_>,
   builder: usize,
   steps: &[Step],
   builders: &[usize],
   child_node: usize,
   anchor: usize,
) -> Found<HeaderSite> {
   let isa = ix.isa;
   let child = isa.arg(1).ok_or("no argument registers")?;
   let ret = isa.ret();
   // `(at, producer, callers)` when only builders call `producer`.
   let only_builders = |(at, producer): (usize, usize)| {
      let callers = ix.func(producer).ok()?.flat_callers();
      let only = !callers.is_empty()
         && callers
            .iter()
            .all(|caller| builders.contains(&caller.start));
      only.then_some((at, producer, callers.len()))
   };
   let mut names = Vec::new();
   for (at, step) in steps.iter().enumerate() {
      if step.op != Op::Call(child_node) {
         continue;
      }
      let producer = (0..at)
         .rev()
         .filter(|&from| flow::calls(&steps[from]))
         .find_map(|from| {
            let Op::Call(producer) = steps[from].op else {
               return None;
            };
            let mut fed = false;
            flow::follow(isa, &steps[from + 1..=at], ret, |step, holds| {
               if step.at == steps[at].at {
                  fed = holds(child);
               }
            });
            fed.then_some((at, producer))
         });
      if let Some(producer) = producer.and_then(only_builders) {
         names.push(producer);
      }
   }
   // The display modes share the name's producer, Win64's third builder aside.
   let most = names
      .iter()
      .map(|&(_, _, callers)| callers)
      .max()
      .unwrap_or(0);
   names.retain(|&(_, _, callers)| callers == most);
   let (at, producer, _) = one("header name add", &names)?;
   if matches!(isa, Isa::X86_64 { .. }) {
      let hookable = match ix.image.read(steps[at].at, 2) {
         Some([0xE8, _]) => steps[at].len == 5,
         Some([0xFF, 0x15]) => steps[at].len == 6,
         _ => false,
      };
      if !hookable {
         return Err(format!(
            "the header name call at {:#x} cannot be hooked",
            steps[at].at
         ));
      }
   }
   Ok(HeaderSite {
      site: steps[at].at,
      builder,
      producer,
      slot: id_slot(isa, steps, at, anchor)?,
   })
}

/// The message id's offset from the frame at `steps[site]`: the format
/// argument stored just before the app tag template is loaded holds its
/// address.
fn id_slot(isa: Isa, steps: &[Step], site: usize, anchor: usize) -> Found<usize> {
   let regs = regs_at(isa, steps);
   let template = steps
      .iter()
      .position(|step| matches!(step.op, Op::Addr { target, .. } if target == anchor))
      .ok_or("header app tag load not decoded")?;
   let id = (template.saturating_sub(ID_REACH)..template)
      .rev()
      .find_map(|at| {
         let (reg, ..) = steps[at].op.stored_reg()?;
         match regs[at][usize::from(reg)] {
            Val::Stack(id) => Some(id),
            _ => None,
         }
      })
      .ok_or("header message id slot not found")?;
   let Val::Stack(frame) = regs[site][usize::from(frame_reg(isa))] else {
      return Err("the frame is unknown at the header name call".to_owned());
   };
   usize::try_from(id - frame).map_err(|_| format!("header message id below the frame ({id:#x})"))
}

/// Locates [`NodeSvg`]: `svg_new` is called right after the bundled icon's path
/// is loaded, and its callers push the leaf, with its color tag set, through
/// `push_svg`, which adds the boxed leaf as `child_node` adds its child.
fn node_svg(ix: &Index<'_>, child_node: usize) -> Found<NodeSvg> {
   /// How many steps after the path load `svg_new` is called.
   const CALL_REACH: usize = 12;
   let mut news = ix
      .text(NODE_SVG)
      .into_iter()
      .flat_map(|path| ix.loads_of(path..path + 1))
      .filter_map(|(site, _)| {
         let steps = ix.function(site)?.flat_steps();
         let at = steps.iter().position(|step| step.at == site)?;
         steps[at + 1..steps.len().min(at + CALL_REACH)]
            .iter()
            .find_map(|step| {
               match step.op {
                  Op::Call(callee) => Some(callee),
                  _ => None,
               }
            })
      })
      .filter(|&callee| !svg_zeroes(ix, callee).is_empty())
      .collect::<Vec<_>>();
   news.sort_unstable();
   news.dedup();
   let new = one("node svg_new", &news)?;

   let mut pushes = ix
      .call_sites(new)
      .into_iter()
      .filter_map(|site| leaf_push(ix, &ix.function(site)?.flat_steps(), site, new))
      .collect::<Vec<_>>();
   pushes.sort_unstable();
   pushes.dedup();
   // Other elements take a leaf too; `push_svg` is the one the node trees
   // `child_node` builds call most.
   let trees = ix.func(child_node)?.flat_callers();
   let scored = pushes
      .into_iter()
      .filter_map(|(push, color)| {
         let size = leaf_size(ix, push, color).ok()?;
         let shared = ix.func(push).ok()?.flat_callers().and(&trees).len();
         Some((push, color, size, shared))
      })
      .collect::<Vec<_>>();
   let most = scored.iter().map(|&(.., shared)| shared).max().unwrap_or(0);
   let common = scored
      .into_iter()
      .filter(|&(.., shared)| shared == most && shared > 0)
      .map(|(push, color, size, _)| (push, color, size))
      .collect::<Vec<_>>();
   let (push, color, size) = one("node SVG leaf push", &common)?;
   if !svg_zeroes(ix, new).contains(&color) || !(4..size.saturating_sub(4)).contains(&color) {
      return Err(format!("node SVG color at {color:#x}"));
   }
   Ok(NodeSvg {
      new,
      push,
      color,
      size,
   })
}

/// The 4-byte fields `func` zeroes in the leaf it returns, if it builds a leaf
/// as `svg_new` does: the return slot kept, then advanced to the path.
fn svg_zeroes(ix: &Index<'_>, func: usize) -> Vec<usize> {
   const HEAD: usize = 24;
   let out = ix.isa.sret();
   let Ok(func) = ix.func(func) else {
      return Vec::new();
   };
   let steps = func.head(HEAD);
   let Some(kept) = steps.iter().find_map(|step| {
      match step.op {
         Op::Move { dst, src } if src == out => Some(dst),
         _ => None,
      }
   }) else {
      return Vec::new();
   };
   let Some(path) = steps.iter().find_map(|step| {
      match step.op {
         Op::Offset { reg, base, offset } if reg == out && base == out && offset >= 8 => {
            Some(offset)
         },
         _ => None,
      }
   }) else {
      return Vec::new();
   };
   steps
      .iter()
      .filter_map(|step| {
         match step.op {
            Op::Store {
               value,
               base,
               offset,
               size: 4,
            } if base == kept && zero(ix.isa, value) && (4..path).contains(&offset) => {
               usize::try_from(offset).ok()
            },
            _ => None,
         }
      })
      .collect()
}

/// `(push_svg, color)` after the `svg_new` call at `site` in `steps`: where a
/// `1` was stored in the leaf, and the next call taking a stack address
/// second, the leaf or the copy callers move it to.
fn leaf_push(ix: &Index<'_>, steps: &[Step], site: usize, new: usize) -> Option<(usize, usize)> {
   let isa = ix.isa;
   let leaf_arg = isa.arg(1)?;
   let regs = regs_at(isa, steps);
   let at = steps
      .iter()
      .position(|step| step.at == site && step.op == Op::Call(new))?;
   let Val::Stack(leaf) = regs[at][usize::from(isa.sret())] else {
      return None;
   };
   let mut tag = None;
   for (index, step) in steps.iter().enumerate().skip(at + 1).take(PUSH_REACH) {
      let regs = &regs[index];
      let stack = |base: Reg| {
         match regs[usize::from(base)] {
            Val::Stack(sp) => Some(sp),
            _ => None,
         }
      };
      let is_one = |reg: Reg| regs[usize::from(reg)] == Val::Imm(1);
      match step.op {
         Op::Store {
            value,
            base,
            offset,
            size: 4,
         } if matches!(value, Value::Imm(1)) || matches!(value, Value::Reg(reg) if is_one(reg)) => {
            tag = stack(base).map(|sp| sp + offset);
         },
         Op::StorePair {
            values,
            base,
            offset,
            size: 4,
         } => {
            if let Some(slot) = values.iter().position(|&reg| is_one(reg)) {
               tag = stack(base).map(|sp| sp + offset + 4 * slot.cast_signed());
            }
         },
         Op::Call(push) if matches!(regs[usize::from(leaf_arg)], Val::Stack(_)) => {
            return Some((push, usize::try_from(tag? - leaf).ok()?));
         },
         _ => {},
      }
   }
   None
}

/// The leaf's size: `push_svg` boxes it, allocating it with an alignment of 8,
/// itself or in the first function it calls.
fn leaf_size(ix: &Index<'_>, push: usize, color: usize) -> Found<usize> {
   let isa = ix.isa;
   let (Some(first), Some(second)) = (isa.arg(0), isa.arg(1)) else {
      return Err("no argument registers".to_owned());
   };
   let push = ix.func(push)?;
   let boxes = push.call(0).ok().map(|callee| callee.steps());
   [Some(push.steps()), boxes]
      .into_iter()
      .flatten()
      .find_map(|steps| {
         let regs = regs_at(isa, &steps);
         steps.iter().zip(&regs).find_map(|(step, regs)| {
            if !matches!(step.op, Op::Call(_)) {
               return None;
            }
            let ((Val::Imm(8), Val::Imm(size)) | (Val::Imm(size), Val::Imm(8))) =
               (regs[usize::from(first)], regs[usize::from(second)])
            else {
               return None;
            };
            usize::try_from(size)
               .ok()
               .filter(|&size| color + 8 <= size && size <= 0x100)
         })
      })
      .ok_or_else(|| "node SVG leaf size not found".to_owned())
}
