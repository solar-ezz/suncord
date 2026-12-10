//! Discord's native modal overlay and GPUI's next-frame scheduler.

use std::collections::{
   BTreeMap,
   BTreeSet,
   HashMap,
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
      Func,
      Index,
      Isa,
      MemWrite,
      Native,
      Op,
      Reg,
      Step,
      Value,
      flow::{
         self,
         Val,
         walk,
      },
      op,
   },
   layout,
   locate::{
      clear_winner,
      gpui_layout::DivLayout,
      stack_arity,
   },
   one,
};

const BUTTON_TYPE: &[u8] = b"mana_gpui::components::button::Button";

/// What the native modal overlay builds and hooks.
#[derive(serde::Serialize, serde::Deserialize)]
pub struct Modal {
   pub overlay_render:      usize,
   /// How many arguments the overlay render takes, the window and its
   /// context last: five, four from build 2383.
   pub overlay_args:        usize,
   pub vec_push_any:        usize,
   pub modal_new:           usize,
   pub modal_into_any:      usize,
   pub modal_child_div:     usize,
   pub modal_footer_button: usize,
   pub div_id:              usize,
   pub dismiss:             Dismiss,
   pub layout:              ModalLayout,
}

/// `mana_html::hosted::modal::Modal`.
#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
pub struct ModalLayout {
   pub size:     usize,
   /// `Vec<AnyElement>` of body children and of footer buttons.
   pub children: usize,
   pub footer:   usize,
   /// `Option<SharedString>`.
   pub subtitle: usize,
   /// `Option<Rc<dyn Fn(&mut Window, &mut App)>>`.
   pub on_close: usize,
   /// The `ModalSize` byte.
   pub scale:    usize,
}

/// Decoded `gpui::MouseDownEvent::button` byte offset and `Left` / `Right`
/// discriminants.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MouseButtonLayout {
   pub offset: usize,
   pub left:   u8,
   pub right:  u8,
}

/// What the overlay `backdrop` uses to close on a press outside the dialog.
#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
pub struct Dismiss {
   /// `Interactivity` offset of the mouse-down listener `Vec`.
   pub mouse_down_listeners: usize,
   /// `Vec<Box<dyn ..>>::push(vec, data, vtable)`.
   pub listener_push:        usize,
   /// `Hitbox::is_hovered(&Hitbox, &Window) -> bool`.
   pub hitbox_is_hovered:    usize,
   /// `App` offset of `propagate_event`.
   pub propagate_event:      usize,
   /// `MouseDownEvent::button` byte offset and `Left` / `Right` discriminants.
   #[serde(default)]
   pub button:               Option<MouseButtonLayout>,
}

/// Locates [`Modal`].
pub fn modal(ix: &Index<'_>, div_into_any: usize, div: &DivLayout) -> Found<Modal> {
   let modal_new = modal_new(ix)?;
   let (modal_into_any, size) = into_any(ix, super::hosted_type(ix, "modal::Modal"), "Modal")?;
   let (button_into_any, _) = into_any(ix, ix.text(BUTTON_TYPE), "Button")?;
   // Crates that build their own copy of a modal's setters call it once or
   // twice, where dialogs call the shared one hundreds of times.
   let most_called = |what: &str, found: &[(usize, usize, usize)]| {
      let counts = found
         .iter()
         .enumerate()
         .map(|(at, &(func, ..))| (ix.call_sites(func).len(), at));
      clear_winner(what, counts, 4).map(|at| found[at])
   };
   let footers = pushers(ix, button_into_any, size);
   let (modal_footer_button, vec_push_any, footer) = most_called("Modal::footer_button", &footers)?;
   let children = pushers(ix, div_into_any, size)
      .into_iter()
      .filter(|&(func, push, vec)| {
         func != modal_footer_button && push == vec_push_any && vec != footer
      })
      .collect::<Vec<_>>();
   let (modal_child_div, _, children) = most_called("Modal::child<Div>", &children)?;
   let setters = ix
      .func(modal_new)?
      .callers()
      .into_iter()
      .flat_map(|caller| caller.calls())
      .filter(|&setter| setter != modal_new)
      .collect::<BTreeSet<_>>()
      .into_iter()
      .filter_map(|setter| ix.func(setter).ok())
      .filter(|func| func.size() <= 0x180 && copies(ix.isa, &func.flat_steps(), size))
      .collect::<Vec<_>>();
   let (overlay, overlay_args) = overlay_render(ix)?;
   if !OVERLAY_ARGS.contains(&overlay_args) {
      return Err(format!(
         "Workspace::render_overlays takes {overlay_args} arguments"
      ));
   }
   Ok(Modal {
      overlay_render: overlay.start,
      overlay_args,
      vec_push_any,
      modal_new,
      modal_into_any,
      modal_child_div,
      modal_footer_button,
      div_id: div_id(ix)?,
      dismiss: dismiss(ix, div)?,
      layout: ModalLayout {
         size,
         children,
         footer,
         subtitle: subtitle(ix, &setters, size)?,
         on_close: on_close(ix, &setters, size)?,
         scale: scale(ix, modal_new, size)?,
      },
   })
}

/// How [`dismiss`] found `Interactivity::on_mouse_down`.
enum BackdropRoute {
   /// `backdrop_dismiss` matched; carries its resolved button tags, or `None`
   /// when tag decoding failed for a matched backdrop listener.
   Backdrop(Option<BTreeSet<u8>>),
   /// `backdrop_dismiss` failed and `interactivity_dismiss` was used instead.
   Bypassed,
}

/// [`Dismiss`] from the overlay's `backdrop`, or where arm64 outlines that
/// listener past recognizing, from the `on_mouse_down` most often called
/// right after `Div::interactivity`.
pub fn dismiss(ix: &Index<'_>, div: &DivLayout) -> Found<Dismiss> {
   let backdrop =
      |outlined| overlay_draw(ix).and_then(|draw| backdrop_dismiss(ix, &draw, div, outlined));
   let (mut found, route, outlined) = backdrop(false)
      .map(|(found, tags)| (found, BackdropRoute::Backdrop(tags), false))
      .or_else(|err| {
         interactivity_dismiss(ix, div)?
            .map(|found| (found, BackdropRoute::Bypassed, false))
            .ok_or(err)
      })
      // Newer arm64 builds outline the listener's button read into a stub.
      .or_else(|err| {
         backdrop(true)
            .map(|(found, tags)| (found, BackdropRoute::Backdrop(tags), true))
            .map_err(|_| err)
      })?;
   if let Some(button) = found.button
      && button.left == button.right
   {
      let decoded = decode_mouse_buttons(
         ix,
         found.mouse_down_listeners,
         button.offset,
         &route,
         outlined,
      );
      found.button = decoded.or_else(|| {
         if outlined {
            return None;
         }
         // On arm64, either `ManaContextMenuKey` right-click wrappers or
         // the backdrop listener (when `interactivity_dismiss` bypassed
         // `backdrop(false)`) may read the button byte inside an outlined
         // stub. Retry decoding with flattened wrappers.
         let retry_route = match route {
            BackdropRoute::Backdrop(Some(tags)) => BackdropRoute::Backdrop(Some(tags)),
            other @ (BackdropRoute::Backdrop(None) | BackdropRoute::Bypassed) => {
               backdrop(true)
                  .ok()
                  .filter(|(outlined_found, _)| {
                     outlined_found.mouse_down_listeners == found.mouse_down_listeners
                        && outlined_found.listener_push == found.listener_push
                        && outlined_found.hitbox_is_hovered == found.hitbox_is_hovered
                        && outlined_found.propagate_event == found.propagate_event
                        && outlined_found.button.map(|btn| btn.offset) == Some(button.offset)
                  })
                  .map_or(other, |(_, tags)| BackdropRoute::Backdrop(tags))
            },
         };
         decode_mouse_buttons(
            ix,
            found.mouse_down_listeners,
            button.offset,
            &retry_route,
            true,
         )
      });
   }
   Ok(found)
}

/// Votes by listener `Vec` over the `on_mouse_down` called right after each
/// call of the out-of-line `Div::interactivity`, which panics on a cleared
/// arena. `None` where no build of the accessor stands alone.
fn interactivity_dismiss(ix: &Index<'_>, div: &DivLayout) -> Found<Option<Dismiss>> {
   const ARENA_PANIC: &[u8] = b"attempted to dereference an ArenaRef after its Arena was cleared";
   const AFTER: usize = 5;
   let first = ix.isa.arg(0).ok_or("no argument registers")?;
   // PE arm64 keeps a frame record here, restored between the load and `ret`.
   let reads = |steps: &[Step]| {
      matches!(steps[0].op, Op::Load { reg, base, offset, size: 8 }
         if reg == ix.isa.ret()
            && base == first
            && usize::try_from(offset) == Ok(div.interactivity))
         && steps[1..]
            .iter()
            .find(|step| {
               !matches!(step.op, Op::LoadPair {
                  regs: [29, 30],
                  base: 31,
                  ..
               })
            })
            .is_some_and(|step| step.op == Op::Ret)
   };
   let accessors = ix
      .text(ARENA_PANIC)
      .into_iter()
      .flat_map(|hit| ix.loaders(hit..hit + 1))
      .filter(|func| {
         let steps = func.steps();
         steps.len() <= 24 && (0..steps.len()).any(|at| reads(&steps[at..]))
      })
      .map(|func| func.start)
      .collect::<BTreeSet<_>>();
   let mut by_vec = Vec::<(usize, Dismiss)>::new();
   for site in accessors
      .into_iter()
      .flat_map(|accessor| ix.call_sites(accessor))
   {
      let Some(parent) = ix.function(site) else {
         continue;
      };
      let steps = parent.steps();
      let Some(found) = steps
         .iter()
         .skip_while(|step| step.at != site)
         .skip(1)
         .take(AFTER)
         .find_map(|step| {
            match step.op {
               Op::Call(callee) => Some(callee),
               _ => None,
            }
         })
         .and_then(|callee| ix.func(callee).ok())
         .filter(|func| func.steps().len() <= 24)
         .and_then(|func| on_mouse_down(ix, &func, div.interactivity_size, false))
      else {
         continue;
      };
      match by_vec
         .iter_mut()
         .find(|(_, seen)| seen.mouse_down_listeners == found.mouse_down_listeners)
      {
         Some((count, seen)) => {
            *count += 1;
            if seen.button.map(|btn| btn.offset) != found.button.map(|btn| btn.offset) {
               seen.button = None;
            }
         },
         None => by_vec.push((1, found)),
      }
   }
   by_vec.sort_by_key(|&(count, _)| std::cmp::Reverse(count));
   let Some(&(top, best)) = by_vec.first() else {
      return Ok(None);
   };
   if by_vec.iter().any(|(_, found)| {
      found.hitbox_is_hovered != best.hitbox_is_hovered
         || found.propagate_event != best.propagate_event
   }) {
      return Err(format!("on_mouse_down helpers disagree: {by_vec:x?}"));
   }
   // `on_mouse_up` has the same shape and pushes to the `Vec` GPUI declares
   // right after the mouse down one.
   let lowest = by_vec
      .iter()
      .all(|(_, found)| found.mouse_down_listeners >= best.mouse_down_listeners);
   if by_vec
      .get(1)
      .is_some_and(|&(next, _)| top < 3 * next && !(lowest && top > next))
   {
      return Err(format!("on_mouse_down is ambiguous: {by_vec:x?}"));
   }
   Ok(Some(best))
}

/// How many arguments `Workspace::render_overlays` has taken, and the most its
/// detour forwards.
const OVERLAY_ARGS: std::ops::RangeInclusive<usize> = 4..=12;

/// The overlay render that runs every frame, and how many arguments it takes.
/// Before 2383 that is [`overlay_draw`], which drew every overlay. From 2383 a
/// list render calls it per open overlay that is not a profile and returns the
/// `Vec<AnyElement>`, and the main window reaches the list through a thunk that
/// zeroes the scope argument, so the thunk takes one argument fewer.
fn overlay_render<'ix>(ix: &'ix Index<'ix>) -> Found<(Func<'ix>, usize)> {
   const THUNK: usize = 0x40;
   let draw = overlay_draw(ix)?;
   let arity = |func: &Func<'_>| stack_arity(ix, func).unwrap_or(5);
   let dialogs = ix.text(b"overlay-dialog");
   let lists = draw
      .callers()
      .filter(|caller| caller.loads().iter().any(|target| dialogs.contains(target)));
   if lists.is_empty() {
      return Ok((draw, arity(&draw)));
   }
   let list = lists.one("overlay list render")?;
   let thunk = list
      .callers()
      .filter(|caller| caller.size() <= THUNK)
      .one("main window overlay render")?;
   let args = stack_arity(ix, &list)
      .map_or_else(|| shifted_args(ix, &thunk), |arity| arity.checked_sub(1))
      .ok_or("overlay list render's arguments did not decode")?;
   Ok((thunk, args))
}

/// How many arguments a register-only thunk takes, counting `sret`, when it
/// slides its last ones up a register to make room for the scope: one past
/// the highest argument register it fills from the one below, less the slot
/// x86-64 spends on `sret` where arm64 passes it in `x8`.
fn shifted_args(ix: &Index<'_>, thunk: &Func<'_>) -> Option<usize> {
   let index = |reg| (0..8).find(|&n| ix.isa.arg(n) == Some(reg));
   let mut shifted = thunk
      .steps()
      .iter()
      .take_while(|step| !matches!(step.op, Op::Call(_) | Op::Jump(_)))
      .filter_map(|step| {
         match step.op {
            Op::Move { dst, src } => {
               let (to, from) = (index(dst)?, index(src)?);
               (to == from + 1).then_some(to)
            },
            _ => None,
         }
      })
      .collect::<Vec<_>>();
   shifted.sort_unstable();
   let (&low, &high) = (shifted.first()?, shifted.last()?);
   let sret = usize::from(ix.isa != Isa::Aarch64);
   (shifted.len() == high - low + 1).then_some(high + 1 - sret)
}

/// The one loader of `nav-overlay-popout-layer`, which draws an overlay and its
/// `backdrop`.
fn overlay_draw<'ix>(ix: &'ix Index<'ix>) -> Found<Func<'ix>> {
   let text = one(
      "nav-overlay-popout-layer",
      &ix.text(b"nav-overlay-popout-layer"),
   )?;
   ix.loaders(text..text + 1).one("overlay draw")
}

/// `Modal::new` shares `mana-modal` with the large `Modal::render`. ELF
/// builds keep a copy per codegen unit, so the most called one wins.
fn modal_new(ix: &Index<'_>) -> Found<usize> {
   const ID: &[u8] = b"mana-modal";
   let mut ranked = BTreeSet::new();
   for hit in ix.text(ID) {
      if ix.image.read(hit + ID.len(), 1) == Some(b"-") {
         continue;
      }
      let loaders = ix.loaders(hit..hit + 1);
      if loaders.iter().any(|func| func.size() > 0x4000) {
         ranked.extend(
            loaders
               .iter()
               .filter(|func| func.size() <= 0x800)
               .map(|func| (ix.call_sites(func.start).len(), func.start)),
         );
      }
   }
   clear_winner("Modal::new", ranked, 4)
}

/// Whether `steps` set a block copy's length to `size`: `memcpy`'s third
/// argument, or `rcx` of x86-64's `rep movsb`.
fn copies(isa: Isa, steps: &[Step], size: usize) -> bool {
   let movsb = matches!(isa, Isa::X86_64 { .. }).then_some(1);
   steps.iter().any(|step| {
      matches!(step.op, Op::Imm { reg, value }
         if (Some(reg) == isa.arg(2) || Some(reg) == movsb) && usize::try_from(value) == Ok(size))
   })
}

/// `<T as IntoElement>::into_any_element`, the one small loader of the type
/// name that copies `T` once, and `T`'s size.
fn into_any(ix: &Index<'_>, names: Vec<usize>, label: &str) -> Found<(usize, usize)> {
   let length = ix.isa.arg(2).ok_or("no argument registers")?;
   let mut found = Vec::new();
   for func in names.into_iter().flat_map(|hit| ix.loaders(hit..hit + 1)) {
      if func.size() >= 0x100 || found.iter().any(|&(start, _)| start == func.start) {
         continue;
      }
      let sizes = func
         .flat_steps()
         .iter()
         .filter_map(|step| {
            match step.op {
               Op::Imm { reg, value } if reg == length => usize::try_from(value).ok(),
               _ => None,
            }
         })
         .filter(|size| (0x40..0x2000).contains(size))
         .collect::<Vec<_>>();
      if let [size] = sizes[..] {
         found.push((func.start, size));
      }
   }
   let (func, size) = one(label, &found)?;
   if size > layout::SCRATCH_CAP {
      return Err(format!(
         "{label} is {size:#x} bytes, the runtime reserves {:#x}",
         layout::SCRATCH_CAP
      ));
   }
   Ok((func, size))
}

/// `(func, push, vec)` for each small `Modal` builder that calls
/// `push(&mut modal.vec, &element)` on an element `element_into_any` erases.
fn pushers(ix: &Index<'_>, element_into_any: usize, size: usize) -> Vec<(usize, usize, usize)> {
   let (Some(vec_arg), Some(element_arg)) = (ix.isa.arg(0), ix.isa.arg(1)) else {
      return Vec::new();
   };
   let mut entries = vec![element_into_any];
   // ELF arm64 places a veneer, `b Div::into_any`, before it.
   if let Ok(func) = ix.func(element_into_any)
      && let [step] = func.steps()[..]
      && let Op::Jump(target) = step.op
   {
      entries.push(target);
   }
   entries
      .iter()
      .filter_map(|&entry| ix.func(entry).ok())
      .flat_map(|entry| entry.flat_callers())
      .filter(|func| func.size() <= 0x180)
      .filter_map(|func| {
         let steps = func.flat_steps();
         if !copies(ix.isa, &steps, size) {
            return None;
         }
         let mut push = None;
         walk(ix.isa, &steps, |index, step, regs| {
            let (Op::Call(target) | Op::Jump(target)) = step.op else {
               return;
            };
            if push.is_some() || !matches!(regs[usize::from(element_arg)], Val::Stack(_)) {
               return;
            }
            let vec = steps[..index]
               .iter()
               .rev()
               .take(6)
               .find(|before| before.writes & 1 << vec_arg != 0)
               .and_then(|before| {
                  match before.op {
                     Op::Offset { reg, base, offset }
                        if reg == vec_arg
                           && base != ix.isa.sp()
                           && !matches!(regs[usize::from(base)], Val::Stack(_)) =>
                     {
                        usize::try_from(offset)
                           .ok()
                           .filter(|vec| (1..0x100).contains(vec))
                     },
                     _ => None,
                  }
               });
            push = vec.map(|vec| (func.start, target, vec));
         });
         push
      })
      .collect::<BTreeSet<_>>()
      .into_iter()
      .collect()
}

/// `Div::id(out, div, id, len)`, called with `game-server-shop-carousel`.
fn div_id(ix: &Index<'_>) -> Found<usize> {
   const ID: &[u8] = b"game-server-shop-carousel";
   let (Some(id_arg), Some(len_arg)) = (ix.isa.slot_arg(1), ix.isa.slot_arg(2)) else {
      return Err("no argument registers".to_owned());
   };
   let mut calls = BTreeSet::new();
   for hit in ix.text(ID) {
      for func in ix.loaders(hit..hit + 1) {
         walk(ix.isa, &func.flat_steps(), |_, step, regs| {
            if let Op::Call(callee) = step.op
               && regs[usize::from(id_arg)] == Val::Addr(hit)
               && regs[usize::from(len_arg)] == Val::Imm(ID.len() as u64)
            {
               calls.insert(callee);
            }
         });
      }
   }
   let div_id = one(
      "Div::id call with the carousel id",
      &calls.into_iter().collect::<Vec<_>>(),
   )?;
   let checks_none = ix.func(div_id)?.steps().iter().any(|step| {
      matches!(
         step.op,
         Op::Cmp { value: 0xFF, .. }
            | Op::CmpMem {
               value: 0xFF,
               size: 1,
               ..
            }
      )
   });
   if !checks_none {
      return Err("Div::id element_id check failed".to_owned());
   }
   Ok(div_id)
}

/// `Modal::subtitle`, the most called setter that checks an old
/// `SharedString`'s tag for `None` (`0xFF`), inline or, on Linux, in a
/// shared helper taking the field's address.
fn subtitle(ix: &Index<'_>, setters: &[Func<'_>], size: usize) -> Found<usize> {
   let self_arg = ix.isa.arg(0).ok_or("no argument registers")?;
   let checks_tag = |steps: &[Step], at: usize| -> Option<(Reg, isize)> {
      let Op::Load {
         reg,
         base,
         offset,
         size: 1,
      } = steps.get(at)?.op
      else {
         return None;
      };
      matches!(steps.get(at + 1)?.op, Op::Cmp { reg: tested, value: 0xFF } if tested == reg)
         .then_some((base, offset))
   };
   let ranked = setters.iter().filter_map(|setter| {
      let steps = setter.flat_steps();
      let field = (0..steps.len()).find_map(|at| {
         if let Some((base, offset)) = checks_tag(&steps, at) {
            let moved = match at.checked_sub(1).map(|before| steps[before].op) {
               Some(Op::Offset {
                  reg,
                  base: from,
                  offset,
               }) if reg == base && from == base => offset,
               _ => 0,
            };
            return Some(offset + moved);
         }
         match (steps[at].op, steps.get(at + 1).map(|step| step.op)) {
            (Op::Offset { reg, base, offset }, Some(Op::Call(helper)))
               if reg == self_arg && base == self_arg =>
            {
               let head = ix.func(helper).ok()?.head(2);
               checks_tag(&head, 0)
                  .filter(|&(base, at)| base == self_arg && at == 0)
                  .map(|_| offset)
            },
            _ => None,
         }
      })?;
      let field = usize::try_from(field)
         .ok()
         .filter(|field| field + 24 <= size)?;
      Some((ix.call_sites(setter.start).len(), field))
   });
   clear_winner("Modal subtitle setter", ranked, 2)
}

/// `Modal::on_close`, the field most setters store an `Rc<dyn Fn>` in: data,
/// then a vtable 8 bytes on.
fn on_close(ix: &Index<'_>, setters: &[Func<'_>], size: usize) -> Found<usize> {
   let mut votes = HashMap::<usize, usize>::new();
   for setter in setters.iter().filter(|setter| setter.size() <= 0x140) {
      let mut stores = Vec::<(Reg, isize, Val)>::new();
      walk(ix.isa, &setter.flat_steps(), |_, step, regs| {
         match step.op {
            Op::Store {
               value: Value::Reg(value),
               base,
               offset,
               size: 8,
            } => stores.push((base, offset, regs[usize::from(value)])),
            Op::StorePair {
               values: [first, second],
               base,
               offset,
               size: 8,
            } => {
               stores.push((base, offset, regs[usize::from(first)]));
               stores.push((base, offset + 8, regs[usize::from(second)]));
            },
            _ => {},
         }
      });
      let fields = stores
         .iter()
         .filter(|&&(base, offset, _)| {
            base != ix.isa.sp()
               && stores.iter().any(|&(other, next, vtable)| {
                  other == base && next == offset + 8 && matches!(vtable, Val::Addr(_))
               })
         })
         .filter_map(|&(_, offset, _)| usize::try_from(offset).ok())
         .filter(|field| field + 16 <= size)
         .collect::<BTreeSet<_>>();
      for field in fields {
         *votes.entry(field).or_default() += 1;
      }
   }
   clear_winner(
      "Modal on_close store",
      votes.into_iter().map(|(field, count)| (count, field)),
      4,
   )
}

/// `Modal::size`, the byte most often stored into the `Modal` right after
/// `Modal::new` returns it.
fn scale(ix: &Index<'_>, modal_new: usize, size: usize) -> Found<usize> {
   const AFTER: usize = 12;
   let mut counts = HashMap::<usize, usize>::new();
   for caller in ix.func(modal_new)?.callers() {
      let steps = caller.steps();
      let mut regs = Vec::with_capacity(steps.len());
      walk(ix.isa, &steps, |_, _, before| regs.push(*before));
      for (at, step) in steps.iter().enumerate() {
         if step.op != Op::Call(modal_new) {
            continue;
         }
         let Val::Stack(out) = regs[at][usize::from(ix.isa.sret())] else {
            continue;
         };
         let mut seen = HashSet::new();
         for (index, after) in steps.iter().enumerate().skip(at + 1).take(AFTER) {
            match after.op {
               Op::Call(_) | Op::Jump(_) => break,
               Op::Store {
                  base,
                  offset,
                  size: 1,
                  ..
               } => {
                  if let Val::Stack(stored) = regs[index][usize::from(base)]
                     && let Ok(field) = usize::try_from(stored + offset - out)
                     && field < size
                     && seen.insert(field)
                  {
                     *counts.entry(field).or_default() += 1;
                  }
               },
               _ => {},
            }
         }
      }
   }
   clear_winner(
      "Modal size store",
      counts.into_iter().map(|(field, count)| (count, field)),
      4,
   )
}

/// One call-graph edge preserving the exact call site inside `caller`.
#[derive(Clone, Copy)]
struct CallEdge {
   caller: usize,
   index:  usize,
   callee: usize,
}

/// Decodes `func` without linear x86 `rbp` rebasing, inlines arm64 outlined
/// stubs, and maps every original instruction address (including return-only
/// outlined call sites) to its index in the flattened stream so CFG branch
/// targets never dangle.
fn flatten_unrebased_with_addr_map(
   ix: &Index<'_>,
   func: &Func<'_>,
) -> (Vec<Step>, HashMap<usize, usize>) {
   const MOST: usize = 12;
   let mut flat = Vec::new();
   let mut by_addr = HashMap::new();
   let mut pending_empty = Vec::new();
   let flush_pending =
      |pending: &mut Vec<usize>, map: &mut HashMap<usize, usize>, idx: usize| {
         for addr in pending.drain(..) {
            map.entry(addr).or_insert(idx);
         }
      };
   for step in crate::index::op::decode_unrebased(ix.image, ix.isa, func.start, func.end) {
      let outer_at = step.at;
      let start_idx = flat.len();
      let (target, called) = match step.op {
         Op::Call(target) => (target, true),
         Op::Jump(target) if !(func.start..func.end).contains(&target) => (target, false),
         _ => {
            flush_pending(&mut pending_empty, &mut by_addr, start_idx);
            by_addr.entry(outer_at).or_insert(start_idx);
            flat.push(step);
            continue;
         },
      };
      let Some(mut stub) = ix.outlined(target, MOST) else {
         flush_pending(&mut pending_empty, &mut by_addr, start_idx);
         by_addr.entry(outer_at).or_insert(start_idx);
         flat.push(step);
         continue;
      };
      if let Some(last) = stub.last_mut() {
         match last.op {
            Op::Jump(tail) if called => last.op = Op::Call(tail),
            Op::Ret if called => {
               stub.pop();
            },
            _ => {},
         }
      }
      if stub.is_empty() {
         pending_empty.push(outer_at);
      } else {
         flush_pending(&mut pending_empty, &mut by_addr, start_idx);
         by_addr.entry(outer_at).or_insert(start_idx);
         for stub_step in stub {
            let idx = flat.len();
            by_addr.entry(stub_step.at).or_insert(idx);
            flat.push(stub_step);
         }
      }
   }
   (flat, by_addr)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ModalFramePtr {
   Unset,
   Stack(isize),
   Disjoint,
   MayAliasStack,
}

impl ModalFramePtr {
   const fn meet(self, other: Self) -> Self {
      match (self, other) {
         (Self::Unset, x) | (x, Self::Unset) => x,
         (Self::Stack(a), Self::Stack(b)) if a == b => Self::Stack(a),
         (Self::Disjoint, Self::Disjoint) => Self::Disjoint,
         _ => Self::MayAliasStack,
      }
   }

   fn offset(self, by: isize) -> Self {
      match self {
         Self::Stack(off) => off.checked_add(by).map_or(Self::MayAliasStack, Self::Stack),
         Self::Disjoint => Self::Disjoint,
         Self::MayAliasStack | Self::Unset => Self::MayAliasStack,
      }
   }
}

fn entry_frame_ptrs(isa: Isa) -> [ModalFramePtr; 32] {
   let mut frame = [ModalFramePtr::MayAliasStack; 32];
   frame[usize::from(isa.sp())] = ModalFramePtr::Stack(0);
   for reg in std::iter::once(isa.sret()).chain((0..8).filter_map(|index| isa.arg(index))) {
      if reg != isa.sp() {
         frame[usize::from(reg)] = ModalFramePtr::Disjoint;
      }
   }
   frame
}

fn clear_modal_frame_regs(frame: &mut [ModalFramePtr; 32], mask: u32) {
   for (reg, slot) in frame.iter_mut().enumerate() {
      if mask & (1 << reg) != 0 {
         *slot = ModalFramePtr::MayAliasStack;
      }
   }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CalleeFrame {
   Unset,
   Disjoint,
   Stack(isize, isize),
   MayAliasStack,
}

impl CalleeFrame {
   const MAX_SPAN: isize = 0x1000;

   fn meet(self, other: Self) -> Self {
      match (self, other) {
         (Self::Unset, x) | (x, Self::Unset) => x,
         (Self::Disjoint, Self::Disjoint) => Self::Disjoint,
         (Self::Stack(a_lo, a_hi), Self::Stack(b_lo, b_hi)) => {
            let lo = a_lo.min(b_lo);
            let hi = a_hi.max(b_hi);
            if hi.checked_sub(lo).is_some_and(|span| span <= Self::MAX_SPAN) {
               Self::Stack(lo, hi)
            } else {
               Self::MayAliasStack
            }
         },
         _ => Self::MayAliasStack,
      }
   }

   fn offset(self, by: isize) -> Self {
      match self {
         Self::Stack(lo, hi) => {
            lo.checked_add(by)
               .zip(hi.checked_add(by))
               .map_or(Self::MayAliasStack, |(l, h)| Self::Stack(l, h))
         },
         Self::Disjoint => Self::Disjoint,
         Self::MayAliasStack | Self::Unset => Self::MayAliasStack,
      }
   }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct CalleeFrameState {
   reachable:     bool,
   stack_escaped: bool,
   frames:        [CalleeFrame; 32],
   imms:          [Option<u64>; 32],
}

impl CalleeFrameState {
   const fn unreachable() -> Self {
      Self {
         reachable:     false,
         stack_escaped: false,
         frames:        [CalleeFrame::Unset; 32],
         imms:          [None; 32],
      }
   }

   fn entry(sp: Reg) -> Self {
      let mut frames = [CalleeFrame::Disjoint; 32];
      frames[usize::from(sp)] = CalleeFrame::Stack(0, 0);
      Self {
         reachable: true,
         stack_escaped: false,
         frames,
         imms: [None; 32],
      }
   }

   fn meet_from(&mut self, other: &Self) -> bool {
      if !other.reachable {
         return false;
      }
      if !self.reachable {
         *self = *other;
         return true;
      }
      let mut changed = if !self.stack_escaped && other.stack_escaped {
         self.stack_escaped = true;
         true
      } else {
         false
      };
      for (dst, &src) in self.frames.iter_mut().zip(&other.frames) {
         let joined = dst.meet(src);
         if joined != *dst {
            *dst = joined;
            changed = true;
         }
      }
      for (dst, &src) in self.imms.iter_mut().zip(&other.imms) {
         if *dst != src && dst.is_some() {
            *dst = None;
            changed = true;
         }
      }
      changed
   }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ArgWriteBound {
   ReadOnly,
   Bounded(isize),
}

fn read_ro_bytes<'a>(ix: &'a Index<'_>, addr: usize, len: usize) -> Option<&'a [u8]> {
   for seg in &ix.image.segments {
      if seg.writable {
         continue;
      }
      let end = seg.addr.checked_add(seg.bytes.len())?;
      if addr >= seg.addr && addr.checked_add(len).is_some_and(|e| e <= end) {
         let off = addr - seg.addr;
         return Some(&seg.bytes[off..off + len]);
      }
   }
   None
}

fn decode_x86_callee_steps(
   ix: &Index<'_>,
   target: usize,
   max_size: usize,
) -> Option<(Vec<Step>, std::ops::Range<usize>)> {
   if let Ok(func) = ix.func(target) {
      if func.size() > max_size {
         return None;
      }
      let steps = op::decode_unrebased(ix.image, ix.isa, func.start, func.end);
      if steps.is_empty() || steps.iter().any(flow::jumps_away) {
         return None;
      }
      return Some((steps, func.start..func.end));
   }
   // Win64 tiny leaf functions may omit `.pdata` entries; accept a short
   // straight-line leaf ending at `Op::Ret` with no branches, jumps, or calls.
   let raw = op::decode_unrebased(ix.image, ix.isa, target, target.saturating_add(64));
   let mut leaf = Vec::new();
   for step in raw.into_iter().take(16) {
      if flow::calls(&step)
         || flow::jumps_away(&step)
         || matches!(step.op, Op::Branch(_) | Op::Jump(_))
      {
         return None;
      }
      let is_ret = step.op == Op::Ret;
      let end = step.at.checked_add(usize::from(step.len))?;
      leaf.push(step);
      if is_ret {
         return Some((leaf, target..end));
      }
   }
   None
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum MemcpyVal {
   Const(u64),
   Dst(i64),
   Src(i64),
   SrcMinusDst(i64),
   Sp(i64),
   Unknown,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum MemcpyFlags {
   Unknown,
   Known { zf: bool, cf: bool, sf: bool, of: bool },
}

impl MemcpyFlags {
   const fn from_cmp(a: u64, b: u64, bits: u32) -> Self {
      let mask = if bits >= 64 {
         u64::MAX
      } else {
         (1u64 << bits) - 1
      };
      let sign = 1u64 << (bits - 1);
      let ua = a & mask;
      let ub = b & mask;
      let res = ua.wrapping_sub(ub) & mask;
      let zf = res == 0;
      let cf = ua < ub;
      let sf = (res & sign) != 0;
      let of = ((ua ^ ub) & (ua ^ res) & sign) != 0;
      Self::Known { zf, cf, sf, of }
   }

   const fn from_logic(res: u64, bits: u32) -> Self {
      let mask = if bits >= 64 {
         u64::MAX
      } else {
         (1u64 << bits) - 1
      };
      let sign = 1u64 << (bits - 1);
      let v = res & mask;
      Self::Known {
         zf: v == 0,
         cf: false,
         sf: (v & sign) != 0,
         of: false,
      }
   }

   const fn eval_cc(self, mnemonic: Mnemonic) -> Option<bool> {
      let Self::Known { zf, cf, sf, of } = self else {
         return None;
      };
      match mnemonic {
         Mnemonic::Je | Mnemonic::Cmove => Some(zf),
         Mnemonic::Jne | Mnemonic::Cmovne => Some(!zf),
         Mnemonic::Jb | Mnemonic::Cmovb => Some(cf),
         Mnemonic::Jae | Mnemonic::Cmovae => Some(!cf),
         Mnemonic::Jbe | Mnemonic::Cmovbe => Some(cf || zf),
         Mnemonic::Ja | Mnemonic::Cmova => Some(!cf && !zf),
         Mnemonic::Jl | Mnemonic::Cmovl => Some(sf != of),
         Mnemonic::Jge | Mnemonic::Cmovge => Some(sf == of),
         Mnemonic::Jle | Mnemonic::Cmovle => Some(zf || sf != of),
         Mnemonic::Jg | Mnemonic::Cmovg => Some(!zf && sf == of),
         Mnemonic::Js | Mnemonic::Cmovs => Some(sf),
         Mnemonic::Jns | Mnemonic::Cmovns => Some(!sf),
         _ => None,
      }
   }
}

/// Proves via bounded symbolic execution over all pointer alignment residues
/// (`dst & 31` in `0..32`) and unknown CPU-feature branches that `target`,
/// called with `(dst, src, len)`, makes no nested calls, returns with a
/// balanced stack, never writes to `src`, globals, or caller stack slots, and
/// writes solely within `[dst .. dst + len)` (plus its own balanced local
/// stack `< 0`).
#[expect(
   clippy::too_many_lines,
   clippy::cast_possible_wrap,
   clippy::cast_sign_loss,
   reason = "symbolic tagged x86-64 memcpy write-bound verifier over alignment residues and branch forks"
)]
fn verify_x86_memcpy_bound(ix: &Index<'_>, target: usize, win64: bool, len: usize) -> bool {
   use iced_x86::{
      OpKind,
      Register,
   };

   const MAX_MEMCPY_LEN: usize = 0x4000;
   const MAX_FUNC_SIZE: usize = 0x1000;
   const MAX_HELPER_FUNCS: usize = 3;
   const MAX_STEPS_PER_ALIGN: usize = 8192;
   const MAX_FORKS_PER_ALIGN: usize = 64;

   #[derive(Clone, PartialEq, Eq, Hash)]
   struct SimState {
      rip:   usize,
      regs:  [MemcpyVal; 16],
      flags: MemcpyFlags,
      stack: [Option<(i64, MemcpyVal)>; 8],
   }

   if len > MAX_MEMCPY_LEN {
      return false;
   }
   let Ok(len_i64) = i64::try_from(len) else {
      return false;
   };
   let (dst_reg, src_reg, len_reg) = if win64 {
      (1usize, 2usize, 8usize)
   } else {
      (7usize, 6usize, 2usize)
   };

   // Decode the primary function plus any small directly jumped helper leaves
   // (such as MSVC's adjacent ERMSB `rep movsb` helper).
   let mut insns: HashMap<usize, iced_x86::Instruction> = HashMap::new();
   let mut fn_queue = vec![target];
   let mut decoded_fns = BTreeSet::new();
   while let Some(fn_addr) = fn_queue.pop() {
      if !decoded_fns.insert(fn_addr) {
         continue;
      }
      if decoded_fns.len() > MAX_HELPER_FUNCS {
         return false;
      }
      let Ok(func) = ix.func(fn_addr) else {
         return false;
      };
      if func.size() > MAX_FUNC_SIZE {
         return false;
      }
      let Some(bytes) = ix.image.read(func.start, func.size()) else {
         return false;
      };
      let mut dec = Decoder::with_ip(64, bytes, func.start as u64, 0);
      while dec.can_decode() {
         let insn = dec.decode();
         if insn.is_invalid() {
            return false;
         }
         let ip = usize::try_from(insn.ip()).ok();
         let Some(ip) = ip else {
            return false;
         };
         insns.insert(ip, insn);
         if insn.is_jmp_near() || insn.is_jmp_short() || insn.is_jcc_short_or_near() {
            let dest = usize::try_from(insn.near_branch_target()).unwrap_or(0);
            if dest != 0 && !(func.start..func.end).contains(&dest) && decoded_fns.len() < MAX_HELPER_FUNCS {
               fn_queue.push(dest);
            }
         }
      }
   }

   let add_val = |a: MemcpyVal, b: MemcpyVal| -> MemcpyVal {
      match (a, b) {
         (MemcpyVal::Const(x), MemcpyVal::Const(y)) => MemcpyVal::Const(x.wrapping_add(y)),
         (MemcpyVal::Dst(x), MemcpyVal::Const(y)) | (MemcpyVal::Const(y), MemcpyVal::Dst(x)) => {
            x.checked_add(y as i64).map_or(MemcpyVal::Unknown, MemcpyVal::Dst)
         },
         (MemcpyVal::Src(x), MemcpyVal::Const(y)) | (MemcpyVal::Const(y), MemcpyVal::Src(x)) => {
            x.checked_add(y as i64).map_or(MemcpyVal::Unknown, MemcpyVal::Src)
         },
         (MemcpyVal::Sp(x), MemcpyVal::Const(y)) | (MemcpyVal::Const(y), MemcpyVal::Sp(x)) => {
            x.checked_add(y as i64).map_or(MemcpyVal::Unknown, MemcpyVal::Sp)
         },
         (MemcpyVal::Dst(x), MemcpyVal::SrcMinusDst(y))
         | (MemcpyVal::SrcMinusDst(y), MemcpyVal::Dst(x)) => {
            x.checked_add(y).map_or(MemcpyVal::Unknown, MemcpyVal::Src)
         },
         (MemcpyVal::SrcMinusDst(x), MemcpyVal::Const(y))
         | (MemcpyVal::Const(y), MemcpyVal::SrcMinusDst(x)) => {
            x.checked_add(y as i64).map_or(MemcpyVal::Unknown, MemcpyVal::SrcMinusDst)
         },
         _ => MemcpyVal::Unknown,
      }
   };

   let sub_val = |a: MemcpyVal, b: MemcpyVal| -> MemcpyVal {
      match (a, b) {
         (MemcpyVal::Const(x), MemcpyVal::Const(y)) => MemcpyVal::Const(x.wrapping_sub(y)),
         (MemcpyVal::Dst(x), MemcpyVal::Const(y)) => {
            x.checked_sub(y as i64).map_or(MemcpyVal::Unknown, MemcpyVal::Dst)
         },
         (MemcpyVal::Src(x), MemcpyVal::Const(y)) => {
            x.checked_sub(y as i64).map_or(MemcpyVal::Unknown, MemcpyVal::Src)
         },
         (MemcpyVal::Sp(x), MemcpyVal::Const(y)) => {
            x.checked_sub(y as i64).map_or(MemcpyVal::Unknown, MemcpyVal::Sp)
         },
         (MemcpyVal::Dst(x), MemcpyVal::Dst(y))
         | (MemcpyVal::Src(x), MemcpyVal::Src(y))
         | (MemcpyVal::Sp(x), MemcpyVal::Sp(y)) => MemcpyVal::Const(x.wrapping_sub(y) as u64),
         (MemcpyVal::Src(x), MemcpyVal::Dst(y)) => {
            x.checked_sub(y).map_or(MemcpyVal::Unknown, MemcpyVal::SrcMinusDst)
         },
         _ => MemcpyVal::Unknown,
      }
   };

   let mem_addr = |st: &SimState, insn: &iced_x86::Instruction| -> MemcpyVal {
      let base = insn.memory_base();
      let index = insn.memory_index();
      let disp = insn.memory_displacement64();
      let mut acc = if matches!(base, Register::RIP | Register::None) {
         MemcpyVal::Const(disp)
      } else if base.is_gpr64() {
         add_val(st.regs[base.number()], MemcpyVal::Const(disp))
      } else {
         return MemcpyVal::Unknown;
      };
      if index != Register::None {
         if !index.is_gpr64() {
            return MemcpyVal::Unknown;
         }
         let scale = u64::from(insn.memory_index_scale());
         let scaled = match st.regs[index.number()] {
            MemcpyVal::Const(v) => MemcpyVal::Const(v.wrapping_mul(scale)),
            v if scale == 1 => v,
            _ => return MemcpyVal::Unknown,
         };
         acc = add_val(acc, scaled);
      }
      acc
   };

   let check_write = |st: &mut SimState, addr: MemcpyVal, size: usize, val: MemcpyVal| -> bool {
      let Ok(sz) = i64::try_from(size) else {
         return false;
      };
      match addr {
         MemcpyVal::Dst(off) => off >= 0 && off.checked_add(sz).is_some_and(|e| e <= len_i64),
         MemcpyVal::Sp(off) => {
            if !((-0x200..0).contains(&off) && off.checked_add(sz).is_some_and(|e| e <= 0)) {
               return false;
            }
            let write_end = off + sz;
            for slot in &mut st.stack {
               if let Some((o, _)) = *slot
                  && o < write_end
                  && o + 8 > off
               {
                  *slot = None;
               }
            }
            if size == 8 {
               let mut stored = false;
               for slot in &mut st.stack {
                  if slot.is_none() {
                     *slot = Some((off, val));
                     stored = true;
                     break;
                  }
               }
               if !stored {
                  return false;
               }
            }
            true
         },
         _ => false,
      }
   };

   let read_mem = |st: &SimState, addr: MemcpyVal, size: usize| -> MemcpyVal {
      match addr {
         MemcpyVal::Const(a) => {
            let Ok(a) = usize::try_from(a) else {
               return MemcpyVal::Unknown;
            };
            let Some(bytes) = read_ro_bytes(ix, a, size) else {
               return MemcpyVal::Unknown;
            };
            match size {
               1 => MemcpyVal::Const(u64::from(bytes[0])),
               2 => MemcpyVal::Const(u64::from(u16::from_le_bytes([bytes[0], bytes[1]]))),
               4 => MemcpyVal::Const(u64::from(u32::from_le_bytes([
                  bytes[0], bytes[1], bytes[2], bytes[3],
               ]))),
               8 => MemcpyVal::Const(u64::from_le_bytes([
                  bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
               ])),
               _ => MemcpyVal::Unknown,
            }
         },
         MemcpyVal::Sp(off) if size == 8 => {
            st.stack
               .iter()
               .flatten()
               .find_map(|&(o, v)| (o == off).then_some(v))
               .unwrap_or(MemcpyVal::Unknown)
         },
         _ => MemcpyVal::Unknown,
      }
   };

   let reg_bits = |r: Register| -> u32 {
      if r.is_gpr64() {
         64
      } else if r.is_gpr32() {
         32
      } else if r.is_gpr16() {
         16
      } else {
         8
      }
   };

   let read_reg = |st: &SimState, r: Register| -> MemcpyVal {
      let full = r.full_register();
      if !full.is_gpr64() {
         return MemcpyVal::Unknown;
      }
      let v = st.regs[full.number()];
      if r.is_gpr64() {
         v
      } else if r.is_gpr32() {
         match v {
            MemcpyVal::Const(c) => MemcpyVal::Const(c & 0xFFFF_FFFF),
            _ => MemcpyVal::Unknown,
         }
      } else if r.is_gpr16() {
         match v {
            MemcpyVal::Const(c) => MemcpyVal::Const(c & 0xFFFF),
            _ => MemcpyVal::Unknown,
         }
      } else if r.is_gpr8() && !matches!(r, Register::AH | Register::CH | Register::DH | Register::BH) {
         match v {
            MemcpyVal::Const(c) => MemcpyVal::Const(c & 0xFF),
            _ => MemcpyVal::Unknown,
         }
      } else {
         MemcpyVal::Unknown
      }
   };

   let write_reg = |st: &mut SimState, r: Register, val: MemcpyVal| -> bool {
      let full = r.full_register();
      if !full.is_gpr64() {
         return false;
      }
      let idx = full.number();
      if r.is_gpr64() {
         st.regs[idx] = val;
      } else if r.is_gpr32() {
         st.regs[idx] = match val {
            MemcpyVal::Const(c) => MemcpyVal::Const(c & 0xFFFF_FFFF),
            _ => MemcpyVal::Unknown,
         };
      } else {
         st.regs[idx] = MemcpyVal::Unknown;
      }
      true
   };

   let mut used_align = false;
   let mut align = 0u8;
   while align < 32 {
      let mut entry_regs = [MemcpyVal::Unknown; 16];
      entry_regs[dst_reg] = MemcpyVal::Dst(0);
      entry_regs[src_reg] = MemcpyVal::Src(0);
      entry_regs[len_reg] = MemcpyVal::Const(len as u64);
      entry_regs[4] = MemcpyVal::Sp(0);
      let mut work = vec![SimState {
         rip:   target,
         regs:  entry_regs,
         flags: MemcpyFlags::Unknown,
         stack: [None; 8],
      }];
      let mut seen = HashSet::new();
      let mut steps_done = 0usize;
      let mut forks_done = 0usize;

      while let Some(mut st) = work.pop() {
         loop {
            steps_done += 1;
            if steps_done > MAX_STEPS_PER_ALIGN {
               return false;
            }
            if !seen.insert(st.clone()) {
               break;
            }
            let Some(&insn) = insns.get(&st.rip) else {
               return false;
            };
            let next_rip = usize::try_from(insn.next_ip()).ok();
            let Some(next_rip) = next_rip else {
               return false;
            };
            match insn.mnemonic() {
               Mnemonic::Nop
               | Mnemonic::Vzeroupper
               | Mnemonic::Sfence
               | Mnemonic::Lfence
               | Mnemonic::Mfence
               | Mnemonic::Endbr64 => {
                  st.rip = next_rip;
               },
               Mnemonic::Xchg
                  if insn.op0_kind() == OpKind::Register
                     && insn.op1_kind() == OpKind::Register
                     && insn.op0_register() == insn.op1_register() =>
               {
                  st.rip = next_rip;
               },
               Mnemonic::Ret => {
                  if st.regs[4] != MemcpyVal::Sp(0) {
                     return false;
                  }
                  break;
               },
               Mnemonic::Push => {
                  if insn.op0_kind() != OpKind::Register {
                     return false;
                  }
                  let val = read_reg(&st, insn.op0_register());
                  let sp_next = sub_val(st.regs[4], MemcpyVal::Const(8));
                  if !check_write(&mut st, sp_next, 8, val) {
                     return false;
                  }
                  st.regs[4] = sp_next;
                  st.rip = next_rip;
               },
               Mnemonic::Pop => {
                  if insn.op0_kind() != OpKind::Register {
                     return false;
                  }
                  let val = read_mem(&st, st.regs[4], 8);
                  st.regs[4] = add_val(st.regs[4], MemcpyVal::Const(8));
                  if !write_reg(&mut st, insn.op0_register(), val) {
                     return false;
                  }
                  st.rip = next_rip;
               },
               Mnemonic::Mov | Mnemonic::Movzx | Mnemonic::Movsx | Mnemonic::Movsxd => {
                  let (raw_val, src_bytes) = match insn.op1_kind() {
                     OpKind::Register => {
                        let r1 = insn.op1_register();
                        (read_reg(&st, r1), (reg_bits(r1) / 8) as usize)
                     },
                     OpKind::Memory => {
                        let addr = mem_addr(&st, &insn);
                        let sz = insn.memory_size().size();
                        (read_mem(&st, addr, sz), sz)
                     },
                     OpKind::Immediate8
                     | OpKind::Immediate16
                     | OpKind::Immediate32
                     | OpKind::Immediate64
                     | OpKind::Immediate8to16
                     | OpKind::Immediate8to32
                     | OpKind::Immediate8to64
                     | OpKind::Immediate32to64 => (MemcpyVal::Const(insn.immediate(1)), 8),
                     _ => return false,
                  };
                  let val = if matches!(insn.mnemonic(), Mnemonic::Movsx | Mnemonic::Movsxd) {
                     match raw_val {
                        MemcpyVal::Const(c) => {
                           let sext = match src_bytes {
                              1 => i64::from(c.to_le_bytes()[0].cast_signed()) as u64,
                              2 => i64::from(
                                 u16::from_le_bytes([c.to_le_bytes()[0], c.to_le_bytes()[1]])
                                    .cast_signed(),
                              ) as u64,
                              4 => i64::from(
                                 u32::from_le_bytes([
                                    c.to_le_bytes()[0],
                                    c.to_le_bytes()[1],
                                    c.to_le_bytes()[2],
                                    c.to_le_bytes()[3],
                                 ])
                                 .cast_signed(),
                              ) as u64,
                              _ => c,
                           };
                           MemcpyVal::Const(sext)
                        },
                        _ => MemcpyVal::Unknown,
                     }
                  } else {
                     raw_val
                  };
                  match insn.op0_kind() {
                     OpKind::Register => {
                        if !write_reg(&mut st, insn.op0_register(), val) {
                           return false;
                        }
                     },
                     OpKind::Memory => {
                        let addr = mem_addr(&st, &insn);
                        let sz = insn.memory_size().size();
                        if !check_write(&mut st, addr, sz, val) {
                           return false;
                        }
                     },
                     _ => return false,
                  }
                  st.rip = next_rip;
               },
               Mnemonic::Movdqu
               | Mnemonic::Movdqa
               | Mnemonic::Movups
               | Mnemonic::Movaps
               | Mnemonic::Movntdq
               | Mnemonic::Vmovdqu
               | Mnemonic::Vmovdqa
               | Mnemonic::Vmovups
               | Mnemonic::Vmovaps
               | Mnemonic::Vmovntdq
               | Mnemonic::Vmovdqu8
               | Mnemonic::Vmovdqu16
               | Mnemonic::Vmovdqu32
               | Mnemonic::Vmovdqu64 => {
                  if insn.op0_kind() == OpKind::Memory {
                     let addr = mem_addr(&st, &insn);
                     let sz = insn.memory_size().size();
                     if !check_write(&mut st, addr, sz, MemcpyVal::Unknown) {
                        return false;
                     }
                  }
                  st.rip = next_rip;
               },
               Mnemonic::Lea => {
                  if insn.op0_kind() != OpKind::Register || insn.op1_kind() != OpKind::Memory {
                     return false;
                  }
                  let addr = mem_addr(&st, &insn);
                  if !write_reg(&mut st, insn.op0_register(), addr) {
                     return false;
                  }
                  st.rip = next_rip;
               },
               Mnemonic::Movsb if insn.has_rep_prefix() => {
                  let (MemcpyVal::Dst(dst_off), MemcpyVal::Src(src_off), MemcpyVal::Const(cnt)) =
                     (st.regs[7], st.regs[6], st.regs[1])
                  else {
                     return false;
                  };
                  let Ok(cnt_i64) = i64::try_from(cnt) else {
                     return false;
                  };
                  if dst_off < 0 || dst_off.checked_add(cnt_i64).is_none_or(|e| e > len_i64) {
                     return false;
                  }
                  st.regs[7] = MemcpyVal::Dst(dst_off + cnt_i64);
                  st.regs[6] = src_off.checked_add(cnt_i64).map_or(MemcpyVal::Unknown, MemcpyVal::Src);
                  st.regs[1] = MemcpyVal::Const(0);
                  st.rip = next_rip;
               },
               Mnemonic::Add | Mnemonic::Sub => {
                  if insn.op0_kind() != OpKind::Register {
                     return false;
                  }
                  let r0 = insn.op0_register();
                  let lhs = read_reg(&st, r0);
                  let rhs = match insn.op1_kind() {
                     OpKind::Register => read_reg(&st, insn.op1_register()),
                     OpKind::Immediate8
                     | OpKind::Immediate16
                     | OpKind::Immediate32
                     | OpKind::Immediate8to16
                     | OpKind::Immediate8to32
                     | OpKind::Immediate8to64
                     | OpKind::Immediate32to64 => MemcpyVal::Const(insn.immediate(1)),
                     _ => return false,
                  };
                  let is_sub = insn.mnemonic() == Mnemonic::Sub;
                  let res = if is_sub {
                     sub_val(lhs, rhs)
                  } else {
                     add_val(lhs, rhs)
                  };
                  let bits = reg_bits(r0);
                  st.flags = match (lhs, rhs, res) {
                     (MemcpyVal::Const(a), MemcpyVal::Const(b), _) if is_sub => {
                        MemcpyFlags::from_cmp(a, b, bits)
                     },
                     (_, _, MemcpyVal::Const(c)) => MemcpyFlags::from_logic(c, bits),
                     _ => MemcpyFlags::Unknown,
                  };
                  if !write_reg(&mut st, r0, res) {
                     return false;
                  }
                  st.rip = next_rip;
               },
               Mnemonic::Inc | Mnemonic::Dec => {
                  if insn.op0_kind() != OpKind::Register {
                     return false;
                  }
                  let r0 = insn.op0_register();
                  let lhs = read_reg(&st, r0);
                  let res = if insn.mnemonic() == Mnemonic::Inc {
                     add_val(lhs, MemcpyVal::Const(1))
                  } else {
                     sub_val(lhs, MemcpyVal::Const(1))
                  };
                  let bits = reg_bits(r0);
                  st.flags = match res {
                     MemcpyVal::Const(c) => MemcpyFlags::from_logic(c, bits),
                     _ => MemcpyFlags::Unknown,
                  };
                  if !write_reg(&mut st, r0, res) {
                     return false;
                  }
                  st.rip = next_rip;
               },
               Mnemonic::And => {
                  if insn.op0_kind() != OpKind::Register {
                     return false;
                  }
                  let r0 = insn.op0_register();
                  let lhs = read_reg(&st, r0);
                  let rhs = match insn.op1_kind() {
                     OpKind::Register => read_reg(&st, insn.op1_register()),
                     OpKind::Immediate8
                     | OpKind::Immediate16
                     | OpKind::Immediate32
                     | OpKind::Immediate8to16
                     | OpKind::Immediate8to32
                     | OpKind::Immediate8to64
                     | OpKind::Immediate32to64 => MemcpyVal::Const(insn.immediate(1)),
                     _ => return false,
                  };
                  let res = match (lhs, rhs) {
                     (MemcpyVal::Const(a), MemcpyVal::Const(b)) => MemcpyVal::Const(a & b),
                     (MemcpyVal::Dst(off), MemcpyVal::Const(mask)) if mask <= 0x1F => {
                        used_align = true;
                        let rem = (i64::from(align) + off).rem_euclid(32) as u64;
                        MemcpyVal::Const(rem & mask)
                     },
                     (MemcpyVal::Dst(off), MemcpyVal::Const(mask)) if (!mask) <= 0x1F => {
                        used_align = true;
                        let low_mask = !mask;
                        let rem = ((i64::from(align) + off).rem_euclid(32) as u64) & low_mask;
                        off.checked_sub(rem as i64).map_or(MemcpyVal::Unknown, MemcpyVal::Dst)
                     },
                     _ => MemcpyVal::Unknown,
                  };
                  let bits = reg_bits(r0);
                  st.flags = match res {
                     MemcpyVal::Const(c) => MemcpyFlags::from_logic(c, bits),
                     _ => MemcpyFlags::Unknown,
                  };
                  if !write_reg(&mut st, r0, res) {
                     return false;
                  }
                  st.rip = next_rip;
               },
               Mnemonic::Xor => {
                  if insn.op0_kind() != OpKind::Register {
                     return false;
                  }
                  let r0 = insn.op0_register();
                  let res = if insn.op1_kind() == OpKind::Register && insn.op1_register() == r0 {
                     MemcpyVal::Const(0)
                  } else {
                     let lhs = read_reg(&st, r0);
                     let rhs = match insn.op1_kind() {
                        OpKind::Register => read_reg(&st, insn.op1_register()),
                        OpKind::Immediate8
                        | OpKind::Immediate16
                        | OpKind::Immediate32
                        | OpKind::Immediate8to16
                        | OpKind::Immediate8to32
                        | OpKind::Immediate8to64
                        | OpKind::Immediate32to64 => MemcpyVal::Const(insn.immediate(1)),
                        _ => return false,
                     };
                     match (lhs, rhs) {
                        (MemcpyVal::Const(a), MemcpyVal::Const(b)) => MemcpyVal::Const(a ^ b),
                        _ => MemcpyVal::Unknown,
                     }
                  };
                  let bits = reg_bits(r0);
                  st.flags = match res {
                     MemcpyVal::Const(c) => MemcpyFlags::from_logic(c, bits),
                     _ => MemcpyFlags::Unknown,
                  };
                  if !write_reg(&mut st, r0, res) {
                     return false;
                  }
                  st.rip = next_rip;
               },
               Mnemonic::Shr | Mnemonic::Shl => {
                  if insn.op0_kind() != OpKind::Register {
                     return false;
                  }
                  let r0 = insn.op0_register();
                  let lhs = read_reg(&st, r0);
                  let sh = match insn.op1_kind() {
                     OpKind::Immediate8 => insn.immediate8(),
                     _ => return false,
                  };
                  let bits = reg_bits(r0);
                  let res = match lhs {
                     MemcpyVal::Const(a) => {
                        let c = if bits == 32 {
                           let a32 = u32::try_from(a & 0xFFFF_FFFF).unwrap_or(0);
                           u64::from(if insn.mnemonic() == Mnemonic::Shr {
                              a32.wrapping_shr(u32::from(sh))
                           } else {
                              a32.wrapping_shl(u32::from(sh))
                           })
                        } else if insn.mnemonic() == Mnemonic::Shr {
                           a.wrapping_shr(u32::from(sh))
                        } else {
                           a.wrapping_shl(u32::from(sh))
                        };
                        MemcpyVal::Const(c)
                     },
                     _ => MemcpyVal::Unknown,
                  };
                  st.flags = match res {
                     MemcpyVal::Const(c) => MemcpyFlags::from_logic(c, bits),
                     _ => MemcpyFlags::Unknown,
                  };
                  if !write_reg(&mut st, r0, res) {
                     return false;
                  }
                  st.rip = next_rip;
               },
               Mnemonic::Cmp => {
                  let (lhs, bits) = match insn.op0_kind() {
                     OpKind::Register => {
                        let r0 = insn.op0_register();
                        (read_reg(&st, r0), reg_bits(r0))
                     },
                     OpKind::Memory => {
                        let addr = mem_addr(&st, &insn);
                        let sz = insn.memory_size().size();
                        let Ok(sz_bits) = u32::try_from(sz.saturating_mul(8)) else {
                           return false;
                        };
                        (read_mem(&st, addr, sz), sz_bits)
                     },
                     _ => return false,
                  };
                  let rhs = match insn.op1_kind() {
                     OpKind::Register => read_reg(&st, insn.op1_register()),
                     OpKind::Memory => {
                        let addr = mem_addr(&st, &insn);
                        let sz = insn.memory_size().size();
                        read_mem(&st, addr, sz)
                     },
                     OpKind::Immediate8
                     | OpKind::Immediate16
                     | OpKind::Immediate32
                     | OpKind::Immediate8to16
                     | OpKind::Immediate8to32
                     | OpKind::Immediate8to64
                     | OpKind::Immediate32to64 => MemcpyVal::Const(insn.immediate(1)),
                     _ => return false,
                  };
                  st.flags = match (lhs, rhs) {
                     (MemcpyVal::Const(a), MemcpyVal::Const(b)) => {
                        MemcpyFlags::from_cmp(a, b, bits)
                     },
                     (MemcpyVal::Dst(a), MemcpyVal::Dst(b))
                     | (MemcpyVal::Src(a), MemcpyVal::Src(b))
                        if bits == 64
                           && a.abs() <= 0x10_0000
                           && b.abs() <= 0x10_0000 =>
                     {
                        // Relative comparison of two offsets from the same base
                        // (without wraparound for small offsets inside the buffer).
                        let base = 0x0001_0000_0000u64;
                        let ua = base.wrapping_add_signed(a);
                        let ub = base.wrapping_add_signed(b);
                        MemcpyFlags::from_cmp(ua, ub, 64)
                     },
                     _ => MemcpyFlags::Unknown,
                  };
                  st.rip = next_rip;
               },
               Mnemonic::Test => {
                  let (lhs, bits, raw_dst) = match insn.op0_kind() {
                     OpKind::Register => {
                        let r0 = insn.op0_register();
                        let full = r0.full_register();
                        let dst_off = if full.is_gpr64()
                           && !matches!(r0, Register::AH | Register::CH | Register::DH | Register::BH)
                        {
                           match st.regs[full.number()] {
                              MemcpyVal::Dst(off) => Some(off),
                              _ => None,
                           }
                        } else {
                           None
                        };
                        (read_reg(&st, r0), reg_bits(r0), dst_off)
                     },
                     OpKind::Memory => {
                        let addr = mem_addr(&st, &insn);
                        let sz = insn.memory_size().size();
                        let Ok(sz_bits) = u32::try_from(sz.saturating_mul(8)) else {
                           return false;
                        };
                        (read_mem(&st, addr, sz), sz_bits, None)
                     },
                     _ => return false,
                  };
                  let rhs = match insn.op1_kind() {
                     OpKind::Register => read_reg(&st, insn.op1_register()),
                     OpKind::Immediate8
                     | OpKind::Immediate16
                     | OpKind::Immediate32
                     | OpKind::Immediate8to16
                     | OpKind::Immediate8to32
                     | OpKind::Immediate8to64
                     | OpKind::Immediate32to64 => MemcpyVal::Const(insn.immediate(1)),
                     _ => return false,
                  };
                  st.flags = match (lhs, rhs, raw_dst) {
                     (MemcpyVal::Const(a), MemcpyVal::Const(b), _) => {
                        MemcpyFlags::from_logic(a & b, bits)
                     },
                     (_, MemcpyVal::Const(mask), Some(off)) if mask <= 0x1F => {
                        used_align = true;
                        let rem = (i64::from(align) + off).rem_euclid(32) as u64;
                        MemcpyFlags::from_logic(rem & mask, bits)
                     },
                     _ => MemcpyFlags::Unknown,
                  };
                  st.rip = next_rip;
               },
               Mnemonic::Cmove
               | Mnemonic::Cmovne
               | Mnemonic::Cmovb
               | Mnemonic::Cmovae
               | Mnemonic::Cmovbe
               | Mnemonic::Cmova
               | Mnemonic::Cmovl
               | Mnemonic::Cmovge
               | Mnemonic::Cmovle
               | Mnemonic::Cmovg
               | Mnemonic::Cmovs
               | Mnemonic::Cmovns => {
                  if insn.op0_kind() != OpKind::Register || insn.op1_kind() != OpKind::Register {
                     return false;
                  }
                  let src_val = read_reg(&st, insn.op1_register());
                  match st.flags.eval_cc(insn.mnemonic()) {
                     Some(true) => {
                        if !write_reg(&mut st, insn.op0_register(), src_val) {
                           return false;
                        }
                        st.rip = next_rip;
                     },
                     Some(false) => {
                        st.rip = next_rip;
                     },
                     None => {
                        forks_done += 1;
                        if forks_done > MAX_FORKS_PER_ALIGN {
                           return false;
                        }
                        let mut moved = st.clone();
                        if !write_reg(&mut moved, insn.op0_register(), src_val) {
                           return false;
                        }
                        moved.rip = next_rip;
                        work.push(moved);
                        st.rip = next_rip;
                     },
                  }
               },
               Mnemonic::Jmp => {
                  let dest = match insn.op0_kind() {
                     OpKind::NearBranch64 | OpKind::NearBranch32 | OpKind::NearBranch16 => {
                        usize::try_from(insn.near_branch_target()).ok()
                     },
                     OpKind::Register => {
                        match read_reg(&st, insn.op0_register()) {
                           MemcpyVal::Const(addr) => usize::try_from(addr).ok(),
                           _ => None,
                        }
                     },
                     _ => None,
                  };
                  let Some(dest) = dest else {
                     return false;
                  };
                  if !insns.contains_key(&dest) {
                     return false;
                  }
                  st.rip = dest;
               },
               Mnemonic::Je
               | Mnemonic::Jne
               | Mnemonic::Jb
               | Mnemonic::Jae
               | Mnemonic::Jbe
               | Mnemonic::Ja
               | Mnemonic::Jl
               | Mnemonic::Jge
               | Mnemonic::Jle
               | Mnemonic::Jg
               | Mnemonic::Js
               | Mnemonic::Jns => {
                  let Ok(dest) = usize::try_from(insn.near_branch_target()) else {
                     return false;
                  };
                  if !insns.contains_key(&dest) {
                     return false;
                  }
                  match st.flags.eval_cc(insn.mnemonic()) {
                     Some(true) => st.rip = dest,
                     Some(false) => st.rip = next_rip,
                     None => {
                        forks_done += 1;
                        if forks_done > MAX_FORKS_PER_ALIGN {
                           return false;
                        }
                        let mut taken = st.clone();
                        taken.rip = dest;
                        work.push(taken);
                        st.rip = next_rip;
                     },
                  }
               },
               _ => return false,
            }
         }
      }
      if !used_align {
         break;
      }
      align += 1;
   }
   true
}

/// Bounds writes through argument `arg_idx` of `target` (relative to the entry
/// value of `arg_idx`), while verifying `target` never writes above its own
/// entry stack pointer (`>= 0`) and never escapes `arg_idx` to unverified code.
///
/// When `allow_spilled_ro_arg` is `false` (all `modal.rs` callers), any store
/// of `arg_idx` into memory fails closed; only pure leaves and verified
/// `memcpy` calls are accepted. When `allow_spilled_ro_arg` is `true`
/// (`channel.rs` `toolbar_is_div`, matching its distinct-local-allocation
/// `slot_escaped` model), a read-only `arg_idx` may be spilled to an unescaped
/// local stack slot while being read exclusively by verified read-only callees.
#[expect(
   clippy::too_many_lines,
   reason = "CFG interval analysis bounding writes through an x86-64 callee pointer argument"
)]
fn x86_callee_arg_write_bound(
   ix: &Index<'_>,
   target: usize,
   win64: bool,
   arg_idx: usize,
   len_arg: Option<usize>,
   depth: usize,
   allow_spilled_ro_arg: bool,
) -> Option<ArgWriteBound> {
   use iced_x86::{
      OpAccess,
      OpKind,
      Register,
   };

   const MAX_PASSES: usize = 32;
   const MAX_FUNC_SIZE: usize = 0x1000;

   #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
   enum SpEscape {
      None,
      LocalDisjoint,
      Full,
   }

   #[derive(Clone, PartialEq, Eq)]
   struct ArgBoundState {
      reachable:         bool,
      arg_escaped:       bool,
      sp_escape:         SpEscape,
      sp_from_call_mask: u32,
      arg:               [CalleeFrame; 32],
      sp_frame:          [CalleeFrame; 32],
      imms:              [Option<u64>; 32],
      arg_spills:        BTreeSet<isize>,
   }

   impl ArgBoundState {
      const fn unreachable() -> Self {
         Self {
            reachable:         false,
            arg_escaped:       false,
            sp_escape:         SpEscape::None,
            sp_from_call_mask: 0,
            arg:               [CalleeFrame::Unset; 32],
            sp_frame:          [CalleeFrame::Unset; 32],
            imms:              [None; 32],
            arg_spills:        BTreeSet::new(),
         }
      }

      fn entry(sp: Reg, tracked_arg: Reg) -> Self {
         let mut arg = [CalleeFrame::Disjoint; 32];
         arg[usize::from(tracked_arg)] = CalleeFrame::Stack(0, 0);
         let mut sp_frame = [CalleeFrame::Disjoint; 32];
         sp_frame[usize::from(sp)] = CalleeFrame::Stack(0, 0);
         Self {
            reachable: true,
            arg_escaped: false,
            sp_escape: SpEscape::None,
            sp_from_call_mask: 0,
            arg,
            sp_frame,
            imms: [None; 32],
            arg_spills: BTreeSet::new(),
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
         let arg_changed = other.arg_escaped && !self.arg_escaped;
         if arg_changed {
            self.arg_escaped = true;
         }
         let sp_changed = other.sp_escape > self.sp_escape;
         if sp_changed {
            self.sp_escape = other.sp_escape;
         }
         let mut changed = arg_changed || sp_changed;
         let mut next_mask = 0u32;
         if self.sp_escape != SpEscape::Full {
            for r in 0..32usize {
               let self_ok = self.sp_frame[r] == CalleeFrame::Disjoint
                  || (self.sp_from_call_mask & (1u32 << r) != 0);
               let other_ok = other.sp_frame[r] == CalleeFrame::Disjoint
                  || (other.sp_from_call_mask & (1u32 << r) != 0);
               if self_ok
                  && other_ok
                  && self.sp_frame[r].meet(other.sp_frame[r]) == CalleeFrame::MayAliasStack
               {
                  next_mask |= 1u32 << r;
               }
            }
         }
         if next_mask != self.sp_from_call_mask {
            self.sp_from_call_mask = next_mask;
            changed = true;
         }
         for (dst, &src) in self.arg.iter_mut().zip(&other.arg) {
            let joined = dst.meet(src);
            if joined != *dst {
               *dst = joined;
               changed = true;
            }
         }
         for (dst, &src) in self.sp_frame.iter_mut().zip(&other.sp_frame) {
            let joined = dst.meet(src);
            if joined != *dst {
               *dst = joined;
               changed = true;
            }
         }
         for (dst, &src) in self.imms.iter_mut().zip(&other.imms) {
            if *dst != src && dst.is_some() {
               *dst = None;
               changed = true;
            }
         }
         for &slot in &other.arg_spills {
            if self.arg_spills.insert(slot) {
               changed = true;
            }
         }
         changed
      }
   }

   if let Some(len) = len_arg
      && (arg_idx == 0 || arg_idx == 1)
      && verify_x86_memcpy_bound(ix, target, win64, len)
   {
      return if arg_idx == 0 {
         Some(ArgWriteBound::Bounded(isize::try_from(len).ok()?))
      } else {
         Some(ArgWriteBound::ReadOnly)
      };
   }

   let (steps, func_range) = decode_x86_callee_steps(ix, target, MAX_FUNC_SIZE)?;
   let sp = ix.isa.sp();
   let caller_saved = ix.isa.caller_saved();
   let arg_count: usize = if win64 { 4 } else { 6 };
   let tracked_arg = ix.isa.arg(arg_idx)?;
   let home: isize = if win64 { 0x20 } else { 0 };
   let mut by_addr = HashMap::with_capacity(steps.len());
   for (idx, step) in steps.iter().enumerate() {
      by_addr.insert(step.at, idx);
   }

   let mut in_states = vec![ArgBoundState::unreachable(); steps.len()];
   in_states[0] = ArgBoundState::entry(sp, tracked_arg);
   let mut factory = iced_x86::InstructionInfoFactory::new();
   let mut call_cache: HashMap<(usize, usize, Option<usize>), Option<ArgWriteBound>> =
      HashMap::new();
   let mut converged = false;

   for _ in 0..MAX_PASSES {
      let mut changed = false;
      for (idx, step) in steps.iter().enumerate() {
         if !in_states[idx].reachable {
            continue;
         }
         let before = in_states[idx].clone();
         let mut out = before.clone();
         if flow::calls(step) {
            let clobbers = if is_verified_chkstk(ix, &steps, idx) {
               chkstk_clobbers(ix.isa)
            } else {
               let mut call_escapes_arg = false;
               let mut call_escapes_sp = false;
               for aidx in 0..arg_count {
                  if let Some(reg) = ix.isa.arg(aidx) {
                     if before.arg[usize::from(reg)] != CalleeFrame::Disjoint {
                        let sub_ro = if depth > 0
                           && let Op::Call(sub) = step.op
                           && matches!(before.arg[usize::from(reg)], CalleeFrame::Stack(_, _))
                        {
                           let sub_len = ix
                              .isa
                              .arg(2)
                              .and_then(|r| before.imms[usize::from(r)])
                              .and_then(|v| usize::try_from(v).ok());
                           (*call_cache.entry((sub, aidx, sub_len)).or_insert_with(|| {
                              x86_callee_arg_write_bound(
                                 ix,
                                 sub,
                                 win64,
                                 aidx,
                                 sub_len,
                                 depth - 1,
                                 false,
                              )
                           }))
                           .is_some()
                        } else {
                           false
                        };
                        if !sub_ro {
                           call_escapes_arg = true;
                        }
                     }
                     match before.sp_frame[usize::from(reg)] {
                        CalleeFrame::Disjoint => {},
                        CalleeFrame::Stack(lo, hi) if hi < 0 => {
                           call_escapes_sp = true;
                           if before
                              .arg_spills
                              .iter()
                              .any(|&s| s.checked_add(8).is_none_or(|se| lo < se && hi >= s))
                           {
                              out.sp_escape = SpEscape::Full;
                           }
                        },
                        CalleeFrame::MayAliasStack
                           if before.sp_escape != SpEscape::Full
                              && before.sp_from_call_mask & (1u32 << reg) != 0 =>
                        {
                           call_escapes_sp = true;
                        },
                        _ => {
                           call_escapes_sp = true;
                           out.sp_escape = SpEscape::Full;
                        },
                     }
                  }
               }
               if call_escapes_arg {
                  out.arg_escaped = true;
               }
               if call_escapes_sp && out.sp_escape == SpEscape::None {
                  out.sp_escape = SpEscape::LocalDisjoint;
               }
               caller_saved
            };
            let arg_clobber = if out.arg_escaped {
               CalleeFrame::MayAliasStack
            } else {
               CalleeFrame::Disjoint
            };
            let sp_clobber = if out.sp_escape == SpEscape::None {
               CalleeFrame::Disjoint
            } else {
               CalleeFrame::MayAliasStack
            };
            for r in 0..32usize {
               if clobbers & (1 << r) != 0 {
                  out.arg[r] = arg_clobber;
                  out.sp_frame[r] = sp_clobber;
                  out.imms[r] = None;
                  if out.sp_escape == SpEscape::LocalDisjoint {
                     out.sp_from_call_mask |= 1u32 << r;
                  } else {
                     out.sp_from_call_mask &= !(1u32 << r);
                  }
               }
            }
         } else {
            let code = ix.image.read(step.at, usize::from(step.len))?;
            let insn = Decoder::with_ip(64, code, step.at as u64, 0).decode();
            let info = factory.info(&insn);
            let mut writes_mem = false;
            let mut reads_mem = false;
            let mut mem_addr_mask = 0u32;
            for used in info.used_memory() {
               if matches!(
                  used.access(),
                  OpAccess::Write
                     | OpAccess::ReadWrite
                     | OpAccess::CondWrite
                     | OpAccess::ReadCondWrite
               ) {
                  writes_mem = true;
               }
               if matches!(
                  used.access(),
                  OpAccess::Read
                     | OpAccess::ReadWrite
                     | OpAccess::CondRead
                     | OpAccess::ReadCondWrite
               ) {
                  reads_mem = true;
               }
               if used.base().full_register().is_gpr64() {
                  mem_addr_mask |= 1u32 << used.base().full_register().number();
               }
               if used.index().full_register().is_gpr64() {
                  mem_addr_mask |= 1u32 << used.index().full_register().number();
               }
            }
            let mut reg_ops = 0u32;
            for i in 0..insn.op_count() {
               if insn.op_kind(i) == OpKind::Register
                  && insn.op_register(i).full_register().is_gpr64()
               {
                  reg_ops |= 1u32 << insn.op_register(i).full_register().number();
               }
            }
            let is_lea = insn.mnemonic() == Mnemonic::Lea;
            let mut reads_arg = false;
            let mut reads_sp = false;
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
                  if !only_addr {
                     if before.arg[r] != CalleeFrame::Disjoint {
                        reads_arg = true;
                     }
                     if before.sp_frame[r] != CalleeFrame::Disjoint {
                        reads_sp = true;
                     }
                  }
               }
            }
            let zero_idiom = matches!(insn.mnemonic(), Mnemonic::Xor | Mnemonic::Sub)
               && insn.op0_kind() == OpKind::Register
               && insn.op1_kind() == OpKind::Register
               && insn.op0_register() == insn.op1_register()
               && (insn.op0_register().is_gpr32() || insn.op0_register().is_gpr64());
            let def_arg = if zero_idiom {
               CalleeFrame::Disjoint
            } else if reads_arg || (reads_mem && before.arg_escaped) {
               CalleeFrame::MayAliasStack
            } else {
               CalleeFrame::Disjoint
            };
            let def_sp = if zero_idiom {
               CalleeFrame::Disjoint
            } else if reads_sp || (reads_mem && before.sp_escape != SpEscape::None) {
               CalleeFrame::MayAliasStack
            } else {
               CalleeFrame::Disjoint
            };
            for r in 0..32usize {
               if step.writes & (1 << r) != 0 {
                  out.arg[r] = def_arg;
                  out.sp_frame[r] = def_sp;
                  out.imms[r] = if zero_idiom { Some(0) } else { None };
                  out.sp_from_call_mask &= !(1u32 << r);
               }
            }
            match step.op {
               Op::Move { dst, src } if !step.narrow => {
                  out.arg[usize::from(dst)] = before.arg[usize::from(src)];
                  out.sp_frame[usize::from(dst)] = before.sp_frame[usize::from(src)];
                  out.imms[usize::from(dst)] = before.imms[usize::from(src)];
                  if before.sp_from_call_mask & (1u32 << src) != 0 {
                     out.sp_from_call_mask |= 1u32 << dst;
                  } else {
                     out.sp_from_call_mask &= !(1u32 << dst);
                  }
               },
               Op::Offset { reg, base, offset } if !step.narrow => {
                  out.arg[usize::from(reg)] = before.arg[usize::from(base)].offset(offset);
                  out.sp_frame[usize::from(reg)] =
                     before.sp_frame[usize::from(base)].offset(offset);
               },
               Op::Addr { reg, .. } => {
                  out.arg[usize::from(reg)] = CalleeFrame::Disjoint;
                  out.sp_frame[usize::from(reg)] = CalleeFrame::Disjoint;
               },
               Op::Imm { reg, value } if !step.narrow => {
                  out.arg[usize::from(reg)] = CalleeFrame::Disjoint;
                  out.sp_frame[usize::from(reg)] = CalleeFrame::Disjoint;
                  out.imms[usize::from(reg)] = Some(value);
               },
               Op::Load {
                  reg,
                  base,
                  offset,
                  size,
               } => {
                  let mut loaded_arg = if before.arg_escaped {
                     CalleeFrame::MayAliasStack
                  } else {
                     CalleeFrame::Disjoint
                  };
                  if allow_spilled_ro_arg
                     && size == 8
                     && !before.arg_escaped
                     && let CalleeFrame::Stack(lo, hi) = before.sp_frame[usize::from(base)]
                  {
                     if lo == hi
                        && let Some(slot) = lo.checked_add(offset)
                        && before.arg_spills.contains(&slot)
                     {
                        loaded_arg = CalleeFrame::Stack(0, 0);
                     } else if lo != hi && !before.arg_spills.is_empty() {
                        loaded_arg = CalleeFrame::MayAliasStack;
                     }
                  }
                  out.arg[usize::from(reg)] = loaded_arg;
                  out.sp_frame[usize::from(reg)] = if before.sp_escape == SpEscape::None {
                     CalleeFrame::Disjoint
                  } else {
                     CalleeFrame::MayAliasStack
                  };
                  if before.sp_escape == SpEscape::LocalDisjoint {
                     out.sp_from_call_mask |= 1u32 << reg;
                  } else {
                     out.sp_from_call_mask &= !(1u32 << reg);
                  }
               },
               Op::LoadPair { regs: [a, b], .. } => {
                  let a_val = if before.arg_escaped || !before.arg_spills.is_empty() {
                     CalleeFrame::MayAliasStack
                  } else {
                     CalleeFrame::Disjoint
                  };
                  let s_val = if before.sp_escape == SpEscape::None {
                     CalleeFrame::Disjoint
                  } else {
                     CalleeFrame::MayAliasStack
                  };
                  out.arg[usize::from(a)] = a_val;
                  out.arg[usize::from(b)] = a_val;
                  out.sp_frame[usize::from(a)] = s_val;
                  out.sp_frame[usize::from(b)] = s_val;
                  if before.sp_escape == SpEscape::LocalDisjoint {
                     out.sp_from_call_mask |= (1u32 << a) | (1u32 << b);
                  } else {
                     out.sp_from_call_mask &= !((1u32 << a) | (1u32 << b));
                  }
               },
               Op::Store {
                  value: Value::Reg(src),
                  base,
                  offset,
                  size,
               } => {
                  if before.arg[usize::from(src)] != CalleeFrame::Disjoint {
                     if allow_spilled_ro_arg
                        && size == 8
                        && before.arg[usize::from(src)] == CalleeFrame::Stack(0, 0)
                        && let CalleeFrame::Stack(lo, hi) = before.sp_frame[usize::from(base)]
                        && lo == hi
                        && let Some(slot) = lo.checked_add(offset)
                        && slot < 0
                     {
                        out.arg_spills.insert(slot);
                     } else {
                        out.arg_escaped = true;
                     }
                  }
                  if before.sp_frame[usize::from(src)] != CalleeFrame::Disjoint {
                     let src_local_only = before.sp_frame[usize::from(src)]
                        == CalleeFrame::MayAliasStack
                        && before.sp_escape == SpEscape::LocalDisjoint
                        && before.sp_from_call_mask & (1u32 << src) != 0;
                     let local_disjoint = src_local_only
                        || (matches!(
                           before.sp_frame[usize::from(base)],
                           CalleeFrame::Stack(_, hi) if hi <= 0
                        ) && matches!(
                           before.sp_frame[usize::from(src)],
                           CalleeFrame::Stack(lo, hi)
                              if hi < 0
                                 && !before.arg_spills.iter().any(|&s| {
                                    s.checked_add(8).is_none_or(|se| lo < se && hi >= s)
                                 })
                        ));
                     out.sp_escape = if local_disjoint {
                        out.sp_escape.max(SpEscape::LocalDisjoint)
                     } else {
                        SpEscape::Full
                     };
                  }
               },
               Op::StorePair { values: [a, b], .. } => {
                  if before.arg[usize::from(a)] != CalleeFrame::Disjoint
                     || before.arg[usize::from(b)] != CalleeFrame::Disjoint
                  {
                     out.arg_escaped = true;
                  }
                  if before.sp_frame[usize::from(a)] != CalleeFrame::Disjoint
                     || before.sp_frame[usize::from(b)] != CalleeFrame::Disjoint
                  {
                     out.sp_escape = SpEscape::Full;
                  }
               },
               _ if writes_mem => {
                  if reads_arg {
                     out.arg_escaped = true;
                  }
                  if reads_sp {
                     out.sp_escape = SpEscape::Full;
                  }
               },
               _ => {},
            }
         }
         if let Some((reg, by)) = step.writeback {
            out.arg[usize::from(reg)] = before.arg[usize::from(reg)].offset(by);
            out.sp_frame[usize::from(reg)] = before.sp_frame[usize::from(reg)].offset(by);
            out.imms[usize::from(reg)] = None;
         }
         if is_trap_step(step) {
            continue;
         }
         match step.op {
            Op::Branch(dest) => {
               if idx + 1 < steps.len() {
                  changed |= in_states[idx + 1].meet_from(&out);
               }
               let &target_idx = by_addr.get(&dest)?;
               changed |= in_states[target_idx].meet_from(&out);
            },
            Op::Jump(dest) => {
               if func_range.contains(&dest) {
                  let &target_idx = by_addr.get(&dest)?;
                  changed |= in_states[target_idx].meet_from(&out);
               } else {
                  return None;
               }
            },
            Op::Ret => {},
            _ => {
               if idx + 1 < steps.len() {
                  changed |= in_states[idx + 1].meet_from(&out);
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

   let mut max_write_end: Option<isize> = None;
   let mut used_spilled_ro = false;
   for (idx, step) in steps.iter().enumerate() {
      let state = &in_states[idx];
      if !state.reachable {
         continue;
      }
      if state.arg_escaped {
         return None;
      }
      if !state.arg_spills.is_empty() {
         used_spilled_ro = true;
      }
      if let Op::Offset { reg, base, offset } = step.op
         && !step.narrow
         && reg != sp
         && !state.arg_spills.is_empty()
         && let CalleeFrame::Stack(lo, hi) = state.sp_frame[usize::from(base)]
      {
         let start = lo.checked_add(offset)?;
         let end = hi.checked_add(offset)?;
         if state
            .arg_spills
            .iter()
            .any(|&s| s.checked_add(8).is_none_or(|se| start < se && end >= s))
         {
            return None;
         }
      }
      if flow::calls(step) && !is_verified_chkstk(ix, &steps, idx) {
         let Op::Call(sub) = step.op else {
            return None;
         };
         let CalleeFrame::Stack(_, sp_hi) = state.sp_frame[usize::from(sp)] else {
            return None;
         };
         if sp_hi > 0 {
            return None;
         }
         if !allow_spilled_ro_arg {
            return None;
         }
         let min_safe = sp_hi.checked_add(home)?;
         if state.arg_spills.iter().any(|&s| s < min_safe) {
            return None;
         }
         let sub_len = ix
            .isa
            .arg(2)
            .and_then(|r| state.imms[usize::from(r)])
            .and_then(|v| usize::try_from(v).ok());
         for aidx in 0..arg_count {
            let Some(reg) = ix.isa.arg(aidx) else {
               continue;
            };
            match state.arg[usize::from(reg)] {
               CalleeFrame::Disjoint => {},
               CalleeFrame::Stack(_, hi) => {
                  if depth == 0 {
                     return None;
                  }
                  let bound = *call_cache.entry((sub, aidx, sub_len)).or_insert_with(|| {
                     x86_callee_arg_write_bound(ix, sub, win64, aidx, sub_len, depth - 1, false)
                  });
                  match bound? {
                     ArgWriteBound::ReadOnly => {},
                     ArgWriteBound::Bounded(b) => {
                        let end = hi.checked_add(b)?;
                        max_write_end = Some(max_write_end.map_or(end, |prev| prev.max(end)));
                     },
                  }
               },
               CalleeFrame::MayAliasStack | CalleeFrame::Unset => return None,
            }
            if !state.arg_spills.is_empty() {
               match state.sp_frame[usize::from(reg)] {
                  CalleeFrame::Disjoint => {},
                  CalleeFrame::Stack(lo, hi) if hi < 0 => {
                     if state
                        .arg_spills
                        .iter()
                        .any(|&s| s.checked_add(8).is_none_or(|se| lo < se && hi >= s))
                     {
                        return None;
                     }
                  },
                  CalleeFrame::MayAliasStack
                     if state.sp_escape != SpEscape::Full
                        && state.sp_from_call_mask & (1u32 << reg) != 0 => {},
                  _ => return None,
               }
            }
         }
         continue;
      }
      let code = ix.image.read(step.at, usize::from(step.len))?;
      let insn = Decoder::with_ip(64, code, step.at as u64, 0).decode();
      if insn.mnemonic() == Mnemonic::Lea
         && insn.memory_index() != Register::None
         && insn.memory_base().is_gpr64()
         && (state.arg[insn.memory_base().number()] != CalleeFrame::Disjoint
            || state.sp_frame[insn.memory_base().number()] != CalleeFrame::Disjoint)
      {
         return None;
      }
      for used in factory.info(&insn).used_memory() {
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
         if used.base() == Register::RIP
            || (used.base() == Register::None && used.index() == Register::None)
         {
            continue;
         }
         if !used.base().is_gpr64() {
            return None;
         }
         let base = used.base().number();
         if used.index() != Register::None {
            if state.arg[base] != CalleeFrame::Disjoint
               || state.sp_frame[base] != CalleeFrame::Disjoint
               || !used.index().full_register().is_gpr64()
               || state.arg[used.index().full_register().number()] != CalleeFrame::Disjoint
               || state.sp_frame[used.index().full_register().number()] != CalleeFrame::Disjoint
            {
               return None;
            }
            continue;
         }
         let disp = isize::try_from(used.displacement().cast_signed()).ok()?;
         let size = isize::try_from(used.memory_size().size()).ok()?;
         match state.arg[base] {
            CalleeFrame::Disjoint => {},
            CalleeFrame::Stack(_, hi) => {
               let end = hi.checked_add(disp)?.checked_add(size)?;
               max_write_end = Some(max_write_end.map_or(end, |prev| prev.max(end)));
            },
            CalleeFrame::MayAliasStack | CalleeFrame::Unset => return None,
         }
         match state.sp_frame[base] {
            CalleeFrame::Disjoint => {},
            CalleeFrame::Stack(_, hi) => {
               let end = hi.checked_add(disp)?.checked_add(size)?;
               if end > 0 {
                  return None;
               }
            },
            CalleeFrame::MayAliasStack | CalleeFrame::Unset => return None,
         }
      }
   }
   if used_spilled_ro && max_write_end.is_some() {
      return None;
   }
   Some(max_write_end.map_or(ArgWriteBound::ReadOnly, ArgWriteBound::Bounded))
}

/// Bounds writes through argument `arg_idx` of a pure `AArch64` leaf function,
/// verifying the leaf never writes above its own entry stack pointer (`>= 0`)
/// and never escapes `arg_idx`.
#[expect(
   clippy::too_many_lines,
   reason = "CFG interval analysis bounding writes through an AArch64 leaf pointer argument"
)]
fn arm64_callee_arg_write_bound(
   ix: &Index<'_>,
   target: usize,
   arg_idx: usize,
) -> Option<ArgWriteBound> {
   const MAX_PASSES: usize = 32;
   const MAX_FUNC_SIZE: usize = 0x1000;

   #[derive(Clone, Copy, PartialEq, Eq)]
   struct ArmArgState {
      reachable:   bool,
      arg_escaped: bool,
      sp_escaped:  bool,
      arg:         [CalleeFrame; 32],
      sp_frame:    [CalleeFrame; 32],
   }

   impl ArmArgState {
      const fn unreachable() -> Self {
         Self {
            reachable:   false,
            arg_escaped: false,
            sp_escaped:  false,
            arg:         [CalleeFrame::Unset; 32],
            sp_frame:    [CalleeFrame::Unset; 32],
         }
      }

      fn entry(sp: Reg, tracked_arg: Reg) -> Self {
         let mut arg = [CalleeFrame::Disjoint; 32];
         arg[usize::from(tracked_arg)] = CalleeFrame::Stack(0, 0);
         let mut sp_frame = [CalleeFrame::Disjoint; 32];
         sp_frame[usize::from(sp)] = CalleeFrame::Stack(0, 0);
         Self {
            reachable: true,
            arg_escaped: false,
            sp_escaped: false,
            arg,
            sp_frame,
         }
      }

      fn meet_from(&mut self, other: &Self) -> bool {
         if !other.reachable {
            return false;
         }
         if !self.reachable {
            *self = *other;
            return true;
         }
         let arg_changed = other.arg_escaped && !self.arg_escaped;
         if arg_changed {
            self.arg_escaped = true;
         }
         let sp_changed = other.sp_escaped && !self.sp_escaped;
         if sp_changed {
            self.sp_escaped = true;
         }
         let mut changed = arg_changed || sp_changed;
         for (dst, &src) in self.arg.iter_mut().zip(&other.arg) {
            let joined = dst.meet(src);
            if joined != *dst {
               *dst = joined;
               changed = true;
            }
         }
         for (dst, &src) in self.sp_frame.iter_mut().zip(&other.sp_frame) {
            let joined = dst.meet(src);
            if joined != *dst {
               *dst = joined;
               changed = true;
            }
         }
         changed
      }
   }

   let func = ix.func(target).ok()?;
   if func.size() > MAX_FUNC_SIZE {
      return None;
   }
   let steps = op::decode_unrebased(ix.image, ix.isa, func.start, func.end);
   if steps.is_empty() || steps.iter().any(flow::jumps_away) {
      return None;
   }
   let sp = ix.isa.sp();
   let tracked_arg = ix.isa.arg(arg_idx)?;
   let func_range = func.start..func.end;
   let mut by_addr = HashMap::with_capacity(steps.len());
   for (idx, step) in steps.iter().enumerate() {
      by_addr.insert(step.at, idx);
   }

   let mut in_states = vec![ArmArgState::unreachable(); steps.len()];
   in_states[0] = ArmArgState::entry(sp, tracked_arg);
   let mut converged = false;

   for _ in 0..MAX_PASSES {
      let mut changed = false;
      for (idx, step) in steps.iter().enumerate() {
         if !in_states[idx].reachable {
            continue;
         }
         let before = in_states[idx];
         let mut out = before;
         if flow::calls(step) {
            if is_verified_chkstk(ix, &steps, idx) {
               let clobbers = chkstk_clobbers(ix.isa);
               for r in 0..32usize {
                  if clobbers & (1 << r) != 0 {
                     out.arg[r] = CalleeFrame::Disjoint;
                     out.sp_frame[r] = CalleeFrame::Disjoint;
                  }
               }
            } else {
               return None;
            }
         } else {
            for r in 0..32usize {
               if step.writes & (1 << r) != 0 {
                  out.arg[r] = CalleeFrame::MayAliasStack;
                  out.sp_frame[r] = CalleeFrame::MayAliasStack;
               }
            }
            match step.op {
               Op::Move { dst, src } if !step.narrow => {
                  out.arg[usize::from(dst)] = before.arg[usize::from(src)];
                  out.sp_frame[usize::from(dst)] = before.sp_frame[usize::from(src)];
               },
               Op::Offset { reg, base, offset } if !step.narrow => {
                  out.arg[usize::from(reg)] = before.arg[usize::from(base)].offset(offset);
                  out.sp_frame[usize::from(reg)] =
                     before.sp_frame[usize::from(base)].offset(offset);
               },
               Op::Addr { reg, .. } => {
                  out.arg[usize::from(reg)] = CalleeFrame::Disjoint;
                  out.sp_frame[usize::from(reg)] = CalleeFrame::Disjoint;
               },
               Op::Imm { reg, .. } if !step.narrow => {
                  out.arg[usize::from(reg)] = CalleeFrame::Disjoint;
                  out.sp_frame[usize::from(reg)] = CalleeFrame::Disjoint;
               },
               Op::Load { reg, .. } if reg != 31 => {
                  out.arg[usize::from(reg)] = if before.arg_escaped {
                     CalleeFrame::MayAliasStack
                  } else {
                     CalleeFrame::Disjoint
                  };
                  out.sp_frame[usize::from(reg)] = if before.sp_escaped {
                     CalleeFrame::MayAliasStack
                  } else {
                     CalleeFrame::Disjoint
                  };
               },
               Op::LoadPair { regs: [a, b], .. } => {
                  let av = if before.arg_escaped {
                     CalleeFrame::MayAliasStack
                  } else {
                     CalleeFrame::Disjoint
                  };
                  let sv = if before.sp_escaped {
                     CalleeFrame::MayAliasStack
                  } else {
                     CalleeFrame::Disjoint
                  };
                  if a != 31 {
                     out.arg[usize::from(a)] = av;
                     out.sp_frame[usize::from(a)] = sv;
                  }
                  if b != 31 {
                     out.arg[usize::from(b)] = av;
                     out.sp_frame[usize::from(b)] = sv;
                  }
               },
               Op::Store { value, .. } => {
                  if let Value::Reg(src) = value
                     && src != 31
                  {
                     if before.arg[usize::from(src)] != CalleeFrame::Disjoint {
                        out.arg_escaped = true;
                     }
                     if before.sp_frame[usize::from(src)] != CalleeFrame::Disjoint {
                        out.sp_escaped = true;
                     }
                  }
               },
               Op::StorePair { values: [a, b], .. } => {
                  if (a != 31 && before.arg[usize::from(a)] != CalleeFrame::Disjoint)
                     || (b != 31 && before.arg[usize::from(b)] != CalleeFrame::Disjoint)
                  {
                     out.arg_escaped = true;
                  }
                  if (a != 31 && before.sp_frame[usize::from(a)] != CalleeFrame::Disjoint)
                     || (b != 31 && before.sp_frame[usize::from(b)] != CalleeFrame::Disjoint)
                  {
                     out.sp_escaped = true;
                  }
               },
               _ if step.mem_write != MemWrite::None
                  || matches!(step.op, Op::Atomic { .. } | Op::Global { store: true, .. }) =>
               {
                  out.arg_escaped = true;
                  out.sp_escaped = true;
               },
               _ => {},
            }
         }
         if let Some((reg, by)) = step.writeback {
            out.arg[usize::from(reg)] = before.arg[usize::from(reg)].offset(by);
            out.sp_frame[usize::from(reg)] = before.sp_frame[usize::from(reg)].offset(by);
         }
         if is_trap_step(step) {
            continue;
         }
         match step.op {
            Op::Branch(dest) => {
               if idx + 1 < steps.len() {
                  changed |= in_states[idx + 1].meet_from(&out);
               }
               let &target_idx = by_addr.get(&dest)?;
               changed |= in_states[target_idx].meet_from(&out);
            },
            Op::Jump(dest) => {
               if func_range.contains(&dest) {
                  let &target_idx = by_addr.get(&dest)?;
                  changed |= in_states[target_idx].meet_from(&out);
               } else {
                  return None;
               }
            },
            Op::Ret => {},
            _ => {
               if idx + 1 < steps.len() {
                  changed |= in_states[idx + 1].meet_from(&out);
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

   let mut max_write_end: Option<isize> = None;
   for (idx, step) in steps.iter().enumerate() {
      let state = &in_states[idx];
      if !state.reachable {
         continue;
      }
      if state.arg_escaped {
         return None;
      }
      match step.mem_write {
         MemWrite::None => {
            if let Op::Atomic { base, .. } = step.op
               && (state.arg[usize::from(base)] != CalleeFrame::Disjoint
                  || state.sp_frame[usize::from(base)] != CalleeFrame::Disjoint)
            {
               return None;
            }
         },
         MemWrite::Base { base, offset, size } => {
            match state.arg[usize::from(base)] {
               CalleeFrame::Disjoint => {},
               CalleeFrame::Stack(_, hi) => {
                  let end = hi.checked_add(offset)?.checked_add(isize::from(size))?;
                  max_write_end = Some(max_write_end.map_or(end, |prev| prev.max(end)));
               },
               CalleeFrame::MayAliasStack | CalleeFrame::Unset => return None,
            }
            match state.sp_frame[usize::from(base)] {
               CalleeFrame::Disjoint => {},
               CalleeFrame::Stack(_, hi) => {
                  let end = hi.checked_add(offset)?.checked_add(isize::from(size))?;
                  if end > 0 {
                     return None;
                  }
               },
               CalleeFrame::MayAliasStack | CalleeFrame::Unset => return None,
            }
         },
         MemWrite::Unknown => return None,
      }
   }
   Some(max_write_end.map_or(ArgWriteBound::ReadOnly, ArgWriteBound::Bounded))
}

/// Bounds how many bytes of a caller's outgoing stack-argument area (above
/// `[caller_sp + 0x20]` on Win64, or `[caller_sp + 0]` on `SysV` / `AArch64`)
/// `target` or its tail-called callees may read or overwrite.
pub(super) fn callee_stack_arg_bytes(ix: &Index<'_>, target: usize) -> Option<isize> {
   match ix.isa {
      Isa::X86_64 { win64 } => x86_callee_stack_arg_bytes(ix, target, win64, false),
      Isa::Aarch64 => arm64_callee_stack_arg_bytes(ix, target),
      Isa::Thumb2 => None,
   }
}

/// Variant of [`callee_stack_arg_bytes`] for [`crate::locate::channel::toolbar_is_div`],
/// using the same distinct-local-allocation model as `channel::slot_escaped` so
/// `Element::into_any` wrappers that pass a local struct to a read-only
/// `AnyElement::new` constructor (spilling its pointer in an unescaped local
/// slot) still prove a zero outgoing stack-argument bound.
pub(super) fn toolbar_callee_stack_arg_bytes(ix: &Index<'_>, target: usize) -> Option<isize> {
   match ix.isa {
      Isa::X86_64 { win64 } => x86_callee_stack_arg_bytes(ix, target, win64, true),
      Isa::Aarch64 => arm64_callee_stack_arg_bytes(ix, target),
      Isa::Thumb2 => None,
   }
}

#[cfg(test)]
fn win64_callee_stack_arg_bytes(ix: &Index<'_>, target: usize) -> Option<isize> {
   x86_callee_stack_arg_bytes(ix, target, true, false)
}

#[expect(
   clippy::too_many_lines,
   reason = "CFG frame-range walk over x86-64 callee memory operands and tail jumps"
)]
fn x86_callee_stack_arg_bytes(
   ix: &Index<'_>,
   target: usize,
   win64: bool,
   allow_spilled_ro_arg: bool,
) -> Option<isize> {
   use iced_x86::{
      OpAccess,
      OpKind,
      Register,
   };

   const MAX_HOPS: usize = 4;
   const MAX_PASSES: usize = 32;
   const MAX_FUNC_SIZE: usize = 0x1000;
   let sp = ix.isa.sp();
   let caller_saved = ix.isa.caller_saved();
   let entry_arg_base: isize = if win64 { 0x28 } else { 0x8 };
   let arg_count: usize = if win64 { 4 } else { 6 };
   let mut visited = BTreeSet::new();
   let mut work = vec![target];
   let mut max_caller_end: isize = entry_arg_base;
   let mut factory = iced_x86::InstructionInfoFactory::new();

   while let Some(addr) = work.pop() {
      if !visited.insert(addr) || visited.len() > MAX_HOPS {
         return None;
      }
      let func = ix.func(addr).ok()?;
      if func.size() > MAX_FUNC_SIZE {
         return None;
      }
      let steps = op::decode_unrebased(ix.image, ix.isa, func.start, func.end);
      if steps.is_empty() || steps.iter().any(flow::jumps_away) {
         return None;
      }
      let mut by_addr = HashMap::with_capacity(steps.len());
      for (idx, step) in steps.iter().enumerate() {
         by_addr.insert(step.at, idx);
      }
      let func_range = func.start..func.end;
      let mut in_states = vec![CalleeFrameState::unreachable(); steps.len()];
      in_states[0] = CalleeFrameState::entry(sp);
      let mut child_bound_cache: HashMap<(usize, usize, Option<usize>), Option<ArgWriteBound>> =
         HashMap::new();
      let mut converged = false;
      for _ in 0..MAX_PASSES {
         let mut changed = false;
         for (idx, step) in steps.iter().enumerate() {
            if !in_states[idx].reachable {
               continue;
            }
            let before = in_states[idx];
            let mut out = before;
            if flow::calls(step) {
               let mut returned_may_alias = false;
               let clobbers = if is_verified_chkstk(ix, &steps, idx) {
                  chkstk_clobbers(ix.isa)
               } else {
                  let sub_len = ix
                     .isa
                     .arg(2)
                     .and_then(|r| before.imms[usize::from(r)])
                     .and_then(|v| usize::try_from(v).ok());
                  let mut seen_regs = 0u32;
                  for aidx in 0..arg_count {
                     let Some(reg) = ix.isa.arg(aidx) else {
                        continue;
                     };
                     seen_regs |= 1u32 << reg;
                     match before.frames[usize::from(reg)] {
                        CalleeFrame::Disjoint => {},
                        CalleeFrame::Stack(_, _) => {
                           let bounded = if let Op::Call(child) = step.op {
                              (*child_bound_cache
                                 .entry((child, aidx, sub_len))
                                 .or_insert_with(|| {
                                    x86_callee_arg_write_bound(
                                       ix,
                                       child,
                                       win64,
                                       aidx,
                                       sub_len,
                                       2,
                                       allow_spilled_ro_arg,
                                    )
                                 }))
                              .is_some()
                           } else {
                              false
                           };
                           if bounded {
                              returned_may_alias = true;
                           } else {
                              out.stack_escaped = true;
                           }
                        },
                        CalleeFrame::MayAliasStack | CalleeFrame::Unset => {
                           out.stack_escaped = true;
                        },
                     }
                  }
                  let sret = ix.isa.sret();
                  if seen_regs & (1u32 << sret) == 0
                     && before.frames[usize::from(sret)] != CalleeFrame::Disjoint
                  {
                     out.stack_escaped = true;
                  }
                  caller_saved
               };
               let clobber_val = if out.stack_escaped {
                  CalleeFrame::MayAliasStack
               } else {
                  CalleeFrame::Disjoint
               };
               for r in 0..32usize {
                  if clobbers & (1 << r) != 0 {
                     out.frames[r] = clobber_val;
                     out.imms[r] = None;
                  }
               }
               if returned_may_alias {
                  out.frames[usize::from(ix.isa.ret())] = CalleeFrame::MayAliasStack;
               }
            } else {
               let code = ix.image.read(step.at, usize::from(step.len))?;
               let insn = Decoder::with_ip(64, code, step.at as u64, 0).decode();
               let info = factory.info(&insn);
               let mut writes_mem = false;
               let mut reads_mem = false;
               let mut mem_addr_mask = 0u32;
               for used in info.used_memory() {
                  if matches!(
                     used.access(),
                     OpAccess::Write
                        | OpAccess::ReadWrite
                        | OpAccess::CondWrite
                        | OpAccess::ReadCondWrite
                  ) {
                     writes_mem = true;
                  }
                  if matches!(
                     used.access(),
                     OpAccess::Read
                        | OpAccess::ReadWrite
                        | OpAccess::CondRead
                        | OpAccess::ReadCondWrite
                  ) {
                     reads_mem = true;
                  }
                  if used.base().full_register().is_gpr64() {
                     mem_addr_mask |= 1u32 << used.base().full_register().number();
                  }
                  if used.index().full_register().is_gpr64() {
                     mem_addr_mask |= 1u32 << used.index().full_register().number();
                  }
               }
               let mut reg_ops = 0u32;
               for i in 0..insn.op_count() {
                  if insn.op_kind(i) == OpKind::Register
                     && insn.op_register(i).full_register().is_gpr64()
                  {
                     reg_ops |= 1u32 << insn.op_register(i).full_register().number();
                  }
               }
               let is_lea = insn.mnemonic() == Mnemonic::Lea;
               let mut reads_non_disjoint = false;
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
                     if !only_addr && before.frames[r] != CalleeFrame::Disjoint {
                        reads_non_disjoint = true;
                     }
                  }
               }
               let zero_idiom = matches!(insn.mnemonic(), Mnemonic::Xor | Mnemonic::Sub)
                  && insn.op0_kind() == OpKind::Register
                  && insn.op1_kind() == OpKind::Register
                  && insn.op0_register() == insn.op1_register()
                  && (insn.op0_register().is_gpr32() || insn.op0_register().is_gpr64());
               let default_written = if zero_idiom {
                  CalleeFrame::Disjoint
               } else if reads_non_disjoint || (reads_mem && before.stack_escaped) {
                  CalleeFrame::MayAliasStack
               } else {
                  CalleeFrame::Disjoint
               };
               for reg in 0..32usize {
                  if step.writes & (1 << reg) != 0 {
                     out.frames[reg] = default_written;
                     out.imms[reg] = if zero_idiom { Some(0) } else { None };
                  }
               }
               match step.op {
                  Op::Move { dst, src } if !step.narrow => {
                     out.frames[usize::from(dst)] = before.frames[usize::from(src)];
                     out.imms[usize::from(dst)] = before.imms[usize::from(src)];
                  },
                  Op::Offset { reg, base, offset } if !step.narrow => {
                     out.frames[usize::from(reg)] = before.frames[usize::from(base)].offset(offset);
                  },
                  Op::Addr { reg, .. } => {
                     out.frames[usize::from(reg)] = CalleeFrame::Disjoint;
                  },
                  Op::Imm { reg, value } if !step.narrow => {
                     out.frames[usize::from(reg)] = CalleeFrame::Disjoint;
                     out.imms[usize::from(reg)] = Some(value);
                  },
                  Op::Load { reg, .. } => {
                     out.frames[usize::from(reg)] = if before.stack_escaped {
                        CalleeFrame::MayAliasStack
                     } else {
                        CalleeFrame::Disjoint
                     };
                  },
                  Op::LoadPair { regs: [a, b], .. } => {
                     let val = if before.stack_escaped {
                        CalleeFrame::MayAliasStack
                     } else {
                        CalleeFrame::Disjoint
                     };
                     out.frames[usize::from(a)] = val;
                     out.frames[usize::from(b)] = val;
                  },
                  Op::Store { value, .. } => {
                     if let Value::Reg(src) = value
                        && before.frames[usize::from(src)] != CalleeFrame::Disjoint
                     {
                        out.stack_escaped = true;
                     }
                  },
                  Op::StorePair { values: [a, b], .. } => {
                     if before.frames[usize::from(a)] != CalleeFrame::Disjoint
                        || before.frames[usize::from(b)] != CalleeFrame::Disjoint
                     {
                        out.stack_escaped = true;
                     }
                  },
                  _ if writes_mem && reads_non_disjoint => {
                     out.stack_escaped = true;
                  },
                  _ => {},
               }
            }
            if let Some((reg, by)) = step.writeback {
               out.frames[usize::from(reg)] = before.frames[usize::from(reg)].offset(by);
               out.imms[usize::from(reg)] = None;
            }
            match step.op {
               Op::Branch(dest) => {
                  if idx + 1 < steps.len() {
                     changed |= in_states[idx + 1].meet_from(&out);
                  }
                  let &target_idx = by_addr.get(&dest)?;
                  changed |= in_states[target_idx].meet_from(&out);
               },
               Op::Jump(dest) => {
                  if func_range.contains(&dest) {
                     let &target_idx = by_addr.get(&dest)?;
                     changed |= in_states[target_idx].meet_from(&out);
                  }
               },
               Op::Ret => {},
               _ => {
                  if idx + 1 < steps.len() {
                     changed |= in_states[idx + 1].meet_from(&out);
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
      for (idx, step) in steps.iter().enumerate() {
         let state = &in_states[idx];
         if !state.reachable {
            continue;
         }
         let frame = &state.frames;
         if let Op::Jump(dest) = step.op
            && !func_range.contains(&dest)
         {
            if state.stack_escaped || frame[usize::from(sp)] != CalleeFrame::Stack(0, 0) {
               return None;
            }
            for arg_idx in 0..arg_count {
               if let Some(arg) = ix.isa.arg(arg_idx)
                  && frame[usize::from(arg)] != CalleeFrame::Disjoint
               {
                  return None;
               }
            }
            work.push(dest);
            continue;
         }
         if let Op::Offset { reg, base, offset } = step.op
            && !step.narrow
            && reg != sp
            && let CalleeFrame::Stack(_, hi) = frame[usize::from(base)]
            && hi.checked_add(offset).is_none_or(|off| off >= entry_arg_base)
         {
            return None;
         }
         if flow::calls(step) && !is_verified_chkstk(ix, &steps, idx) {
            if state.stack_escaped
               || !matches!(frame[usize::from(sp)], CalleeFrame::Stack(_, hi) if hi <= 0)
            {
               return None;
            }
            let sub_len = ix
               .isa
               .arg(2)
               .and_then(|r| state.imms[usize::from(r)])
               .and_then(|v| usize::try_from(v).ok());
            for arg_idx in 0..arg_count {
               let Some(arg) = ix.isa.arg(arg_idx) else {
                  continue;
               };
               match frame[usize::from(arg)] {
                  CalleeFrame::Disjoint => {},
                  CalleeFrame::Stack(_, hi) => {
                     let Op::Call(child) = step.op else {
                        return None;
                     };
                     let bound = *child_bound_cache
                        .entry((child, arg_idx, sub_len))
                        .or_insert_with(|| {
                           x86_callee_arg_write_bound(
                              ix,
                              child,
                              win64,
                              arg_idx,
                              sub_len,
                              2,
                              allow_spilled_ro_arg,
                           )
                        });
                     match bound? {
                        ArgWriteBound::ReadOnly => {},
                        ArgWriteBound::Bounded(b) => {
                           let end = hi.checked_add(b)?;
                           if end > max_caller_end {
                              max_caller_end = end;
                           }
                        },
                     }
                  },
                  CalleeFrame::MayAliasStack | CalleeFrame::Unset => return None,
               }
            }
         }
         let code = ix.image.read(step.at, usize::from(step.len))?;
         let insn = Decoder::with_ip(64, code, step.at as u64, 0).decode();
         if insn.mnemonic() == Mnemonic::Lea
            && insn.memory_index() != Register::None
            && insn.memory_base().is_gpr64()
            && frame[insn.memory_base().number()] != CalleeFrame::Disjoint
         {
            return None;
         }
         for used in factory.info(&insn).used_memory() {
            if used.base() == Register::RIP
               || (used.base() == Register::None && used.index() == Register::None)
            {
               continue;
            }
            if used.base().is_gpr64() {
               let base = used.base().number();
               match frame[base] {
                  CalleeFrame::Disjoint => {
                     if used.index() != Register::None
                        && (!used.index().full_register().is_gpr64()
                           || frame[used.index().full_register().number()] != CalleeFrame::Disjoint)
                     {
                        return None;
                     }
                  },
                  CalleeFrame::Stack(_, hi) => {
                     if used.index() != Register::None {
                        return None;
                     }
                     let disp = isize::try_from(used.displacement().cast_signed()).ok()?;
                     let start = hi.checked_add(disp)?;
                     let size = isize::try_from(used.memory_size().size()).ok()?;
                     let end = start.checked_add(size)?;
                     if end > max_caller_end {
                        max_caller_end = end;
                     }
                  },
                  CalleeFrame::MayAliasStack | CalleeFrame::Unset => return None,
               }
            } else if used.base() != Register::None {
               if !used.base().full_register().is_gpr64()
                  || frame[used.base().full_register().number()] != CalleeFrame::Disjoint
               {
                  return None;
               }
            } else if used.index() != Register::None
               && (!used.index().full_register().is_gpr64()
                  || frame[used.index().full_register().number()] != CalleeFrame::Disjoint)
            {
               return None;
            }
         }
      }
   }
   Some(max_caller_end - entry_arg_base)
}

#[expect(
   clippy::too_many_lines,
   reason = "CFG frame-range walk over AArch64 callee memory writes and tail jumps"
)]
fn arm64_callee_stack_arg_bytes(ix: &Index<'_>, target: usize) -> Option<isize> {
   const MAX_HOPS: usize = 4;
   const MAX_PASSES: usize = 32;
   const MAX_FUNC_SIZE: usize = 0x1000;
   let sp = ix.isa.sp();
   let caller_saved = ix.isa.caller_saved();
   let mut visited = BTreeSet::new();
   let mut work = vec![target];
   let mut max_caller_end: isize = 0;

   while let Some(addr) = work.pop() {
      if !visited.insert(addr) || visited.len() > MAX_HOPS {
         return None;
      }
      let func = ix.func(addr).ok()?;
      if func.size() > MAX_FUNC_SIZE {
         return None;
      }
      let steps = op::decode_unrebased(ix.image, ix.isa, func.start, func.end);
      if steps.is_empty() || steps.iter().any(flow::jumps_away) {
         return None;
      }
      let mut by_addr = HashMap::with_capacity(steps.len());
      for (idx, step) in steps.iter().enumerate() {
         by_addr.insert(step.at, idx);
      }
      let func_range = func.start..func.end;
      let mut in_states = vec![CalleeFrameState::unreachable(); steps.len()];
      in_states[0] = CalleeFrameState::entry(sp);
      let mut child_bound_cache: HashMap<(usize, usize), Option<ArgWriteBound>> = HashMap::new();
      let mut converged = false;
      for _ in 0..MAX_PASSES {
         let mut changed = false;
         for (idx, step) in steps.iter().enumerate() {
            if !in_states[idx].reachable {
               continue;
            }
            let before = in_states[idx];
            let mut out = before;
            if flow::calls(step) {
               let mut returned_may_alias = false;
               let clobbers = if is_verified_chkstk(ix, &steps, idx) {
                  chkstk_clobbers(ix.isa)
               } else {
                  for reg in 0..=8usize {
                     match before.frames[reg] {
                        CalleeFrame::Disjoint => {},
                        CalleeFrame::Stack(_, _) if reg < 8 => {
                           let bounded = if let Op::Call(child) = step.op {
                              (*child_bound_cache
                                 .entry((child, reg))
                                 .or_insert_with(|| arm64_callee_arg_write_bound(ix, child, reg)))
                              .is_some()
                           } else {
                              false
                           };
                           if bounded {
                              returned_may_alias = true;
                           } else {
                              out.stack_escaped = true;
                           }
                        },
                        _ => out.stack_escaped = true,
                     }
                  }
                  caller_saved
               };
               let clobber_val = if out.stack_escaped {
                  CalleeFrame::MayAliasStack
               } else {
                  CalleeFrame::Disjoint
               };
               for reg in 0..32usize {
                  if clobbers & (1 << reg) != 0 {
                     out.frames[reg] = clobber_val;
                     out.imms[reg] = None;
                  }
               }
               if returned_may_alias {
                  out.frames[usize::from(ix.isa.ret())] = CalleeFrame::MayAliasStack;
               }
            } else {
               let default_written = CalleeFrame::MayAliasStack;
               for reg in 0..32usize {
                  if step.writes & (1 << reg) != 0 {
                     out.frames[reg] = default_written;
                     out.imms[reg] = None;
                  }
               }
               match step.op {
                  Op::Move { dst, src } if !step.narrow => {
                     out.frames[usize::from(dst)] = before.frames[usize::from(src)];
                     out.imms[usize::from(dst)] = before.imms[usize::from(src)];
                  },
                  Op::Offset { reg, base, offset } if !step.narrow => {
                     out.frames[usize::from(reg)] = before.frames[usize::from(base)].offset(offset);
                  },
                  Op::Addr { reg, .. } => {
                     out.frames[usize::from(reg)] = CalleeFrame::Disjoint;
                  },
                  Op::Imm { reg, value } if !step.narrow => {
                     out.frames[usize::from(reg)] = CalleeFrame::Disjoint;
                     out.imms[usize::from(reg)] = Some(value);
                  },
                  Op::Load { reg, .. } if reg != 31 => {
                     out.frames[usize::from(reg)] = if before.stack_escaped {
                        CalleeFrame::MayAliasStack
                     } else {
                        CalleeFrame::Disjoint
                     };
                  },
                  Op::LoadPair { regs: [a, b], .. } => {
                     let val = if before.stack_escaped {
                        CalleeFrame::MayAliasStack
                     } else {
                        CalleeFrame::Disjoint
                     };
                     if a != 31 {
                        out.frames[usize::from(a)] = val;
                     }
                     if b != 31 {
                        out.frames[usize::from(b)] = val;
                     }
                  },
                  Op::Store { value, .. } => {
                     if let Value::Reg(src) = value
                        && src != 31
                        && before.frames[usize::from(src)] != CalleeFrame::Disjoint
                     {
                        out.stack_escaped = true;
                     }
                  },
                  Op::StorePair { values: [a, b], .. } => {
                     if (a != 31 && before.frames[usize::from(a)] != CalleeFrame::Disjoint)
                        || (b != 31 && before.frames[usize::from(b)] != CalleeFrame::Disjoint)
                     {
                        out.stack_escaped = true;
                     }
                  },
                  _ if step.mem_write != MemWrite::None
                     || matches!(step.op, Op::Atomic { .. } | Op::Global { store: true, .. }) =>
                  {
                     if let Some(raw) = ix.image.read(step.at, 4) {
                        let insn_bits = u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]);
                        let rt = (insn_bits & 31) as usize;
                        if rt < 31 && before.frames[rt] != CalleeFrame::Disjoint {
                           out.stack_escaped = true;
                        }
                        if !matches!(step.op, Op::Global { store: true, .. }) {
                           let rs = ((insn_bits >> 16) & 31) as usize;
                           if rs < 31 && before.frames[rs] != CalleeFrame::Disjoint {
                              out.stack_escaped = true;
                           }
                        }
                     } else {
                        out.stack_escaped = true;
                     }
                  },
                  _ => {},
               }
            }
            if let Some((reg, by)) = step.writeback {
               out.frames[usize::from(reg)] = before.frames[usize::from(reg)].offset(by);
               out.imms[usize::from(reg)] = None;
            }
            match step.op {
               Op::Branch(dest) => {
                  if idx + 1 < steps.len() {
                     changed |= in_states[idx + 1].meet_from(&out);
                  }
                  let &target_idx = by_addr.get(&dest)?;
                  changed |= in_states[target_idx].meet_from(&out);
               },
               Op::Jump(dest) => {
                  if func_range.contains(&dest) {
                     let &target_idx = by_addr.get(&dest)?;
                     changed |= in_states[target_idx].meet_from(&out);
                  }
               },
               Op::Ret => {},
               _ => {
                  if idx + 1 < steps.len() {
                     changed |= in_states[idx + 1].meet_from(&out);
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
      for (idx, step) in steps.iter().enumerate() {
         let state = &in_states[idx];
         if !state.reachable {
            continue;
         }
         let frame = &state.frames;
         if let Op::Jump(dest) = step.op
            && !func_range.contains(&dest)
         {
            if state.stack_escaped || frame[usize::from(sp)] != CalleeFrame::Stack(0, 0) {
               return None;
            }
            if frame[..=8].iter().any(|&slot| slot != CalleeFrame::Disjoint) {
               return None;
            }
            work.push(dest);
            continue;
         }
         if let Op::Offset { reg, base, offset } = step.op
            && !step.narrow
            && reg != sp
            && let CalleeFrame::Stack(_, hi) = frame[usize::from(base)]
            && hi.checked_add(offset).is_none_or(|off| off >= 0)
         {
            return None;
         }
         if flow::calls(step) && !is_verified_chkstk(ix, &steps, idx) {
            if state.stack_escaped
               || !matches!(frame[usize::from(sp)], CalleeFrame::Stack(_, hi) if hi <= 0)
            {
               return None;
            }
            for (reg, &slot) in frame[..=8].iter().enumerate() {
               match slot {
                  CalleeFrame::Disjoint => {},
                  CalleeFrame::Stack(_, hi) if reg < 8 => {
                     let Op::Call(child) = step.op else {
                        return None;
                     };
                     let bound = *child_bound_cache
                        .entry((child, reg))
                        .or_insert_with(|| arm64_callee_arg_write_bound(ix, child, reg));
                     match bound? {
                        ArgWriteBound::ReadOnly => {},
                        ArgWriteBound::Bounded(b) => {
                           let end = hi.checked_add(b)?;
                           if end > max_caller_end {
                              max_caller_end = end;
                           }
                        },
                     }
                  },
                  _ => return None,
               }
            }
         }
         match step.mem_write {
            MemWrite::None => {
               if let Op::Atomic { base, .. } = step.op
                  && frame[usize::from(base)] != CalleeFrame::Disjoint
               {
                  return None;
               }
            },
            MemWrite::Base { base, offset, size } => {
               match frame[usize::from(base)] {
                  CalleeFrame::Disjoint => {},
                  CalleeFrame::Stack(_, hi) => {
                     let start = hi.checked_add(offset)?;
                     let end = start.checked_add(isize::from(size))?;
                     if end > max_caller_end {
                        max_caller_end = end;
                     }
                  },
                  CalleeFrame::MayAliasStack | CalleeFrame::Unset => return None,
               }
            },
            MemWrite::Unknown => return None,
         }
      }
   }
   Some(max_caller_end)
}

/// Follows the `backdrop` element in `Workspace::render_overlays` a few small
/// helpers deep (`when(..)`, `|div| ..`) to its `on_mouse_down` listener(s).
/// Every matched listener must agree on the `Dismiss` layout; when every
/// matched path resolves to a button tag, returns the full set of button tags
/// registered on `backdrop` (typically `{Left}` or `{Left, Right}`).
#[expect(clippy::too_many_lines, reason = "BFS over backdrop call paths plus agreement check")]
fn backdrop_dismiss(
   ix: &Index<'_>,
   overlay: &Func<'_>,
   div: &DivLayout,
   outlined: bool,
) -> Found<(Dismiss, Option<BTreeSet<u8>>)> {
   const REACH: usize = 0x400;
   const LEVELS: usize = 3;
   let (steps, by_addr) = flatten_unrebased_with_addr_map(ix, overlay);
   let overlay_site = |step_idx: usize| -> usize {
      by_addr
         .iter()
         .filter(|&(&addr, &idx)| (overlay.start..overlay.end).contains(&addr) && idx <= step_idx)
         .max_by_key(|&(_, &idx)| idx)
         .map_or(overlay.start, |(&addr, _)| addr)
   };
   let backdrops = steps
      .iter()
      .enumerate()
      .filter(|(_, step)| {
         matches!(step.op, Op::Addr { target, .. }
            if ix.image.read(target, 8) == Some(b"backdrop"))
      })
      .map(|(index, _)| (index, overlay_site(index)))
      .collect::<Vec<_>>();
   let (backdrop_idx, backdrop) = one("backdrop load in render_overlays", &backdrops)?;
   let mut frontier = Vec::new();
   let mut site_in_overlay = backdrop;
   for (index, step) in steps.iter().enumerate().skip(backdrop_idx) {
      if (overlay.start..overlay.end).contains(&step.at) {
         site_in_overlay = step.at;
      }
      if site_in_overlay >= backdrop + REACH {
         break;
      }
      if let Op::Call(callee) = step.op {
         frontier.push(vec![CallEdge {
            caller: overlay.start,
            index,
            callee,
         }]);
      }
   }
   let mut matches = Vec::<(Dismiss, Vec<CallEdge>)>::new();
   for _ in 0..LEVELS {
      let mut next = Vec::new();
      for path in frontier {
         let Some(&last) = path.last() else {
            continue;
         };
         let Ok(func) = ix.func(last.callee) else {
            continue;
         };
         if func.size() > REACH {
            continue;
         }
         if let Some(found) = on_mouse_down(ix, &func, div.interactivity_size, outlined) {
            matches.push((found, path));
            continue;
         }
         let (helper_steps, _) = flatten_unrebased_with_addr_map(ix, &func);
         for (index, step) in helper_steps.into_iter().enumerate() {
            let child = match step.op {
               Op::Call(callee) => callee,
               Op::Jump(callee) if !(func.start..func.end).contains(&callee) => callee,
               _ => continue,
            };
            if path
               .iter()
               .any(|edge| edge.caller == child || edge.callee == child)
            {
               continue;
            }
            let mut deeper = path.clone();
            deeper.push(CallEdge {
               caller: last.callee,
               index,
               callee: child,
            });
            next.push(deeper);
         }
      }
      frontier = next;
   }
   let Some(&(mut found, _)) = matches.first() else {
      return Err("backdrop on_mouse_down not found".to_owned());
   };
   let agrees = matches.iter().all(|(other, _)| {
      other.mouse_down_listeners == found.mouse_down_listeners
         && other.listener_push == found.listener_push
         && other.hitbox_is_hovered == found.hitbox_is_hovered
         && other.propagate_event == found.propagate_event
   });
   if !agrees {
      return Err(format!(
         "{} conflicting backdrop on_mouse_down matches",
         matches.len()
      ));
   }
   let button_offsets = matches
      .iter()
      .map(|(other, _)| other.button.map(|btn| btn.offset))
      .collect::<BTreeSet<_>>();
   if button_offsets.len() != 1 {
      // Native dismissal fields agree; disable only button-tag classification
      // when secondary matches disagree on the event button offset.
      found.button = None;
      return Ok((found, None));
   }
   let tags = found.button.and_then(|btn| {
      let mut resolved = BTreeSet::new();
      for (_, path) in &matches {
         resolved.insert(resolve_path_button_tag(ix, path, btn.offset)?);
      }
      Some(resolved)
   });
   Ok((found, tags))
}

/// Whether `step` is an unconditional trap instruction (`ud2`, `int3`, or
/// `AArch64` `brk`) that terminates execution without returning.
const fn is_trap_step(step: &Step) -> bool {
   match step.native {
      Native::X86(Mnemonic::Ud2 | Mnemonic::Int3) => true,
      Native::Arm64(Insn::Other(word)) => word & 0xFFE0_001F == 0xD420_0000,
      _ => false,
   }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum CaptureObj {
   EntryArg(u8),
   Call(usize),
}

#[derive(Clone, PartialEq, Eq)]
struct CaptureState {
   reachable:     bool,
   stack_escaped: bool,
   self_regs:     u32,
   frame:         [ModalFramePtr; 32],
   reg_byte:      [Option<usize>; 32],
   xmm_byte:      [Option<usize>; 32],
   reg_addr:      [Option<usize>; 32],
   reg_obj:       [Option<CaptureObj>; 32],
   slot_obj:      BTreeMap<isize, CaptureObj>,
   stack_bytes:   BTreeSet<isize>,
   obj_bytes:     BTreeMap<CaptureObj, BTreeSet<isize>>,
}

impl CaptureState {
   const fn unreachable() -> Self {
      Self {
         reachable:     false,
         stack_escaped: false,
         self_regs:     0,
         frame:         [ModalFramePtr::Unset; 32],
         reg_byte:      [None; 32],
         xmm_byte:      [None; 32],
         reg_addr:      [None; 32],
         reg_obj:       [None; 32],
         slot_obj:      BTreeMap::new(),
         stack_bytes:   BTreeSet::new(),
         obj_bytes:     BTreeMap::new(),
      }
   }

   fn entry(isa: Isa, param: Reg) -> Self {
      let mut reg_byte = [None; 32];
      reg_byte[usize::from(param)] = Some(0);
      let mut reg_obj = [None; 32];
      let mut obj_bytes = BTreeMap::new();
      for idx in 0..4u8 {
         if let Some(arg) = isa.arg(usize::from(idx)) {
            let obj = CaptureObj::EntryArg(idx);
            reg_obj[usize::from(arg)] = Some(obj);
            obj_bytes.insert(obj, BTreeSet::new());
         }
      }
      Self {
         reachable: true,
         stack_escaped: false,
         self_regs: isa.arg(0).map_or(0, |reg| 1u32 << reg),
         frame: entry_frame_ptrs(isa),
         reg_byte,
         xmm_byte: [None; 32],
         reg_addr: [None; 32],
         reg_obj,
         slot_obj: BTreeMap::new(),
         stack_bytes: BTreeSet::new(),
         obj_bytes,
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
      let mut changed = if !self.stack_escaped && other.stack_escaped {
         self.stack_escaped = true;
         true
      } else {
         false
      };
      let next_self = self.self_regs & other.self_regs;
      if next_self != self.self_regs {
         self.self_regs = next_self;
         changed = true;
      }
      for (dst, &src) in self.frame.iter_mut().zip(&other.frame) {
         let joined = dst.meet(src);
         if joined != *dst {
            *dst = joined;
            changed = true;
         }
      }
      for (dst, &src) in self.reg_byte.iter_mut().zip(&other.reg_byte) {
         if *dst != src && dst.is_some() {
            *dst = None;
            changed = true;
         }
      }
      for (dst, &src) in self.xmm_byte.iter_mut().zip(&other.xmm_byte) {
         if *dst != src && dst.is_some() {
            *dst = None;
            changed = true;
         }
      }
      for (dst, &src) in self.reg_addr.iter_mut().zip(&other.reg_addr) {
         if *dst != src && dst.is_some() {
            *dst = None;
            changed = true;
         }
      }
      for (dst, &src) in self.reg_obj.iter_mut().zip(&other.reg_obj) {
         if *dst != src && dst.is_some() {
            *dst = None;
            changed = true;
         }
      }
      let before_slot_obj = self.slot_obj.len();
      self
         .slot_obj
         .retain(|k, v| other.slot_obj.get(k) == Some(v));
      if self.slot_obj.len() != before_slot_obj {
         changed = true;
      }
      let before_stack = self.stack_bytes.len();
      self.stack_bytes.retain(|k| other.stack_bytes.contains(k));
      if self.stack_bytes.len() != before_stack {
         changed = true;
      }
      self.obj_bytes.retain(|obj, bytes| {
         let Some(other_bytes) = other.obj_bytes.get(obj) else {
            changed = true;
            return false;
         };
         let before = bytes.len();
         bytes.retain(|b| other_bytes.contains(b));
         if bytes.len() != before {
            changed = true;
         }
         true
      });
      changed
   }

   fn invalidate_stack_range(&mut self, start: isize, len: isize) {
      let Some(end) = start.checked_add(len) else {
         self.stack_bytes.clear();
         self.slot_obj.clear();
         return;
      };
      self.stack_bytes.retain(|&b| b < start || b >= end);
      self.slot_obj.retain(|&slot, _| {
         slot
            .checked_add(8)
            .is_some_and(|slot_end| slot_end <= start || slot >= end)
      });
   }
}

/// Byte offsets inside the boxed closure passed as `arg(1)` to `listener_push`
/// into which `steps` stores the entry `param` byte on every reaching path
/// (directly, through a callee-saved register, or via a stack temporary copied
/// into the box by a wider integer or SIMD store).
#[expect(
   clippy::too_many_lines,
   reason = "fixed-point CFG MUST-dataflow tracking exact param byte provenance across GPRs, stack spills, and XMM copies"
)]
fn captured_button_offsets(
   ix: &Index<'_>,
   func: &Func<'_>,
   steps: &[Step],
   by_addr: &HashMap<usize, usize>,
   param: Reg,
   phase: Reg,
   vtable: usize,
) -> Vec<isize> {
   const MAX_PASSES: usize = 64;
   if steps.is_empty() || steps.iter().any(flow::jumps_away) {
      return Vec::new();
   }
   let Some(data_arg) = ix.isa.arg(1) else {
      return Vec::new();
   };
   let isa = ix.isa;
   let caller_saved = isa.caller_saved();
   let ret = isa.ret();
   let sp = isa.sp();
   let func_range = func.start..func.end;
   let mut in_states = vec![CaptureState::unreachable(); steps.len()];
   in_states[0] = CaptureState::entry(isa, param);
   let mut vec_info_factory = iced_x86::InstructionInfoFactory::new();
   let mut stack_arg_cache: HashMap<usize, Option<isize>> = HashMap::new();

   let mut converged = false;
   for _ in 0..MAX_PASSES {
      let mut changed = false;
      for (at, step) in steps.iter().enumerate() {
         if !in_states[at].reachable {
            continue;
         }
         let before = in_states[at].clone();
         let mut out = before.clone();

         if flow::calls(step) {
            if is_verified_chkstk(ix, steps, at) {
               let clobbers = chkstk_clobbers(isa);
               out.self_regs &= !clobbers;
               for idx in 0..32 {
                  if clobbers & (1 << idx) != 0 {
                     out.reg_byte[idx] = None;
                     out.reg_addr[idx] = None;
                     out.reg_obj[idx] = None;
                     out.frame[idx] = ModalFramePtr::MayAliasStack;
                  }
               }
               if let ModalFramePtr::Stack(sp_off) = before.frame[usize::from(sp)] {
                  out.stack_bytes.retain(|&b| b >= sp_off);
                  out.slot_obj.retain(|&slot, _| slot >= sp_off);
               } else {
                  out.stack_bytes.clear();
                  out.slot_obj.clear();
               }
            } else {
               let is_push = before.reg_addr[usize::from(phase)] == Some(vtable);
               out.self_regs &= !caller_saved;
               for idx in 0..32 {
                  if caller_saved & (1 << idx) != 0 {
                     out.reg_byte[idx] = None;
                     out.reg_addr[idx] = None;
                     out.reg_obj[idx] = None;
                  }
               }
               match isa {
                  Isa::X86_64 { win64: true } => {
                     out.xmm_byte[..6].fill(None);
                     out.xmm_byte[16..].fill(None);
                  },
                  _ => out.xmm_byte.fill(None),
               }
               let mut passes_stack = false;
               for reg in (0..4)
                  .filter_map(|i| isa.arg(i))
                  .chain(std::iter::once(isa.sret()))
               {
                  match before.frame[usize::from(reg)] {
                     ModalFramePtr::Stack(_)
                     | ModalFramePtr::MayAliasStack
                     | ModalFramePtr::Unset => {
                        passes_stack = true;
                        out.stack_bytes.clear();
                        out.slot_obj.clear();
                     },
                     ModalFramePtr::Disjoint => {},
                  }
                  if !is_push && let Some(obj) = before.reg_obj[usize::from(reg)] {
                     out.obj_bytes.remove(&obj);
                  }
               }
               if passes_stack {
                  out.stack_escaped = true;
               }
               if !before.stack_escaped && !passes_stack {
                  for idx in 0..32 {
                     if caller_saved & (1 << idx) != 0 {
                        out.frame[idx] = ModalFramePtr::Disjoint;
                     }
                  }
               } else {
                  clear_modal_frame_regs(&mut out.frame, caller_saved);
               }
               if !out.stack_bytes.is_empty() || !out.slot_obj.is_empty() {
                  if let ModalFramePtr::Stack(sp_off) = before.frame[usize::from(sp)] {
                     let home = if matches!(isa, Isa::X86_64 { win64: true }) {
                        0x20
                     } else {
                        0
                     };
                     let min_safe = match step.op {
                        Op::Call(callee) => {
                           (*stack_arg_cache
                              .entry(callee)
                              .or_insert_with(|| callee_stack_arg_bytes(ix, callee)))
                           .and_then(|arg_bytes| sp_off.checked_add(home)?.checked_add(arg_bytes))
                        },
                        _ => None,
                     };
                     if let Some(min_safe) = min_safe {
                        out.stack_bytes.retain(|&b| b >= min_safe);
                        out.slot_obj.retain(|&slot, _| slot >= min_safe);
                     } else {
                        out.stack_bytes.clear();
                        out.slot_obj.clear();
                     }
                  } else {
                     out.stack_bytes.clear();
                     out.slot_obj.clear();
                  }
               }
               if !is_push {
                  let obj = CaptureObj::Call(at);
                  out.reg_obj[usize::from(ret)] = Some(obj);
                  out.obj_bytes.insert(obj, BTreeSet::new());
               }
            }
         } else {
            for idx in 0..32 {
               if step.writes & (1 << idx) != 0 {
                  out.reg_byte[idx] = None;
                  out.reg_addr[idx] = None;
                  out.reg_obj[idx] = None;
                  out.frame[idx] = ModalFramePtr::MayAliasStack;
               }
            }
            let mut handled_mem_write = false;
            match step.op {
               Op::Addr { reg, target } => {
                  out.frame[usize::from(reg)] = ModalFramePtr::Disjoint;
                  out.reg_addr[usize::from(reg)] = Some(target);
               },
               Op::Imm { reg, .. } if !step.narrow => {
                  out.frame[usize::from(reg)] = ModalFramePtr::Disjoint;
               },
               Op::Move { dst, src } => {
                  let byte_ok = if !step.narrow {
                     before.reg_byte[usize::from(src)]
                  } else if matches!(isa, Isa::X86_64 { .. }) {
                     ix.image
                        .read(step.at, usize::from(step.len))
                        .and_then(|code| {
                           let insn = Decoder::with_ip(64, code, step.at as u64, 0).decode();
                           if insn.op0_kind() == iced_x86::OpKind::Register
                              && insn.op1_kind() == iced_x86::OpKind::Register
                           {
                              let op0 = insn.op0_register();
                              let op1 = insn.op1_register();
                              let max_off = if x86_is_low_gpr8(op0) && x86_is_low_gpr8(op1) {
                                 Some(1usize)
                              } else if op0.is_gpr16() && op1.is_gpr16() {
                                 Some(2)
                              } else if op0.is_gpr32() && op1.is_gpr32() {
                                 Some(4)
                              } else {
                                 None
                              };
                              max_off.and_then(|lim| {
                                 before.reg_byte[usize::from(src)].filter(|&off| off < lim)
                              })
                           } else {
                              None
                           }
                        })
                  } else {
                     before.reg_byte[usize::from(src)].filter(|&off| off < 4)
                  };
                  out.reg_byte[usize::from(dst)] = byte_ok;
                  if !step.narrow {
                     out.frame[usize::from(dst)] = before.frame[usize::from(src)];
                     out.reg_addr[usize::from(dst)] = before.reg_addr[usize::from(src)];
                     out.reg_obj[usize::from(dst)] = before.reg_obj[usize::from(src)];
                  }
               },
               Op::Offset { reg, base, offset } if !step.narrow => {
                  out.frame[usize::from(reg)] = before.frame[usize::from(base)].offset(offset);
                  if offset == 0 {
                     out.reg_addr[usize::from(reg)] = before.reg_addr[usize::from(base)];
                     out.reg_obj[usize::from(reg)] = before.reg_obj[usize::from(base)];
                  }
               },
               Op::Load {
                  reg,
                  base,
                  offset,
                  size,
               } => {
                  if isa != Isa::Aarch64 || reg != 31 {
                     if !before.stack_escaped {
                        out.frame[usize::from(reg)] = ModalFramePtr::Disjoint;
                     }
                     if let ModalFramePtr::Stack(base_off) = before.frame[usize::from(base)]
                        && let Some(slot) = base_off.checked_add(offset)
                     {
                        let low_dst = !matches!(isa, Isa::X86_64 { .. })
                           || size != 1
                           || ix.image.read(step.at, usize::from(step.len)).is_some_and(|code| {
                              let insn = Decoder::with_ip(
                                 64,
                                 code,
                                 step.at as u64,
                                 iced_x86::DecoderOptions::NONE,
                              )
                              .decode();
                              insn.op0_kind() == iced_x86::OpKind::Register
                                 && x86_is_low_gpr(insn.op0_register())
                           });
                        if low_dst
                           && let Some(end) = slot.checked_add(isize::from(size))
                           && let Some(&hit) = before.stack_bytes.range(slot..end).next()
                           && let Ok(rel) = usize::try_from(hit - slot)
                        {
                           out.reg_byte[usize::from(reg)] = Some(rel);
                        }
                        if size == 8 {
                           out.reg_obj[usize::from(reg)] = before.slot_obj.get(&slot).copied();
                        }
                     }
                  }
               },
               Op::LoadPair {
                  regs: [first, second],
                  base,
                  offset,
                  size,
               } => {
                  if !before.stack_escaped {
                     if isa != Isa::Aarch64 || first != 31 {
                        out.frame[usize::from(first)] = ModalFramePtr::Disjoint;
                     }
                     if isa != Isa::Aarch64 || second != 31 {
                        out.frame[usize::from(second)] = ModalFramePtr::Disjoint;
                     }
                  }
                  if let ModalFramePtr::Stack(base_off) = before.frame[usize::from(base)]
                     && let Some(slot) = base_off.checked_add(offset)
                  {
                     let step_len = isize::from(size);
                     if isa != Isa::Aarch64 || first != 31 {
                        if let Some(end) = slot.checked_add(step_len)
                           && let Some(&hit) = before.stack_bytes.range(slot..end).next()
                           && let Ok(rel) = usize::try_from(hit - slot)
                        {
                           out.reg_byte[usize::from(first)] = Some(rel);
                        }
                        if size == 8 {
                           out.reg_obj[usize::from(first)] = before.slot_obj.get(&slot).copied();
                        }
                     }
                     if (isa != Isa::Aarch64 || second != 31)
                        && let Some(next_slot) = slot.checked_add(step_len)
                     {
                        if let Some(end) = next_slot.checked_add(step_len)
                           && let Some(&hit) = before.stack_bytes.range(next_slot..end).next()
                           && let Ok(rel) = usize::try_from(hit - next_slot)
                        {
                           out.reg_byte[usize::from(second)] = Some(rel);
                        }
                        if size == 8 {
                           out.reg_obj[usize::from(second)] =
                              before.slot_obj.get(&next_slot).copied();
                        }
                     }
                  }
               },
               Op::Store {
                  value,
                  base,
                  offset,
                  size,
               } => {
                  if let Value::Reg(src) = value
                     && (isa != Isa::Aarch64 || src != 31)
                     && before.frame[usize::from(src)] != ModalFramePtr::Disjoint
                     && !matches!(before.frame[usize::from(base)], ModalFramePtr::Stack(_))
                  {
                     out.stack_escaped = true;
                  }
                  let src_off = match value {
                     Value::Reg(src) if isa != Isa::Aarch64 || src != 31 => {
                        let lane_ok = if matches!(isa, Isa::X86_64 { .. }) && size == 1 {
                           ix.image
                              .read(step.at, usize::from(step.len))
                              .is_some_and(|code| {
                                 use iced_x86::{
                                    DecoderOptions,
                                    OpKind,
                                 };
                                 let insn = Decoder::with_ip(
                                    64,
                                    code,
                                    step.at as u64,
                                    DecoderOptions::NONE,
                                 )
                                 .decode();
                                 insn.op1_kind() == OpKind::Register
                                    && x86_is_low_gpr8(insn.op1_register())
                              })
                        } else {
                           true
                        };
                        lane_ok
                           .then(|| {
                              before.reg_byte[usize::from(src)]
                                 .filter(|&off| off < usize::from(size))
                           })
                           .flatten()
                     },
                     _ => None,
                  };
                  let len = isize::from(size);
                  if let ModalFramePtr::Stack(base_off) = before.frame[usize::from(base)]
                     && let Some(slot) = base_off.checked_add(offset)
                  {
                     handled_mem_write = true;
                     out.invalidate_stack_range(slot, len);
                     if let Some(rel) = src_off
                        && let Ok(rel_isize) = isize::try_from(rel)
                        && let Some(target) = slot.checked_add(rel_isize)
                     {
                        out.stack_bytes.insert(target);
                     }
                     if size == 8
                        && let Value::Reg(src) = value
                        && let Some(obj) = before.reg_obj[usize::from(src)]
                     {
                        out.slot_obj.insert(slot, obj);
                     }
                  } else if let Some(obj) = before.reg_obj[usize::from(base)]
                     && let Some(end) = offset.checked_add(len)
                  {
                     handled_mem_write = true;
                     if let Some(bytes) = out.obj_bytes.get_mut(&obj) {
                        bytes.retain(|&existing| existing < offset || existing >= end);
                        if let Some(rel) = src_off
                           && let Ok(rel_isize) = isize::try_from(rel)
                           && let Some(target) = offset.checked_add(rel_isize)
                        {
                           bytes.insert(target);
                        }
                     }
                  } else if before.self_regs & (1 << base) != 0 {
                     handled_mem_write = true;
                  }
               },
               Op::StorePair {
                  values: [first, second],
                  base,
                  offset,
                  size,
               } => {
                  if !matches!(before.frame[usize::from(base)], ModalFramePtr::Stack(_))
                     && (((isa != Isa::Aarch64 || first != 31)
                        && before.frame[usize::from(first)] != ModalFramePtr::Disjoint)
                        || ((isa != Isa::Aarch64 || second != 31)
                           && before.frame[usize::from(second)] != ModalFramePtr::Disjoint))
                  {
                     out.stack_escaped = true;
                  }
                  let step_len = isize::from(size);
                  let total = step_len.saturating_mul(2);
                  let first_off =
                     before.reg_byte[usize::from(first)].filter(|&off| off < usize::from(size));
                  let second_off = before.reg_byte[usize::from(second)]
                     .filter(|&off| off < usize::from(size))
                     .map(|off| off + usize::from(size));
                  if let ModalFramePtr::Stack(base_off) = before.frame[usize::from(base)]
                     && let Some(slot) = base_off.checked_add(offset)
                  {
                     handled_mem_write = true;
                     out.invalidate_stack_range(slot, total);
                     for rel in first_off.into_iter().chain(second_off) {
                        if let Ok(rel_isize) = isize::try_from(rel)
                           && let Some(target) = slot.checked_add(rel_isize)
                        {
                           out.stack_bytes.insert(target);
                        }
                     }
                     if size == 8 {
                        if let Some(obj) = before.reg_obj[usize::from(first)] {
                           out.slot_obj.insert(slot, obj);
                        }
                        if let Some(next_slot) = slot.checked_add(8)
                           && let Some(obj) = before.reg_obj[usize::from(second)]
                        {
                           out.slot_obj.insert(next_slot, obj);
                        }
                     }
                  } else if let Some(obj) = before.reg_obj[usize::from(base)]
                     && let Some(end) = offset.checked_add(total)
                  {
                     handled_mem_write = true;
                     if let Some(bytes) = out.obj_bytes.get_mut(&obj) {
                        bytes.retain(|&existing| existing < offset || existing >= end);
                        for rel in first_off.into_iter().chain(second_off) {
                           if let Ok(rel_isize) = isize::try_from(rel)
                              && let Some(target) = offset.checked_add(rel_isize)
                           {
                              bytes.insert(target);
                           }
                        }
                     }
                  } else if before.self_regs & (1 << base) != 0 {
                     handled_mem_write = true;
                  }
               },
               Op::Other if matches!(isa, Isa::X86_64 { .. }) => {
                  if let Some(code) = ix.image.read(step.at, usize::from(step.len)) {
                     use iced_x86::{
                        DecoderOptions,
                        OpAccess,
                        OpKind,
                        Register,
                     };
                     let insn =
                        Decoder::with_ip(64, code, step.at as u64, DecoderOptions::NONE).decode();
                     for used in vec_info_factory.info(&insn).used_registers() {
                        if matches!(
                           used.access(),
                           OpAccess::Write
                              | OpAccess::CondWrite
                              | OpAccess::ReadWrite
                              | OpAccess::ReadCondWrite
                        ) && used.register().is_vector_register()
                           && let Some(slot) = out.xmm_byte.get_mut(used.register().number())
                        {
                           *slot = None;
                        }
                     }
                     let is_vec_move = matches!(
                        insn.mnemonic(),
                        Mnemonic::Movaps
                           | Mnemonic::Movups
                           | Mnemonic::Movdqa
                           | Mnemonic::Movdqu
                           | Mnemonic::Vmovaps
                           | Mnemonic::Vmovups
                           | Mnemonic::Vmovdqa
                           | Mnemonic::Vmovdqu
                     );
                     if is_vec_move
                        && insn.op0_kind() == OpKind::Register
                        && insn.op0_register().is_xmm()
                     {
                        let dst = insn.op0_register().number();
                        out.xmm_byte[dst] = match insn.op1_kind() {
                           OpKind::Register if insn.op1_register().is_xmm() => {
                              before.xmm_byte[insn.op1_register().number()]
                           },
                           OpKind::Memory
                              if insn.memory_index() == Register::None
                                 && insn.memory_base().is_gpr64() =>
                           {
                              let base = insn.memory_base().number();
                              let size = isize::try_from(insn.memory_size().size()).unwrap_or(0);
                              if let ModalFramePtr::Stack(base_off) = before.frame[base]
                                 && let Ok(disp) =
                                    isize::try_from(insn.memory_displacement64().cast_signed())
                                 && let Some(slot) = base_off.checked_add(disp)
                                 && let Some(end) = slot.checked_add(size)
                                 && let Some(&hit) = before.stack_bytes.range(slot..end).next()
                              {
                                 usize::try_from(hit - slot).ok()
                              } else {
                                 None
                              }
                           },
                           _ => None,
                        };
                     } else if is_vec_move
                        && insn.op0_kind() == OpKind::Memory
                        && insn.op1_kind() == OpKind::Register
                        && insn.op1_register().is_xmm()
                        && insn.memory_index() == Register::None
                        && insn.memory_base().is_gpr64()
                     {
                        let base = insn.memory_base().number();
                        let len = isize::try_from(insn.memory_size().size()).unwrap_or(0);
                        let src_off = before.xmm_byte[insn.op1_register().number()]
                           .filter(|&off| isize::try_from(off).is_ok_and(|o| o < len));
                        if let Ok(disp) =
                           isize::try_from(insn.memory_displacement64().cast_signed())
                        {
                           if let ModalFramePtr::Stack(base_off) = before.frame[base]
                              && let Some(slot) = base_off.checked_add(disp)
                           {
                              handled_mem_write = true;
                              out.invalidate_stack_range(slot, len);
                              if let Some(rel) = src_off
                                 && let Ok(rel_isize) = isize::try_from(rel)
                                 && let Some(target) = slot.checked_add(rel_isize)
                              {
                                 out.stack_bytes.insert(target);
                              }
                           } else if let Some(obj) = before.reg_obj[base]
                              && let Some(end) = disp.checked_add(len)
                           {
                              handled_mem_write = true;
                              if let Some(bytes) = out.obj_bytes.get_mut(&obj) {
                                 bytes.retain(|&existing| existing < disp || existing >= end);
                                 if let Some(rel) = src_off
                                    && let Ok(rel_isize) = isize::try_from(rel)
                                    && let Some(target) = disp.checked_add(rel_isize)
                                 {
                                    bytes.insert(target);
                                 }
                              }
                           } else if before.self_regs & (1 << base) != 0 {
                              handled_mem_write = true;
                           }
                        }
                     }
                  }
               },
               _ => {},
            }
            if !handled_mem_write {
               match step.mem_write {
                  MemWrite::None => {
                     if matches!(step.op, Op::Atomic { .. }) {
                        out.stack_bytes.clear();
                        out.slot_obj.clear();
                        out.obj_bytes.clear();
                     }
                  },
                  MemWrite::Base { base, offset, size } => {
                     let len = isize::from(size);
                     if let ModalFramePtr::Stack(base_off) = before.frame[usize::from(base)]
                        && let Some(slot) = base_off.checked_add(offset)
                     {
                        out.invalidate_stack_range(slot, len);
                     } else if let Some(obj) = before.reg_obj[usize::from(base)]
                        && let Some(end) = offset.checked_add(len)
                     {
                        if let Some(bytes) = out.obj_bytes.get_mut(&obj) {
                           bytes.retain(|&existing| existing < offset || existing >= end);
                        }
                     } else if before.self_regs & (1 << base) == 0 {
                        if before.frame[usize::from(base)] != ModalFramePtr::Disjoint {
                           out.stack_bytes.clear();
                           out.slot_obj.clear();
                        }
                        out.obj_bytes.clear();
                     }
                  },
                  MemWrite::Unknown => {
                     out.stack_bytes.clear();
                     out.slot_obj.clear();
                     out.obj_bytes.clear();
                  },
               }
            }
            if let Op::Move { dst, src } | Op::Offset { reg: dst, base: src, .. } = step.op
               && !step.narrow
               && before.self_regs & (1 << src) != 0
            {
               out.self_regs |= 1 << dst;
            } else {
               out.self_regs &= !step.writes;
            }
         }
         if let Some((reg, by)) = step.writeback {
            out.self_regs &= !(1 << reg);
            out.reg_byte[usize::from(reg)] = None;
            out.reg_addr[usize::from(reg)] = None;
            out.reg_obj[usize::from(reg)] = None;
            out.frame[usize::from(reg)] = before.frame[usize::from(reg)].offset(by);
         }

         if is_trap_step(step) {
            continue;
         }
         match step.op {
            Op::Branch(target) => {
               if at + 1 < steps.len() {
                  changed |= in_states[at + 1].meet_from(&out);
               }
               let Some(&target_idx) = by_addr.get(&target) else {
                  return Vec::new();
               };
               changed |= in_states[target_idx].meet_from(&out);
            },
            Op::Jump(target) => {
               if func_range.contains(&target) {
                  let Some(&target_idx) = by_addr.get(&target) else {
                     return Vec::new();
                  };
                  changed |= in_states[target_idx].meet_from(&out);
               }
            },
            Op::Ret => {},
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
   if !converged {
      return Vec::new();
   }

   let mut agreed: Option<BTreeSet<isize>> = None;
   for (at, step) in steps.iter().enumerate() {
      let state = &in_states[at];
      if !state.reachable || state.reg_addr[usize::from(phase)] != Some(vtable) {
         continue;
      }
      let is_push_site = match step.op {
         Op::Call(target) => ix.image.is_code(target),
         Op::Jump(target) => !func_range.contains(&target) && ix.image.is_code(target),
         _ => false,
      };
      if !is_push_site {
         continue;
      }
      let Some(obj) = state.reg_obj[usize::from(data_arg)] else {
         return Vec::new();
      };
      let Some(bytes) = state.obj_bytes.get(&obj) else {
         return Vec::new();
      };
      match &mut agreed {
         None => agreed = Some(bytes.clone()),
         Some(existing) => existing.retain(|b| bytes.contains(b)),
      }
   }
   agreed.map_or_else(Vec::new, |bytes| bytes.into_iter().collect())
}

/// Wrapper CFG slice and `Hitbox::is_hovered` call index used to verify that
/// mismatch paths cannot reach `Hitbox::is_hovered`.
struct WrapperCfg<'a> {
   steps:       &'a [Step],
   by_addr:     &'a HashMap<usize, usize>,
   range:       &'a std::ops::Range<usize>,
   hovered_idx: usize,
}

impl WrapperCfg<'_> {
   fn prefix(&self) -> &[Step] {
      &self.steps[..self.hovered_idx]
   }

   const fn hovered_addr(&self) -> usize {
      self.steps[self.hovered_idx].at
   }

   fn is_branch_target(&self, addr: usize) -> bool {
      self.steps.iter().any(|step| {
         matches!(step.op, Op::Jump(dest) | Op::Branch(dest) if dest == addr)
      })
   }

   /// Proves via CFG reachability from function entry (`0`) that every path to
   /// `self.hovered_idx` passes through `guard_idx` (and that `guard_idx` is
   /// reachable from entry with no indirect or unmapped jumps bypassing it).
   fn dominates_hovered(&self, guard_idx: usize) -> bool {
      if guard_idx >= self.hovered_idx {
         return false;
      }
      if guard_idx == 0 {
         return true;
      }
      let mut visited = vec![false; self.steps.len()];
      let mut work = vec![0usize];
      let mut saw_guard = false;
      while let Some(idx) = work.pop() {
         if idx == guard_idx {
            saw_guard = true;
            continue;
         }
         if idx == self.hovered_idx {
            return false;
         }
         if visited[idx] {
            continue;
         }
         visited[idx] = true;
         let step = &self.steps[idx];
         if flow::jumps_away(step) {
            return false;
         }
         match step.op {
            Op::Ret => {},
            Op::Jump(dest) => {
               if self.range.contains(&dest) {
                  let Some(&next_idx) = self.by_addr.get(&dest) else {
                     return false;
                  };
                  work.push(next_idx);
               }
            },
            Op::Branch(dest) => {
               if idx + 1 >= self.steps.len() {
                  return false;
               }
               work.push(idx + 1);
               if self.range.contains(&dest) {
                  let Some(&next_idx) = self.by_addr.get(&dest) else {
                     return false;
                  };
                  work.push(next_idx);
               }
            },
            _ => {
               if idx + 1 < self.steps.len() {
                  work.push(idx + 1);
               }
            },
         }
      }
      saw_guard
   }

   /// Proves via CFG reachability that execution starting at `start_addr`
   /// cannot reach `self.hovered_idx` (nor escape via an unmapped or indirect
   /// branch), ensuring a mismatch branch genuinely bypasses the listener.
   fn cannot_reach_hovered(&self, start_addr: usize) -> bool {
      let mut visited = vec![false; self.steps.len()];
      let mut work = Vec::new();
      if !self.range.contains(&start_addr) {
         return true;
      }
      let Some(&start_idx) = self.by_addr.get(&start_addr) else {
         return false;
      };
      work.push(start_idx);
      while let Some(idx) = work.pop() {
         if idx == self.hovered_idx {
            return false;
         }
         if visited[idx] {
            continue;
         }
         visited[idx] = true;
         let step = &self.steps[idx];
         if flow::jumps_away(step) {
            return false;
         }
         match step.op {
            Op::Ret => {},
            Op::Jump(dest) => {
               if self.range.contains(&dest) {
                  let Some(&next_idx) = self.by_addr.get(&dest) else {
                     return false;
                  };
                  work.push(next_idx);
               }
            },
            Op::Branch(dest) => {
               if idx + 1 >= self.steps.len() {
                  return false;
               }
               work.push(idx + 1);
               if self.range.contains(&dest) {
                  let Some(&next_idx) = self.by_addr.get(&dest) else {
                     return false;
                  };
                  work.push(next_idx);
               }
            },
            _ => {
               if idx + 1 < self.steps.len() {
                  work.push(idx + 1);
               }
            },
         }
      }
      true
   }
}

/// Returns the index of `Hitbox::is_hovered` in a `MouseDown` listener wrapper
/// so button predicates are only checked strictly before it.
fn wrapper_hovered_idx(ix: &Index<'_>, wrapper: &[Step]) -> Option<usize> {
   let first = ix.isa.arg(0)?;
   let hitbox = ix.isa.arg(3)?;
   let hovered = wrapper
      .iter()
      .position(|step| matches!(step.op, Op::Move { dst, src } if dst == first && src == hitbox))?;
   wrapper
      .iter()
      .enumerate()
      .skip(hovered)
      .take(3)
      .find_map(|(at, step)| matches!(step.op, Op::Call(_)).then_some(at))
}

/// Whether the conditional branch immediately following `cfg.prefix()[cmp_idx]`
/// dominates `Hitbox::is_hovered` and requires equality to reach it (proving
/// both that no entry path bypasses the predicate and that the mismatch path
/// cannot reach `Hitbox::is_hovered`).
fn branch_admits_equality(cfg: &WrapperCfg<'_>, cmp_idx: usize) -> bool {
   if !cfg.dominates_hovered(cmp_idx) {
      return false;
   }
   let prefix = cfg.prefix();
   let Some(branch) = prefix.get(cmp_idx + 1) else {
      return false;
   };
   if cfg.is_branch_target(branch.at) {
      return false;
   }
   let Op::Branch(target) = branch.op else {
      return false;
   };
   let is_ne = matches!(
      branch.native,
      Native::X86(Mnemonic::Jne)
         | Native::Arm64(Insn::BCond {
            cond: phoenix_hook::arm64::cond::NE,
            ..
         })
   );
   if is_ne {
      return cfg.cannot_reach_hovered(target);
   }
   let is_eq = matches!(
      branch.native,
      Native::X86(Mnemonic::Je)
         | Native::Arm64(Insn::BCond {
            cond: phoenix_hook::arm64::cond::EQ,
            ..
         })
   );
   if is_eq && target > branch.at && target <= cfg.hovered_addr() {
      return cfg
         .steps
         .get(cmp_idx + 2)
         .is_some_and(|next| cfg.cannot_reach_hovered(next.at));
   }
   false
}

/// Whether `next_step` is an x86 `TEST` instruction proving the full width of
/// `xor_dst` is zero (`test r, r` or `test r, all_ones`).
fn test_checks_full_xor_zero(
   ix: &Index<'_>,
   next_step: &Step,
   xor_dst: iced_x86::Register,
) -> bool {
   use iced_x86::{
      DecoderOptions,
      OpKind,
   };
   if !matches!(next_step.native, Native::X86(Mnemonic::Test)) {
      return false;
   }
   let Some(code) = ix.image.read(next_step.at, usize::from(next_step.len)) else {
      return false;
   };
   let next = Decoder::with_ip(64, code, next_step.at as u64, DecoderOptions::NONE).decode();
   if next.mnemonic() != Mnemonic::Test
      || next.op0_kind() != OpKind::Register
      || next.op0_register() != xor_dst
   {
      return false;
   }
   if next.op1_kind() == OpKind::Register {
      return next.op1_register() == xor_dst;
   }
   let width_bits = xor_dst.size().saturating_mul(8);
   let full_mask = match width_bits {
      8 => 0xFFu64,
      16 => 0xFFFFu64,
      32 => 0xFFFF_FFFFu64,
      64 => u64::MAX,
      _ => return false,
   };
   (next.immediate(1) & full_mask) == full_mask
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ByteSrc {
   Event,
   Capture,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ByteVal {
   None,
   /// Exact low byte of `[event + button_off]` or `[self + capture_off]`.
   /// `zero_ext` is true when all upper bits of the GPR are proven zero.
   Exact {
      src:      ByteSrc,
      zero_ext: bool,
   },
   /// Result of `sub r8, k` on an exact byte before `cmovb`.
   SubImm {
      src:      ByteSrc,
      k:        u8,
      zero_ext: bool,
   },
   /// Result of clamping `SubImm { src, k }` to `fallback` on carry (`cmovb`),
   /// matching Rust's `MouseButton::PartialEq` normalization.
   ClampedSub {
      src:      ByteSrc,
      k:        u8,
      fallback: u8,
      zero_ext: bool,
   },
}

impl ByteVal {
   const fn with_zero_ext(self, zero_ext: bool) -> Self {
      match self {
         Self::None => Self::None,
         Self::Exact { src, .. } => Self::Exact { src, zero_ext },
         Self::SubImm { src, k, .. } => Self::SubImm { src, k, zero_ext },
         Self::ClampedSub {
            src, k, fallback, ..
         } => {
            Self::ClampedSub {
               src,
               k,
               fallback,
               zero_ext,
            }
         },
      }
   }

   const fn is_zero_ext(self) -> bool {
      match self {
         Self::None => false,
         Self::Exact { zero_ext, .. }
         | Self::SubImm { zero_ext, .. }
         | Self::ClampedSub { zero_ext, .. } => zero_ext,
      }
   }
}

fn x86_is_low_gpr8(reg: iced_x86::Register) -> bool {
   use iced_x86::Register;
   reg.is_gpr8() && !matches!(reg, Register::AH | Register::BH | Register::CH | Register::DH)
}

fn x86_is_low_gpr(reg: iced_x86::Register) -> bool {
   x86_is_low_gpr8(reg) || reg.is_gpr16() || reg.is_gpr32() || reg.is_gpr64()
}

struct WrapperByteCtx<'a> {
   vals:        &'a [ByteVal; 32],
   self_regs:   u32,
   event_regs:  u32,
   button_off:  isize,
   capture_off: isize,
}

fn x86_byte_operand(
   insn: &iced_x86::Instruction,
   op_idx: u32,
   ctx: &WrapperByteCtx<'_>,
) -> ByteVal {
   use iced_x86::{
      OpKind,
      Register,
   };
   match insn.op_kind(op_idx) {
      OpKind::Register => {
         let reg = insn.op_register(op_idx);
         if !x86_is_low_gpr(reg) {
            return ByteVal::None;
         }
         let val = ctx.vals[reg.full_register().number()];
         if reg.is_gpr8() || val.is_zero_ext() {
            val
         } else {
            ByteVal::None
         }
      },
      OpKind::Memory => {
         if insn.memory_size().size() == 1
            && insn.memory_index() == Register::None
            && insn.memory_base().is_gpr64()
            && let Ok(disp) = isize::try_from(insn.memory_displacement64().cast_signed())
         {
            let bit = 1u32 << insn.memory_base().number();
            if disp == ctx.button_off && ctx.event_regs & bit != 0 {
               return ByteVal::Exact {
                  src:      ByteSrc::Event,
                  zero_ext: false,
               };
            }
            if disp == ctx.capture_off && ctx.self_regs & bit != 0 {
               return ByteVal::Exact {
                  src:      ByteSrc::Capture,
                  zero_ext: false,
               };
            }
         }
         ByteVal::None
      },
      _ => ByteVal::None,
   }
}

const fn is_exact_pair(a: ByteVal, b: ByteVal) -> bool {
   matches!(
      (a, b),
      (
         ByteVal::Exact {
            src: ByteSrc::Event,
            ..
         },
         ByteVal::Exact {
            src: ByteSrc::Capture,
            ..
         },
      ) | (
         ByteVal::Exact {
            src: ByteSrc::Capture,
            ..
         },
         ByteVal::Exact {
            src: ByteSrc::Event,
            ..
         },
      )
   )
}

/// Verifies the dominating post-check following `cmp norm, fallback` for
/// Rust's `MouseButton::PartialEq` (`k == 2` clamping `Navigate(Back)` /
/// `Navigate(Forward)` to `fallback`): when `norm == fallback`, the wrapper
/// must check `(event ^ capture) & 1 == 0` (or direct `event == capture`) and
/// exit on mismatch before reaching `Hitbox::is_hovered`.
fn navigate_disambiguates_eq(
   ix: &Index<'_>,
   cfg: &WrapperCfg<'_>,
   cmp_idx: usize,
   ctx: &WrapperByteCtx<'_>,
) -> bool {
   use iced_x86::{
      DecoderOptions,
      OpKind,
   };
   if !cfg.dominates_hovered(cmp_idx) {
      return false;
   }
   let prefix = cfg.prefix();
   let Some(jne_skip) = prefix.get(cmp_idx + 1) else {
      return false;
   };
   if cfg.is_branch_target(jne_skip.at) || !matches!(jne_skip.native, Native::X86(Mnemonic::Jne)) {
      return false;
   }
   let Op::Branch(skip_target) = jne_skip.op else {
      return false;
   };
   let Some(step2) = prefix.get(cmp_idx + 2) else {
      return false;
   };
   if cfg.is_branch_target(step2.at) {
      return false;
   }
   let Some(code2) = ix.image.read(step2.at, usize::from(step2.len)) else {
      return false;
   };
   let insn2 = Decoder::with_ip(64, code2, step2.at as u64, DecoderOptions::NONE).decode();
   let a = x86_byte_operand(&insn2, 0, ctx);
   let b = x86_byte_operand(&insn2, 1, ctx);
   if !is_exact_pair(a, b) {
      return false;
   }
   let mismatch_blocks = |branch_idx: usize| -> bool {
      let Some(br) = prefix.get(branch_idx) else {
         return false;
      };
      if cfg.is_branch_target(br.at) {
         return false;
      }
      let Op::Branch(target) = br.op else {
         return false;
      };
      if matches!(br.native, Native::X86(Mnemonic::Jne)) {
         return cfg.cannot_reach_hovered(target);
      }
      if matches!(br.native, Native::X86(Mnemonic::Je))
         && target > br.at
         && target <= cfg.hovered_addr()
      {
         return cfg
            .steps
            .get(branch_idx + 1)
            .is_some_and(|next| cfg.cannot_reach_hovered(next.at));
      }
      false
   };
   // Form 1: `xor raw_a, raw_b; test raw_a, 1; jne exit`.
   if insn2.mnemonic() == Mnemonic::Xor
      && insn2.op0_kind() == OpKind::Register
      && let (Some(step3), Some(step4)) = (prefix.get(cmp_idx + 3), prefix.get(cmp_idx + 4))
      && !cfg.is_branch_target(step3.at)
      && skip_target >= step4.at + usize::from(step4.len)
      && skip_target <= cfg.hovered_addr()
      && matches!(step3.native, Native::X86(Mnemonic::Test))
      && let Some(code3) = ix.image.read(step3.at, usize::from(step3.len))
   {
      let insn3 = Decoder::with_ip(64, code3, step3.at as u64, DecoderOptions::NONE).decode();
      if insn3.mnemonic() == Mnemonic::Test
         && insn3.op0_kind() == OpKind::Register
         && insn3.op0_register() == insn2.op0_register()
         && matches!(
            insn3.op1_kind(),
            OpKind::Immediate8
               | OpKind::Immediate8to32
               | OpKind::Immediate8to64
               | OpKind::Immediate32
               | OpKind::Immediate32to64
         )
         && insn3.immediate(1) == 1
         && mismatch_blocks(cmp_idx + 4)
      {
         return true;
      }
   }
   // Form 2: direct `cmp raw_a, raw_b; jne exit`.
   if insn2.mnemonic() == Mnemonic::Cmp
      && let Some(step3) = prefix.get(cmp_idx + 3)
      && skip_target >= step3.at + usize::from(step3.len)
      && skip_target <= cfg.hovered_addr()
      && mismatch_blocks(cmp_idx + 3)
   {
      return true;
   }
   false
}

/// Computes CFG MUST-provenance `(self_regs, event_regs)` at every step in
/// `cfg.steps`, joining incoming paths with bitwise-AND and failing closed on
/// unmapped internal branches, non-convergence, any writeback mutating an
/// event-pointer register, or any reachable indirect jump that is not a
/// verified post-epilogue tail call (after `hovered_idx`, with `sp` restored
/// to entry `0` after allocating a frame before `hovered_idx`).
#[expect(
   clippy::too_many_lines,
   reason = "fixed-point CFG MUST-dataflow for wrapper self/event provenance and tail-call validation"
)]
fn wrapper_pointer_provenance(
   ix: &Index<'_>,
   cfg: &WrapperCfg<'_>,
   self_arg: Option<Reg>,
   event_arg: Reg,
) -> Option<Vec<(u32, u32)>> {
   const MAX_PASSES: usize = 64;
   if cfg.steps.is_empty() {
      return None;
   }
   let isa = ix.isa;
   let sp = usize::from(isa.sp());
   let caller_saved = isa.caller_saved();
   let mut reachable = vec![false; cfg.steps.len()];
   let mut in_self = vec![0u32; cfg.steps.len()];
   let mut in_event = vec![0u32; cfg.steps.len()];
   let mut in_frame = vec![[ModalFramePtr::Unset; 32]; cfg.steps.len()];
   let mut in_self_slots = vec![BTreeSet::<isize>::new(); cfg.steps.len()];
   let mut in_event_slots = vec![BTreeSet::<isize>::new(); cfg.steps.len()];
   let mut in_escaped = vec![false; cfg.steps.len()];
   reachable[0] = true;
   in_self[0] = self_arg.map_or(0, |r| 1u32 << r);
   in_event[0] = 1u32 << event_arg;
   in_frame[0] = entry_frame_ptrs(isa);

   let invalidate = |slots: &mut BTreeSet<isize>, start: isize, size: usize| {
      let Ok(len) = isize::try_from(size) else {
         slots.clear();
         return;
      };
      let Some(end) = start.checked_add(len) else {
         slots.clear();
         return;
      };
      slots.retain(|&existing| {
         existing
            .checked_add(8)
            .is_some_and(|slot_end| slot_end <= start || existing >= end)
      });
   };

   let mut seen_tail_jump_ind = Vec::new();
   let mut stack_arg_cache: HashMap<usize, Option<isize>> = HashMap::new();
   let mut converged = false;
   for _ in 0..MAX_PASSES {
      let mut changed = false;
      for (idx, step) in cfg.steps.iter().enumerate() {
         if !reachable[idx] {
            continue;
         }
         if flow::jumps_away(step) {
            if idx <= cfg.hovered_idx {
               return None;
            }
            if !seen_tail_jump_ind.contains(&idx) {
               seen_tail_jump_ind.push(idx);
            }
            continue;
         }
         let mut self_regs = in_self[idx];
         let mut event_regs = in_event[idx];
         let before_frame = in_frame[idx];
         let mut frame = before_frame;
         let before_self_slots = in_self_slots[idx].clone();
         let before_event_slots = in_event_slots[idx].clone();
         let mut self_slots = before_self_slots.clone();
         let mut event_slots = before_event_slots.clone();
         let mut stack_escaped = in_escaped[idx];
         if flow::calls(step) {
            if is_verified_chkstk(ix, cfg.steps, idx) {
               let clobbers = chkstk_clobbers(isa);
               self_regs &= !clobbers;
               event_regs &= !clobbers;
               clear_modal_frame_regs(&mut frame, clobbers);
               if let ModalFramePtr::Stack(sp_off) = before_frame[sp] {
                  self_slots.retain(|&slot| slot >= sp_off);
                  event_slots.retain(|&slot| slot >= sp_off);
               } else {
                  self_slots.clear();
                  event_slots.clear();
               }
            } else {
               let mut exposes_stack = stack_escaped;
               for reg in
                  std::iter::once(isa.sret()).chain((0..8).filter_map(|index| isa.arg(index)))
               {
                  if !matches!(before_frame[usize::from(reg)], ModalFramePtr::Disjoint) {
                     exposes_stack = true;
                  }
               }
               if exposes_stack {
                  stack_escaped = true;
                  self_slots.clear();
                  event_slots.clear();
               } else if !self_slots.is_empty() || !event_slots.is_empty() {
                  if let ModalFramePtr::Stack(sp_off) = before_frame[sp] {
                     let home = if matches!(isa, Isa::X86_64 { win64: true }) {
                        0x20
                     } else {
                        0
                     };
                     let min_safe = match step.op {
                        Op::Call(callee) => {
                           (*stack_arg_cache
                              .entry(callee)
                              .or_insert_with(|| callee_stack_arg_bytes(ix, callee)))
                           .and_then(|arg_bytes| {
                              sp_off.checked_add(home)?.checked_add(arg_bytes)
                           })
                        },
                        _ => None,
                     };
                     if let Some(min_safe) = min_safe {
                        self_slots.retain(|&slot| slot >= min_safe);
                        event_slots.retain(|&slot| slot >= min_safe);
                     } else {
                        self_slots.clear();
                        event_slots.clear();
                     }
                  } else {
                     self_slots.clear();
                     event_slots.clear();
                  }
               }
               self_regs &= !caller_saved;
               event_regs &= !caller_saved;
               clear_modal_frame_regs(&mut frame, caller_saved);
            }
         } else {
            let before_self = self_regs;
            let before_event = event_regs;
            let mut handled_mem_write = false;
            self_regs &= !step.writes;
            event_regs &= !step.writes;
            clear_modal_frame_regs(&mut frame, step.writes);
            match step.op {
               Op::Move { dst, src } if !step.narrow => {
                  frame[usize::from(dst)] = before_frame[usize::from(src)];
                  if before_self & (1 << src) != 0 {
                     self_regs |= 1 << dst;
                  }
                  if before_event & (1 << src) != 0 {
                     event_regs |= 1 << dst;
                  }
               },
               Op::Offset { reg, base, offset } if !step.narrow => {
                  frame[usize::from(reg)] = before_frame[usize::from(base)].offset(offset);
                  if offset == 0 {
                     if before_self & (1 << base) != 0 {
                        self_regs |= 1 << reg;
                     }
                     if before_event & (1 << base) != 0 {
                        event_regs |= 1 << reg;
                     }
                  }
               },
               Op::Addr { reg, .. } => {
                  frame[usize::from(reg)] = ModalFramePtr::Disjoint;
               },
               Op::Imm { reg, .. } if !step.narrow => {
                  frame[usize::from(reg)] = ModalFramePtr::Disjoint;
               },
               Op::Store {
                  value,
                  base,
                  offset,
                  size,
               } => {
                  handled_mem_write = true;
                  if let Value::Reg(src) = value
                     && (isa != Isa::Aarch64 || src != 31)
                     && matches!(
                        before_frame[usize::from(src)],
                        ModalFramePtr::Stack(_) | ModalFramePtr::MayAliasStack
                     )
                  {
                     stack_escaped = true;
                     self_slots.clear();
                     event_slots.clear();
                  }
                  match before_frame[usize::from(base)] {
                     ModalFramePtr::Stack(base_off) => {
                        if let Some(slot) = base_off.checked_add(offset) {
                           invalidate(&mut self_slots, slot, usize::from(size));
                           invalidate(&mut event_slots, slot, usize::from(size));
                           if size == 8
                              && !stack_escaped
                              && let Value::Reg(src) = value
                              && (isa != Isa::Aarch64 || src != 31)
                           {
                              if before_self & (1 << src) != 0 {
                                 self_slots.insert(slot);
                              }
                              if before_event & (1 << src) != 0 {
                                 event_slots.insert(slot);
                              }
                           }
                        } else {
                           self_slots.clear();
                           event_slots.clear();
                        }
                     },
                     ModalFramePtr::Disjoint => {},
                     ModalFramePtr::MayAliasStack | ModalFramePtr::Unset => {
                        self_slots.clear();
                        event_slots.clear();
                     },
                  }
               },
               Op::StorePair {
                  values: [first, second],
                  base,
                  offset,
                  size,
               } => {
                  handled_mem_write = true;
                  for src in [first, second] {
                     if (isa != Isa::Aarch64 || src != 31)
                        && matches!(
                           before_frame[usize::from(src)],
                           ModalFramePtr::Stack(_) | ModalFramePtr::MayAliasStack
                        )
                     {
                        stack_escaped = true;
                        self_slots.clear();
                        event_slots.clear();
                     }
                  }
                  match before_frame[usize::from(base)] {
                     ModalFramePtr::Stack(base_off) => {
                        if let Some(slot) = base_off.checked_add(offset) {
                           invalidate(&mut self_slots, slot, usize::from(size) * 2);
                           invalidate(&mut event_slots, slot, usize::from(size) * 2);
                           if size == 8 && !stack_escaped {
                              if isa != Isa::Aarch64 || first != 31 {
                                 if before_self & (1 << first) != 0 {
                                    self_slots.insert(slot);
                                 }
                                 if before_event & (1 << first) != 0 {
                                    event_slots.insert(slot);
                                 }
                              }
                              if (isa != Isa::Aarch64 || second != 31)
                                 && let Some(hi) = slot.checked_add(8)
                              {
                                 if before_self & (1 << second) != 0 {
                                    self_slots.insert(hi);
                                 }
                                 if before_event & (1 << second) != 0 {
                                    event_slots.insert(hi);
                                 }
                              }
                           }
                        } else {
                           self_slots.clear();
                           event_slots.clear();
                        }
                     },
                     ModalFramePtr::Disjoint => {},
                     ModalFramePtr::MayAliasStack | ModalFramePtr::Unset => {
                        self_slots.clear();
                        event_slots.clear();
                     },
                  }
               },
               Op::Load {
                  reg,
                  base,
                  offset,
                  size,
               } if isa != Isa::Aarch64 || reg != 31 => {
                  if !stack_escaped {
                     frame[usize::from(reg)] = ModalFramePtr::Disjoint;
                  }
                  if size == 8
                     && let ModalFramePtr::Stack(base_off) = before_frame[usize::from(base)]
                     && let Some(slot) = base_off.checked_add(offset)
                  {
                     if before_self_slots.contains(&slot) {
                        self_regs |= 1 << reg;
                     }
                     if before_event_slots.contains(&slot) {
                        event_regs |= 1 << reg;
                     }
                  }
               },
               Op::LoadPair {
                  regs: [first, second],
                  base,
                  offset,
                  size,
               } => {
                  if !stack_escaped {
                     if isa != Isa::Aarch64 || first != 31 {
                        frame[usize::from(first)] = ModalFramePtr::Disjoint;
                     }
                     if isa != Isa::Aarch64 || second != 31 {
                        frame[usize::from(second)] = ModalFramePtr::Disjoint;
                     }
                  }
                  if size == 8
                     && let ModalFramePtr::Stack(base_off) = before_frame[usize::from(base)]
                     && let Some(slot) = base_off.checked_add(offset)
                  {
                     if isa != Isa::Aarch64 || first != 31 {
                        if before_self_slots.contains(&slot) {
                           self_regs |= 1 << first;
                        }
                        if before_event_slots.contains(&slot) {
                           event_regs |= 1 << first;
                        }
                     }
                     if (isa != Isa::Aarch64 || second != 31)
                        && let Some(hi) = slot.checked_add(8)
                     {
                        if before_self_slots.contains(&hi) {
                           self_regs |= 1 << second;
                        }
                        if before_event_slots.contains(&hi) {
                           event_regs |= 1 << second;
                        }
                     }
                  }
               },
               _ => {},
            }
            if !handled_mem_write {
               match step.mem_write {
                  MemWrite::None => {
                     if let Op::Atomic { base, .. } = step.op
                        && before_frame[usize::from(base)] != ModalFramePtr::Disjoint
                     {
                        self_slots.clear();
                        event_slots.clear();
                     }
                  },
                  MemWrite::Base { base, offset, size } => {
                     match before_frame[usize::from(base)] {
                        ModalFramePtr::Stack(base_off) => {
                           if let Some(slot) = base_off.checked_add(offset) {
                              invalidate(&mut self_slots, slot, usize::from(size));
                              invalidate(&mut event_slots, slot, usize::from(size));
                           } else {
                              self_slots.clear();
                              event_slots.clear();
                           }
                        },
                        ModalFramePtr::Disjoint => {},
                        ModalFramePtr::MayAliasStack | ModalFramePtr::Unset => {
                           self_slots.clear();
                           event_slots.clear();
                        },
                     }
                  },
                  MemWrite::Unknown => {
                     self_slots.clear();
                     event_slots.clear();
                  },
               }
            }
         }
         if let Some((reg, by)) = step.writeback {
            let bit = 1u32 << reg;
            if in_event[idx] & bit != 0 {
               return None;
            }
            self_regs &= !bit;
            event_regs &= !bit;
            frame[usize::from(reg)] = before_frame[usize::from(reg)].offset(by);
         }
         if is_trap_step(step) {
            continue;
         }
         let mut join_into = |target_idx: usize| {
            if reachable[target_idx] {
               let next_self = in_self[target_idx] & self_regs;
               let next_event = in_event[target_idx] & event_regs;
               if next_self != in_self[target_idx] || next_event != in_event[target_idx] {
                  in_self[target_idx] = next_self;
                  in_event[target_idx] = next_event;
                  changed = true;
               }
               if stack_escaped && !in_escaped[target_idx] {
                  in_escaped[target_idx] = true;
                  in_self_slots[target_idx].clear();
                  in_event_slots[target_idx].clear();
                  changed = true;
               }
               if !in_escaped[target_idx] {
                  let b1 = in_self_slots[target_idx].len();
                  in_self_slots[target_idx].retain(|s| self_slots.contains(s));
                  if in_self_slots[target_idx].len() != b1 {
                     changed = true;
                  }
                  let b2 = in_event_slots[target_idx].len();
                  in_event_slots[target_idx].retain(|s| event_slots.contains(s));
                  if in_event_slots[target_idx].len() != b2 {
                     changed = true;
                  }
               }
               for (dst, &src) in in_frame[target_idx].iter_mut().zip(&frame) {
                  let joined = dst.meet(src);
                  if joined != *dst {
                     *dst = joined;
                     changed = true;
                  }
               }
            } else {
               reachable[target_idx] = true;
               in_self[target_idx] = self_regs;
               in_event[target_idx] = event_regs;
               in_frame[target_idx] = frame;
               in_escaped[target_idx] = stack_escaped;
               in_self_slots[target_idx] = if stack_escaped {
                  BTreeSet::new()
               } else {
                  self_slots.clone()
               };
               in_event_slots[target_idx] = if stack_escaped {
                  BTreeSet::new()
               } else {
                  event_slots.clone()
               };
               changed = true;
            }
         };
         match step.op {
            Op::Branch(target) => {
               if idx + 1 < cfg.steps.len() {
                  join_into(idx + 1);
               }
               let &target_idx = cfg.by_addr.get(&target)?;
               join_into(target_idx);
            },
            Op::Jump(target) => {
               if cfg.range.contains(&target) {
                  let &target_idx = cfg.by_addr.get(&target)?;
                  join_into(target_idx);
               }
            },
            Op::Ret => {},
            _ => {
               if idx + 1 < cfg.steps.len() {
                  join_into(idx + 1);
               }
            },
         }
      }
      if !changed {
         converged = true;
         break;
      }
   }
   if !converged || !reachable[cfg.hovered_idx] {
      return None;
   }
   if !seen_tail_jump_ind.is_empty() {
      let has_frame = matches!(in_frame[cfg.hovered_idx][sp], ModalFramePtr::Stack(d) if d < 0);
      if !has_frame
         || seen_tail_jump_ind
            .iter()
            .any(|&j_idx| in_frame[j_idx][sp] != ModalFramePtr::Stack(0))
      {
         return None;
      }
   }
   Some(
      in_self
         .into_iter()
         .zip(in_event)
         .zip(reachable)
         .map(|((s, e), ok)| if ok { (s, e) } else { (0, 0) })
         .collect(),
   )
}

/// Whether `cfg.prefix()` compares the byte loaded from `[event + button_off]`
/// against a captured byte loaded from `[self + capture_off]` with a
/// dominating branch proving exact equality is required to reach
/// `Hitbox::is_hovered` (directly, or via Rust's `MouseButton::PartialEq`
/// clamped subtraction plus `Navigate` bit-0 disambiguation).
#[expect(
   clippy::too_many_lines,
   reason = "tracks exact byte and MouseButton::PartialEq provenance to a dominating equality guard"
)]
fn wrapper_compares_captured_button(
   ix: &Index<'_>,
   cfg: &WrapperCfg<'_>,
   button_off: isize,
   capture_off: isize,
) -> bool {
   use iced_x86::{
      DecoderOptions,
      OpKind,
      RflagsBits,
   };

   let (Some(self_arg), Some(event_arg)) = (ix.isa.arg(0), ix.isa.arg(1)) else {
      return false;
   };
   let Some(ptr_prov) = wrapper_pointer_provenance(ix, cfg, Some(self_arg), event_arg) else {
      return false;
   };

   let prefix = cfg.prefix();
   let caller_saved = ix.isa.caller_saved();
   let mut vals = [ByteVal::None; 32];
   let mut imms = [None::<u8>; 32];
   let mut carry: Option<(ByteSrc, u8)> = None;
   let mut clamped_matched: Option<u8> = None;

   for (idx, &step) in prefix.iter().enumerate() {
      let (self_regs, event_regs) = ptr_prov[idx];
      if cfg.is_branch_target(step.at) {
         vals.fill(ByteVal::None);
         imms.fill(None);
         carry = None;
         clamped_matched = None;
      }
      match ix.isa {
         Isa::X86_64 { .. } => {
            let Some(code) = ix.image.read(step.at, usize::from(step.len)) else {
               vals.fill(ByteVal::None);
               imms.fill(None);
               carry = None;
               continue;
            };
            let insn = Decoder::with_ip(64, code, step.at as u64, DecoderOptions::NONE).decode();
            if matches!(insn.mnemonic(), Mnemonic::Cmp | Mnemonic::Sub | Mnemonic::Xor) {
               let ctx = WrapperByteCtx {
                  vals: &vals,
                  self_regs,
                  event_regs,
                  button_off,
                  capture_off,
               };
               let a = x86_byte_operand(&insn, 0, &ctx);
               let b = x86_byte_operand(&insn, 1, &ctx);
               if is_exact_pair(a, b) {
                  let admits = branch_admits_equality(cfg, idx)
                     || (insn.mnemonic() == Mnemonic::Xor
                        && insn.op0_kind() == OpKind::Register
                        && cfg.dominates_hovered(idx)
                        && prefix.get(idx + 1).is_some_and(|next| {
                           !cfg.is_branch_target(next.at)
                              && test_checks_full_xor_zero(ix, next, insn.op0_register())
                        })
                        && branch_admits_equality(cfg, idx + 1));
                  if admits {
                     return true;
                  }
               }
               if insn.mnemonic() == Mnemonic::Cmp
                  && let (
                     ByteVal::ClampedSub {
                        src: src_a,
                        k: 2,
                        fallback: fb_a,
                        ..
                     },
                     ByteVal::ClampedSub {
                        src: src_b,
                        k: 2,
                        fallback: fb_b,
                        ..
                     },
                  ) = (a, b)
                  && src_a != src_b
                  && fb_a == fb_b
                  && fb_a >= 3
                  && branch_admits_equality(cfg, idx)
               {
                  clamped_matched = Some(fb_a);
               }
               if let Some(fb) = clamped_matched
                  && insn.mnemonic() == Mnemonic::Cmp
                  && matches!(
                     a,
                     ByteVal::ClampedSub {
                        k: 2,
                        fallback,
                        ..
                     } if fallback == fb
                  )
                  && matches!(
                     insn.op1_kind(),
                     OpKind::Immediate8
                        | OpKind::Immediate8to32
                        | OpKind::Immediate8to64
                        | OpKind::Immediate32
                        | OpKind::Immediate32to64
                  )
                  && insn.immediate(1) == u64::from(fb)
                  && navigate_disambiguates_eq(ix, cfg, idx, &ctx)
               {
                  return true;
               }
            }

            let before_vals = vals;
            let before_imms = imms;
            let before_carry = carry;
            for reg in 0..32usize {
               if step.writes & (1 << reg) != 0 {
                  vals[reg] = ByteVal::None;
                  imms[reg] = None;
               }
            }
            if insn.rflags_modified() & RflagsBits::CF != 0 {
               carry = None;
            }
            match step.op {
               Op::Load {
                  reg,
                  base,
                  offset,
                  size: 1,
               } => {
                  let ok_load = match insn.mnemonic() {
                     Mnemonic::Mov => {
                        insn.op0_kind() == OpKind::Register && x86_is_low_gpr8(insn.op0_register())
                     },
                     Mnemonic::Movzx => {
                        insn.op0_kind() == OpKind::Register
                           && (insn.op0_register().is_gpr32() || insn.op0_register().is_gpr64())
                     },
                     _ => false,
                  };
                  if ok_load {
                     let zero_ext = insn.mnemonic() == Mnemonic::Movzx;
                     if offset == button_off && event_regs & (1 << base) != 0 {
                        vals[usize::from(reg)] = ByteVal::Exact {
                           src: ByteSrc::Event,
                           zero_ext,
                        };
                     } else if offset == capture_off && self_regs & (1 << base) != 0 {
                        vals[usize::from(reg)] = ByteVal::Exact {
                           src: ByteSrc::Capture,
                           zero_ext,
                        };
                     }
                  }
               },
               Op::Imm { reg, value } => {
                  if insn.op0_kind() == OpKind::Register
                     && (insn.op0_register().is_gpr32() || insn.op0_register().is_gpr64())
                     && let Ok(byte) = u8::try_from(value)
                  {
                     imms[usize::from(reg)] = Some(byte);
                  }
               },
               _ => {
                  match insn.mnemonic() {
                     Mnemonic::Mov
                        if insn.op0_kind() == OpKind::Register
                           && insn.op1_kind() == OpKind::Register
                           && x86_is_low_gpr(insn.op0_register())
                           && x86_is_low_gpr(insn.op1_register()) =>
                     {
                        let op0 = insn.op0_register();
                        let op1 = insn.op1_register();
                        let dst = op0.full_register().number();
                        let src = op1.full_register().number();
                        let full_width = (op0.is_gpr32() || op0.is_gpr64())
                           && (op1.is_gpr32() || op1.is_gpr64());
                        let keep_zext = full_width && before_vals[src].is_zero_ext();
                        vals[dst] = before_vals[src].with_zero_ext(keep_zext);
                        imms[dst] = if full_width { before_imms[src] } else { None };
                     },
                     Mnemonic::Movzx
                        if insn.op0_kind() == OpKind::Register
                           && insn.op1_kind() == OpKind::Register
                           && (insn.op0_register().is_gpr32() || insn.op0_register().is_gpr64())
                           && x86_is_low_gpr8(insn.op1_register()) =>
                     {
                        let dst = insn.op0_register().full_register().number();
                        let src = insn.op1_register().full_register().number();
                        vals[dst] = before_vals[src].with_zero_ext(true);
                        imms[dst] = before_imms[src];
                     },
                     Mnemonic::Sub
                        if insn.op0_kind() == OpKind::Register
                           && x86_is_low_gpr8(insn.op0_register())
                           && matches!(
                              insn.op1_kind(),
                              OpKind::Immediate8
                                 | OpKind::Immediate8to32
                                 | OpKind::Immediate8to64
                           ) =>
                     {
                        let dst = insn.op0_register().full_register().number();
                        if let ByteVal::Exact { src, .. } = before_vals[dst]
                           && let Ok(k) = u8::try_from(insn.immediate(1))
                           && k > 0
                        {
                           vals[dst] = ByteVal::SubImm {
                              src,
                              k,
                              zero_ext: false,
                           };
                           carry = Some((src, k));
                        }
                     },
                     Mnemonic::Cmovb
                        if insn.op0_kind() == OpKind::Register
                           && insn.op1_kind() == OpKind::Register
                           && (insn.op0_register().is_gpr32() || insn.op0_register().is_gpr64())
                           && (insn.op1_register().is_gpr32() || insn.op1_register().is_gpr64()) =>
                     {
                        let dst = insn.op0_register().full_register().number();
                        let src_reg = insn.op1_register().full_register().number();
                        if let ByteVal::SubImm { src, k, zero_ext } = before_vals[dst]
                           && before_carry == Some((src, k))
                           && let Some(fallback) = before_imms[src_reg]
                        {
                           vals[dst] = ByteVal::ClampedSub {
                              src,
                              k,
                              fallback,
                              zero_ext,
                           };
                        }
                     },
                     _ => {},
                  }
               },
            }
         },
         Isa::Aarch64 => {
            if let Native::Arm64(Insn::CmpReg { rn, rm, .. }) = step.native
               && is_exact_pair(vals[usize::from(rn)], vals[usize::from(rm)])
               && branch_admits_equality(cfg, idx)
            {
               return true;
            }
            let before_vals = vals;
            for (reg, slot) in vals.iter_mut().enumerate() {
               if step.writes & (1 << reg) != 0 {
                  *slot = ByteVal::None;
               }
            }
            match step.op {
               Op::Load {
                  reg,
                  base,
                  offset,
                  size: 1,
               } if step_load_extend(ix, &step) == LoadExtend::Zero => {
                  if offset == button_off && event_regs & (1 << base) != 0 {
                     vals[usize::from(reg)] = ByteVal::Exact {
                        src:      ByteSrc::Event,
                        zero_ext: true,
                     };
                  } else if offset == capture_off && self_regs & (1 << base) != 0 {
                     vals[usize::from(reg)] = ByteVal::Exact {
                        src:      ByteSrc::Capture,
                        zero_ext: true,
                     };
                  }
               },
               Op::Move { dst, src } => {
                  vals[usize::from(dst)] = before_vals[usize::from(src)];
               },
               _ => {},
            }
         },
         Isa::Thumb2 => {},
      }
      if let Some((reg, _)) = step.writeback {
         vals[usize::from(reg)] = ByteVal::None;
         imms[usize::from(reg)] = None;
      }
      if flow::calls(&step) {
         let clobbers = if is_verified_chkstk(ix, prefix, idx) {
            chkstk_clobbers(ix.isa)
         } else {
            caller_saved
         };
         for reg in 0..32usize {
            if clobbers & (1 << reg) != 0 {
               vals[reg] = ByteVal::None;
               imms[reg] = None;
            }
         }
         carry = None;
      }
   }
   false
}

/// Registers clobbered by a verified `__chkstk` stack probe.
const fn chkstk_clobbers(isa: Isa) -> u32 {
   match isa {
      Isa::X86_64 { win64: true } => (1 << 10) | (1 << 11),
      Isa::Aarch64 => (1 << 16) | (1 << 17) | (1 << 30),
      _ => 0,
   }
}

/// Whether `target` is a verified Win64 `__chkstk` routine (short leaf
/// routine reading `gs:[0x10]`, preserving `rax`/`rcx`/`rdx`/`r8`/`r9`, all
/// callee-saved GPRs, and all vector/SIMD registers, restoring `rsp`, making
/// no calls or external/indirect jumps, and only writing strictly below entry
/// `rsp` or through `r11`).
fn win64_is_chkstk(ix: &Index<'_>, target: usize) -> bool {
   let max_len = ix.func(target).ok().map(|func| func.size());
   op::x86_is_chkstk(ix.image, target, max_len)
}

/// Whether `steps[idx]` is a verified Windows `__chkstk` stack probe call
/// (matching both the caller-side immediate-size + `sub sp` sequence and the
/// callee body).
fn is_verified_chkstk(ix: &Index<'_>, steps: &[Step], idx: usize) -> bool {
   use iced_x86::{
      DecoderOptions,
      OpKind,
      Register,
   };
   let Some(Op::Call(target)) = steps.get(idx).map(|s| s.op) else {
      return false;
   };
   let Some(prev) = idx.checked_sub(1).and_then(|at| steps.get(at)) else {
      return false;
   };
   let Some(next) = steps.get(idx + 1) else {
      return false;
   };
   match ix.isa {
      Isa::X86_64 { win64: true } => {
         if !matches!(prev.op, Op::Imm { reg, .. } if reg == ix.isa.ret()) {
            return false;
         }
         let Some(code) = ix.image.read(next.at, usize::from(next.len)) else {
            return false;
         };
         let insn = Decoder::with_ip(64, code, next.at as u64, DecoderOptions::NONE).decode();
         insn.mnemonic() == Mnemonic::Sub
            && insn.op0_kind() == OpKind::Register
            && insn.op0_register() == Register::RSP
            && insn.op1_kind() == OpKind::Register
            && insn.op1_register() == Register::RAX
            && win64_is_chkstk(ix, target)
      },
      Isa::Aarch64 => {
         matches!(prev.op, Op::Imm { reg: 15, .. })
            && matches!(next.native, Native::Arm64(Insn::Other(0xCB2F_73FF)))
            && op::arm64_is_chkstk(ix.image, target)
      },
      _ => false,
   }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LoadExtend {
   /// Zero-extending full-register load (`movzx r32/r64, m8/m16`, `mov r32/r64, m32/m64`,
   /// arm64 `ldrb`/`ldrh`/`ldr`/`ldp`).
   Zero,
   /// Sign-extending load into 32-bit (`into_64: false`) or 64-bit (`into_64: true`).
   Sign { into_64: bool },
   /// Partial low-byte load (`mov r8, m8`) leaving upper register bits untouched.
   PartialByte,
   /// Unmodeled load conversion.
   Unknown,
}

fn step_load_extend(ix: &Index<'_>, step: &Step) -> LoadExtend {
   use iced_x86::{
      DecoderOptions,
      OpKind,
   };
   match ix.isa {
      Isa::X86_64 { .. } => {
         let Some(code) = ix.image.read(step.at, usize::from(step.len)) else {
            return LoadExtend::Unknown;
         };
         let insn = Decoder::with_ip(64, code, step.at as u64, DecoderOptions::NONE).decode();
         if insn.op0_kind() != OpKind::Register {
            return LoadExtend::Unknown;
         }
         let op0 = insn.op0_register();
         match insn.mnemonic() {
            Mnemonic::Movzx => {
               if op0.is_gpr32() || op0.is_gpr64() {
                  LoadExtend::Zero
               } else {
                  LoadExtend::Unknown
               }
            },
            Mnemonic::Mov => {
               if op0.is_gpr32() || op0.is_gpr64() {
                  LoadExtend::Zero
               } else if x86_is_low_gpr8(op0) {
                  LoadExtend::PartialByte
               } else {
                  LoadExtend::Unknown
               }
            },
            Mnemonic::Movsx | Mnemonic::Movsxd => {
               if op0.is_gpr32() {
                  LoadExtend::Sign { into_64: false }
               } else if op0.is_gpr64() {
                  LoadExtend::Sign { into_64: true }
               } else {
                  LoadExtend::Unknown
               }
            },
            Mnemonic::Pop if op0.is_gpr64() => LoadExtend::Zero,
            _ => LoadExtend::Unknown,
         }
      },
      Isa::Aarch64 => {
         let Some(raw) = ix.image.read(step.at, 4) else {
            return LoadExtend::Unknown;
         };
         let word = u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]);
         // Load pair (`ldp w`/`ldp x`/`ldpsw`).
         if word & 0x3E00_0000 == 0x2800_0000 && word & (1 << 22) != 0 {
            return match word >> 30 {
               0 | 2 => LoadExtend::Zero,
               1 => LoadExtend::Sign { into_64: true },
               _ => LoadExtend::Unknown,
            };
         }
         // Unsigned immediate or unscaled/indexed load (`ldr`/`ldrb`/`ldrh`/`ldrs*`).
         if word & 0x3B00_0000 == 0x3900_0000 || word & 0x3B20_0000 == 0x3800_0000 {
            let opc = (word >> 22) & 3;
            return match opc {
               1 => LoadExtend::Zero,
               2 => LoadExtend::Sign { into_64: true },
               3 => LoadExtend::Sign { into_64: false },
               _ => LoadExtend::Unknown,
            };
         }
         LoadExtend::Unknown
      },
      Isa::Thumb2 => LoadExtend::Unknown,
   }
}

const fn mask_bytes(value: u64, size: u8) -> u64 {
   match size {
      1 => value & 0xFF,
      2 => value & 0xFFFF,
      4 => value & 0xFFFF_FFFF,
      8 => value,
      _ => 0,
   }
}

#[expect(
   clippy::cast_possible_truncation,
   reason = "explicit width-checked truncations before sign extension"
)]
fn sign_extend_bytes(value: u64, size: u8, into_64: bool) -> Option<u64> {
   let signed: i64 = match size {
      1 => i64::from((value as u8).cast_signed()),
      2 => i64::from((value as u16).cast_signed()),
      4 => i64::from((value as u32).cast_signed()),
      8 => value.cast_signed(),
      _ => return None,
   };
   if into_64 {
      Some(signed.cast_unsigned())
   } else {
      Some(u64::from((signed as i32).cast_unsigned()))
   }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TagFlowVal {
   Unset,
   Imm(u64),
   LowByteImm(u8),
   EntryArg(Reg),
   LowByteEntryArg(Reg),
   Unknown,
}

impl TagFlowVal {
   const fn meet(self, other: Self) -> Self {
      match (self, other) {
         (Self::Unset, x) | (x, Self::Unset) => x,
         (Self::Imm(a), Self::Imm(b)) if a == b => Self::Imm(a),
         (Self::LowByteImm(a), Self::LowByteImm(b)) if a == b => Self::LowByteImm(a),
         (Self::Imm(a), Self::LowByteImm(b)) | (Self::LowByteImm(b), Self::Imm(a))
            if (a & 0xFF) == b as u64 =>
         {
            Self::LowByteImm(b)
         },
         (Self::EntryArg(a), Self::EntryArg(b)) if a == b => Self::EntryArg(a),
         (Self::LowByteEntryArg(a) | Self::EntryArg(a), Self::LowByteEntryArg(b))
         | (Self::LowByteEntryArg(a), Self::EntryArg(b))
            if a == b =>
         {
            Self::LowByteEntryArg(a)
         },
         _ => Self::Unknown,
      }
   }
}

fn resolve_loaded_tag(
   extend: LoadExtend,
   load_size: u8,
   stored_size: u8,
   val: TagFlowVal,
) -> TagFlowVal {
   if load_size > stored_size || !matches!(load_size, 1 | 2 | 4 | 8) {
      return TagFlowVal::Unknown;
   }
   match (val, extend) {
      (TagFlowVal::Imm(v), LoadExtend::Zero) => TagFlowVal::Imm(mask_bytes(v, load_size)),
      (TagFlowVal::Imm(v), LoadExtend::Sign { into_64 }) => {
         sign_extend_bytes(v, load_size, into_64).map_or(TagFlowVal::Unknown, TagFlowVal::Imm)
      },
      (TagFlowVal::Imm(v), LoadExtend::PartialByte) if load_size == 1 => {
         TagFlowVal::LowByteImm((v & 0xFF) as u8)
      },
      (TagFlowVal::EntryArg(arg), LoadExtend::Zero) => {
         if load_size == stored_size {
            TagFlowVal::EntryArg(arg)
         } else if load_size == 1 {
            TagFlowVal::LowByteEntryArg(arg)
         } else {
            TagFlowVal::Unknown
         }
      },
      (TagFlowVal::EntryArg(arg) | TagFlowVal::LowByteEntryArg(arg), LoadExtend::PartialByte)
         if load_size == 1 =>
      {
         TagFlowVal::LowByteEntryArg(arg)
      },
      (
         TagFlowVal::LowByteEntryArg(arg),
         LoadExtend::Zero | LoadExtend::Sign { .. },
      )
      | (TagFlowVal::EntryArg(arg), LoadExtend::Sign { .. })
         if load_size == 1 =>
      {
         TagFlowVal::LowByteEntryArg(arg)
      },
      _ => TagFlowVal::Unknown,
   }
}

fn resolve_narrow_move_tag(ix: &Index<'_>, step: &Step, src_val: TagFlowVal) -> TagFlowVal {
   use iced_x86::{
      DecoderOptions,
      OpKind,
   };
   match ix.isa {
      Isa::Aarch64 => {
         // 32-bit `mov w_dst, w_src` zero-extends low 32 bits to 64 bits.
         match src_val {
            TagFlowVal::Imm(v) => TagFlowVal::Imm(v & 0xFFFF_FFFF),
            TagFlowVal::LowByteImm(b) => TagFlowVal::LowByteImm(b),
            TagFlowVal::EntryArg(arg) | TagFlowVal::LowByteEntryArg(arg) => {
               TagFlowVal::LowByteEntryArg(arg)
            },
            TagFlowVal::Unset | TagFlowVal::Unknown => TagFlowVal::Unknown,
         }
      },
      Isa::X86_64 { .. } => {
         let Some(code) = ix.image.read(step.at, usize::from(step.len)) else {
            return TagFlowVal::Unknown;
         };
         let insn = Decoder::with_ip(64, code, step.at as u64, DecoderOptions::NONE).decode();
         if insn.op0_kind() != OpKind::Register || insn.op1_kind() != OpKind::Register {
            return TagFlowVal::Unknown;
         }
         let (op0, op1) = (insn.op0_register(), insn.op1_register());
         match insn.mnemonic() {
            Mnemonic::Mov if op0.is_gpr32() && op1.is_gpr32() => {
               match src_val {
                  TagFlowVal::Imm(v) => TagFlowVal::Imm(v & 0xFFFF_FFFF),
                  TagFlowVal::LowByteImm(b) => TagFlowVal::LowByteImm(b),
                  TagFlowVal::EntryArg(arg) | TagFlowVal::LowByteEntryArg(arg) => {
                     TagFlowVal::LowByteEntryArg(arg)
                  },
                  TagFlowVal::Unset | TagFlowVal::Unknown => TagFlowVal::Unknown,
               }
            },
            Mnemonic::Mov if x86_is_low_gpr8(op0) && x86_is_low_gpr8(op1) => {
               match src_val {
                  TagFlowVal::Imm(v) => TagFlowVal::LowByteImm((v & 0xFF) as u8),
                  TagFlowVal::LowByteImm(b) => TagFlowVal::LowByteImm(b),
                  TagFlowVal::EntryArg(arg) | TagFlowVal::LowByteEntryArg(arg) => {
                     TagFlowVal::LowByteEntryArg(arg)
                  },
                  TagFlowVal::Unset | TagFlowVal::Unknown => TagFlowVal::Unknown,
               }
            },
            Mnemonic::Movzx if (op0.is_gpr32() || op0.is_gpr64()) && x86_is_low_gpr8(op1) => {
               match src_val {
                  TagFlowVal::Imm(v) => TagFlowVal::Imm(v & 0xFF),
                  TagFlowVal::LowByteImm(b) => TagFlowVal::Imm(u64::from(b)),
                  TagFlowVal::EntryArg(arg) | TagFlowVal::LowByteEntryArg(arg) => {
                     TagFlowVal::LowByteEntryArg(arg)
                  },
                  TagFlowVal::Unset | TagFlowVal::Unknown => TagFlowVal::Unknown,
               }
            },
            Mnemonic::Movzx if (op0.is_gpr32() || op0.is_gpr64()) && op1.is_gpr16() => {
               match src_val {
                  TagFlowVal::Imm(v) => TagFlowVal::Imm(v & 0xFFFF),
                  TagFlowVal::LowByteImm(b) => TagFlowVal::LowByteImm(b),
                  TagFlowVal::EntryArg(arg) | TagFlowVal::LowByteEntryArg(arg) => {
                     TagFlowVal::LowByteEntryArg(arg)
                  },
                  TagFlowVal::Unset | TagFlowVal::Unknown => TagFlowVal::Unknown,
               }
            },
            Mnemonic::Movsx if (op0.is_gpr32() || op0.is_gpr64()) && x86_is_low_gpr8(op1) => {
               match src_val {
                  TagFlowVal::Imm(v) => {
                     sign_extend_bytes(v, 1, op0.is_gpr64())
                        .map_or(TagFlowVal::Unknown, TagFlowVal::Imm)
                  },
                  TagFlowVal::LowByteImm(b) => {
                     sign_extend_bytes(u64::from(b), 1, op0.is_gpr64())
                        .map_or(TagFlowVal::Unknown, TagFlowVal::Imm)
                  },
                  TagFlowVal::EntryArg(arg) | TagFlowVal::LowByteEntryArg(arg) => {
                     TagFlowVal::LowByteEntryArg(arg)
                  },
                  TagFlowVal::Unset | TagFlowVal::Unknown => TagFlowVal::Unknown,
               }
            },
            _ => TagFlowVal::Unknown,
         }
      },
      Isa::Thumb2 => TagFlowVal::Unknown,
   }
}

fn resolve_narrow_imm_tag(
   ix: &Index<'_>,
   step: &Step,
   prev: TagFlowVal,
   value: u64,
) -> TagFlowVal {
   use iced_x86::{
      DecoderOptions,
      OpKind,
   };
   let Isa::X86_64 { .. } = ix.isa else {
      return TagFlowVal::Unknown;
   };
   let Some(code) = ix.image.read(step.at, usize::from(step.len)) else {
      return TagFlowVal::Unknown;
   };
   let insn = Decoder::with_ip(64, code, step.at as u64, DecoderOptions::NONE).decode();
   if insn.op0_kind() != OpKind::Register {
      return TagFlowVal::Unknown;
   }
   let op0 = insn.op0_register();
   if x86_is_low_gpr8(op0) {
      match prev {
         TagFlowVal::Imm(old) => TagFlowVal::Imm((old & !0xFF) | (value & 0xFF)),
         _ => TagFlowVal::LowByteImm((value & 0xFF) as u8),
      }
   } else if op0.is_gpr16() {
      match prev {
         TagFlowVal::Imm(old) => TagFlowVal::Imm((old & !0xFFFF) | (value & 0xFFFF)),
         _ => TagFlowVal::LowByteImm((value & 0xFF) as u8),
      }
   } else {
      TagFlowVal::Unknown
   }
}

fn store_tag_val(val: TagFlowVal, size: u8) -> Option<TagFlowVal> {
   if !matches!(size, 1 | 2 | 4 | 8) {
      return None;
   }
   match val {
      TagFlowVal::Imm(v) => Some(TagFlowVal::Imm(mask_bytes(v, size))),
      TagFlowVal::LowByteImm(b) if size == 1 => Some(TagFlowVal::Imm(u64::from(b))),
      TagFlowVal::EntryArg(arg) => {
         if size == 1 {
            Some(TagFlowVal::LowByteEntryArg(arg))
         } else {
            Some(TagFlowVal::EntryArg(arg))
         }
      },
      TagFlowVal::LowByteEntryArg(arg) if size == 1 => Some(TagFlowVal::LowByteEntryArg(arg)),
      _ => None,
   }
}

#[derive(Clone, PartialEq, Eq)]
struct TagFlowState {
   reachable:         bool,
   all_stack_escaped: bool,
   regs:              [TagFlowVal; 32],
   frame:             [ModalFramePtr; 32],
   /// Unescaped stack slots mapped to `(stored_width, value)`.
   slots:             BTreeMap<isize, (u8, TagFlowVal)>,
}

impl TagFlowState {
   const fn unreachable() -> Self {
      Self {
         reachable:         false,
         all_stack_escaped: false,
         regs:              [TagFlowVal::Unset; 32],
         frame:             [ModalFramePtr::Unset; 32],
         slots:             BTreeMap::new(),
      }
   }

   fn entry(isa: Isa) -> Self {
      let mut regs = [TagFlowVal::Unknown; 32];
      for arg_idx in 0..4 {
         if let Some(arg) = isa.arg(arg_idx) {
            regs[usize::from(arg)] = TagFlowVal::EntryArg(arg);
         }
      }
      Self {
         reachable: true,
         all_stack_escaped: false,
         regs,
         frame: entry_frame_ptrs(isa),
         slots: BTreeMap::new(),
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
      let mut changed = if other.all_stack_escaped && !self.all_stack_escaped {
         self.all_stack_escaped = true;
         self.slots.clear();
         true
      } else {
         false
      };
      for (dst, &src) in self.regs.iter_mut().zip(&other.regs) {
         let joined = dst.meet(src);
         if joined != *dst {
            *dst = joined;
            changed = true;
         }
      }
      for (dst, &src) in self.frame.iter_mut().zip(&other.frame) {
         let joined = dst.meet(src);
         if joined != *dst {
            *dst = joined;
            changed = true;
         }
      }
      let before_len = self.slots.len();
      if self.all_stack_escaped {
         self.slots.clear();
      } else {
         self
            .slots
            .retain(|slot, val| other.slots.get(slot) == Some(val));
      }
      changed || self.slots.len() != before_len
   }

   fn invalidate_slot_range(&mut self, start: isize, size: usize) {
      let Ok(len) = isize::try_from(size) else {
         self.slots.clear();
         return;
      };
      let Some(end) = start.checked_add(len) else {
         self.slots.clear();
         return;
      };
      self.slots.retain(|&slot, &mut (width, _)| {
         slot
            .checked_add(isize::from(width))
            .is_some_and(|slot_end| slot_end <= start || slot >= end)
      });
   }
}

fn tag_slot_escaped(escaped: &BTreeSet<isize>, slot: isize, width: u8) -> bool {
   let Some(end) = slot.checked_add(isize::from(width)) else {
      return true;
   };
   escaped.range(slot..end).next().is_some()
}

/// Forward MUST-dataflow resolving the exact value or incoming argument held
/// in `param` at `edge.index` -> `edge.callee`, invalidating overlapping stack
/// writes, call clobbers, Win64 home-space spills, and escaped stack slots.
#[expect(
   clippy::too_many_lines,
   reason = "fixed-point MUST-dataflow proving button tag constants and forwarded arguments across CFG and spills"
)]
fn resolve_param_at_call(
   ix: &Index<'_>,
   parent_fn: &Func<'_>,
   edge: CallEdge,
   param: Reg,
) -> TagFlowVal {
   const MAX_PASSES: usize = 64;
   let (steps, by_addr) = flatten_unrebased_with_addr_map(ix, parent_fn);
   let Some(call_step) = steps.get(edge.index) else {
      return TagFlowVal::Unknown;
   };
   if !matches!(call_step.op, Op::Call(c) | Op::Jump(c) if c == edge.callee) {
      return TagFlowVal::Unknown;
   }
   if steps.iter().any(flow::jumps_away) {
      return TagFlowVal::Unknown;
   }
   let isa = ix.isa;
   let func_range = parent_fn.start..parent_fn.end;
   let mut escaped = BTreeSet::new();
   let mut stack_arg_cache: HashMap<usize, Option<isize>> = HashMap::new();
   let mut in_states = vec![TagFlowState::unreachable(); steps.len()];
   in_states[0] = TagFlowState::entry(isa);

   for _ in 0..MAX_PASSES {
      let mut changed = false;
      for (idx, step) in steps.iter().enumerate() {
         if !in_states[idx].reachable {
            continue;
         }
         let before = in_states[idx].clone();
         let mut out = before.clone();
         for (reg, slot) in out.regs.iter_mut().enumerate() {
            if step.writes & (1 << reg) != 0 {
               *slot = TagFlowVal::Unknown;
            }
         }
         clear_modal_frame_regs(&mut out.frame, step.writes);

         if flow::calls(step) {
            if is_verified_chkstk(ix, &steps, idx) {
               let clobbers = chkstk_clobbers(isa);
               for (reg, slot) in out.regs.iter_mut().enumerate() {
                  if clobbers & (1 << reg) != 0 {
                     *slot = TagFlowVal::Unknown;
                  }
               }
               clear_modal_frame_regs(&mut out.frame, clobbers);
               match before.frame[usize::from(isa.sp())] {
                  ModalFramePtr::Stack(sp_off) => {
                     out.slots.retain(|&slot, _| slot >= sp_off);
                  },
                  _ => out.slots.clear(),
               }
            } else {
               let is_ro_leaf = matches!(step.op, Op::Call(c) if callee_is_read_only_leaf(ix, c));
               let mut exposes_stack = false;
               for reg in
                  std::iter::once(isa.sret()).chain((0..8).filter_map(|index| isa.arg(index)))
               {
                  if matches!(
                     before.frame[usize::from(reg)],
                     ModalFramePtr::Stack(_) | ModalFramePtr::MayAliasStack
                  ) {
                     exposes_stack = true;
                  }
               }
               if exposes_stack && !is_ro_leaf {
                  // A callee receiving any stack pointer may write through
                  // positive or negative offsets from it (e.g. `[rcx+8]`), so
                  // invalidate all tag spills unless proven read-only.
                  out.all_stack_escaped = true;
                  out.slots.clear();
               } else if !is_ro_leaf && !out.slots.is_empty() {
                  match before.frame[usize::from(isa.sp())] {
                     ModalFramePtr::Stack(sp_off) => {
                        let home = if matches!(isa, Isa::X86_64 { win64: true }) {
                           0x20
                        } else {
                           0
                        };
                        let min_safe = match step.op {
                           Op::Call(callee) => {
                              (*stack_arg_cache
                                 .entry(callee)
                                 .or_insert_with(|| callee_stack_arg_bytes(ix, callee)))
                              .and_then(|arg_bytes| {
                                 sp_off.checked_add(home)?.checked_add(arg_bytes)
                              })
                           },
                           _ => None,
                        };
                        if let Some(min_safe) = min_safe {
                           out.slots.retain(|&slot, _| slot >= min_safe);
                        } else {
                           out.slots.clear();
                        }
                     },
                     _ => out.slots.clear(),
                  }
               }
               for (reg, slot) in out.regs.iter_mut().enumerate() {
                  if isa.caller_saved() & (1 << reg) != 0 {
                     *slot = TagFlowVal::Unknown;
                  }
               }
               clear_modal_frame_regs(&mut out.frame, isa.caller_saved());
            }
         } else {
            let mut handled_mem_write = false;
            match step.op {
               Op::Imm { reg, value } => {
                  if step.narrow {
                     out.regs[usize::from(reg)] =
                        resolve_narrow_imm_tag(ix, step, before.regs[usize::from(reg)], value);
                  } else {
                     out.regs[usize::from(reg)] = TagFlowVal::Imm(value);
                     out.frame[usize::from(reg)] = ModalFramePtr::Disjoint;
                  }
               },
               Op::Addr { reg, .. } => {
                  out.frame[usize::from(reg)] = ModalFramePtr::Disjoint;
               },
               Op::Move { dst, src } => {
                  if step.narrow {
                     out.regs[usize::from(dst)] =
                        resolve_narrow_move_tag(ix, step, before.regs[usize::from(src)]);
                  } else {
                     out.regs[usize::from(dst)] = before.regs[usize::from(src)];
                     out.frame[usize::from(dst)] = before.frame[usize::from(src)];
                  }
               },
               Op::Offset { reg, base, offset } if !step.narrow => {
                  let next_frame = before.frame[usize::from(base)].offset(offset);
                  out.frame[usize::from(reg)] = next_frame;
                  if reg != isa.sp()
                     && let ModalFramePtr::Stack(slot) = next_frame
                     && escaped.insert(slot)
                  {
                     changed = true;
                     out.slots
                        .retain(|&k, &mut (w, _)| !tag_slot_escaped(&escaped, k, w));
                     for state in &mut in_states {
                        state
                           .slots
                           .retain(|&k, &mut (w, _)| !tag_slot_escaped(&escaped, k, w));
                     }
                  }
                  if offset == 0 {
                     out.regs[usize::from(reg)] = before.regs[usize::from(base)];
                  }
               },
               Op::Store {
                  value,
                  base,
                  offset,
                  size,
               } => {
                  handled_mem_write = true;
                  if let Value::Reg(src) = value
                     && (isa != Isa::Aarch64 || src != 31)
                  {
                     match before.frame[usize::from(src)] {
                        ModalFramePtr::Stack(slot) => {
                           if escaped.insert(slot) {
                              changed = true;
                              out.slots
                                 .retain(|&k, &mut (w, _)| !tag_slot_escaped(&escaped, k, w));
                              for state in &mut in_states {
                                 state
                                    .slots
                                    .retain(|&k, &mut (w, _)| !tag_slot_escaped(&escaped, k, w));
                              }
                           }
                        },
                        ModalFramePtr::MayAliasStack => {
                           out.all_stack_escaped = true;
                           out.slots.clear();
                        },
                        ModalFramePtr::Disjoint | ModalFramePtr::Unset => {},
                     }
                  }
                  match before.frame[usize::from(base)] {
                     ModalFramePtr::Stack(base_off) => {
                        if let Some(slot) = base_off.checked_add(offset) {
                           out.invalidate_slot_range(slot, usize::from(size));
                           let raw = match value {
                              Value::Reg(src) if isa == Isa::Aarch64 && src == 31 => {
                                 TagFlowVal::Imm(0)
                              },
                              Value::Reg(src) => {
                                 if matches!(isa, Isa::X86_64 { .. }) && size == 1 {
                                    ix.image
                                       .read(step.at, usize::from(step.len))
                                       .map_or(TagFlowVal::Unknown, |code| {
                                          let insn = Decoder::with_ip(
                                             64,
                                             code,
                                             step.at as u64,
                                             iced_x86::DecoderOptions::NONE,
                                          )
                                          .decode();
                                          if insn.op1_kind() != iced_x86::OpKind::Register {
                                             TagFlowVal::Unknown
                                          } else if x86_is_low_gpr(insn.op1_register()) {
                                             before.regs[usize::from(src)]
                                          } else if matches!(
                                             insn.op1_register(),
                                             iced_x86::Register::AH
                                                | iced_x86::Register::CH
                                                | iced_x86::Register::DH
                                                | iced_x86::Register::BH
                                          ) && let TagFlowVal::Imm(v) =
                                             before.regs[usize::from(src)]
                                          {
                                             TagFlowVal::LowByteImm(v.to_le_bytes()[1])
                                          } else {
                                             TagFlowVal::Unknown
                                          }
                                       })
                                 } else {
                                    before.regs[usize::from(src)]
                                 }
                              },
                              Value::Imm(v) => TagFlowVal::Imm(v),
                           };
                           if !out.all_stack_escaped
                              && let Some(stored) = store_tag_val(raw, size)
                              && !tag_slot_escaped(&escaped, slot, size)
                           {
                              out.slots.insert(slot, (size, stored));
                           }
                        } else {
                           out.slots.clear();
                        }
                     },
                     ModalFramePtr::Disjoint => {},
                     ModalFramePtr::MayAliasStack | ModalFramePtr::Unset => {
                        out.slots.clear();
                     },
                  }
               },
               Op::StorePair {
                  values: [first, second],
                  base,
                  offset,
                  size,
               } => {
                  handled_mem_write = true;
                  for src in [first, second] {
                     if isa == Isa::Aarch64 && src == 31 {
                        continue;
                     }
                     match before.frame[usize::from(src)] {
                        ModalFramePtr::Stack(slot) => {
                           if escaped.insert(slot) {
                              changed = true;
                              out.slots
                                 .retain(|&k, &mut (w, _)| !tag_slot_escaped(&escaped, k, w));
                              for state in &mut in_states {
                                 state
                                    .slots
                                    .retain(|&k, &mut (w, _)| !tag_slot_escaped(&escaped, k, w));
                              }
                           }
                        },
                        ModalFramePtr::MayAliasStack => {
                           out.all_stack_escaped = true;
                           out.slots.clear();
                        },
                        ModalFramePtr::Disjoint | ModalFramePtr::Unset => {},
                     }
                  }
                  match before.frame[usize::from(base)] {
                     ModalFramePtr::Stack(base_off) => {
                        if let Some(slot) = base_off.checked_add(offset) {
                           out.invalidate_slot_range(slot, usize::from(size) * 2);
                           if !out.all_stack_escaped
                              && let Some(v1) = store_tag_val(before.regs[usize::from(first)], size)
                              && !tag_slot_escaped(&escaped, slot, size)
                           {
                              out.slots.insert(slot, (size, v1));
                           }
                           if !out.all_stack_escaped
                              && let Some(next_slot) = slot.checked_add(isize::from(size))
                              && let Some(v2) =
                                 store_tag_val(before.regs[usize::from(second)], size)
                              && !tag_slot_escaped(&escaped, next_slot, size)
                           {
                              out.slots.insert(next_slot, (size, v2));
                           }
                        } else {
                           out.slots.clear();
                        }
                     },
                     ModalFramePtr::Disjoint => {},
                     ModalFramePtr::MayAliasStack | ModalFramePtr::Unset => {
                        out.slots.clear();
                     },
                  }
               },
               Op::Load {
                  reg,
                  base,
                  offset,
                  size,
               } => {
                  let low_dst = !matches!(isa, Isa::X86_64 { .. })
                     || size != 1
                     || ix.image.read(step.at, usize::from(step.len)).is_some_and(|code| {
                        let insn = Decoder::with_ip(
                           64,
                           code,
                           step.at as u64,
                           iced_x86::DecoderOptions::NONE,
                        )
                        .decode();
                        insn.op0_kind() == iced_x86::OpKind::Register
                           && x86_is_low_gpr(insn.op0_register())
                     });
                  if low_dst
                     && (isa != Isa::Aarch64 || reg != 31)
                     && let ModalFramePtr::Stack(base_off) = before.frame[usize::from(base)]
                     && let Some(slot) = base_off.checked_add(offset)
                     && let Some(&(stored_size, val)) = before.slots.get(&slot)
                  {
                     let extend = step_load_extend(ix, step);
                     let resolved = resolve_loaded_tag(extend, size, stored_size, val);
                     out.regs[usize::from(reg)] = resolved;
                     if resolved != TagFlowVal::Unknown && extend != LoadExtend::PartialByte {
                        out.frame[usize::from(reg)] = ModalFramePtr::Disjoint;
                     }
                  }
               },
               Op::LoadPair {
                  regs: [first, second],
                  base,
                  offset,
                  size,
               } => {
                  if let ModalFramePtr::Stack(base_off) = before.frame[usize::from(base)]
                     && let Some(slot) = base_off.checked_add(offset)
                  {
                     let extend = step_load_extend(ix, step);
                     if (isa != Isa::Aarch64 || first != 31)
                        && let Some(&(stored_size, val)) = before.slots.get(&slot)
                     {
                        let resolved = resolve_loaded_tag(extend, size, stored_size, val);
                        out.regs[usize::from(first)] = resolved;
                        if resolved != TagFlowVal::Unknown && extend != LoadExtend::PartialByte {
                           out.frame[usize::from(first)] = ModalFramePtr::Disjoint;
                        }
                     }
                     if (isa != Isa::Aarch64 || second != 31)
                        && let Some(next_slot) = slot.checked_add(isize::from(size))
                        && let Some(&(stored_size, val)) = before.slots.get(&next_slot)
                     {
                        let resolved = resolve_loaded_tag(extend, size, stored_size, val);
                        out.regs[usize::from(second)] = resolved;
                        if resolved != TagFlowVal::Unknown && extend != LoadExtend::PartialByte {
                           out.frame[usize::from(second)] = ModalFramePtr::Disjoint;
                        }
                     }
                  }
               },
               _ => {},
            }
            if !handled_mem_write {
               match step.mem_write {
                  MemWrite::None => {
                     if let Op::Atomic { base, .. } = step.op
                        && before.frame[usize::from(base)] != ModalFramePtr::Disjoint
                     {
                        out.slots.clear();
                     }
                  },
                  MemWrite::Base { base, offset, size } => {
                     match before.frame[usize::from(base)] {
                        ModalFramePtr::Stack(base_off) => {
                           if let Some(slot) = base_off.checked_add(offset) {
                              out.invalidate_slot_range(slot, usize::from(size));
                           } else {
                              out.slots.clear();
                           }
                        },
                        ModalFramePtr::Disjoint => {},
                        ModalFramePtr::MayAliasStack | ModalFramePtr::Unset => {
                           out.slots.clear();
                        },
                     }
                  },
                  MemWrite::Unknown => out.slots.clear(),
               }
            }
         }
         if let Some((reg, by)) = step.writeback {
            out.regs[usize::from(reg)] = TagFlowVal::Unknown;
            out.frame[usize::from(reg)] = before.frame[usize::from(reg)].offset(by);
         }
         match step.op {
            Op::Branch(target) => {
               if idx + 1 < steps.len() {
                  changed |= in_states[idx + 1].meet_from(&out);
               }
               let Some(&target_idx) = by_addr.get(&target) else {
                  return TagFlowVal::Unknown;
               };
               changed |= in_states[target_idx].meet_from(&out);
            },
            Op::Jump(target) => {
               if func_range.contains(&target) {
                  let Some(&target_idx) = by_addr.get(&target) else {
                     return TagFlowVal::Unknown;
                  };
                  changed |= in_states[target_idx].meet_from(&out);
               }
            },
            Op::Ret => {},
            _ => {
               if idx + 1 < steps.len() {
                  changed |= in_states[idx + 1].meet_from(&out);
               }
            },
         }
      }
      if !changed {
         return if in_states[edge.index].reachable {
            in_states[edge.index].regs[usize::from(param)]
         } else {
            TagFlowVal::Unknown
         };
      }
   }
   TagFlowVal::Unknown
}

/// Decodes the `MouseButton` discriminant supplied along one exact call path
/// ending at an `on_mouse_down` helper, checking whether the setter stores its
/// argument into the exact capture slot whose equality admits the wrapper to
/// `Hitbox::is_hovered`, or falling back to a proven admitting constant before
/// `Hitbox::is_hovered`.
fn resolve_path_button_tag(ix: &Index<'_>, path: &[CallEdge], button_offset: usize) -> Option<u8> {
   let last = path.last()?;
   let button_arg = ix.isa.arg(1)?;
   let phase = ix.isa.arg(2)?;
   let button_off = isize::try_from(button_offset).ok()?;
   let target_fn = ix.func(last.callee).ok()?;
   let (target_steps, target_by_addr) = flatten_unrebased_with_addr_map(ix, &target_fn);
   let vtable = target_steps
      .iter()
      .rev()
      .find_map(|step| matches!(step.op, Op::Addr { reg, .. } if reg == phase).then_some(step.op))
      .and_then(|op| match op {
         Op::Addr { target, .. } => Some(target),
         _ => None,
      })?;
   let wrapper_addr = ix.image.read_usize(vtable + 0x28)?;
   let wrapper = ix.func(wrapper_addr).ok()?;
   let wrapper_range = wrapper.start..wrapper.end;
   let (wrapper_steps, wrapper_by_addr) = flatten_unrebased_with_addr_map(ix, &wrapper);
   let hovered_idx = wrapper_hovered_idx(ix, &wrapper_steps)?;
   let wrapper_cfg = WrapperCfg {
      steps: &wrapper_steps,
      by_addr: &wrapper_by_addr,
      range: &wrapper_range,
      hovered_idx,
   };
   let captured_offsets = captured_button_offsets(
      ix,
      &target_fn,
      &target_steps,
      &target_by_addr,
      button_arg,
      phase,
      vtable,
   );
   let captures_button = captured_offsets.into_iter().any(|capture_off| {
      wrapper_compares_captured_button(ix, &wrapper_cfg, button_off, capture_off)
   });
   if !captures_button {
      let mut counts = HashMap::new();
      count_wrapper_button_tags(ix, &wrapper_cfg, button_arg, button_off, &mut counts);
      return (counts.len() == 1).then(|| counts.into_keys().next()).flatten();
   }
   let mut param = button_arg;
   for &edge in path.iter().rev() {
      let parent_fn = ix.func(edge.caller).ok()?;
      match resolve_param_at_call(ix, &parent_fn, edge, param) {
         TagFlowVal::Imm(value) => {
            let byte = (value & 0xFF) as u8;
            if byte <= 16 {
               return Some(byte);
            }
            return None;
         },
         TagFlowVal::LowByteImm(value) if value <= 16 => return Some(value),
         TagFlowVal::EntryArg(entry) | TagFlowVal::LowByteEntryArg(entry) => param = entry,
         TagFlowVal::LowByteImm(_) | TagFlowVal::Unset | TagFlowVal::Unknown => return None,
      }
   }
   None
}

fn wrapper_tests_phase(ix: &Index<'_>, step: &Step, phase: Reg) -> bool {
   match step.native {
      Native::X86(Mnemonic::Test) => {
         ix.image
            .read(step.at, usize::from(step.len))
            .is_some_and(|code| {
               let insn = Decoder::with_ip(64, code, step.at as u64, 0).decode();
               let tested = insn.op0_register().full_register();
               insn.op1_register().full_register() == tested
                  && tested.is_gpr64()
                  && usize::from(phase) == tested.number()
            })
      },
      Native::Arm64(Insn::Cbz { rt, .. } | Insn::Tbz { rt, bit: 0, .. }) => rt == phase,
      _ => false,
   }
}

/// `Interactivity::on_mouse_down(self, ..)`, adding the listener `Vec` to
/// `self` and pushing a vtable whose `call(self, event, phase, hitbox, ..)`
/// skips all but the bubble phase, reads the button, and clears
/// `propagate_event` when `Hitbox::is_hovered`.
fn on_mouse_down(
   ix: &Index<'_>,
   func: &Func<'_>,
   interactivity_size: usize,
   outlined: bool,
) -> Option<Dismiss> {
   let isa = ix.isa;
   let [first, event, phase, hitbox] = [0, 1, 2, 3].map(|index| isa.arg(index));
   let (first, event, phase, hitbox) = (first?, event?, phase?, hitbox?);
   let steps = func.flat_steps();
   let lea = steps
      .iter()
      .rposition(|step| matches!(step.op, Op::Addr { reg, .. } if reg == phase))?;
   let Op::Addr { target: vtable, .. } = steps[lea].op else {
      return None;
   };
   let mut listeners = None;
   flow::follow(isa, &steps, first, |step, holds| {
      if let Op::Offset { base, offset, .. } = step.op
         && holds(base)
         && listeners.is_none()
      {
         listeners = usize::try_from(offset)
            .ok()
            .filter(|&vec| vec > 0 && vec + 0x18 <= interactivity_size);
      }
   });
   let listener_push = steps[lea + 1..].iter().find_map(|step| {
      match step.op {
         Op::Call(target) => Some(target),
         Op::Jump(target) if !(func.start..func.end).contains(&target) => Some(target),
         _ => None,
      }
   })?;
   if !ix.image.is_code(listener_push) {
      return None;
   }

   let wrapper = ix.func(ix.image.read_usize(vtable + 0x28)?).ok()?;
   let wrapper = if outlined { wrapper.flat_steps() } else { wrapper.steps() };
   if !wrapper
      .iter()
      .take(6)
      .any(|step| wrapper_tests_phase(ix, step, phase))
   {
      return None;
   }
   let hovered = wrapper
      .iter()
      .position(|step| matches!(step.op, Op::Move { dst, src } if dst == first && src == hitbox))?;
   let (at, hitbox_is_hovered) =
      wrapper
         .iter()
         .enumerate()
         .skip(hovered)
         .take(3)
         .find_map(|(at, step)| {
            match step.op {
               Op::Call(target) => Some((at, target)),
               _ => None,
            }
         })?;
   let reads_event = wrapper[..at].iter().any(|step| {
      matches!(
         step.op,
         Op::Load { base, size: 1, .. } | Op::CmpMem { base, size: 1, .. } if base == event
      )
   });
   let (proven_read, button) = event_button_offset(ix, &wrapper[..at], event);
   if !(reads_event || proven_read) || !ix.image.is_code(hitbox_is_hovered) {
      return None;
   }
   let after = &wrapper[at + 1..wrapper.len().min(at + 5)];
   let branch = after
      .iter()
      .position(|step| matches!(step.op, Op::Branch(_)))?;
   let propagate_event = after[branch + 1..].iter().find_map(|step| {
      match step.op {
         Op::Store {
            value,
            offset,
            size: 1,
            ..
         } if value == Value::Imm(0) || Some(value) == isa.zero().map(Value::Reg) => {
            usize::try_from(offset)
               .ok()
               .filter(|&offset| offset < 0x10000)
         },
         _ => None,
      }
   })?;
   Some(Dismiss {
      mouse_down_listeners: listeners?,
      listener_push,
      hitbox_is_hovered,
      propagate_event,
      // Carries `button_offset` out for `dismiss()` to resolve `left`/`right`,
      // or `None` when the wrapper reads more than one event byte offset.
      button,
   })
}

/// Checks whether `prefix` reads any byte through `event` (tracking moves and
/// clearing overwritten/writeback/called registers) and, when every byte read
/// uses one unique offset without modifying a tracked base via writeback,
/// returns a placeholder [`MouseButtonLayout`] carrying it.
fn event_button_offset(
   ix: &Index<'_>,
   prefix: &[Step],
   event: Reg,
) -> (bool, Option<MouseButtonLayout>) {
   let (mut offsets, base_mutated) = event_byte_reads(ix, prefix, event);
   if offsets.is_empty() {
      return (false, None);
   }
   if base_mutated {
      return (true, None);
   }
   offsets.sort_unstable();
   offsets.dedup();
   let layout = match offsets[..] {
      [offset] => Some(MouseButtonLayout { offset, left: 0, right: 0 }),
      _ => None,
   };
   (true, layout)
}

/// Byte offsets read or compared through `event` (or registers copied from it
/// or reloaded from an unoverwritten, unescaped stack spill) in `prefix`,
/// clearing written registers, writeback bases, overwritten or callee-exposed
/// spills, and caller-saved registers at calls while preserving callee-saved
/// aliases and provably disjoint spills. Also reports whether any writeback
/// mutated a tracked event register so callers never accept pre-writeback
/// offsets as the sole layout.
#[expect(
   clippy::too_many_lines,
   reason = "tracks event-pointer registers and unescaped stack spills across moves, stores, reloads, and calls"
)]
fn event_byte_reads(ix: &Index<'_>, prefix: &[Step], event: Reg) -> (Vec<usize>, bool) {
   let isa = ix.isa;
   let caller_saved = isa.caller_saved();
   let mut offsets = Vec::new();
   let mut event_regs: u32 = 1 << event;
   let mut frame = entry_frame_ptrs(isa);
   let mut event_slots = BTreeSet::<isize>::new();
   let mut stack_escaped = false;
   let mut base_mutated = false;
   let invalidate = |slots: &mut BTreeSet<isize>, start: isize, size: usize| {
      let Ok(len) = isize::try_from(size) else {
         slots.clear();
         return;
      };
      let Some(end) = start.checked_add(len) else {
         slots.clear();
         return;
      };
      slots.retain(|&existing| {
         existing
            .checked_add(8)
            .is_some_and(|slot_end| slot_end <= start || existing >= end)
      });
   };
   for (idx, &step) in prefix.iter().enumerate() {
      if let Op::Load {
         base,
         offset,
         size: 1,
         ..
      }
      | Op::CmpMem {
         base,
         offset,
         size: 1,
         ..
      } = step.op
         && event_regs & (1 << base) != 0
         && let Ok(off) = usize::try_from(offset)
      {
         offsets.push(off);
      }
      let before_event = event_regs;
      let before_frame = frame;
      event_regs &= !step.writes;
      clear_modal_frame_regs(&mut frame, step.writes);

      if flow::calls(&step) {
         if is_verified_chkstk(ix, prefix, idx) {
            let clobbers = chkstk_clobbers(isa);
            event_regs &= !clobbers;
            clear_modal_frame_regs(&mut frame, clobbers);
            match before_frame[usize::from(isa.sp())] {
               ModalFramePtr::Stack(sp_off) => {
                  event_slots.retain(|&slot| slot >= sp_off);
               },
               _ => event_slots.clear(),
            }
         } else {
            let mut exposes_stack = stack_escaped;
            for reg in
               std::iter::once(isa.sret()).chain((0..8).filter_map(|index| isa.arg(index)))
            {
               if !matches!(before_frame[usize::from(reg)], ModalFramePtr::Disjoint) {
                  exposes_stack = true;
               }
            }
            if exposes_stack {
               stack_escaped = true;
               event_slots.clear();
            } else {
               match before_frame[usize::from(isa.sp())] {
                  ModalFramePtr::Stack(sp_off) => {
                     let home = if matches!(isa, Isa::X86_64 { win64: true }) {
                        0x20
                     } else {
                        0
                     };
                     let min_safe = match step.op {
                        Op::Call(callee) => {
                           callee_stack_arg_bytes(ix, callee).and_then(|arg_bytes| {
                              sp_off.checked_add(home)?.checked_add(arg_bytes)
                           })
                        },
                        _ => None,
                     };
                     if let Some(min_safe) = min_safe {
                        event_slots.retain(|&slot| slot >= min_safe);
                     } else {
                        event_slots.clear();
                     }
                  },
                  _ => event_slots.clear(),
               }
            }
            event_regs &= !caller_saved;
            clear_modal_frame_regs(&mut frame, caller_saved);
         }
      } else {
         let mut handled_mem_write = false;
         match step.op {
            Op::Move { dst, src } if !step.narrow => {
               frame[usize::from(dst)] = before_frame[usize::from(src)];
               if before_event & (1 << src) != 0 {
                  event_regs |= 1 << dst;
               }
            },
            Op::Offset { reg, base, offset } if !step.narrow => {
               frame[usize::from(reg)] = before_frame[usize::from(base)].offset(offset);
               if offset == 0 && before_event & (1 << base) != 0 {
                  event_regs |= 1 << reg;
               }
            },
            Op::Addr { reg, .. } => {
               frame[usize::from(reg)] = ModalFramePtr::Disjoint;
            },
            Op::Imm { reg, .. } if !step.narrow => {
               frame[usize::from(reg)] = ModalFramePtr::Disjoint;
            },
            Op::Store {
               value,
               base,
               offset,
               size,
            } => {
               handled_mem_write = true;
               if let Value::Reg(src) = value
                  && (isa != Isa::Aarch64 || src != 31)
                  && matches!(before_frame[usize::from(src)], ModalFramePtr::Stack(_))
               {
                  stack_escaped = true;
               }
               match before_frame[usize::from(base)] {
                  ModalFramePtr::Stack(base_off) => {
                     if let Some(slot) = base_off.checked_add(offset) {
                        invalidate(&mut event_slots, slot, usize::from(size));
                        if size == 8
                           && let Value::Reg(src) = value
                           && (isa != Isa::Aarch64 || src != 31)
                           && before_event & (1 << src) != 0
                        {
                           event_slots.insert(slot);
                        }
                     } else {
                        event_slots.clear();
                     }
                  },
                  ModalFramePtr::Disjoint => {},
                  ModalFramePtr::MayAliasStack | ModalFramePtr::Unset => event_slots.clear(),
               }
            },
            Op::StorePair {
               values: [first, second],
               base,
               offset,
               size,
            } => {
               handled_mem_write = true;
               if ((isa != Isa::Aarch64 || first != 31)
                  && matches!(before_frame[usize::from(first)], ModalFramePtr::Stack(_)))
                  || ((isa != Isa::Aarch64 || second != 31)
                     && matches!(before_frame[usize::from(second)], ModalFramePtr::Stack(_)))
               {
                  stack_escaped = true;
               }
               match before_frame[usize::from(base)] {
                  ModalFramePtr::Stack(base_off) => {
                     if let Some(slot) = base_off.checked_add(offset) {
                        invalidate(&mut event_slots, slot, usize::from(size) * 2);
                        if size == 8 {
                           if before_event & (1 << first) != 0 {
                              event_slots.insert(slot);
                           }
                           if before_event & (1 << second) != 0
                              && let Some(hi) = slot.checked_add(8)
                           {
                              event_slots.insert(hi);
                           }
                        }
                     } else {
                        event_slots.clear();
                     }
                  },
                  ModalFramePtr::Disjoint => {},
                  ModalFramePtr::MayAliasStack | ModalFramePtr::Unset => event_slots.clear(),
               }
            },
            Op::Load {
               reg,
               base,
               offset,
               size: 8,
            } => {
               if (isa != Isa::Aarch64 || reg != 31)
                  && let ModalFramePtr::Stack(base_off) = before_frame[usize::from(base)]
                  && let Some(slot) = base_off.checked_add(offset)
                  && event_slots.contains(&slot)
               {
                  event_regs |= 1 << reg;
                  frame[usize::from(reg)] = ModalFramePtr::Disjoint;
               }
            },
            Op::LoadPair {
               regs: [first, second],
               base,
               offset,
               size: 8,
            } => {
               if let ModalFramePtr::Stack(base_off) = before_frame[usize::from(base)]
                  && let Some(slot) = base_off.checked_add(offset)
               {
                  if (isa != Isa::Aarch64 || first != 31) && event_slots.contains(&slot) {
                     event_regs |= 1 << first;
                     frame[usize::from(first)] = ModalFramePtr::Disjoint;
                  }
                  if (isa != Isa::Aarch64 || second != 31)
                     && let Some(hi) = slot.checked_add(8)
                     && event_slots.contains(&hi)
                  {
                     event_regs |= 1 << second;
                     frame[usize::from(second)] = ModalFramePtr::Disjoint;
                  }
               }
            },
            _ => {},
         }
         if !handled_mem_write {
            match step.mem_write {
               MemWrite::None => {
                  if let Op::Atomic { base, .. } = step.op
                     && before_frame[usize::from(base)] != ModalFramePtr::Disjoint
                  {
                     event_slots.clear();
                  }
               },
               MemWrite::Base { base, offset, size } => {
                  match before_frame[usize::from(base)] {
                     ModalFramePtr::Stack(base_off) => {
                        if let Some(slot) = base_off.checked_add(offset) {
                           invalidate(&mut event_slots, slot, usize::from(size));
                        } else {
                           event_slots.clear();
                        }
                     },
                     ModalFramePtr::Disjoint => {},
                     ModalFramePtr::MayAliasStack | ModalFramePtr::Unset => event_slots.clear(),
                  }
               },
               MemWrite::Unknown => event_slots.clear(),
            }
         }
      }
      if let Some((reg, by)) = step.writeback {
         if before_event & (1 << reg) != 0 {
            base_mutated = true;
         }
         event_regs &= !(1 << reg);
         frame[usize::from(reg)] = before_frame[usize::from(reg)].offset(by);
      }
   }
   (offsets, base_mutated)
}

/// Tallies small byte constants whose equality with `[event + button_off]`
/// admits the wrapper entry to `Hitbox::is_hovered` (proving the mismatch path
/// cannot reach `Hitbox::is_hovered`), using CFG MUST-provenance for both the
/// event pointer and loaded button byte registers, and checking x86-64 register
/// lanes so high-byte compares like `cmp ah, 0` cannot qualify.
#[expect(
   clippy::too_many_lines,
   reason = "CFG MUST-dataflow for event and button-byte registers plus dominating guard check"
)]
fn count_wrapper_button_tags(
   ix: &Index<'_>,
   cfg: &WrapperCfg<'_>,
   event_arg: Reg,
   button_off: isize,
   counts: &mut HashMap<u8, usize>,
) {
   use iced_x86::{
      DecoderOptions,
      OpKind,
   };

   const MAX_PASSES: usize = 64;
   let Some(ptr_prov) = wrapper_pointer_provenance(ix, cfg, ix.isa.arg(0), event_arg) else {
      return;
   };
   let isa = ix.isa;
   let caller_saved = isa.caller_saved();
   let mut reachable = vec![false; cfg.steps.len()];
   let mut in_button = vec![0u32; cfg.steps.len()];
   reachable[0] = true;

   let mut converged = false;
   for _ in 0..MAX_PASSES {
      let mut changed = false;
      for (idx, &wstep) in cfg.steps.iter().enumerate() {
         if !reachable[idx] {
            continue;
         }
         let (_, event_regs) = ptr_prov[idx];
         let before_btn = in_button[idx];
         let mut btn = before_btn;
         if flow::calls(&wstep) {
            let clobbers = if is_verified_chkstk(ix, cfg.steps, idx) {
               chkstk_clobbers(isa)
            } else {
               caller_saved
            };
            btn &= !clobbers;
         } else {
            btn &= !wstep.writes;
            match wstep.op {
               Op::Load {
                  reg,
                  base,
                  offset,
                  size: 1,
               } if offset == button_off && event_regs & (1 << base) != 0 => {
                  let ok_lane = match isa {
                     Isa::X86_64 { .. } => {
                        ix.image
                           .read(wstep.at, usize::from(wstep.len))
                           .is_some_and(|code| {
                              let insn =
                                 Decoder::with_ip(64, code, wstep.at as u64, DecoderOptions::NONE)
                                    .decode();
                              insn.op0_kind() == OpKind::Register
                                 && match insn.mnemonic() {
                                    Mnemonic::Mov => x86_is_low_gpr8(insn.op0_register()),
                                    Mnemonic::Movzx | Mnemonic::Movsx => {
                                       x86_is_low_gpr(insn.op0_register())
                                    },
                                    _ => false,
                                 }
                           })
                     },
                     _ => true,
                  };
                  if ok_lane {
                     btn |= 1 << reg;
                  }
               },
               Op::Move { dst, src } if before_btn & (1 << src) != 0 => {
                  let ok_lane = match isa {
                     Isa::X86_64 { .. } => {
                        ix.image
                           .read(wstep.at, usize::from(wstep.len))
                           .is_some_and(|code| {
                              let insn =
                                 Decoder::with_ip(64, code, wstep.at as u64, DecoderOptions::NONE)
                                    .decode();
                              insn.op0_kind() == OpKind::Register
                                 && insn.op1_kind() == OpKind::Register
                                 && x86_is_low_gpr(insn.op0_register())
                                 && x86_is_low_gpr(insn.op1_register())
                           })
                     },
                     _ => true,
                  };
                  if ok_lane {
                     btn |= 1 << dst;
                  }
               },
               _ => {},
            }
         }
         if let Some((reg, _)) = wstep.writeback {
            btn &= !(1u32 << reg);
         }
         if is_trap_step(&wstep) {
            continue;
         }
         let mut join_into = |target_idx: usize| {
            if reachable[target_idx] {
               let next_btn = in_button[target_idx] & btn;
               if next_btn != in_button[target_idx] {
                  in_button[target_idx] = next_btn;
                  changed = true;
               }
            } else {
               reachable[target_idx] = true;
               in_button[target_idx] = btn;
               changed = true;
            }
         };
         match wstep.op {
            Op::Branch(target) => {
               if idx + 1 < cfg.steps.len() {
                  join_into(idx + 1);
               }
               let Some(&target_idx) = cfg.by_addr.get(&target) else {
                  return;
               };
               join_into(target_idx);
            },
            Op::Jump(target) => {
               if cfg.range.contains(&target) {
                  let Some(&target_idx) = cfg.by_addr.get(&target) else {
                     return;
                  };
                  join_into(target_idx);
               }
            },
            Op::Ret => {},
            _ => {
               if idx + 1 < cfg.steps.len() {
                  join_into(idx + 1);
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
      return;
   }

   for (idx, &wstep) in cfg.prefix().iter().enumerate() {
      if !reachable[idx] {
         continue;
      }
      let (_, event_regs) = ptr_prov[idx];
      let button_regs = in_button[idx];
      match wstep.op {
         Op::CmpMem {
            base,
            offset,
            size: 1,
            value,
         } if offset == button_off
            && event_regs & (1 << base) != 0
            && value <= 16
            && branch_admits_equality(cfg, idx) =>
         {
            if let Ok(tag) = u8::try_from(value) {
               *counts.entry(tag).or_default() += 1;
            }
         },
         Op::Cmp { reg, value }
            if button_regs & (1 << reg) != 0
               && value <= 16
               && branch_admits_equality(cfg, idx) =>
         {
            let ok_lane = match isa {
               Isa::X86_64 { .. } => {
                  ix.image
                     .read(wstep.at, usize::from(wstep.len))
                     .is_some_and(|code| {
                        let insn =
                           Decoder::with_ip(64, code, wstep.at as u64, DecoderOptions::NONE)
                              .decode();
                        insn.op0_kind() == OpKind::Register && x86_is_low_gpr(insn.op0_register())
                     })
               },
               _ => true,
            };
            if ok_lane && let Ok(tag) = u8::try_from(value) {
               *counts.entry(tag).or_default() += 1;
            }
         },
         Op::Branch(target) => {
            if let Native::Arm64(Insn::Cbz { rt, nonzero, .. }) = wstep.native
               && button_regs & (1 << rt) != 0
               && cfg.dominates_hovered(idx)
            {
               let admits_zero = (nonzero && cfg.cannot_reach_hovered(target))
                  || (!nonzero
                     && target > wstep.at
                     && target <= cfg.hovered_addr()
                     && cfg
                        .steps
                        .get(idx + 1)
                        .is_some_and(|next| cfg.cannot_reach_hovered(next.at)));
               if admits_zero {
                  *counts.entry(0).or_default() += 1;
               }
            }
         },
         _ => {},
      }
   }
}

/// Whether `func` is an `Interactivity::on_mouse_down` monomorphization pushing
/// onto `mouse_down_listeners` whose wrapper checks `phase`, reads
/// `[event + button_offset]`, and calls `Hitbox::is_hovered` (without requiring
/// the user's closure to inline `stop_propagation` into the wrapper).
fn is_mouse_down_setter(
   ix: &Index<'_>,
   func: &Func<'_>,
   mouse_down_listeners: usize,
   button_offset: usize,
   outlined: bool,
) -> bool {
   let isa = ix.isa;
   let [Some(first), Some(event), Some(phase), Some(hitbox)] =
      [0, 1, 2, 3].map(|index| isa.arg(index))
   else {
      return false;
   };
   let steps = func.flat_steps();
   let Some(lea) = steps
      .iter()
      .rposition(|step| matches!(step.op, Op::Addr { reg, .. } if reg == phase))
   else {
      return false;
   };
   let Op::Addr { target: vtable, .. } = steps[lea].op else {
      return false;
   };
   let mut listeners = None;
   flow::follow(isa, &steps, first, |step, holds| {
      if let Op::Offset { base, offset, .. } = step.op
         && holds(base)
         && listeners.is_none()
      {
         listeners = usize::try_from(offset).ok();
      }
   });
   if listeners != Some(mouse_down_listeners) {
      return false;
   }
   let has_push = steps[lea + 1..].iter().any(|step| {
      match step.op {
         Op::Call(target) => ix.image.is_code(target),
         Op::Jump(target) if !(func.start..func.end).contains(&target) => ix.image.is_code(target),
         _ => false,
      }
   });
   if !has_push {
      return false;
   }
   let Some(wrapper_addr) = ix.image.read_usize(vtable + 0x28) else {
      return false;
   };
   let Ok(wrapper_fn) = ix.func(wrapper_addr) else {
      return false;
   };
   let wrapper = if outlined {
      wrapper_fn.flat_steps()
   } else {
      wrapper_fn.steps()
   };
   if !wrapper
      .iter()
      .take(6)
      .any(|step| wrapper_tests_phase(ix, step, phase))
   {
      return false;
   }
   let Some(hovered) = wrapper
      .iter()
      .position(|step| matches!(step.op, Op::Move { dst, src } if dst == first && src == hitbox))
   else {
      return false;
   };
   let Some((at, hitbox_is_hovered)) = wrapper
      .iter()
      .enumerate()
      .skip(hovered)
      .take(3)
      .find_map(|(at, step)| {
         match step.op {
            Op::Call(target) => Some((at, target)),
            _ => None,
         }
      })
   else {
      return false;
   };
   let (offsets, base_mutated) = event_byte_reads(ix, &wrapper[..at], event);
   ix.image.is_code(hitbox_is_hovered) && !base_mutated && offsets.contains(&button_offset)
}

#[derive(Clone, Copy)]
enum KeyTaintSeed {
   /// Root function: taint any register loaded with `"ManaContextMenuKey"`.
   KeyString,
   /// Helper function: taint entry argument registers set in `arg_mask` (bit `k` = `isa.arg(k)`).
   EntryArgs(u8),
}

#[derive(Clone, PartialEq, Eq)]
struct KeyTaintState {
   reachable:          bool,
   all_stack_escaped:  bool,
   tainted_regs:       u32,
   key_lit_regs:       u32,
   non_sentinel_regs:  u32,
   frame:              [ModalFramePtr; 32],
   imms:               [Option<u64>; 32],
   tainted_slots:      BTreeSet<isize>,
   non_sentinel_slots: BTreeSet<isize>,
   escaped_slots:      BTreeSet<isize>,
}

fn modal_slot_escaped(escaped: &BTreeSet<isize>, slot: isize) -> bool {
   escaped.iter().any(|&e| {
      e.checked_add(8)
         .is_none_or(|e_end| slot.checked_add(8).is_none_or(|s_end| slot < e_end && e < s_end))
   })
}

impl KeyTaintState {
   const fn unreachable() -> Self {
      Self {
         reachable:          false,
         all_stack_escaped:  false,
         tainted_regs:       0,
         key_lit_regs:       0,
         non_sentinel_regs:  0,
         frame:              [ModalFramePtr::Unset; 32],
         imms:               [None; 32],
         tainted_slots:      BTreeSet::new(),
         non_sentinel_slots: BTreeSet::new(),
         escaped_slots:      BTreeSet::new(),
      }
   }

   fn entry(isa: Isa, seed: KeyTaintSeed) -> Self {
      let mut tainted_regs = 0u32;
      if let KeyTaintSeed::EntryArgs(mask) = seed {
         for idx in 0..4 {
            if mask & (1 << idx) != 0
               && let Some(arg) = isa.arg(idx)
            {
               tainted_regs |= 1 << arg;
            }
         }
      }
      Self {
         reachable: true,
         all_stack_escaped: false,
         tainted_regs,
         key_lit_regs: 0,
         non_sentinel_regs: 0,
         frame: entry_frame_ptrs(isa),
         imms: [None; 32],
         tainted_slots: BTreeSet::new(),
         non_sentinel_slots: BTreeSet::new(),
         escaped_slots: BTreeSet::new(),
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
      let mut changed = if other.all_stack_escaped && !self.all_stack_escaped {
         self.all_stack_escaped = true;
         true
      } else {
         false
      };
      for &slot in &other.escaped_slots {
         if self.escaped_slots.insert(slot) {
            changed = true;
         }
      }
      let joined_regs = self.tainted_regs & other.tainted_regs;
      if joined_regs != self.tainted_regs {
         self.tainted_regs = joined_regs;
         changed = true;
      }
      let joined_key_lit = self.key_lit_regs & other.key_lit_regs;
      if joined_key_lit != self.key_lit_regs {
         self.key_lit_regs = joined_key_lit;
         changed = true;
      }
      let joined_ns = self.non_sentinel_regs & other.non_sentinel_regs;
      if joined_ns != self.non_sentinel_regs {
         self.non_sentinel_regs = joined_ns;
         changed = true;
      }
      for (dst, &src) in self.frame.iter_mut().zip(&other.frame) {
         let joined = dst.meet(src);
         if joined != *dst {
            *dst = joined;
            changed = true;
         }
      }
      for (dst, &src) in self.imms.iter_mut().zip(&other.imms) {
         if *dst != src && dst.is_some() {
            *dst = None;
            changed = true;
         }
      }
      let before_len = self.tainted_slots.len();
      self
         .tainted_slots
         .retain(|slot| other.tainted_slots.contains(slot));
      if self.tainted_slots.len() != before_len {
         changed = true;
      }
      let before_ns_len = self.non_sentinel_slots.len();
      self
         .non_sentinel_slots
         .retain(|slot| other.non_sentinel_slots.contains(slot));
      changed || self.non_sentinel_slots.len() != before_ns_len
   }

   fn reg_tainted(&self, reg: Reg) -> bool {
      self.tainted_regs & (1 << reg) != 0
         || matches!(
            self.frame[usize::from(reg)],
            ModalFramePtr::Stack(slot) if self.tainted_slots.contains(&slot)
         )
   }

   fn reg_non_sentinel(&self, reg: Reg) -> bool {
      self.non_sentinel_regs & (1 << reg) != 0
         || matches!(
            self.frame[usize::from(reg)],
            ModalFramePtr::Stack(slot) if self.non_sentinel_slots.contains(&slot)
         )
   }

   fn invalidate_slot_range(&mut self, start: isize, size: usize) {
      let Ok(len) = isize::try_from(size) else {
         self.tainted_slots.clear();
         self.non_sentinel_slots.clear();
         return;
      };
      let Some(end) = start.checked_add(len) else {
         self.tainted_slots.clear();
         self.non_sentinel_slots.clear();
         return;
      };
      self.tainted_slots.retain(|&existing| {
         existing
            .checked_add(8)
            .is_some_and(|slot_end| slot_end <= start || existing >= end)
      });
      self.non_sentinel_slots.retain(|&existing| {
         existing
            .checked_add(8)
            .is_some_and(|slot_end| slot_end <= start || existing >= end)
      });
   }
}

const fn second_ret_reg(isa: Isa) -> Option<Reg> {
   match isa {
      Isa::X86_64 { .. } => Some(2),
      Isa::Aarch64 => Some(1),
      Isa::Thumb2 => None,
   }
}

const fn obj_ranges_overlap(start_a: isize, size_a: u8, start_b: isize, size_b: u8) -> bool {
   let Some(end_a) = start_a.checked_add(size_a as isize) else {
      return true;
   };
   let Some(end_b) = start_b.checked_add(size_b as isize) else {
      return true;
   };
   start_a < end_b && start_b < end_a
}

const fn combine_sret_cover(a: u8, b: u8) -> u8 {
   if a != 0 && b != 0 { a | b } else { 0 }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct CalleeFlow {
   /// Whether `src_arg` provenance reaches `isa.ret()` on every reachable exit.
   ret:                  bool,
   /// Whether `src_arg` provenance reaches the second integer return register
   /// (`rdx` on x86-64, `x1` on `AArch64`) on every reachable exit.
   ret2:                 bool,
   /// Bitmask of 8-byte fields `0..8` (`offset = bit * 8`) inside `isa.sret()`
   /// into which `src_arg` provenance is written on every reachable exit.
   sret_fields:          u8,
   /// Non-zero when every reachable exit taints at least one field of `sret`;
   /// copying every bit in `sret_cover` guarantees hitting a tainted field on
   /// every reachable exit.
   sret_cover:           u8,
   /// Non-zero when every reachable exit that does not store constant `0xFF`
   /// to byte `[sret + 0]` taints at least one field in `sret_unless_ff_cover`.
   sret_unless_ff_cover: u8,
   /// Per-argument (`0..4`) bitmask of 8-byte fields `0..8` (`offset = bit * 8`)
   /// inside `isa.arg(k)` mutated with `src_arg` provenance on every reachable
   /// exit.
   mut_fields:           [u8; 4],
   /// Whether `sret + 0` preserves a `NonSentinel` (`!= -1`) first qword from
   /// `src_arg` on every reachable exit.
   sret_non_sentinel:    bool,
}

impl CalleeFlow {
   const NONE: Self = Self {
      ret:                  false,
      ret2:                 false,
      sret_fields:          0,
      sret_cover:           0,
      sret_unless_ff_cover: 0,
      mut_fields:           [0; 4],
      sret_non_sentinel:    false,
   };

   const fn union(self, other: Self) -> Self {
      Self {
         ret:                  self.ret || other.ret,
         ret2:                 self.ret2 || other.ret2,
         sret_fields:          self.sret_fields | other.sret_fields,
         sret_cover:           if self.sret_cover != 0 {
            self.sret_cover
         } else {
            other.sret_cover
         },
         sret_unless_ff_cover: if self.sret_unless_ff_cover != 0 {
            self.sret_unless_ff_cover
         } else {
            other.sret_unless_ff_cover
         },
         mut_fields:           [
            self.mut_fields[0] | other.mut_fields[0],
            self.mut_fields[1] | other.mut_fields[1],
            self.mut_fields[2] | other.mut_fields[2],
            self.mut_fields[3] | other.mut_fields[3],
         ],
         sret_non_sentinel:    self.sret_non_sentinel || other.sret_non_sentinel,
      }
   }

   const fn intersect(self, other: Self) -> Self {
      Self {
         ret:                  self.ret && other.ret,
         ret2:                 self.ret2 && other.ret2,
         sret_fields:          self.sret_fields & other.sret_fields,
         sret_cover:           combine_sret_cover(self.sret_cover, other.sret_cover),
         sret_unless_ff_cover: combine_sret_cover(
            self.sret_unless_ff_cover,
            other.sret_unless_ff_cover,
         ),
         mut_fields:           [
            self.mut_fields[0] & other.mut_fields[0],
            self.mut_fields[1] & other.mut_fields[1],
            self.mut_fields[2] & other.mut_fields[2],
            self.mut_fields[3] & other.mut_fields[3],
         ],
         sret_non_sentinel:    self.sret_non_sentinel && other.sret_non_sentinel,
      }
   }
}

#[derive(Clone, PartialEq, Eq)]
struct CalleeFlowState {
   reachable:          bool,
   reg_prov:           [u32; 32],
   vec_prov:           [u32; 32],
   reg_origin:         [Option<(u16, isize)>; 32],
   slot_origin:        BTreeMap<isize, (u16, isize)>,
   /// Entry-keyed object bit (`1 << src_arg`) only.
   tainted_objs:       u32,
   /// Field-precise keyed writes `(obj_bit, base_id, eff_off) -> width` so
   /// subsequent overwrites invalidate the exact affected field.
   obj_fields:         BTreeMap<(u8, u16, isize), u8>,
   sret_fields:        u8,
   sret_byte0_ff:      bool,
   cond_ff_slot:       Option<(isize, u8)>,
   slot_cover:         BTreeMap<isize, u8>,
   reg_cover:          [u8; 32],
   vec_cover:          [u8; 32],
   sret_cover_req:       u8,
   sret_cover_written:   u8,
   sret_proven_cover:    u8,
   /// Proven `sret` cover across all paths where byte 0 is not `0xFF` (`None`
   /// when byte 0 is proven `0xFF`, acting as identity at joins).
   sret_unless_ff_cover: Option<u8>,
   non_sentinel_regs:    u32,
   non_sentinel_vecs:  u32,
   non_sentinel_objs:  u32,
   sret_non_sentinel:  bool,
   imms:               [Option<u64>; 32],
   frame:              [ModalFramePtr; 32],
   slots:              BTreeMap<isize, u32>,
   non_sentinel_slots: BTreeSet<isize>,
}

const FLOW_SRET_BIT: u32 = 1 << 4;
const FLOW_TAINT_BIT: u32 = 1 << 5;
const FLOW_OBJ_MASK: u32 = !FLOW_TAINT_BIT;
const FLOW_FIRST_OBJ_SHIFT: u32 = 6;
const FLOW_MAX_OBJ_BITS: u32 = 26;
const FLOW_MAX_SLOTS: usize = 64;

impl CalleeFlowState {
   const fn unreachable() -> Self {
      Self {
         reachable:          false,
         reg_prov:           [0; 32],
         vec_prov:           [0; 32],
         reg_origin:         [None; 32],
         slot_origin:        BTreeMap::new(),
         tainted_objs:       0,
         obj_fields:         BTreeMap::new(),
         sret_fields:        0,
         sret_byte0_ff:      false,
         cond_ff_slot:       None,
         slot_cover:         BTreeMap::new(),
         reg_cover:          [0; 32],
         vec_cover:          [0; 32],
         sret_cover_req:       0,
         sret_cover_written:   0,
         sret_proven_cover:    0,
         sret_unless_ff_cover: Some(0),
         non_sentinel_regs:    0,
         non_sentinel_vecs:  0,
         non_sentinel_objs:  0,
         sret_non_sentinel:  false,
         imms:               [None; 32],
         frame:              [ModalFramePtr::Unset; 32],
         slots:              BTreeMap::new(),
         non_sentinel_slots: BTreeSet::new(),
      }
   }

   fn entry(isa: Isa, src_arg: u8, non_sentinel: bool) -> Self {
      let mut reg_prov = [0u32; 32];
      let mut reg_origin = [None; 32];
      let mut non_sentinel_regs = 0u32;
      for idx in 0..4u8 {
         if let Some(arg) = isa.arg(usize::from(idx)) {
            let mut bits = 1u32 << idx;
            if idx == src_arg {
               bits |= FLOW_TAINT_BIT;
               if non_sentinel {
                  non_sentinel_regs |= 1 << arg;
               }
            }
            reg_prov[usize::from(arg)] |= bits;
            reg_origin[usize::from(arg)] = Some((u16::from(idx), 0));
         }
      }
      reg_prov[usize::from(isa.sret())] |= FLOW_SRET_BIT;
      if reg_origin[usize::from(isa.sret())].is_none() || isa.sret() == isa.arg(0).unwrap_or(255) {
         // On Win64/SysV `sret` shares `arg(0)` (`rcx`/`rdi`); keep origin `4`
         // so `sret` field stores map deterministically to `sret_fields`.
         reg_origin[usize::from(isa.sret())] = Some((4, 0));
      }
      Self {
         reachable: true,
         reg_prov,
         vec_prov: [0; 32],
         reg_origin,
         slot_origin: BTreeMap::new(),
         tainted_objs: 1u32 << src_arg,
         obj_fields: BTreeMap::new(),
         sret_fields: 0,
         sret_byte0_ff: false,
         cond_ff_slot: None,
         slot_cover: BTreeMap::new(),
         reg_cover: [0; 32],
         vec_cover: [0; 32],
         sret_cover_req: 0,
         sret_cover_written: 0,
         sret_proven_cover: 0,
         sret_unless_ff_cover: Some(0),
         non_sentinel_regs,
         non_sentinel_vecs: 0,
         non_sentinel_objs: if non_sentinel { 1u32 << src_arg } else { 0 },
         sret_non_sentinel: false,
         imms: [None; 32],
         frame: entry_frame_ptrs(isa),
         slots: BTreeMap::new(),
         non_sentinel_slots: BTreeSet::new(),
      }
   }

   /// MUST-join (intersection) across converging control-flow paths.
   #[expect(
      clippy::too_many_lines,
      reason = "intersects register, vector, pointer-origin, object-field, cover, and stack-slot facts"
   )]
   fn meet_from(&mut self, other: &Self) -> bool {
      if !other.reachable {
         return false;
      }
      if !self.reachable {
         *self = other.clone();
         return true;
      }
      // Snapshot pre-join `sret` cover facts BEFORE mutating `obj_fields` /
      // `sret_fields` / `sret_byte0_ff`, otherwise branch merges that write
      // different `sret` fields (e.g. inline vs heap `SmolStr`) lose cover.
      let self_cover = self.exit_sret_cover();
      let other_cover = other.exit_sret_cover();
      let self_uff = self.effective_unless_ff_cover();
      let other_uff = other.effective_unless_ff_cover();
      let mut changed = false;
      for (dst, &src) in self.reg_prov.iter_mut().zip(&other.reg_prov) {
         let merged = *dst & src;
         if merged != *dst {
            *dst = merged;
            changed = true;
         }
      }
      for (dst, &src) in self.vec_prov.iter_mut().zip(&other.vec_prov) {
         let merged = *dst & src;
         if merged != *dst {
            *dst = merged;
            changed = true;
         }
      }
      for (dst, &src) in self.reg_origin.iter_mut().zip(&other.reg_origin) {
         if *dst != src && dst.is_some() {
            *dst = None;
            changed = true;
         }
      }
      let before_so = self.slot_origin.len();
      self
         .slot_origin
         .retain(|slot, orig| other.slot_origin.get(slot) == Some(orig));
      if self.slot_origin.len() != before_so {
         changed = true;
      }
      let merged_objs = self.tainted_objs & other.tainted_objs;
      if merged_objs != self.tainted_objs {
         self.tainted_objs = merged_objs;
         changed = true;
      }
      let before_of = self.obj_fields.len();
      self
         .obj_fields
         .retain(|k, w| other.obj_fields.get(k) == Some(w));
      if self.obj_fields.len() != before_of {
         changed = true;
      }
      let merged_sret = self.sret_fields & other.sret_fields;
      if merged_sret != self.sret_fields {
         self.sret_fields = merged_sret;
         changed = true;
      }
      if self.sret_byte0_ff && !other.sret_byte0_ff {
         self.sret_byte0_ff = false;
         changed = true;
      }
      if self.cond_ff_slot != other.cond_ff_slot && self.cond_ff_slot.is_some() {
         self.cond_ff_slot = None;
         changed = true;
      }
      self.slot_cover.retain(|slot, bits| {
         let Some(&ob) = other.slot_cover.get(slot) else {
            changed = true;
            return false;
         };
         let m = *bits & ob;
         if m != *bits {
            *bits = m;
            changed = true;
         }
         m != 0
      });
      for (dst, &src) in self.reg_cover.iter_mut().zip(&other.reg_cover) {
         let m = *dst & src;
         if m != *dst {
            *dst = m;
            changed = true;
         }
      }
      for (dst, &src) in self.vec_cover.iter_mut().zip(&other.vec_cover) {
         let m = *dst & src;
         if m != *dst {
            *dst = m;
            changed = true;
         }
      }
      let merged_cover = combine_sret_cover(self_cover, other_cover);
      if merged_cover != self.sret_proven_cover {
         self.sret_proven_cover = merged_cover;
         changed = true;
      }
      let merged_uff = match (self_uff, other_uff) {
         (None, x) | (x, None) => x,
         (Some(a), Some(b)) => Some(combine_sret_cover(a, b)),
      };
      if merged_uff != self.sret_unless_ff_cover {
         self.sret_unless_ff_cover = merged_uff;
         changed = true;
      }
      if self.sret_cover_req == other.sret_cover_req {
         let m = self.sret_cover_written & other.sret_cover_written;
         if m != self.sret_cover_written {
            self.sret_cover_written = m;
            changed = true;
         }
      } else if self.sret_cover_req != 0 || self.sret_cover_written != 0 {
         self.sret_cover_req = 0;
         self.sret_cover_written = 0;
         changed = true;
      }
      let merged_ns_regs = self.non_sentinel_regs & other.non_sentinel_regs;
      if merged_ns_regs != self.non_sentinel_regs {
         self.non_sentinel_regs = merged_ns_regs;
         changed = true;
      }
      let merged_ns_vecs = self.non_sentinel_vecs & other.non_sentinel_vecs;
      if merged_ns_vecs != self.non_sentinel_vecs {
         self.non_sentinel_vecs = merged_ns_vecs;
         changed = true;
      }
      let merged_ns_objs = self.non_sentinel_objs & other.non_sentinel_objs;
      if merged_ns_objs != self.non_sentinel_objs {
         self.non_sentinel_objs = merged_ns_objs;
         changed = true;
      }
      if self.sret_non_sentinel && !other.sret_non_sentinel {
         self.sret_non_sentinel = false;
         changed = true;
      }
      for (dst, &src) in self.imms.iter_mut().zip(&other.imms) {
         if *dst != src && dst.is_some() {
            *dst = None;
            changed = true;
         }
      }
      for (dst, &src) in self.frame.iter_mut().zip(&other.frame) {
         let joined = dst.meet(src);
         if joined != *dst {
            *dst = joined;
            changed = true;
         }
      }
      self.slots.retain(|slot, prov| {
         let Some(&other_prov) = other.slots.get(slot) else {
            changed = true;
            return false;
         };
         let merged = *prov & other_prov;
         if merged != *prov {
            *prov = merged;
            changed = true;
         }
         merged != 0
      });
      let before_ns_slots = self.non_sentinel_slots.len();
      self
         .non_sentinel_slots
         .retain(|slot| other.non_sentinel_slots.contains(slot));
      changed || self.non_sentinel_slots.len() != before_ns_slots
   }

   fn is_tainted(&self, prov: u32) -> bool {
      prov & (FLOW_TAINT_BIT | self.tainted_objs) != 0
         || self
            .obj_fields
            .keys()
            .any(|&(obj, _, _)| prov & (1u32 << obj) != 0)
   }

   fn mutated_arg_fields(&self, isa: Isa, src_arg: u8) -> [u8; 4] {
      let mut fields = [0u8; 4];
      let arg0_is_sret = isa.arg(0) == Some(isa.sret());
      for (&(obj, bid, off), &width) in &self.obj_fields {
         if obj >= 4 || obj == src_arg {
            continue;
         }
         let expected_bid = if obj == 0 && arg0_is_sret { 4 } else { u16::from(obj) };
         if bid == expected_bid && width >= 8 && off >= 0 && off % 8 == 0 && (off / 8) < 8 {
            fields[usize::from(obj)] |= 1u8 << (off / 8);
         }
      }
      fields
   }

   fn exit_sret_fields(&self) -> u8 {
      let mut fields = self.sret_fields;
      for &(obj, bid, off) in self.obj_fields.keys() {
         if obj == 4 && bid == 4 && off >= 0 && off % 8 == 0 && (off / 8) < 8 {
            fields |= 1u8 << (off / 8);
         }
      }
      fields
   }

   fn exit_sret_cover(&self) -> u8 {
      let fields = self.exit_sret_fields();
      if fields != 0 {
         return 1u8 << fields.trailing_zeros();
      }
      if self.sret_cover_req != 0
         && (self.sret_cover_written & self.sret_cover_req) == self.sret_cover_req
      {
         return self.sret_cover_req;
      }
      self.sret_proven_cover
   }

   fn effective_unless_ff_cover(&self) -> Option<u8> {
      if self.sret_byte0_ff {
         None
      } else {
         let cover = self.exit_sret_cover();
         if cover != 0 {
            Some(cover)
         } else {
            self.sret_unless_ff_cover
         }
      }
   }

   fn is_non_sentinel_arg(&self, reg: Reg) -> bool {
      self.non_sentinel_regs & (1 << reg) != 0
         || self.reg_prov[usize::from(reg)] & self.non_sentinel_objs != 0
         || matches!(
            self.frame[usize::from(reg)],
            ModalFramePtr::Stack(slot) if self.non_sentinel_slots.contains(&slot)
         )
   }

   fn effective_prov(&self, reg: Reg) -> u32 {
      let mut prov = self.reg_prov[usize::from(reg)];
      if let ModalFramePtr::Stack(slot) = self.frame[usize::from(reg)]
         && let Some(&slot_prov) = self.slots.get(&slot)
      {
         prov |= slot_prov;
      }
      prov
   }

   fn invalidate_slot_range(&mut self, start: isize, size: usize) {
      let Ok(len) = isize::try_from(size) else {
         self.slots.clear();
         self.slot_origin.clear();
         self.slot_cover.clear();
         self.cond_ff_slot = None;
         self.non_sentinel_slots.clear();
         return;
      };
      let Some(end) = start.checked_add(len) else {
         self.slots.clear();
         self.slot_origin.clear();
         self.slot_cover.clear();
         self.cond_ff_slot = None;
         self.non_sentinel_slots.clear();
         return;
      };
      self.slots.retain(|&existing, _| {
         existing
            .checked_add(8)
            .is_some_and(|slot_end| slot_end <= start || existing >= end)
      });
      self.slot_origin.retain(|&existing, _| {
         existing
            .checked_add(8)
            .is_some_and(|slot_end| slot_end <= start || existing >= end)
      });
      self.slot_cover.retain(|&existing, _| {
         existing
            .checked_add(8)
            .is_some_and(|slot_end| slot_end <= start || existing >= end)
      });
      if let Some((ff_slot, _)) = self.cond_ff_slot
         && ff_slot
            .checked_add(24)
            .is_none_or(|ff_end| !(ff_end <= start || ff_slot >= end))
      {
         self.cond_ff_slot = None;
      }
      self.non_sentinel_slots.retain(|&existing| {
         existing
            .checked_add(8)
            .is_some_and(|slot_end| slot_end <= start || existing >= end)
      });
   }

   fn set_slot(&mut self, slot: isize, prov: u32) {
      if prov == 0 {
         self.slots.remove(&slot);
      } else if self.slots.contains_key(&slot) || self.slots.len() < FLOW_MAX_SLOTS {
         self.slots.insert(slot, prov);
      }
   }

   fn invalidate_obj_bits(&mut self, objs: u32) {
      if objs == 0 {
         return;
      }
      self
         .obj_fields
         .retain(|&(obj, _, _), _| objs & (1u32 << obj) == 0);
      self.non_sentinel_objs &= !objs;
      if objs & FLOW_SRET_BIT != 0 {
         self.sret_fields = 0;
         self.sret_non_sentinel = false;
         self.sret_byte0_ff = false;
         self.sret_cover_written = 0;
         self.sret_proven_cover = 0;
         self.sret_unless_ff_cover = Some(0);
      }
   }

   fn invalidate_all_objs(&mut self) {
      self.obj_fields.clear();
      self.sret_fields = 0;
      self.sret_non_sentinel = false;
      self.sret_byte0_ff = false;
      self.sret_cover_written = 0;
      self.sret_proven_cover = 0;
      self.sret_unless_ff_cover = Some(0);
      self.non_sentinel_objs = 0;
   }

   #[expect(
      clippy::too_many_arguments,
      reason = "invalidates overlapping object fields before recording tainted, cover, or sentinel stores"
   )]
   fn record_store_to_obj(
      &mut self,
      base_prov: u32,
      base_origin: Option<(u16, isize)>,
      offset: isize,
      size: u8,
      tainted: bool,
      cover_bits: u8,
      non_sent: bool,
      is_byte0_ff: bool,
   ) {
      let objs = base_prov & FLOW_OBJ_MASK;
      let eff_origin =
         base_origin.and_then(|(bid, bias)| bias.checked_add(offset).map(|eff| (bid, eff)));
      if objs == 0 {
         self.invalidate_all_objs();
         return;
      }
      if let Some((bid, eff_off)) = eff_origin {
         self.obj_fields.retain(|&(o, b, off), &mut w| {
            if objs & (1u32 << o) == 0 {
               return true;
            }
            b == bid && !obj_ranges_overlap(off, w, eff_off, size)
         });
         if objs & FLOW_SRET_BIT != 0 {
            if bid == 4 {
               for field in 0..8u8 {
                  if obj_ranges_overlap(isize::from(field) * 8, 8, eff_off, size) {
                     self.sret_fields &= !(1u8 << field);
                     self.sret_cover_written &= !(1u8 << field);
                     if self.sret_proven_cover & (1u8 << field) != 0 {
                        self.sret_proven_cover = 0;
                     }
                     if self
                        .sret_unless_ff_cover
                        .is_some_and(|uff| uff & (1u8 << field) != 0)
                     {
                        self.sret_unless_ff_cover = Some(0);
                     }
                  }
               }
               if obj_ranges_overlap(0, 8, eff_off, size) {
                  self.sret_non_sentinel = false;
               }
               if obj_ranges_overlap(0, 1, eff_off, size) {
                  self.sret_byte0_ff = false;
                  if self.sret_unless_ff_cover.is_none() {
                     self.sret_unless_ff_cover = Some(0);
                  }
               }
            } else {
               self.sret_fields = 0;
               self.sret_non_sentinel = false;
               self.sret_byte0_ff = false;
               self.sret_cover_written = 0;
               self.sret_proven_cover = 0;
               self.sret_unless_ff_cover = Some(0);
            }
         }
         for obj in 0..32u8 {
            if objs & (1u32 << obj) != 0
               && (u16::from(obj) != bid || obj_ranges_overlap(0, 8, eff_off, size))
            {
               self.non_sentinel_objs &= !(1u32 << obj);
            }
         }
         if tainted {
            for obj in 0..32u8 {
               if objs & (1u32 << obj) != 0 {
                  let key = (obj, bid, eff_off);
                  if self.obj_fields.contains_key(&key) || self.obj_fields.len() < FLOW_MAX_SLOTS {
                     self.obj_fields.insert(key, size);
                  }
               }
            }
            if objs & FLOW_SRET_BIT != 0
               && bid == 4
               && eff_off >= 0
               && eff_off % 8 == 0
               && let Ok(field) = u32::try_from(eff_off / 8)
               && field < 8
            {
               self.sret_fields |= 1u8 << field;
            }
         }
         if cover_bits != 0 && objs & FLOW_SRET_BIT != 0 && bid == 4 {
            self.sret_cover_written |= cover_bits;
         }
         if non_sent && eff_off == 0 {
            for obj in 0..32u8 {
               if objs & (1u32 << obj) != 0 && u16::from(obj) == bid {
                  self.non_sentinel_objs |= 1u32 << obj;
               }
            }
            if objs & FLOW_SRET_BIT != 0 && bid == 4 {
               self.sret_non_sentinel = true;
            }
         }
         if is_byte0_ff && objs & FLOW_SRET_BIT != 0 && bid == 4 && eff_off == 0 && size == 1 {
            self.sret_byte0_ff = true;
            self.sret_unless_ff_cover = None;
         }
      } else {
         self.invalidate_obj_bits(objs);
      }
   }

   fn propagate_to_dst_ptr(
      &mut self,
      before: &Self,
      dst_reg: Reg,
      src_prov: u32,
      sret_fields: u8,
      non_sent: bool,
   ) {
      let tainted = before.is_tainted(src_prov);
      let propagated = src_prov | if tainted { FLOW_TAINT_BIT } else { 0 };
      if let ModalFramePtr::Stack(dst_slot) = before.frame[usize::from(dst_reg)] {
         let fields = if sret_fields == 0 { 1 } else { sret_fields };
         for bit in 0..8u8 {
            if fields & (1 << bit) != 0
               && let Some(field_slot) = dst_slot.checked_add(isize::from(bit) * 8)
            {
               let merged = self.slots.get(&field_slot).copied().unwrap_or(0) | propagated;
               self.set_slot(field_slot, merged);
            }
         }
         if non_sent {
            self.non_sentinel_slots.insert(dst_slot);
         }
      } else {
         let dst_prov = before.reg_prov[usize::from(dst_reg)];
         let dst_origin = before.reg_origin[usize::from(dst_reg)];
         let fields = if sret_fields == 0 { 1 } else { sret_fields };
         if tainted {
            for bit in 0..8u8 {
               if fields & (1 << bit) != 0 {
                  self.record_store_to_obj(
                     dst_prov,
                     dst_origin,
                     isize::from(bit) * 8,
                     8,
                     true,
                     0,
                     non_sent && bit == 0,
                     false,
                  );
               }
            }
         } else if non_sent {
            self.record_store_to_obj(dst_prov, dst_origin, 0, 8, false, 0, true, false);
         }
      }
   }
}

/// Applies x86-64 `Op::Other` provenance transfers inside `callee_arg_flow`
/// (SIMD moves/loads/stores, `rep movsb`, pointer `add`/`lea`/`sub`/`inc`/`dec`).
#[expect(
   clippy::too_many_lines,
   reason = "handles x86-64 rep movsb, SIMD vector moves/loads/stores, and pointer arithmetic in one match"
)]
fn callee_flow_x86_other(
   ix: &Index<'_>,
   step: &Step,
   before: &CalleeFlowState,
   out: &mut CalleeFlowState,
) -> bool {
   use iced_x86::{
      DecoderOptions,
      OpKind,
      Register,
   };
   let Some(code) = ix.image.read(step.at, usize::from(step.len)) else {
      return false;
   };
   let insn = Decoder::with_ip(64, code, step.at as u64, DecoderOptions::NONE).decode();
   let is_vec = |reg: Register| reg.is_xmm() || reg.is_ymm();
   match insn.mnemonic() {
      Mnemonic::Movsb if insn.has_rep_prefix() => {
         const RCX: usize = 1;
         const RSI: Reg = 6;
         const RDI: Reg = 7;
         if let Some(len) = before.imms[RCX].and_then(|v| usize::try_from(v).ok()) {
            if len > 0 {
               if let ModalFramePtr::Stack(dst_slot) = before.frame[usize::from(RDI)] {
                  out.invalidate_slot_range(dst_slot, len);
               }
               let src_prov = before.effective_prov(RSI);
               let non_sent = before.is_non_sentinel_arg(RSI);
               out.propagate_to_dst_ptr(before, RDI, src_prov, 1, non_sent);
            }
         } else {
            out.slots.clear();
            out.non_sentinel_slots.clear();
         }
         true
      },
      Mnemonic::Movups
      | Mnemonic::Movaps
      | Mnemonic::Movdqu
      | Mnemonic::Movdqa
      | Mnemonic::Vmovups
      | Mnemonic::Vmovaps
      | Mnemonic::Vmovdqu
      | Mnemonic::Vmovdqa => {
         if insn.op0_kind() == OpKind::Register && is_vec(insn.op0_register()) {
            let dst = insn.op0_register().number();
            if dst < out.vec_prov.len() {
               out.non_sentinel_vecs &= !(1u32 << dst);
               out.vec_cover[dst] = 0;
               match insn.op1_kind() {
                  OpKind::Register if is_vec(insn.op1_register()) => {
                     let src = insn.op1_register().number();
                     out.vec_prov[dst] = before.vec_prov.get(src).copied().unwrap_or(0);
                     out.vec_cover[dst] = before.vec_cover.get(src).copied().unwrap_or(0);
                     if before.non_sentinel_vecs & (1u32 << src) != 0 {
                        out.non_sentinel_vecs |= 1u32 << dst;
                     }
                  },
                  OpKind::Memory if insn.memory_base().is_gpr64() => {
                     let base = insn.memory_base().number();
                     let disp = isize::try_from(insn.memory_displacement64().cast_signed()).ok();
                     if insn.memory_index() == Register::None
                        && let ModalFramePtr::Stack(base_off) = before.frame[base]
                        && let Some(disp) = disp
                        && let Some(slot) = base_off.checked_add(disp)
                     {
                        out.vec_prov[dst] = before.slots.get(&slot).copied().unwrap_or(0);
                        let mut cbits = before.slot_cover.get(&slot).copied().unwrap_or(0);
                        if insn.memory_size().size() >= 16
                           && let Some(hi) = slot.checked_add(8)
                        {
                           cbits |= before.slot_cover.get(&hi).copied().unwrap_or(0);
                        }
                        out.vec_cover[dst] = cbits;
                        if before.non_sentinel_slots.contains(&slot) {
                           out.non_sentinel_vecs |= 1u32 << dst;
                        }
                     } else {
                        out.vec_prov[dst] = before.reg_prov[base];
                        if disp == Some(0)
                           && before.reg_prov[base] & before.non_sentinel_objs != 0
                        {
                           out.non_sentinel_vecs |= 1u32 << dst;
                        }
                     }
                  },
                  _ => out.vec_prov[dst] = 0,
               }
            }
            false
         } else if insn.op0_kind() == OpKind::Memory
            && insn.op1_kind() == OpKind::Register
            && is_vec(insn.op1_register())
            && insn.memory_base().is_gpr64()
         {
            let src = insn.op1_register().number();
            let val_prov = before.vec_prov.get(src).copied().unwrap_or(0);
            let val_cover = before.vec_cover.get(src).copied().unwrap_or(0);
            let non_sent = before.non_sentinel_vecs & (1u32 << src) != 0;
            let base = insn.memory_base().number();
            let disp = isize::try_from(insn.memory_displacement64().cast_signed()).ok();
            let mem_size = insn.memory_size().size();
            if insn.memory_index() == Register::None
               && let ModalFramePtr::Stack(base_off) = before.frame[base]
               && let Some(disp) = disp
               && let Some(slot) = base_off.checked_add(disp)
            {
               out.invalidate_slot_range(slot, mem_size);
               out.set_slot(slot, val_prov);
               if val_cover != 0 {
                  out.slot_cover.insert(slot, val_cover);
               }
               if non_sent {
                  out.non_sentinel_slots.insert(slot);
               }
               true
            } else if insn.memory_index() == Register::None
               && let Some(disp) = disp
               && let Ok(size_u8) = u8::try_from(mem_size)
            {
               out.record_store_to_obj(
                  before.reg_prov[base],
                  before.reg_origin[base],
                  disp,
                  size_u8,
                  before.is_tainted(val_prov),
                  val_cover,
                  non_sent,
                  false,
               );
               matches!(before.frame[base], ModalFramePtr::Disjoint)
            } else {
               out.invalidate_obj_bits(before.reg_prov[base] & FLOW_OBJ_MASK);
               if before.reg_prov[base] & FLOW_OBJ_MASK == 0 {
                  out.invalidate_all_objs();
               }
               false
            }
         } else {
            false
         }
      },
      Mnemonic::Add
         if insn.op0_kind() == OpKind::Register
            && insn.op1_kind() == OpKind::Register
            && insn.op0_register().is_gpr64()
            && insn.op1_register().is_gpr64() =>
      {
         let dst = insn.op0_register().number();
         let src = insn.op1_register().number();
         out.reg_prov[dst] = before.reg_prov[dst] | before.reg_prov[src];
         false
      },
      Mnemonic::Sub
         if insn.op0_kind() == OpKind::Register
            && insn.op1_kind() == OpKind::Register
            && insn.op0_register().is_gpr64()
            && insn.op1_register().is_gpr64()
            && insn.op0_register() != insn.op1_register() =>
      {
         let dst = insn.op0_register().number();
         out.reg_prov[dst] = before.reg_prov[dst];
         false
      },
      Mnemonic::Inc | Mnemonic::Dec
         if insn.op0_kind() == OpKind::Register && insn.op0_register().is_gpr64() =>
      {
         let dst = insn.op0_register().number();
         out.reg_prov[dst] = before.reg_prov[dst];
         false
      },
      Mnemonic::Lea if insn.op0_kind() == OpKind::Register && insn.op0_register().is_gpr64() => {
         let dst = insn.op0_register().number();
         let mut prov = 0u32;
         if insn.memory_base().is_gpr64() {
            let base = insn.memory_base().number();
            if !matches!(before.frame[base], ModalFramePtr::Stack(_)) {
               prov |= before.reg_prov[base];
            }
         }
         if insn.memory_index().is_gpr64() {
            let idx_reg = insn.memory_index().number();
            if !matches!(before.frame[idx_reg], ModalFramePtr::Stack(_)) {
               prov |= before.reg_prov[idx_reg];
            }
         }
         out.reg_prov[dst] = prov;
         false
      },
      _ => {
         if insn.op0_kind() == OpKind::Register && is_vec(insn.op0_register()) {
            let dst = insn.op0_register().number();
            if dst < out.vec_prov.len() {
               out.vec_prov[dst] = 0;
               out.vec_cover[dst] = 0;
               out.non_sentinel_vecs &= !(1u32 << dst);
            }
         }
         false
      },
   }
}

/// Applies `AArch64` SIMD load/store provenance transfers inside `callee_arg_flow`.
#[expect(
   clippy::cast_possible_wrap,
   clippy::too_many_lines,
   reason = "signed field widths are masked to 7/9 bits before shifting; decodes all three AArch64 SIMD load/store encodings"
)]
fn callee_flow_arm64_other(
   ix: &Index<'_>,
   step: &Step,
   before: &CalleeFlowState,
   out: &mut CalleeFlowState,
) -> bool {
   let Some(raw) = ix.image.read(step.at, 4) else {
      return false;
   };
   let word = u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]);
   if ((word >> 25) & 0b0101) != 0b0100 || word & (1 << 26) == 0 {
      return false;
   }
   let rt = (word & 0x1F) as usize;
   let rn = ((word >> 5) & 0x1F) as usize;
   let signed =
      |value: u32, bits: u32| ((value << (32 - bits)).cast_signed() >> (32 - bits)) as isize;
   let load_from = |base: usize, offset: isize| -> (u32, bool) {
      if let ModalFramePtr::Stack(base_off) = before.frame[base]
         && let Some(slot) = base_off.checked_add(offset)
      {
         (
            before.slots.get(&slot).copied().unwrap_or(0),
            before.non_sentinel_slots.contains(&slot),
         )
      } else {
         (
            before.reg_prov[base],
            offset == 0 && before.reg_prov[base] & before.non_sentinel_objs != 0,
         )
      }
   };
   let store_to = |out: &mut CalleeFlowState,
                   base: usize,
                   offset: isize,
                   size: usize,
                   val_prov: u32,
                   val_cover: u8,
                   non_sent: bool| -> bool {
      if let ModalFramePtr::Stack(base_off) = before.frame[base]
         && let Some(slot) = base_off.checked_add(offset)
      {
         out.invalidate_slot_range(slot, size);
         out.set_slot(slot, val_prov);
         if val_cover != 0 {
            out.slot_cover.insert(slot, val_cover);
         }
         if non_sent {
            out.non_sentinel_slots.insert(slot);
         }
         true
      } else {
         let size_u8 = u8::try_from(size).unwrap_or(16);
         out.record_store_to_obj(
            before.reg_prov[base],
            before.reg_origin[base],
            offset,
            size_u8,
            before.is_tainted(val_prov),
            val_cover,
            non_sent,
            false,
         );
         matches!(before.frame[base], ModalFramePtr::Disjoint)
      }
   };
   // Pair SIMD load/store (`ldp`/`stp` on `q`/`d`/`s`).
   if word & 0x3A00_0000 == 0x2800_0000 {
      let opc = word >> 30;
      if opc > 2 {
         return false;
      }
      let size = 4isize << opc;
      let size_usize = 4usize << opc;
      let mode = (word >> 23) & 3;
      let imm = signed((word >> 15) & 0x7F, 7) * size;
      let offset = if mode == 1 { 0 } else { imm };
      let rt2 = ((word >> 10) & 0x1F) as usize;
      if word & (1 << 22) != 0 {
         let (p1, ns1) = load_from(rn, offset);
         out.vec_prov[rt] = p1;
         out.vec_cover[rt] = 0;
         if ns1 {
            out.non_sentinel_vecs |= 1u32 << rt;
         } else {
            out.non_sentinel_vecs &= !(1u32 << rt);
         }
         if let Some(hi) = offset.checked_add(size) {
            let (p2, ns2) = load_from(rn, hi);
            out.vec_prov[rt2] = p2;
            out.vec_cover[rt2] = 0;
            if ns2 {
               out.non_sentinel_vecs |= 1u32 << rt2;
            } else {
               out.non_sentinel_vecs &= !(1u32 << rt2);
            }
         }
         return false;
      }
      let mut handled = store_to(
         out,
         rn,
         offset,
         size_usize,
         before.vec_prov[rt],
         before.vec_cover[rt],
         before.non_sentinel_vecs & (1u32 << rt) != 0,
      );
      if let Some(hi) = offset.checked_add(size) {
         handled &= store_to(
            out,
            rn,
            hi,
            size_usize,
            before.vec_prov[rt2],
            before.vec_cover[rt2],
            before.non_sentinel_vecs & (1u32 << rt2) != 0,
         );
      }
      return handled;
   }
   // Unsigned immediate SIMD load/store.
   if word & 0x3B00_0000 == 0x3900_0000 {
      let scale = word >> 30;
      let opc = (word >> 22) & 3;
      let is_store = opc == 0 || (scale == 0 && opc == 2);
      let size = if scale == 0 && (opc == 2 || opc == 3) {
         16isize
      } else {
         1isize << scale
      };
      let size_usize = usize::try_from(size).unwrap_or(16);
      let offset = (((word >> 10) & 0xFFF) as isize) * size;
      if is_store {
         return store_to(
            out,
            rn,
            offset,
            size_usize,
            before.vec_prov[rt],
            before.vec_cover[rt],
            before.non_sentinel_vecs & (1u32 << rt) != 0,
         );
      }
      let (p, ns) = load_from(rn, offset);
      out.vec_prov[rt] = p;
      out.vec_cover[rt] = 0;
      if ns {
         out.non_sentinel_vecs |= 1u32 << rt;
      } else {
         out.non_sentinel_vecs &= !(1u32 << rt);
      }
      return false;
   }
   // Unscaled / pre- / post-indexed SIMD load/store.
   if word & 0x3B20_0000 == 0x3800_0000 {
      let scale = word >> 30;
      let opc = (word >> 22) & 3;
      let is_store = opc == 0 || (scale == 0 && opc == 2);
      let imm = signed((word >> 12) & 0x1FF, 9);
      let mode = (word >> 10) & 3;
      let offset = if mode == 1 { 0 } else { imm };
      let size_usize = if scale == 0 && (opc == 2 || opc == 3) {
         16
      } else {
         1usize << scale
      };
      if is_store {
         return store_to(
            out,
            rn,
            offset,
            size_usize,
            before.vec_prov[rt],
            before.vec_cover[rt],
            before.non_sentinel_vecs & (1u32 << rt) != 0,
         );
      }
      let (p, ns) = load_from(rn, offset);
      out.vec_prov[rt] = p;
      out.vec_cover[rt] = 0;
      if ns {
         out.non_sentinel_vecs |= 1u32 << rt;
      } else {
         out.non_sentinel_vecs &= !(1u32 << rt);
      }
   }
   false
}

/// When `steps[idx]` is a conditional branch directly following a comparison of
/// a proven `NonSentinel` (`!= -1`) qword against `-1` (`Option::None` niche),
/// returns `Some(true)` if the taken edge is dead (`je`/`b.eq`) or
/// `Some(false)` if the fallthrough edge is dead (`jne`/`b.ne`).
fn branch_prunes_sentinel_none(
   ix: &Index<'_>,
   steps: &[Step],
   idx: usize,
   before: &CalleeFlowState,
) -> Option<bool> {
   if idx == 0 {
      return None;
   }
   let prev = &steps[idx - 1];
   let branch = &steps[idx];
   match ix.isa {
      Isa::X86_64 { .. } => {
         use iced_x86::{
            DecoderOptions,
            OpKind,
            Register,
         };
         let taken_is_equal = match branch.native {
            Native::X86(Mnemonic::Je) => true,
            Native::X86(Mnemonic::Jne) => false,
            _ => return None,
         };
         let code = ix.image.read(prev.at, usize::from(prev.len))?;
         let insn = Decoder::with_ip(64, code, prev.at as u64, DecoderOptions::NONE).decode();
         if insn.mnemonic() != Mnemonic::Cmp {
            return None;
         }
         let is_minus_one = matches!(
            insn.op1_kind(),
            OpKind::Immediate8to64 | OpKind::Immediate32to64
         ) && insn.immediate(1) == u64::MAX;
         if !is_minus_one {
            return None;
         }
         let non_sent = match insn.op0_kind() {
            OpKind::Register if insn.op0_register().is_gpr64() => {
               before.non_sentinel_regs & (1u32 << insn.op0_register().number()) != 0
            },
            OpKind::Memory
               if insn.memory_index() == Register::None
                  && insn.memory_base().is_gpr64()
                  && insn.memory_size().size() == 8 =>
            {
               let base = insn.memory_base().number();
               let disp = isize::try_from(insn.memory_displacement64().cast_signed()).ok()?;
               match before.frame[base] {
                  ModalFramePtr::Stack(base_off) => {
                     base_off
                        .checked_add(disp)
                        .is_some_and(|slot| before.non_sentinel_slots.contains(&slot))
                  },
                  _ => disp == 0 && before.reg_prov[base] & before.non_sentinel_objs != 0,
               }
            },
            _ => false,
         };
         non_sent.then_some(taken_is_equal)
      },
      Isa::Aarch64 => {
         let taken_is_equal = match branch.native {
            Native::Arm64(Insn::BCond { cond: 0, .. }) => true,
            Native::Arm64(Insn::BCond { cond: 1, .. }) => false,
            _ => return None,
         };
         let raw = ix.image.read(prev.at, 4)?;
         let word = u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]);
         // `cmn xn, #1` (`adds xzr, xn, #1`): 1 0 1 10001 00 000000000001 Rn 11111
         if word & 0xFFE0_FC1F == 0xB100_041F {
            let rn = (word >> 5) & 0x1F;
            if rn < 31 && before.non_sentinel_regs & (1u32 << rn) != 0 {
               return Some(taken_is_equal);
            }
         }
         None
      },
      Isa::Thumb2 => None,
   }
}

/// When `steps[idx]` is a conditional branch directly following a byte
/// comparison of `before.cond_ff_slot` against `0xFF` (`cmp byte [slot], 0xFF;
/// je/jne`), returns `Some(true)` if the fallthrough edge proves `!= 0xFF`, or
/// `Some(false)` if the taken edge proves `!= 0xFF`.
fn branch_promotes_cond_ff(
   ix: &Index<'_>,
   steps: &[Step],
   idx: usize,
   before: &CalleeFlowState,
) -> Option<bool> {
   let (ff_slot, _) = before.cond_ff_slot?;
   if idx == 0 {
      return None;
   }
   let prev = &steps[idx - 1];
   let branch = &steps[idx];
   match ix.isa {
      Isa::X86_64 { .. } => {
         use iced_x86::{
            DecoderOptions,
            OpKind,
            Register,
         };
         let fallthrough_is_ne = match branch.native {
            Native::X86(Mnemonic::Je) => true,
            Native::X86(Mnemonic::Jne) => false,
            _ => return None,
         };
         let code = ix.image.read(prev.at, usize::from(prev.len))?;
         let insn = Decoder::with_ip(64, code, prev.at as u64, DecoderOptions::NONE).decode();
         if insn.mnemonic() != Mnemonic::Cmp
            || insn.op0_kind() != OpKind::Memory
            || insn.memory_size().size() != 1
            || insn.memory_index() != Register::None
            || !insn.memory_base().is_gpr64()
            || !matches!(insn.op1_kind(), OpKind::Immediate8 | OpKind::Immediate8to32)
            || (insn.immediate(1) & 0xFF) != 0xFF
         {
            return None;
         }
         let base = insn.memory_base().number();
         let disp = isize::try_from(insn.memory_displacement64().cast_signed()).ok()?;
         let ModalFramePtr::Stack(base_off) = before.frame[base] else {
            return None;
         };
         (base_off.checked_add(disp) == Some(ff_slot)).then_some(fallthrough_is_ne)
      },
      Isa::Aarch64 | Isa::Thumb2 => None,
   }
}

struct DecodedCallee {
   range:   std::ops::Range<usize>,
   steps:   Vec<Step>,
   by_addr: HashMap<usize, usize>,
}

/// Decodes `callee` for [`callee_arg_flow`], supporting short x86-64 leaf
/// functions and forwarding thunks that omit PE `.pdata` unwind entries.
fn decode_callee_for_flow(ix: &Index<'_>, callee: usize, max_size: usize) -> Option<DecodedCallee> {
   const MAX_LEAF_BYTES: usize = 0x40;
   if let Ok(func) = ix.func(callee) {
      if func.size() > max_size {
         return None;
      }
      let (steps, by_addr) = flatten_unrebased_with_addr_map(ix, &func);
      return Some(DecodedCallee {
         range: func.start..func.end,
         steps,
         by_addr,
      });
   }
   if !matches!(ix.isa, Isa::X86_64 { .. }) || !ix.image.is_code(callee) {
      return None;
   }
   let raw = op::decode_unrebased(ix.image, ix.isa, callee, callee + MAX_LEAF_BYTES);
   let mut steps = Vec::new();
   let mut terminated = false;
   for step in raw {
      if flow::jumps_away(&step) || matches!(step.op, Op::Branch(_)) {
         return None;
      }
      let is_term = matches!(step.op, Op::Ret | Op::Jump(_));
      steps.push(step);
      if is_term {
         terminated = true;
         break;
      }
   }
   if !terminated || steps.is_empty() {
      return None;
   }
   let last = steps.last()?;
   let end = last.at.checked_add(usize::from(last.len))?;
   let mut by_addr = HashMap::with_capacity(steps.len());
   for (idx, step) in steps.iter().enumerate() {
      by_addr.insert(step.at, idx);
   }
   Some(DecodedCallee {
      range: callee..end,
      steps,
      by_addr,
   })
}

/// Memoized interprocedural MUST-taint summary for `callee` with entry argument
/// `src_arg` tainted (and optionally proven `NonSentinel` at offset 0),
/// returning effects guaranteed on every reachable return or tail jump.
#[expect(
   clippy::too_many_lines,
   reason = "fixed-point MUST-taint summary across GPRs, SIMD moves, stack slots, nested calls, and tail jumps"
)]
fn callee_arg_flow(
   ix: &Index<'_>,
   callee: usize,
   src_arg: u8,
   non_sentinel: bool,
   depth: usize,
   memo: &mut HashMap<(usize, u8, bool), CalleeFlow>,
   active: &mut HashSet<(usize, u8, bool)>,
) -> (CalleeFlow, bool) {
   const MAX_FUNC_SIZE: usize = 0x1000;
   const MAX_PASSES: usize = 32;
   let key = (callee, src_arg, non_sentinel);
   if let Some(&cached) = memo.get(&key) {
      return (cached, false);
   }
   if depth == 0 {
      return (CalleeFlow::NONE, true);
   }
   if !active.insert(key) {
      return (CalleeFlow::NONE, true);
   }
   let Some(DecodedCallee {
      range: func_range,
      steps,
      by_addr,
   }) = decode_callee_for_flow(ix, callee, MAX_FUNC_SIZE)
   else {
      active.remove(&key);
      memo.insert(key, CalleeFlow::NONE);
      return (CalleeFlow::NONE, false);
   };
   if steps.is_empty() || steps.iter().any(flow::jumps_away) {
      active.remove(&key);
      memo.insert(key, CalleeFlow::NONE);
      return (CalleeFlow::NONE, false);
   }
   let isa = ix.isa;
   let args = [0, 1, 2, 3].map(|index| isa.arg(index));
   let sret = isa.sret();
   let ret = isa.ret();
   let ret2 = second_ret_reg(isa);
   let caller_saved = isa.caller_saved();

   let mut call_obj_bits = vec![0u32; steps.len()];
   let mut branch_targets = HashSet::new();
   let mut next_obj = 0u32;
   for (idx, step) in steps.iter().enumerate() {
      if let Op::Jump(dest) | Op::Branch(dest) = step.op {
         branch_targets.insert(dest);
      }
      if flow::calls(step) && next_obj < FLOW_MAX_OBJ_BITS {
         call_obj_bits[idx] = 1u32 << (FLOW_FIRST_OBJ_SHIFT + next_obj);
         next_obj += 1;
      }
   }

   let mut in_states = vec![CalleeFlowState::unreachable(); steps.len()];
   in_states[0] = CalleeFlowState::entry(isa, src_arg, non_sentinel);
   let mut hit_cycle = false;
   let mut converged = false;
   let mut unmapped_branch = false;

   for _ in 0..MAX_PASSES {
      let mut changed = false;
      for (idx, step) in steps.iter().enumerate() {
         if !in_states[idx].reachable {
            continue;
         }
         let before = in_states[idx].clone();
         let mut out = before.clone();
         for (reg, slot) in out.reg_prov.iter_mut().enumerate() {
            if step.writes & (1 << reg) != 0 {
               *slot = 0;
            }
         }
         for (reg, slot) in out.reg_origin.iter_mut().enumerate() {
            if step.writes & (1 << reg) != 0 {
               *slot = None;
            }
         }
         for (reg, slot) in out.reg_cover.iter_mut().enumerate() {
            if step.writes & (1 << reg) != 0 {
               *slot = 0;
            }
         }
         out.non_sentinel_regs &= !step.writes;
         for (reg, slot) in out.imms.iter_mut().enumerate() {
            if step.writes & (1 << reg) != 0 {
               *slot = None;
            }
         }
         clear_modal_frame_regs(&mut out.frame, step.writes);

         if flow::calls(step) {
            if is_verified_chkstk(ix, &steps, idx) {
               let clobbers = chkstk_clobbers(isa);
               for (reg, slot) in out.reg_prov.iter_mut().enumerate() {
                  if clobbers & (1 << reg) != 0 {
                     *slot = 0;
                  }
               }
               for (reg, slot) in out.reg_origin.iter_mut().enumerate() {
                  if clobbers & (1 << reg) != 0 {
                     *slot = None;
                  }
               }
               for (reg, slot) in out.reg_cover.iter_mut().enumerate() {
                  if clobbers & (1 << reg) != 0 {
                     *slot = 0;
                  }
               }
               out.non_sentinel_regs &= !clobbers;
               for (reg, slot) in out.imms.iter_mut().enumerate() {
                  if clobbers & (1 << reg) != 0 {
                     *slot = None;
                  }
               }
               clear_modal_frame_regs(&mut out.frame, clobbers);
               if let ModalFramePtr::Stack(sp_off) = before.frame[usize::from(isa.sp())] {
                  out.slots.retain(|&slot, _| slot >= sp_off);
                  out.slot_origin.retain(|&slot, _| slot >= sp_off);
                  out.slot_cover.retain(|&slot, _| slot >= sp_off);
                  out.non_sentinel_slots.retain(|&slot| slot >= sp_off);
               }
            } else {
               for (reg, slot) in out.reg_prov.iter_mut().enumerate() {
                  if caller_saved & (1 << reg) != 0 {
                     *slot = 0;
                  }
               }
               for (reg, slot) in out.reg_origin.iter_mut().enumerate() {
                  if caller_saved & (1 << reg) != 0 {
                     *slot = None;
                  }
               }
               for (reg, slot) in out.reg_cover.iter_mut().enumerate() {
                  if caller_saved & (1 << reg) != 0 {
                     *slot = 0;
                  }
               }
               out.non_sentinel_regs &= !caller_saved;
               for (reg, slot) in out.imms.iter_mut().enumerate() {
                  if caller_saved & (1 << reg) != 0 {
                     *slot = None;
                  }
               }
               out.vec_prov.fill(0);
               out.vec_cover.fill(0);
               out.non_sentinel_vecs = 0;
               clear_modal_frame_regs(&mut out.frame, caller_saved);
               if let ModalFramePtr::Stack(sp_off) = before.frame[usize::from(isa.sp())] {
                  let min_safe = if matches!(isa, Isa::X86_64 { win64: true }) {
                     sp_off.checked_add(0x20)
                  } else {
                     Some(sp_off)
                  };
                  if let Some(min_safe) = min_safe {
                     out.slots.retain(|&slot, _| slot >= min_safe);
                     out.slot_origin.retain(|&slot, _| slot >= min_safe);
                     out.slot_cover.retain(|&slot, _| slot >= min_safe);
                     out.non_sentinel_slots.retain(|&slot| slot >= min_safe);
                  } else {
                     out.slots.clear();
                     out.slot_origin.clear();
                     out.slot_cover.clear();
                     out.cond_ff_slot = None;
                     out.non_sentinel_slots.clear();
                  }
               } else {
                  out.slots.clear();
                  out.slot_origin.clear();
                  out.slot_cover.clear();
                  out.cond_ff_slot = None;
                  out.non_sentinel_slots.clear();
               }
               // Clear any stack slot or tracked object field passed by address
               // before applying proven child outputs.
               for reg in args.iter().flatten().copied().chain(std::iter::once(sret)) {
                  if let ModalFramePtr::Stack(slot) = before.frame[usize::from(reg)] {
                     out.invalidate_slot_range(slot, 8);
                  } else {
                     let objs = before.reg_prov[usize::from(reg)] & FLOW_OBJ_MASK;
                     out.invalidate_obj_bits(objs);
                  }
               }
               let diverges = idx + 1 < steps.len() && is_trap_step(&steps[idx + 1]);
               if !diverges && let Op::Call(child) = step.op {
                  for arg_idx in 0..4u8 {
                     let Some(arg) = args[usize::from(arg_idx)] else {
                        continue;
                     };
                     let prov = before.effective_prov(arg);
                     if prov == 0 {
                        continue;
                     }
                     let arg_non_sent = before.is_non_sentinel_arg(arg);
                     let (child_flow, child_cycle) = callee_arg_flow(
                        ix,
                        child,
                        arg_idx,
                        arg_non_sent,
                        depth - 1,
                        memo,
                        active,
                     );
                     hit_cycle |= child_cycle;
                     let p_tainted = before.is_tainted(prov);
                     let propagated = prov | if p_tainted { FLOW_TAINT_BIT } else { 0 };
                     if child_flow.ret {
                        out.reg_prov[usize::from(ret)] |= propagated;
                     }
                     if child_flow.ret2
                        && let Some(r2) = ret2
                     {
                        out.reg_prov[usize::from(r2)] |= propagated;
                     }
                     if child_flow.sret_fields != 0 || child_flow.sret_non_sentinel {
                        out.propagate_to_dst_ptr(
                           &before,
                           sret,
                           prov,
                           child_flow.sret_fields,
                           child_flow.sret_non_sentinel,
                        );
                     }
                     if child_flow.sret_fields == 0
                        && child_flow.sret_unless_ff_cover != 0
                        && p_tainted
                        && let ModalFramePtr::Stack(out_slot) = before.frame[usize::from(sret)]
                     {
                        out.cond_ff_slot = Some((out_slot, child_flow.sret_unless_ff_cover));
                     }
                     for (dst_idx, dst_arg) in args.iter().enumerate() {
                        let fields = child_flow.mut_fields[dst_idx];
                        if fields != 0
                           && let Some(dst_arg) = dst_arg
                        {
                           out.propagate_to_dst_ptr(&before, *dst_arg, prov, fields, false);
                        }
                     }
                  }
               }
               out.reg_prov[usize::from(ret)] |= call_obj_bits[idx];
               if let Ok(cid) = u16::try_from(idx.saturating_add(5)) {
                  out.reg_origin[usize::from(ret)] = Some((cid, 0));
               }
            }
         } else {
            let mut handled_mem_write = false;
            match step.op {
               Op::Addr { reg, .. } => {
                  out.frame[usize::from(reg)] = ModalFramePtr::Disjoint;
               },
               Op::Imm { reg, value } if !step.narrow => {
                  out.frame[usize::from(reg)] = ModalFramePtr::Disjoint;
                  out.imms[usize::from(reg)] = Some(value);
                  if value != u64::MAX {
                     out.non_sentinel_regs |= 1 << reg;
                  }
               },
               Op::Move { dst, src } => {
                  out.reg_prov[usize::from(dst)] = before.effective_prov(src);
                  out.reg_cover[usize::from(dst)] = before.reg_cover[usize::from(src)];
                  out.imms[usize::from(dst)] = before.imms[usize::from(src)];
                  if !step.narrow {
                     out.reg_origin[usize::from(dst)] = before.reg_origin[usize::from(src)];
                     out.frame[usize::from(dst)] = before.frame[usize::from(src)];
                     if before.non_sentinel_regs & (1 << src) != 0 {
                        out.non_sentinel_regs |= 1 << dst;
                     }
                  }
               },
               Op::Offset { reg, base, offset } if !step.narrow => {
                  let next_frame = before.frame[usize::from(base)].offset(offset);
                  out.frame[usize::from(reg)] = next_frame;
                  if !matches!(next_frame, ModalFramePtr::Stack(_)) {
                     out.reg_prov[usize::from(reg)] = before.reg_prov[usize::from(base)];
                     out.reg_origin[usize::from(reg)] =
                        before.reg_origin[usize::from(base)].and_then(|(bid, bias)| {
                           bias.checked_add(offset).map(|next| (bid, next))
                        });
                     if offset == 0 && before.non_sentinel_regs & (1 << base) != 0 {
                        out.non_sentinel_regs |= 1 << reg;
                     }
                  }
               },
               Op::Store {
                  value,
                  base,
                  offset,
                  size,
               } => {
                  handled_mem_write = true;
                  let (val_prov, val_origin, val_cover, val_non_sent, is_byte0_ff) = match value {
                     Value::Reg(src) if isa == Isa::Aarch64 && src == 31 => {
                        (0, None, 0, size == 8, false)
                     },
                     Value::Reg(src) => {
                        (
                           before.effective_prov(src),
                           before.reg_origin[usize::from(src)],
                           before.reg_cover[usize::from(src)],
                           size == 8 && before.non_sentinel_regs & (1 << src) != 0,
                           size == 1
                              && before.imms[usize::from(src)].is_some_and(|v| (v & 0xFF) == 0xFF),
                        )
                     },
                     Value::Imm(v) => (0, None, 0, size == 8 && v != u64::MAX, size == 1 && (v & 0xFF) == 0xFF),
                  };
                  if let ModalFramePtr::Stack(base_off) = before.frame[usize::from(base)] {
                     if let Some(slot) = base_off.checked_add(offset) {
                        out.invalidate_slot_range(slot, usize::from(size));
                        out.set_slot(slot, val_prov);
                        if size == 8
                           && let Some(orig) = val_origin
                           && (out.slot_origin.contains_key(&slot)
                              || out.slot_origin.len() < FLOW_MAX_SLOTS)
                        {
                           out.slot_origin.insert(slot, orig);
                        }
                        if val_cover != 0 {
                           out.slot_cover.insert(slot, val_cover);
                        }
                        if val_non_sent {
                           out.non_sentinel_slots.insert(slot);
                        }
                     } else {
                        out.slots.clear();
                        out.slot_origin.clear();
                        out.slot_cover.clear();
                        out.cond_ff_slot = None;
                        out.non_sentinel_slots.clear();
                     }
                  } else {
                     out.record_store_to_obj(
                        before.reg_prov[usize::from(base)],
                        before.reg_origin[usize::from(base)],
                        offset,
                        size,
                        before.is_tainted(val_prov),
                        val_cover,
                        val_non_sent,
                        is_byte0_ff,
                     );
                  }
               },
               Op::StorePair {
                  values: [first, second],
                  base,
                  offset,
                  size,
               } => {
                  handled_mem_write = true;
                  let v1 = if isa == Isa::Aarch64 && first == 31 {
                     0
                  } else {
                     before.effective_prov(first)
                  };
                  let v2 = if isa == Isa::Aarch64 && second == 31 {
                     0
                  } else {
                     before.effective_prov(second)
                  };
                  let o1 = if isa == Isa::Aarch64 && first == 31 {
                     None
                  } else {
                     before.reg_origin[usize::from(first)]
                  };
                  let o2 = if isa == Isa::Aarch64 && second == 31 {
                     None
                  } else {
                     before.reg_origin[usize::from(second)]
                  };
                  let c1 = if isa == Isa::Aarch64 && first == 31 {
                     0
                  } else {
                     before.reg_cover[usize::from(first)]
                  };
                  let c2 = if isa == Isa::Aarch64 && second == 31 {
                     0
                  } else {
                     before.reg_cover[usize::from(second)]
                  };
                  let ns1 = size == 8
                     && ((isa == Isa::Aarch64 && first == 31)
                        || before.non_sentinel_regs & (1 << first) != 0);
                  let ns2 = size == 8
                     && ((isa == Isa::Aarch64 && second == 31)
                        || before.non_sentinel_regs & (1 << second) != 0);
                  if let ModalFramePtr::Stack(base_off) = before.frame[usize::from(base)] {
                     if let Some(slot) = base_off.checked_add(offset) {
                        out.invalidate_slot_range(slot, usize::from(size) * 2);
                        out.set_slot(slot, v1);
                        if size == 8
                           && let Some(orig) = o1
                           && (out.slot_origin.contains_key(&slot)
                              || out.slot_origin.len() < FLOW_MAX_SLOTS)
                        {
                           out.slot_origin.insert(slot, orig);
                        }
                        if c1 != 0 {
                           out.slot_cover.insert(slot, c1);
                        }
                        if ns1 {
                           out.non_sentinel_slots.insert(slot);
                        }
                        if let Some(hi) = slot.checked_add(isize::from(size)) {
                           out.set_slot(hi, v2);
                           if size == 8
                              && let Some(orig) = o2
                              && (out.slot_origin.contains_key(&hi)
                                 || out.slot_origin.len() < FLOW_MAX_SLOTS)
                           {
                              out.slot_origin.insert(hi, orig);
                           }
                           if c2 != 0 {
                              out.slot_cover.insert(hi, c2);
                           }
                           if ns2 {
                              out.non_sentinel_slots.insert(hi);
                           }
                        }
                     } else {
                        out.slots.clear();
                        out.slot_origin.clear();
                        out.slot_cover.clear();
                        out.cond_ff_slot = None;
                        out.non_sentinel_slots.clear();
                     }
                  } else {
                     let base_prov = before.reg_prov[usize::from(base)];
                     let base_origin = before.reg_origin[usize::from(base)];
                     out.record_store_to_obj(
                        base_prov,
                        base_origin,
                        offset,
                        size,
                        before.is_tainted(v1),
                        c1,
                        ns1,
                        false,
                     );
                     if let Some(hi) = offset.checked_add(isize::from(size)) {
                        out.record_store_to_obj(
                           base_prov,
                           base_origin,
                           hi,
                           size,
                           before.is_tainted(v2),
                           c2,
                           ns2,
                           false,
                        );
                     }
                  }
               },
               Op::Load {
                  reg,
                  base,
                  offset,
                  size,
               } => {
                  if isa != Isa::Aarch64 || reg != 31 {
                     let (loaded, loaded_origin, loaded_cover, loaded_ns) =
                        match before.frame[usize::from(base)] {
                           ModalFramePtr::Stack(base_off) => {
                              base_off.checked_add(offset).map_or((0, None, 0, false), |slot| {
                                 (
                                    before.slots.get(&slot).copied().unwrap_or(0),
                                    if size == 8 {
                                       before.slot_origin.get(&slot).copied()
                                    } else {
                                       None
                                    },
                                    before.slot_cover.get(&slot).copied().unwrap_or(0),
                                    size == 8 && before.non_sentinel_slots.contains(&slot),
                                 )
                              })
                           },
                           _ => {
                              (
                                 before.reg_prov[usize::from(base)],
                                 None,
                                 0,
                                 size == 8
                                    && offset == 0
                                    && before.reg_prov[usize::from(base)]
                                       & before.non_sentinel_objs
                                       != 0,
                              )
                           },
                        };
                     out.reg_prov[usize::from(reg)] = loaded;
                     out.reg_origin[usize::from(reg)] = loaded_origin;
                     out.reg_cover[usize::from(reg)] = loaded_cover;
                     if loaded_ns {
                        out.non_sentinel_regs |= 1 << reg;
                     }
                     out.frame[usize::from(reg)] = ModalFramePtr::Disjoint;
                  }
               },
               Op::LoadPair {
                  regs: [first, second],
                  base,
                  offset,
                  size,
               } => {
                  let load_at = |off: isize| -> (u32, Option<(u16, isize)>, u8, bool) {
                     match before.frame[usize::from(base)] {
                        ModalFramePtr::Stack(base_off) => {
                           base_off.checked_add(off).map_or((0, None, 0, false), |slot| {
                              (
                                 before.slots.get(&slot).copied().unwrap_or(0),
                                 if size == 8 {
                                    before.slot_origin.get(&slot).copied()
                                 } else {
                                    None
                                 },
                                 before.slot_cover.get(&slot).copied().unwrap_or(0),
                                 size == 8 && before.non_sentinel_slots.contains(&slot),
                              )
                           })
                        },
                        _ => {
                           (
                              before.reg_prov[usize::from(base)],
                              None,
                              0,
                              size == 8
                                 && off == 0
                                 && before.reg_prov[usize::from(base)] & before.non_sentinel_objs
                                    != 0,
                           )
                        },
                     }
                  };
                  if isa != Isa::Aarch64 || first != 31 {
                     let (p, o, c, ns) = load_at(offset);
                     out.reg_prov[usize::from(first)] = p;
                     out.reg_origin[usize::from(first)] = o;
                     out.reg_cover[usize::from(first)] = c;
                     if ns {
                        out.non_sentinel_regs |= 1 << first;
                     }
                     out.frame[usize::from(first)] = ModalFramePtr::Disjoint;
                  }
                  if (isa != Isa::Aarch64 || second != 31)
                     && let Some(hi) = offset.checked_add(isize::from(size))
                  {
                     let (p, o, c, ns) = load_at(hi);
                     out.reg_prov[usize::from(second)] = p;
                     out.reg_origin[usize::from(second)] = o;
                     out.reg_cover[usize::from(second)] = c;
                     if ns {
                        out.non_sentinel_regs |= 1 << second;
                     }
                     out.frame[usize::from(second)] = ModalFramePtr::Disjoint;
                  }
               },
               Op::Other => {
                  handled_mem_write = match isa {
                     Isa::X86_64 { .. } => callee_flow_x86_other(ix, step, &before, &mut out),
                     Isa::Aarch64 => callee_flow_arm64_other(ix, step, &before, &mut out),
                     Isa::Thumb2 => false,
                  };
               },
               _ => {},
            }
            if !handled_mem_write {
               match step.mem_write {
                  MemWrite::None => {
                     if let Op::Atomic { base, .. } = step.op {
                        if matches!(before.frame[usize::from(base)], ModalFramePtr::Stack(_)) {
                           out.slots.clear();
                           out.slot_origin.clear();
                           out.slot_cover.clear();
                           out.cond_ff_slot = None;
                           out.non_sentinel_slots.clear();
                        } else {
                           let objs = before.reg_prov[usize::from(base)] & FLOW_OBJ_MASK;
                           if objs == 0 {
                              out.invalidate_all_objs();
                           } else {
                              out.invalidate_obj_bits(objs);
                           }
                        }
                     }
                  },
                  MemWrite::Base { base, offset, size } => {
                     if let ModalFramePtr::Stack(base_off) = before.frame[usize::from(base)] {
                        if let Some(slot) = base_off.checked_add(offset) {
                           out.invalidate_slot_range(slot, usize::from(size));
                        } else {
                           out.slots.clear();
                           out.slot_origin.clear();
                           out.slot_cover.clear();
                           out.cond_ff_slot = None;
                           out.non_sentinel_slots.clear();
                        }
                     } else {
                        if before.frame[usize::from(base)] != ModalFramePtr::Disjoint {
                           out.slots.clear();
                           out.slot_origin.clear();
                           out.slot_cover.clear();
                           out.cond_ff_slot = None;
                           out.non_sentinel_slots.clear();
                        }
                        out.record_store_to_obj(
                           before.reg_prov[usize::from(base)],
                           before.reg_origin[usize::from(base)],
                           offset,
                           size,
                           false,
                           0,
                           false,
                           false,
                        );
                     }
                  },
                  MemWrite::Unknown => {
                     if !matches!(step.native, Native::X86(Mnemonic::Movsb)) {
                        out.slots.clear();
                        out.slot_origin.clear();
                        out.slot_cover.clear();
                        out.cond_ff_slot = None;
                        out.non_sentinel_slots.clear();
                        out.invalidate_all_objs();
                     }
                  },
               }
            }
         }
         if let Some((reg, by)) = step.writeback {
            out.reg_prov[usize::from(reg)] = 0;
            out.reg_origin[usize::from(reg)] = None;
            out.reg_cover[usize::from(reg)] = 0;
            out.non_sentinel_regs &= !(1 << reg);
            out.imms[usize::from(reg)] = None;
            out.frame[usize::from(reg)] = before.frame[usize::from(reg)].offset(by);
         }
         if is_trap_step(step) {
            continue;
         }

         match step.op {
            Op::Ret => {},
            Op::Jump(target) => {
               if func_range.contains(&target) {
                  if let Some(&target_idx) = by_addr.get(&target) {
                     changed |= in_states[target_idx].meet_from(&out);
                  } else {
                     unmapped_branch = true;
                     break;
                  }
               }
            },
            Op::Branch(target) => {
               let no_bypass = !branch_targets.contains(&step.at);
               let pruned = if no_bypass {
                  branch_prunes_sentinel_none(ix, &steps, idx, &before)
               } else {
                  None
               };
               let promote_ff = if no_bypass {
                  branch_promotes_cond_ff(ix, &steps, idx, &before)
               } else {
                  None
               };
               let promote_state = |base_out: &CalleeFlowState| -> CalleeFlowState {
                  let mut next = base_out.clone();
                  if let Some((ff_slot, cover)) = base_out.cond_ff_slot {
                     next.cond_ff_slot = None;
                     next.sret_cover_req = cover;
                     for bit in 0..8u8 {
                        if cover & (1 << bit) != 0
                           && let Some(s) = ff_slot.checked_add(isize::from(bit) * 8)
                        {
                           next.slot_cover.insert(s, 1u8 << bit);
                        }
                     }
                  }
                  next
               };
               if pruned != Some(false) && idx + 1 < steps.len() {
                  if promote_ff == Some(true) {
                     let promoted = promote_state(&out);
                     changed |= in_states[idx + 1].meet_from(&promoted);
                  } else {
                     changed |= in_states[idx + 1].meet_from(&out);
                  }
               }
               if pruned != Some(true) {
                  if let Some(&target_idx) = by_addr.get(&target) {
                     if promote_ff == Some(false) {
                        let promoted = promote_state(&out);
                        changed |= in_states[target_idx].meet_from(&promoted);
                     } else {
                        changed |= in_states[target_idx].meet_from(&out);
                     }
                  } else {
                     unmapped_branch = true;
                     break;
                  }
               }
            },
            _ => {
               if idx + 1 < steps.len() {
                  changed |= in_states[idx + 1].meet_from(&out);
               }
            },
         }
      }
      if unmapped_branch {
         break;
      }
      if !changed {
         converged = true;
         break;
      }
   }

   let mut agreed: Option<CalleeFlow> = None;
   let mut agreed_unless_ff: Option<u8> = None;
   if converged && !unmapped_branch {
      for (idx, step) in steps.iter().enumerate() {
         if !in_states[idx].reachable {
            continue;
         }
         let out = &in_states[idx];
         let (exit_flow, exit_uff) = match step.op {
            Op::Ret => {
               let sret_fields = out.exit_sret_fields();
               let sret_cover = out.exit_sret_cover();
               (
                  CalleeFlow {
                     ret: out.is_tainted(out.effective_prov(ret)),
                     ret2: ret2.is_some_and(|r2| out.is_tainted(out.effective_prov(r2))),
                     sret_fields,
                     sret_cover,
                     sret_unless_ff_cover: 0,
                     mut_fields: out.mutated_arg_fields(isa, src_arg),
                     sret_non_sentinel: out.sret_non_sentinel,
                  },
                  out.effective_unless_ff_cover(),
               )
            },
            Op::Jump(target) if !func_range.contains(&target) => {
               let mut tail_state = out.clone();
               if !callee_is_read_only_leaf(ix, target) {
                  // A non-read-only tail callee may overwrite any pre-jump
                  // object/sret field; keep only facts proven by the tail callee
                  // itself.
                  tail_state.invalidate_all_objs();
               }
               let arg0_is_sret = isa.arg(0) == Some(sret);
               let shift_fields = |fields: u8, bias: isize| -> u8 {
                  let mut shifted = 0u8;
                  for bit in 0..8u8 {
                     if fields & (1u8 << bit) != 0
                        && let Some(off) = bias.checked_add(isize::from(bit) * 8)
                        && off >= 0
                        && off % 8 == 0
                        && let Ok(dst_bit) = u32::try_from(off / 8)
                        && dst_bit < 8
                     {
                        shifted |= 1u8 << dst_bit;
                     }
                  }
                  shifted
               };
               let mut tail_flow = CalleeFlow {
                  ret: false,
                  ret2: false,
                  sret_fields: tail_state.exit_sret_fields(),
                  sret_cover: tail_state.exit_sret_cover(),
                  sret_unless_ff_cover: 0,
                  mut_fields: tail_state.mutated_arg_fields(isa, src_arg),
                  sret_non_sentinel: tail_state.sret_non_sentinel,
               };
               for arg_idx in 0..4u8 {
                  let Some(arg) = args[usize::from(arg_idx)] else {
                     continue;
                  };
                  let prov = out.effective_prov(arg);
                  if !out.is_tainted(prov) {
                     continue;
                  }
                  let (child_flow, child_cycle) = callee_arg_flow(
                     ix,
                     target,
                     arg_idx,
                     out.is_non_sentinel_arg(arg),
                     depth - 1,
                     memo,
                     active,
                  );
                  hit_cycle |= child_cycle;
                  tail_flow.ret |= child_flow.ret;
                  tail_flow.ret2 |= child_flow.ret2;
                  if child_flow.sret_fields != 0
                     || child_flow.sret_cover != 0
                     || child_flow.sret_unless_ff_cover != 0
                     || child_flow.sret_non_sentinel
                  {
                     let sret_prov = out.reg_prov[usize::from(sret)];
                     if let Some((bid, bias)) = out.reg_origin[usize::from(sret)] {
                        if sret_prov & FLOW_SRET_BIT != 0 && bid == 4 {
                           tail_flow.sret_fields |= shift_fields(child_flow.sret_fields, bias);
                           if bias == 0 {
                              if tail_flow.sret_cover == 0 {
                                 tail_flow.sret_cover = child_flow.sret_cover;
                              }
                              if tail_flow.sret_unless_ff_cover == 0 {
                                 tail_flow.sret_unless_ff_cover = child_flow.sret_unless_ff_cover;
                              }
                              tail_flow.sret_non_sentinel |= child_flow.sret_non_sentinel;
                           }
                        }
                        if child_flow.sret_fields != 0 {
                           for obj in 0..4u8 {
                              let expected_bid =
                                 if obj == 0 && arg0_is_sret { 4 } else { u16::from(obj) };
                              if obj != src_arg && sret_prov & (1u32 << obj) != 0 && bid == expected_bid
                              {
                                 tail_flow.mut_fields[usize::from(obj)] |=
                                    shift_fields(child_flow.sret_fields, bias);
                              }
                           }
                        }
                     }
                  }
                  for (dst_idx, dst_arg) in args.iter().enumerate() {
                     let fields = child_flow.mut_fields[dst_idx];
                     if fields != 0
                        && let Some(dst_arg) = dst_arg
                        && let Some((bid, bias)) = out.reg_origin[usize::from(*dst_arg)]
                     {
                        let dst_prov = out.reg_prov[usize::from(*dst_arg)];
                        let shifted = shift_fields(fields, bias);
                        if shifted != 0 {
                           if dst_prov & FLOW_SRET_BIT != 0 && bid == 4 {
                              tail_flow.sret_fields |= shifted;
                              if tail_flow.sret_cover == 0 {
                                 tail_flow.sret_cover = 1u8 << shifted.trailing_zeros();
                              }
                           }
                           for obj in 0..4u8 {
                              let expected_bid =
                                 if obj == 0 && arg0_is_sret { 4 } else { u16::from(obj) };
                              if obj != src_arg && dst_prov & (1u32 << obj) != 0 && bid == expected_bid
                              {
                                 tail_flow.mut_fields[usize::from(obj)] |= shifted;
                              }
                           }
                        }
                     }
                  }
               }
               let tail_uff = if tail_flow.sret_cover != 0 {
                  Some(tail_flow.sret_cover)
               } else if tail_flow.sret_unless_ff_cover != 0 {
                  Some(tail_flow.sret_unless_ff_cover)
               } else {
                  tail_state.effective_unless_ff_cover()
               };
               (tail_flow, tail_uff)
            },
            _ => continue,
         };
         if let Some(uff) = exit_uff {
            agreed_unless_ff =
               Some(agreed_unless_ff.map_or(uff, |prev| combine_sret_cover(prev, uff)));
         }
         agreed = Some(agreed.map_or(exit_flow, |prev| prev.intersect(exit_flow)));
      }
   }

   let mut result = agreed.unwrap_or(CalleeFlow::NONE);
   if agreed.is_some() {
      result.sret_unless_ff_cover = agreed_unless_ff.unwrap_or(0);
   }
   active.remove(&key);
   if !hit_cycle {
      memo.insert(key, result);
   }
   (result, hit_cycle)
}

const PARSER_KEY_BYTES: &[u8] = b"ManaContextMenuKey";
const PARSER_KEY_BASE: u64 = 0x0001_0000_0000_0000;
const PARSER_SRET_BASE: u64 = 0x0002_0000_0000_0000;
const PARSER_STACK_BASE: u64 = 0x0003_0000_0000_0000;
const PARSER_RET_SENTINEL: u64 = 0xFFFF_FFFF_FFFF_FF00;

struct KeySliceEval {
   ret:              Option<u64>,
   ret_byte:         Option<u8>,
   ret2:             Option<u64>,
   sret_qwords:      [Option<u64>; 8],
   sret_written_end: usize,
}

#[derive(Clone, Copy, Default)]
struct X86EvalFlags(u8);

impl X86EvalFlags {
   const ZF: u8 = 1 << 0;
   const CF: u8 = 1 << 1;
   const SF: u8 = 1 << 2;
   const OF: u8 = 1 << 3;
   const VALID: u8 = 1 << 4;

   const fn cf(self) -> bool {
      self.0 & Self::CF != 0
   }

   const fn set_mask(&mut self, bits: u8) {
      self.0 = Self::VALID | bits;
   }

   const fn set_cf(&mut self, cf: bool) {
      if cf {
         self.0 |= Self::CF;
      } else {
         self.0 &= !Self::CF;
      }
   }

   const fn check_cond(self, mnemonic: Mnemonic) -> Option<bool> {
      if self.0 & Self::VALID == 0 {
         return None;
      }
      let zf = self.0 & Self::ZF != 0;
      let cf = self.0 & Self::CF != 0;
      let sf = self.0 & Self::SF != 0;
      let of = self.0 & Self::OF != 0;
      let matched = match mnemonic {
         Mnemonic::Je | Mnemonic::Sete | Mnemonic::Cmove => zf,
         Mnemonic::Jne | Mnemonic::Setne | Mnemonic::Cmovne => !zf,
         Mnemonic::Jb | Mnemonic::Setb | Mnemonic::Cmovb => cf,
         Mnemonic::Jae | Mnemonic::Setae | Mnemonic::Cmovae => !cf,
         Mnemonic::Jbe | Mnemonic::Setbe | Mnemonic::Cmovbe => cf || zf,
         Mnemonic::Ja | Mnemonic::Seta | Mnemonic::Cmova => !cf && !zf,
         Mnemonic::Js | Mnemonic::Sets | Mnemonic::Cmovs => sf,
         Mnemonic::Jns | Mnemonic::Setns | Mnemonic::Cmovns => !sf,
         Mnemonic::Jl | Mnemonic::Setl | Mnemonic::Cmovl => sf != of,
         Mnemonic::Jge | Mnemonic::Setge | Mnemonic::Cmovge => sf == of,
         Mnemonic::Jle | Mnemonic::Setle | Mnemonic::Cmovle => zf || (sf != of),
         Mnemonic::Jg | Mnemonic::Setg | Mnemonic::Cmovg => !zf && (sf == of),
         _ => return None,
      };
      Some(matched)
   }
}

/// Bounded, read-only concrete evaluator for pure x86-64 integer slice helpers
/// (e.g. `trim_start`, `split_word`, `starts_with`) operating solely on
/// [`PARSER_KEY_BYTES`], an optional local `sret` buffer, its own stack frame,
/// and read-only image data. Fails closed (`None`) on any unmodeled instruction,
/// global/heap write, indirect branch, or step/depth overflow.
#[expect(
   clippy::too_many_lines,
   reason = "bounded pure-integer x86-64 interpreter for parser slice helpers"
)]
fn eval_x86_key_slice_helper(
   ix: &Index<'_>,
   callee: usize,
   arg_vals: &[Option<u64>; 4],
   has_sret: bool,
) -> Option<KeySliceEval> {
   use iced_x86::{
      DecoderOptions,
      OpKind,
      Register,
   };
   const MAX_STEPS: usize = 2048;
   const MAX_CALL_DEPTH: usize = 16;
   const STACK_SIZE: usize = 4096;
   const SRET_SIZE: usize = 64;

   let isa = ix.isa;
   let mut regs = [0u64; 16];
   let mut reg_valid = [0u8; 16];
   let mut stack_buf = [0u8; STACK_SIZE];
   let mut stack_valid = [false; STACK_SIZE];
   let mut sret_buf = [0u8; SRET_SIZE];
   let mut sret_valid = [false; SRET_SIZE];
   let mut sret_written_end = 0usize;
   let mut flags = X86EvalFlags::default();

   // Initialize stack with sentinel return address at top of frame.
   let init_sp = PARSER_STACK_BASE + (STACK_SIZE as u64) - 16;
   regs[4] = init_sp;
   reg_valid[4] = 0xFF;
   let sp_off = STACK_SIZE - 16;
   stack_buf[sp_off..sp_off + 8].copy_from_slice(&PARSER_RET_SENTINEL.to_le_bytes());
   stack_valid[sp_off..sp_off + 8].fill(true);

   for (idx, val) in arg_vals.iter().enumerate() {
      if let Some(reg) = isa.arg(idx)
         && let Some(v) = val
      {
         let n = usize::from(reg);
         if n < 16 {
            regs[n] = *v;
            reg_valid[n] = 0xFF;
         }
      }
   }
   if has_sret {
      let sret_n = usize::from(isa.sret());
      if sret_n < 16 {
         regs[sret_n] = PARSER_SRET_BASE;
         reg_valid[sret_n] = 0xFF;
      }
   }

   let width_mask = |bits: u8| -> u64 {
      match bits {
         8 => 0xFF,
         16 => 0xFFFF,
         32 => 0xFFFF_FFFF,
         _ => u64::MAX,
      }
   };
   let valid_mask_for_bits = |bits: u8| -> u8 {
      match bits {
         8 => 0x01,
         16 => 0x03,
         32 => 0x0F,
         _ => 0xFF,
      }
   };
   let read_reg = |regs: &[u64; 16], reg_valid: &[u8; 16], r: Register| -> Option<(u64, u8, u8)> {
      let n = r.full_register().number();
      if n >= 16 {
         return None;
      }
      if r.is_gpr64() {
         Some((regs[n], reg_valid[n], 64))
      } else if r.is_gpr32() {
         Some((regs[n] & 0xFFFF_FFFF, reg_valid[n] & 0x0F, 32))
      } else if r.is_gpr16() {
         Some((regs[n] & 0xFFFF, reg_valid[n] & 0x03, 16))
      } else if r.is_gpr8() {
         if matches!(r, Register::AH | Register::CH | Register::DH | Register::BH) {
            Some(((regs[n] >> 8) & 0xFF, (reg_valid[n] >> 1) & 0x01, 8))
         } else {
            Some((regs[n] & 0xFF, reg_valid[n] & 0x01, 8))
         }
      } else {
         None
      }
   };
   let write_reg = |regs: &mut [u64; 16], reg_valid: &mut [u8; 16], r: Register, val: u64, vmask: u8| -> Option<()> {
      let n = r.full_register().number();
      if n >= 16 {
         return None;
      }
      if r.is_gpr64() {
         regs[n] = val;
         reg_valid[n] = vmask;
      } else if r.is_gpr32() {
         regs[n] = val & 0xFFFF_FFFF;
         reg_valid[n] = if vmask & 0x0F == 0x0F { 0xFF } else { vmask & 0x0F };
      } else if r.is_gpr16() {
         regs[n] = (regs[n] & !0xFFFF) | (val & 0xFFFF);
         reg_valid[n] = (reg_valid[n] & !0x03) | (vmask & 0x03);
      } else if r.is_gpr8() {
         if matches!(r, Register::AH | Register::CH | Register::DH | Register::BH) {
            regs[n] = (regs[n] & !0xFF00) | ((val & 0xFF) << 8);
            reg_valid[n] = (reg_valid[n] & !0x02) | ((vmask & 0x01) << 1);
         } else {
            regs[n] = (regs[n] & !0xFF) | (val & 0xFF);
            reg_valid[n] = (reg_valid[n] & !0x01) | (vmask & 0x01);
         }
      } else {
         return None;
      }
      Some(())
   };

   let read_mem = |addr: u64,
                   size: usize,
                   stack_buf: &[u8; STACK_SIZE],
                   stack_valid: &[bool; STACK_SIZE],
                   sret_buf: &[u8; SRET_SIZE],
                   sret_valid: &[bool; SRET_SIZE]|
    -> Option<(u64, u8)> {
      if !matches!(size, 1 | 2 | 4 | 8) {
         return None;
      }
      let mut bytes = [0u8; 8];
      let mut vmask = 0u8;
      if addr >= PARSER_KEY_BASE
         && let Some(off) = addr.checked_sub(PARSER_KEY_BASE).and_then(|d| usize::try_from(d).ok())
         && off.checked_add(size).is_some_and(|e| e <= PARSER_KEY_BYTES.len())
      {
         bytes[..size].copy_from_slice(&PARSER_KEY_BYTES[off..off + size]);
         vmask = valid_mask_for_bits(u8::try_from(size * 8).ok()?);
      } else if addr >= PARSER_SRET_BASE
         && let Some(off) = addr.checked_sub(PARSER_SRET_BASE).and_then(|d| usize::try_from(d).ok())
         && off.checked_add(size).is_some_and(|e| e <= SRET_SIZE)
      {
         bytes[..size].copy_from_slice(&sret_buf[off..off + size]);
         for (i, &v) in sret_valid[off..off + size].iter().enumerate() {
            if v {
               vmask |= 1u8 << i;
            }
         }
      } else if addr >= PARSER_STACK_BASE
         && let Some(off) = addr.checked_sub(PARSER_STACK_BASE).and_then(|d| usize::try_from(d).ok())
         && off.checked_add(size).is_some_and(|e| e <= STACK_SIZE)
      {
         bytes[..size].copy_from_slice(&stack_buf[off..off + size]);
         for (i, &v) in stack_valid[off..off + size].iter().enumerate() {
            if v {
               vmask |= 1u8 << i;
            }
         }
      } else if let Ok(uaddr) = usize::try_from(addr)
         && let Some(slice) = ix.image.read(uaddr, size)
      {
         bytes[..size].copy_from_slice(slice);
         vmask = valid_mask_for_bits(u8::try_from(size * 8).ok()?);
      } else {
         return None;
      }
      Some((u64::from_le_bytes(bytes), vmask))
   };

   let write_mem = |addr: u64,
                    size: usize,
                    val: u64,
                    vmask: u8,
                    stack_buf: &mut [u8; STACK_SIZE],
                    stack_valid: &mut [bool; STACK_SIZE],
                    sret_buf: &mut [u8; SRET_SIZE],
                    sret_valid: &mut [bool; SRET_SIZE],
                    sret_written_end: &mut usize|
    -> Option<()> {
      if !matches!(size, 1 | 2 | 4 | 8) {
         return None;
      }
      let bytes = val.to_le_bytes();
      if addr >= PARSER_SRET_BASE
         && let Some(off) = addr.checked_sub(PARSER_SRET_BASE).and_then(|d| usize::try_from(d).ok())
         && off.checked_add(size).is_some_and(|e| e <= SRET_SIZE)
      {
         sret_buf[off..off + size].copy_from_slice(&bytes[..size]);
         for i in 0..size {
            sret_valid[off + i] = (vmask & (1u8 << i)) != 0;
         }
         *sret_written_end = (*sret_written_end).max(off + size);
         Some(())
      } else if addr >= PARSER_STACK_BASE
         && let Some(off) = addr.checked_sub(PARSER_STACK_BASE).and_then(|d| usize::try_from(d).ok())
         && off.checked_add(size).is_some_and(|e| e <= STACK_SIZE)
      {
         stack_buf[off..off + size].copy_from_slice(&bytes[..size]);
         for i in 0..size {
            stack_valid[off + i] = (vmask & (1u8 << i)) != 0;
         }
         Some(())
      } else {
         None
      }
   };

   let eval_mem_addr = |insn: &iced_x86::Instruction,
                        regs: &[u64; 16],
                        reg_valid: &[u8; 16]|
    -> Option<u64> {
      if !matches!(insn.segment_prefix(), Register::None | Register::DS | Register::SS) {
         return None;
      }
      let base = insn.memory_base();
      if base == Register::RIP {
         return Some(insn.memory_displacement64());
      }
      let mut addr = 0u64;
      if base != Register::None {
         let (v, vm, bits) = read_reg(regs, reg_valid, base)?;
         if vm != valid_mask_for_bits(bits) {
            return None;
         }
         addr = addr.wrapping_add(v);
      }
      let index = insn.memory_index();
      if index != Register::None {
         let (v, vm, bits) = read_reg(regs, reg_valid, index)?;
         if vm != valid_mask_for_bits(bits) {
            return None;
         }
         addr = addr.wrapping_add(v.wrapping_mul(u64::from(insn.memory_index_scale())));
      }
      Some(addr.wrapping_add(insn.memory_displacement64()))
   };

   let update_sub_flags = |a: u64, b: u64, bits: u8, flags: &mut X86EvalFlags| -> u64 {
      let mask = width_mask(bits);
      let sign = 1u64 << (bits - 1);
      let ua = a & mask;
      let ub = b & mask;
      let computed = ua.wrapping_sub(ub) & mask;
      let mut f = 0u8;
      if computed == 0 {
         f |= X86EvalFlags::ZF;
      }
      if ua < ub {
         f |= X86EvalFlags::CF;
      }
      if (computed & sign) != 0 {
         f |= X86EvalFlags::SF;
      }
      if ((ua ^ ub) & (ua ^ computed) & sign) != 0 {
         f |= X86EvalFlags::OF;
      }
      flags.set_mask(f);
      computed
   };
   let update_add_flags = |a: u64, b: u64, bits: u8, flags: &mut X86EvalFlags| -> u64 {
      let mask = width_mask(bits);
      let sign = 1u64 << (bits - 1);
      let ua = a & mask;
      let ub = b & mask;
      let computed = ua.wrapping_add(ub) & mask;
      let mut f = 0u8;
      if computed == 0 {
         f |= X86EvalFlags::ZF;
      }
      if computed < ua {
         f |= X86EvalFlags::CF;
      }
      if (computed & sign) != 0 {
         f |= X86EvalFlags::SF;
      }
      if (!(ua ^ ub) & (ua ^ computed) & sign) != 0 {
         f |= X86EvalFlags::OF;
      }
      flags.set_mask(f);
      computed
   };
   let update_logic_flags = |val: u64, bits: u8, flags: &mut X86EvalFlags| {
      let mask = width_mask(bits);
      let sign = 1u64 << (bits - 1);
      let r = val & mask;
      let mut f = 0u8;
      if r == 0 {
         f |= X86EvalFlags::ZF;
      }
      if (r & sign) != 0 {
         f |= X86EvalFlags::SF;
      }
      flags.set_mask(f);
   };

   let mut ip = callee;
   let mut call_depth = 0usize;
   for _ in 0..MAX_STEPS {
      let slice = ix.image.read(ip, 15).or_else(|| {
         let mut len = 14usize;
         while len > 0 {
            if let Some(s) = ix.image.read(ip, len) {
               return Some(s);
            }
            len -= 1;
         }
         None
      })?;
      let insn = Decoder::with_ip(64, slice, ip as u64, DecoderOptions::NONE).decode();
      if insn.is_invalid() || insn.len() == 0 {
         return None;
      }
      let next_ip = ip.checked_add(insn.len())?;
      let read_op_raw = |op_idx: u32,
                         regs: &[u64; 16],
                         reg_valid: &[u8; 16],
                         stack_buf: &[u8; STACK_SIZE],
                         stack_valid: &[bool; STACK_SIZE],
                         sret_buf: &[u8; SRET_SIZE],
                         sret_valid: &[bool; SRET_SIZE]|
       -> Option<(u64, u8, u8)> {
         match insn.op_kind(op_idx) {
            OpKind::Register => read_reg(regs, reg_valid, insn.op_register(op_idx)),
            OpKind::Memory => {
               let size = insn.memory_size().size();
               let addr = eval_mem_addr(&insn, regs, reg_valid)?;
               let (v, vm) = read_mem(addr, size, stack_buf, stack_valid, sret_buf, sret_valid)?;
               Some((v, vm, u8::try_from(size * 8).ok()?))
            },
            OpKind::Immediate8
            | OpKind::Immediate8_2nd
            | OpKind::Immediate16
            | OpKind::Immediate32
            | OpKind::Immediate64
            | OpKind::Immediate8to16
            | OpKind::Immediate8to32
            | OpKind::Immediate8to64
            | OpKind::Immediate32to64 => Some((insn.immediate(op_idx), 0xFF, 64)),
            _ => None,
         }
      };

      match insn.mnemonic() {
         Mnemonic::Nop | Mnemonic::Fnop | Mnemonic::Endbr64 => {
            ip = next_ip;
         },
         Mnemonic::Push => {
            let (v, vm, bits) = read_op_raw(
               0,
               &regs,
               &reg_valid,
               &stack_buf,
               &stack_valid,
               &sret_buf,
               &sret_valid,
            )?;
            if bits != 64 || reg_valid[4] != 0xFF {
               return None;
            }
            regs[4] = regs[4].wrapping_sub(8);
            write_mem(
               regs[4],
               8,
               v,
               vm,
               &mut stack_buf,
               &mut stack_valid,
               &mut sret_buf,
               &mut sret_valid,
               &mut sret_written_end,
            )?;
            ip = next_ip;
         },
         Mnemonic::Pop => {
            if insn.op0_kind() != OpKind::Register
               || !insn.op0_register().is_gpr64()
               || reg_valid[4] != 0xFF
            {
               return None;
            }
            let (v, vm) = read_mem(regs[4], 8, &stack_buf, &stack_valid, &sret_buf, &sret_valid)?;
            regs[4] = regs[4].wrapping_add(8);
            write_reg(&mut regs, &mut reg_valid, insn.op0_register(), v, vm)?;
            ip = next_ip;
         },
         Mnemonic::Call => {
            if !matches!(insn.op0_kind(), OpKind::NearBranch64 | OpKind::NearBranch32)
               || call_depth >= MAX_CALL_DEPTH
               || reg_valid[4] != 0xFF
            {
               return None;
            }
            let target = usize::try_from(insn.near_branch64()).ok()?;
            regs[4] = regs[4].wrapping_sub(8);
            write_mem(
               regs[4],
               8,
               next_ip as u64,
               0xFF,
               &mut stack_buf,
               &mut stack_valid,
               &mut sret_buf,
               &mut sret_valid,
               &mut sret_written_end,
            )?;
            call_depth += 1;
            ip = target;
         },
         Mnemonic::Ret => {
            if reg_valid[4] != 0xFF {
               return None;
            }
            let (target, vm) =
               read_mem(regs[4], 8, &stack_buf, &stack_valid, &sret_buf, &sret_valid)?;
            if vm != 0xFF {
               return None;
            }
            let pop_extra = if insn.op_count() > 0 {
               insn.immediate(0)
            } else {
               0
            };
            regs[4] = regs[4].wrapping_add(8).wrapping_add(pop_extra);
            if target == PARSER_RET_SENTINEL {
               let ret_n = usize::from(isa.ret());
               let hi_ret_n = second_ret_reg(isa).map(usize::from);
               let mut sret_qwords = [None; 8];
               for (w, slot) in sret_qwords.iter_mut().enumerate() {
                  let base = w * 8;
                  if sret_valid[base..base + 8].iter().all(|&v| v) {
                     let mut bytes = [0u8; 8];
                     bytes.copy_from_slice(&sret_buf[base..base + 8]);
                     *slot = Some(u64::from_le_bytes(bytes));
                  }
               }
               return Some(KeySliceEval {
                  ret: (reg_valid[ret_n] == 0xFF).then_some(regs[ret_n]),
                  ret_byte: (reg_valid[ret_n] & 1 == 1).then_some(regs[ret_n].to_le_bytes()[0]),
                  ret2: hi_ret_n.and_then(|n| (reg_valid[n] == 0xFF).then_some(regs[n])),
                  sret_qwords,
                  sret_written_end,
               });
            }
            if call_depth == 0 {
               return None;
            }
            call_depth -= 1;
            ip = usize::try_from(target).ok()?;
         },
         Mnemonic::Jmp => {
            if !matches!(insn.op0_kind(), OpKind::NearBranch64 | OpKind::NearBranch32) {
               return None;
            }
            ip = usize::try_from(insn.near_branch64()).ok()?;
         },
         Mnemonic::Je
         | Mnemonic::Jne
         | Mnemonic::Jb
         | Mnemonic::Jae
         | Mnemonic::Jbe
         | Mnemonic::Ja
         | Mnemonic::Js
         | Mnemonic::Jns
         | Mnemonic::Jl
         | Mnemonic::Jge
         | Mnemonic::Jle
         | Mnemonic::Jg => {
            if !matches!(insn.op0_kind(), OpKind::NearBranch64 | OpKind::NearBranch32) {
               return None;
            }
            ip = if flags.check_cond(insn.mnemonic())? {
               usize::try_from(insn.near_branch64()).ok()?
            } else {
               next_ip
            };
         },
         Mnemonic::Sete
         | Mnemonic::Setne
         | Mnemonic::Setb
         | Mnemonic::Setae
         | Mnemonic::Setbe
         | Mnemonic::Seta
         | Mnemonic::Sets
         | Mnemonic::Setns
         | Mnemonic::Setl
         | Mnemonic::Setge
         | Mnemonic::Setle
         | Mnemonic::Setg => {
            let val = u64::from(flags.check_cond(insn.mnemonic())?);
            match insn.op0_kind() {
               OpKind::Register => {
                  write_reg(&mut regs, &mut reg_valid, insn.op0_register(), val, 0x01)?;
               },
               OpKind::Memory => {
                  let addr = eval_mem_addr(&insn, &regs, &reg_valid)?;
                  write_mem(
                     addr,
                     1,
                     val,
                     0x01,
                     &mut stack_buf,
                     &mut stack_valid,
                     &mut sret_buf,
                     &mut sret_valid,
                     &mut sret_written_end,
                  )?;
               },
               _ => return None,
            }
            ip = next_ip;
         },
         Mnemonic::Cmove
         | Mnemonic::Cmovne
         | Mnemonic::Cmovb
         | Mnemonic::Cmovae
         | Mnemonic::Cmovbe
         | Mnemonic::Cmova
         | Mnemonic::Cmovs
         | Mnemonic::Cmovns
         | Mnemonic::Cmovl
         | Mnemonic::Cmovge
         | Mnemonic::Cmovle
         | Mnemonic::Cmovg => {
            if insn.op0_kind() != OpKind::Register {
               return None;
            }
            let take = flags.check_cond(insn.mnemonic())?;
            if take {
               let (v, vm, _) = read_op_raw(
                  1,
                  &regs,
                  &reg_valid,
                  &stack_buf,
                  &stack_valid,
                  &sret_buf,
                  &sret_valid,
               )?;
               write_reg(&mut regs, &mut reg_valid, insn.op0_register(), v, vm)?;
            } else if insn.op0_register().is_gpr32() {
               let (v, vm, _) = read_reg(&regs, &reg_valid, insn.op0_register())?;
               write_reg(&mut regs, &mut reg_valid, insn.op0_register(), v, vm)?;
            }
            ip = next_ip;
         },
         Mnemonic::Lea => {
            if insn.op0_kind() != OpKind::Register {
               return None;
            }
            let addr = eval_mem_addr(&insn, &regs, &reg_valid)?;
            write_reg(&mut regs, &mut reg_valid, insn.op0_register(), addr, 0xFF)?;
            ip = next_ip;
         },
         Mnemonic::Mov => {
            let (v, vm, _) = read_op_raw(
               1,
               &regs,
               &reg_valid,
               &stack_buf,
               &stack_valid,
               &sret_buf,
               &sret_valid,
            )?;
            match insn.op0_kind() {
               OpKind::Register => {
                  write_reg(&mut regs, &mut reg_valid, insn.op0_register(), v, vm)?;
               },
               OpKind::Memory => {
                  let size = insn.memory_size().size();
                  let addr = eval_mem_addr(&insn, &regs, &reg_valid)?;
                  write_mem(
                     addr,
                     size,
                     v,
                     vm,
                     &mut stack_buf,
                     &mut stack_valid,
                     &mut sret_buf,
                     &mut sret_valid,
                     &mut sret_written_end,
                  )?;
               },
               _ => return None,
            }
            ip = next_ip;
         },
         Mnemonic::Movzx => {
            if insn.op0_kind() != OpKind::Register {
               return None;
            }
            let (v, vm, src_bits) = read_op_raw(
               1,
               &regs,
               &reg_valid,
               &stack_buf,
               &stack_valid,
               &sret_buf,
               &sret_valid,
            )?;
            if vm != valid_mask_for_bits(src_bits) {
               return None;
            }
            let extended = v & width_mask(src_bits);
            write_reg(&mut regs, &mut reg_valid, insn.op0_register(), extended, 0xFF)?;
            ip = next_ip;
         },
         Mnemonic::Movsx | Mnemonic::Movsxd => {
            if insn.op0_kind() != OpKind::Register {
               return None;
            }
            let (v, vm, src_bits) = read_op_raw(
               1,
               &regs,
               &reg_valid,
               &stack_buf,
               &stack_valid,
               &sret_buf,
               &sret_valid,
            )?;
            if vm != valid_mask_for_bits(src_bits) {
               return None;
            }
            let raw_bytes = v.to_le_bytes();
            let sign_ext = match src_bits {
               8 => i64::from(raw_bytes[0].cast_signed()).cast_unsigned(),
               16 => i64::from(i16::from_le_bytes([raw_bytes[0], raw_bytes[1]])).cast_unsigned(),
               32 => i64::from(i32::from_le_bytes([
                  raw_bytes[0],
                  raw_bytes[1],
                  raw_bytes[2],
                  raw_bytes[3],
               ]))
               .cast_unsigned(),
               _ => v,
            };
            write_reg(&mut regs, &mut reg_valid, insn.op0_register(), sign_ext, 0xFF)?;
            ip = next_ip;
         },
         Mnemonic::Xor | Mnemonic::Sub | Mnemonic::Add | Mnemonic::And | Mnemonic::Or => {
            let same_reg_zero = matches!(insn.mnemonic(), Mnemonic::Xor | Mnemonic::Sub)
               && insn.op0_kind() == OpKind::Register
               && insn.op1_kind() == OpKind::Register
               && insn.op0_register() == insn.op1_register();
            if same_reg_zero {
               let r = insn.op0_register();
               let bits = if r.is_gpr64() {
                  64
               } else if r.is_gpr32() {
                  32
               } else if r.is_gpr16() {
                  16
               } else if r.is_gpr8() {
                  8
               } else {
                  return None;
               };
               write_reg(&mut regs, &mut reg_valid, r, 0, valid_mask_for_bits(bits))?;
               update_logic_flags(0, bits, &mut flags);
               ip = next_ip;
               continue;
            }
            let (b, b_vm, b_bits) = read_op_raw(
               1,
               &regs,
               &reg_valid,
               &stack_buf,
               &stack_valid,
               &sret_buf,
               &sret_valid,
            )?;
            if b_vm != valid_mask_for_bits(b_bits) {
               return None;
            }
            let (dst_bits, dst_addr) = match insn.op0_kind() {
               OpKind::Register => {
                  let (_, _, bits) = read_reg(&regs, &reg_valid, insn.op0_register())?;
                  (bits, None)
               },
               OpKind::Memory => {
                  let size = insn.memory_size().size();
                  let addr = eval_mem_addr(&insn, &regs, &reg_valid)?;
                  (u8::try_from(size * 8).ok()?, Some(addr))
               },
               _ => return None,
            };
            let need_vm = valid_mask_for_bits(dst_bits);
            let computed = if insn.mnemonic() == Mnemonic::And && (b & width_mask(dst_bits)) == 0 {
               update_logic_flags(0, dst_bits, &mut flags);
               0
            } else {
               let (a, a_vm) = match dst_addr {
                  None => {
                     let (v, vm, _) = read_reg(&regs, &reg_valid, insn.op0_register())?;
                     (v, vm)
                  },
                  Some(addr) => read_mem(
                     addr,
                     usize::from(dst_bits / 8),
                     &stack_buf,
                     &stack_valid,
                     &sret_buf,
                     &sret_valid,
                  )?,
               };
               if a_vm != need_vm {
                  return None;
               }
               match insn.mnemonic() {
                  Mnemonic::Add => update_add_flags(a, b, dst_bits, &mut flags),
                  Mnemonic::Sub => update_sub_flags(a, b, dst_bits, &mut flags),
                  Mnemonic::And => {
                     let r = (a & b) & width_mask(dst_bits);
                     update_logic_flags(r, dst_bits, &mut flags);
                     r
                  },
                  Mnemonic::Or => {
                     let r = (a | b) & width_mask(dst_bits);
                     update_logic_flags(r, dst_bits, &mut flags);
                     r
                  },
                  Mnemonic::Xor => {
                     let r = (a ^ b) & width_mask(dst_bits);
                     update_logic_flags(r, dst_bits, &mut flags);
                     r
                  },
                  _ => return None,
               }
            };
            match dst_addr {
               None => write_reg(&mut regs, &mut reg_valid, insn.op0_register(), computed, need_vm)?,
               Some(addr) => write_mem(
                  addr,
                  usize::from(dst_bits / 8),
                  computed,
                  need_vm,
                  &mut stack_buf,
                  &mut stack_valid,
                  &mut sret_buf,
                  &mut sret_valid,
                  &mut sret_written_end,
               )?,
            }
            ip = next_ip;
         },
         Mnemonic::Inc | Mnemonic::Dec | Mnemonic::Neg | Mnemonic::Not => {
            let (a, a_vm, dst_bits) = read_op_raw(
               0,
               &regs,
               &reg_valid,
               &stack_buf,
               &stack_valid,
               &sret_buf,
               &sret_valid,
            )?;
            let need_vm = valid_mask_for_bits(dst_bits);
            if a_vm != need_vm {
               return None;
            }
            let computed = match insn.mnemonic() {
               Mnemonic::Inc => {
                  let prev_cf = flags.cf();
                  let r = update_add_flags(a, 1, dst_bits, &mut flags);
                  flags.set_cf(prev_cf);
                  r
               },
               Mnemonic::Dec => {
                  let prev_cf = flags.cf();
                  let r = update_sub_flags(a, 1, dst_bits, &mut flags);
                  flags.set_cf(prev_cf);
                  r
               },
               Mnemonic::Neg => update_sub_flags(0, a, dst_bits, &mut flags),
               Mnemonic::Not => (!a) & width_mask(dst_bits),
               _ => return None,
            };
            match insn.op0_kind() {
               OpKind::Register => {
                  write_reg(&mut regs, &mut reg_valid, insn.op0_register(), computed, need_vm)?;
               },
               OpKind::Memory => {
                  let addr = eval_mem_addr(&insn, &regs, &reg_valid)?;
                  write_mem(
                     addr,
                     usize::from(dst_bits / 8),
                     computed,
                     need_vm,
                     &mut stack_buf,
                     &mut stack_valid,
                     &mut sret_buf,
                     &mut sret_valid,
                     &mut sret_written_end,
                  )?;
               },
               _ => return None,
            }
            ip = next_ip;
         },
         Mnemonic::Shl | Mnemonic::Shr | Mnemonic::Sar => {
            let (a, a_vm, dst_bits) = read_op_raw(
               0,
               &regs,
               &reg_valid,
               &stack_buf,
               &stack_valid,
               &sret_buf,
               &sret_valid,
            )?;
            let need_vm = valid_mask_for_bits(dst_bits);
            if a_vm != need_vm {
               return None;
            }
            let (cnt_val, cnt_vm, cnt_bits) = read_op_raw(
               1,
               &regs,
               &reg_valid,
               &stack_buf,
               &stack_valid,
               &sret_buf,
               &sret_valid,
            )?;
            if cnt_vm != valid_mask_for_bits(cnt_bits) {
               return None;
            }
            let count = u32::try_from(cnt_val & if dst_bits == 64 { 63 } else { 31 }).ok()?;
            let mask = width_mask(dst_bits);
            let ua = a & mask;
            let computed = if count == 0 {
               ua
            } else {
               let (r, cf) = match insn.mnemonic() {
                  Mnemonic::Shl => {
                     let r = ua.wrapping_shl(count) & mask;
                     let cf = ((ua.wrapping_shl(count - 1)) & (1u64 << (dst_bits - 1))) != 0;
                     (r, cf)
                  },
                  Mnemonic::Shr => {
                     let r = ua.wrapping_shr(count) & mask;
                     let cf = ((ua.wrapping_shr(count - 1)) & 1) != 0;
                     (r, cf)
                  },
                  Mnemonic::Sar => {
                     let ua_bytes = ua.to_le_bytes();
                     let sign_ext = match dst_bits {
                        8 => i64::from(ua_bytes[0].cast_signed()),
                        16 => i64::from(i16::from_le_bytes([ua_bytes[0], ua_bytes[1]])),
                        32 => i64::from(i32::from_le_bytes([
                           ua_bytes[0],
                           ua_bytes[1],
                           ua_bytes[2],
                           ua_bytes[3],
                        ])),
                        _ => ua.cast_signed(),
                     };
                     let r = sign_ext.wrapping_shr(count).cast_unsigned() & mask;
                     let cf = (sign_ext.wrapping_shr(count - 1) & 1) != 0;
                     (r, cf)
                  },
                  _ => return None,
               };
               let sf = (r & (1u64 << (dst_bits - 1))) != 0;
               let of = if count == 1 {
                  match insn.mnemonic() {
                     Mnemonic::Shl => sf != cf,
                     Mnemonic::Shr => (ua & (1u64 << (dst_bits - 1))) != 0,
                     _ => false,
                  }
               } else {
                  false
               };
               let mut f = 0u8;
               if r == 0 {
                  f |= X86EvalFlags::ZF;
               }
               if cf {
                  f |= X86EvalFlags::CF;
               }
               if sf {
                  f |= X86EvalFlags::SF;
               }
               if of {
                  f |= X86EvalFlags::OF;
               }
               flags.set_mask(f);
               r
            };
            match insn.op0_kind() {
               OpKind::Register => {
                  write_reg(&mut regs, &mut reg_valid, insn.op0_register(), computed, need_vm)?;
               },
               OpKind::Memory => {
                  let addr = eval_mem_addr(&insn, &regs, &reg_valid)?;
                  write_mem(
                     addr,
                     usize::from(dst_bits / 8),
                     computed,
                     need_vm,
                     &mut stack_buf,
                     &mut stack_valid,
                     &mut sret_buf,
                     &mut sret_valid,
                     &mut sret_written_end,
                  )?;
               },
               _ => return None,
            }
            ip = next_ip;
         },
         Mnemonic::Cmp | Mnemonic::Test => {
            let (a, a_vm, a_bits) = read_op_raw(
               0,
               &regs,
               &reg_valid,
               &stack_buf,
               &stack_valid,
               &sret_buf,
               &sret_valid,
            )?;
            let (b, b_vm, b_bits) = read_op_raw(
               1,
               &regs,
               &reg_valid,
               &stack_buf,
               &stack_valid,
               &sret_buf,
               &sret_valid,
            )?;
            if a_vm != valid_mask_for_bits(a_bits) || b_vm != valid_mask_for_bits(b_bits) {
               return None;
            }
            if insn.mnemonic() == Mnemonic::Cmp {
               let _ = update_sub_flags(a, b, a_bits, &mut flags);
            } else {
               update_logic_flags(a & b, a_bits, &mut flags);
            }
            ip = next_ip;
         },
         _ => return None,
      }
   }
   None
}

/// Decodes an `AArch64` bitmask immediate (`N:immr:imms`) used by `AND`/`ORR`/`EOR`/`ANDS`.
const fn decode_arm64_bitmask_imm(n: u32, rot: u32, ones: u32, sf: bool) -> Option<u64> {
   let len = if n == 1 {
      if !sf {
         return None;
      }
      6u32
   } else {
      let inv = (!ones) & 0x3F;
      if inv == 0 {
         return None;
      }
      inv.ilog2()
   };
   if len < 1 {
      return None;
   }
   let levels = (1u32 << len) - 1;
   let s = ones & levels;
   let r = rot & levels;
   if s == levels {
      return None;
   }
   let esize = 1u32 << len;
   let welem = if s + 1 == 64 {
      u64::MAX
   } else {
      (1u64 << (s + 1)) - 1
   };
   let rotated = if r == 0 {
      welem
   } else if esize == 64 {
      welem.rotate_right(r)
   } else {
      let emask = (1u64 << esize) - 1;
      ((welem >> r) | (welem << (esize - r))) & emask
   };
   let mut out = 0u64;
   let mut shift = 0u32;
   while shift < 64 {
      out |= rotated << shift;
      shift += esize;
   }
   Some(if sf { out } else { out & 0xFFFF_FFFF })
}

/// Bounded, read-only concrete evaluator for pure `AArch64` integer slice helpers
/// operating solely on [`PARSER_KEY_BYTES`], an optional local `sret` buffer,
/// its own stack frame, and read-only image data.
#[expect(
   clippy::too_many_lines,
   reason = "bounded pure-integer AArch64 interpreter for parser slice helpers"
)]
fn eval_arm64_key_slice_helper(
   ix: &Index<'_>,
   callee: usize,
   arg_vals: &[Option<u64>; 4],
   has_sret: bool,
) -> Option<KeySliceEval> {
   const MAX_STEPS: usize = 2048;
   const MAX_CALL_DEPTH: usize = 16;
   const STACK_SIZE: usize = 4096;
   const SRET_SIZE: usize = 64;

   let mut regs = [0u64; 32];
   let mut reg_valid = [false; 32];
   let mut stack_buf = [0u8; STACK_SIZE];
   let mut stack_valid = [false; STACK_SIZE];
   let mut sret_buf = [0u8; SRET_SIZE];
   let mut sret_valid = [false; SRET_SIZE];
   let mut sret_written_end = 0usize;
   let (mut fn_n, mut fn_z, mut fn_c, mut fn_v, mut fn_valid) = (false, false, false, false, false);

   regs[31] = PARSER_STACK_BASE + (STACK_SIZE as u64) - 16;
   reg_valid[31] = true;
   regs[30] = PARSER_RET_SENTINEL;
   reg_valid[30] = true;
   for (idx, val) in arg_vals.iter().enumerate() {
      if let Some(v) = val {
         regs[idx] = *v;
         reg_valid[idx] = true;
      }
   }
   if has_sret {
      regs[8] = PARSER_SRET_BASE;
      reg_valid[8] = true;
   }

   let read_zr = |regs: &[u64; 32], reg_valid: &[bool; 32], r: usize| -> Option<u64> {
      if r == 31 {
         Some(0)
      } else if reg_valid[r] {
         Some(regs[r])
      } else {
         None
      }
   };
   let read_sp = |regs: &[u64; 32], reg_valid: &[bool; 32], r: usize| -> Option<u64> {
      if reg_valid[r] { Some(regs[r]) } else { None }
   };
   let write_zr = |regs: &mut [u64; 32], reg_valid: &mut [bool; 32], r: usize, v: u64, sf: bool| {
      if r < 31 {
         regs[r] = if sf { v } else { v & 0xFFFF_FFFF };
         reg_valid[r] = true;
      }
   };
   let check_cond = |cond: u32, n: bool, z: bool, c: bool, v: bool, valid: bool| -> Option<bool> {
      if !valid {
         return None;
      }
      let base = match cond >> 1 {
         0 => z,
         1 => c,
         2 => n,
         3 => v,
         4 => c && !z,
         5 => n == v,
         6 => !z && (n == v),
         7 => true,
         _ => return None,
      };
      Some(if cond & 1 == 1 && (cond >> 1) != 7 { !base } else { base })
   };
   let read_mem = |addr: u64,
                   size: usize,
                   stack_buf: &[u8; STACK_SIZE],
                   stack_valid: &[bool; STACK_SIZE],
                   sret_buf: &[u8; SRET_SIZE],
                   sret_valid: &[bool; SRET_SIZE]|
    -> Option<(u64, bool)> {
      if !matches!(size, 1 | 2 | 4 | 8) {
         return None;
      }
      let mut bytes = [0u8; 8];
      let valid;
      if addr >= PARSER_KEY_BASE
         && let Some(off) = addr.checked_sub(PARSER_KEY_BASE).and_then(|d| usize::try_from(d).ok())
         && off.checked_add(size).is_some_and(|e| e <= PARSER_KEY_BYTES.len())
      {
         bytes[..size].copy_from_slice(&PARSER_KEY_BYTES[off..off + size]);
         valid = true;
      } else if addr >= PARSER_SRET_BASE
         && let Some(off) = addr.checked_sub(PARSER_SRET_BASE).and_then(|d| usize::try_from(d).ok())
         && off.checked_add(size).is_some_and(|e| e <= SRET_SIZE)
      {
         bytes[..size].copy_from_slice(&sret_buf[off..off + size]);
         valid = sret_valid[off..off + size].iter().all(|&v| v);
      } else if addr >= PARSER_STACK_BASE
         && let Some(off) = addr.checked_sub(PARSER_STACK_BASE).and_then(|d| usize::try_from(d).ok())
         && off.checked_add(size).is_some_and(|e| e <= STACK_SIZE)
      {
         bytes[..size].copy_from_slice(&stack_buf[off..off + size]);
         valid = stack_valid[off..off + size].iter().all(|&v| v);
      } else if let Ok(uaddr) = usize::try_from(addr)
         && let Some(slice) = ix.image.read(uaddr, size)
      {
         bytes[..size].copy_from_slice(slice);
         valid = true;
      } else {
         return None;
      }
      Some((u64::from_le_bytes(bytes), valid))
   };
   let write_mem = |addr: u64,
                    size: usize,
                    val: u64,
                    valid: bool,
                    stack_buf: &mut [u8; STACK_SIZE],
                    stack_valid: &mut [bool; STACK_SIZE],
                    sret_buf: &mut [u8; SRET_SIZE],
                    sret_valid: &mut [bool; SRET_SIZE],
                    sret_written_end: &mut usize|
    -> Option<()> {
      if !matches!(size, 1 | 2 | 4 | 8) {
         return None;
      }
      let bytes = val.to_le_bytes();
      if addr >= PARSER_SRET_BASE
         && let Some(off) = addr.checked_sub(PARSER_SRET_BASE).and_then(|d| usize::try_from(d).ok())
         && off.checked_add(size).is_some_and(|e| e <= SRET_SIZE)
      {
         sret_buf[off..off + size].copy_from_slice(&bytes[..size]);
         sret_valid[off..off + size].fill(valid);
         *sret_written_end = (*sret_written_end).max(off + size);
         Some(())
      } else if addr >= PARSER_STACK_BASE
         && let Some(off) = addr.checked_sub(PARSER_STACK_BASE).and_then(|d| usize::try_from(d).ok())
         && off.checked_add(size).is_some_and(|e| e <= STACK_SIZE)
      {
         stack_buf[off..off + size].copy_from_slice(&bytes[..size]);
         stack_valid[off..off + size].fill(valid);
         Some(())
      } else {
         None
      }
   };

   let mut pc = callee;
   let mut call_depth = 0usize;
   for _ in 0..MAX_STEPS {
      let raw = ix.image.read(pc, 4)?;
      let word = u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]);
      let next_pc = pc.checked_add(4)?;
      if word == 0xD503_201F {
         pc = next_pc;
      } else if word & 0xFFFF_FC1F == 0xD65F_0000 {
         let rn = ((word >> 5) & 0x1F) as usize;
         let target = read_zr(&regs, &reg_valid, rn)?;
         if target == PARSER_RET_SENTINEL {
            let mut sret_qwords = [None; 8];
            for (w, slot) in sret_qwords.iter_mut().enumerate() {
               let base = w * 8;
               if sret_valid[base..base + 8].iter().all(|&v| v) {
                  let mut bytes = [0u8; 8];
                  bytes.copy_from_slice(&sret_buf[base..base + 8]);
                  *slot = Some(u64::from_le_bytes(bytes));
               }
            }
            return Some(KeySliceEval {
               ret: reg_valid[0].then_some(regs[0]),
               ret_byte: reg_valid[0].then_some((regs[0] & 0xFF) as u8),
               ret2: reg_valid[1].then_some(regs[1]),
               sret_qwords,
               sret_written_end,
            });
         }
         if call_depth == 0 {
            return None;
         }
         call_depth -= 1;
         pc = usize::try_from(target).ok()?;
      } else if word & 0x7C00_0000 == 0x1400_0000 {
         let is_bl = word >> 31 != 0;
         let imm26 = (((word & 0x03FF_FFFF) << 6).cast_signed() >> 4) as isize;
         let target = pc.checked_add_signed(imm26)?;
         if is_bl {
            if call_depth >= MAX_CALL_DEPTH {
               return None;
            }
            regs[30] = next_pc as u64;
            reg_valid[30] = true;
            call_depth += 1;
         }
         pc = target;
      } else if word & 0xFF00_0010 == 0x5400_0000 {
         let cond = word & 0xF;
         let imm19 = ((((word >> 5) & 0x7FFFF) << 13).cast_signed() >> 11) as isize;
         pc = if check_cond(cond, fn_n, fn_z, fn_c, fn_v, fn_valid)? {
            pc.checked_add_signed(imm19)?
         } else {
            next_pc
         };
      } else if word & 0x7E00_0000 == 0x3400_0000 {
         let sf = word >> 31 != 0;
         let nonzero = (word >> 24) & 1 != 0;
         let rt = (word & 0x1F) as usize;
         let imm19 = ((((word >> 5) & 0x7FFFF) << 13).cast_signed() >> 11) as isize;
         let v = read_zr(&regs, &reg_valid, rt)? & if sf { u64::MAX } else { 0xFFFF_FFFF };
         let take = if nonzero { v != 0 } else { v == 0 };
         pc = if take { pc.checked_add_signed(imm19)? } else { next_pc };
      } else if word & 0x7E00_0000 == 0x3600_0000 {
         let bit = ((word >> 31) << 5) | ((word >> 19) & 0x1F);
         let nonzero = (word >> 24) & 1 != 0;
         let rt = (word & 0x1F) as usize;
         let imm14 = ((((word >> 5) & 0x3FFF) << 18).cast_signed() >> 16) as isize;
         let v = read_zr(&regs, &reg_valid, rt)?;
         let set = (v >> bit) & 1 != 0;
         pc = if set == nonzero { pc.checked_add_signed(imm14)? } else { next_pc };
      } else if word & 0x1F00_0000 == 0x1000_0000 {
         let is_adrp = word >> 31 != 0;
         let rd = (word & 0x1F) as usize;
         let immlo = (word >> 29) & 3;
         let immhi = (word >> 5) & 0x7FFFF;
         let imm21 = (((immhi << 2) | immlo) << 11).cast_signed() >> 11;
         let val = if is_adrp {
            ((pc as u64) & !0xFFF).wrapping_add((i64::from(imm21) << 12).cast_unsigned())
         } else {
            (pc as u64).wrapping_add(i64::from(imm21).cast_unsigned())
         };
         write_zr(&mut regs, &mut reg_valid, rd, val, true);
         pc = next_pc;
      } else if word & 0x1F80_0000 == 0x1100_0000 {
         let sf = word >> 31 != 0;
         let sub = (word >> 30) & 1 != 0;
         let set_flags = (word >> 29) & 1 != 0;
         let shift = (word >> 22) & 3;
         if shift > 1 {
            return None;
         }
         let imm = u64::from((word >> 10) & 0xFFF) << (shift * 12);
         let rn = ((word >> 5) & 0x1F) as usize;
         let rd = (word & 0x1F) as usize;
         let mask = if sf { u64::MAX } else { 0xFFFF_FFFF };
         let sign = if sf { 1u64 << 63 } else { 1u64 << 31 };
         let a = read_sp(&regs, &reg_valid, rn)? & mask;
         let b = imm & mask;
         let computed = if sub { a.wrapping_sub(b) } else { a.wrapping_add(b) } & mask;
         if set_flags {
            fn_z = computed == 0;
            fn_n = (computed & sign) != 0;
            fn_c = if sub { a >= b } else { computed < a };
            fn_v = if sub {
               ((a ^ b) & (a ^ computed) & sign) != 0
            } else {
               (!(a ^ b) & (a ^ computed) & sign) != 0
            };
            fn_valid = true;
            write_zr(&mut regs, &mut reg_valid, rd, computed, sf);
         } else if rd == 31 {
            regs[31] = if sf { computed } else { computed & 0xFFFF_FFFF };
            reg_valid[31] = true;
         } else {
            write_zr(&mut regs, &mut reg_valid, rd, computed, sf);
         }
         pc = next_pc;
      } else if word & 0x1F20_0000 == 0x0B00_0000 {
         let sf = word >> 31 != 0;
         let sub = (word >> 30) & 1 != 0;
         let set_flags = (word >> 29) & 1 != 0;
         let shift_ty = (word >> 22) & 3;
         let shift_amt = (word >> 10) & 0x3F;
         if shift_ty == 3 || (!sf && shift_amt >= 32) {
            return None;
         }
         let rm = ((word >> 16) & 0x1F) as usize;
         let rn = ((word >> 5) & 0x1F) as usize;
         let rd = (word & 0x1F) as usize;
         let mask = if sf { u64::MAX } else { 0xFFFF_FFFF };
         let sign = if sf { 1u64 << 63 } else { 1u64 << 31 };
         let a = read_zr(&regs, &reg_valid, rn)? & mask;
         let raw_b = read_zr(&regs, &reg_valid, rm)? & mask;
         let b = match shift_ty {
            0 => raw_b.wrapping_shl(shift_amt) & mask,
            1 => raw_b.wrapping_shr(shift_amt) & mask,
            2 => {
               if sf {
                  raw_b.cast_signed().wrapping_shr(shift_amt).cast_unsigned()
               } else {
                  let b32 = u32::try_from(raw_b).ok()?;
                  u64::from(b32.cast_signed().wrapping_shr(shift_amt).cast_unsigned())
               }
            },
            _ => return None,
         };
         let computed = if sub { a.wrapping_sub(b) } else { a.wrapping_add(b) } & mask;
         if set_flags {
            fn_z = computed == 0;
            fn_n = (computed & sign) != 0;
            fn_c = if sub { a >= b } else { computed < a };
            fn_v = if sub {
               ((a ^ b) & (a ^ computed) & sign) != 0
            } else {
               (!(a ^ b) & (a ^ computed) & sign) != 0
            };
            fn_valid = true;
         }
         write_zr(&mut regs, &mut reg_valid, rd, computed, sf);
         pc = next_pc;
      } else if word & 0x1F80_0000 == 0x1200_0000 {
         let sf = word >> 31 != 0;
         let opc = (word >> 29) & 3;
         let n = (word >> 22) & 1;
         let rot = (word >> 16) & 0x3F;
         let ones = (word >> 10) & 0x3F;
         let rn = ((word >> 5) & 0x1F) as usize;
         let rd = (word & 0x1F) as usize;
         let imm = decode_arm64_bitmask_imm(n, rot, ones, sf)?;
         let mask = if sf { u64::MAX } else { 0xFFFF_FFFF };
         let sign = if sf { 1u64 << 63 } else { 1u64 << 31 };
         let a = read_zr(&regs, &reg_valid, rn)? & mask;
         let computed = match opc {
            0 | 3 => a & imm,
            1 => a | imm,
            2 => a ^ imm,
            _ => return None,
         } & mask;
         if opc == 3 {
            fn_z = computed == 0;
            fn_n = (computed & sign) != 0;
            fn_c = false;
            fn_v = false;
            fn_valid = true;
            write_zr(&mut regs, &mut reg_valid, rd, computed, sf);
         } else if rd == 31 {
            regs[31] = if sf { computed } else { computed & 0xFFFF_FFFF };
            reg_valid[31] = true;
         } else {
            write_zr(&mut regs, &mut reg_valid, rd, computed, sf);
         }
         pc = next_pc;
      } else if word & 0x1F00_0000 == 0x0A00_0000 {
         let sf = word >> 31 != 0;
         let opc = (word >> 29) & 3;
         let shift_ty = (word >> 22) & 3;
         let invert = (word >> 21) & 1 != 0;
         let shift_amt = (word >> 10) & 0x3F;
         if !sf && shift_amt >= 32 {
            return None;
         }
         let rm = ((word >> 16) & 0x1F) as usize;
         let rn = ((word >> 5) & 0x1F) as usize;
         let rd = (word & 0x1F) as usize;
         let mask = if sf { u64::MAX } else { 0xFFFF_FFFF };
         let sign = if sf { 1u64 << 63 } else { 1u64 << 31 };
         let a = read_zr(&regs, &reg_valid, rn)? & mask;
         let raw_b = read_zr(&regs, &reg_valid, rm)? & mask;
         let mut b = match shift_ty {
            0 => raw_b.wrapping_shl(shift_amt) & mask,
            1 => raw_b.wrapping_shr(shift_amt) & mask,
            2 => {
               if sf {
                  raw_b.cast_signed().wrapping_shr(shift_amt).cast_unsigned()
               } else {
                  let b32 = u32::try_from(raw_b).ok()?;
                  u64::from(b32.cast_signed().wrapping_shr(shift_amt).cast_unsigned())
               }
            },
            3 => {
               if sf {
                  raw_b.rotate_right(shift_amt)
               } else {
                  let b32 = u32::try_from(raw_b).ok()?;
                  u64::from(b32.rotate_right(shift_amt))
               }
            },
            _ => return None,
         };
         if invert {
            b = (!b) & mask;
         }
         let computed = match opc {
            0 | 3 => a & b,
            1 => a | b,
            2 => a ^ b,
            _ => return None,
         } & mask;
         if opc == 3 {
            fn_z = computed == 0;
            fn_n = (computed & sign) != 0;
            fn_c = false;
            fn_v = false;
            fn_valid = true;
         }
         write_zr(&mut regs, &mut reg_valid, rd, computed, sf);
         pc = next_pc;
      } else if word & 0x1F80_0000 == 0x1280_0000 {
         let sf = word >> 31 != 0;
         let opc = (word >> 29) & 3;
         let hw = (word >> 21) & 3;
         if !sf && hw >= 2 {
            return None;
         }
         let imm16 = u64::from((word >> 5) & 0xFFFF);
         let rd = (word & 0x1F) as usize;
         let shift = hw * 16;
         let val = match opc {
            0 => !(imm16 << shift),
            2 => imm16 << shift,
            3 => {
               let cur = read_zr(&regs, &reg_valid, rd)?;
               (cur & !(0xFFFFu64 << shift)) | (imm16 << shift)
            },
            _ => return None,
         };
         write_zr(&mut regs, &mut reg_valid, rd, val, sf);
         pc = next_pc;
      } else if word & 0x1F80_0000 == 0x1300_0000 {
         let sf = word >> 31 != 0;
         let opc = (word >> 29) & 3;
         let n = (word >> 22) & 1 != 0;
         if n != sf || !matches!(opc, 0 | 2) {
            return None;
         }
         let rot = (word >> 16) & 0x3F;
         let ones = (word >> 10) & 0x3F;
         let rn = ((word >> 5) & 0x1F) as usize;
         let rd = (word & 0x1F) as usize;
         let width = if sf { 64u32 } else { 32u32 };
         if rot >= width || ones >= width {
            return None;
         }
         let mask = if sf { u64::MAX } else { 0xFFFF_FFFF };
         let src = read_zr(&regs, &reg_valid, rn)? & mask;
         let computed = if ones >= rot {
            let len = ones - rot + 1;
            let field = (src >> rot) & if len == 64 { u64::MAX } else { (1u64 << len) - 1 };
            if opc == 0 && len < 64 && (field & (1u64 << (len - 1))) != 0 {
               (field | (!0u64 << len)) & mask
            } else {
               field
            }
         } else {
            let shift = width - rot;
            let len = ones + 1;
            let field = src & ((1u64 << len) - 1);
            let shifted = (field << shift) & mask;
            if opc == 0 && (field & (1u64 << (len - 1))) != 0 {
               let top = shift + len;
               if top < 64 {
                  (shifted | (!0u64 << top)) & mask
               } else {
                  shifted
               }
            } else {
               shifted
            }
         };
         write_zr(&mut regs, &mut reg_valid, rd, computed, sf);
         pc = next_pc;
      } else if word & 0x1FE0_0800 == 0x1A80_0000 {
         let sf = word >> 31 != 0;
         let op = (word >> 30) & 1;
         let o2 = (word >> 10) & 1;
         let cond = (word >> 12) & 0xF;
         let rm = ((word >> 16) & 0x1F) as usize;
         let rn = ((word >> 5) & 0x1F) as usize;
         let rd = (word & 0x1F) as usize;
         let mask = if sf { u64::MAX } else { 0xFFFF_FFFF };
         let computed = if check_cond(cond, fn_n, fn_z, fn_c, fn_v, fn_valid)? {
            read_zr(&regs, &reg_valid, rn)? & mask
         } else {
            let b = read_zr(&regs, &reg_valid, rm)? & mask;
            match (op, o2) {
               (0, 0) => b,
               (0, 1) => b.wrapping_add(1) & mask,
               (1, 0) => (!b) & mask,
               (1, 1) => b.wrapping_neg() & mask,
               _ => return None,
            }
         };
         write_zr(&mut regs, &mut reg_valid, rd, computed, sf);
         pc = next_pc;
      } else if word & 0x3B00_0000 == 0x3900_0000 && word & (1 << 26) == 0 {
         let scale = word >> 30;
         let opc = (word >> 22) & 3;
         let size = 1usize << scale;
         let imm = u64::from((word >> 10) & 0xFFF) * (size as u64);
         let rn = ((word >> 5) & 0x1F) as usize;
         let rt = (word & 0x1F) as usize;
         let addr = read_sp(&regs, &reg_valid, rn)?.wrapping_add(imm);
         if opc == 0 {
            let (v, valid) = if rt == 31 { (0, true) } else { (regs[rt], reg_valid[rt]) };
            write_mem(
               addr,
               size,
               v,
               valid,
               &mut stack_buf,
               &mut stack_valid,
               &mut sret_buf,
               &mut sret_valid,
               &mut sret_written_end,
            )?;
         } else {
            let (v, valid) = read_mem(addr, size, &stack_buf, &stack_valid, &sret_buf, &sret_valid)?;
            let val = if opc == 1 {
               v
            } else {
               let raw_bytes = v.to_le_bytes();
               let signed = match size {
                  1 => i64::from(raw_bytes[0].cast_signed()).cast_unsigned(),
                  2 => i64::from(i16::from_le_bytes([raw_bytes[0], raw_bytes[1]])).cast_unsigned(),
                  4 => i64::from(i32::from_le_bytes([
                     raw_bytes[0],
                     raw_bytes[1],
                     raw_bytes[2],
                     raw_bytes[3],
                  ]))
                  .cast_unsigned(),
                  _ => return None,
               };
               if opc == 3 { signed & 0xFFFF_FFFF } else { signed }
            };
            if rt < 31 {
               regs[rt] = val;
               reg_valid[rt] = valid;
            }
         }
         pc = next_pc;
      } else if word & 0x3A00_0000 == 0x2800_0000 && word & (1 << 26) == 0 {
         let opc = (word >> 30) & 3;
         let is_load = (word >> 22) & 1 != 0;
         let mode = (word >> 23) & 3;
         if !matches!(opc, 0 | 2) || !matches!(mode, 1..=3) {
            return None;
         }
         let (size, size_i64) = if opc == 2 { (8usize, 8i64) } else { (4usize, 4i64) };
         let imm7 = i64::from((((word >> 15) & 0x7F) << 25).cast_signed() >> 25) * size_i64;
         let rt2 = ((word >> 10) & 0x1F) as usize;
         let rn = ((word >> 5) & 0x1F) as usize;
         let rt = (word & 0x1F) as usize;
         let base = read_sp(&regs, &reg_valid, rn)?;
         let addr = if mode == 1 { base } else { base.wrapping_add(imm7.cast_unsigned()) };
         if is_load {
            let (v1, ok1) = read_mem(addr, size, &stack_buf, &stack_valid, &sret_buf, &sret_valid)?;
            let (v2, ok2) = read_mem(
               addr.wrapping_add(size as u64),
               size,
               &stack_buf,
               &stack_valid,
               &sret_buf,
               &sret_valid,
            )?;
            if rt < 31 {
               regs[rt] = v1;
               reg_valid[rt] = ok1;
            }
            if rt2 < 31 {
               regs[rt2] = v2;
               reg_valid[rt2] = ok2;
            }
         } else {
            let (v1, ok1) = if rt == 31 { (0, true) } else { (regs[rt], reg_valid[rt]) };
            let (v2, ok2) = if rt2 == 31 { (0, true) } else { (regs[rt2], reg_valid[rt2]) };
            write_mem(
               addr,
               size,
               v1,
               ok1,
               &mut stack_buf,
               &mut stack_valid,
               &mut sret_buf,
               &mut sret_valid,
               &mut sret_written_end,
            )?;
            write_mem(
               addr.wrapping_add(size as u64),
               size,
               v2,
               ok2,
               &mut stack_buf,
               &mut stack_valid,
               &mut sret_buf,
               &mut sret_valid,
               &mut sret_written_end,
            )?;
         }
         if mode == 1 || mode == 3 {
            regs[rn] = base.wrapping_add(imm7.cast_unsigned());
            reg_valid[rn] = true;
         }
         pc = next_pc;
      } else {
         return None;
      }
   }
   None
}

fn eval_key_slice_helper(
   ix: &Index<'_>,
   callee: usize,
   arg_vals: &[Option<u64>; 4],
   has_sret: bool,
) -> Option<KeySliceEval> {
   match ix.isa {
      Isa::X86_64 { .. } => eval_x86_key_slice_helper(ix, callee, arg_vals, has_sret),
      Isa::Aarch64 => eval_arm64_key_slice_helper(ix, callee, arg_vals, has_sret),
      Isa::Thumb2 => None,
   }
}

/// When `steps[idx]` is a conditional zero/nonzero branch testing a register
/// whose concrete value is proven in `exact_vals` (or low byte in
/// `zero_byte_regs`), returns `Some(true)` if the taken edge is dead
/// (fallthrough only) or `Some(false)` if the fallthrough edge is dead (taken
/// only).
fn branch_prunes_exact_zero(
   ix: &Index<'_>,
   steps: &[Step],
   idx: usize,
   exact_vals: &[Option<u64>; 32],
   zero_byte_regs: u32,
   branch_targets: &HashSet<usize>,
) -> Option<bool> {
   let branch = &steps[idx];
   match ix.isa {
      Isa::X86_64 { .. } => {
         use iced_x86::{DecoderOptions, OpKind};
         if idx == 0 || branch_targets.contains(&branch.at) {
            return None;
         }
         let taken_is_zero = match branch.native {
            Native::X86(Mnemonic::Je) => true,
            Native::X86(Mnemonic::Jne) => false,
            _ => return None,
         };
         let prev = &steps[idx - 1];
         let code = ix.image.read(prev.at, usize::from(prev.len))?;
         let insn = Decoder::with_ip(64, code, prev.at as u64, DecoderOptions::NONE).decode();
         let tested_reg = match insn.mnemonic() {
            Mnemonic::Test
               if insn.op0_kind() == OpKind::Register
                  && insn.op1_kind() == OpKind::Register
                  && insn.op0_register() == insn.op1_register()
                  && x86_is_low_gpr(insn.op0_register()) =>
            {
               insn.op0_register()
            },
            Mnemonic::Cmp
               if insn.op0_kind() == OpKind::Register
                  && x86_is_low_gpr(insn.op0_register())
                  && matches!(
                     insn.op1_kind(),
                     OpKind::Immediate8
                        | OpKind::Immediate8to16
                        | OpKind::Immediate8to32
                        | OpKind::Immediate8to64
                        | OpKind::Immediate32
                        | OpKind::Immediate32to64
                  )
                  && insn.immediate(1) == 0 =>
            {
               insn.op0_register()
            },
            _ => return None,
         };
         let full_num = tested_reg.full_register().number();
         if full_num >= exact_vals.len() {
            return None;
         }
         let width_mask = match () {
            () if tested_reg.is_gpr64() => u64::MAX,
            () if tested_reg.is_gpr32() => 0xFFFF_FFFF,
            () if tested_reg.is_gpr16() => 0xFFFF,
            () if tested_reg.is_gpr8() => 0xFF,
            () => return None,
         };
         let is_zero = if let Some(val) = exact_vals[full_num] {
            (val & width_mask) == 0
         } else if width_mask == 0xFF && zero_byte_regs & (1u32 << full_num) != 0 {
            true
         } else {
            return None;
         };
         let take = is_zero == taken_is_zero;
         Some(!take)
      },
      Isa::Aarch64 => {
         if let Native::Arm64(Insn::Cbz { rt, nonzero, .. }) = branch.native {
            let raw = ix.image.read(branch.at, 4)?;
            let word = u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]);
            let mask = if word >> 31 != 0 { u64::MAX } else { 0xFFFF_FFFF };
            let val = exact_vals[usize::from(rt)]?;
            let is_zero = (val & mask) == 0;
            let take = if nonzero { !is_zero } else { is_zero };
            return Some(!take);
         }
         if idx == 0 || branch_targets.contains(&branch.at) {
            return None;
         }
         let taken_is_zero = match branch.native {
            Native::Arm64(Insn::BCond { cond: 0, .. }) => true,
            Native::Arm64(Insn::BCond { cond: 1, .. }) => false,
            _ => return None,
         };
         if let Op::Cmp { reg, value: 0 } = steps[idx - 1].op {
            let raw = ix.image.read(steps[idx - 1].at, 4)?;
            let word = u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]);
            let mask = if word >> 31 != 0 { u64::MAX } else { 0xFFFF_FFFF };
            let val = exact_vals[usize::from(reg)]?;
            let is_zero = (val & mask) == 0;
            let take = is_zero == taken_is_zero;
            return Some(!take);
         }
         None
      },
      Isa::Thumb2 => None,
   }
}

#[derive(Clone, PartialEq, Eq)]
struct ParserFlowState {
   reachable:            bool,
   sret_regs:            u32,
   tainted_regs:         u32,
   len_regs:             u32,
   zero_byte_regs:       u32,
   exact_vals:           [Option<u64>; 32],
   reg_slot:             [Option<isize>; 32],
   frame:                [ModalFramePtr; 32],
   tainted_slots:        BTreeSet<isize>,
   len_slots:            BTreeSet<isize>,
   init_zero_slots:      BTreeSet<isize>,
   untouched_zero_slots: BTreeSet<isize>,
   exact_slots:          BTreeMap<isize, u64>,
   pushed_slots:         BTreeSet<isize>,
   vec_slot:             [Option<(isize, u8)>; 32],
   sret_words:           [Option<isize>; 3],
}

impl ParserFlowState {
   const fn unreachable() -> Self {
      Self {
         reachable:            false,
         sret_regs:            0,
         tainted_regs:         0,
         len_regs:             0,
         zero_byte_regs:       0,
         exact_vals:           [None; 32],
         reg_slot:             [None; 32],
         frame:                [ModalFramePtr::Unset; 32],
         tainted_slots:        BTreeSet::new(),
         len_slots:            BTreeSet::new(),
         init_zero_slots:      BTreeSet::new(),
         untouched_zero_slots: BTreeSet::new(),
         exact_slots:          BTreeMap::new(),
         pushed_slots:         BTreeSet::new(),
         vec_slot:             [None; 32],
         sret_words:           [None; 3],
      }
   }

   fn entry(isa: Isa, src_arg: u8) -> Self {
      let mut exact_vals = [None; 32];
      let tainted_regs = isa.arg(usize::from(src_arg)).map_or(0, |r| {
         exact_vals[usize::from(r)] = Some(PARSER_KEY_BASE);
         1u32 << r
      });
      let len_regs = isa.arg(usize::from(src_arg) + 1).map_or(0, |r| {
         exact_vals[usize::from(r)] = Some(PARSER_KEY_BYTES.len() as u64);
         1u32 << r
      });
      Self {
         reachable: true,
         sret_regs: 1u32 << isa.sret(),
         tainted_regs,
         len_regs,
         zero_byte_regs: 0,
         exact_vals,
         reg_slot: [None; 32],
         frame: entry_frame_ptrs(isa),
         tainted_slots: BTreeSet::new(),
         len_slots: BTreeSet::new(),
         init_zero_slots: BTreeSet::new(),
         untouched_zero_slots: BTreeSet::new(),
         exact_slots: BTreeMap::new(),
         pushed_slots: BTreeSet::new(),
         vec_slot: [None; 32],
         sret_words: [None; 3],
      }
   }

   fn invalidate_sret_range(&mut self, offset: isize, size: u8) {
      for (word, slot) in self.sret_words.iter_mut().enumerate() {
         if obj_ranges_overlap(word.cast_signed() * 8, 8, offset, size) {
            *slot = None;
         }
      }
   }

   fn invalidate_stack_range(&mut self, start: isize, size: usize, clear_init_zero: bool) {
      let Ok(len) = isize::try_from(size) else {
         self.tainted_slots.clear();
         self.len_slots.clear();
         self.untouched_zero_slots.clear();
         self.exact_slots.clear();
         self.pushed_slots.clear();
         if clear_init_zero {
            self.init_zero_slots.clear();
         }
         return;
      };
      let Some(end) = start.checked_add(len) else {
         self.tainted_slots.clear();
         self.len_slots.clear();
         self.untouched_zero_slots.clear();
         self.exact_slots.clear();
         self.pushed_slots.clear();
         if clear_init_zero {
            self.init_zero_slots.clear();
         }
         return;
      };
      let keep8 = |existing: isize| {
         existing
            .checked_add(8)
            .is_some_and(|slot_end| slot_end <= start || existing >= end)
      };
      let keep24 = |existing: isize| {
         existing
            .checked_add(24)
            .is_some_and(|slot_end| slot_end <= start || existing >= end)
      };
      self.tainted_slots.retain(|&s| keep8(s));
      self.len_slots.retain(|&s| keep8(s));
      self.untouched_zero_slots.retain(|&s| keep8(s));
      self.exact_slots.retain(|&s, _| keep8(s));
      self.pushed_slots.retain(|&s| keep24(s));
      if clear_init_zero {
         self.init_zero_slots.retain(|&s| keep8(s));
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
      let mut changed = false;
      let next_sret = self.sret_regs & other.sret_regs;
      if next_sret != self.sret_regs {
         self.sret_regs = next_sret;
         changed = true;
      }
      let next_taint = self.tainted_regs & other.tainted_regs;
      if next_taint != self.tainted_regs {
         self.tainted_regs = next_taint;
         changed = true;
      }
      let next_len = self.len_regs & other.len_regs;
      if next_len != self.len_regs {
         self.len_regs = next_len;
         changed = true;
      }
      let next_zb = self.zero_byte_regs & other.zero_byte_regs;
      if next_zb != self.zero_byte_regs {
         self.zero_byte_regs = next_zb;
         changed = true;
      }
      for (dst, &src) in self.exact_vals.iter_mut().zip(&other.exact_vals) {
         if *dst != src && dst.is_some() {
            *dst = None;
            changed = true;
         }
      }
      for (dst, &src) in self.reg_slot.iter_mut().zip(&other.reg_slot) {
         if *dst != src && dst.is_some() {
            *dst = None;
            changed = true;
         }
      }
      for (dst, &src) in self.frame.iter_mut().zip(&other.frame) {
         let joined = dst.meet(src);
         if joined != *dst {
            *dst = joined;
            changed = true;
         }
      }
      let b1 = self.tainted_slots.len();
      self
         .tainted_slots
         .retain(|s| other.tainted_slots.contains(s));
      if self.tainted_slots.len() != b1 {
         changed = true;
      }
      let bl = self.len_slots.len();
      self.len_slots.retain(|s| other.len_slots.contains(s));
      if self.len_slots.len() != bl {
         changed = true;
      }
      let b2 = self.init_zero_slots.len();
      self
         .init_zero_slots
         .retain(|s| other.init_zero_slots.contains(s));
      if self.init_zero_slots.len() != b2 {
         changed = true;
      }
      let bu = self.untouched_zero_slots.len();
      self
         .untouched_zero_slots
         .retain(|s| other.untouched_zero_slots.contains(s));
      if self.untouched_zero_slots.len() != bu {
         changed = true;
      }
      let be = self.exact_slots.len();
      self
         .exact_slots
         .retain(|s, v| other.exact_slots.get(s) == Some(v));
      if self.exact_slots.len() != be {
         changed = true;
      }
      let b3 = self.pushed_slots.len();
      self.pushed_slots.retain(|s| other.pushed_slots.contains(s));
      if self.pushed_slots.len() != b3 {
         changed = true;
      }
      for (dst, &src) in self.vec_slot.iter_mut().zip(&other.vec_slot) {
         if *dst != src && dst.is_some() {
            *dst = None;
            changed = true;
         }
      }
      for (dst, &src) in self.sret_words.iter_mut().zip(&other.sret_words) {
         if *dst != src && dst.is_some() {
            *dst = None;
            changed = true;
         }
      }
      changed
   }
}

/// When `steps[idx]` is a conditional branch testing a register known to hold
/// zero (`before_zero_regs`), returns `Some(true)` if the taken edge is dead
/// (`jne`/`cbnz`/`b.ne`) or `Some(false)` if the fallthrough edge is dead
/// (`je`/`cbz`/`b.eq`).
fn branch_prunes_zero_reg(
   ix: &Index<'_>,
   steps: &[Step],
   idx: usize,
   before_zero_regs: u32,
   branch_targets: &HashSet<usize>,
) -> Option<bool> {
   let branch = &steps[idx];
   match ix.isa {
      Isa::X86_64 { .. } => {
         use iced_x86::{
            DecoderOptions,
            OpKind,
         };
         if idx == 0 || branch_targets.contains(&branch.at) {
            return None;
         }
         let taken_is_zero = match branch.native {
            Native::X86(Mnemonic::Je) => true,
            Native::X86(Mnemonic::Jne) => false,
            _ => return None,
         };
         let prev = &steps[idx - 1];
         let code = ix.image.read(prev.at, usize::from(prev.len))?;
         let insn = Decoder::with_ip(64, code, prev.at as u64, DecoderOptions::NONE).decode();
         let tested_zero = match insn.mnemonic() {
            Mnemonic::Test
               if insn.op0_kind() == OpKind::Register
                  && insn.op1_kind() == OpKind::Register
                  && insn.op0_register() == insn.op1_register()
                  && x86_is_low_gpr(insn.op0_register()) =>
            {
               before_zero_regs & (1u32 << insn.op0_register().full_register().number()) != 0
            },
            Mnemonic::Cmp
               if insn.op0_kind() == OpKind::Register
                  && x86_is_low_gpr(insn.op0_register())
                  && matches!(
                     insn.op1_kind(),
                     OpKind::Immediate8
                        | OpKind::Immediate8to32
                        | OpKind::Immediate8to64
                        | OpKind::Immediate32
                        | OpKind::Immediate32to64
                  )
                  && insn.immediate(1) == 0 =>
            {
               before_zero_regs & (1u32 << insn.op0_register().full_register().number()) != 0
            },
            _ => false,
         };
         tested_zero.then_some(!taken_is_zero)
      },
      Isa::Aarch64 => {
         if let Native::Arm64(Insn::Cbz { rt, nonzero, .. }) = branch.native {
            return (before_zero_regs & (1u32 << rt) != 0).then_some(nonzero);
         }
         if idx == 0 || branch_targets.contains(&branch.at) {
            return None;
         }
         let taken_is_zero = match branch.native {
            Native::Arm64(Insn::BCond { cond: 0, .. }) => true,
            Native::Arm64(Insn::BCond { cond: 1, .. }) => false,
            _ => return None,
         };
         if let Op::Cmp { reg, value: 0 } = steps[idx - 1].op
            && before_zero_regs & (1u32 << reg) != 0
         {
            return Some(!taken_is_zero);
         }
         None
      },
      Isa::Thumb2 => None,
   }
}

/// Proves that `callee(arg0 = &vec, ..)` returns `0` on every reachable exit
/// when `vec` starts empty (`[arg0 + bit*8] == 0` for each bit in
/// `zero_vec_offsets`), such as a deduplication check (`contains_key`).
#[expect(
   clippy::too_many_lines,
   reason = "CFG MUST-dataflow proving empty-Vec lookup helpers return zero on every exit"
)]
fn callee_returns_zero_on_empty_vec(
   ix: &Index<'_>,
   callee: usize,
   zero_vec_offsets: u8,
) -> bool {
   const MAX_FUNC_SIZE: usize = 0x300;
   const MAX_PASSES: usize = 32;
   if zero_vec_offsets == 0 {
      return false;
   }
   let Ok(func) = ix.func(callee) else {
      return false;
   };
   if func.size() > MAX_FUNC_SIZE {
      return false;
   }
   let (steps, by_addr) = flatten_unrebased_with_addr_map(ix, &func);
   if steps.is_empty() || steps.iter().any(flow::jumps_away) {
      return false;
   }
   let isa = ix.isa;
   let Some(arg0) = isa.arg(0) else {
      return false;
   };
   let ret = isa.ret();
   let caller_saved = isa.caller_saved();
   let func_range = func.start..func.end;
   let mut branch_targets = HashSet::new();
   for step in &steps {
      if let Op::Jump(dest) | Op::Branch(dest) = step.op {
         branch_targets.insert(dest);
      }
   }
   let mut reachable = vec![false; steps.len()];
   let mut in_vec = vec![0u32; steps.len()];
   let mut in_zero = vec![0u32; steps.len()];
   let mut in_clean = vec![false; steps.len()];
   let mut in_frame = vec![[ModalFramePtr::Unset; 32]; steps.len()];
   reachable[0] = true;
   in_vec[0] = 1u32 << arg0;
   in_clean[0] = true;
   in_frame[0] = entry_frame_ptrs(isa);

   let mut converged = false;
   for _ in 0..MAX_PASSES {
      let mut changed = false;
      for (idx, step) in steps.iter().enumerate() {
         if !reachable[idx] {
            continue;
         }
         let before_vec = in_vec[idx];
         let before_zero = in_zero[idx];
         let before_clean = in_clean[idx];
         let before_frame = in_frame[idx];
         let mut vec_regs = before_vec & !step.writes;
         let mut zero_regs = before_zero & !step.writes;
         let mut clean = before_clean;
         let mut frame = before_frame;
         clear_modal_frame_regs(&mut frame, step.writes);
         if flow::calls(step) {
            let is_chk = is_verified_chkstk(ix, &steps, idx);
            let clobbers = if is_chk {
               chkstk_clobbers(isa)
            } else {
               caller_saved
            };
            vec_regs &= !clobbers;
            zero_regs &= !clobbers;
            clear_modal_frame_regs(&mut frame, clobbers);
            let is_ro = is_chk
               || matches!(step.op, Op::Call(target) if callee_is_read_only_leaf(ix, target));
            if !is_ro {
               clean = false;
            }
         } else {
            match step.op {
               Op::Imm { reg, value } => {
                  if !step.narrow {
                     frame[usize::from(reg)] = ModalFramePtr::Disjoint;
                  }
                  if value == 0 {
                     zero_regs |= 1u32 << reg;
                  }
               },
               Op::Addr { reg, .. } => {
                  frame[usize::from(reg)] = ModalFramePtr::Disjoint;
               },
               Op::Move { dst, src } => {
                  if !step.narrow {
                     frame[usize::from(dst)] = before_frame[usize::from(src)];
                     if before_vec & (1u32 << src) != 0 {
                        vec_regs |= 1u32 << dst;
                     }
                  }
                  if before_zero & (1u32 << src) != 0 {
                     zero_regs |= 1u32 << dst;
                  }
               },
               Op::Offset { reg, base, offset } if !step.narrow => {
                  frame[usize::from(reg)] = before_frame[usize::from(base)].offset(offset);
                  if offset == 0 && before_vec & (1u32 << base) != 0 {
                     vec_regs |= 1u32 << reg;
                  }
               },
               Op::Load {
                  reg,
                  base,
                  offset,
                  size: 8,
               } if isa != Isa::Aarch64 || reg != 31 => {
                  frame[usize::from(reg)] = ModalFramePtr::Disjoint;
                  if before_clean
                     && before_vec & (1u32 << base) != 0
                     && matches!(offset, 0 | 8 | 16)
                     && zero_vec_offsets & (1u8 << (offset / 8)) != 0
                  {
                     zero_regs |= 1u32 << reg;
                  }
               },
               _ => {},
            }
            match step.mem_write {
               MemWrite::None => {},
               MemWrite::Base { base, .. }
                  if matches!(before_frame[usize::from(base)], ModalFramePtr::Stack(_)) => {},
               MemWrite::Base { .. } | MemWrite::Unknown => {
                  clean = false;
               },
            }
         }
         if let Some((reg, by)) = step.writeback {
            vec_regs &= !(1u32 << reg);
            zero_regs &= !(1u32 << reg);
            frame[usize::from(reg)] = before_frame[usize::from(reg)].offset(by);
         }
         if is_trap_step(step) {
            continue;
         }
         let mut join_into = |target_idx: usize| {
            if reachable[target_idx] {
               let nv = in_vec[target_idx] & vec_regs;
               let nz = in_zero[target_idx] & zero_regs;
               let nc = in_clean[target_idx] && clean;
               if nv != in_vec[target_idx] || nz != in_zero[target_idx] || nc != in_clean[target_idx]
               {
                  in_vec[target_idx] = nv;
                  in_zero[target_idx] = nz;
                  in_clean[target_idx] = nc;
                  changed = true;
               }
               for (dst, &src) in in_frame[target_idx].iter_mut().zip(&frame) {
                  let joined = dst.meet(src);
                  if joined != *dst {
                     *dst = joined;
                     changed = true;
                  }
               }
            } else {
               reachable[target_idx] = true;
               in_vec[target_idx] = vec_regs;
               in_zero[target_idx] = zero_regs;
               in_clean[target_idx] = clean;
               in_frame[target_idx] = frame;
               changed = true;
            }
         };
         match step.op {
            Op::Ret => {},
            Op::Jump(target) => {
               if func_range.contains(&target) {
                  let Some(&target_idx) = by_addr.get(&target) else {
                     return false;
                  };
                  join_into(target_idx);
               } else {
                  return false;
               }
            },
            Op::Branch(target) => {
               let pruned =
                  branch_prunes_zero_reg(ix, &steps, idx, before_zero, &branch_targets);
               if pruned != Some(false) && idx + 1 < steps.len() {
                  join_into(idx + 1);
               }
               if pruned != Some(true) {
                  let Some(&target_idx) = by_addr.get(&target) else {
                     return false;
                  };
                  join_into(target_idx);
               }
            },
            _ => {
               if idx + 1 < steps.len() {
                  join_into(idx + 1);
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
   let mut saw_ret = false;
   for (idx, step) in steps.iter().enumerate() {
      if !reachable[idx] || step.op != Op::Ret {
         continue;
      }
      saw_ret = true;
      if in_zero[idx] & (1u32 << ret) == 0 || !in_clean[idx] {
         return false;
      }
   }
   saw_ret
}

#[derive(Clone, PartialEq, Eq)]
struct VecPushState {
   reachable:           bool,
   vec_regs:            u32,
   vec_slots:           BTreeSet<isize>,
   vec_buf_regs:        u32,
   vec_buf_len_off:     [Option<isize>; 32],
   vec_len_regs:        [Option<isize>; 32],
   len_idx_regs:        [Option<isize>; 32],
   vec_len_inc_regs:    [Option<isize>; 32],
   zero_regs:           u32,
   ptr_tainted_regs:    u32,
   len_paired_regs:     u32,
   ptr_tainted_slots:   BTreeSet<isize>,
   len_paired_slots:    BTreeSet<isize>,
   ptr_tainted_vecs:    u32,
   cover_req:           u8,
   slot_cover:          BTreeMap<isize, u8>,
   reg_cover:           [u8; 32],
   vec_cover:           [u8; 32],
   buf_cover_written:   u8,
   buf_cover_len_off:   Option<isize>,
   wrote_key_to_buf:    bool,
   buf_written_len_off: Option<isize>,
   vec_empty:           bool,
   inc_vec_len:         Option<isize>,
   frame:               [ModalFramePtr; 32],
}

impl VecPushState {
   const fn unreachable() -> Self {
      Self {
         reachable:           false,
         vec_regs:            0,
         vec_slots:           BTreeSet::new(),
         vec_buf_regs:        0,
         vec_buf_len_off:     [None; 32],
         vec_len_regs:        [None; 32],
         len_idx_regs:        [None; 32],
         vec_len_inc_regs:    [None; 32],
         zero_regs:           0,
         ptr_tainted_regs:    0,
         len_paired_regs:     0,
         ptr_tainted_slots:   BTreeSet::new(),
         len_paired_slots:    BTreeSet::new(),
         ptr_tainted_vecs:    0,
         cover_req:           0,
         slot_cover:          BTreeMap::new(),
         reg_cover:           [0; 32],
         vec_cover:           [0; 32],
         buf_cover_written:   0,
         buf_cover_len_off:   None,
         wrote_key_to_buf:    false,
         buf_written_len_off: None,
         vec_empty:           false,
         inc_vec_len:         None,
         frame:               [ModalFramePtr::Unset; 32],
      }
   }

   fn entry(isa: Isa, vec_arg: Reg, key_ptr_arg: u8) -> Self {
      let ptr_tainted_regs = isa
         .arg(usize::from(key_ptr_arg))
         .map_or(0, |r| 1u32 << r);
      let len_paired_regs = isa
         .arg(usize::from(key_ptr_arg) + 1)
         .map_or(0, |r| 1u32 << r);
      Self {
         reachable: true,
         vec_regs: 1u32 << vec_arg,
         vec_slots: BTreeSet::new(),
         vec_buf_regs: 0,
         vec_buf_len_off: [None; 32],
         vec_len_regs: [None; 32],
         len_idx_regs: [None; 32],
         vec_len_inc_regs: [None; 32],
         zero_regs: 0,
         ptr_tainted_regs,
         len_paired_regs,
         ptr_tainted_slots: BTreeSet::new(),
         len_paired_slots: BTreeSet::new(),
         ptr_tainted_vecs: 0,
         cover_req: 0,
         slot_cover: BTreeMap::new(),
         reg_cover: [0; 32],
         vec_cover: [0; 32],
         buf_cover_written: 0,
         buf_cover_len_off: None,
         wrote_key_to_buf: false,
         buf_written_len_off: None,
         vec_empty: true,
         inc_vec_len: None,
         frame: entry_frame_ptrs(isa),
      }
   }

   fn invalidate_slot_range(&mut self, start: isize, size: usize) {
      let Ok(len) = isize::try_from(size) else {
         self.vec_slots.clear();
         self.ptr_tainted_slots.clear();
         self.len_paired_slots.clear();
         self.slot_cover.clear();
         return;
      };
      let Some(end) = start.checked_add(len) else {
         self.vec_slots.clear();
         self.ptr_tainted_slots.clear();
         self.len_paired_slots.clear();
         self.slot_cover.clear();
         return;
      };
      let keep = |existing: isize| {
         existing
            .checked_add(8)
            .is_some_and(|slot_end| slot_end <= start || existing >= end)
      };
      self.vec_slots.retain(|&s| keep(s));
      self.ptr_tainted_slots.retain(|&s| keep(s));
      self.len_paired_slots.retain(|&s| keep(s));
      self.slot_cover.retain(|&s, _| keep(s));
   }

   #[expect(
      clippy::too_many_lines,
      reason = "intersects Vec pointer, buffer, length, taint, cover, and stack-slot facts at merges"
   )]
   fn meet_from(&mut self, other: &Self) -> bool {
      if !other.reachable {
         return false;
      }
      if !self.reachable {
         *self = other.clone();
         return true;
      }
      let mut changed = false;
      macro_rules! meet_mask {
         ($field:ident) => {
            let next = self.$field & other.$field;
            if next != self.$field {
               self.$field = next;
               changed = true;
            }
         };
      }
      meet_mask!(vec_regs);
      meet_mask!(vec_buf_regs);
      meet_mask!(zero_regs);
      meet_mask!(ptr_tainted_regs);
      meet_mask!(len_paired_regs);
      meet_mask!(ptr_tainted_vecs);
      for (dst, &src) in self.vec_buf_len_off.iter_mut().zip(&other.vec_buf_len_off) {
         if *dst != src && dst.is_some() {
            *dst = None;
            changed = true;
         }
      }
      for (dst, &src) in self.vec_len_regs.iter_mut().zip(&other.vec_len_regs) {
         if *dst != src && dst.is_some() {
            *dst = None;
            changed = true;
         }
      }
      for (dst, &src) in self.len_idx_regs.iter_mut().zip(&other.len_idx_regs) {
         if *dst != src && dst.is_some() {
            *dst = None;
            changed = true;
         }
      }
      for (dst, &src) in self
         .vec_len_inc_regs
         .iter_mut()
         .zip(&other.vec_len_inc_regs)
      {
         if *dst != src && dst.is_some() {
            *dst = None;
            changed = true;
         }
      }
      for (dst, &src) in self.reg_cover.iter_mut().zip(&other.reg_cover) {
         let next = *dst & src;
         if next != *dst {
            *dst = next;
            changed = true;
         }
      }
      for (dst, &src) in self.vec_cover.iter_mut().zip(&other.vec_cover) {
         let next = *dst & src;
         if next != *dst {
            *dst = next;
            changed = true;
         }
      }
      if self.cover_req == other.cover_req && self.buf_cover_len_off == other.buf_cover_len_off {
         let next = self.buf_cover_written & other.buf_cover_written;
         if next != self.buf_cover_written {
            self.buf_cover_written = next;
            changed = true;
         }
      } else if self.cover_req != 0
         || self.buf_cover_written != 0
         || self.buf_cover_len_off.is_some()
      {
         self.cover_req = 0;
         self.buf_cover_written = 0;
         self.buf_cover_len_off = None;
         changed = true;
      }
      if self.wrote_key_to_buf && !other.wrote_key_to_buf {
         self.wrote_key_to_buf = false;
         changed = true;
      }
      if self.buf_written_len_off != other.buf_written_len_off
         && self.buf_written_len_off.is_some()
      {
         self.buf_written_len_off = None;
         self.wrote_key_to_buf = false;
         changed = true;
      }
      if self.vec_empty && !other.vec_empty {
         self.vec_empty = false;
         changed = true;
      }
      if self.inc_vec_len != other.inc_vec_len && self.inc_vec_len.is_some() {
         self.inc_vec_len = None;
         changed = true;
      }
      for (dst, &src) in self.frame.iter_mut().zip(&other.frame) {
         let joined = dst.meet(src);
         if joined != *dst {
            *dst = joined;
            changed = true;
         }
      }
      let b1 = self.vec_slots.len();
      self.vec_slots.retain(|s| other.vec_slots.contains(s));
      if self.vec_slots.len() != b1 {
         changed = true;
      }
      let b2 = self.ptr_tainted_slots.len();
      self
         .ptr_tainted_slots
         .retain(|s| other.ptr_tainted_slots.contains(s));
      if self.ptr_tainted_slots.len() != b2 {
         changed = true;
      }
      let b3 = self.len_paired_slots.len();
      self
         .len_paired_slots
         .retain(|s| other.len_paired_slots.contains(s));
      if self.len_paired_slots.len() != b3 {
         changed = true;
      }
      self.slot_cover.retain(|slot, bits| {
         let Some(&ob) = other.slot_cover.get(slot) else {
            changed = true;
            return false;
         };
         let next = *bits & ob;
         if next != *bits {
            *bits = next;
            changed = true;
         }
         next != 0
      });
      changed
   }
}

/// Whether `callee` is a short pure read-only leaf (no calls, no external
/// jumps, and zero memory writes on any reachable path, supporting x86-64 leaf
/// functions without `.pdata` entries such as `SmolStr::as_str`).
fn callee_is_read_only_leaf(ix: &Index<'_>, callee: usize) -> bool {
   const MAX_FUNC_SIZE: usize = 0x80;
   const MAX_LEAF_BYTES: usize = 0x60;
   let (steps, by_addr) = if let Ok(func) = ix.func(callee) {
      if func.size() > MAX_FUNC_SIZE {
         return false;
      }
      flatten_unrebased_with_addr_map(ix, &func)
   } else if matches!(ix.isa, Isa::X86_64 { .. }) && ix.image.is_code(callee) {
      let raw = op::decode_unrebased(ix.image, ix.isa, callee, callee + MAX_LEAF_BYTES);
      let mut by_addr = HashMap::with_capacity(raw.len());
      for (i, s) in raw.iter().enumerate() {
         by_addr.insert(s.at, i);
      }
      (raw, by_addr)
   } else {
      return false;
   };
   if steps.is_empty() {
      return false;
   }
   let mut seen = vec![false; steps.len()];
   let mut work = vec![0usize];
   let mut saw_ret = false;
   while let Some(idx) = work.pop() {
      if seen[idx] {
         continue;
      }
      seen[idx] = true;
      let step = &steps[idx];
      if flow::calls(step)
         || flow::jumps_away(step)
         || step.mem_write != MemWrite::None
         || matches!(step.op, Op::Atomic { .. })
      {
         return false;
      }
      if is_trap_step(step) {
         continue;
      }
      match step.op {
         Op::Ret => saw_ret = true,
         Op::Jump(target) => {
            let Some(&next) = by_addr.get(&target) else {
               return false;
            };
            work.push(next);
         },
         Op::Branch(target) => {
            let Some(&next) = by_addr.get(&target) else {
               return false;
            };
            if idx + 1 >= steps.len() {
               return false;
            }
            work.push(next);
            work.push(idx + 1);
         },
         _ => {
            if idx + 1 >= steps.len() {
               return false;
            }
            work.push(idx + 1);
         },
      }
   }
   saw_ret
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SretWriteAlias {
   LocalStack(isize),
   SretAt(isize),
   Disjoint,
   Top,
}

impl SretWriteAlias {
   const fn join(self, other: Self) -> Self {
      match (self, other) {
         (Self::Disjoint, Self::Disjoint) => Self::Disjoint,
         (Self::LocalStack(a), Self::LocalStack(b)) if a == b => Self::LocalStack(a),
         (Self::SretAt(a), Self::SretAt(b)) if a == b => Self::SretAt(a),
         _ => Self::Top,
      }
   }

   fn offset(self, delta: isize) -> Self {
      match self {
         Self::LocalStack(o) => o.checked_add(delta).map_or(Self::Top, Self::LocalStack),
         Self::SretAt(o) => o.checked_add(delta).map_or(Self::Top, Self::SretAt),
         Self::Disjoint => Self::Disjoint,
         Self::Top => Self::Top,
      }
   }
}

/// When `callee` is invoked with a stack pointer ONLY in `sret` (and disjoint
/// values in all other arguments), proves that `callee` never escapes `sret`
/// or any caller-stack pointer to a sub-callee or memory and writes at most
/// `[sret .. sret + bound)` of the caller's stack, returning `Some(bound)`.
#[expect(
   clippy::too_many_lines,
   reason = "CFG MAY-alias check bounding sret prefix writes across x86-64 and AArch64"
)]
fn callee_writes_only_sret_prefix(ix: &Index<'_>, callee: usize) -> Option<usize> {
   const MAX_FUNC_SIZE: usize = 0x200;
   const MAX_PASSES: usize = 32;
   let func = ix.func(callee).ok()?;
   if func.size() > MAX_FUNC_SIZE {
      return None;
   }
   let (steps, by_addr) = flatten_unrebased_with_addr_map(ix, &func);
   if steps.is_empty() || steps.iter().any(flow::jumps_away) {
      return None;
   }
   let isa = ix.isa;
   let args = [0, 1, 2, 3].map(|index| isa.arg(index));
   let sret = isa.sret();
   let caller_saved = isa.caller_saved();
   let func_range = func.start..func.end;

   let mut entry = [SretWriteAlias::Disjoint; 32];
   entry[usize::from(isa.sp())] = SretWriteAlias::LocalStack(0);
   entry[usize::from(sret)] = SretWriteAlias::SretAt(0);
   let mut in_states: Vec<Option<[SretWriteAlias; 32]>> = vec![None; steps.len()];
   in_states[0] = Some(entry);
   let mut max_end = 0usize;
   let mut converged = false;

   for _ in 0..MAX_PASSES {
      let mut changed = false;
      for (idx, step) in steps.iter().enumerate() {
         let Some(before) = in_states[idx] else {
            continue;
         };
         let mut out = before;
         for (r, slot) in out.iter_mut().enumerate() {
            if step.writes & (1 << r) != 0 {
               *slot = SretWriteAlias::Top;
            }
         }
         if flow::calls(step) {
            if is_verified_chkstk(ix, &steps, idx) {
               let clobbers = chkstk_clobbers(isa);
               for (r, slot) in out.iter_mut().enumerate() {
                  if clobbers & (1 << r) != 0 {
                     *slot = SretWriteAlias::Disjoint;
                  }
               }
            } else {
               for reg in args.iter().flatten().copied().chain(std::iter::once(sret)) {
                  match before[usize::from(reg)] {
                     SretWriteAlias::Disjoint => {},
                     SretWriteAlias::LocalStack(off) if off < 0 => {},
                     _ => return None,
                  }
               }
               for (r, slot) in out.iter_mut().enumerate() {
                  if caller_saved & (1 << r) != 0 {
                     *slot = SretWriteAlias::Disjoint;
                  }
               }
            }
         } else {
            match step.op {
               Op::Imm { reg, .. } | Op::Addr { reg, .. } if !step.narrow => {
                  out[usize::from(reg)] = SretWriteAlias::Disjoint;
               },
               Op::Move { dst, src } if !step.narrow => {
                  out[usize::from(dst)] = before[usize::from(src)];
               },
               Op::Offset { reg, base, offset } if !step.narrow => {
                  out[usize::from(reg)] = before[usize::from(base)].offset(offset);
               },
               Op::Load { reg, .. } if isa != Isa::Aarch64 || reg != 31 => {
                  out[usize::from(reg)] = SretWriteAlias::Disjoint;
               },
               Op::LoadPair {
                  regs: [first, second],
                  ..
               } => {
                  if isa != Isa::Aarch64 || first != 31 {
                     out[usize::from(first)] = SretWriteAlias::Disjoint;
                  }
                  if isa != Isa::Aarch64 || second != 31 {
                     out[usize::from(second)] = SretWriteAlias::Disjoint;
                  }
               },
               Op::Store { value, .. } => {
                  if let Value::Reg(src) = value
                     && (isa != Isa::Aarch64 || src != 31)
                     && matches!(
                        before[usize::from(src)],
                        SretWriteAlias::SretAt(_) | SretWriteAlias::Top
                     )
                  {
                     return None;
                  }
               },
               Op::StorePair {
                  values: [first, second],
                  ..
               } => {
                  for src in [first, second] {
                     if (isa != Isa::Aarch64 || src != 31)
                        && matches!(
                           before[usize::from(src)],
                           SretWriteAlias::SretAt(_) | SretWriteAlias::Top
                        )
                     {
                        return None;
                     }
                  }
               },
               _ => {},
            }
            match step.mem_write {
               MemWrite::None => {
                  if let Op::Atomic { base, .. } = step.op {
                     match before[usize::from(base)] {
                        SretWriteAlias::Disjoint => {},
                        SretWriteAlias::LocalStack(o) if o < 0 => {},
                        _ => return None,
                     }
                  }
               },
               MemWrite::Base { base, offset, size } => {
                  match before[usize::from(base)] {
                     SretWriteAlias::Disjoint => {},
                     SretWriteAlias::LocalStack(b) => {
                        let end = b.checked_add(offset)?.checked_add(isize::from(size))?;
                        if end > 0 {
                           return None;
                        }
                     },
                     SretWriteAlias::SretAt(b) => {
                        let start = b.checked_add(offset)?;
                        let end = start.checked_add(isize::from(size))?;
                        if start < 0 {
                           return None;
                        }
                        max_end = max_end.max(usize::try_from(end).ok()?);
                     },
                     SretWriteAlias::Top => return None,
                  }
               },
               MemWrite::Unknown => return None,
            }
         }
         if let Some((reg, by)) = step.writeback {
            out[usize::from(reg)] = before[usize::from(reg)].offset(by);
         }
         if is_trap_step(step) {
            continue;
         }
         let mut join_into = |target_idx: usize| {
            if let Some(prev) = in_states[target_idx] {
               let mut merged = prev;
               for r in 0..32 {
                  merged[r] = prev[r].join(out[r]);
               }
               if merged != prev {
                  in_states[target_idx] = Some(merged);
                  changed = true;
               }
            } else {
               in_states[target_idx] = Some(out);
               changed = true;
            }
         };
         match step.op {
            Op::Ret => {},
            Op::Jump(target) => {
               if !func_range.contains(&target) {
                  return None;
               }
               join_into(*by_addr.get(&target)?);
            },
            Op::Branch(target) => {
               join_into(*by_addr.get(&target)?);
               if idx + 1 < steps.len() {
                  join_into(idx + 1);
               }
            },
            _ => {
               if idx + 1 < steps.len() {
                  join_into(idx + 1);
               }
            },
         }
      }
      if !changed {
         converged = true;
         break;
      }
   }
   converged.then_some(max_end)
}

/// Proves via CFG MUST-dataflow that `callee(&mut vec, key_ptr, key_len, ..)`,
/// called on an empty `Vec` whose zero-initialized 8-byte fields are given by
/// `zero_vec_offsets`, writes key-derived data into `*[vec + ptr_off]` and
/// increments `[vec + len_off]` on every reachable exit.
#[expect(
   clippy::too_many_lines,
   clippy::cast_possible_wrap,
   reason = "CFG MUST-dataflow verifying empty-Vec key insertion across x86-64 and AArch64"
)]
fn callee_pushes_key_to_vec(
   ix: &Index<'_>,
   callee: usize,
   key_ptr_arg: u8,
   zero_vec_offsets: u8,
   depth: usize,
   memo: &mut HashMap<(usize, u8, bool), CalleeFlow>,
   active: &mut HashSet<(usize, u8, bool)>,
) -> bool {
   const MAX_FUNC_SIZE: usize = 0x600;
   const MAX_PASSES: usize = 32;
   if depth == 0 || zero_vec_offsets == 0 {
      return false;
   }
   let Ok(func) = ix.func(callee) else {
      return false;
   };
   if func.size() > MAX_FUNC_SIZE {
      return false;
   }
   let (steps, by_addr) = flatten_unrebased_with_addr_map(ix, &func);
   if steps.is_empty() || steps.iter().any(flow::jumps_away) {
      return false;
   }
   for step in &steps {
      if flow::calls(step) && !matches!(step.op, Op::Call(_)) {
         return false;
      }
   }
   let isa = ix.isa;
   let args = [0, 1, 2, 3].map(|index| isa.arg(index));
   let Some(vec_arg) = args[0] else {
      return false;
   };
   let sret = isa.sret();
   let ret = isa.ret();
   let caller_saved = isa.caller_saved();
   let func_range = func.start..func.end;
   let mut branch_targets = HashSet::new();
   for step in &steps {
      if let Op::Jump(dest) | Op::Branch(dest) = step.op {
         branch_targets.insert(dest);
      }
   }

   let mut in_states = vec![VecPushState::unreachable(); steps.len()];
   in_states[0] = VecPushState::entry(isa, vec_arg, key_ptr_arg);

   let mut converged = false;
   for _ in 0..MAX_PASSES {
      let mut changed = false;
      for (idx, step) in steps.iter().enumerate() {
         if !in_states[idx].reachable {
            continue;
         }
         let before = in_states[idx].clone();
         let mut out = before.clone();
         let clear_regs = |st: &mut VecPushState, mask: u32| {
            st.vec_regs &= !mask;
            st.vec_buf_regs &= !mask;
            st.zero_regs &= !mask;
            st.ptr_tainted_regs &= !mask;
            st.len_paired_regs &= !mask;
            for reg in 0..32usize {
               if mask & (1u32 << reg) != 0 {
                  st.vec_buf_len_off[reg] = None;
                  st.vec_len_regs[reg] = None;
                  st.len_idx_regs[reg] = None;
                  st.vec_len_inc_regs[reg] = None;
                  st.reg_cover[reg] = 0;
               }
            }
            clear_modal_frame_regs(&mut st.frame, mask);
         };
         let record_buf_write = |st: &mut VecPushState, len_off: isize, pt: bool, cbits: u8| {
            if pt
               && (st.buf_written_len_off.is_none() || st.buf_written_len_off == Some(len_off))
            {
               st.wrote_key_to_buf = true;
               st.buf_written_len_off = Some(len_off);
            }
            if cbits != 0 {
               if st.buf_cover_len_off != Some(len_off) {
                  st.buf_cover_len_off = Some(len_off);
                  st.buf_cover_written = 0;
               }
               st.buf_cover_written |= cbits;
               if st.cover_req != 0 && (st.buf_cover_written & st.cover_req) == st.cover_req {
                  st.wrote_key_to_buf = true;
                  st.buf_written_len_off = Some(len_off);
               }
            }
         };
         clear_regs(&mut out, step.writes);

         if flow::calls(step) {
            if is_verified_chkstk(ix, &steps, idx) {
               let clobbers = chkstk_clobbers(isa);
               clear_regs(&mut out, clobbers);
               if let ModalFramePtr::Stack(sp_off) = before.frame[usize::from(isa.sp())] {
                  out.vec_slots.retain(|&s| s >= sp_off);
                  out.ptr_tainted_slots.retain(|&s| s >= sp_off);
                  out.len_paired_slots.retain(|&s| s >= sp_off);
                  out.slot_cover.retain(|&s, _| s >= sp_off);
               }
            } else {
               clear_regs(&mut out, caller_saved);
               out.ptr_tainted_vecs = 0;
               out.vec_cover.fill(0);
               if let ModalFramePtr::Stack(sp_off) = before.frame[usize::from(isa.sp())] {
                  let min_safe = if matches!(isa, Isa::X86_64 { win64: true }) {
                     sp_off.checked_add(0x20)
                  } else {
                     Some(sp_off)
                  };
                  if let Some(min_safe) = min_safe {
                     out.vec_slots.retain(|&s| s >= min_safe);
                     out.ptr_tainted_slots.retain(|&s| s >= min_safe);
                     out.len_paired_slots.retain(|&s| s >= min_safe);
                     out.slot_cover.retain(|&s, _| s >= min_safe);
                  } else {
                     out.vec_slots.clear();
                     out.ptr_tainted_slots.clear();
                     out.len_paired_slots.clear();
                     out.slot_cover.clear();
                  }
               } else {
                  out.vec_slots.clear();
                  out.ptr_tainted_slots.clear();
                  out.len_paired_slots.clear();
                  out.slot_cover.clear();
               }
               let child_target = match step.op {
                  Op::Call(c) => Some(c),
                  _ => None,
               };
               let is_ro_leaf = child_target.is_some_and(|c| callee_is_read_only_leaf(ix, c));
               if !is_ro_leaf {
                  let non_sret_stack_arg = args.iter().flatten().copied().any(|reg| {
                     reg != sret && matches!(before.frame[usize::from(reg)], ModalFramePtr::Stack(_))
                  });
                  let sret_stack_slot = match before.frame[usize::from(sret)] {
                     ModalFramePtr::Stack(slot) => Some(slot),
                     _ => None,
                  };
                  if non_sret_stack_arg {
                     out.vec_slots.clear();
                     out.ptr_tainted_slots.clear();
                     out.len_paired_slots.clear();
                     out.slot_cover.clear();
                  } else if let Some(sret_slot) = sret_stack_slot {
                     if let Some(bound) =
                        child_target.and_then(|c| callee_writes_only_sret_prefix(ix, c))
                     {
                        out.invalidate_slot_range(sret_slot, bound);
                     } else {
                        out.vec_slots.clear();
                        out.ptr_tainted_slots.clear();
                        out.len_paired_slots.clear();
                        out.slot_cover.clear();
                     }
                  }
               }
               let diverges = idx + 1 < steps.len() && is_trap_step(&steps[idx + 1]);
               if !diverges && let Op::Call(child) = step.op {
                  // Passing `&mut vec` or its element buffer to an arbitrary
                  // helper may mutate/clear it.
                  let passes_vec = args
                     .iter()
                     .flatten()
                     .any(|&r| before.vec_regs & (1u32 << r) != 0);
                  let passes_buf = args
                     .iter()
                     .flatten()
                     .any(|&r| before.vec_buf_regs & (1u32 << r) != 0);
                  let is_empty_check = before.vec_regs & (1u32 << vec_arg) != 0
                     && before.vec_empty
                     && before.inc_vec_len.is_none()
                     && callee_returns_zero_on_empty_vec(ix, child, zero_vec_offsets);
                  if is_empty_check {
                     out.zero_regs |= 1u32 << ret;
                  } else if passes_vec && !is_ro_leaf {
                     out.vec_empty = false;
                     out.wrote_key_to_buf = false;
                     out.buf_written_len_off = None;
                     out.inc_vec_len = None;
                     out.buf_cover_written = 0;
                     out.buf_cover_len_off = None;
                  }
                  if passes_buf && !is_ro_leaf {
                     out.wrote_key_to_buf = false;
                     out.buf_written_len_off = None;
                     out.buf_cover_written = 0;
                     out.buf_cover_len_off = None;
                  }
                  // Recognize slice constructors `f(sret, .., key_ptr, key_len)`
                  // receiving BOTH the key pointer and its paired slice length.
                  let ptr_arg_idx = (0..4u8).find(|&k| {
                     args[usize::from(k)]
                        .is_some_and(|r| before.ptr_tainted_regs & (1u32 << r) != 0)
                  });
                  let len_arg_idx = (0..4u8).find(|&k| {
                     args[usize::from(k)]
                        .is_some_and(|r| before.len_paired_regs & (1u32 << r) != 0)
                  });
                  if let Some(kp) = ptr_arg_idx {
                     let (fp, _) =
                        callee_arg_flow(ix, child, kp, false, depth - 1, memo, active);
                     let fl = len_arg_idx.map_or(CalleeFlow::NONE, |kl| {
                        callee_arg_flow(ix, child, kl, false, depth - 1, memo, active).0
                     });
                     if fp.ret || (len_arg_idx.is_some() && fl.ret) {
                        out.ptr_tainted_regs |= 1u32 << ret;
                     }
                     let cover = if fp.sret_cover != 0 {
                        fp.sret_cover
                     } else if len_arg_idx.is_some() {
                        fl.sret_cover
                     } else {
                        0
                     };
                     if cover != 0
                        && let ModalFramePtr::Stack(out_slot) = before.frame[usize::from(sret)]
                     {
                        if out.cover_req == 0 {
                           out.cover_req = cover;
                           for bit in 0..8u8 {
                              if cover & (1u8 << bit) != 0
                                 && let Some(s) = out_slot.checked_add(isize::from(bit) * 8)
                              {
                                 out.slot_cover.insert(s, 1u8 << bit);
                              }
                           }
                        } else if fp.sret_fields != 0 {
                           for bit in 0..8u8 {
                              if fp.sret_fields & (1u8 << bit) != 0
                                 && let Some(s) = out_slot.checked_add(isize::from(bit) * 8)
                              {
                                 out.ptr_tainted_slots.insert(s);
                              }
                           }
                        }
                     }
                  }
               }
            }
         } else {
            let mut handled_mem_write = false;
            match step.op {
               Op::Imm { reg, value } => {
                  if !step.narrow {
                     out.frame[usize::from(reg)] = ModalFramePtr::Disjoint;
                  }
                  if value == 0 {
                     out.zero_regs |= 1u32 << reg;
                  }
               },
               Op::Addr { reg, .. } => {
                  out.frame[usize::from(reg)] = ModalFramePtr::Disjoint;
               },
               Op::Move { dst, src } => {
                  if !step.narrow {
                     out.frame[usize::from(dst)] = before.frame[usize::from(src)];
                     if before.vec_regs & (1u32 << src) != 0 {
                        out.vec_regs |= 1u32 << dst;
                     }
                     if before.vec_buf_regs & (1u32 << src) != 0 {
                        out.vec_buf_regs |= 1u32 << dst;
                     }
                     if before.ptr_tainted_regs & (1u32 << src) != 0 {
                        out.ptr_tainted_regs |= 1u32 << dst;
                     }
                     if before.len_paired_regs & (1u32 << src) != 0 {
                        out.len_paired_regs |= 1u32 << dst;
                     }
                     out.vec_buf_len_off[usize::from(dst)] = before.vec_buf_len_off[usize::from(src)];
                     out.vec_len_regs[usize::from(dst)] = before.vec_len_regs[usize::from(src)];
                     out.len_idx_regs[usize::from(dst)] = before.len_idx_regs[usize::from(src)];
                     out.vec_len_inc_regs[usize::from(dst)] =
                        before.vec_len_inc_regs[usize::from(src)];
                     out.reg_cover[usize::from(dst)] = before.reg_cover[usize::from(src)];
                  }
                  if before.zero_regs & (1u32 << src) != 0 {
                     out.zero_regs |= 1u32 << dst;
                  }
               },
               Op::Offset { reg, base, offset } if !step.narrow => {
                  out.frame[usize::from(reg)] = before.frame[usize::from(base)].offset(offset);
                  if offset == 0 && before.vec_regs & (1u32 << base) != 0 {
                     out.vec_regs |= 1u32 << reg;
                  }
                  if before.vec_buf_regs & (1u32 << base) != 0 {
                     out.vec_buf_regs |= 1u32 << reg;
                     out.vec_buf_len_off[usize::from(reg)] =
                        before.vec_buf_len_off[usize::from(base)];
                  }
                  if offset == 0 {
                     out.len_idx_regs[usize::from(reg)] = before.len_idx_regs[usize::from(base)];
                  }
                  if offset == 1
                     && let Some(len_off) = before.vec_len_regs[usize::from(base)]
                  {
                     out.vec_len_inc_regs[usize::from(reg)] = Some(len_off);
                  }
               },
               Op::Load {
                  reg,
                  base,
                  offset,
                  size: 8,
               } if isa != Isa::Aarch64 || reg != 31 => {
                  out.frame[usize::from(reg)] = ModalFramePtr::Disjoint;
                  if let ModalFramePtr::Stack(base_off) = before.frame[usize::from(base)]
                     && let Some(slot) = base_off.checked_add(offset)
                  {
                     if before.vec_slots.contains(&slot) {
                        out.vec_regs |= 1u32 << reg;
                     }
                     if before.ptr_tainted_slots.contains(&slot) {
                        out.ptr_tainted_regs |= 1u32 << reg;
                     }
                     if before.len_paired_slots.contains(&slot) {
                        out.len_paired_regs |= 1u32 << reg;
                     }
                     out.reg_cover[usize::from(reg)] =
                        before.slot_cover.get(&slot).copied().unwrap_or(0);
                  } else if before.vec_regs & (1u32 << base) != 0
                     && matches!(offset, 0 | 8 | 16)
                     && let Ok(bit) = u8::try_from(offset / 8)
                  {
                     if zero_vec_offsets & (1u8 << bit) != 0 {
                        if before.vec_empty && before.inc_vec_len.is_none() {
                           out.zero_regs |= 1u32 << reg;
                        }
                        out.vec_len_regs[usize::from(reg)] = Some(offset);
                        out.len_idx_regs[usize::from(reg)] = Some(offset);
                     } else {
                        out.vec_buf_regs |= 1u32 << reg;
                     }
                  }
               },
               Op::Store {
                  value,
                  base,
                  offset,
                  size,
               } => {
                  handled_mem_write = true;
                  if let ModalFramePtr::Stack(base_off) = before.frame[usize::from(base)] {
                     if let Some(slot) = base_off.checked_add(offset) {
                        out.invalidate_slot_range(slot, usize::from(size));
                        if size == 8
                           && let Value::Reg(src) = value
                           && (isa != Isa::Aarch64 || src != 31)
                        {
                           if before.vec_regs & (1u32 << src) != 0 {
                              out.vec_slots.insert(slot);
                           }
                           if before.ptr_tainted_regs & (1u32 << src) != 0 {
                              out.ptr_tainted_slots.insert(slot);
                           }
                           if before.len_paired_regs & (1u32 << src) != 0 {
                              out.len_paired_slots.insert(slot);
                           }
                           if before.reg_cover[usize::from(src)] != 0 {
                              out.slot_cover.insert(slot, before.reg_cover[usize::from(src)]);
                           }
                        }
                     } else {
                        out.vec_slots.clear();
                        out.ptr_tainted_slots.clear();
                        out.len_paired_slots.clear();
                        out.slot_cover.clear();
                     }
                  } else if before.vec_regs & (1u32 << base) != 0
                     && size == 8
                     && matches!(offset, 0 | 8 | 16)
                     && let Ok(bit) = u8::try_from(offset / 8)
                  {
                     if zero_vec_offsets & (1u8 << bit) != 0 {
                        out.vec_empty = false;
                        let is_inc = matches!(
                           value,
                           Value::Reg(src)
                              if (isa != Isa::Aarch64 || src != 31)
                                 && before.vec_len_inc_regs[usize::from(src)] == Some(offset)
                        );
                        if is_inc {
                           out.inc_vec_len = Some(offset);
                        } else if out.inc_vec_len == Some(offset) {
                           out.inc_vec_len = None;
                        }
                     }
                  } else if let Some(len_off) = before.vec_buf_len_off[usize::from(base)]
                     && let Value::Reg(src) = value
                     && (isa != Isa::Aarch64 || src != 31)
                  {
                     record_buf_write(
                        &mut out,
                        len_off,
                        before.ptr_tainted_regs & (1u32 << src) != 0,
                        before.reg_cover[usize::from(src)],
                     );
                  }
               },
               Op::Other if matches!(isa, Isa::X86_64 { .. }) => {
                  use iced_x86::{
                     DecoderOptions,
                     OpKind,
                     Register,
                  };
                  if let Some(code) = ix.image.read(step.at, usize::from(step.len)) {
                     let insn =
                        Decoder::with_ip(64, code, step.at as u64, DecoderOptions::NONE).decode();
                     let is_vec = |r: Register| r.is_xmm() || r.is_ymm();
                     let indexed_buf_len_off = |base_reg: Register, idx_reg: Register| {
                        let base_num = base_reg.is_gpr64().then(|| base_reg.number());
                        let idx_num = idx_reg.is_gpr64().then(|| idx_reg.number());
                        if let (Some(b), Some(i)) = (base_num, idx_num) {
                           if before.vec_buf_regs & (1u32 << b) != 0
                              && let Some(off) = before.len_idx_regs[i]
                           {
                              return Some(off);
                           }
                           if before.vec_buf_regs & (1u32 << i) != 0
                              && let Some(off) = before.len_idx_regs[b]
                           {
                              return Some(off);
                           }
                        }
                        if idx_reg == Register::None
                           && let Some(b) = base_num
                        {
                           return before.vec_buf_len_off[b];
                        }
                        None
                     };
                     match insn.mnemonic() {
                        Mnemonic::Inc
                           if insn.op0_kind() == OpKind::Register
                              && insn.op0_register().is_gpr64() =>
                        {
                           let r = insn.op0_register().number();
                           if let Some(off) = before.vec_len_regs[r] {
                              out.vec_len_inc_regs[r] = Some(off);
                           }
                        },
                        Mnemonic::Shl
                           if insn.op0_kind() == OpKind::Register
                              && insn.op0_register().is_gpr64() =>
                        {
                           let d = insn.op0_register().number();
                           if let Some(off) = before.len_idx_regs[d] {
                              out.len_idx_regs[d] = Some(off);
                           }
                        },
                        Mnemonic::Imul
                           if insn.op0_kind() == OpKind::Register
                              && insn.op0_register().is_gpr64() =>
                        {
                           let d = insn.op0_register().number();
                           let src = if insn.op_count() >= 2
                              && insn.op1_kind() == OpKind::Register
                              && insn.op1_register().is_gpr64()
                           {
                              before.len_idx_regs[insn.op1_register().number()]
                                 .or(before.len_idx_regs[d])
                           } else {
                              before.len_idx_regs[d]
                           };
                           if let Some(off) = src {
                              out.len_idx_regs[d] = Some(off);
                           }
                        },
                        Mnemonic::Add
                           if insn.op0_kind() == OpKind::Register
                              && insn.op1_kind() == OpKind::Register
                              && insn.op0_register().is_gpr64()
                              && insn.op1_register().is_gpr64() =>
                        {
                           let d = insn.op0_register().number();
                           let s = insn.op1_register().number();
                           if let Some(off) = indexed_buf_len_off(
                              insn.op0_register(),
                              insn.op1_register(),
                           ) {
                              out.vec_buf_regs |= 1u32 << d;
                              out.vec_buf_len_off[d] = Some(off);
                           } else if (before.vec_buf_regs & ((1u32 << d) | (1u32 << s))) != 0 {
                              out.vec_buf_regs |= 1u32 << d;
                              out.vec_buf_len_off[d] =
                                 before.vec_buf_len_off[d].or(before.vec_buf_len_off[s]);
                           } else if before.len_idx_regs[d].is_some()
                              && before.len_idx_regs[d] == before.len_idx_regs[s]
                           {
                              out.len_idx_regs[d] = before.len_idx_regs[d];
                           }
                        },
                        Mnemonic::Lea
                           if insn.op0_kind() == OpKind::Register
                              && insn.op0_register().is_gpr64() =>
                        {
                           let d = insn.op0_register().number();
                           if let Some(off) =
                              indexed_buf_len_off(insn.memory_base(), insn.memory_index())
                           {
                              out.vec_buf_regs |= 1u32 << d;
                              out.vec_buf_len_off[d] = Some(off);
                           } else if (insn.memory_base().is_gpr64()
                              && before.vec_buf_regs & (1u32 << insn.memory_base().number()) != 0)
                              || (insn.memory_index().is_gpr64()
                                 && before.vec_buf_regs & (1u32 << insn.memory_index().number())
                                    != 0)
                           {
                              out.vec_buf_regs |= 1u32 << d;
                           } else if insn.memory_displacement64() == 0 {
                              let b_off = insn
                                 .memory_base()
                                 .is_gpr64()
                                 .then(|| before.len_idx_regs[insn.memory_base().number()])
                                 .flatten();
                              let i_off = insn
                                 .memory_index()
                                 .is_gpr64()
                                 .then(|| before.len_idx_regs[insn.memory_index().number()])
                                 .flatten();
                              let matched = match (
                                 insn.memory_base() != Register::None,
                                 insn.memory_index() != Register::None,
                              ) {
                                 (true, true) => b_off.filter(|&bo| i_off == Some(bo)),
                                 (true, false) => b_off,
                                 (false, true) => i_off,
                                 (false, false) => None,
                              };
                              if let Some(off) = matched {
                                 out.len_idx_regs[d] = Some(off);
                              }
                           }
                        },
                        Mnemonic::Mov
                           if insn.op0_kind() == OpKind::Memory
                              && insn.op1_kind() == OpKind::Register
                              && insn.op1_register().is_gpr64() =>
                        {
                           if let Some(len_off) =
                              indexed_buf_len_off(insn.memory_base(), insn.memory_index())
                           {
                              handled_mem_write = true;
                              let src = insn.op1_register().number();
                              record_buf_write(
                                 &mut out,
                                 len_off,
                                 before.ptr_tainted_regs & (1u32 << src) != 0,
                                 before.reg_cover[src],
                              );
                           }
                        },
                        Mnemonic::Movups
                        | Mnemonic::Movaps
                        | Mnemonic::Movdqu
                        | Mnemonic::Movdqa
                        | Mnemonic::Vmovups
                        | Mnemonic::Vmovaps
                        | Mnemonic::Vmovdqu
                        | Mnemonic::Vmovdqa => {
                           if insn.op0_kind() == OpKind::Register && is_vec(insn.op0_register()) {
                              let dst = insn.op0_register().number();
                              if dst < out.vec_cover.len() {
                                 out.vec_cover[dst] = 0;
                                 out.ptr_tainted_vecs &= !(1u32 << dst);
                                 match insn.op1_kind() {
                                    OpKind::Register if is_vec(insn.op1_register()) => {
                                       let src = insn.op1_register().number();
                                       out.vec_cover[dst] =
                                          before.vec_cover.get(src).copied().unwrap_or(0);
                                       if before.ptr_tainted_vecs & (1u32 << src) != 0 {
                                          out.ptr_tainted_vecs |= 1u32 << dst;
                                       }
                                    },
                                    OpKind::Memory
                                       if insn.memory_index() == Register::None
                                          && insn.memory_base().is_gpr64()
                                          && let ModalFramePtr::Stack(base_off) =
                                             before.frame[insn.memory_base().number()]
                                          && let Ok(disp) = isize::try_from(
                                             insn.memory_displacement64().cast_signed(),
                                          )
                                          && let Some(slot) = base_off.checked_add(disp) =>
                                    {
                                       let mut cbits =
                                          before.slot_cover.get(&slot).copied().unwrap_or(0);
                                       let mut pt = before.ptr_tainted_slots.contains(&slot);
                                       if insn.memory_size().size() >= 16
                                          && let Some(hi) = slot.checked_add(8)
                                       {
                                          cbits |=
                                             before.slot_cover.get(&hi).copied().unwrap_or(0);
                                          pt |= before.ptr_tainted_slots.contains(&hi);
                                       }
                                       out.vec_cover[dst] = cbits;
                                       if pt {
                                          out.ptr_tainted_vecs |= 1u32 << dst;
                                       }
                                    },
                                    _ => {},
                                 }
                              }
                           } else if insn.op0_kind() == OpKind::Memory
                              && insn.op1_kind() == OpKind::Register
                              && is_vec(insn.op1_register())
                              && insn.memory_base().is_gpr64()
                           {
                              let src = insn.op1_register().number();
                              let cbits = before.vec_cover.get(src).copied().unwrap_or(0);
                              let pt = before.ptr_tainted_vecs & (1u32 << src) != 0;
                              let base = insn.memory_base().number();
                              if insn.memory_index() == Register::None
                                 && let ModalFramePtr::Stack(base_off) = before.frame[base]
                                 && let Ok(disp) =
                                    isize::try_from(insn.memory_displacement64().cast_signed())
                                 && let Some(slot) = base_off.checked_add(disp)
                              {
                                 handled_mem_write = true;
                                 out.invalidate_slot_range(slot, insn.memory_size().size());
                                 if cbits != 0 {
                                    out.slot_cover.insert(slot, cbits);
                                 }
                                 if pt {
                                    out.ptr_tainted_slots.insert(slot);
                                 }
                              } else if let Some(len_off) =
                                 indexed_buf_len_off(insn.memory_base(), insn.memory_index())
                              {
                                 handled_mem_write = true;
                                 record_buf_write(&mut out, len_off, pt, cbits);
                              }
                           }
                        },
                        _ => {
                           if insn.op0_kind() == OpKind::Register && is_vec(insn.op0_register()) {
                              let dst = insn.op0_register().number();
                              if dst < out.vec_cover.len() {
                                 out.vec_cover[dst] = 0;
                                 out.ptr_tainted_vecs &= !(1u32 << dst);
                              }
                           }
                        },
                     }
                  }
               },
               Op::Other if isa == Isa::Aarch64 => {
                  if let Some(raw) = ix.image.read(step.at, 4) {
                     let word = u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]);
                     if word & 0xFF20_0000 == 0x8B00_0000 {
                        // 64-bit `add xd, xn, xm[, lsl #k]` propagating
                        // `vec_buf_regs`, `vec_buf_len_off`, or `len_idx_regs`.
                        let rd = (word & 0x1F) as usize;
                        let rn = ((word >> 5) & 0x1F) as usize;
                        let rm = ((word >> 16) & 0x1F) as usize;
                        if rd < 31 && rn < 31 && rm < 31 {
                           if before.vec_buf_regs & (1u32 << rn) != 0
                              && let Some(off) = before.len_idx_regs[rm]
                           {
                              out.vec_buf_regs |= 1u32 << rd;
                              out.vec_buf_len_off[rd] = Some(off);
                           } else if before.vec_buf_regs & (1u32 << rm) != 0
                              && let Some(off) = before.len_idx_regs[rn]
                           {
                              out.vec_buf_regs |= 1u32 << rd;
                              out.vec_buf_len_off[rd] = Some(off);
                           } else if before.vec_buf_regs & ((1u32 << rn) | (1u32 << rm)) != 0 {
                              out.vec_buf_regs |= 1u32 << rd;
                              out.vec_buf_len_off[rd] =
                                 before.vec_buf_len_off[rn].or(before.vec_buf_len_off[rm]);
                           } else if before.len_idx_regs[rn].is_some()
                              && before.len_idx_regs[rn] == before.len_idx_regs[rm]
                           {
                              out.len_idx_regs[rd] = before.len_idx_regs[rn];
                           }
                        }
                     } else if word & 0xFFC0_0000 == 0xD340_0000 {
                        // 64-bit `lsl xd, xn, #shift` (`UBFM` where `imms + 1 == immr`).
                        let rd = (word & 0x1F) as usize;
                        let rn = ((word >> 5) & 0x1F) as usize;
                        let ones = (word >> 10) & 0x3F;
                        let rot = (word >> 16) & 0x3F;
                        if rd < 31 && rn < 31 && rot != 0 && ones + 1 == rot {
                           out.len_idx_regs[rd] = before.len_idx_regs[rn];
                        }
                     } else if word & 0xFFE0_FC00 == 0x9B00_7C00 {
                        // 64-bit `mul xd, xn, xm` (`MADD` with `ra == xzr`).
                        let rd = (word & 0x1F) as usize;
                        let rn = ((word >> 5) & 0x1F) as usize;
                        let rm = ((word >> 16) & 0x1F) as usize;
                        if rd < 31 && rn < 31 && rm < 31 {
                           out.len_idx_regs[rd] =
                              before.len_idx_regs[rn].or(before.len_idx_regs[rm]);
                        }
                     } else if ((word >> 25) & 0b0101) == 0b0100 && word & (1 << 26) != 0 {
                        let rt = (word & 0x1F) as usize;
                        let rn = ((word >> 5) & 0x1F) as usize;
                        if word & 0x3B00_0000 == 0x3900_0000 {
                           let scale = word >> 30;
                           let opc = (word >> 22) & 3;
                           let is_store = opc == 0 || (scale == 0 && opc == 2);
                           let size = if scale == 0 && (opc == 2 || opc == 3) {
                              16isize
                           } else {
                              1isize << scale
                           };
                           let off = (((word >> 10) & 0xFFF) as isize) * size;
                           if is_store {
                              if let ModalFramePtr::Stack(base_off) = before.frame[rn]
                                 && let Some(slot) = base_off.checked_add(off)
                              {
                                 handled_mem_write = true;
                                 out.invalidate_slot_range(
                                    slot,
                                    usize::try_from(size).unwrap_or(16),
                                 );
                                 if before.vec_cover[rt] != 0 {
                                    out.slot_cover.insert(slot, before.vec_cover[rt]);
                                 }
                                 if before.ptr_tainted_vecs & (1u32 << rt) != 0 {
                                    out.ptr_tainted_slots.insert(slot);
                                 }
                              } else if let Some(len_off) = before.vec_buf_len_off[rn] {
                                 handled_mem_write = true;
                                 record_buf_write(
                                    &mut out,
                                    len_off,
                                    before.ptr_tainted_vecs & (1u32 << rt) != 0,
                                    before.vec_cover[rt],
                                 );
                              }
                           } else if let ModalFramePtr::Stack(base_off) = before.frame[rn]
                              && let Some(slot) = base_off.checked_add(off)
                           {
                              let mut cbits = before.slot_cover.get(&slot).copied().unwrap_or(0);
                              let mut pt = before.ptr_tainted_slots.contains(&slot);
                              if size >= 16
                                 && let Some(hi) = slot.checked_add(8)
                              {
                                 cbits |= before.slot_cover.get(&hi).copied().unwrap_or(0);
                                 pt |= before.ptr_tainted_slots.contains(&hi);
                              }
                              out.vec_cover[rt] = cbits;
                              if pt {
                                 out.ptr_tainted_vecs |= 1u32 << rt;
                              } else {
                                 out.ptr_tainted_vecs &= !(1u32 << rt);
                              }
                           }
                        }
                     }
                  }
               },
               _ => {},
            }
            if !handled_mem_write {
               match step.mem_write {
                  MemWrite::None => {},
                  MemWrite::Base { base, offset, size } => {
                     if let ModalFramePtr::Stack(base_off) = before.frame[usize::from(base)] {
                        if let Some(slot) = base_off.checked_add(offset) {
                           out.invalidate_slot_range(slot, usize::from(size));
                        } else {
                           out.vec_slots.clear();
                           out.ptr_tainted_slots.clear();
                           out.len_paired_slots.clear();
                           out.slot_cover.clear();
                        }
                     } else if before.frame[usize::from(base)] != ModalFramePtr::Disjoint {
                        out.vec_slots.clear();
                        out.ptr_tainted_slots.clear();
                        out.len_paired_slots.clear();
                        out.slot_cover.clear();
                     }
                  },
                  MemWrite::Unknown => {
                     out.vec_slots.clear();
                     out.ptr_tainted_slots.clear();
                     out.len_paired_slots.clear();
                     out.slot_cover.clear();
                  },
               }
            }
         }
         if let Some((reg, by)) = step.writeback {
            clear_regs(&mut out, 1u32 << reg);
            out.frame[usize::from(reg)] = before.frame[usize::from(reg)].offset(by);
         }
         if is_trap_step(step) {
            continue;
         }
         match step.op {
            Op::Ret => {},
            Op::Jump(target) => {
               if func_range.contains(&target) {
                  let Some(&target_idx) = by_addr.get(&target) else {
                     return false;
                  };
                  changed |= in_states[target_idx].meet_from(&out);
               } else {
                  return false;
               }
            },
            Op::Branch(target) => {
               let pruned = branch_prunes_zero_reg(
                  ix,
                  &steps,
                  idx,
                  before.zero_regs,
                  &branch_targets,
               );
               if pruned != Some(false) && idx + 1 < steps.len() {
                  changed |= in_states[idx + 1].meet_from(&out);
               }
               if pruned != Some(true) {
                  let Some(&target_idx) = by_addr.get(&target) else {
                     return false;
                  };
                  changed |= in_states[target_idx].meet_from(&out);
               }
            },
            _ => {
               if idx + 1 < steps.len() {
                  changed |= in_states[idx + 1].meet_from(&out);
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
   let mut saw_ret = false;
   for (idx, step) in steps.iter().enumerate() {
      if !in_states[idx].reachable || step.op != Op::Ret {
         continue;
      }
      saw_ret = true;
      let st = &in_states[idx];
      if !(st.wrote_key_to_buf
         && st.inc_vec_len.is_some()
         && st.inc_vec_len == st.buf_written_len_off)
      {
         return false;
      }
   }
   saw_ret
}

/// Verifies that `callee` is a pure string-to-`Attrs` parser (`fn(sret, str,
/// len)`) called with the non-empty `"ManaContextMenuKey"` literal: no global
/// reads or extra element inputs, initializes a local `Vec` header (`cap = 0`,
/// non-sentinel), populates that local `Vec` from `str` along every iteration
/// of its token loop (pruning only forward zero-length loop exits), and copies
/// that same local `Vec` into `sret` on every reachable return.
#[expect(
   clippy::too_many_lines,
   reason = "two-pass MUST verification of local-Vec sret copy and token-loop push from the literal key"
)]
fn callee_parses_key_attrs(
   ix: &Index<'_>,
   callee: usize,
   src_arg: u8,
   depth: usize,
   memo: &mut HashMap<(usize, u8, bool), CalleeFlow>,
   active: &mut HashSet<(usize, u8, bool)>,
) -> bool {
   const MAX_FUNC_SIZE: usize = 0x400;
   const MAX_PASSES: usize = 32;
   let Ok(func) = ix.func(callee) else {
      return false;
   };
   if func.size() > MAX_FUNC_SIZE {
      return false;
   }
   let (steps, by_addr) = flatten_unrebased_with_addr_map(ix, &func);
   if steps.is_empty() || steps.iter().any(flow::jumps_away) {
      return false;
   }
   // Reject globals, RIP-relative data, and indirect calls.
   for step in &steps {
      if matches!(step.op, Op::Global { .. } | Op::Addr { .. }) {
         return false;
      }
      if flow::calls(step) && !matches!(step.op, Op::Call(_)) {
         return false;
      }
   }
   let isa = ix.isa;
   let args = [0, 1, 2, 3].map(|index| isa.arg(index));
   let sret = isa.sret();
   let ret = isa.ret();
   let ret2 = second_ret_reg(isa);
   let caller_saved = isa.caller_saved();
   let func_range = func.start..func.end;
   let mut branch_targets = HashSet::new();
   for step in &steps {
      if let Op::Jump(dest) | Op::Branch(dest) = step.op {
         branch_targets.insert(dest);
      }
   }

   let step_transfer = |idx: usize,
                        phase: usize,
                        target_slot: Option<isize>,
                        before: &ParserFlowState,
                        memo: &mut HashMap<(usize, u8, bool), CalleeFlow>,
                        active: &mut HashSet<(usize, u8, bool)>|
    -> (ParserFlowState, usize) {
      let step = &steps[idx];
      let mut out = before.clone();
      let mut next_phase = phase;
      let clear_regs = |st: &mut ParserFlowState, mask: u32| {
         st.sret_regs &= !mask;
         st.tainted_regs &= !mask;
         st.len_regs &= !mask;
         st.zero_byte_regs &= !mask;
         for reg in 0..32usize {
            if mask & (1u32 << reg) != 0 {
               st.exact_vals[reg] = None;
               st.reg_slot[reg] = None;
            }
         }
         clear_modal_frame_regs(&mut st.frame, mask);
      };
      clear_regs(&mut out, step.writes);

      if flow::calls(step) {
         if is_verified_chkstk(ix, &steps, idx) {
            clear_regs(&mut out, chkstk_clobbers(isa));
         } else {
            clear_regs(&mut out, caller_saved);
            out.vec_slot.fill(None);
            let diverges = idx + 1 < steps.len() && is_trap_step(&steps[idx + 1]);
            if !diverges && let Op::Call(child) = step.op {
               let is_ro_leaf = callee_is_read_only_leaf(ix, child);
               let sret_stack_slot = match before.frame[usize::from(sret)] {
                  ModalFramePtr::Stack(slot) => Some(slot),
                  _ => None,
               };
               let eval_res = if target_slot.is_some() {
                  let arg_vals: [Option<u64>; 4] = std::array::from_fn(|i| {
                     args[i].and_then(|r| {
                        if sret_stack_slot.is_some() && r == sret {
                           None
                        } else {
                           before.exact_vals[usize::from(r)]
                        }
                     })
                  });
                  eval_key_slice_helper(ix, child, &arg_vals, sret_stack_slot.is_some())
               } else {
                  None
               };

               if let Some(ev) = eval_res {
                  if let Some(out_slot) = sret_stack_slot
                     && ev.sret_written_end > 0
                  {
                     out.invalidate_stack_range(out_slot, ev.sret_written_end, true);
                     for (w, qword) in ev.sret_qwords.into_iter().enumerate() {
                        if let Some(val) = qword
                           && let Some(slot) = out_slot.checked_add(w.cast_signed() * 8)
                        {
                           out.exact_slots.insert(slot, val);
                        }
                     }
                  }
                  out.exact_vals[usize::from(ret)] = ev.ret;
                  if ev.ret_byte == Some(0) {
                     out.zero_byte_regs |= 1u32 << ret;
                  }
                  if let Some(r2) = ret2 {
                     out.exact_vals[usize::from(r2)] = ev.ret2;
                  }
               } else {
                  if !is_ro_leaf {
                     out.sret_words = [None; 3];
                  }
                  let mut pushed_target = false;
                  if let Some(target_vec_slot) = target_slot
                     && phase == 0
                     && let Some(arg0) = args[0]
                     && before.frame[usize::from(arg0)] == ModalFramePtr::Stack(target_vec_slot)
                  {
                     let mut zero_vec_offsets = 0u8;
                     for bit in 0..3u8 {
                        if let Some(s) = target_vec_slot.checked_add(isize::from(bit) * 8)
                           && before.untouched_zero_slots.contains(&s)
                        {
                           zero_vec_offsets |= 1u8 << bit;
                        }
                     }
                     if zero_vec_offsets != 0 {
                        pushed_target = (1..4u8).any(|k| {
                           args[usize::from(k)].is_some_and(|r| {
                              before.tainted_regs & (1 << r) != 0
                                 || matches!(
                                    before.frame[usize::from(r)],
                                    ModalFramePtr::Stack(s) if before.tainted_slots.contains(&s)
                                 )
                           }) && callee_pushes_key_to_vec(
                              ix,
                              child,
                              k,
                              zero_vec_offsets,
                              depth.saturating_sub(1),
                              memo,
                              active,
                           )
                        });
                     }
                  }
                  if pushed_target {
                     if let Some(vec_slot) = target_slot {
                        out.invalidate_stack_range(vec_slot, 24, false);
                        out.pushed_slots.insert(vec_slot);
                        next_phase = 1;
                     }
                  } else if !is_ro_leaf {
                     out.pushed_slots.clear();
                     out.exact_slots.clear();
                     if target_slot.is_some() {
                        out.untouched_zero_slots.clear();
                     }
                  }
               }

               // Propagate pure MUST taint/length summaries for parsing
               // sub-helpers (e.g. `trim_start`, `split_word`).
               if target_slot.is_some() {
                  let mut ptr_sret_fields = 0u8;
                  let mut len_sret_fields = 0u8;
                  for arg_idx in 0..4u8 {
                     let Some(arg) = args[usize::from(arg_idx)] else {
                        continue;
                     };
                     let tainted = before.tainted_regs & (1 << arg) != 0
                        || matches!(
                           before.frame[usize::from(arg)],
                           ModalFramePtr::Stack(s) if before.tainted_slots.contains(&s)
                        );
                     let is_len = before.len_regs & (1 << arg) != 0
                        || matches!(
                           before.frame[usize::from(arg)],
                           ModalFramePtr::Stack(s) if before.len_slots.contains(&s)
                        );
                     if !tainted && !is_len {
                        continue;
                     }
                     let (child_flow, _) =
                        callee_arg_flow(ix, child, arg_idx, false, depth - 1, memo, active);
                     if tainted {
                        if child_flow.ret {
                           out.tainted_regs |= 1 << ret;
                        }
                        ptr_sret_fields |= child_flow.sret_fields;
                     }
                     if is_len {
                        if child_flow.ret {
                           out.len_regs |= 1 << ret;
                        }
                        if child_flow.ret2
                           && let Some(r2) = ret2
                        {
                           out.len_regs |= 1 << r2;
                        }
                        len_sret_fields |= child_flow.sret_fields;
                     }
                  }
                  if let Some(out_slot) = sret_stack_slot {
                     if ptr_sret_fields != 0 && len_sret_fields != 0 {
                        for bit in 0..7u8 {
                           if ptr_sret_fields & (1 << bit) != 0 {
                              len_sret_fields |= 1 << (bit + 1);
                           }
                        }
                     }
                     for bit in 0..8u8 {
                        if ptr_sret_fields & (1 << bit) != 0
                           && let Some(slot) = out_slot.checked_add(isize::from(bit) * 8)
                        {
                           out.tainted_slots.insert(slot);
                        }
                        if len_sret_fields & (1 << bit) != 0
                           && let Some(slot) = out_slot.checked_add(isize::from(bit) * 8)
                        {
                           out.len_slots.insert(slot);
                        }
                     }
                  }
               }
            } else {
               out.sret_words = [None; 3];
               out.pushed_slots.clear();
               out.exact_slots.clear();
               out.untouched_zero_slots.clear();
            }
         }
      } else {
         let mut handled_mem_write = false;
         match step.op {
            Op::Move { dst, src } if !step.narrow => {
               out.frame[usize::from(dst)] = before.frame[usize::from(src)];
               out.exact_vals[usize::from(dst)] = before.exact_vals[usize::from(src)];
               out.reg_slot[usize::from(dst)] = before.reg_slot[usize::from(src)];
               if before.sret_regs & (1 << src) != 0 {
                  out.sret_regs |= 1 << dst;
               }
               if before.tainted_regs & (1 << src) != 0 {
                  out.tainted_regs |= 1 << dst;
               }
               if before.len_regs & (1 << src) != 0 {
                  out.len_regs |= 1 << dst;
               }
               if before.zero_byte_regs & (1 << src) != 0 {
                  out.zero_byte_regs |= 1 << dst;
               }
            },
            Op::Offset { reg, base, offset } if !step.narrow => {
               out.frame[usize::from(reg)] = before.frame[usize::from(base)].offset(offset);
               if let Some(val) = before.exact_vals[usize::from(base)] {
                  let next = val.wrapping_add(offset.cast_unsigned() as u64);
                  out.exact_vals[usize::from(reg)] = Some(next);
                  if next.trailing_zeros() >= 8 {
                     out.zero_byte_regs |= 1 << reg;
                  }
               }
               if offset == 0 {
                  out.reg_slot[usize::from(reg)] = before.reg_slot[usize::from(base)];
                  if before.sret_regs & (1 << base) != 0 {
                     out.sret_regs |= 1 << reg;
                  }
                  if before.zero_byte_regs & (1 << base) != 0 {
                     out.zero_byte_regs |= 1 << reg;
                  }
               }
               if before.tainted_regs & (1 << base) != 0 {
                  out.tainted_regs |= 1 << reg;
               }
               if before.len_regs & (1 << base) != 0 {
                  out.len_regs |= 1 << reg;
               }
            },
            Op::Imm { reg, value } if !step.narrow => {
               out.frame[usize::from(reg)] = ModalFramePtr::Disjoint;
               out.exact_vals[usize::from(reg)] = Some(value);
               if value.trailing_zeros() >= 8 {
                  out.zero_byte_regs |= 1 << reg;
               }
            },
            Op::Load {
               reg,
               base,
               offset,
               size: 8,
            } => {
               if isa != Isa::Aarch64 || reg != 31 {
                  if let ModalFramePtr::Stack(base_off) = before.frame[usize::from(base)]
                     && let Some(slot) = base_off.checked_add(offset)
                  {
                     out.reg_slot[usize::from(reg)] = Some(slot);
                     if before.tainted_slots.contains(&slot) {
                        out.tainted_regs |= 1 << reg;
                     }
                     if before.len_slots.contains(&slot) {
                        out.len_regs |= 1 << reg;
                     }
                     if let Some(&val) = before.exact_slots.get(&slot) {
                        out.exact_vals[usize::from(reg)] = Some(val);
                        if val.trailing_zeros() >= 8 {
                           out.zero_byte_regs |= 1 << reg;
                        }
                     }
                  }
                  out.frame[usize::from(reg)] = ModalFramePtr::Disjoint;
               }
            },
            Op::LoadPair {
               regs: [first, second],
               base,
               offset,
               size: 8,
            } => {
               for (i, reg) in [first, second].into_iter().enumerate() {
                  if isa == Isa::Aarch64 && reg == 31 {
                     continue;
                  }
                  if let ModalFramePtr::Stack(base_off) = before.frame[usize::from(base)]
                     && let Some(slot) =
                        base_off.checked_add(offset).and_then(|s| s.checked_add(i.cast_signed() * 8))
                  {
                     out.reg_slot[usize::from(reg)] = Some(slot);
                     if before.tainted_slots.contains(&slot) {
                        out.tainted_regs |= 1 << reg;
                     }
                     if before.len_slots.contains(&slot) {
                        out.len_regs |= 1 << reg;
                     }
                     if let Some(&val) = before.exact_slots.get(&slot) {
                        out.exact_vals[usize::from(reg)] = Some(val);
                        if val.trailing_zeros() >= 8 {
                           out.zero_byte_regs |= 1 << reg;
                        }
                     }
                  }
                  out.frame[usize::from(reg)] = ModalFramePtr::Disjoint;
               }
            },
            Op::Store {
               value,
               base,
               offset,
               size,
            } => {
               handled_mem_write = true;
               if let ModalFramePtr::Stack(base_off) = before.frame[usize::from(base)] {
                  if let Some(slot) = base_off.checked_add(offset) {
                     out.invalidate_stack_range(slot, usize::from(size), true);
                     if size == 8 {
                        if matches!(value, Value::Imm(0))
                           || (isa == Isa::Aarch64 && value == Value::Reg(31))
                        {
                           out.init_zero_slots.insert(slot);
                           out.untouched_zero_slots.insert(slot);
                           out.exact_slots.insert(slot, 0);
                        } else if let Value::Imm(v) = value {
                           out.exact_slots.insert(slot, v);
                        } else if let Value::Reg(src) = value {
                           if before.tainted_regs & (1 << src) != 0 {
                              out.tainted_slots.insert(slot);
                           }
                           if before.len_regs & (1 << src) != 0 {
                              out.len_slots.insert(slot);
                           }
                           if let Some(val) = before.exact_vals[usize::from(src)] {
                              out.exact_slots.insert(slot, val);
                           }
                        }
                     }
                  } else {
                     out.invalidate_stack_range(0, usize::MAX, true);
                  }
               } else if before.sret_regs & (1 << base) != 0 {
                  out.invalidate_sret_range(offset, size);
                  if size == 8
                     && matches!(offset, 0 | 8 | 16)
                     && let Value::Reg(src) = value
                     && (isa != Isa::Aarch64 || src != 31)
                     && let Some(src_slot) = before.reg_slot[usize::from(src)]
                  {
                     out.sret_words[(offset / 8).cast_unsigned()] = Some(src_slot);
                  }
               } else {
                  out.sret_words = [None; 3];
                  if before.frame[usize::from(base)] != ModalFramePtr::Disjoint {
                     out.invalidate_stack_range(0, usize::MAX, true);
                  }
               }
            },
            Op::StorePair {
               values: [first, second],
               base,
               offset,
               size,
            } => {
               handled_mem_write = true;
               if let ModalFramePtr::Stack(base_off) = before.frame[usize::from(base)] {
                  if let Some(slot) = base_off.checked_add(offset) {
                     out.invalidate_stack_range(slot, usize::from(size) * 2, true);
                     if size == 8 {
                        for (i, src) in [first, second].into_iter().enumerate() {
                           let Some(target) = slot.checked_add(i.cast_signed() * 8) else {
                              continue;
                           };
                           if isa == Isa::Aarch64 && src == 31 {
                              out.init_zero_slots.insert(target);
                              out.untouched_zero_slots.insert(target);
                              out.exact_slots.insert(target, 0);
                           } else {
                              if before.tainted_regs & (1 << src) != 0 {
                                 out.tainted_slots.insert(target);
                              }
                              if before.len_regs & (1 << src) != 0 {
                                 out.len_slots.insert(target);
                              }
                              if let Some(val) = before.exact_vals[usize::from(src)] {
                                 out.exact_slots.insert(target, val);
                              }
                           }
                        }
                     }
                  } else {
                     out.invalidate_stack_range(0, usize::MAX, true);
                  }
               } else if before.sret_regs & (1 << base) != 0 {
                  out.invalidate_sret_range(offset, size.saturating_mul(2));
                  if size == 8 {
                     for (i, src) in [first, second].into_iter().enumerate() {
                        if isa == Isa::Aarch64 && src == 31 {
                           continue;
                        }
                        if let Some(word_off) = offset.checked_add(i.cast_signed() * 8)
                           && matches!(word_off, 0 | 8 | 16)
                           && let Some(src_slot) = before.reg_slot[usize::from(src)]
                        {
                           out.sret_words[(word_off / 8).cast_unsigned()] = Some(src_slot);
                        }
                     }
                  }
               } else {
                  out.sret_words = [None; 3];
                  if before.frame[usize::from(base)] != ModalFramePtr::Disjoint {
                     out.invalidate_stack_range(0, usize::MAX, true);
                  }
               }
            },
            Op::Other if matches!(isa, Isa::X86_64 { .. }) => {
               if let Some(code) = ix.image.read(step.at, usize::from(step.len)) {
                  use iced_x86::{
                     DecoderOptions,
                     OpKind,
                     Register,
                  };
                  let insn =
                     Decoder::with_ip(64, code, step.at as u64, DecoderOptions::NONE).decode();
                  let is_vec = |r: Register| r.is_xmm() || r.is_ymm();
                  let is_vec_move = matches!(
                     insn.mnemonic(),
                     Mnemonic::Movups
                        | Mnemonic::Movaps
                        | Mnemonic::Movdqu
                        | Mnemonic::Movdqa
                        | Mnemonic::Vmovups
                        | Mnemonic::Vmovaps
                        | Mnemonic::Vmovdqu
                        | Mnemonic::Vmovdqa
                  );
                  if matches!(insn.mnemonic(), Mnemonic::Inc | Mnemonic::Dec)
                     && insn.op0_kind() == OpKind::Register
                     && insn.op0_register().is_gpr64()
                  {
                     let dst = insn.op0_register().number();
                     if before.tainted_regs & (1 << dst) != 0 {
                        out.tainted_regs |= 1 << dst;
                     }
                     if before.len_regs & (1 << dst) != 0 {
                        out.len_regs |= 1 << dst;
                     }
                     if let Some(val) = before.exact_vals[dst] {
                        let next = if insn.mnemonic() == Mnemonic::Inc {
                           val.wrapping_add(1)
                        } else {
                           val.wrapping_sub(1)
                        };
                        out.exact_vals[dst] = Some(next);
                        if next.trailing_zeros() >= 8 {
                           out.zero_byte_regs |= 1 << dst;
                        }
                     }
                  } else if insn.mnemonic() == Mnemonic::Sub
                     && insn.op0_kind() == OpKind::Register
                     && insn.op1_kind() == OpKind::Register
                     && insn.op0_register().is_gpr64()
                     && insn.op1_register().is_gpr64()
                     && insn.op0_register() != insn.op1_register()
                  {
                     let dst = insn.op0_register().number();
                     let src = insn.op1_register().number();
                     if before.len_regs & (1 << dst) != 0 {
                        out.len_regs |= 1 << dst;
                     }
                     if let (Some(a), Some(b)) = (before.exact_vals[dst], before.exact_vals[src]) {
                        let next = a.wrapping_sub(b);
                        out.exact_vals[dst] = Some(next);
                        if next.trailing_zeros() >= 8 {
                           out.zero_byte_regs |= 1 << dst;
                        }
                     }
                  } else if is_vec_move
                     && insn.op0_kind() == OpKind::Register
                     && is_vec(insn.op0_register())
                  {
                     let dst = insn.op0_register().number();
                     if dst < out.vec_slot.len() {
                        out.vec_slot[dst] = match insn.op1_kind() {
                           OpKind::Register if is_vec(insn.op1_register()) => {
                              before.vec_slot.get(insn.op1_register().number()).copied().flatten()
                           },
                           OpKind::Memory
                              if insn.memory_index() == Register::None
                                 && insn.memory_base().is_gpr64()
                                 && let ModalFramePtr::Stack(base_off) =
                                    before.frame[insn.memory_base().number()]
                                 && let Ok(disp) =
                                    isize::try_from(insn.memory_displacement64().cast_signed())
                                 && let Some(slot) = base_off.checked_add(disp)
                                 && let Ok(size) = u8::try_from(insn.memory_size().size()) =>
                           {
                              Some((slot, size))
                           },
                           _ => None,
                        };
                     }
                  } else if is_vec_move
                     && insn.op0_kind() == OpKind::Memory
                     && insn.op1_kind() == OpKind::Register
                     && is_vec(insn.op1_register())
                     && insn.memory_index() == Register::None
                     && insn.memory_base().is_gpr64()
                     && let Ok(disp) = isize::try_from(insn.memory_displacement64().cast_signed())
                     && let Ok(mem_size) = u8::try_from(insn.memory_size().size())
                  {
                     let base = insn.memory_base().number();
                     let src = insn.op1_register().number();
                     if before.sret_regs & (1 << base) != 0 {
                        handled_mem_write = true;
                        out.invalidate_sret_range(disp, mem_size);
                        if mem_size >= 16
                           && matches!(disp, 0 | 8)
                           && let Some((slot, loaded_size)) = before.vec_slot.get(src).copied().flatten()
                           && loaded_size >= 16
                        {
                           let w = (disp / 8).cast_unsigned();
                           out.sret_words[w] = Some(slot);
                           if let Some(hi) = slot.checked_add(8) {
                              out.sret_words[w + 1] = Some(hi);
                           }
                        }
                     } else if let ModalFramePtr::Stack(base_off) = before.frame[base] {
                        handled_mem_write = true;
                        if let Some(slot) = base_off.checked_add(disp) {
                           out.invalidate_stack_range(slot, usize::from(mem_size), true);
                        } else {
                           out.invalidate_stack_range(0, usize::MAX, true);
                        }
                     }
                  } else if insn.op0_kind() == OpKind::Register && is_vec(insn.op0_register()) {
                     let dst = insn.op0_register().number();
                     if dst < out.vec_slot.len() {
                        out.vec_slot[dst] = None;
                     }
                  }
               }
            },
            Op::Other if isa == Isa::Aarch64 => {
               if let Some(raw) = ix.image.read(step.at, 4) {
                  let word = u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]);
                  if word & 0x3B00_0000 == 0x3900_0000 && word & (1 << 26) != 0 {
                     let rt = (word & 0x1F) as usize;
                     let rn = ((word >> 5) & 0x1F) as usize;
                     let scale = word >> 30;
                     let opc = (word >> 22) & 3;
                     let is_store = opc == 0 || (scale == 0 && opc == 2);
                     let size = if scale == 0 && (opc == 2 || opc == 3) {
                        16u8
                     } else {
                        1u8 << scale
                     };
                     let off = isize::try_from((word >> 10) & 0xFFF).unwrap_or(0)
                        * isize::from(size);
                     if is_store {
                        if before.sret_regs & (1 << rn) != 0 {
                           handled_mem_write = true;
                           out.invalidate_sret_range(off, size);
                           if size >= 16
                              && matches!(off, 0 | 8)
                              && let Some((slot, loaded_size)) = before.vec_slot[rt]
                              && loaded_size >= 16
                           {
                              let w = (off / 8).cast_unsigned();
                              out.sret_words[w] = Some(slot);
                              if let Some(hi) = slot.checked_add(8) {
                                 out.sret_words[w + 1] = Some(hi);
                              }
                           }
                        } else if let ModalFramePtr::Stack(base_off) = before.frame[rn] {
                           handled_mem_write = true;
                           if let Some(slot) = base_off.checked_add(off) {
                              out.invalidate_stack_range(slot, usize::from(size), true);
                           } else {
                              out.invalidate_stack_range(0, usize::MAX, true);
                           }
                        }
                     } else if let ModalFramePtr::Stack(base_off) = before.frame[rn] {
                        out.vec_slot[rt] = base_off.checked_add(off).map(|s| (s, size));
                     } else {
                        out.vec_slot[rt] = None;
                     }
                  }
               }
            },
            _ => {},
         }
         if !handled_mem_write {
            match step.mem_write {
               MemWrite::None => {},
               MemWrite::Base { base, offset, size } => {
                  if let ModalFramePtr::Stack(base_off) = before.frame[usize::from(base)] {
                     if let Some(slot) = base_off.checked_add(offset) {
                        out.invalidate_stack_range(slot, usize::from(size), true);
                     } else {
                        out.invalidate_stack_range(0, usize::MAX, true);
                     }
                  } else if before.sret_regs & (1 << base) != 0 {
                     out.invalidate_sret_range(offset, size);
                  } else {
                     out.sret_words = [None; 3];
                     if before.frame[usize::from(base)] != ModalFramePtr::Disjoint {
                        out.invalidate_stack_range(0, usize::MAX, true);
                     }
                  }
               },
               MemWrite::Unknown => {
                  out.sret_words = [None; 3];
                  out.invalidate_stack_range(0, usize::MAX, true);
               },
            }
         }
      }
      if let Some((reg, by)) = step.writeback {
         clear_regs(&mut out, 1u32 << reg);
         out.frame[usize::from(reg)] = before.frame[usize::from(reg)].offset(by);
      }
      (out, next_phase)
   };

   // Pass 1 (full unpruned CFG): prove that every reachable `ret` writes all
   // three 8-byte header words of `sret` (`[0, 8, 16]`) from one unique local
   // `Vec` slot `L` that had at least one zero-initialized header word (and
   // returns `sret` on x86-64).
   let mut full_states = vec![ParserFlowState::unreachable(); steps.len()];
   full_states[0] = ParserFlowState::entry(isa, src_arg);
   let mut converged = false;
   for _ in 0..MAX_PASSES {
      let mut changed = false;
      for (idx, step) in steps.iter().enumerate() {
         if !full_states[idx].reachable {
            continue;
         }
         let before = full_states[idx].clone();
         let (out, _) = step_transfer(idx, 0, None, &before, memo, active);
         if is_trap_step(step) {
            continue;
         }
         match step.op {
            Op::Ret => {},
            Op::Jump(target) => {
               if func_range.contains(&target) {
                  let Some(&target_idx) = by_addr.get(&target) else {
                     return false;
                  };
                  changed |= full_states[target_idx].meet_from(&out);
               } else {
                  return false;
               }
            },
            Op::Branch(target) => {
               let Some(&target_idx) = by_addr.get(&target) else {
                  return false;
               };
               if idx + 1 < steps.len() {
                  changed |= full_states[idx + 1].meet_from(&out);
               }
               changed |= full_states[target_idx].meet_from(&out);
            },
            _ => {
               if idx + 1 < steps.len() {
                  changed |= full_states[idx + 1].meet_from(&out);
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
   let mut ret_slot: Option<isize> = None;
   let mut saw_ret = false;
   for (idx, step) in steps.iter().enumerate() {
      if !full_states[idx].reachable || step.op != Op::Ret {
         continue;
      }
      saw_ret = true;
      let st = &full_states[idx];
      let [Some(w0), Some(w1), Some(w2)] = st.sret_words else {
         return false;
      };
      if w0.checked_add(8) != Some(w1) || w0.checked_add(16) != Some(w2) {
         return false;
      }
      let has_zero_header = [w0, w1, w2]
         .into_iter()
         .any(|s| st.init_zero_slots.contains(&s));
      if !has_zero_header {
         return false;
      }
      if matches!(isa, Isa::X86_64 { .. }) && st.sret_regs & (1 << ret) == 0 {
         return false;
      }
      match ret_slot {
         None => ret_slot = Some(w0),
         Some(prev) if prev != w0 => return false,
         _ => {},
      }
   }
   let Some(target_slot) = ret_slot.filter(|_| saw_ret) else {
      return false;
   };

   // Pass 2 (two-phase CFG with exact concrete evaluation on `PARSER_KEY_BYTES`):
   // Phase 0 = before pushing into `target_slot`; Phase 1 = after pushing.
   // Prune only branches whose tested register value is concretely proven.
   let mut phase_states =
      vec![[ParserFlowState::unreachable(), ParserFlowState::unreachable()]; steps.len()];
   phase_states[0][0] = ParserFlowState::entry(isa, src_arg);
   let mut converged2 = false;
   for _ in 0..MAX_PASSES {
      let mut changed = false;
      for (idx, step) in steps.iter().enumerate() {
         for phase in 0..2usize {
            if !phase_states[idx][phase].reachable {
               continue;
            }
            let before = phase_states[idx][phase].clone();
            let (out, next_phase) =
               step_transfer(idx, phase, Some(target_slot), &before, memo, active);
            if is_trap_step(step) {
               continue;
            }
            match step.op {
               Op::Ret => {},
               Op::Jump(target) => {
                  if func_range.contains(&target) {
                     let Some(&target_idx) = by_addr.get(&target) else {
                        return false;
                     };
                     changed |= phase_states[target_idx][next_phase].meet_from(&out);
                  } else {
                     return false;
                  }
               },
               Op::Branch(target) => {
                  let Some(&target_idx) = by_addr.get(&target) else {
                     return false;
                  };
                  let pruned = branch_prunes_exact_zero(
                     ix,
                     &steps,
                     idx,
                     &before.exact_vals,
                     before.zero_byte_regs,
                     &branch_targets,
                  );
                  if pruned != Some(false) && idx + 1 < steps.len() {
                     changed |= phase_states[idx + 1][next_phase].meet_from(&out);
                  }
                  if pruned != Some(true) {
                     changed |= phase_states[target_idx][next_phase].meet_from(&out);
                  }
               },
               _ => {
                  if idx + 1 < steps.len() {
                     changed |= phase_states[idx + 1][next_phase].meet_from(&out);
                  }
               },
            }
         }
      }
      if !changed {
         converged2 = true;
         break;
      }
   }
   if !converged2 {
      return false;
   }
   let Some(w1) = target_slot.checked_add(8) else {
      return false;
   };
   let Some(w2) = target_slot.checked_add(16) else {
      return false;
   };
   let mut saw_phase1_ret = false;
   for (idx, step) in steps.iter().enumerate() {
      if step.op != Op::Ret {
         continue;
      }
      if phase_states[idx][0].reachable {
         return false;
      }
      if phase_states[idx][1].reachable {
         saw_phase1_ret = true;
         let st = &phase_states[idx][1];
         if !st.pushed_slots.contains(&target_slot)
            || st.sret_words != [Some(target_slot), Some(w1), Some(w2)]
         {
            return false;
         }
         if matches!(isa, Isa::X86_64 { .. }) && st.sret_regs & (1 << ret) == 0 {
            return false;
         }
      }
   }
   saw_phase1_ret
}

/// Forward CFG MUST-taint analysis collecting `(step_index, callee, arg_mask)`
/// edges in `func` where at least one argument carries `"ManaContextMenuKey"`
/// or keyed-element provenance on every reaching path (joining with
/// intersection at branch merges), propagating call results only when
/// `callee_arg_flow` proves the callee carries tainted input provenance to
/// `ret`, `sret`, or a mutated argument slot on every reachable exit.
#[expect(
   clippy::too_many_lines,
   reason = "fixed-point CFG MUST-taint dataflow over registers, frame pointers, and stack slots"
)]
fn context_menu_tainted_calls(
   ix: &Index<'_>,
   func: &Func<'_>,
   seed: KeyTaintSeed,
   summary_memo: &mut HashMap<(usize, u8, bool), CalleeFlow>,
) -> Vec<(usize, usize, u8)> {
   const KEY: &[u8] = b"ManaContextMenuKey";
   const MAX_PASSES: usize = 64;
   const MAX_SUMMARY_DEPTH: usize = 5;
   let (steps, by_addr) = flatten_unrebased_with_addr_map(ix, func);
   if steps.is_empty() || steps.iter().any(flow::jumps_away) {
      return Vec::new();
   }
   let isa = ix.isa;
   let args = [0, 1, 2, 3].map(|index| isa.arg(index));
   let sret = isa.sret();
   let ret = isa.ret();
   let caller_saved = isa.caller_saved();
   let func_range = func.start..func.end;
   let mut in_states = vec![KeyTaintState::unreachable(); steps.len()];
   in_states[0] = KeyTaintState::entry(isa, seed);
   let mut stack_arg_cache: HashMap<usize, Option<isize>> = HashMap::new();

   let mut converged = false;
   for _ in 0..MAX_PASSES {
      let mut changed = false;
      for (idx, step) in steps.iter().enumerate() {
         if !in_states[idx].reachable {
            continue;
         }
         let before = in_states[idx].clone();
         let mut out = before.clone();
         out.tainted_regs &= !step.writes;
         out.key_lit_regs &= !step.writes;
         out.non_sentinel_regs &= !step.writes;
         clear_modal_frame_regs(&mut out.frame, step.writes);
         for (reg, slot) in out.imms.iter_mut().enumerate() {
            if step.writes & (1 << reg) != 0 {
               *slot = None;
            }
         }

         if flow::calls(step) {
            if is_verified_chkstk(ix, &steps, idx) {
               let clobbers = chkstk_clobbers(isa);
               out.tainted_regs &= !clobbers;
               out.key_lit_regs &= !clobbers;
               out.non_sentinel_regs &= !clobbers;
               clear_modal_frame_regs(&mut out.frame, clobbers);
               for (reg, slot) in out.imms.iter_mut().enumerate() {
                  if clobbers & (1 << reg) != 0 {
                     *slot = None;
                  }
               }
               if let ModalFramePtr::Stack(sp_off) = before.frame[usize::from(isa.sp())] {
                  out.tainted_slots.retain(|&slot| slot >= sp_off);
                  out.non_sentinel_slots.retain(|&slot| slot >= sp_off);
               } else {
                  out.tainted_slots.clear();
                  out.non_sentinel_slots.clear();
               }
            } else {
               let mut arg_mask = 0u8;
               let mut call_exposed = BTreeSet::new();
               let mut call_may_alias = false;
               for (arg_idx, arg) in args.iter().enumerate() {
                  if let Some(arg) = arg {
                     if before.reg_tainted(*arg) {
                        arg_mask |= 1 << arg_idx;
                     }
                     match before.frame[usize::from(*arg)] {
                        ModalFramePtr::Stack(escaped) => {
                           call_exposed.insert(escaped);
                        },
                        ModalFramePtr::Disjoint => {},
                        ModalFramePtr::MayAliasStack | ModalFramePtr::Unset => {
                           call_may_alias = true;
                        },
                     }
                  }
               }
               match before.frame[usize::from(sret)] {
                  ModalFramePtr::Stack(escaped) => {
                     call_exposed.insert(escaped);
                  },
                  ModalFramePtr::Disjoint => {},
                  ModalFramePtr::MayAliasStack | ModalFramePtr::Unset => {
                     call_may_alias = true;
                  },
               }
               // Clear any spill below the callee's safe stack floor or exposed
               // by address BEFORE applying proven MUST output effects.
               if !out.tainted_slots.is_empty() || !out.non_sentinel_slots.is_empty() {
                  if let ModalFramePtr::Stack(sp_off) = before.frame[usize::from(isa.sp())] {
                     let home = if matches!(isa, Isa::X86_64 { win64: true }) {
                        0x20
                     } else {
                        0
                     };
                     let min_safe = match step.op {
                        Op::Call(callee) => {
                           (*stack_arg_cache
                              .entry(callee)
                              .or_insert_with(|| callee_stack_arg_bytes(ix, callee)))
                           .and_then(|arg_bytes| sp_off.checked_add(home)?.checked_add(arg_bytes))
                        },
                        _ => None,
                     };
                     if let Some(min_safe) = min_safe {
                        out.tainted_slots.retain(|&slot| slot >= min_safe);
                        out.non_sentinel_slots.retain(|&slot| slot >= min_safe);
                     } else {
                        out.tainted_slots.clear();
                        out.non_sentinel_slots.clear();
                     }
                  } else {
                     out.tainted_slots.clear();
                     out.non_sentinel_slots.clear();
                  }
               }
               if out.all_stack_escaped || call_may_alias {
                  out.tainted_slots.clear();
                  out.non_sentinel_slots.clear();
               } else {
                  if !out.escaped_slots.is_empty() {
                     out.tainted_slots
                        .retain(|&slot| !modal_slot_escaped(&out.escaped_slots, slot));
                     out.non_sentinel_slots
                        .retain(|&slot| !modal_slot_escaped(&out.escaped_slots, slot));
                  }
                  if !call_exposed.is_empty() {
                     out.tainted_slots
                        .retain(|&slot| !modal_slot_escaped(&call_exposed, slot));
                     out.non_sentinel_slots
                        .retain(|&slot| !modal_slot_escaped(&call_exposed, slot));
                  }
               }
               out.tainted_regs &= !caller_saved;
               out.key_lit_regs &= !caller_saved;
               out.non_sentinel_regs &= !caller_saved;
               for (reg, slot) in out.frame.iter_mut().enumerate() {
                  if caller_saved & (1 << reg) != 0 {
                     *slot = ModalFramePtr::Disjoint;
                  }
               }
               for (reg, slot) in out.imms.iter_mut().enumerate() {
                  if caller_saved & (1 << reg) != 0 {
                     *slot = None;
                  }
               }
               let mut effect = CalleeFlow::NONE;
               if arg_mask != 0
                  && let Op::Call(callee) = step.op
               {
                  let mut active = HashSet::new();
                  for arg_idx in 0..4u8 {
                     if arg_mask & (1 << arg_idx) != 0
                        && let Some(arg) = args[usize::from(arg_idx)]
                     {
                        let non_sent = before.reg_non_sentinel(arg);
                        let (mut flow, _) = callee_arg_flow(
                           ix,
                           callee,
                           arg_idx,
                           non_sent,
                           MAX_SUMMARY_DEPTH,
                           summary_memo,
                           &mut active,
                        );
                        if flow.sret_fields == 0
                           && matches!(seed, KeyTaintSeed::KeyString)
                           && before.key_lit_regs & (1 << arg) != 0
                           && matches!(before.frame[usize::from(sret)], ModalFramePtr::Stack(_))
                           && usize::from(arg_idx) + 1 < args.len()
                           && args[usize::from(arg_idx) + 1].is_some_and(|len_reg| {
                              before.imms[usize::from(len_reg)] == Some(KEY.len() as u64)
                           })
                           && callee_parses_key_attrs(
                              ix,
                              callee,
                              arg_idx,
                              MAX_SUMMARY_DEPTH,
                              summary_memo,
                              &mut active,
                           )
                        {
                           flow.sret_fields |= 1;
                           flow.sret_non_sentinel = true;
                           if matches!(isa, Isa::X86_64 { .. }) {
                              flow.ret = true;
                           }
                        }
                        effect = effect.union(flow);
                     }
                  }
               }
               if effect.ret {
                  out.tainted_regs |= 1 << ret;
               }
               if effect.sret_fields != 0
                  && let ModalFramePtr::Stack(out_slot) = before.frame[usize::from(sret)]
               {
                  for bit in 0..8u8 {
                     if effect.sret_fields & (1 << bit) != 0
                        && let Some(slot) = out_slot.checked_add(isize::from(bit) * 8)
                     {
                        out.tainted_slots.insert(slot);
                     }
                  }
                  if effect.sret_non_sentinel {
                     out.non_sentinel_slots.insert(out_slot);
                  }
               }
               if effect.ret
                  && effect.sret_fields != 0
                  && matches!(before.frame[usize::from(sret)], ModalFramePtr::Stack(_))
               {
                  out.frame[usize::from(ret)] = before.frame[usize::from(sret)];
               } else if !call_exposed.is_empty() || out.all_stack_escaped || call_may_alias {
                  out.frame[usize::from(ret)] = ModalFramePtr::MayAliasStack;
               }
               for (arg_idx, arg) in args.iter().enumerate() {
                  let fields = effect.mut_fields[arg_idx];
                  if fields != 0
                     && let Some(arg) = arg
                     && let ModalFramePtr::Stack(base_slot) = before.frame[usize::from(*arg)]
                  {
                     for bit in 0..8u8 {
                        if fields & (1u8 << bit) != 0
                           && let Some(slot) = base_slot.checked_add(isize::from(bit) * 8)
                        {
                           out.tainted_slots.insert(slot);
                        }
                     }
                  }
               }
            }
         } else {
            let mut handled_mem_write = false;
            match step.op {
               Op::Addr { reg, target } => {
                  out.frame[usize::from(reg)] = ModalFramePtr::Disjoint;
                  if matches!(seed, KeyTaintSeed::KeyString)
                     && ix.image.read(target, KEY.len()) == Some(KEY)
                  {
                     out.tainted_regs |= 1 << reg;
                     out.key_lit_regs |= 1 << reg;
                  }
               },
               Op::Imm { reg, value } if !step.narrow => {
                  out.frame[usize::from(reg)] = ModalFramePtr::Disjoint;
                  out.imms[usize::from(reg)] = Some(value);
               },
               Op::Move { dst, src } => {
                  out.imms[usize::from(dst)] = before.imms[usize::from(src)];
                  if !step.narrow {
                     out.frame[usize::from(dst)] = before.frame[usize::from(src)];
                     if before.reg_tainted(src) {
                        out.tainted_regs |= 1 << dst;
                     } else {
                        out.tainted_regs &= !(1 << dst);
                     }
                     if before.key_lit_regs & (1 << src) != 0 {
                        out.key_lit_regs |= 1 << dst;
                     }
                     if before.reg_non_sentinel(src) {
                        out.non_sentinel_regs |= 1 << dst;
                     }
                  }
               },
               Op::Offset { reg, base, offset } if !step.narrow => {
                  out.frame[usize::from(reg)] = before.frame[usize::from(base)].offset(offset);
                  if before.tainted_regs & (1 << base) != 0 {
                     out.tainted_regs |= 1 << reg;
                  }
                  if offset == 0 {
                     if before.key_lit_regs & (1 << base) != 0 {
                        out.key_lit_regs |= 1 << reg;
                     }
                     if before.non_sentinel_regs & (1 << base) != 0 {
                        out.non_sentinel_regs |= 1 << reg;
                     }
                  }
               },
               Op::Other
                  if matches!(isa, Isa::X86_64 { .. })
                     && matches!(step.native, Native::X86(Mnemonic::Movsb)) =>
               {
                  // x86-64 `rep movsb [rdi], [rsi]` copies a large struct by
                  // value (e.g. `Stateful<Div>`).
                  if let Some(code) = ix.image.read(step.at, usize::from(step.len))
                     && Decoder::with_ip(64, code, step.at as u64, 0)
                        .decode()
                        .has_rep_prefix()
                  {
                     const RCX: usize = 1;
                     const RSI: Reg = 6;
                     const RDI: usize = 7;
                     match before.frame[RDI] {
                        ModalFramePtr::Stack(dst_slot) => {
                           handled_mem_write = true;
                           if let Some(len) =
                              before.imms[RCX].and_then(|v| usize::try_from(v).ok())
                           {
                              if len > 0 {
                                 out.invalidate_slot_range(dst_slot, len);
                                 if before.reg_tainted(RSI) {
                                    out.tainted_slots.insert(dst_slot);
                                 }
                                 if before.reg_non_sentinel(RSI) {
                                    out.non_sentinel_slots.insert(dst_slot);
                                 }
                              }
                           } else {
                              out.tainted_slots.clear();
                              out.non_sentinel_slots.clear();
                           }
                        },
                        ModalFramePtr::Disjoint => {
                           handled_mem_write = true;
                        },
                        ModalFramePtr::MayAliasStack | ModalFramePtr::Unset => {},
                     }
                  }
               },
               Op::Store {
                  value,
                  base,
                  offset,
                  size,
               } => {
                  handled_mem_write = true;
                  if let Value::Reg(src) = value
                     && (isa != Isa::Aarch64 || src != 31)
                     && !matches!(before.frame[usize::from(base)], ModalFramePtr::Stack(_))
                  {
                     match before.frame[usize::from(src)] {
                        ModalFramePtr::Stack(escaped) => {
                           out.escaped_slots.insert(escaped);
                        },
                        ModalFramePtr::Disjoint => {},
                        ModalFramePtr::MayAliasStack | ModalFramePtr::Unset => {
                           out.all_stack_escaped = true;
                        },
                     }
                  }
                  match before.frame[usize::from(base)] {
                     ModalFramePtr::Stack(base_off) => {
                        if let Some(slot) = base_off.checked_add(offset) {
                           out.invalidate_slot_range(slot, usize::from(size));
                           if size == 8
                              && let Value::Reg(src) = value
                              && (isa != Isa::Aarch64 || src != 31)
                           {
                              if before.reg_tainted(src) {
                                 out.tainted_slots.insert(slot);
                              }
                              if before.reg_non_sentinel(src) {
                                 out.non_sentinel_slots.insert(slot);
                              }
                           }
                        } else {
                           out.tainted_slots.clear();
                           out.non_sentinel_slots.clear();
                        }
                     },
                     ModalFramePtr::Disjoint => {},
                     ModalFramePtr::MayAliasStack | ModalFramePtr::Unset => {
                        out.tainted_slots.clear();
                        out.non_sentinel_slots.clear();
                     },
                  }
               },
               Op::StorePair {
                  values: [first, second],
                  base,
                  offset,
                  size,
               } => {
                  handled_mem_write = true;
                  if !matches!(before.frame[usize::from(base)], ModalFramePtr::Stack(_)) {
                     for src in [first, second] {
                        if isa == Isa::Aarch64 && src == 31 {
                           continue;
                        }
                        match before.frame[usize::from(src)] {
                           ModalFramePtr::Stack(escaped) => {
                              out.escaped_slots.insert(escaped);
                           },
                           ModalFramePtr::Disjoint => {},
                           ModalFramePtr::MayAliasStack | ModalFramePtr::Unset => {
                              out.all_stack_escaped = true;
                           },
                        }
                     }
                  }
                  match before.frame[usize::from(base)] {
                     ModalFramePtr::Stack(base_off) => {
                        if let Some(slot) = base_off.checked_add(offset) {
                           out.invalidate_slot_range(slot, usize::from(size) * 2);
                           if size == 8 {
                              if before.reg_tainted(first) {
                                 out.tainted_slots.insert(slot);
                              }
                              if before.reg_non_sentinel(first) {
                                 out.non_sentinel_slots.insert(slot);
                              }
                              if let Some(hi) = slot.checked_add(8) {
                                 if before.reg_tainted(second) {
                                    out.tainted_slots.insert(hi);
                                 }
                                 if before.reg_non_sentinel(second) {
                                    out.non_sentinel_slots.insert(hi);
                                 }
                              }
                           }
                        } else {
                           out.tainted_slots.clear();
                           out.non_sentinel_slots.clear();
                        }
                     },
                     ModalFramePtr::Disjoint => {},
                     ModalFramePtr::MayAliasStack | ModalFramePtr::Unset => {
                        out.tainted_slots.clear();
                        out.non_sentinel_slots.clear();
                     },
                  }
               },
               Op::Load {
                  reg,
                  base,
                  offset,
                  size: 8,
               } => {
                  if isa != Isa::Aarch64 || reg != 31 {
                     let (tainted, non_sent) = match before.frame[usize::from(base)] {
                        ModalFramePtr::Stack(base_off) => {
                           base_off.checked_add(offset).map_or((false, false), |slot| {
                              (
                                 before.tainted_slots.contains(&slot),
                                 before.non_sentinel_slots.contains(&slot),
                              )
                           })
                        },
                        _ => {
                           (
                              offset == 0 && before.tainted_regs & (1 << base) != 0,
                              offset == 0 && before.non_sentinel_regs & (1 << base) != 0,
                           )
                        },
                     };
                     if tainted {
                        out.tainted_regs |= 1 << reg;
                     } else {
                        out.tainted_regs &= !(1 << reg);
                     }
                     if non_sent {
                        out.non_sentinel_regs |= 1 << reg;
                     }
                     out.frame[usize::from(reg)] = ModalFramePtr::Disjoint;
                  }
               },
               Op::LoadPair {
                  regs: [first, second],
                  base,
                  offset,
                  size: 8,
               } => {
                  if let ModalFramePtr::Stack(base_off) = before.frame[usize::from(base)]
                     && let Some(slot) = base_off.checked_add(offset)
                  {
                     if isa != Isa::Aarch64 || first != 31 {
                        if before.tainted_slots.contains(&slot) {
                           out.tainted_regs |= 1 << first;
                        } else {
                           out.tainted_regs &= !(1 << first);
                        }
                        if before.non_sentinel_slots.contains(&slot) {
                           out.non_sentinel_regs |= 1 << first;
                        }
                        out.frame[usize::from(first)] = ModalFramePtr::Disjoint;
                     }
                     if (isa != Isa::Aarch64 || second != 31)
                        && let Some(hi) = slot.checked_add(8)
                     {
                        if before.tainted_slots.contains(&hi) {
                           out.tainted_regs |= 1 << second;
                        } else {
                           out.tainted_regs &= !(1 << second);
                        }
                        if before.non_sentinel_slots.contains(&hi) {
                           out.non_sentinel_regs |= 1 << second;
                        }
                        out.frame[usize::from(second)] = ModalFramePtr::Disjoint;
                     }
                  }
               },
               _ => {},
            }
            if !handled_mem_write {
               match step.mem_write {
                  MemWrite::None => {
                     if let Op::Atomic { base, .. } = step.op
                        && before.frame[usize::from(base)] != ModalFramePtr::Disjoint
                     {
                        out.tainted_slots.clear();
                        out.non_sentinel_slots.clear();
                     }
                  },
                  MemWrite::Base { base, offset, size } => {
                     match before.frame[usize::from(base)] {
                        ModalFramePtr::Stack(base_off) => {
                           if let Some(slot) = base_off.checked_add(offset) {
                              out.invalidate_slot_range(slot, usize::from(size));
                           } else {
                              out.tainted_slots.clear();
                              out.non_sentinel_slots.clear();
                           }
                        },
                        ModalFramePtr::Disjoint => {},
                        ModalFramePtr::MayAliasStack | ModalFramePtr::Unset => {
                           out.tainted_slots.clear();
                           out.non_sentinel_slots.clear();
                        },
                     }
                  },
                  MemWrite::Unknown => {
                     out.tainted_slots.clear();
                     out.non_sentinel_slots.clear();
                  },
               }
            }
         }
         if let Some((reg, by)) = step.writeback {
            out.tainted_regs &= !(1 << reg);
            out.key_lit_regs &= !(1 << reg);
            out.non_sentinel_regs &= !(1 << reg);
            out.frame[usize::from(reg)] = before.frame[usize::from(reg)].offset(by);
            out.imms[usize::from(reg)] = None;
         }
         if is_trap_step(step) {
            continue;
         }
         match step.op {
            Op::Branch(target) => {
               if idx + 1 < steps.len() {
                  changed |= in_states[idx + 1].meet_from(&out);
               }
               let Some(&target_idx) = by_addr.get(&target) else {
                  return Vec::new();
               };
               changed |= in_states[target_idx].meet_from(&out);
            },
            Op::Jump(target) => {
               if func_range.contains(&target) {
                  let Some(&target_idx) = by_addr.get(&target) else {
                     return Vec::new();
                  };
                  changed |= in_states[target_idx].meet_from(&out);
               }
            },
            Op::Ret => {},
            _ => {
               if idx + 1 < steps.len() {
                  changed |= in_states[idx + 1].meet_from(&out);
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
      return Vec::new();
   }
   let mut out = Vec::new();
   for (idx, step) in steps.iter().enumerate() {
      if !in_states[idx].reachable {
         continue;
      }
      let callee = match step.op {
         Op::Call(callee) => callee,
         Op::Jump(callee) if !func_range.contains(&callee) => callee,
         _ => continue,
      };
      let mut arg_mask = 0u8;
      for (arg_idx, arg) in args.iter().enumerate() {
         if let Some(arg) = arg
            && in_states[idx].reg_tainted(*arg)
         {
            arg_mask |= 1 << arg_idx;
         }
      }
      if arg_mask != 0 {
         out.push((idx, callee, arg_mask));
      }
   }
   out
}

/// Decodes `MouseButton::Right` from Mana's `ManaContextMenuKey` context-menu
/// wrappers, carrying keyed-element provenance through every helper hop so
/// unrelated listeners on other elements in a helper cannot supply the tag.
/// Returns `Some(tag)` only when at least one keyed right-click path decodes
/// and every decoded path agrees on one unique tag.
fn context_menu_right_tag(
   ix: &Index<'_>,
   mouse_down_listeners: usize,
   button_offset: usize,
   outlined: bool,
) -> Option<u8> {
   const ROOT_CAP: usize = 0x400;
   const HELPER_CAP: usize = 0x800;
   const LEVELS: usize = 3;
   let roots = ix
      .text(b"ManaContextMenuKey")
      .into_iter()
      .flat_map(|hit| ix.loaders(hit..hit + 1))
      .filter(|func| func.size() <= ROOT_CAP)
      .map(|func| func.start)
      .collect::<BTreeSet<_>>();
   let mut tags = BTreeSet::new();
   let mut summary_memo = HashMap::new();
   for root in roots {
      let Ok(root_fn) = ix.func(root) else {
         continue;
      };
      let mut frontier =
         context_menu_tainted_calls(ix, &root_fn, KeyTaintSeed::KeyString, &mut summary_memo)
            .into_iter()
            .map(|(index, callee, arg_mask)| {
               (
                  vec![CallEdge {
                     caller: root,
                     index,
                     callee,
                  }],
                  arg_mask,
               )
            })
            .collect::<Vec<_>>();
      for _ in 0..LEVELS {
         let mut next = Vec::new();
         for (path, tainted_args) in frontier {
            let Some(&last) = path.last() else {
               continue;
            };
            let Ok(func) = ix.func(last.callee) else {
               continue;
            };
            if func.size() > HELPER_CAP {
               continue;
            }
            if tainted_args & (1 << 0) != 0
               && is_mouse_down_setter(ix, &func, mouse_down_listeners, button_offset, outlined)
            {
               let tag = resolve_path_button_tag(ix, &path, button_offset)?;
               tags.insert(tag);
               if tags.len() > 1 {
                  return None;
               }
               continue;
            }
            for (index, child, child_mask) in context_menu_tainted_calls(
               ix,
               &func,
               KeyTaintSeed::EntryArgs(tainted_args),
               &mut summary_memo,
            ) {
               if path
                  .iter()
                  .any(|edge| edge.caller == child || edge.callee == child)
               {
                  continue;
               }
               let mut deeper = path.clone();
               deeper.push(CallEdge {
                  caller: last.callee,
                  index,
                  callee: child,
               });
               next.push((deeper, child_mask));
            }
         }
         frontier = next;
      }
   }
   (tags.len() == 1).then(|| tags.into_iter().next()).flatten()
}

/// Resolves the `MouseButton::Left` tag from backdrop evidence and scroll
/// fallback, rejecting conflicts or `left == right`.
fn resolve_left_button_tag(
   route: &BackdropRoute,
   scroll_left: Option<u8>,
   right: u8,
) -> Option<u8> {
   let left = match route {
      BackdropRoute::Backdrop(Some(tags)) => {
         let backdrop_left = match tags.len() {
            1 => tags.iter().copied().next().filter(|&tag| tag != right),
            2 if tags.contains(&right) => tags.iter().copied().find(|&tag| tag != right),
            _ => None,
         }?;
         if let Some(scroll) = scroll_left
            && scroll != backdrop_left
         {
            return None;
         }
         backdrop_left
      },
      BackdropRoute::Backdrop(None) | BackdropRoute::Bypassed => scroll_left?,
   };
   (right != left).then_some(left)
}

/// Decodes `MouseButton::Left` and `MouseButton::Right` discriminants.
/// `right` is anchored semantically to Mana's `ManaContextMenuKey` right-click
/// context-menu handlers; `left` is the sole non-right tag registered on the
/// overlay `backdrop` (which listens to `{Left}` or `{Left, Right}`), or
/// `scroll::mouse_move`'s `left` fallback when backdrop tags are unavailable.
fn decode_mouse_buttons(
   ix: &Index<'_>,
   mouse_down_listeners: usize,
   button_offset: usize,
   route: &BackdropRoute,
   outlined: bool,
) -> Option<MouseButtonLayout> {
   let right = context_menu_right_tag(ix, mouse_down_listeners, button_offset, outlined)?;
   let scroll_left = super::scroll::mouse_move(ix).ok().and_then(|m| m.left);
   let left = resolve_left_button_tag(route, scroll_left, right)?;
   Some(MouseButtonLayout {
      offset: button_offset,
      left,
      right,
   })
}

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
            && passes_window(ix, caller, notify)
      })
      .into_iter()
      .map(|caller| caller.start)
      .collect::<Vec<_>>();
   one("animation_frame", &frames)
}

/// Whether `func` hands its own first argument, the window, on to `notify`.
/// Build 2383 adds a sibling taking the entity id first and the window third.
fn passes_window(ix: &Index<'_>, func: &Func<'_>, notify: usize) -> bool {
   let Some(window) = ix.isa.arg(0) else {
      return false;
   };
   let mut passes = false;
   flow::follow(ix.isa, &func.steps(), window, |step, holds| {
      passes |= matches!(step.op, Op::Call(to) | Op::Jump(to) if to == notify) && holds(window);
   });
   passes
}

/// Whether `start` is `on_next_frame_notify`: it boxes a 12-byte closure
/// (`alloc(12, 4)`) and calls through a pointer.
pub(super) fn notifies(ix: &Index<'_>, start: usize) -> bool {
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
      rdata: Option<(usize, &'a [u8])>,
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
      let mut segments = vec![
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
      ];
      if let Some((addr, bytes)) = rdata {
         segments.push(Segment {
            addr,
            bytes: Cow::Borrowed(bytes),
            executable: false,
            writable: false,
         });
      }
      Image {
         path: String::new(),
         format: Format::Pe,
         build_id: None,
         segments,
         eh_frame_hdr: None,
         arm_exidx: None,
         pdata,
         pointer_width: 8,
         function_starts: None,
         data_hits: DataHits::default(),
      }
   }

   fn mk_step(at: usize, len: u8, op: Op, writes: u32, native: Native) -> Step {
      Step {
         at,
         len,
         op,
         writeback: None,
         writes,
         mem_write: MemWrite::None,
         narrow: false,
         native,
      }
   }

   #[test]
   fn dominates_hovered_rejects_bypass_and_accepts_dominating_guard() {
      let win64 = Isa::X86_64 { win64: true };
      let event = win64.arg(1).unwrap();
      let range = 0x1000..0x1020;

      // Dominating compare: entry -> cmp -> jne exit -> hovered.
      let dom_steps = [
         mk_step(
            0x1000,
            4,
            Op::CmpMem {
               base:   event,
               offset: 0x10,
               size:   1,
               value:  2,
            },
            0,
            Native::X86(Mnemonic::Cmp),
         ),
         mk_step(0x1004, 2, Op::Branch(0x1010), 0, Native::X86(Mnemonic::Jne)),
         mk_step(0x1006, 5, Op::Call(0x5000), 0, Native::X86(Mnemonic::Call)),
         mk_step(0x1010, 1, Op::Ret, 0, Native::X86(Mnemonic::Ret)),
      ];
      let by_addr: HashMap<usize, usize> =
         dom_steps.iter().enumerate().map(|(i, s)| (s.at, i)).collect();
      let cfg = WrapperCfg {
         steps:       &dom_steps,
         by_addr:     &by_addr,
         range:       &range,
         hovered_idx: 2,
      };
      let mut pdata_buf = Vec::new();
      let dummy_code = [0xC3u8; 0x20];
      let dummy_img = pe64_image(0, &dummy_code, &[], None, &mut pdata_buf);
      let ix = Index::new(&dummy_img, win64);
      let mut counts = HashMap::new();
      count_wrapper_button_tags(&ix, &cfg, event, 0x10, &mut counts);
      assert_eq!(counts.get(&2), Some(&1));

      // Bypassing branch jumps directly to hovered before the button compare.
      let bypass_steps = [
         mk_step(0x1000, 2, Op::Branch(0x1008), 0, Native::X86(Mnemonic::Je)),
         mk_step(
            0x1002,
            4,
            Op::CmpMem {
               base:   event,
               offset: 0x10,
               size:   1,
               value:  2,
            },
            0,
            Native::X86(Mnemonic::Cmp),
         ),
         mk_step(0x1006, 2, Op::Branch(0x1010), 0, Native::X86(Mnemonic::Jne)),
         mk_step(0x1008, 5, Op::Call(0x5000), 0, Native::X86(Mnemonic::Call)),
         mk_step(0x1010, 1, Op::Ret, 0, Native::X86(Mnemonic::Ret)),
      ];
      let by_addr: HashMap<usize, usize> =
         bypass_steps.iter().enumerate().map(|(i, s)| (s.at, i)).collect();
      let cfg = WrapperCfg {
         steps:       &bypass_steps,
         by_addr:     &by_addr,
         range:       &range,
         hovered_idx: 3,
      };
      let mut counts = HashMap::new();
      count_wrapper_button_tags(&ix, &cfg, event, 0x10, &mut counts);
      assert!(counts.is_empty());
   }

   #[test]
   fn dominates_hovered_rejects_arm64_cbz_bypass() {
      let range = 0x1000..0x1020;
      let arm64 = Isa::Aarch64;
      let arm_event = arm64.arg(1).unwrap();
      let arm_bypass = [
         mk_step(
            0x1000,
            4,
            Op::Branch(0x100C),
            0,
            Native::Arm64(Insn::Cbz {
               rt:      2,
               nonzero: false,
               target:  0x100C,
            }),
         ),
         mk_step(
            0x1004,
            4,
            Op::Load {
               reg:    8,
               base:   arm_event,
               offset: 0x10,
               size:   1,
            },
            1 << 8,
            Native::Arm64(Insn::Other(0)),
         ),
         mk_step(
            0x1008,
            4,
            Op::Branch(0x1010),
            0,
            Native::Arm64(Insn::Cbz {
               rt:      8,
               nonzero: true,
               target:  0x1010,
            }),
         ),
         mk_step(
            0x100C,
            4,
            Op::Call(0x5000),
            0,
            Native::Arm64(Insn::Bl { target: 0x5000 }),
         ),
         mk_step(0x1010, 4, Op::Ret, 0, Native::Arm64(Insn::Ret)),
      ];
      let by_addr: HashMap<usize, usize> =
         arm_bypass.iter().enumerate().map(|(i, s)| (s.at, i)).collect();
      let cfg = WrapperCfg {
         steps:       &arm_bypass,
         by_addr:     &by_addr,
         range:       &range,
         hovered_idx: 3,
      };
      let mut pdata_buf = Vec::new();
      let dummy_code = [0u8; 0x20];
      let dummy_img = pe64_image(0, &dummy_code, &[], None, &mut pdata_buf);
      let ix = Index::new(&dummy_img, arm64);
      let mut counts = HashMap::new();
      count_wrapper_button_tags(&ix, &cfg, arm_event, 0x10, &mut counts);
      assert!(counts.is_empty());
   }

   #[test]
   fn wrapper_compares_captured_button_rejects_masked_byte_and_accepts_partial_eq() {
      let win64 = Isa::X86_64 { win64: true };
      let base = 0x1_0000;

      // Masked comparison (`and eax, 1; cmp al, [rcx+0x20]; jne exit`) is NOT
      // exact byte equality and must be rejected.
      let masked: &[u8] = &[
         0x8A, 0x42, 0x10, // mov al, [rdx + 0x10]
         0x83, 0xE0, 0x01, // and eax, 1
         0x3A, 0x41, 0x20, // cmp al, [rcx + 0x20]
         0x75, 0x08, // jne +8 (ret)
         0x4C, 0x89, 0xC9, // mov rcx, r9
         0xE8, 0x00, 0x00, 0x00, 0x00, // call hovered
         0xC3, // ret
      ];
      let mut pdata_buf = Vec::new();
      let img = pe64_image(base, masked, &[(base + 0x1000, base + 0x1000 + masked.len())], None, &mut pdata_buf);
      let ix = Index::new(&img, win64);
      let func = ix.func(base + 0x1000).unwrap();
      let (steps, by_addr) = flatten_unrebased_with_addr_map(&ix, &func);
      let hovered_idx = wrapper_hovered_idx(&ix, &steps).unwrap();
      let range = func.start..func.end;
      let cfg = WrapperCfg {
         steps: &steps,
         by_addr: &by_addr,
         range: &range,
         hovered_idx,
      };
      assert!(!wrapper_compares_captured_button(&ix, &cfg, 0x10, 0x20));

      // Rust's `MouseButton::PartialEq` (`sub 2; cmovb 3; cmp; jne exit; cmp 3; jne hovered; xor; test 1; jne exit`).
      let partial_eq: &[u8] = &[
         0x48, 0x89, 0xCF, // mov rdi, rcx
         0x8A, 0x42, 0x10, // mov al, [rdx + 0x10]
         0x89, 0xC1, // mov ecx, eax
         0x80, 0xE9, 0x02, // sub cl, 2
         0x44, 0x0F, 0xB6, 0xC1, // movzx r8d, cl
         0xBA, 0x03, 0x00, 0x00, 0x00, // mov edx, 3
         0x44, 0x0F, 0x42, 0xC2, // cmovb r8d, edx
         0x8A, 0x4F, 0x20, // mov cl, [rdi + 0x20]
         0x41, 0x89, 0xCA, // mov r10d, ecx
         0x41, 0x80, 0xEA, 0x02, // sub r10b, 2
         0x45, 0x0F, 0xB6, 0xD2, // movzx r10d, r10b
         0x44, 0x0F, 0x42, 0xD2, // cmovb r10d, edx
         0x45, 0x38, 0xD0, // cmp r8b, r10b
         0x75, 0x15, // jne exit
         0x41, 0x80, 0xF8, 0x03, // cmp r8b, 3
         0x75, 0x07, // jne hovered_setup
         0x30, 0xC1, // xor cl, al
         0xF6, 0xC1, 0x01, // test cl, 1
         0x75, 0x08, // jne exit
         0x4C, 0x89, 0xC9, // mov rcx, r9
         0xE8, 0x00, 0x00, 0x00, 0x00, // call hovered
         0xC3, // ret (exit)
      ];
      let mut pdata_buf = Vec::new();
      let img = pe64_image(
         base,
         partial_eq,
         &[(base + 0x1000, base + 0x1000 + partial_eq.len())],
         None,
         &mut pdata_buf,
      );
      let ix = Index::new(&img, win64);
      let func = ix.func(base + 0x1000).unwrap();
      let (steps, by_addr) = flatten_unrebased_with_addr_map(&ix, &func);
      let hovered_idx = wrapper_hovered_idx(&ix, &steps).unwrap();
      let range = func.start..func.end;
      let cfg = WrapperCfg {
         steps: &steps,
         by_addr: &by_addr,
         range: &range,
         hovered_idx,
      };
      assert!(wrapper_compares_captured_button(&ix, &cfg, 0x10, 0x20));
   }

   #[test]
   fn verified_chkstk_rejects_ordinary_call_and_accepts_real_msvc_probe() {
      let win64 = Isa::X86_64 { win64: true };
      let base = 0x1_0000;
      let mut code = vec![0xCCu8; 0x200];

      // 0x1000: ordinary call after `mov eax, 0x2000` must clobber `edx`.
      // `mov edx, 1; mov eax, 0x2000; call 0x1040; sub rsp, rax; call 0x1080; ret`
      let caller_bad: &[u8] = &[
         0xBA, 0x01, 0x00, 0x00, 0x00, // mov edx, 1
         0xB8, 0x00, 0x20, 0x00, 0x00, // mov eax, 0x2000
         0xE8, 0x31, 0x00, 0x00, 0x00, // call 0x1040
         0x48, 0x2B, 0xE0, // sub rsp, rax
         0xE8, 0x69, 0x00, 0x00, 0x00, // call 0x1080
         0xC3, // ret
      ];
      code[..caller_bad.len()].copy_from_slice(caller_bad);

      // 0x1040: ordinary callee mutating `edx`.
      let ordinary: &[u8] = &[0xBA, 0x02, 0x00, 0x00, 0x00, 0xC3];
      code[0x40..0x40 + ordinary.len()].copy_from_slice(ordinary);

      // 0x1080: setter stub.
      code[0x80] = 0xC3;

      // 0x10A0: exact MSVC Win64 `__chkstk` routine.
      let chkstk: &[u8] = &[
         0x48, 0x83, 0xEC, 0x10, // sub rsp, 0x10
         0x4C, 0x89, 0x14, 0x24, // mov [rsp], r10
         0x4C, 0x89, 0x5C, 0x24, 0x08, // mov [rsp+8], r11
         0x4D, 0x33, 0xDB, // xor r11, r11
         0x4C, 0x8D, 0x54, 0x24, 0x18, // lea r10, [rsp+0x18]
         0x4C, 0x2B, 0xD0, // sub r10, rax
         0x4D, 0x0F, 0x42, 0xD3, // cmovb r10, r11
         0x65, 0x4C, 0x8B, 0x1C, 0x25, 0x10, 0x00, 0x00, 0x00, // mov r11, gs:[0x10]
         0x4D, 0x3B, 0xD3, // cmp r10, r11
         0x73, 0x16, // jae done
         0x66, 0x41, 0x81, 0xE2, 0x00, 0xF0, // and r10w, 0xf000
         0x4D, 0x8D, 0x9B, 0x00, 0xF0, 0xFF, 0xFF, // lea r11, [r11-0x1000]
         0x41, 0xC6, 0x03, 0x00, // mov byte ptr [r11], 0
         0x4D, 0x3B, 0xD3, // cmp r10, r11
         0x75, 0xF0, // jne loop
         0x4C, 0x8B, 0x14, 0x24, // mov r10, [rsp]
         0x4C, 0x8B, 0x5C, 0x24, 0x08, // mov r11, [rsp+8]
         0x48, 0x83, 0xC4, 0x10, // add rsp, 0x10
         0xC3, // ret
      ];
      code[0xA0..0xA0 + chkstk.len()].copy_from_slice(chkstk);

      // 0x1100: caller invoking verified `__chkstk` at `0x10A0` (rel = -0x6F).
      let caller_ok: &[u8] = &[
         0xBA, 0x01, 0x00, 0x00, 0x00, // mov edx, 1
         0xB8, 0x00, 0x20, 0x00, 0x00, // mov eax, 0x2000
         0xE8, 0x91, 0xFF, 0xFF, 0xFF, // call 0x10A0
         0x48, 0x2B, 0xE0, // sub rsp, rax
         0xE8, 0x69, 0xFF, 0xFF, 0xFF, // call 0x1080
         0xC3, // ret
      ];
      code[0x100..0x100 + caller_ok.len()].copy_from_slice(caller_ok);

      let funcs = [
         (base + 0x1000, base + 0x1000 + caller_bad.len()),
         (base + 0x1040, base + 0x1040 + ordinary.len()),
         (base + 0x1080, base + 0x1081),
         (base + 0x10A0, base + 0x10A0 + chkstk.len()),
         (base + 0x1100, base + 0x1100 + caller_ok.len()),
      ];
      let mut pdata_buf = Vec::new();
      let img = pe64_image(base, &code, &funcs, None, &mut pdata_buf);
      let ix = Index::new(&img, win64);
      let edx = win64.arg(1).unwrap();

      let bad_fn = ix.func(base + 0x1000).unwrap();
      let bad_val = resolve_param_at_call(
         &ix,
         &bad_fn,
         CallEdge {
            caller: base + 0x1000,
            index:  4,
            callee: base + 0x1080,
         },
         edx,
      );
      assert_eq!(bad_val, TagFlowVal::Unknown);

      let ok_fn = ix.func(base + 0x1100).unwrap();
      let ok_val = resolve_param_at_call(
         &ix,
         &ok_fn,
         CallEdge {
            caller: base + 0x1100,
            index:  4,
            callee: base + 0x1080,
         },
         edx,
      );
      assert_eq!(ok_val, TagFlowVal::Imm(1));
   }

   #[test]
   fn resolve_loaded_tag_applies_store_and_load_widths() {
      let win64 = Isa::X86_64 { win64: true };
      let base = 0x1_0000;
      let mut code = vec![0xCCu8; 0x100];

      // 0x1000: 4-byte store of `0x102` + zero-extending byte reload -> `Imm(2)`.
      let zext_reload: &[u8] = &[
         0xC7, 0x44, 0x24, 0x20, 0x02, 0x01, 0x00, 0x00, // mov dword ptr [rsp+0x20], 0x102
         0x0F, 0xB6, 0x54, 0x24, 0x20, // movzx edx, byte ptr [rsp+0x20]
         0xE8, 0x6E, 0x00, 0x00, 0x00, // call 0x1080
         0xC3, // ret
      ];
      code[..zext_reload.len()].copy_from_slice(zext_reload);

      // 0x1030: 4-byte store of `0x182` + sign-extending byte reload -> `0xFFFF_FF82`.
      let sext_reload: &[u8] = &[
         0xC7, 0x44, 0x24, 0x20, 0x82, 0x01, 0x00, 0x00, // mov dword ptr [rsp+0x20], 0x182
         0x0F, 0xBE, 0x54, 0x24, 0x20, // movsx edx, byte ptr [rsp+0x20]
         0xE8, 0x3E, 0x00, 0x00, 0x00, // call 0x1080
         0xC3, // ret
      ];
      code[0x30..0x30 + sext_reload.len()].copy_from_slice(sext_reload);
      code[0x80] = 0xC3;

      let funcs = [
         (base + 0x1000, base + 0x1000 + zext_reload.len()),
         (base + 0x1030, base + 0x1030 + sext_reload.len()),
         (base + 0x1080, base + 0x1081),
      ];
      let mut pdata_buf = Vec::new();
      let img = pe64_image(base, &code, &funcs, None, &mut pdata_buf);
      let ix = Index::new(&img, win64);
      let edx = win64.arg(1).unwrap();

      let fn1 = ix.func(base + 0x1000).unwrap();
      assert_eq!(
         resolve_param_at_call(
            &ix,
            &fn1,
            CallEdge {
               caller: base + 0x1000,
               index:  2,
               callee: base + 0x1080,
            },
            edx,
         ),
         TagFlowVal::Imm(2)
      );

      let fn2 = ix.func(base + 0x1030).unwrap();
      assert_eq!(
         resolve_param_at_call(
            &ix,
            &fn2,
            CallEdge {
               caller: base + 0x1030,
               index:  2,
               callee: base + 0x1080,
            },
            edx,
         ),
         TagFlowVal::Imm(0xFFFF_FF82)
      );

      assert_eq!(
         resolve_loaded_tag(LoadExtend::Zero, 1, 4, TagFlowVal::Imm(0x102)),
         TagFlowVal::Imm(2)
      );
      assert_eq!(
         resolve_loaded_tag(LoadExtend::PartialByte, 1, 4, TagFlowVal::Imm(0x102)),
         TagFlowVal::LowByteImm(2)
      );
      assert_eq!(
         resolve_loaded_tag(LoadExtend::Unknown, 1, 4, TagFlowVal::Imm(0x102)),
         TagFlowVal::Unknown
      );
   }

   #[test]
   fn event_byte_reads_invalidates_callee_exposed_spills_and_preserves_disjoint() {
      let win64 = Isa::X86_64 { win64: true };
      let base = 0x1_0000;
      let mut code = vec![0xCCu8; 0x100];

      // 0x1000: spills `event` (`rdx`) to `[rsp+0x40]`, passes `&[rsp+0x40]` to helper.
      let exposed: &[u8] = &[
         0x48, 0x83, 0xEC, 0x58, // sub rsp, 0x58
         0x48, 0x89, 0x54, 0x24, 0x40, // mov [rsp+0x40], rdx
         0x48, 0x8D, 0x4C, 0x24, 0x40, // lea rcx, [rsp+0x40]
         0xE8, 0x6D, 0x00, 0x00, 0x00, // call 0x1080
         0x48, 0x8B, 0x54, 0x24, 0x40, // mov rdx, [rsp+0x40]
         0x8A, 0x42, 0x10, // mov al, [rdx+0x10]
         0xC3, // ret
      ];
      code[..exposed.len()].copy_from_slice(exposed);

      // 0x1040: spills `event` to `[rsp+0x40]`, passes only disjoint args to helper.
      let disjoint: &[u8] = &[
         0x48, 0x83, 0xEC, 0x58, // sub rsp, 0x58
         0x48, 0x89, 0x54, 0x24, 0x40, // mov [rsp+0x40], rdx
         0xB9, 0x01, 0x00, 0x00, 0x00, // mov ecx, 1
         0xBA, 0x02, 0x00, 0x00, 0x00, // mov edx, 2
         0xE8, 0x28, 0x00, 0x00, 0x00, // call 0x1080
         0x48, 0x8B, 0x54, 0x24, 0x40, // mov rdx, [rsp+0x40]
         0x8A, 0x42, 0x10, // mov al, [rdx+0x10]
         0xC3, // ret
      ];
      code[0x40..0x40 + disjoint.len()].copy_from_slice(disjoint);

      // 0x1080: leaf helper taking no stack args.
      code[0x80] = 0xC3;

      let funcs = [
         (base + 0x1000, base + 0x1000 + exposed.len()),
         (base + 0x1040, base + 0x1040 + disjoint.len()),
         (base + 0x1080, base + 0x1081),
      ];
      let mut pdata_buf = Vec::new();
      let img = pe64_image(base, &code, &funcs, None, &mut pdata_buf);
      let ix = Index::new(&img, win64);
      let event = win64.arg(1).unwrap();

      let exp_steps = op::decode_unrebased(&img, win64, base + 0x1000, base + 0x1000 + exposed.len());
      assert_eq!(event_byte_reads(&ix, &exp_steps, event), (Vec::new(), false));

      let disj_steps =
         op::decode_unrebased(&img, win64, base + 0x1040, base + 0x1040 + disjoint.len());
      assert_eq!(event_byte_reads(&ix, &disj_steps, event), (vec![0x10], false));
   }

   #[test]
   fn context_menu_taint_requires_callee_flow_evidence() {
      let win64 = Isa::X86_64 { win64: true };
      let base = 0x1_0000;
      let rdata_addr = base + 0x4000;
      let key_bytes = b"ManaContextMenuKey\0";
      let mut code = vec![0xCCu8; 0x120];

      // 0x1000: root loads "ManaContextMenuKey" into `rdx`, calls
      // `consume_unrelated` (0x1060) and passes its result to `bad_setter`
      // (0x1080), then loads "ManaContextMenuKey" into `rdx`, calls
      // `attach_key` (0x10A0), and passes its result to `good_setter` (0x10C0).
      // RIP-relative disp from 0x1007 to 0x4000 = 0x2FF9.
      // RIP-relative disp from 0x101C to 0x4000 = 0x2FE4.
      let root: &[u8] = &[
         0x48, 0x8D, 0x15, 0xF9, 0x2F, 0x00, 0x00, // 0x1000: lea rdx, [rip+0x2FF9]
         0xE8, 0x54, 0x00, 0x00, 0x00, // 0x1007: call 0x1060 (consume_unrelated)
         0x48, 0x89, 0xC1, // 0x100C: mov rcx, rax
         0xE8, 0x6C, 0x00, 0x00, 0x00, // 0x100F: call 0x1080 (bad_setter)
         0x48, 0x8D, 0x15, 0xE5, 0x2F, 0x00, 0x00, // 0x1014: lea rdx, [rip+0x2FE5]
         0xE8, 0x80, 0x00, 0x00, 0x00, // 0x101B: call 0x10A0 (attach_key)
         0x48, 0x89, 0xC1, // 0x1020: mov rcx, rax
         0xE8, 0x98, 0x00, 0x00, 0x00, // 0x1023: call 0x10C0 (good_setter)
         0xC3, // 0x1028: ret
      ];
      code[..root.len()].copy_from_slice(root);

      // 0x1060: consumes `rdx` (ignores it) and returns unrelated `rcx`.
      let consume_unrelated: &[u8] = &[0x48, 0x89, 0xC8, 0xC3]; // mov rax, rcx; ret
      code[0x60..0x60 + consume_unrelated.len()].copy_from_slice(consume_unrelated);

      // 0x1080: bad_setter.
      code[0x80] = 0xC3;

      // 0x10A0: stores tainted `rdx` into `[rcx + 0x10]` and returns `rcx`.
      let attach_key: &[u8] = &[
         0x48, 0x89, 0x51, 0x10, // mov [rcx + 0x10], rdx
         0x48, 0x89, 0xC8, // mov rax, rcx
         0xC3, // ret
      ];
      code[0xA0..0xA0 + attach_key.len()].copy_from_slice(attach_key);

      // 0x10C0: good_setter.
      code[0xC0] = 0xC3;

      let funcs = [
         (base + 0x1000, base + 0x1000 + root.len()),
         (base + 0x1060, base + 0x1060 + consume_unrelated.len()),
         (base + 0x1080, base + 0x1081),
         (base + 0x10A0, base + 0x10A0 + attach_key.len()),
         (base + 0x10C0, base + 0x10C1),
      ];
      let mut pdata_buf = Vec::new();
      let img = pe64_image(base, &code, &funcs, Some((rdata_addr, key_bytes)), &mut pdata_buf);
      let ix = Index::new(&img, win64);
      let root_fn = ix.func(base + 0x1000).unwrap();
      let mut memo = HashMap::new();
      let edges = context_menu_tainted_calls(&ix, &root_fn, KeyTaintSeed::KeyString, &mut memo);
      let callees: Vec<(usize, u8)> = edges.into_iter().map(|(_, c, m)| (c, m)).collect();
      assert!(callees.contains(&(base + 0x1060, 1 << 1)));
      assert!(!callees.iter().any(|&(c, _)| c == base + 0x1080));
      assert!(callees.contains(&(base + 0x10A0, 1 << 1)));
      assert!(callees.contains(&(base + 0x10C0, 1 << 0)));
   }

   #[test]
   fn arm64_chkstk_rejects_sp_writeback_and_forward_branch_and_thumb_push_writes() {
      let base = 0x1_0000usize;
      let mut code = Vec::new();
      let emit = |buf: &mut Vec<u8>, words: &[u32]| {
         let off = buf.len();
         for &w in words {
            buf.extend_from_slice(&w.to_le_bytes());
         }
         base + 0x1000 + off
      };
      // `ldp x16, x17, [sp], #16; ret` advances SP via writeback -> reject.
      let wb_addr = emit(&mut code, &[0xA8C1_47F0, 0xD65F_03C0]);
      // `b +8; ret; movz x15, #0; ret` jumps past first `ret` to clobber `x15` -> reject.
      let fwd_addr = emit(&mut code, &[0x1400_0002, 0xD65F_03C0, 0xD280_000F, 0xD65F_03C0]);
      // Valid scratch-only probe: `add x16, sp, #0; sub x16, x16, #0x1000; ldr xzr, [x16]; ret`.
      let ok_addr = emit(&mut code, &[0x9100_03F0, 0xD140_0610, 0xF940_021F, 0xD65F_03C0]);
      // Pad to >= 32*4 bytes so `image.read(target, 128)` succeeds for each.
      code.resize(code.len() + 128, 0);
      let mut pdata_buf = Vec::new();
      let img = pe64_image(base, &code, &[], None, &mut pdata_buf);
      assert!(!op::arm64_is_chkstk(&img, wb_addr));
      assert!(!op::arm64_is_chkstk(&img, fwd_addr));
      assert!(op::arm64_is_chkstk(&img, ok_addr));

      // Thumb `push {r4, r5}` reports 8-byte write at `[sp - 8]`; `pop {r4, r5}` reports `None`.
      let thumb_code: &[u8] = &[0x30, 0xB4, 0x30, 0xBC];
      let mut pdata_buf2 = Vec::new();
      let thumb_img = pe64_image(base, thumb_code, &[], None, &mut pdata_buf2);
      let thumb_steps = op::decode(&thumb_img, Isa::Thumb2, base + 0x1000, base + 0x1004);
      assert_eq!(
         thumb_steps[0].mem_write,
         MemWrite::Base {
            base:   13,
            offset: -8,
            size:   8,
         }
      );
      assert_eq!(thumb_steps[1].mem_write, MemWrite::None);
   }

   #[test]
   fn win64_callee_stack_arg_bytes_bounds_joined_stack_and_rejects_may_alias() {
      let win64 = Isa::X86_64 { win64: true };
      let base = 0x1_0000;
      let mut code = vec![0xCCu8; 0x100];

      // 0x1000: branch joins `r10 = rsp` and `r10 = rsp - 8`, then stores `[r10 + 0x30]`.
      let joined_stack: &[u8] = &[
         0x49, 0x89, 0xE2, // mov r10, rsp
         0x85, 0xC9, // test ecx, ecx
         0x74, 0x05, // je +5
         0x4C, 0x8D, 0x54, 0x24, 0xF8, // lea r10, [rsp - 8]
         0x49, 0x89, 0x42, 0x30, // mov [r10 + 0x30], rax
         0xC3, // ret
      ];
      code[..joined_stack.len()].copy_from_slice(joined_stack);

      // 0x1040: branch joins `r10 = rsp` and `r10 = rcx` (`MayAliasStack`), then stores `[r10 + 0x30]`.
      let may_alias: &[u8] = &[
         0x49, 0x89, 0xE2, // mov r10, rsp
         0x85, 0xC9, // test ecx, ecx
         0x74, 0x03, // je +3
         0x49, 0x89, 0xCA, // mov r10, rcx
         0x49, 0x89, 0x42, 0x30, // mov [r10 + 0x30], rax
         0xC3, // ret
      ];
      code[0x40..0x40 + may_alias.len()].copy_from_slice(may_alias);

      // 0x1080: pure register-only leaf reading `[rcx + 0x10]`.
      let leaf: &[u8] = &[0x48, 0x8B, 0x41, 0x10, 0xC3];
      code[0x80..0x80 + leaf.len()].copy_from_slice(leaf);

      let funcs = [
         (base + 0x1000, base + 0x1000 + joined_stack.len()),
         (base + 0x1040, base + 0x1040 + may_alias.len()),
         (base + 0x1080, base + 0x1080 + leaf.len()),
      ];
      let mut pdata_buf = Vec::new();
      let img = pe64_image(base, &code, &funcs, None, &mut pdata_buf);
      let ix = Index::new(&img, win64);
      assert_eq!(win64_callee_stack_arg_bytes(&ix, base + 0x1000), Some(0x10));
      assert_eq!(win64_callee_stack_arg_bytes(&ix, base + 0x1040), None);
      assert_eq!(win64_callee_stack_arg_bytes(&ix, base + 0x1080), Some(0));
   }

   #[test]
   fn captured_button_offsets_requires_capture_on_all_paths_to_push() {
      let win64 = Isa::X86_64 { win64: true };
      let base = 0x1_0000;
      let vtable_addr = base + 0x3000;
      let mut code = vec![0xCCu8; 0x120];

      // 0x1000: conditional capture: writes constant `2` to `[rax+8]`, skips
      // `mov [rax+8], bl` on `test r8b, r8b; je +3`, then jumps to `listener_push`.
      let cond_setter: &[u8] = &[
         0x88, 0xD3, // mov bl, dl
         0xE8, 0x99, 0x00, 0x00, 0x00, // call alloc (0x10A0)
         0xC6, 0x40, 0x08, 0x02, // mov byte ptr [rax + 8], 2
         0x45, 0x84, 0xC0, // test r8b, r8b
         0x74, 0x03, // je +3 (skip param capture!)
         0x88, 0x58, 0x08, // mov [rax + 8], bl
         0x4C, 0x8D, 0x05, 0xE6, 0x1F, 0x00, 0x00, // lea r8, [rip + 0x1FE6] -> 0x13000
         0x48, 0x89, 0xC2, // mov rdx, rax
         0xE9, 0x9E, 0x00, 0x00, 0x00, // jmp push (0x10C0)
      ];
      code[..cond_setter.len()].copy_from_slice(cond_setter);

      // 0x1040: unconditional capture on both branches.
      let uncond_setter: &[u8] = &[
         0x88, 0xD3, // mov bl, dl
         0xE8, 0x59, 0x00, 0x00, 0x00, // call alloc (0x10A0)
         0x88, 0x58, 0x08, // mov [rax + 8], bl
         0x4C, 0x8D, 0x05, 0xAF, 0x1F, 0x00, 0x00, // lea r8, [rip + 0x1FAF] -> 0x13000
         0x48, 0x89, 0xC2, // mov rdx, rax
         0xE9, 0x67, 0x00, 0x00, 0x00, // jmp push (0x10C0)
      ];
      code[0x40..0x40 + uncond_setter.len()].copy_from_slice(uncond_setter);
      code[0xA0] = 0xC3;
      code[0xC0] = 0xC3;

      let funcs = [
         (base + 0x1000, base + 0x1000 + cond_setter.len()),
         (base + 0x1040, base + 0x1040 + uncond_setter.len()),
         (base + 0x10A0, base + 0x10A1),
         (base + 0x10C0, base + 0x10C1),
      ];
      let mut pdata_buf = Vec::new();
      let dummy_vtable = [0u8; 0x30];
      let img = pe64_image(base, &code, &funcs, Some((vtable_addr, &dummy_vtable)), &mut pdata_buf);
      let ix = Index::new(&img, win64);
      let param = win64.arg(1).unwrap();
      let phase = win64.arg(2).unwrap();

      let f_cond = ix.func(base + 0x1000).unwrap();
      let (steps_c, map_c) = flatten_unrebased_with_addr_map(&ix, &f_cond);
      assert_eq!(
         captured_button_offsets(&ix, &f_cond, &steps_c, &map_c, param, phase, vtable_addr),
         Vec::<isize>::new()
      );

      let f_ok = ix.func(base + 0x1040).unwrap();
      let (steps_ok, map_ok) = flatten_unrebased_with_addr_map(&ix, &f_ok);
      assert_eq!(
         captured_button_offsets(&ix, &f_ok, &steps_ok, &map_ok, param, phase, vtable_addr),
         vec![8]
      );
   }

   #[test]
   #[expect(
      clippy::too_many_lines,
      reason = "groups full-width vs narrow-fallback, branch-event-alias, and high-byte-cmp wrapper fixtures"
   )]
   fn wrapper_checks_reject_narrow_fallback_branch_event_alias_and_high_byte_cmp() {
      let win64 = Isa::X86_64 { win64: true };
      let base = 0x1_0000;
      let mut code = vec![0xCCu8; 0x180];

      // 0x1000: passing `MouseButton::PartialEq` normalization with full-width
      // `mov edx, 3` fallback before `cmovb`.
      let good_fb: &[u8] = &[
         0x48, 0x89, 0xCF, // mov rdi, rcx
         0x8A, 0x42, 0x10, // mov al, [rdx + 0x10]
         0x89, 0xC1, // mov ecx, eax
         0x80, 0xE9, 0x02, // sub cl, 2
         0x44, 0x0F, 0xB6, 0xC1, // movzx r8d, cl
         0xBA, 0x03, 0x00, 0x00, 0x00, // mov edx, 3 (full-width!)
         0x44, 0x0F, 0x42, 0xC2, // cmovb r8d, edx
         0x8A, 0x4F, 0x20, // mov cl, [rdi + 0x20]
         0x41, 0x89, 0xCA, // mov r10d, ecx
         0x41, 0x80, 0xEA, 0x02, // sub r10b, 2
         0x45, 0x0F, 0xB6, 0xD2, // movzx r10d, r10b
         0x44, 0x0F, 0x42, 0xD2, // cmovb r10d, edx
         0x45, 0x38, 0xD0, // cmp r8b, r10b
         0x75, 0x15, // jne exit
         0x41, 0x80, 0xF8, 0x03, // cmp r8b, 3
         0x75, 0x07, // jne hovered_setup
         0x30, 0xC1, // xor cl, al
         0xF6, 0xC1, 0x01, // test cl, 1
         0x75, 0x08, // jne exit
         0x4C, 0x89, 0xC9, // mov rcx, r9
         0xE8, 0x00, 0x00, 0x00, 0x00, // call hovered
         0xC3, // ret (exit)
      ];
      code[..good_fb.len()].copy_from_slice(good_fb);

      // 0x1060: identical layout, changing ONLY `mov edx, 3` -> `mov dl, 3; nop; nop; nop`
      // so the fallback write is narrow and must be rejected.
      let mut bad_fb = good_fb.to_vec();
      bad_fb[15..20].copy_from_slice(&[0xB2, 0x03, 0x90, 0x90, 0x90]);
      code[0x60..0x60 + bad_fb.len()].copy_from_slice(&bad_fb);

      // 0x10C0: `r10` aliases `rdx` only on one branch before `cmp byte ptr [r10+0x10], 3`.
      let branch_event: &[u8] = &[
         0x85, 0xC9, // test ecx, ecx
         0x74, 0x03, // je +3 (skips mov r10, rdx!)
         0x49, 0x89, 0xD2, // mov r10, rdx
         0x41, 0x80, 0x7A, 0x10, 0x03, // cmp byte ptr [r10 + 0x10], 3
         0x75, 0x05, // jne +5 (ret)
         0xE8, 0x00, 0x00, 0x00, 0x00, // call hovered
         0xC3, // ret
      ];
      code[0xC0..0xC0 + branch_event.len()].copy_from_slice(branch_event);

      // 0x1100: `movzx eax, byte ptr [rdx+0x10]; cmp ah, 0; jne exit` (high byte lane!).
      let high_byte: &[u8] = &[
         0x0F, 0xB6, 0x42, 0x10, // movzx eax, byte ptr [rdx + 0x10]
         0x80, 0xFC, 0x00, // cmp ah, 0
         0x75, 0x05, // jne +5 (ret)
         0xE8, 0x00, 0x00, 0x00, 0x00, // call hovered
         0xC3, // ret
      ];
      code[0x100..0x100 + high_byte.len()].copy_from_slice(high_byte);

      let funcs = [
         (base + 0x1000, base + 0x1000 + good_fb.len()),
         (base + 0x1060, base + 0x1060 + bad_fb.len()),
         (base + 0x10C0, base + 0x10C0 + branch_event.len()),
         (base + 0x1100, base + 0x1100 + high_byte.len()),
      ];
      let mut pdata_buf = Vec::new();
      let img = pe64_image(base, &code, &funcs, None, &mut pdata_buf);
      let ix = Index::new(&img, win64);
      let event = win64.arg(1).unwrap();

      let f_good = ix.func(base + 0x1000).unwrap();
      let (s_good, m_good) = flatten_unrebased_with_addr_map(&ix, &f_good);
      let r_good = f_good.start..f_good.end;
      let cfg_good = WrapperCfg {
         steps: &s_good,
         by_addr: &m_good,
         range: &r_good,
         hovered_idx: wrapper_hovered_idx(&ix, &s_good).unwrap(),
      };
      assert!(wrapper_compares_captured_button(&ix, &cfg_good, 0x10, 0x20));

      let f_bad = ix.func(base + 0x1060).unwrap();
      let (s_bad, m_bad) = flatten_unrebased_with_addr_map(&ix, &f_bad);
      let r_bad = f_bad.start..f_bad.end;
      let cfg_bad = WrapperCfg {
         steps: &s_bad,
         by_addr: &m_bad,
         range: &r_bad,
         hovered_idx: wrapper_hovered_idx(&ix, &s_bad).unwrap(),
      };
      assert!(!wrapper_compares_captured_button(&ix, &cfg_bad, 0x10, 0x20));

      let f2 = ix.func(base + 0x10C0).unwrap();
      let (s2, m2) = flatten_unrebased_with_addr_map(&ix, &f2);
      let r2 = f2.start..f2.end;
      let cfg2 = WrapperCfg {
         steps: &s2,
         by_addr: &m2,
         range: &r2,
         hovered_idx: s2.len() - 2,
      };
      let mut c2 = HashMap::new();
      count_wrapper_button_tags(&ix, &cfg2, event, 0x10, &mut c2);
      assert!(c2.is_empty());

      let f3 = ix.func(base + 0x1100).unwrap();
      let (s3, m3) = flatten_unrebased_with_addr_map(&ix, &f3);
      let r3 = f3.start..f3.end;
      let cfg3 = WrapperCfg {
         steps: &s3,
         by_addr: &m3,
         range: &r3,
         hovered_idx: s3.len() - 2,
      };
      let mut c3 = HashMap::new();
      count_wrapper_button_tags(&ix, &cfg3, event, 0x10, &mut c3);
      assert!(c3.is_empty());
   }

   #[test]
   fn context_menu_taint_rejects_may_return_exposed_spill_and_zero_rep_movsb() {
      let win64 = Isa::X86_64 { win64: true };
      let base = 0x1_0000;
      let rdata_addr = base + 0x3000;
      let key_bytes = b"ManaContextMenuKey\0";
      let mut code = vec![0xCCu8; 0x1C0];

      // 0x1000: calls `pick_may(rcx=cond, rdx=key, r8=other)` -> MUST NOT taint `rax`,
      // so `call setter_a(rcx=rax)` is NOT reported.
      let root_may: &[u8] = &[
         0x48, 0x8D, 0x15, 0xF9, 0x1F, 0x00, 0x00, // 0x1000: lea rdx, [0x13000]
         0xE8, 0x74, 0x00, 0x00, 0x00, // 0x1007: call pick_may (0x1080)
         0x48, 0x89, 0xC1, // 0x100C: mov rcx, rax
         0xE8, 0xCC, 0x00, 0x00, 0x00, // 0x100F: call setter_a (0x10E0)
         0xC3, // 0x1014: ret
      ];
      code[..root_may.len()].copy_from_slice(root_may);

      // 0x1020: spills key at `[rsp+0x40]`, passes `&[rsp+0x40]` to `mutator`,
      // reloads `[rsp+0x40]` into `rcx`, calls `setter_a` -> exposed spill cleared!
      let root_exposed: &[u8] = &[
         0x48, 0x83, 0xEC, 0x58, // 0x1020: sub rsp, 0x58
         0x48, 0x8D, 0x05, 0xD5, 0x1F, 0x00, 0x00, // 0x1024: lea rax, [0x13000]
         0x48, 0x89, 0x44, 0x24, 0x40, // 0x102B: mov [rsp+0x40], rax
         0x48, 0x8D, 0x54, 0x24, 0x40, // 0x1030: lea rdx, [rsp+0x40]
         0xE8, 0x66, 0x00, 0x00, 0x00, // 0x1035: call mutator (0x10A0)
         0x48, 0x8B, 0x4C, 0x24, 0x40, // 0x103A: mov rcx, [rsp+0x40]
         0xE8, 0x9C, 0x00, 0x00, 0x00, // 0x103F: call setter_a (0x10E0)
         0x48, 0x83, 0xC4, 0x58, // 0x1044: add rsp, 0x58
         0xC3, // 0x1048: ret
      ];
      code[0x20..0x20 + root_exposed.len()].copy_from_slice(root_exposed);

      // 0x1050: zero-byte `rep movsb` does NOT taint destination `[rsp+0x40]`.
      let root_zero_copy: &[u8] = &[
         0x48, 0x83, 0xEC, 0x58, // 0x1050: sub rsp, 0x58
         0x48, 0x8D, 0x35, 0xA5, 0x1F, 0x00, 0x00, // 0x1054: lea rsi, [0x13000]
         0x48, 0x8D, 0x7C, 0x24, 0x40, // 0x105B: lea rdi, [rsp+0x40]
         0xB9, 0x00, 0x00, 0x00, 0x00, // 0x1060: mov ecx, 0
         0xF3, 0xA4, // 0x1065: rep movsb
         0x48, 0x8B, 0x4C, 0x24, 0x40, // 0x1067: mov rcx, [rsp+0x40]
         0xE8, 0x6F, 0x00, 0x00, 0x00, // 0x106C: call setter_a (0x10E0)
         0x48, 0x83, 0xC4, 0x58, // 0x1071: add rsp, 0x58
         0xC3, // 0x1075: ret
      ];
      code[0x50..0x50 + root_zero_copy.len()].copy_from_slice(root_zero_copy);

      // 0x1080: `pick_may`: returns `rdx` on one branch, `r8` on the other.
      let pick_may: &[u8] = &[
         0x4C, 0x89, 0xC0, // mov rax, r8
         0x85, 0xC9, // test ecx, ecx
         0x74, 0x03, // je +3
         0x48, 0x89, 0xD0, // mov rax, rdx
         0xC3, // ret
      ];
      code[0x80..0x80 + pick_may.len()].copy_from_slice(pick_may);

      // 0x10A0: `mutator`: overwrites `[rdx]` with 0.
      let mutator: &[u8] = &[0x48, 0xC7, 0x02, 0x00, 0x00, 0x00, 0x00, 0xC3];
      code[0xA0..0xA0 + mutator.len()].copy_from_slice(mutator);

      // 0x10E0: `setter_a`.
      code[0xE0] = 0xC3;

      let funcs = [
         (base + 0x1000, base + 0x1000 + root_may.len()),
         (base + 0x1020, base + 0x1020 + root_exposed.len()),
         (base + 0x1050, base + 0x1050 + root_zero_copy.len()),
         (base + 0x1080, base + 0x1080 + pick_may.len()),
         (base + 0x10A0, base + 0x10A0 + mutator.len()),
         (base + 0x10E0, base + 0x10E1),
      ];
      let mut pdata_buf = Vec::new();
      let img = pe64_image(base, &code, &funcs, Some((rdata_addr, key_bytes)), &mut pdata_buf);
      let ix = Index::new(&img, win64);
      let mut memo = HashMap::new();

      for root_off in [0x1000usize, 0x1020, 0x1050] {
         let root_fn = ix.func(base + root_off).unwrap();
         assert!(
            root_fn.steps().iter().any(|s| s.op == Op::Call(base + 0x10E0)),
            "root {root_off:#x} fixture must actually call setter_a"
         );
         let edges = context_menu_tainted_calls(&ix, &root_fn, KeyTaintSeed::KeyString, &mut memo);
         assert!(
            !edges.iter().any(|&(_, callee, _)| callee == base + 0x10E0),
            "root {root_off:#x} must not taint setter_a"
         );
      }
   }

   #[test]
   fn wrapper_pointer_provenance_accepts_post_epilogue_tail_jump_and_rejects_in_frame_jump() {
      let win64 = Isa::X86_64 { win64: true };
      let base = 0x1_0000;
      let mut code = vec![0xCCu8; 0x80];

      // 0x1000: allocates frame, calls hovered, restores frame to sp=0, indirect tail-call `jmp r10`.
      let tail_ok: &[u8] = &[
         0x48, 0x83, 0xEC, 0x28, // sub rsp, 0x28
         0xE8, 0x00, 0x00, 0x00, 0x00, // call hovered (idx 1)
         0x48, 0x83, 0xC4, 0x28, // add rsp, 0x28
         0x41, 0xFF, 0xE2, // jmp r10
      ];
      code[..tail_ok.len()].copy_from_slice(tail_ok);

      // 0x1020: allocates frame, calls hovered, indirect jump `jmp r10` while still inside frame.
      let in_frame_bad: &[u8] = &[
         0x48, 0x83, 0xEC, 0x28, // sub rsp, 0x28
         0xE8, 0x00, 0x00, 0x00, 0x00, // call hovered (idx 1)
         0x41, 0xFF, 0xE2, // jmp r10 (sp == -0x28, must fail closed)
      ];
      code[0x20..0x20 + in_frame_bad.len()].copy_from_slice(in_frame_bad);

      let funcs = [
         (base + 0x1000, base + 0x1000 + tail_ok.len()),
         (base + 0x1020, base + 0x1020 + in_frame_bad.len()),
      ];
      let mut pdata_buf = Vec::new();
      let img = pe64_image(base, &code, &funcs, None, &mut pdata_buf);
      let ix = Index::new(&img, win64);
      let self_arg = win64.arg(0);
      let event_arg = win64.arg(1).unwrap();

      let f_ok = ix.func(base + 0x1000).unwrap();
      let (s_ok, m_ok) = flatten_unrebased_with_addr_map(&ix, &f_ok);
      let r_ok = f_ok.start..f_ok.end;
      let cfg_ok = WrapperCfg {
         steps: &s_ok,
         by_addr: &m_ok,
         range: &r_ok,
         hovered_idx: 1,
      };
      assert!(wrapper_pointer_provenance(&ix, &cfg_ok, self_arg, event_arg).is_some());

      let f_bad = ix.func(base + 0x1020).unwrap();
      let (s_bad, m_bad) = flatten_unrebased_with_addr_map(&ix, &f_bad);
      let r_bad = f_bad.start..f_bad.end;
      let cfg_bad = WrapperCfg {
         steps: &s_bad,
         by_addr: &m_bad,
         range: &r_bad,
         hovered_idx: 1,
      };
      assert!(wrapper_pointer_provenance(&ix, &cfg_bad, self_arg, event_arg).is_none());
   }

   #[test]
   fn arm64_chkstk_bounds_probe_stores_and_adrp_preserves_agreeing_joins() {
      let base = 0x1_0000usize;
      let mut code = Vec::new();
      let emit = |buf: &mut Vec<u8>, words: &[u32]| {
         let off = buf.len();
         for &w in words {
            buf.extend_from_slice(&w.to_le_bytes());
         }
         base + 0x1000 + off
      };
      // `mov x16, sp; str xzr, [x16]; ret` writes to live caller slot `[sp]` -> reject.
      let live_store = emit(&mut code, &[0x9100_03F0, 0xF900_021F, 0xD65F_03C0]);
      // `mov x16, sp; sub x16, x16, #0x1000; str xzr, [x16]; ret` writes below `sp` -> accept.
      let sub_sp_store = emit(
         &mut code,
         &[0x9100_03F0, 0xD140_0610, 0xF900_021F, 0xD65F_03C0],
      );
      // Agreeing diamond join preserves `adrp x9, page` across `cbz x0, +8; nop; add x9, x9, #0x10`.
      let adrp_agree = emit(
         &mut code,
         &[0x9000_0009, 0xB400_0040, 0xD503_201F, 0x9100_4129, 0xD65F_03C0],
      );
      // Conflicting join (`movz x9, #0` on fallthrough) drops `adrp x9, page`.
      let adrp_conflict = emit(
         &mut code,
         &[0x9000_0009, 0xB400_0040, 0xD280_0009, 0x9100_4129, 0xD65F_03C0],
      );
      // Authenticated indirect call (`blraa x8, x10`) invalidates caller-saved `x9` page and writes `x30`.
      let auth_call = emit(
         &mut code,
         &[0x9000_0009, 0xD73F_090A, 0x9100_4129, 0xD65F_03C0],
      );
      code.resize(code.len() + 128, 0);
      let mut pdata_buf = Vec::new();
      let img = pe64_image(base, &code, &[], None, &mut pdata_buf);

      assert!(!op::arm64_is_chkstk(&img, live_store));
      assert!(op::arm64_is_chkstk(&img, sub_sp_store));

      let s_agree = op::decode(&img, Isa::Aarch64, adrp_agree, adrp_agree + 20);
      assert_eq!(
         s_agree[3].op,
         Op::Addr {
            reg:    9,
            target: (adrp_agree & !0xFFF) + 0x10,
         }
      );

      let s_conflict = op::decode(&img, Isa::Aarch64, adrp_conflict, adrp_conflict + 20);
      assert!(matches!(s_conflict[3].op, Op::Offset { reg: 9, .. }));

      let s_auth = op::decode(&img, Isa::Aarch64, auth_call, auth_call + 16);
      assert!(flow::calls(&s_auth[1]));
      assert_ne!(s_auth[1].writes & (1 << 30), 0);
      assert!(matches!(s_auth[2].op, Op::Offset { reg: 9, .. }));
   }

   #[test]
   fn win64_stack_arg_bytes_rejects_frame_alias_tail_jump_and_allows_disjoint_tail() {
      let win64 = Isa::X86_64 { win64: true };
      let base = 0x1_0000;
      let mut code = vec![0xCCu8; 0x80];
      // 0x1000: `lea rcx, [rsp+0x20]; jmp 0x1040` -> must return None.
      let bad_tail: &[u8] = &[
         0x48, 0x8D, 0x4C, 0x24, 0x20, // lea rcx, [rsp+0x20]
         0xE9, 0x36, 0x00, 0x00, 0x00, // jmp 0x1040
      ];
      code[..bad_tail.len()].copy_from_slice(bad_tail);
      // 0x1020: `mov ecx, 1; jmp 0x1040` -> disjoint arg, returns Some(0).
      let good_tail: &[u8] = &[
         0xB9, 0x01, 0x00, 0x00, 0x00, // mov ecx, 1
         0xE9, 0x16, 0x00, 0x00, 0x00, // jmp 0x1040
      ];
      code[0x20..0x20 + good_tail.len()].copy_from_slice(good_tail);
      // 0x1040: `mov [rcx+0x10], rax; ret`.
      let helper: &[u8] = &[0x48, 0x89, 0x41, 0x10, 0xC3];
      code[0x40..0x40 + helper.len()].copy_from_slice(helper);

      let funcs = [
         (base + 0x1000, base + 0x1000 + bad_tail.len()),
         (base + 0x1020, base + 0x1020 + good_tail.len()),
         (base + 0x1040, base + 0x1040 + helper.len()),
      ];
      let mut pdata_buf = Vec::new();
      let img = pe64_image(base, &code, &funcs, None, &mut pdata_buf);
      let ix = Index::new(&img, win64);
      assert_eq!(win64_callee_stack_arg_bytes(&ix, base + 0x1000), None);
      assert_eq!(win64_callee_stack_arg_bytes(&ix, base + 0x1020), Some(0));
   }

   #[test]
   fn captured_button_offsets_rejects_high_byte_lane_and_stack_arg_overwrite() {
      let win64 = Isa::X86_64 { win64: true };
      let base = 0x1_0000;
      let vtable_addr = base + 0x3000;
      let mut code = vec![0xCCu8; 0x180];
      // 0x1000: copies `edx` to `ebx` and stores high byte `bh` -> reject.
      let high_lane: &[u8] = &[
         0x89, 0xD3, // 0x00: mov ebx, edx
         0xE8, 0x19, 0x01, 0x00, 0x00, // 0x02: call 0x1120 (next=0x07)
         0x88, 0x78, 0x08, // 0x07: mov [rax+8], bh
         0x4C, 0x8D, 0x05, 0xEF, 0x1F, 0x00, 0x00, // 0x0A: lea r8, [0x13000] (next=0x11)
         0x48, 0x89, 0xC2, // 0x11: mov rdx, rax
         0xE9, 0x27, 0x01, 0x00, 0x00, // 0x14: jmp 0x1140 (next=0x19)
      ];
      code[..high_lane.len()].copy_from_slice(high_lane);
      // 0x1040: spills `dl` at `[rsp+0x48]`, passes `&[rsp+0x40]` to helper, reloads `[rsp+0x48]` -> reject.
      let stack_arg_ow: &[u8] = &[
         0x48, 0x83, 0xEC, 0x58, // 0x40: sub rsp, 0x58
         0x88, 0x54, 0x24, 0x48, // 0x44: mov [rsp+0x48], dl
         0x48, 0x8D, 0x4C, 0x24, 0x40, // 0x48: lea rcx, [rsp+0x40]
         0xE8, 0xCE, 0x00, 0x00, 0x00, // 0x4D: call 0x1120 (next=0x52)
         0x8A, 0x5C, 0x24, 0x48, // 0x52: mov bl, [rsp+0x48]
         0x88, 0x58, 0x08, // 0x56: mov [rax+8], bl
         0x4C, 0x8D, 0x05, 0xA0, 0x1F, 0x00, 0x00, // 0x59: lea r8, [0x13000] (next=0x60)
         0x48, 0x89, 0xC2, // 0x60: mov rdx, rax
         0x48, 0x83, 0xC4, 0x58, // 0x63: add rsp, 0x58
         0xE9, 0xD4, 0x00, 0x00, 0x00, // 0x67: jmp 0x1140 (next=0x6C)
      ];
      code[0x40..0x40 + stack_arg_ow.len()].copy_from_slice(stack_arg_ow);
      // 0x1080: positive control (same spill/reload WITHOUT exposing `[rsp+0x40]`) -> `vec![8]`.
      let spill_ok: &[u8] = &[
         0x48, 0x83, 0xEC, 0x58, // 0x80: sub rsp, 0x58
         0x88, 0x54, 0x24, 0x48, // 0x84: mov [rsp+0x48], dl
         0xE8, 0x93, 0x00, 0x00, 0x00, // 0x88: call 0x1120 (next=0x8D)
         0x8A, 0x5C, 0x24, 0x48, // 0x8D: mov bl, [rsp+0x48]
         0x88, 0x58, 0x08, // 0x91: mov [rax+8], bl
         0x4C, 0x8D, 0x05, 0x65, 0x1F, 0x00, 0x00, // 0x94: lea r8, [0x13000] (next=0x9B)
         0x48, 0x89, 0xC2, // 0x9B: mov rdx, rax
         0x48, 0x83, 0xC4, 0x58, // 0x9E: add rsp, 0x58
         0xE9, 0x99, 0x00, 0x00, 0x00, // 0xA2: jmp 0x1140 (next=0xA7)
      ];
      code[0x80..0x80 + spill_ok.len()].copy_from_slice(spill_ok);
      // 0x10C0: loads spilled tag into high byte `bh`, then stores unrelated `bl` -> reject.
      let high_load: &[u8] = &[
         0x48, 0x83, 0xEC, 0x58, // 0xC0: sub rsp, 0x58
         0x88, 0x54, 0x24, 0x48, // 0xC4: mov [rsp+0x48], dl
         0xE8, 0x53, 0x00, 0x00, 0x00, // 0xC8: call 0x1120 (next=0xCD)
         0x8A, 0x7C, 0x24, 0x48, // 0xCD: mov bh, [rsp+0x48]
         0x88, 0x58, 0x08, // 0xD1: mov [rax+8], bl
         0x4C, 0x8D, 0x05, 0x25, 0x1F, 0x00, 0x00, // 0xD4: lea r8, [0x13000] (next=0xDB)
         0x48, 0x89, 0xC2, // 0xDB: mov rdx, rax
         0x48, 0x83, 0xC4, 0x58, // 0xDE: add rsp, 0x58
         0xE9, 0x59, 0x00, 0x00, 0x00, // 0xE2: jmp 0x1140 (next=0xE7)
      ];
      code[0xC0..0xC0 + high_load.len()].copy_from_slice(high_load);
      code[0x120] = 0xC3;
      code[0x140] = 0xC3;

      let funcs = [
         (base + 0x1000, base + 0x1000 + high_lane.len()),
         (base + 0x1040, base + 0x1040 + stack_arg_ow.len()),
         (base + 0x1080, base + 0x1080 + spill_ok.len()),
         (base + 0x10C0, base + 0x10C0 + high_load.len()),
         (base + 0x1120, base + 0x1121),
         (base + 0x1140, base + 0x1141),
      ];
      let mut pdata_buf = Vec::new();
      let dummy_vtable = [0u8; 0x30];
      let img = pe64_image(base, &code, &funcs, Some((vtable_addr, &dummy_vtable)), &mut pdata_buf);
      let ix = Index::new(&img, win64);
      let param = win64.arg(1).unwrap();
      let phase = win64.arg(2).unwrap();

      for (addr, expected) in [
         (base + 0x1000, Vec::<isize>::new()),
         (base + 0x1040, Vec::new()),
         (base + 0x1080, vec![8]),
         (base + 0x10C0, Vec::new()),
      ] {
         let func = ix.func(addr).unwrap();
         let (steps, map) = flatten_unrebased_with_addr_map(&ix, &func);
         assert!(
            steps
               .iter()
               .any(|s| s.op == Op::Addr { reg: phase, target: vtable_addr }),
            "fixture {addr:#x} must decode vtable address"
         );
         assert!(
            steps.iter().any(|s| s.op == Op::Jump(base + 0x1140)),
            "fixture {addr:#x} must jump to push target"
         );
         assert_eq!(
            captured_button_offsets(&ix, &func, &steps, &map, param, phase, vtable_addr),
            expected,
            "unexpected capture result for {addr:#x}"
         );
      }
   }

   #[test]
   fn callee_arg_flow_invalidates_overwrites_bypassed_sentinel_and_depth_cutoff() {
      let win64 = Isa::X86_64 { win64: true };
      let base = 0x1_0000;
      let mut code = vec![0xCCu8; 0x100];
      // 0x1000: stores `rdx` at `[rcx+0x10]`, then zeroes `[rcx+0x10]`, returns `rcx`.
      let ow_key: &[u8] = &[
         0x48, 0x89, 0x51, 0x10, // mov [rcx+0x10], rdx
         0x48, 0xC7, 0x41, 0x10, 0x00, 0x00, 0x00, 0x00, // mov qword ptr [rcx+0x10], 0
         0x48, 0x89, 0xC8, // mov rax, rcx
         0xC3, // ret
      ];
      code[..ow_key.len()].copy_from_slice(ow_key);
      // 0x1020: jumps directly to `je` bypassing `cmp rcx, -1`.
      let bypass_sent: &[u8] = &[
         0x45, 0x85, 0xC0, // test r8d, r8d
         0x74, 0x04, // je +4 (jumps directly to second `je`!)
         0x48, 0x83, 0xF9, 0xFF, // cmp rcx, -1
         0x74, 0x04, // je +4 (unkeyed)
         0x48, 0x89, 0xC8, // mov rax, rcx
         0xC3, // ret
         0x31, 0xC0, // xor eax, eax
         0xC3, // ret
      ];
      code[0x20..0x20 + bypass_sent.len()].copy_from_slice(bypass_sent);
      // 0x1040: `outer` forwards `rcx` via `call 0x1060`.
      let outer: &[u8] = &[0xE8, 0x1B, 0x00, 0x00, 0x00, 0xC3];
      code[0x40..0x40 + outer.len()].copy_from_slice(outer);
      // 0x1060: `inner` returns `rcx`.
      let inner: &[u8] = &[0x48, 0x89, 0xC8, 0xC3];
      code[0x60..0x60 + inner.len()].copy_from_slice(inner);
      // 0x1080: writes `rdx` ONLY at `[rcx+0x10]` (field 2, not field 0).
      let write_f2: &[u8] = &[
         0x48, 0x89, 0x51, 0x10, // mov [rcx+0x10], rdx
         0xC3, // ret
      ];
      code[0x80..0x80 + write_f2.len()].copy_from_slice(write_f2);
      // 0x10A0: writes `rdx` at `[rcx]` then tail-jumps to `clobber_sret` (0x10C0) -> invalidated.
      let tail_clobber: &[u8] = &[
         0x48, 0x89, 0x11, // 0xA0: mov [rcx], rdx
         0xE9, 0x18, 0x00, 0x00, 0x00, // 0xA3: jmp 0x10C0 (next=0xA8)
      ];
      code[0xA0..0xA0 + tail_clobber.len()].copy_from_slice(tail_clobber);
      // 0x10C0: `clobber_sret`: zeroes `[rcx]` and returns `rcx`.
      let clobber_sret: &[u8] = &[
         0x48, 0xC7, 0x01, 0x00, 0x00, 0x00, 0x00, // mov qword ptr [rcx], 0
         0x48, 0x89, 0xC8, // mov rax, rcx
         0xC3, // ret
      ];
      code[0xC0..0xC0 + clobber_sret.len()].copy_from_slice(clobber_sret);
      // 0x10E0: writes `rdx` at `[rcx]` then tail-jumps to read-only `inner` (0x1060) -> preserved.
      let tail_ro: &[u8] = &[
         0x48, 0x89, 0x11, // 0xE0: mov [rcx], rdx
         0xE9, 0x78, 0xFF, 0xFF, 0xFF, // 0xE3: jmp 0x1060 (next=0xE8)
      ];
      code[0xE0..0xE0 + tail_ro.len()].copy_from_slice(tail_ro);

      let funcs = [
         (base + 0x1000, base + 0x1000 + ow_key.len()),
         (base + 0x1020, base + 0x1020 + bypass_sent.len()),
         (base + 0x1040, base + 0x1040 + outer.len()),
         (base + 0x1060, base + 0x1060 + inner.len()),
         (base + 0x1080, base + 0x1080 + write_f2.len()),
         (base + 0x10A0, base + 0x10A0 + tail_clobber.len()),
         (base + 0x10C0, base + 0x10C0 + clobber_sret.len()),
         (base + 0x10E0, base + 0x10E0 + tail_ro.len()),
      ];
      let mut pdata_buf = Vec::new();
      let img = pe64_image(base, &code, &funcs, None, &mut pdata_buf);
      let ix = Index::new(&img, win64);
      let mut memo = HashMap::new();
      let mut active = HashSet::new();

      let (ow, _) = callee_arg_flow(&ix, base + 0x1000, 1, false, 3, &mut memo, &mut active);
      assert!(!ow.ret);
      assert_eq!(ow.mut_fields, [0; 4]);

      let (bp, _) = callee_arg_flow(&ix, base + 0x1020, 0, true, 3, &mut memo, &mut active);
      assert!(!bp.ret);

      let (shallow, trunc) = callee_arg_flow(&ix, base + 0x1040, 0, false, 1, &mut memo, &mut active);
      assert!(!shallow.ret);
      assert!(trunc);
      let (deep, trunc2) = callee_arg_flow(&ix, base + 0x1040, 0, false, 5, &mut memo, &mut active);
      assert!(deep.ret);
      assert!(!trunc2);

      // Field-precise mutation summary: `[rcx + 0x10]` marks field bit 2 (`1 << 2`), NOT bit 0.
      let (f2, _) = callee_arg_flow(&ix, base + 0x1080, 1, false, 3, &mut memo, &mut active);
      assert_eq!(f2.mut_fields[0], 1 << 2);
      assert_eq!(f2.sret_fields, 1 << 2);

      // External tail jump to mutating callee invalidates pre-jump `[rcx]` fact,
      // whereas a read-only leaf tail jump preserves it.
      let (tc, _) = callee_arg_flow(&ix, base + 0x10A0, 1, false, 3, &mut memo, &mut active);
      assert_eq!(tc.sret_fields, 0);
      let (tro, _) = callee_arg_flow(&ix, base + 0x10E0, 1, false, 3, &mut memo, &mut active);
      assert_eq!(tro.sret_fields, 1);
   }

   #[test]
   #[expect(clippy::too_many_lines, reason = "regression suite of parser fixtures sharing one synthetic PE64 image")]
   fn callee_parses_key_attrs_rejects_noop_push_and_unrelated_zero_exit() {
      let win64 = Isa::X86_64 { win64: true };
      let base = 0x1_0000;
      let mut code = vec![0xCCu8; 0x380];
      // 0x1000: valid single-token parser copying all 24 bytes of the Vec header to `sret`
      // after calling `real_push` (0x1280).
      let good_parser: &[u8] = &[
         0x48, 0x83, 0xEC, 0x48, // 0x00: sub rsp, 0x48
         0x48, 0x89, 0xCB, // 0x04: mov rbx, rcx (sret)
         0x48, 0x89, 0xD6, // 0x07: mov rsi, rdx (key_ptr)
         0x4C, 0x89, 0xC7, // 0x0A: mov rdi, r8  (key_len)
         0x48, 0xC7, 0x44, 0x24, 0x20, 0x00, 0x00, 0x00, 0x00, // 0x0D: mov [rsp+0x20], 0 (cap)
         0x48, 0xC7, 0x44, 0x24, 0x30, 0x00, 0x00, 0x00, 0x00, // 0x16: mov [rsp+0x30], 0 (len)
         0x48, 0x85, 0xFF, // 0x1F: test rdi, rdi
         0x74, 0x17, // 0x22: je +0x17 -> 0x3B
         0x48, 0x8D, 0x4C, 0x24, 0x20, // 0x24: lea rcx, [rsp+0x20]
         0x48, 0x89, 0xF2, // 0x29: mov rdx, rsi
         0x49, 0x89, 0xF8, // 0x2C: mov r8, rdi
         0xE8, 0x4C, 0x02, 0x00, 0x00, // 0x2F: call 0x1280 (real_push, next=0x34)
         0x31, 0xFF, // 0x34: xor edi, edi
         0x90, // 0x36: nop
         0xEB, 0xE6, // 0x37: jmp -0x1A -> 0x1F
         0x90, 0x90, // 0x39: nop; nop
         0x0F, 0x10, 0x44, 0x24, 0x20, // 0x3B: movups xmm0, [rsp+0x20]
         0x0F, 0x11, 0x03, // 0x40: movups [rbx], xmm0
         0x48, 0x8B, 0x44, 0x24, 0x30, // 0x43: mov rax, [rsp+0x30]
         0x48, 0x89, 0x43, 0x10, // 0x48: mov [rbx+0x10], rax
         0x48, 0x89, 0xD8, // 0x4C: mov rax, rbx
         0x48, 0x83, 0xC4, 0x48, // 0x4F: add rsp, 0x48
         0xC3, // 0x53: ret
      ];
      code[..good_parser.len()].copy_from_slice(good_parser);

      // 0x1060: identical parser calling `noop_push` (0x12A0) -> must reject.
      let mut noop_parser = good_parser.to_vec();
      noop_parser[0x30..0x34].copy_from_slice(&(0x2A0i32 - 0x94).to_le_bytes());
      code[0x60..0x60 + noop_parser.len()].copy_from_slice(&noop_parser);

      // 0x10C0: identical parser calling `real_push` (0x1280), but zero-exit tests unrelated `r9`.
      let mut unrelated_zero = good_parser.to_vec();
      unrelated_zero[0x1F..0x22].copy_from_slice(&[0x4D, 0x85, 0xC9]); // test r9, r9
      unrelated_zero[0x30..0x34].copy_from_slice(&(0x280i32 - 0xF4).to_le_bytes());
      code[0xC0..0xC0 + unrelated_zero.len()].copy_from_slice(&unrelated_zero);

      // 0x1120: copies only 16 bytes (`[rsp+0x20..+0x30)`), omitting `len` at `[rbx+0x10]` -> reject.
      let mut partial_sret = good_parser.to_vec();
      partial_sret[0x30..0x34].copy_from_slice(&(0x280i32 - 0x154).to_le_bytes());
      partial_sret[0x43..0x4C].fill(0x90);
      code[0x120..0x120 + partial_sret.len()].copy_from_slice(&partial_sret);

      // 0x1180: copies 24 bytes, then zeroes `[rbx+0x10]` before returning -> reject.
      let mut post_ow: Vec<u8> = good_parser[..0x4C].to_vec();
      post_ow[0x30..0x34].copy_from_slice(&(0x280i32 - 0x1B4).to_le_bytes());
      post_ow.extend_from_slice(&[
         0x48, 0xC7, 0x43, 0x10, 0x00, 0x00, 0x00, 0x00, // mov qword ptr [rbx+0x10], 0
         0x48, 0x89, 0xD8, // mov rax, rbx
         0x48, 0x83, 0xC4, 0x48, // add rsp, 0x48
         0xC3, // ret
      ]);
      code[0x180..0x180 + post_ow.len()].copy_from_slice(&post_ow);

      // 0x1200: computes `lea rdi, [r8 - 18]` so entry `key_len = 18` produces 0 and exits empty -> reject.
      let sub18_parser: &[u8] = &[
         0x48, 0x83, 0xEC, 0x48, // 0x00: sub rsp, 0x48
         0x48, 0x89, 0xCB, // 0x04: mov rbx, rcx
         0x48, 0x89, 0xD6, // 0x07: mov rsi, rdx
         0x49, 0x8D, 0x78, 0xEE, // 0x0A: lea rdi, [r8 - 18]
         0x48, 0xC7, 0x44, 0x24, 0x20, 0x00, 0x00, 0x00, 0x00, // 0x0E: mov [rsp+0x20], 0
         0x48, 0xC7, 0x44, 0x24, 0x30, 0x00, 0x00, 0x00, 0x00, // 0x17: mov [rsp+0x30], 0
         0x48, 0x85, 0xFF, // 0x20: test rdi, rdi
         0x74, 0x17, // 0x23: je +0x17 -> 0x3C
         0x48, 0x8D, 0x4C, 0x24, 0x20, // 0x25: lea rcx, [rsp+0x20]
         0x48, 0x89, 0xF2, // 0x2A: mov rdx, rsi
         0x49, 0x89, 0xF8, // 0x2D: mov r8, rdi
         0xE8, 0x4B, 0x00, 0x00, 0x00, // 0x30: call 0x1280 (next=0x235)
         0x31, 0xFF, // 0x35: xor edi, edi
         0x90, // 0x37: nop
         0xEB, 0xE6, // 0x38: jmp -0x1A -> 0x20
         0x90, 0x90, // 0x3A: nop; nop
         0x0F, 0x10, 0x44, 0x24, 0x20, // 0x3C: movups xmm0, [rsp+0x20]
         0x0F, 0x11, 0x03, // 0x41: movups [rbx], xmm0
         0x48, 0x8B, 0x44, 0x24, 0x30, // 0x44: mov rax, [rsp+0x30]
         0x48, 0x89, 0x43, 0x10, // 0x49: mov [rbx+0x10], rax
         0x48, 0x89, 0xD8, // 0x4D: mov rax, rbx
         0x48, 0x83, 0xC4, 0x48, // 0x50: add rsp, 0x48
         0xC3, // 0x54: ret
      ];
      code[0x200..0x200 + sub18_parser.len()].copy_from_slice(sub18_parser);

      // 0x1280: `real_push`: indexes `buf` (`[rcx+8]`) by `len` (`[rcx+0x10]`), writes `rdx`, increments `len`.
      let real_push: &[u8] = &[
         0x4C, 0x8B, 0x51, 0x08, // mov r10, [rcx+8]
         0x48, 0x8B, 0x41, 0x10, // mov rax, [rcx+0x10]
         0x4D, 0x8D, 0x14, 0xC2, // lea r10, [r10 + rax*8]
         0x49, 0x89, 0x12, // mov [r10], rdx
         0x48, 0xFF, 0xC0, // inc rax
         0x48, 0x89, 0x41, 0x10, // mov [rcx+0x10], rax
         0xC3, // ret
      ];
      code[0x280..0x280 + real_push.len()].copy_from_slice(real_push);
      // 0x12A0: `noop_push`.
      code[0x2A0] = 0xC3;
      // 0x12C0: `cap_only_push`: indexes `buf` by `len` (`[rcx+0x10]`) but increments `cap` (`[rcx+0]`).
      let cap_only_push: &[u8] = &[
         0x4C, 0x8B, 0x51, 0x08, // mov r10, [rcx+8]
         0x48, 0x8B, 0x41, 0x10, // mov rax, [rcx+0x10]
         0x4D, 0x8D, 0x14, 0xC2, // lea r10, [r10 + rax*8]
         0x49, 0x89, 0x12, // mov [r10], rdx
         0x48, 0x8B, 0x01, // mov rax, [rcx] (cap)
         0x48, 0xFF, 0xC0, // inc rax
         0x48, 0x89, 0x01, // mov [rcx], rax
         0xC3, // ret
      ];
      code[0x2C0..0x2C0 + cap_only_push.len()].copy_from_slice(cap_only_push);
      // 0x12F0: `mutating_empty_check`: writes `[rcx+0x10]` before returning 0 -> must NOT certify read-only zero.
      let mutating_empty: &[u8] = &[
         0x48, 0xC7, 0x41, 0x10, 0x01, 0x00, 0x00, 0x00, // mov qword ptr [rcx+0x10], 1
         0x31, 0xC0, // xor eax, eax
         0xC3, // ret
      ];
      code[0x2F0..0x2F0 + mutating_empty.len()].copy_from_slice(mutating_empty);
      // 0x1310: `ro_empty_check`: returns `[rcx+0x10]` without mutating -> certified read-only zero on empty vec.
      let ro_empty: &[u8] = &[
         0x48, 0x8B, 0x41, 0x10, // mov rax, [rcx+0x10]
         0xC3, // ret
      ];
      code[0x310..0x310 + ro_empty.len()].copy_from_slice(ro_empty);

      let funcs = [
         (base + 0x1000, base + 0x1000 + good_parser.len()),
         (base + 0x1060, base + 0x1060 + noop_parser.len()),
         (base + 0x10C0, base + 0x10C0 + unrelated_zero.len()),
         (base + 0x1120, base + 0x1120 + partial_sret.len()),
         (base + 0x1180, base + 0x1180 + post_ow.len()),
         (base + 0x1200, base + 0x1200 + sub18_parser.len()),
         (base + 0x1280, base + 0x1280 + real_push.len()),
         (base + 0x12A0, base + 0x12A1),
         (base + 0x12C0, base + 0x12C0 + cap_only_push.len()),
         (base + 0x12F0, base + 0x12F0 + mutating_empty.len()),
         (base + 0x1310, base + 0x1310 + ro_empty.len()),
      ];
      let mut pdata_buf = Vec::new();
      let img = pe64_image(base, &code, &funcs, None, &mut pdata_buf);
      let ix = Index::new(&img, win64);
      let mut memo = HashMap::new();
      let mut active = HashSet::new();

      assert!(callee_parses_key_attrs(&ix, base + 0x1000, 1, 5, &mut memo, &mut active));
      assert!(!callee_parses_key_attrs(&ix, base + 0x1060, 1, 5, &mut memo, &mut active));
      assert!(!callee_parses_key_attrs(&ix, base + 0x10C0, 1, 5, &mut memo, &mut active));
      assert!(!callee_parses_key_attrs(&ix, base + 0x1120, 1, 5, &mut memo, &mut active));
      assert!(!callee_parses_key_attrs(&ix, base + 0x1180, 1, 5, &mut memo, &mut active));
      assert!(!callee_parses_key_attrs(&ix, base + 0x1200, 1, 5, &mut memo, &mut active));
      assert!(callee_pushes_key_to_vec(&ix, base + 0x1280, 1, 0b101, 4, &mut memo, &mut active));
      assert!(!callee_pushes_key_to_vec(&ix, base + 0x12C0, 1, 0b101, 4, &mut memo, &mut active));
      assert!(!callee_returns_zero_on_empty_vec(&ix, base + 0x12F0, 0b101));
      assert!(callee_returns_zero_on_empty_vec(&ix, base + 0x1310, 0b101));
   }

   #[test]
   fn win64_stack_arg_bytes_bounds_negative_ptr_child_writes_and_rejects_fifth_arg_escape() {
      let win64 = Isa::X86_64 { win64: true };
      let base = 0x1_0000;
      let mut code = vec![0xCCu8; 0x160];
      // 0x1000: passes `rsp - 8` (`entry_rsp - 0x10 + 8 = entry_rsp - 8`) to `child_38` (0x10E0)
      // which writes 8 bytes at `[rcx + 0x38]` -> lands at `entry_rsp + 0x30..0x38` => `Some(0x10)`.
      let neg_ptr_oob: &[u8] = &[
         0x48, 0x83, 0xEC, 0x28, // 0x00: sub rsp, 0x28 (sp = -0x28)
         0x48, 0x8D, 0x4C, 0x24, 0x20, // 0x04: lea rcx, [rsp+0x20] (= entry_rsp - 8)
         0xE8, 0xD2, 0x00, 0x00, 0x00, // 0x09: call 0x10E0 (next=0x0E)
         0x48, 0x83, 0xC4, 0x28, // 0x0E: add rsp, 0x28
         0xC3, // 0x12: ret
      ];
      code[..neg_ptr_oob.len()].copy_from_slice(neg_ptr_oob);
      // 0x1020: passes `entry_rsp - 0x40` to `child_38` (writes `[rcx+0x38..+0x40]` -> `-8..0 < 0x28`) => `Some(0)`.
      let neg_ptr_safe: &[u8] = &[
         0x48, 0x83, 0xEC, 0x68, // 0x20: sub rsp, 0x68 (sp = -0x68)
         0x48, 0x8D, 0x4C, 0x24, 0x28, // 0x24: lea rcx, [rsp+0x28] (= entry_rsp - 0x40)
         0xE8, 0xB2, 0x00, 0x00, 0x00, // 0x29: call 0x10E0 (next=0x2E)
         0x48, 0x83, 0xC4, 0x68, // 0x2E: add rsp, 0x68
         0xC3, // 0x32: ret
      ];
      code[0x20..0x20 + neg_ptr_safe.len()].copy_from_slice(neg_ptr_safe);
      // 0x1040: passes `entry_rsp - 8` to non-leaf `child_unbounded` (0x1100) => `None`.
      let neg_ptr_unbounded: &[u8] = &[
         0x48, 0x83, 0xEC, 0x28, // 0x40: sub rsp, 0x28
         0x48, 0x8D, 0x4C, 0x24, 0x20, // 0x44: lea rcx, [rsp+0x20]
         0xE8, 0xB2, 0x00, 0x00, 0x00, // 0x49: call 0x1100 (next=0x4E)
         0x48, 0x83, 0xC4, 0x28, // 0x4E: add rsp, 0x28
         0xC3, // 0x52: ret
      ];
      code[0x40..0x40 + neg_ptr_unbounded.len()].copy_from_slice(neg_ptr_unbounded);
      // 0x1060: passes frame pointer `[rsp+0x58]` (`entry_rsp + 0x20`) as 5th stack arg -> `None`.
      let fifth_arg_escape: &[u8] = &[
         0x48, 0x83, 0xEC, 0x38, // 0x60: sub rsp, 0x38
         0x48, 0x8D, 0x44, 0x24, 0x58, // 0x64: lea rax, [rsp+0x58]
         0x48, 0x89, 0x44, 0x24, 0x20, // 0x69: mov [rsp+0x20], rax
         0xE8, 0xAD, 0x00, 0x00, 0x00, // 0x6E: call 0x1120 (next=0x73)
         0x48, 0x83, 0xC4, 0x38, // 0x73: add rsp, 0x38
         0xC3, // 0x77: ret
      ];
      code[0x60..0x60 + fifth_arg_escape.len()].copy_from_slice(fifth_arg_escape);
      // 0x1080: vector-writing `__chkstk` candidate (`xorps xmm0, xmm0`) must be rejected.
      let vec_chkstk: &[u8] = &[
         0x48, 0x83, 0xEC, 0x10, // sub rsp, 0x10
         0x65, 0x4C, 0x8B, 0x14, 0x25, 0x10, 0x00, 0x00, 0x00, // mov r10, gs:[0x10]
         0x0F, 0x57, 0xC0, // xorps xmm0, xmm0
         0x48, 0x83, 0xC4, 0x10, // add rsp, 0x10
         0xC3, // ret
      ];
      code[0x80..0x80 + vec_chkstk.len()].copy_from_slice(vec_chkstk);
      // 0x10E0: `child_38`: writes 8 bytes at `[rcx + 0x38]` and returns.
      let child_38: &[u8] = &[
         0x48, 0xC7, 0x41, 0x38, 0x00, 0x00, 0x00, 0x00, // mov qword ptr [rcx+0x38], 0
         0xC3, // ret
      ];
      code[0xE0..0xE0 + child_38.len()].copy_from_slice(child_38);
      // 0x1100: `child_unbounded`: calls 0x1120.
      let child_unbounded: &[u8] = &[
         0x48, 0x83, 0xEC, 0x28, // sub rsp, 0x28
         0xE8, 0x17, 0x00, 0x00, 0x00, // call 0x1120 (next=0x109)
         0x48, 0x83, 0xC4, 0x28, // add rsp, 0x28
         0xC3, // ret
      ];
      code[0x100..0x100 + child_unbounded.len()].copy_from_slice(child_unbounded);
      // 0x1120: leaf `ret`.
      code[0x120] = 0xC3;

      let funcs = [
         (base + 0x1000, base + 0x1000 + neg_ptr_oob.len()),
         (base + 0x1020, base + 0x1020 + neg_ptr_safe.len()),
         (base + 0x1040, base + 0x1040 + neg_ptr_unbounded.len()),
         (base + 0x1060, base + 0x1060 + fifth_arg_escape.len()),
         (base + 0x1080, base + 0x1080 + vec_chkstk.len()),
         (base + 0x10E0, base + 0x10E0 + child_38.len()),
         (base + 0x1100, base + 0x1100 + child_unbounded.len()),
         (base + 0x1120, base + 0x1121),
      ];
      let mut pdata_buf = Vec::new();
      let img = pe64_image(base, &code, &funcs, None, &mut pdata_buf);
      let ix = Index::new(&img, win64);

      assert_eq!(win64_callee_stack_arg_bytes(&ix, base + 0x1000), Some(0x10));
      assert_eq!(win64_callee_stack_arg_bytes(&ix, base + 0x1020), Some(0));
      assert_eq!(win64_callee_stack_arg_bytes(&ix, base + 0x1040), None);
      assert_eq!(win64_callee_stack_arg_bytes(&ix, base + 0x1060), None);
      assert!(!op::x86_is_chkstk(&img, base + 0x1080, None));
   }

   #[test]
   #[expect(clippy::too_many_lines, reason = "regression suite of spill and provenance fixtures sharing one synthetic PE64 image")]
   fn resolve_param_and_wrapper_provenance_handle_high_byte_spills_and_event_reloads() {
      let win64 = Isa::X86_64 { win64: true };
      let base = 0x1_0000;
      let mut code = vec![0xCCu8; 0x180];
      // 0x1000: spills `ah` (1 from `eax = 0x0102`) at `[rsp+0x40]`, loads into `edx`, calls `0x1140`.
      let ah_spill: &[u8] = &[
         0x48, 0x83, 0xEC, 0x58, // 0x00: sub rsp, 0x58
         0xB8, 0x02, 0x01, 0x00, 0x00, // 0x04: mov eax, 0x0102
         0x88, 0x64, 0x24, 0x40, // 0x09: mov [rsp+0x40], ah
         0x0F, 0xB6, 0x54, 0x24, 0x40, // 0x0D: movzx edx, byte ptr [rsp+0x40]
         0xE8, 0x29, 0x01, 0x00, 0x00, // 0x12: call 0x1140 (next=0x17)
         0x48, 0x83, 0xC4, 0x58, // 0x17: add rsp, 0x58
         0xC3, // 0x1B: ret
      ];
      code[..ah_spill.len()].copy_from_slice(ah_spill);
      // 0x1020: spills `al` (2 from `eax = 0x0102`) at `[rsp+0x40]`, loads into `edx`, calls `0x1140`.
      let mut low_spill = ah_spill.to_vec();
      low_spill[0x0A] = 0x44; // mov [rsp+0x40], al
      low_spill[0x13..0x17].copy_from_slice(&(0x140i32 - 0x37).to_le_bytes());
      code[0x20..0x20 + low_spill.len()].copy_from_slice(&low_spill);
      // 0x1040: spills `1` at `[rsp+0x48]`, passes `&[rsp+0x40]` to mutating helper `0x1140`,
      // reloads `[rsp+0x48]` -> Unknown.
      let exposed_tag: &[u8] = &[
         0x48, 0x83, 0xEC, 0x58, // 0x40: sub rsp, 0x58
         0xC6, 0x44, 0x24, 0x48, 0x01, // 0x44: mov byte ptr [rsp+0x48], 1
         0x48, 0x8D, 0x4C, 0x24, 0x40, // 0x49: lea rcx, [rsp+0x40]
         0xE8, 0xED, 0x00, 0x00, 0x00, // 0x4E: call 0x1140 (next=0x53)
         0x0F, 0xB6, 0x54, 0x24, 0x48, // 0x53: movzx edx, byte ptr [rsp+0x48]
         0xE8, 0xE3, 0x00, 0x00, 0x00, // 0x58: call 0x1140 (next=0x5D)
         0x48, 0x83, 0xC4, 0x58, // 0x5D: add rsp, 0x58
         0xC3, // 0x61: ret
      ];
      code[0x40..0x40 + exposed_tag.len()].copy_from_slice(exposed_tag);
      // 0x1080: same spill/reload WITHOUT exposing `[rsp+0x40]` -> Imm(1).
      let safe_tag: &[u8] = &[
         0x48, 0x83, 0xEC, 0x58, // 0x80: sub rsp, 0x58
         0xC6, 0x44, 0x24, 0x48, 0x01, // 0x84: mov byte ptr [rsp+0x48], 1
         0xE8, 0xB2, 0x00, 0x00, 0x00, // 0x89: call 0x1140 (next=0x8E)
         0x0F, 0xB6, 0x54, 0x24, 0x48, // 0x8E: movzx edx, byte ptr [rsp+0x48]
         0xE8, 0xA8, 0x00, 0x00, 0x00, // 0x93: call 0x1140 (next=0x98)
         0x48, 0x83, 0xC4, 0x58, // 0x98: add rsp, 0x58
         0xC3, // 0x9C: ret
      ];
      code[0x80..0x80 + safe_tag.len()].copy_from_slice(safe_tag);
      // 0x10C0: wrapper spills `rdx` (event) at `[rsp+0x40]`, calls disjoint helper `0x1140`,
      // reloads `rdx = [rsp+0x40]`, compares `byte ptr [rdx+0x10], 2`, returns -> event restored.
      let wrapper_spill: &[u8] = &[
         0x48, 0x83, 0xEC, 0x58, // 0xC0: sub rsp, 0x58
         0x48, 0x89, 0x54, 0x24, 0x40, // 0xC4: mov [rsp+0x40], rdx
         0xE8, 0x72, 0x00, 0x00, 0x00, // 0xC9: call 0x1140 (hovered, idx=2, next=0xCE)
         0x48, 0x8B, 0x54, 0x24, 0x40, // 0xCE: mov rdx, [rsp+0x40]
         0x80, 0x7A, 0x10, 0x02, // 0xD3: cmp byte ptr [rdx+0x10], 2
         0x48, 0x83, 0xC4, 0x58, // 0xD7: add rsp, 0x58
         0xC3, // 0xDB: ret
      ];
      code[0xC0..0xC0 + wrapper_spill.len()].copy_from_slice(wrapper_spill);
      // 0x1100: same wrapper but exposes `&[rsp+0x40]` in `rcx` before call -> event dropped.
      let wrapper_exposed: &[u8] = &[
         0x48, 0x83, 0xEC, 0x58, // 0x100: sub rsp, 0x58
         0x48, 0x89, 0x54, 0x24, 0x40, // 0x104: mov [rsp+0x40], rdx
         0x48, 0x8D, 0x4C, 0x24, 0x40, // 0x109: lea rcx, [rsp+0x40]
         0xE8, 0x2D, 0x00, 0x00, 0x00, // 0x10E: call 0x1140 (hovered, idx=3, next=0x113)
         0x48, 0x8B, 0x54, 0x24, 0x40, // 0x113: mov rdx, [rsp+0x40]
         0x80, 0x7A, 0x10, 0x02, // 0x118: cmp byte ptr [rdx+0x10], 2
         0x48, 0x83, 0xC4, 0x58, // 0x11C: add rsp, 0x58
         0xC3, // 0x120: ret
      ];
      code[0x100..0x100 + wrapper_exposed.len()].copy_from_slice(wrapper_exposed);
      // 0x1140: mutating leaf (`mov [rcx], eax; ret`) -> stack_arg_bytes = Some(0), non-RO.
      let helper: &[u8] = &[0x89, 0x01, 0xC3];
      code[0x140..0x140 + helper.len()].copy_from_slice(helper);

      let funcs = [
         (base + 0x1000, base + 0x1000 + ah_spill.len()),
         (base + 0x1020, base + 0x1020 + low_spill.len()),
         (base + 0x1040, base + 0x1040 + exposed_tag.len()),
         (base + 0x1080, base + 0x1080 + safe_tag.len()),
         (base + 0x10C0, base + 0x10C0 + wrapper_spill.len()),
         (base + 0x1100, base + 0x1100 + wrapper_exposed.len()),
         (base + 0x1140, base + 0x1140 + helper.len()),
      ];
      let mut pdata_buf = Vec::new();
      let img = pe64_image(base, &code, &funcs, None, &mut pdata_buf);
      let ix = Index::new(&img, win64);
      let param = win64.arg(1).unwrap();
      let callee = base + 0x1140;

      let f_ah = ix.func(base + 0x1000).unwrap();
      let ah_val = resolve_param_at_call(
         &ix,
         &f_ah,
         CallEdge {
            caller: f_ah.start,
            index:  4,
            callee,
         },
         param,
      );
      assert_ne!(ah_val, TagFlowVal::Imm(2));
      assert_eq!(ah_val, TagFlowVal::Imm(1));

      let f_low = ix.func(base + 0x1020).unwrap();
      assert_eq!(
         resolve_param_at_call(
            &ix,
            &f_low,
            CallEdge {
               caller: f_low.start,
               index:  4,
               callee,
            },
            param,
         ),
         TagFlowVal::Imm(2)
      );

      let f_exp = ix.func(base + 0x1040).unwrap();
      assert_eq!(
         resolve_param_at_call(
            &ix,
            &f_exp,
            CallEdge {
               caller: f_exp.start,
               index:  5,
               callee,
            },
            param,
         ),
         TagFlowVal::Unknown
      );

      let f_safe = ix.func(base + 0x1080).unwrap();
      assert_eq!(
         resolve_param_at_call(
            &ix,
            &f_safe,
            CallEdge {
               caller: f_safe.start,
               index:  4,
               callee,
            },
            param,
         ),
         TagFlowVal::Imm(1)
      );

      let self_arg = win64.arg(0);
      let f_ws = ix.func(base + 0x10C0).unwrap();
      let (s_ws, m_ws) = flatten_unrebased_with_addr_map(&ix, &f_ws);
      let r_ws = f_ws.start..f_ws.end;
      let prov_ws = wrapper_pointer_provenance(
         &ix,
         &WrapperCfg {
            steps: &s_ws,
            by_addr: &m_ws,
            range: &r_ws,
            hovered_idx: 2,
         },
         self_arg,
         param,
      )
      .unwrap();
      assert_ne!(prov_ws[4].1 & (1 << param), 0);

      let f_exp_wrap = ix.func(base + 0x1100).unwrap();
      let (s_exp_wrap, m_exp_wrap) = flatten_unrebased_with_addr_map(&ix, &f_exp_wrap);
      let r_exp_wrap = f_exp_wrap.start..f_exp_wrap.end;
      let prov_exp_wrap = wrapper_pointer_provenance(
         &ix,
         &WrapperCfg {
            steps: &s_exp_wrap,
            by_addr: &m_exp_wrap,
            range: &r_exp_wrap,
            hovered_idx: 3,
         },
         self_arg,
         param,
      )
      .unwrap();
      assert_eq!(prov_exp_wrap[5].1 & (1 << param), 0);
   }

   #[test]
   fn resolve_left_button_tag_uses_scroll_fallback_when_backdrop_tags_unavailable() {
      assert_eq!(resolve_left_button_tag(&BackdropRoute::Backdrop(None), Some(0), 1), Some(0));
      assert_eq!(resolve_left_button_tag(&BackdropRoute::Backdrop(None), Some(1), 1), None);
      assert_eq!(resolve_left_button_tag(&BackdropRoute::Bypassed, Some(0), 1), Some(0));
      let mut tags = BTreeSet::new();
      tags.insert(0);
      assert_eq!(resolve_left_button_tag(&BackdropRoute::Backdrop(Some(tags.clone())), Some(0), 1), Some(0));
      assert_eq!(resolve_left_button_tag(&BackdropRoute::Backdrop(Some(tags)), Some(2), 1), None);
   }
}
