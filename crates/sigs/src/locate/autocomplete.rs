//! The message box's autocomplete, whose `:` mode lists Discord's emoji
//! matches, and the mention row a plugin's completion is drawn as.

use std::collections::{
   BTreeMap,
   BTreeSet,
};

use crate::{
   Found,
   index::{
      Func,
      Index,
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
      op::decode_head,
   },
   locate::{
      arg_offset,
      copies,
      regs_of,
      seeded_steps,
   },
   one,
   only,
};

/// The builder panics here.
const SOURCE: &str = "autocomplete_query.rs";
/// The characters the builder opens a mode on: channels, emoji and mentions.
const TRIGGERS: &[u8] = b"#:@";
/// A `String`'s or `Vec`'s length, after its capacity and pointer.
const LEN: isize = 0x10;
/// A `String`'s size.
const STRING: usize = 0x18;
/// `rsi`, where `rep movsb` copies from.
const RSI: Reg = 6;

/// The autocomplete state builder and the layout of what it builds.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Autocomplete {
   /// `build(out, ..) -> out`, the state built in `out`.
   pub build:      usize,
   /// The integer argument words `build` takes, `out` included.
   pub args:       usize,
   pub state_size: usize,
   /// The state's first `u32` when nothing is open.
   pub none:       u32,
   /// The `char` that opened it, a `u32`.
   pub trigger:    usize,
   /// `String`, what follows the trigger.
   pub query:      usize,
   /// `Vec` of `item_size`-byte items.
   pub items:      usize,
   pub item_size:  usize,
   /// A mention item, which is all zero but for these: the `String` its row
   /// shows as the label (and as the avatar's letter, since a zero item has no
   /// user id), the `String` picking it inserts, and its `Option<String>`
   /// fields, the text right of the label first.
   pub label:      usize,
   pub insert:     usize,
   pub options:    Vec<usize>,
   /// The first word of an `Option<String>` that is `None`.
   pub no_string:  u64,
}

/// A mention item's drop: its `String` fields, and the `Option<String>` drop
/// and the fields it takes, in drop order.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Drops {
   strings: Vec<usize>,
   option:  usize,
   options: Vec<usize>,
}

/// The builder is the one `autocomplete_query.rs` function comparing the
/// trigger with `#`, `:` and `@`. It returns the state by copying it into its
/// return slot, after copying it once from where it built it:
///
/// ```text
/// cmp dword ptr [rsp+58h], 3Ah
/// mov esi, [rsp+58h]; mov rdx, [query.ptr]; mov rcx, [query.len]
/// mov r8, [items.ptr]; mov r9, [items.len]; call selected
/// mov rax, [query.len]; mov [state+30h], rax; mov rax, [items.len]
/// mov [state+48h], rax; mov eax, [rsp+58h]; mov [state+0B0h], eax
/// lea rdi, [moved]; lea rsi, [state]; mov ecx, 0B8h; rep movsb
/// cmp dword ptr [moved], 2
/// mov rdi, [out]; lea rsi, [moved]; mov ecx, 0B8h; rep movsb; ret
/// ```
///
/// Its own state drop finds the `String` drop, whose callers include the
/// mention item's drop. [`mention_drops`] reads the mention's layout there.
pub fn autocomplete(ix: &Index<'_>) -> Found<Autocomplete> {
   let builds = ix
      .source(SOURCE)
      .iter()
      .filter(|func| compares_triggers(func))
      .map(|func| func.start)
      .collect::<Vec<_>>();
   let build = one("autocomplete builder", &builds)?;
   let func = ix.func(build)?;
   let args = crate::locate::stack_arity(ix, &func).ok_or("autocomplete builder: no arity")?;
   let steps = func.flat_steps();
   let regs = regs_of(ix, &steps);
   let state = State::of(ix, &steps, &regs)?;
   let none = state.empty_tag(&steps, &regs)?;
   let trigger_slot = trigger_slot(&steps, &regs)?;
   let (query_len, items_len) = selection_args(ix, &steps, &regs, trigger_slot)?;
   let trigger = state.stored(&steps, &regs, trigger_slot, 4)?;
   let query = state
      .stored(&steps, &regs, query_len, 8)?
      .checked_sub(LEN.unsigned_abs())
      .ok_or("autocomplete query before the state")?;
   let items = state
      .stored(&steps, &regs, items_len, 8)?
      .checked_sub(LEN.unsigned_abs())
      .ok_or("autocomplete items before the state")?;
   let item_size = only(
      steps
         .iter()
         .zip(&regs)
         .filter_map(|(step, regs)| scaled(ix, step, regs, items_len))
         .collect(),
      "autocomplete item size",
   )?;

   let string_drop = string_drop(ix, &steps, query, items)?;
   let rewritten = rewritten(ix, &steps, string_drop);
   let (mention, drops) = mention_drops(ix, string_drop, item_size, &rewritten)?;
   let insert = only(
      drops
         .strings
         .iter()
         .copied()
         .filter(|field| rewritten.contains(field))
         .collect(),
      "autocomplete mention insert",
   )?;
   let &[first, second] = &drops.strings[..] else {
      return Err("autocomplete mention: not two Strings".to_owned());
   };
   let label = if insert == first { second } else { first };
   let no_string = no_string(ix, drops.option, string_drop)?;
   first_variant(ix, mention)?;
   Ok(Autocomplete {
      build,
      args,
      state_size: state.size,
      none,
      trigger,
      query,
      items,
      item_size,
      label,
      insert,
      options: drops.options,
      no_string,
   })
}

/// Where the builder builds its state: the state's size, from the copy into
/// the return slot, and the stack slots it copies states of that size from.
struct State {
   size:    usize,
   sources: BTreeSet<isize>,
}

impl State {
   fn of(ix: &Index<'_>, steps: &[Step], regs: &[Regs]) -> Found<Self> {
      let copied = copies(ix, steps, regs);
      let size = only(
         copied
            .iter()
            .filter(|copy| returns_after(steps, copy.step))
            .map(|copy| copy.len)
            .collect(),
         "autocomplete builder's return copy",
      )?;
      let sources = copied
         .iter()
         .filter(|copy| copy.len == size)
         .filter_map(|copy| stack(regs[copy.step][usize::from(RSI)]))
         .collect();
      Ok(Self { size, sources })
   }

   /// The field of a state that the stack address `at` falls in.
   fn field(&self, at: isize) -> Option<usize> {
      self
         .sources
         .iter()
         .filter_map(|&state| usize::try_from(at - state).ok())
         .find(|&field| field < self.size)
   }

   /// The tag a state's first word is compared with before it is returned.
   fn empty_tag(&self, steps: &[Step], regs: &[Regs]) -> Found<u32> {
      let tag = only(
         steps
            .iter()
            .zip(regs)
            .filter_map(|(step, regs)| {
               let Op::CmpMem {
                  base,
                  offset: 0,
                  size: 4 | 8,
                  value,
               } = step.op
               else {
                  return None;
               };
               (self.field(stack(regs[usize::from(base)])?)? == 0).then_some(value)
            })
            .collect(),
         "autocomplete builder's empty tag",
      )?;
      u32::try_from(tag).map_err(|err| err.to_string())
   }

   /// The field the `size`-byte value spilled at `slot` is stored into.
   fn stored(&self, steps: &[Step], regs: &[Regs], slot: isize, size: u8) -> Found<usize> {
      only(
         steps
            .iter()
            .zip(regs)
            .filter_map(|(step, regs)| {
               let Op::Store {
                  value: Value::Reg(value),
                  base,
                  offset,
                  size: stored,
               } = step.op
               else {
                  return None;
               };
               (stored == size && regs[usize::from(value)] == Val::Spilled { slot, bias: 0 })
                  .then_some(())?;
               self.field(stack(regs[usize::from(base)])? + offset)
            })
            .collect(),
         "autocomplete state field",
      )
   }
}

/// The stack slot of the trigger, the one compared with `:` in place.
fn trigger_slot(steps: &[Step], regs: &[Regs]) -> Found<isize> {
   let colon = u64::from(b':');
   only(
      steps
         .iter()
         .zip(regs)
         .filter_map(|(step, regs)| {
            match step.op {
               Op::CmpMem {
                  base,
                  offset,
                  size: 4,
                  value,
               } if value == colon => Some(stack(regs[usize::from(base)])? + offset),
               _ => None,
            }
         })
         .collect(),
      "autocomplete builder's trigger",
   )
}

const fn stack(value: Val) -> Option<isize> {
   match value {
      Val::Stack(at) => Some(at),
      _ => None,
   }
}

fn compares_triggers(func: &Func<'_>) -> bool {
   let compared = func
      .steps()
      .iter()
      .filter_map(|step| {
         match step.op {
            Op::Cmp { value, .. } | Op::CmpMem { value, .. } => Some(value),
            _ => None,
         }
      })
      .collect::<BTreeSet<_>>();
   TRIGGERS
      .iter()
      .all(|&trigger| compared.contains(&u64::from(trigger)))
}

/// Whether the function returns soon after `at` without calling or branching.
fn returns_after(steps: &[Step], at: usize) -> bool {
   const NEAR: usize = 12;
   for step in steps.iter().skip(at + 1).take(NEAR) {
      match step.op {
         Op::Ret => return true,
         Op::Branch(_) | Op::Jump(_) => return false,
         _ if flow::calls(step) => return false,
         _ => {},
      }
   }
   false
}

/// The stack slots of the query's and the items' lengths, from the call that
/// keeps the selection, `selected(prev, trigger, query.ptr, query.len,
/// items.ptr, items.len)`.
fn selection_args(
   ix: &Index<'_>,
   steps: &[Step],
   regs: &[Regs],
   trigger: isize,
) -> Found<(isize, isize)> {
   let arg = |n: usize| {
      ix.isa
         .arg(n)
         .map(usize::from)
         .ok_or_else(|| format!("no argument register {n} on {:?}", ix.isa))
   };
   let [trigger_reg, query_ptr, query_len, items_ptr, items_len] =
      [arg(1)?, arg(2)?, arg(3)?, arg(4)?, arg(5)?];
   let spilled = |value: Val| {
      match value {
         Val::Spilled { slot, bias: 0 } => Some(slot),
         _ => None,
      }
   };
   only(
      steps
         .iter()
         .zip(regs)
         .filter_map(|(step, regs)| {
            if !matches!(step.op, Op::Call(_))
               || regs[trigger_reg]
                  != (Val::Spilled {
                     slot: trigger,
                     bias: 0,
                  })
            {
               return None;
            }
            let query = spilled(regs[query_len])?;
            let items = spilled(regs[items_len])?;
            (spilled(regs[query_ptr])? == query - 8 && spilled(regs[items_ptr])? == items - 8)
               .then_some((query, items))
         })
         .collect(),
      "autocomplete selection call",
   )
}

/// The immediate of an x86 `imul r64, [slot], imm`, scaling the stack word at
/// `slot`.
fn scaled(ix: &Index<'_>, step: &Step, regs: &Regs, slot: isize) -> Option<usize> {
   use iced_x86::{
      Decoder,
      DecoderOptions,
      Mnemonic,
      OpKind,
      Register,
   };
   if !matches!(step.native, Native::X86(Mnemonic::Imul)) {
      return None;
   }
   let code = ix.image.read(step.at, usize::from(step.len))?;
   let insn = Decoder::new(64, code, DecoderOptions::NONE).decode();
   if insn.op_count() != 3
      || insn.op1_kind() != OpKind::Memory
      || insn.memory_index() != Register::None
   {
      return None;
   }
   let base = Reg::try_from(insn.memory_base().full_register().number()).ok()?;
   let disp = isize::try_from(insn.memory_displacement64().cast_signed()).ok()?;
   (stack(regs[usize::from(base)])? + disp == slot)
      .then(|| usize::try_from(insn.immediate(2)).ok())
      .flatten()
}

/// The `String` drop, which the builder's state drop calls on the query, the
/// callee that also drops the items.
fn string_drop(ix: &Index<'_>, steps: &[Step], query: usize, items: usize) -> Found<usize> {
   let first = ix.isa.arg(0).ok_or("no first argument register")?;
   let callees = steps
      .iter()
      .filter_map(|step| {
         match step.op {
            Op::Call(target) => Some(target),
            _ => None,
         }
      })
      .collect::<BTreeSet<_>>();
   let drops = callees
      .into_iter()
      .filter_map(|callee| {
         let fields = field_calls(ix, &ix.func(callee).ok()?, first);
         let at = |field: usize| {
            fields
               .iter()
               .find(|&&(_, at)| at == field)
               .map(|&(target, _)| target)
         };
         at(items)?;
         at(query)
      })
      .collect();
   only(drops, "autocomplete state drop")
}

/// Each call or tail call out of `func` taking its first argument plus an
/// offset there, as `(callee, offset)`.
fn field_calls(ix: &Index<'_>, func: &Func<'_>, first: Reg) -> Vec<(usize, usize)> {
   let steps = seeded_steps(ix, func.steps(), &[(first, 0)]);
   let regs = regs_of(ix, &steps);
   steps
      .iter()
      .zip(&regs)
      .filter_map(|(step, regs)| {
         let target = match step.op {
            Op::Call(target) => target,
            Op::Jump(target) if !(func.start..func.end).contains(&target) => target,
            _ => return None,
         };
         let field = usize::try_from(arg_offset(regs[usize::from(first)])?).ok()?;
         Some((target, field))
      })
      .collect()
}

/// The fields the builder drops a `String` of to put a new one there, as an
/// item loop does with a mention's insert: `add r, field; mov rdi, r; call
/// String::drop`.
fn rewritten(ix: &Index<'_>, steps: &[Step], string_drop: usize) -> BTreeSet<usize> {
   const BACK: usize = 4;
   let Some(first) = ix.isa.arg(0) else {
      return BTreeSet::new();
   };
   steps
      .iter()
      .enumerate()
      .filter(|(_, step)| step.op == Op::Call(string_drop))
      .filter_map(|(at, _)| {
         let mut held = first;
         for step in steps[at.saturating_sub(BACK)..at].iter().rev() {
            match step.op {
               Op::Move { dst, src } if dst == held => held = src,
               Op::Offset { reg, base, offset } if reg == held && base == held => {
                  return usize::try_from(offset).ok();
               },
               _ if step.writes & 1 << held != 0 => return None,
               _ => {},
            }
         }
         None
      })
      .collect()
}

/// The mention item's drop: the one `String::drop` caller dropping exactly two
/// `String`s, one of them a field the builder rewrites, and four or more
/// fields through one other callee, all inside an item.
fn mention_drops(
   ix: &Index<'_>,
   string_drop: usize,
   item_size: usize,
   rewritten: &BTreeSet<usize>,
) -> Found<(usize, Drops)> {
   const MIN_OPTIONS: usize = 4;
   let first = ix.isa.arg(0).ok_or("no first argument register")?;
   let mut found = BTreeMap::<Drops, usize>::new();
   for func in ix.func(string_drop)?.callers().iter() {
      let fields = field_calls(ix, func, first);
      let mut strings = Vec::new();
      let mut others = BTreeMap::<usize, Vec<usize>>::new();
      for &(target, field) in &fields {
         if target == string_drop {
            strings.push(field);
         } else {
            others.entry(target).or_default().push(field);
         }
      }
      let Some((&option, options)) = others.iter().next().filter(|_| others.len() == 1) else {
         continue;
      };
      let fits = strings
         .iter()
         .chain(options)
         .all(|&field| field + STRING <= item_size);
      let distinct = strings.iter().chain(options).collect::<BTreeSet<_>>().len()
         == strings.len() + options.len();
      if strings.len() == 2
         && options.len() >= MIN_OPTIONS
         && fits
         && distinct
         && strings.iter().any(|field| rewritten.contains(field))
      {
         found
            .entry(Drops {
               strings,
               option,
               options: options.clone(),
            })
            .or_insert(func.start);
      }
   }
   match found.len() {
      1 => {
         found
            .pop_first()
            .map(|(drops, func)| (func, drops))
            .ok_or_else(|| "autocomplete mention drop vanished".to_owned())
      },
      count => Err(format!("autocomplete mention drop matched {count} layouts")),
   }
}

/// The `None` word of `Option<String>`, from its drop: `cmp qword ptr [rdi],
/// none; jne String::drop`.
fn no_string(ix: &Index<'_>, option: usize, string_drop: usize) -> Found<u64> {
   let first = ix.isa.arg(0).ok_or("no first argument register")?;
   let head = ix.func(option)?.head(2);
   match head[..] {
      [
         Step {
            op:
               Op::CmpMem {
                  base,
                  offset: 0,
                  size: 8,
                  value,
               },
            ..
         },
         Step {
            op: Op::Branch(target),
            ..
         },
      ] if base == first && target == string_drop => Ok(value),
      _ => Err(format!("{option:#x} is no Option<String> drop")),
   }
}

/// That an item whose first word is 0 is a mention: an item drop reads the
/// word, maps 0 and 1 to its jump table's first entry (`cmp rax, 1; adc rax,
/// -1`), and that entry goes to the mention's drop.
fn first_variant(ix: &Index<'_>, mention: usize) -> Found<()> {
   const NEAR: usize = 8;
   let first = ix.isa.arg(0).ok_or("no first argument register")?;
   let dispatches = |func: &Func<'_>| {
      let steps = seeded_steps(ix, func.head(4 * NEAR), &[(first, 0)]);
      let regs = regs_of(ix, &steps);
      steps.iter().enumerate().any(|(at, step)| {
         let Op::Load {
            reg,
            base,
            offset: 0,
            size: 8,
         } = step.op
         else {
            return false;
         };
         if arg_offset(regs[at][usize::from(base)]) != Some(0) {
            return false;
         }
         let rest = &steps[at + 1..];
         let maps = matches!(
            rest,
            [
               Step {
                  op: Op::Cmp { reg: cmp, value: 1 },
                  ..
               },
               Step {
                  native: Native::X86(iced_x86::Mnemonic::Adc),
                  ..
               },
               ..
            ] if *cmp == reg
         );
         maps
            && rest.iter().take(NEAR).any(|step| {
               matches!(step.op, Op::Addr { target, .. } if first_entry(ix, target, func.end)
                  == Some(mention))
            })
      })
   };
   if ix.func(mention)?.callers().iter().any(dispatches) {
      Ok(())
   } else {
      Err(format!(
         "no item drop sends a zero tag to the mention drop {mention:#x}"
      ))
   }
}

/// Where a jump table's first entry, relative to the table, goes on.
fn first_entry(ix: &Index<'_>, table: usize, end: usize) -> Option<usize> {
   const NEAR: usize = 8;
   let rel = i32::from_le_bytes(ix.image.read(table, 4)?.try_into().ok()?);
   let entry = table.checked_add_signed(isize::try_from(rel).ok()?)?;
   decode_head(ix.image, ix.isa, entry, end, NEAR)
      .iter()
      .find_map(|step| {
         match step.op {
            Op::Jump(target) | Op::Call(target) => Some(target),
            _ => None,
         }
      })
}
