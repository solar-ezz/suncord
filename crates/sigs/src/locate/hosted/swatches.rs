//! Discord's `hosted::color::ColorSwatches`: a row of preset swatches beside a
//! custom one, whose popout draws what the caller hands it.
//!
//! Read off the folder settings, which build one with its id as a literal,
//! then set it up through small builders: a flag, the color the custom swatch
//! shows, and the closures it calls. Each builder takes the return slot and
//! the swatches, writes its field and copies the swatches across.

use crate::{
   Found,
   index::{
      Func,
      Index,
      Op,
      Reg,
      Value,
      flow::Val,
   },
   layout,
   locate::{
      arg_offset,
      hosted::{
         anchored_calls,
         anchored_new,
         extent,
         inlined,
         stores_through,
      },
      regs_of,
      seeded_steps,
   },
};

const ANCHOR: &[u8] = b"folder-color";
/// The most bytes a builder setting a plain field runs to, 0x24 on Windows.
const MOST_SETTER: usize = 0x40;
/// The most bytes a builder boxing closures runs to, 0x1f8 on Linux.
const MOST_BUILDER: usize = 0x400;
/// The most bytes of the wrapper the folder settings reach `into_any` through,
/// 0x6a on Windows.
const MOST_WRAP: usize = 0x200;
/// How many calls after `new` the folder settings finish the swatches in.
const REACH: usize = 24;
/// A closure field is an `Rc` followed by its vtable.
const VTABLE: isize = 8;
const CLOSURE: usize = 16;
/// The custom color is an `Option<u32>`: its tag, then the color.
const CUSTOM: usize = 8;

/// Discord's `ColorSwatches` builders and fields. Each builder takes its
/// return slot first.
#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
pub struct ColorSwatches {
   /// `new(sret, id ptr, id len, default, &Vec<u32>, value)`: the id as a
   /// `&'static str`, then the default swatch's color, the presets (moved in)
   /// and the picked color, each as 0xRRGGBB.
   pub new:        usize,
   /// `into_any_element(sret, &self, &Location)`.
   pub into_any:   usize,
   pub size:       usize,
   /// `bool`, which the folder settings set right after `new`.
   pub flag:       usize,
   /// `Option<u32>`, tag then color: what the custom swatch shows, which the
   /// folder settings set when the picked color isn't a preset.
   pub custom:     usize,
   /// `Option<Rc<dyn Fn(u32, &mut Window, &mut App)>>`, called with a picked
   /// swatch's color.
   pub on_change:  usize,
   /// `Rc<dyn Fn(&mut Window, &mut App) -> AnyElement>`, what the custom
   /// swatch's popout draws, then an `Option<Rc<dyn Fn(bool, &mut Window, &mut
   /// App)>>` told when the popout opens and closes.
   pub popout:     usize,
   /// `bool` set with `popout`.
   pub has_popout: usize,
}

/// The builders, or `None` on a build that inlines `new`.
pub fn color_swatches(ix: &Index<'_>) -> Found<Option<ColorSwatches>> {
   let (page, hit, calls) = anchored_calls(ix, ANCHOR)?;
   if inlined(ix, &page, hit) {
      return Ok(None);
   }
   let new = anchored_new(&calls, hit, ANCHOR)
      .map_err(|news| format!("{page:?} makes ColorSwatches through {news:x?}"))?;
   let size = extent(ix, new, 8)?;
   if size > layout::SCRATCH_CAP {
      return Err(format!(
         "ColorSwatches is {size:#x} bytes, the runtime reserves {:#x}",
         layout::SCRATCH_CAP
      ));
   }
   let after = after_new(&page, new);
   let near = &after[..after.len().min(REACH)];
   let (flag, custom) = fields(ix, near, size)?;
   let (on_change, popout, has_popout) = closures(ix, near, size)?;
   let into_any = into_any(ix, &after)?;
   fit(size, [
      ("flag", flag, 1),
      ("custom color", custom, CUSTOM),
      ("on_change", on_change, CLOSURE),
      ("popout", popout, 2 * CLOSURE),
      ("popout flag", has_popout, 1),
   ])?;
   Ok(Some(ColorSwatches {
      new,
      into_any,
      size,
      flag,
      custom,
      on_change,
      popout,
      has_popout,
   }))
}

/// What `page` calls after `new`, in order, as its own instructions name them:
/// on arm64 the setters are frameless and end in `b memcpy`, which the index
/// takes for outlined stubs.
fn after_new(page: &Func<'_>, new: usize) -> Vec<usize> {
   page
      .steps()
      .iter()
      .filter_map(|step| {
         match step.op {
            Op::Call(callee) => Some(callee),
            _ => None,
         }
      })
      .skip_while(|&callee| callee != new)
      .skip(1)
      .collect()
}

/// The flag, the one byte a small builder writes from its argument, and the
/// custom color, the two words another writes side by side. Each copies the
/// whole `size` bytes across, which tells it from an outlined stub.
fn fields(ix: &Index<'_>, callees: &[usize], size: usize) -> Found<(usize, usize)> {
   let this = ix.isa.slot_arg(0).ok_or("no argument registers")?;
   let size = u64::try_from(size).map_err(|err| err.to_string())?;
   let mut flags = Vec::new();
   let mut customs = Vec::new();
   for &callee in callees {
      let Ok(func) = ix.func(callee) else {
         continue;
      };
      let copies = func
         .steps()
         .iter()
         .any(|step| matches!(step.op, Op::Imm { value, .. } if value == size));
      if func.size() > MOST_SETTER || !copies {
         continue;
      }
      let Ok(stores) = stores_through(ix, callee, this) else {
         continue;
      };
      let passed = stores
         .iter()
         .filter(|store| store.value.is_none())
         .collect::<Vec<_>>();
      match passed[..] {
         [one] if one.size == 1 => flags.push(one.offset),
         [a, b] if a.size == 4 && b.size == 4 && (b.offset - a.offset).abs() == 4 => {
            let at = a.offset.min(b.offset);
            tag_first(ix, callee, at)?;
            customs.push(at);
         },
         _ => {},
      }
   }
   flags.dedup();
   customs.dedup();
   let ([flag], [custom]) = (&flags[..], &customs[..]) else {
      return Err(format!(
         "ColorSwatches setters: flags {flags:x?}, custom colors {customs:x?}"
      ));
   };
   Ok((field(*flag)?, field(*custom)?))
}

/// Checks that `setter` stores the tag, the argument after the swatches, at
/// `at` and the color, the one after it, in the next word: Rust doesn't fix
/// how an `Option<u32>` lays out, so the runtime writes it the way Discord
/// does.
fn tag_first(ix: &Index<'_>, setter: usize, at: isize) -> Found<()> {
   let (Some(tag), Some(color)) = (ix.isa.slot_arg(1), ix.isa.slot_arg(2)) else {
      return Err("no argument registers".to_owned());
   };
   let steps = seeded_steps(ix, ix.func(setter)?.flat_steps(), &[(tag, 0), (color, 4)]);
   let regs = regs_of(ix, &steps);
   let mut words = Vec::new();
   for (step, regs) in steps.iter().zip(&regs) {
      let arg = |reg: Reg| arg_offset(regs[usize::from(reg)]);
      match step.op {
         Op::Store {
            value: Value::Reg(reg),
            offset,
            size: 4,
            ..
         } => words.extend(arg(reg).map(|arg| (offset, arg))),
         Op::StorePair {
            values: [first, second],
            offset,
            size: 4,
            ..
         } => {
            words.extend(arg(first).map(|arg| (offset, arg)));
            words.extend(arg(second).map(|arg| (offset + 4, arg)));
         },
         _ => {},
      }
   }
   words.sort_unstable();
   words.dedup();
   if words != [(at, 0), (at + 4, 4)] {
      return Err(format!(
         "ColorSwatches setter {setter:#x} stores its arguments as {words:x?}, not the tag at \
          {at:#x} then the color"
      ));
   }
   Ok(())
}

/// The closure fields: one builder boxes the `on_change`, and the popout's
/// boxes two closures side by side and sets a flag. Only fields inside the
/// swatches count: the page goes on to build other components.
fn closures(ix: &Index<'_>, callees: &[usize], size: usize) -> Found<(usize, usize, usize)> {
   let inside = |offset: &isize| usize::try_from(*offset).is_ok_and(|offset| offset < size);
   let mut single = Vec::new();
   let mut double = Vec::new();
   for &callee in callees {
      let Ok(func) = ix.func(callee) else {
         continue;
      };
      if func.size() <= MOST_SETTER || func.size() > MOST_BUILDER {
         continue;
      }
      let (mut vtables, mut set) = boxed(ix, &func);
      vtables.retain(inside);
      set.retain(inside);
      vtables.sort_unstable();
      vtables.dedup();
      match (&vtables[..], &set[..]) {
         ([one], _) => single.push(one - VTABLE),
         ([first, second], [flag]) if second - first == 2 * VTABLE => {
            double.push((first - VTABLE, *flag));
         },
         _ => {},
      }
   }
   single.sort_unstable();
   single.dedup();
   double.sort_unstable();
   double.dedup();
   let ([on_change], [(popout, has_popout)]) = (&single[..], &double[..]) else {
      return Err(format!(
         "ColorSwatches closures: single {single:x?}, paired {double:x?}"
      ));
   };
   Ok((field(*on_change)?, field(*popout)?, field(*has_popout)?))
}

/// Where `func` stores a constant address off a pointer other than the stack,
/// the vtable half of a closure field, and where it stores a byte 1.
fn boxed(ix: &Index<'_>, func: &Func<'_>) -> (Vec<isize>, Vec<isize>) {
   let steps = func.flat_steps();
   let regs = regs_of(ix, &steps);
   let mut vtables = Vec::new();
   let mut set = Vec::new();
   for (step, regs) in steps.iter().zip(&regs) {
      // arm64 stores the `Rc` and its vtable with one `stp`.
      let (values, base, offset, size) = match step.op {
         Op::Store {
            value,
            base,
            offset,
            size,
         } => ([Some(value), None], base, offset, size),
         Op::StorePair {
            values: [first, second],
            base,
            offset,
            size,
         } => {
            (
               [Some(Value::Reg(first)), Some(Value::Reg(second))],
               base,
               offset,
               size,
            )
         },
         _ => continue,
      };
      if base == ix.isa.sp() || matches!(regs[usize::from(base)], Val::Stack(_)) {
         continue;
      }
      for (at, value) in values.into_iter().enumerate() {
         let Some(value) = value else {
            continue;
         };
         let offset = offset + isize::from(size) * at.cast_signed();
         match (value, size) {
            (Value::Reg(reg), 8) if matches!(regs[usize::from(reg)], Val::Addr(_)) => {
               vtables.push(offset);
            },
            (Value::Imm(1), 1) => set.push(offset),
            (Value::Reg(reg), 1) if regs[usize::from(reg)] == Val::Imm(1) => set.push(offset),
            _ => {},
         }
      }
   }
   (vtables, set)
}

/// `into_any_element`, which loads the component's type name: called after
/// `new`, or through the small wrapper that adds the swatches as a child.
fn into_any(ix: &Index<'_>, callees: &[usize]) -> Found<usize> {
   let named = crate::locate::hosted_type(ix, "color::ColorSwatches")
      .into_iter()
      .flat_map(|hit| ix.loaders(hit..hit + 1))
      .map(|func| func.start)
      .collect::<Vec<usize>>();
   let mut found = callees
      .iter()
      .flat_map(|&callee| {
         let through = ix
            .func(callee)
            .ok()
            .filter(|func| func.size() <= MOST_WRAP)
            .map_or_else(Vec::new, |func| func.calls());
         std::iter::once(callee).chain(through)
      })
      .filter(|callee| named.contains(callee))
      .collect::<Vec<usize>>();
   found.sort_unstable();
   found.dedup();
   let [into_any] = found[..] else {
      return Err(format!("ColorSwatches into_any: {found:x?} of {named:x?}"));
   };
   Ok(into_any)
}

/// Whether each field, at its offset and as wide as the runtime writes it,
/// lies inside the swatches' `size` bytes and clear of the others.
fn fit<const N: usize>(size: usize, fields: [(&str, usize, usize); N]) -> Found<()> {
   let mut spans = fields;
   spans.sort_unstable_by_key(|&(_, at, _)| at);
   for &(name, at, width) in &spans {
      if at.checked_add(width).is_none_or(|end| end > size) {
         return Err(format!(
            "ColorSwatches {name} at {at:#x} runs past its {size:#x} bytes"
         ));
      }
   }
   if let Some(pair) = spans
      .windows(2)
      .find(|pair| pair[0].1 + pair[0].2 > pair[1].1)
   {
      return Err(format!("ColorSwatches fields overlap: {pair:x?}"));
   }
   Ok(())
}

fn field(offset: isize) -> Found<usize> {
   usize::try_from(offset).map_err(|_| format!("ColorSwatches field at {offset:#x}"))
}
