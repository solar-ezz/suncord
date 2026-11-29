//! [`Gpui`], Discord's GPUI and Mana builders, from the Developer Mode switch
//! row (`set-devmode`) and the `TesterUpdates` sign-in button, which call them
//! in a fixed order on every desktop build.

use std::collections::HashMap;

use crate::{
   Found,
   desktop::Gpui,
   index::{
      Func,
      Index,
      Isa,
      Native,
      Op,
      Reg,
      Step,
   },
};

/// Drop glue and clone thunks run this short. The builders run 88 bytes
/// and more.
const GLUE: usize = 32;

/// How far into a merged literal blob a function's other keys sit.
const BLOB: usize = 0x400;

/// How many functions after `div_child_div` its `SharedString` sibling may sit.
const NEIGHBOURS: usize = 6;

/// The hover refinement box in `Interactivity` and its style initializer.
#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
pub struct HoverStyle {
   pub slot:    usize,
   pub default: usize,
}

/// Finds the native hover refinement for Win64.
///
/// `Interactivity::paint` registers a mouse-move listener if the hover box
/// is present or the base style has a cursor. `Div::style_mut` identifies the
/// base style box, and `Interactivity::default` identifies the style initializer.
pub fn hover_style(
   ix: &Index<'_>,
   gpui: &Gpui,
   layout: &crate::desktop::GpuiLayout,
) -> Found<HoverStyle> {
   if ix.isa != (Isa::X86_64 { win64: true }) {
      return Err("hover style needs Win64 code".to_owned());
   }
   let arg0 = ix.isa.arg(0).ok_or("no first argument register")?;
   let div = isize::try_from(layout.div.interactivity).map_err(|err| err.to_string())?;
   let cursor = isize::try_from(layout.style.mouse_cursor).map_err(|err| err.to_string())?;
   let base = ix
      .func(gpui.div_style_mut)?
      .steps()
      .windows(2)
      .find_map(|pair| match (pair[0].op, pair[1].op) {
         (
            Op::Load { reg, base, offset, size: 8 },
            Op::Load { reg: 0, base: inter, offset: field, size: 8 },
         ) if base == arg0 && offset == div && reg == inter => Some(field),
         _ => None,
      })
      .ok_or("Div::style_mut no longer reads the base style box")?;
   let mut slots: Vec<_> = ix
      .source("div.rs")
      .iter()
      .flat_map(|func| {
         func.steps()
            .windows(6)
            .filter_map(|steps| hover_cursor_test(ix, steps, base, cursor))
            .collect::<Vec<_>>()
      })
      .filter(|&slot| slot.is_multiple_of(8) && slot + 8 <= layout.div.interactivity_size)
      .collect();
   slots.sort_unstable();
   slots.dedup();
   let [slot] = slots.as_slice() else {
      return Err(format!("hover style boxes: {slots:x?}"));
   };
   let init = boxed_init(ix, gpui.div_new, layout.div.interactivity_size)?;
   let default = boxed_init(ix, init, layout.style.bytes)?;
   Ok(HoverStyle { slot: *slot, default })
}

fn hover_cursor_test(ix: &Index<'_>, steps: &[Step], style: isize, cursor: isize) -> Option<usize> {
   use iced_x86::{Decoder, DecoderOptions, Mnemonic};

   let [hover, test, present, base, absent_cursor, absent] = steps else {
      return None;
   };
   let Op::Load { reg: hover_reg, base: inter, offset: slot, size: 8 } = hover.op else {
      return None;
   };
   let Op::Load { reg, base: owner, offset, size: 8 } = base.op else {
      return None;
   };
   if offset != style || owner != inter || slot == style
      || !matches!(test.native, Native::X86(Mnemonic::Test))
      || !matches!(present.native, Native::X86(Mnemonic::Jne))
      || present.op != Op::Branch(absent.at + usize::from(absent.len))
      || absent_cursor.op != (Op::CmpMem { base: reg, offset: cursor, size: 1, value: 0xff })
      || !matches!(absent.native, Native::X86(Mnemonic::Je))
   {
      return None;
   }
   let code = ix.image.read(test.at, usize::from(test.len))?;
   let test = Decoder::new(64, code, DecoderOptions::NONE).decode();
   let reg = test.op0_register();
   (reg.is_gpr64() && reg.number() == usize::from(hover_reg) && test.op1_register() == reg)
      .then(|| usize::try_from(slot).ok())?
}

/// A boxed default is allocated with `(bytes, 8)`, initialized in a stack
/// slot and copied out with `memcpy` of the same size from that slot.
fn boxed_init(ix: &Index<'_>, ctor: usize, bytes: usize) -> Found<usize> {
   let [size, align, copy_len] = [0, 1, 2].map(|arg| ix.isa.arg(arg));
   let args = |reg: Option<Reg>, value| Op::Imm { reg: reg.unwrap_or(u8::MAX), value };
   let steps = ix.func(ctor)?.steps();
   let found: Vec<_> = steps
      .windows(3)
      .enumerate()
      .filter_map(|(at, alloc)| {
         if alloc[0].op != args(size, bytes as u64)
            || alloc[1].op != args(align, 8)
            || !matches!(alloc[2].op, Op::Call(_))
         {
            return None;
         }
         let next = &steps[at + 3..steps.len().min(at + 17)];
         let init = next.iter().position(|step| matches!(step.op, Op::Call(_)))?;
         let Op::Call(default) = next[init].op else {
            return None;
         };
         let Op::Offset { reg, base, offset } = next.get(init.checked_sub(1)?)?.op else {
            return None;
         };
         if Some(reg) != size {
            return None;
         }
         let source = Op::Offset { reg: align?, base, offset };
         let copy = next[init + 1..].iter().position(|step| matches!(step.op, Op::Call(_)))?;
         let setup = &next[init + 1..init + 1 + copy];
         (setup.iter().any(|step| step.op == source)
            && setup.iter().any(|step| step.op == args(copy_len, bytes as u64)))
         .then_some(default)
      })
      .collect();
   crate::one("boxed default initializer", &found)
}

/// The function loading `needle`'s literal, the load's site, and the literal.
fn anchored<'ix>(ix: &'ix Index<'ix>, needle: &[u8]) -> Found<(Func<'ix>, usize, usize)> {
   let what = String::from_utf8_lossy(needle);
   let func = ix.literal(needle).one(&what)?;
   let hit = crate::one(&what, &ix.text(needle))?;
   let site = ix
      .loads_of(hit..hit + 1)
      .into_iter()
      .map(|(site, _)| site)
      .find(|site| (func.start..func.end).contains(site))
      .ok_or_else(|| format!("{what} load not found"))?;
   Ok((func, site, hit))
}

/// The builders, read off the order of calls.
///
/// - `div_new` is `#[track_caller]`, so its call before the row's literal loads
///   a `Location`, and `flex` and `flex_col` follow it.
/// - Past `Switch::new`, the i18n lookups pass keys from the page's literal
///   blob and glue is short. The four calls left are the setters.
/// - `ActionRow` opens with `div_new` and `flex`. Its two blocks each end in
///   `div_child_div`, the first with the text column three calls before.
/// - `div_style_mut` is the first call most style setters make.
/// - `<SharedString as IntoElement>::into_any_element`, a callee of a neighbour
///   of `div_child_div`, drops its string by comparing the tag with 0xff
///   (`None`) and then 0x19 (`Arc`).
#[expect(clippy::too_many_lines, reason = "one block per builder")]
pub fn gpui(ix: &Index<'_>) -> Found<Gpui> {
   let (page, anchor, hit) = anchored(ix, b"set-devmodeDeveloper Mode")?;
   let steps = page.steps();
   let calls = page.calls_at();
   let gap_loads = |at: usize| {
      let previous = calls
         .iter()
         .map(|&(site, _)| site)
         .take_while(|&site| site < at)
         .last()
         .unwrap_or(page.start);
      steps
         .iter()
         .filter(move |step| (previous..at).contains(&step.at))
         .filter_map(|step| pick_addr(step.op))
   };
   let split = calls.partition_point(|&(site, _)| site < anchor);
   let (before, after) = calls.split_at(split);

   let (new_at, caller_loc) = before
      .iter()
      .enumerate()
      .rev()
      .find_map(|(at, &(site, _))| {
         gap_loads(site)
            .find(|&target| ix.location_at(target).is_some())
            .map(|loc| (at, loc))
      })
      .ok_or("div_new Location not found")?;
   let [(_, div_new), (_, div_flex), (_, div_flex_col), ..] = before[new_at..] else {
      return Err("Developer Mode row has no flex column before it".to_owned());
   };

   let &[(_, switch_new), ref rest @ ..] = after else {
      return Err("Developer Mode row makes no calls".to_owned());
   };
   let setters = rest
      .iter()
      .filter(|&&(site, callee)| {
         ix.function(callee).is_some_and(|func| func.size() > GLUE)
            && !gap_loads(site).any(|target| (hit..hit + BLOB).contains(&target))
      })
      .map(|&(_, callee)| callee)
      .collect::<Vec<usize>>();
   let [
      switch_label,
      switch_desc,
      switch_on_change,
      switch_into_div,
      ..,
   ] = setters[..]
   else {
      return Err(format!("{} Developer Mode row setters", setters.len()));
   };
   let alloc_or_oom = *ix
      .func(switch_on_change)?
      .calls()
      .first()
      .ok_or("alloc_or_oom not found in Switch::on_change")?;

   let (tester, anchor, _) = anchored(ix, b"tester-updates-sign-in")?;
   let after_btn = tester
      .calls_at()
      .into_iter()
      .filter(|&(site, _)| site > anchor)
      .map(|(_, callee)| callee)
      .collect::<Vec<usize>>();
   let button_new = *after_btn.first().ok_or("Button::new not found")?;
   let opens_row = |callee: usize| {
      ix.func(callee).is_ok_and(|func| {
         let inner = func.calls();
         inner.first() == Some(&div_new) && inner.iter().take(4).any(|&call| call == div_flex)
      })
   };
   let row_at = after_btn
      .iter()
      .skip(1)
      .position(|&callee| opens_row(callee))
      .ok_or("ActionRow no longer calls div_new and flex first")?
      + 1;
   let action_row = after_btn[row_at];
   let button_on_click = *after_btn[..row_at]
      .iter()
      .rfind(|&&callee| ix.function(callee).is_some_and(|func| func.size() > GLUE))
      .ok_or("Button::on_click not found before ActionRow")?;
   let div_into_any = *after_btn
      .get(row_at + 1)
      .ok_or("Div::into_any_element not found after ActionRow")?;

   let row = ix.func(action_row)?.calls();
   let second = row[1..]
      .iter()
      .position(|&callee| callee == div_new)
      .ok_or("ActionRow builds one Div")?
      + 1;
   if second < 4 {
      return Err("ActionRow's text column moved".to_owned());
   }
   let div_child_div = row[second - 1];
   let text_block = row[second - 4];
   let last_child = row
      .iter()
      .rposition(|&callee| callee == div_child_div)
      .filter(|&at| at > second + 1)
      .ok_or("ActionRow no longer adds its children with div_child_div")?;
   let div_child_button = row[last_child - 1];

   let mut firsts = HashMap::<usize, usize>::new();
   for &callee in row[..second].iter().filter(|&&callee| callee != div_new) {
      if let Some(&first) = ix.func(callee)?.calls().first() {
         *firsts.entry(first).or_default() += 1;
      }
   }
   let mut ranked = firsts
      .into_iter()
      .map(|(first, count)| (count, first))
      .collect::<Vec<(usize, usize)>>();
   ranked.sort_unstable_by(|a, b| b.cmp(a));
   let div_style_mut = match ranked[..] {
      [(top, first), (next, _), ..] if top >= 2 && top > next => first,
      [(top, first)] if top >= 2 => first,
      _ => return Err(format!("div_style_mut has no clear winner in {ranked:x?}")),
   };

   let child = ix.func(div_child_div)?;
   let div_push_any = child.calls().get(1).copied();
   let drops_string = |callee: usize| {
      ix.func(callee).is_ok_and(|func| {
         let steps = func.steps();
         steps.iter().enumerate().any(|(at, step)| {
            matches!(step.op, Op::Cmp { value: 0xFF, .. })
               && steps[at + 1..]
                  .iter()
                  .take(2)
                  .any(|next| matches!(next.op, Op::Cmp { value: 0x19, .. }))
         })
      })
   };
   let str_into_any = std::iter::successors(Some(child), Func::next)
      .take(NEIGHBOURS + 1)
      .find_map(|func| {
         func
            .calls()
            .into_iter()
            .find(|&callee| drops_string(callee))
      });

   Ok(Gpui {
      caller_loc,
      div_new,
      div_flex,
      div_flex_col,
      div_style_mut,
      div_child_div,
      div_child_button,
      div_into_any,
      div_push_any,
      str_into_any,
      text_block,
      switch_new,
      switch_into_div,
      button_new,
      action_row,
      alloc_or_oom,
      switch_label,
      switch_desc,
      switch_on_change,
      button_on_click,
   })
}

const fn pick_addr(op: Op) -> Option<usize> {
   match op {
      Op::Addr { target, .. } => Some(target),
      _ => None,
   }
}
