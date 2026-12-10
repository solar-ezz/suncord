//! The channel sidebar's width, the channel header toolbar's member list
//! button and the channel list's rows, which `phoenix.ui.collapseChannels`,
//! `addHeaderButton` and `addChannelDecoration` patch.

use iced_x86::Mnemonic;

use crate::{
   Found,
   layout,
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
      },
      op,
   },
   locate::{
      CodePatch,
      Frame,
      rows,
      selectable::holders,
   },
   one,
};

/// The type name `Entity::read` panics with for the sidebar's width state,
/// under `discord_desktop` or `discord_desktop_workspace`.
const SIDEBAR_RESIZE: &[u8] = b"sidebar_resize::SidebarResize";
/// The workspace's id for the channel sidebar's resize handle.
const SIDEBAR_HANDLE_ID: &[u8] = b"channel-sidebar-resize";
/// The channel header toolbar's member list button id.
const TOOLBAR_MEMBERS_ID: &[u8] = b"tb-members";
/// The most bytes the width getter and the two small functions calling it
/// take. The getter's third caller, which saves the width, takes 160 or more.
const SMALL: usize = 0x60;
/// How far past the call answering whether an overlay covers the workspace
/// `Workspace::render` loads the resize handle's id, or calls the helper that
/// does.
const HANDLE_REACH: usize = 0x400;

/// What collapses the channel sidebar.
///
/// The workspace sizes the sidebar from `SidebarResize`'s width, the server
/// rail plus 1 px plus the channel column (clamped to 264..432 px by the
/// handle): `column` returns `width - rail - 1`, and `publish` hands the whole
/// width to other views. The width getter's third caller saves the width to
/// settings, so the getter answers the rail only inside the other two.
#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
pub struct ChannelSidebar {
   /// `f32 width(&RootModel, &App)`.
   pub width:        usize,
   /// `f32 column(&RootModel, &App)`.
   pub column:       usize,
   /// `call width` in `column`, for x86 builds whose `column` opens with a
   /// `call [rip + slot]` sunhook can't move.
   pub column_site:  usize,
   /// `publish(&RootModel, target, &App)`.
   pub publish:      usize,
   /// `f32 rail()`, the server rail's width.
   pub rail:         usize,
   pub gate:         HandleGate,
}

/// What leaves out the resize handle in `Workspace::render` when true.
#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
pub enum HandleGate {
   /// `bool covered(&RootModel, ..)` and its call in the render. Build 2383
   /// also calls `covered` from a helper that leaves the sidebar out of a
   /// position it computes, so x86 hooks this one call to leave that helper
   /// alone.
   Call { covered: usize, site: usize },
   /// The flag byte the render reads at entry and tests after the publish,
   /// where builds inline `covered`: on arm64 its load becomes `mov wN, #1`,
   /// on x86 the test compares it with 2 so its branch takes the covered path.
   Field(CodePatch),
}

/// Finds [`ChannelSidebar`] from `SidebarResize`'s type name.
///
/// The width getter is the small function whose only call is that
/// `Entity::read`, and `publish` is the small caller handing a stack slot to
/// its other call.
pub fn channel_sidebar(ix: &Index<'_>) -> Found<ChannelSidebar> {
   let named = ix.literal(SIDEBAR_RESIZE);
   if named.is_empty() {
      return Err("SidebarResize is never named in code".to_owned());
   }
   // arm64 loads the type name in a three-instruction stub `Entity::read`
   // calls.
   let reads = named
      .iter()
      .filter(|func| func.size() <= SMALL / 4)
      .flat_map(Func::callers)
      .chain(named.iter().copied())
      .collect::<Vec<_>>();
   let mut widths = reads
      .iter()
      .flat_map(Func::callers)
      .filter(|func| {
         func.size() <= SMALL
            && matches!(flat_calls(func)[..], [(_, read)] if reads.iter().any(|it| it.start == read))
            && straight(func)
      })
      .collect::<Vec<_>>();
   widths.sort_unstable_by_key(|func| func.start);
   widths.dedup_by_key(|func| func.start);
   let width = one("sidebar width getter", &widths)?;

   let small = width
      .callers()
      .filter(|func| func.size() <= SMALL)
      .into_iter()
      .collect::<Vec<_>>();
   let target = ix.isa.arg(2).ok_or("no third argument register")?;
   let (publishes, columns) = small
      .iter()
      .partition::<Vec<_>, _>(|func| passes_stack(ix, func, width.start, target));
   let publish = one("sidebar width publish", &publishes)?;
   let column = one("sidebar column width", &columns)?;
   let rail = flat_calls(&column)
      .into_iter()
      .map(|(_, callee)| callee)
      .skip_while(|&callee| callee != width.start)
      .nth(1)
      .ok_or_else(|| format!("sidebar column width {column:?} calls nothing after the width"))?;
   let column_site = column
      .steps()
      .iter()
      .find_map(|step| {
         match step.op {
            Op::Call(callee) if column.through_outlined(callee) == Some(width.start) => {
               Some(step.at)
            },
            _ => None,
         }
      })
      .ok_or_else(|| format!("sidebar column width {column:?} never calls the width"))?;
   if ix.func(rail)?.size() > SMALL {
      return Err(format!("sidebar rail width {rail:#x} is no small function"));
   }
   let gate = covered(ix, publish.start)?;
   Ok(ChannelSidebar {
      width: width.start,
      column: column.start,
      column_site,
      publish: publish.start,
      rail,
      gate,
   })
}

/// Whether `func` runs to its one `ret` without branching, as the width
/// getter does. A sibling reading the same state branches on its variant.
fn straight(func: &Func<'_>) -> bool {
   let steps = func.flat_steps();
   steps.last().is_some_and(|step| step.op == Op::Ret)
      && !steps
         .iter()
         .any(|step| matches!(step.op, Op::Branch(_) | Op::Jump(_)))
}

/// Whether `func`'s first call past `width` gets a stack slot in `arg`.
fn passes_stack(ix: &Index<'_>, func: &Func<'_>, width: usize, arg: Reg) -> bool {
   let steps = func.flat_steps();
   let mut past_width = false;
   let mut passes = None;
   flow::walk(ix.isa, &steps, |_, step, regs| {
      let Op::Call(callee) = step.op else {
         return;
      };
      if callee == width {
         past_width = true;
      } else if past_width && passes.is_none() {
         passes = Some(matches!(regs[usize::from(arg)], Val::Stack(_)));
      }
   });
   passes == Some(true)
}

/// The call after `publish`'s in `Workspace::render`, the function loading the
/// resize handle's id soon after (build 2383 moved the load into a
/// `sidebar_resize` helper that `Workspace::render` alone calls there), and
/// its site.
fn covered(ix: &Index<'_>, publish: usize) -> Found<HandleGate> {
   let (mut load, id) = exact_load(ix, SIDEBAR_HANDLE_ID)?;
   let mut render = ix
      .function(load)
      .ok_or_else(|| format!("the sidebar handle id load at {load:#x} is in no function"))?;
   if !render.calls().contains(&publish)
      && let [site] = ix.call_sites(render.start)[..]
   {
      load = site;
      render = ix
         .function(site)
         .ok_or_else(|| format!("the sidebar handle helper's call {site:#x} is in no function"))?;
   }
   let steps = render.steps();
   let calls = steps
      .iter()
      .filter_map(|step| {
         match step.op {
            Op::Call(callee) => Some((step.at, render.through_outlined(callee)?)),
            _ => None,
         }
      })
      .collect::<Vec<_>>();
   let after = calls
      .iter()
      .position(|&(_, callee)| callee == publish)
      .ok_or_else(|| format!("{render:?} loads the sidebar handle id but never publishes"))?;
   if let Some(patch) = field_gate(ix, &steps, calls[after].0) {
      return patch.map(HandleGate::Field);
   }
   let &(site, covered) = calls
      .get(after + 1)
      .ok_or("nothing is called after the sidebar width publish")?;
   if !(site..site + HANDLE_REACH).contains(&load) {
      return Err(format!(
         "the sidebar handle id {id:#x} loads at {load:#x}, not just past {site:#x}"
      ));
   }
   // Only x86 hooks the call itself; elsewhere hooking `covered` must reach
   // nothing but the render, directly or through a helper (macOS) only it
   // calls.
   let callers = ix.func(covered)?.callers();
   let in_render = |caller: &Func<'_>| {
      let outer = caller.callers().one("").map(|outer| outer.start);
      caller.start == render.start || outer == Ok(render.start)
   };
   if !matches!(ix.isa, Isa::X86_64 { .. }) && !callers.iter().all(in_render) {
      return Err(format!(
         "the sidebar handle gate {covered:#x} has {} callers",
         callers.len()
      ));
   }
   Ok(HandleGate::Call { covered, site })
}

/// The inlined gate: right after the publish at `publish_at` the render loads
/// a frame slot and branches on it, and that slot's one store keeps a byte the
/// render loaded from its state. `None` when the render tests no slot there.
///
/// Windows frames over a page address their slots through a register set once
/// to `sp` past `__chkstk` (`lea rbp, [rsp + n]` on x86), which only the
/// epilogue restores.
///
/// x86 builds from 2498 inline the gate too, and the call after the publish
/// builds the handle instead (2.0.100825 passes it the handle's slot), so a
/// hook there would skip filling that slot. x86 patches the test's
/// immediate, which leaves the render's other reads of the flag alone.
fn field_gate(ix: &Index<'_>, steps: &[Step], publish_at: usize) -> Option<Found<CodePatch>> {
   let sp = ix.isa.sp();
   let x86 = matches!(ix.isa, Isa::X86_64 { .. });
   let restores = |step: &Step| {
      matches!(step.op, Op::Load { base, .. } | Op::LoadPair { base, .. } if base == sp)
         || matches!(step.native, Native::X86(Mnemonic::Pop))
   };
   let frame = steps
      .iter()
      .find_map(|step| {
         match step.op {
            Op::Move { dst, src } if src == sp => Some(dst),
            Op::Offset { reg, base, .. } if x86 && base == sp => Some(reg),
            _ => None,
         }
      })
      .filter(|&reg| {
         steps
            .iter()
            .filter(|step| step.writes & 1 << reg != 0 && !restores(step))
            .count()
            == 1
      })
      .unwrap_or(sp);
   let in_frame = |base: Reg| base == sp || base == frame;
   let after = steps.iter().position(|step| step.at == publish_at)? + 1;
   // Builds with a `covered` call make it before any branch.
   let window = steps
      .get(after..after + 4)?
      .iter()
      .take_while(|step| !flow::calls(step))
      .collect::<Vec<_>>();
   let (at, offset) = window.iter().enumerate().find_map(|(at, step)| {
      match step.op {
         Op::Load { base, offset, .. } if !x86 && in_frame(base) => Some((at, offset)),
         Op::CmpMem {
            base,
            offset,
            size: 1,
            value: 0,
         } if x86 && in_frame(base) => Some((at, offset)),
         _ => None,
      }
   })?;
   let branch = if x86 {
      window
         .get(at + 1)
         .filter(|step| matches!(step.op, Op::Branch(_)))?
   } else {
      window[at + 1..]
         .iter()
         .find(|step| matches!(step.op, Op::Branch(_)))?
   };
   let stores = steps
      .iter()
      .enumerate()
      .filter(|(_, step)| {
         matches!(step.op, Op::Store { base, offset: stored, .. }
            if in_frame(base) && stored == offset)
      })
      .collect::<Vec<_>>();
   let [(store_at, store)] = stores[..] else {
      return Some(Err(format!(
         "the sidebar handle flag at sp+{offset:#x} has {} stores",
         stores.len()
      )));
   };
   let Op::Store {
      value: Value::Reg(held),
      ..
   } = store.op
   else {
      return Some(Err(format!(
         "the sidebar handle flag store {:#x} keeps no register",
         store.at
      )));
   };
   let load = steps[store_at.saturating_sub(3)..store_at]
      .iter()
      .rev()
      .find(|step| {
         matches!(step.op, Op::Load { reg, size: 1, base, .. } if reg == held && !in_frame(base))
      });
   let Some(load) = load else {
      return Some(Err(format!(
         "the sidebar handle flag store {:#x} keeps no byte the render loaded",
         store.at
      )));
   };
   if x86 {
      return Some(covered_compare(ix, window[at], branch));
   }
   // `mov wN, #1`.
   let set = 0x5280_0020 | u32::from(held);
   Some(CodePatch::at(ix, load.at, &set.to_le_bytes()))
}

/// Sends the x86 test `cmp byte [flag], 0` and its branch down the covered
/// path by comparing the flag with 2, which a bool never holds: ZF stays
/// clear, so a `je` (taken while the flag is clear) never jumps and a `jne`
/// always does. One byte is written whole wherever it sits, while 2498's
/// Windows `je` ends a word and so can't be rewritten at once.
fn covered_compare(ix: &Index<'_>, compare: &Step, branch: &Step) -> Found<CodePatch> {
   if !matches!(branch.native, Native::X86(Mnemonic::Je | Mnemonic::Jne)) {
      return Err(format!(
         "the sidebar handle flag's branch {:#x} is no je or jne",
         branch.at
      ));
   }
   let len = usize::from(compare.len);
   let bytes = ix
      .image
      .read(compare.at, len)
      .ok_or_else(|| format!("{:#x} is unmapped", compare.at))?;
   // `80 /7 ib` behind an optional REX, with the immediate last.
   let opcode = bytes.iter().find(|&&byte| byte & 0xF0 != 0x40);
   if opcode != Some(&0x80) || bytes.last() != Some(&0) {
      return Err(format!(
         "the sidebar handle flag's test {:#x} is no cmp byte with an immediate 0",
         compare.at
      ));
   }
   CodePatch::at(ix, compare.at + len - 1, &[2])
}

/// The channel header toolbar's member list button, which plugin header
/// buttons follow.
#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
pub struct ChannelToolbar {
   /// `button(out, id, id_len, icon: u16, tooltip: &mut SharedString,
   /// selected, _, cx) -> out`, the toolbar icon button builder.
   pub button:       usize,
   /// `append(out, &mut toolbar, &mut button) -> out`, which pushes the button
   /// into the toolbar in place and then moves the toolbar to `out`.
   pub append:       usize,
   /// The member list button's id, the `id` the builder gets for it.
   pub members_id:   usize,
   /// The button's bytes.
   pub button_size:  usize,
   /// Bytes `append` moves from the toolbar to its return slot.
   pub toolbar_size: usize,
   /// The button's `Option<Rc<dyn Fn>>` click handler: data, then vtable.
   pub on_click:     usize,
}

/// Finds [`ChannelToolbar`] from the member list button's id.
///
/// The function loading the id builds the button with the first call that
/// takes the id, sets its click handler, and appends it to the toolbar it
/// returns with the last call before its first return past the build.
pub fn channel_toolbar(ix: &Index<'_>) -> Found<ChannelToolbar> {
   let (load, members_id) = exact_load(ix, TOOLBAR_MEMBERS_ID)?;
   let toolbar = ix
      .function(load)
      .ok_or_else(|| format!("the members button id load at {load:#x} is in no function"))?;
   let id_arg = ix.isa.slot_arg(0).ok_or("no id argument register")?;
   let steps = toolbar.flat_steps();

   let mut builds = Vec::new();
   let mut loaded = false;
   flow::walk(ix.isa, &steps, |index, step, regs| {
      loaded |= step.at == load;
      if let Op::Call(callee) = step.op
         && loaded
         && builds.is_empty()
         && regs[usize::from(id_arg)] == Val::Addr(members_id)
      {
         builds.push((index, callee));
      }
   });
   let (built, button) = one("members toolbar button builder", &builds)?;

   let returned = built
      + steps[built..]
         .iter()
         .position(|step| step.op == Op::Ret)
         .ok_or("the members toolbar never returns past its button")?;
   let (appended, append) = steps[..returned]
      .iter()
      .enumerate()
      .rev()
      .find_map(|(index, step)| {
         match step.op {
            Op::Call(callee) => Some((index, callee)),
            _ => None,
         }
      })
      .ok_or("the members toolbar calls nothing before it returns")?;
   if append == button || appended <= built {
      return Err(format!(
         "the members toolbar appends with {append:#x} before building with {button:#x}"
      ));
   }

   let between = steps[built + 1..appended]
      .iter()
      .filter_map(|step| {
         match step.op {
            Op::Call(callee) => Some(callee),
            _ => None,
         }
      })
      .collect::<Vec<_>>();
   // The runtime adds plugin buttons after the next `append` the member list
   // button's build reaches, which has to be the toolbar's.
   if between.iter().any(|&callee| {
      callee == append
         || ix
            .func(callee)
            .is_ok_and(|func| func.calls().contains(&append))
   }) {
      return Err(format!(
         "the members toolbar appends with {append:#x} before its last call"
      ));
   }
   let handlers = between
      .iter()
      .filter_map(|&callee| handler_store(ix, callee))
      .collect::<Vec<_>>();
   let (on_click, button_size) = one("members toolbar click handler", &handlers)?;
   let toolbar_arg = ix.isa.slot_arg(0).ok_or("no toolbar argument register")?;
   let append_steps = ix.func(append)?.flat_steps();
   let toolbar_size = one(
      "members toolbar append copy",
      &copies_from(ix, &append_steps, toolbar_arg),
   )?;
   if on_click + 16 > button_size {
      return Err(format!(
         "the toolbar button click handler +{on_click:#x} sits past its {button_size:#x} bytes"
      ));
   }
   if button_size.max(toolbar_size) > layout::SCRATCH_CAP {
      return Err(format!(
         "the toolbar ({toolbar_size:#x} bytes) or its button ({button_size:#x}) outgrows the \
          scratch buffers"
      ));
   }
   Ok(ChannelToolbar {
      button,
      append,
      members_id,
      button_size,
      toolbar_size,
      on_click,
   })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ToolbarPtr {
   /// Unreachable along this path so far.
   Unset,
   /// Holds the entry `toolbar` `Div` pointer.
   Toolbar,
   /// Holds `toolbar + div_children`.
   Children,
   /// Any other value, or conflicting values across a control-flow join.
   Unknown,
}

impl ToolbarPtr {
   const fn meet(self, other: Self) -> Self {
      match (self, other) {
         (Self::Unset, val) | (val, Self::Unset) => val,
         (Self::Toolbar, Self::Toolbar) => Self::Toolbar,
         (Self::Children, Self::Children) => Self::Children,
         _ => Self::Unknown,
      }
   }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FramePtr {
   /// Unreachable along this path so far.
   Unset,
   /// Exact offset from entry stack pointer (`initial_sp + offset`).
   Stack(isize),
   /// Proven disjoint from this function's local stack frame (incoming
   /// arguments, static addresses, immediates, or offsets of disjoint values).
   Disjoint,
   /// Incoming non-argument caller register (or a load before any local stack
   /// address has escaped): may alias caller memory if written through, but
   /// saving it onto this function's own stack frame in a prologue cannot
   /// escape a pointer to this function's local spills.
   EntryCaller,
   /// Unknown register that may alias this function's local stack frame.
   MayAliasStack,
}

impl FramePtr {
   const fn meet(self, other: Self) -> Self {
      match (self, other) {
         (Self::Unset, val) | (val, Self::Unset) => val,
         (Self::Stack(a), Self::Stack(b)) if a == b => Self::Stack(a),
         (Self::Disjoint, Self::Disjoint) => Self::Disjoint,
         (Self::EntryCaller, Self::EntryCaller) => Self::EntryCaller,
         _ => Self::MayAliasStack,
      }
   }

   fn offset(self, by: isize) -> Self {
      match self {
         Self::Stack(at) => at.checked_add(by).map_or(Self::MayAliasStack, Self::Stack),
         Self::Disjoint => Self::Disjoint,
         Self::EntryCaller | Self::MayAliasStack | Self::Unset => Self::MayAliasStack,
      }
   }
}

fn clear_toolbar_regs(regs: &mut [ToolbarPtr; 32], mask: u32) {
   for (reg, slot) in regs.iter_mut().enumerate() {
      if mask & (1 << reg) != 0 {
         *slot = ToolbarPtr::Unknown;
      }
   }
}

fn clear_frame_regs(regs: &mut [FramePtr; 32], mask: u32) {
   for (reg, slot) in regs.iter_mut().enumerate() {
      if mask & (1 << reg) != 0 {
         *slot = FramePtr::MayAliasStack;
      }
   }
}

/// Whether any recorded stack-address escape starts within the 8-byte spill
/// `[slot, slot + 8)`. Lower frame locals (such as Win64 `Div::child`'s 32-byte
/// `AnyElement` return slot at `[rbp - 0x28]` below an 8-byte `toolbar` spill
/// at `[rbp - 8]`) are distinct compiler allocations and are not treated as
/// overlapping higher spill slots.
fn slot_escaped(escaped: &std::collections::BTreeSet<isize>, slot: isize) -> bool {
   let Some(end) = slot.checked_add(8) else {
      return true;
   };
   escaped.range(slot..end).next().is_some()
}

#[derive(Clone, PartialEq, Eq)]
struct ToolbarState {
   reachable:          bool,
   /// Whether an unresolved stack-aliasing pointer (`MayAliasStack`) escaped on
   /// some path reaching this point, preventing future spills from being
   /// certified.
   all_stack_escaped:  bool,
   regs:               [ToolbarPtr; 32],
   frame:              [FramePtr; 32],
   /// Unescaped 8-byte stack spill slots holding `Toolbar` or `Children`.
   slots:              std::collections::BTreeMap<isize, ToolbarPtr>,
   /// Stack slots into which an `EntryCaller` register was saved (e.g. prologue
   /// `push rbp`); if a callee can read one via outgoing stack args or an
   /// overlapping stack escape, `all_stack_escaped` is set.
   entry_caller_slots: std::collections::BTreeSet<isize>,
}

impl ToolbarState {
   const MAX_ENTRY_SLOTS: usize = 32;

   const fn unreachable() -> Self {
      Self {
         reachable:          false,
         all_stack_escaped:  false,
         regs:               [ToolbarPtr::Unset; 32],
         frame:              [FramePtr::Unset; 32],
         slots:              std::collections::BTreeMap::new(),
         entry_caller_slots: std::collections::BTreeSet::new(),
      }
   }

   fn entry(isa: Isa, toolbar_arg: Reg) -> Self {
      let mut regs = [ToolbarPtr::Unknown; 32];
      regs[usize::from(toolbar_arg)] = ToolbarPtr::Toolbar;
      let mut frame = [FramePtr::EntryCaller; 32];
      frame[usize::from(isa.sp())] = FramePtr::Stack(0);
      for reg in std::iter::once(isa.sret()).chain((0..8).filter_map(|index| isa.arg(index))) {
         if reg != isa.sp() {
            frame[usize::from(reg)] = FramePtr::Disjoint;
         }
      }
      Self {
         reachable: true,
         all_stack_escaped: false,
         regs,
         frame,
         slots: std::collections::BTreeMap::new(),
         entry_caller_slots: std::collections::BTreeSet::new(),
      }
   }

   fn record_entry_caller_slot(&mut self, slot: isize, escaped: &std::collections::BTreeSet<isize>) {
      if slot_escaped(escaped, slot)
         || (!self.entry_caller_slots.contains(&slot)
            && self.entry_caller_slots.len() >= Self::MAX_ENTRY_SLOTS)
      {
         self.all_stack_escaped = true;
         self.slots.clear();
         self.entry_caller_slots.clear();
      } else {
         self.entry_caller_slots.insert(slot);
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
         self.entry_caller_slots.clear();
         true
      } else {
         false
      };
      if !self.all_stack_escaped {
         for &slot in &other.entry_caller_slots {
            if self.entry_caller_slots.insert(slot) {
               changed = true;
               if self.entry_caller_slots.len() > Self::MAX_ENTRY_SLOTS {
                  self.all_stack_escaped = true;
                  self.slots.clear();
                  self.entry_caller_slots.clear();
                  break;
               }
            }
         }
      }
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
      self.slots.retain(|&slot, _| {
         let Some(slot_end) = slot.checked_add(8) else {
            return false;
         };
         slot_end <= start || end <= slot
      });
   }
}

/// Flattens outlined stubs like [`Func::flat_steps`] while keeping each outer
/// call/jump address (including return-only stubs whose `Op::Ret` was stripped)
/// mapped to the first instruction of its expansion or continuation so branches
/// targeting an outlined call site never lose their CFG edge.
fn flatten_with_addr_map(
   ix: &Index<'_>,
   func: &Func<'_>,
) -> (Vec<Step>, std::collections::HashMap<usize, usize>) {
   const MOST: usize = 12;
   let mut flat = Vec::new();
   let mut by_addr = std::collections::HashMap::new();
   let mut pending_empty = Vec::new();
   let flush_pending = |pending: &mut Vec<usize>,
                        map: &mut std::collections::HashMap<usize, usize>,
                        idx: usize| {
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

/// Forward fixed-point dataflow proving which registers hold `toolbar` or
/// Registers whose `FramePtr::Stack` / `MayAliasStack` value may escape into
/// untracked registers (e.g. XMM/SIMD) or memory through an unmodeled op.
/// The second tuple element is `true` only when the instruction writes solely
/// to a typed `MemWrite::Base` location (no untracked register writes,
/// atomics, or globals), such as a prologue `push` saving a caller register.
#[expect(
   clippy::too_many_lines,
   reason = "dispatches unmodeled register/memory escape checks per ISA"
)]
fn unmodeled_escaped_regs(
   isa: Isa,
   image: Option<&phoenix_hook::image::Image<'_>>,
   step: &Step,
   factory: &mut iced_x86::InstructionInfoFactory,
) -> Option<(u32, bool)> {
   match step.op {
      Op::Move { .. } | Op::Offset { .. } | Op::Imm { .. } if !step.narrow => return None,
      Op::Addr { .. }
      | Op::Load { .. }
      | Op::LoadPair { .. }
      | Op::Store { .. }
      | Op::StorePair { .. }
      | Op::Cmp { .. }
      | Op::CmpMem { .. }
      | Op::Branch(_)
      | Op::Jump(_)
      | Op::Ret => return None,
      _ => {},
   }
   match isa {
      Isa::X86_64 { .. } => {
         use iced_x86::{
            Decoder,
            DecoderOptions,
            Mnemonic,
            OpAccess,
            OpKind,
         };
         if matches!(
            step.native,
            Native::X86(Mnemonic::Nop | Mnemonic::Cmp | Mnemonic::Test)
         ) {
            return None;
         }
         if let Some(img) = image
            && let Some(code) = img.read(step.at, usize::from(step.len))
         {
            let insn = Decoder::with_ip(64, code, step.at as u64, DecoderOptions::NONE).decode();
            let info = factory.info(&insn);
            let writes_untracked = info.used_registers().iter().any(|u| {
               matches!(
                  u.access(),
                  OpAccess::Write
                     | OpAccess::ReadWrite
                     | OpAccess::CondWrite
                     | OpAccess::ReadCondWrite
               ) && !u.register().full_register().is_gpr64()
                  && u.register() != iced_x86::Register::RIP
            });
            let writes_mem = step.mem_write != MemWrite::None
               || info.used_memory().iter().any(|m| {
                  matches!(
                     m.access(),
                     OpAccess::Write
                        | OpAccess::ReadWrite
                        | OpAccess::CondWrite
                        | OpAccess::ReadCondWrite
                  )
               });
            if !writes_untracked && !writes_mem {
               return None;
            }
            let mut reg_ops = 0u32;
            for i in 0..insn.op_count() {
               if insn.op_kind(i) == OpKind::Register
                  && insn.op_register(i).full_register().is_gpr64()
               {
                  reg_ops |= 1u32 << insn.op_register(i).full_register().number();
               }
            }
            let mut mem_addr_mask = 0u32;
            for m in info.used_memory() {
               if m.base().full_register().is_gpr64() {
                  mem_addr_mask |= 1u32 << m.base().full_register().number();
               }
               if m.index().full_register().is_gpr64() {
                  mem_addr_mask |= 1u32 << m.index().full_register().number();
               }
            }
            let is_lea = insn.mnemonic() == Mnemonic::Lea;
            let mut read_gprs = 0u32;
            for u in info.used_registers() {
               if matches!(
                  u.access(),
                  OpAccess::Read
                     | OpAccess::ReadWrite
                     | OpAccess::CondRead
                     | OpAccess::ReadCondWrite
               ) && u.register().full_register().is_gpr64()
               {
                  let r = u.register().full_register().number();
                  let only_addr = !is_lea
                     && mem_addr_mask & (1u32 << r) != 0
                     && reg_ops & (1u32 << r) == 0;
                  if !only_addr && (r != usize::from(isa.sp()) || reg_ops & (1u32 << r) != 0) {
                     read_gprs |= 1u32 << r;
                  }
               }
            }
            let only_mem_base = !writes_untracked
               && matches!(step.mem_write, MemWrite::Base { .. })
               && !matches!(step.op, Op::Atomic { .. } | Op::Global { .. });
            return (read_gprs != 0).then_some((read_gprs, only_mem_base));
         }
         Some((!(1u32 << isa.sp()), false))
      },
      Isa::Aarch64 => {
         if matches!(
            step.native,
            Native::Arm64(
               phoenix_hook::arm64::Insn::CmpImm { .. } | phoenix_hook::arm64::Insn::CmpReg { .. }
            )
         ) {
            return None;
         }
         if let Some(img) = image
            && let Some(raw) = img.read(step.at, 4)
         {
            let word = u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]);
            // Pure SIMD/FP loads and stores (e.g. `stp q0, q1, [sp, #0x20]`,
            // `ld1 {v0.16b}, [x9], #16`) never move a GPR value into SIMD or
            // memory; their memory write is handled via `step.mem_write`.
            if ((word >> 25) & 0x5) == 0x4 && (word & (1 << 26)) != 0 {
               return None;
            }
            // SIMD/FP data processing moving a GPR into SIMD (e.g. `fmov d0, x0`,
            // `dup v0.2d, x0`, `ins v0.d[0], x0`): these do not write a GPR
            // (`step.writes == 0`), and any GPR source arrives in Rn (`bits 9..5`).
            // Instructions with `step.writes != 0` (such as `umov x0, v0.d[0]`)
            // read a SIMD register and write a GPR instead.
            if ((word >> 25) & 0x7) == 0b111 {
               if step.writes != 0 {
                  return None;
               }
               let rn = (word >> 5) & 31;
               return (rn < 31).then_some((1u32 << rn, false));
            }
            // Unmodeled integer memory writes/atomics and ADRP-relative global
            // stores read Rt (`4..0`); non-global writes/atomics may also read
            // Rs (`20..16`).
            if step.mem_write != MemWrite::None
               || matches!(step.op, Op::Atomic { .. } | Op::Global { store: true, .. })
            {
               let mut mask = 0u32;
               let rt = word & 31;
               if rt < 31 {
                  mask |= 1u32 << rt;
               }
               if !matches!(step.op, Op::Global { store: true, .. }) {
                  let rs = (word >> 16) & 31;
                  if rs < 31 {
                     mask |= 1u32 << rs;
                  }
               }
               let only_mem_base = matches!(step.mem_write, MemWrite::Base { .. })
                  && !matches!(step.op, Op::Atomic { .. } | Op::Global { .. });
               return (mask != 0).then_some((mask, only_mem_base));
            }
            return None;
         }
         Some((!(1u32 << isa.sp()), false))
      },
      Isa::Thumb2 => Some((!(1u32 << isa.sp()), false)),
   }
}

struct ToolbarCfg<'a> {
   isa:        Isa,
   image:      Option<&'a phoenix_hook::image::Image<'a>>,
   func_range: std::ops::Range<usize>,
   steps:      &'a [Step],
   by_addr:    &'a std::collections::HashMap<usize, usize>,
}

/// `toolbar + children_off` on every execution path reaching each step in
/// `steps`. Tracks stack-frame pointers and unescaped 8-byte stack spills across
/// all joins/loops, clears caller-saved registers and Win64 home-space /
/// stack-argument / below-SP spills on every call, invalidates spills through
/// typed [`MemWrite`] effects, requires full-width address arithmetic, and
/// rejects indirect jumps or unmapped branch edges.
#[expect(
   clippy::too_many_lines,
   reason = "fixed-point forward dataflow over registers, stack pointers, spills, and CFG edges"
)]
fn analyze_toolbar_ptrs(
   cfg: &ToolbarCfg<'_>,
   toolbar_arg: Reg,
   children_off: isize,
   callee_stack_args: &dyn Fn(usize) -> Option<isize>,
) -> Option<Vec<ToolbarState>> {
   const MAX_PASSES: usize = 64;
   let isa = cfg.isa;
   let image = cfg.image;
   let func_range = &cfg.func_range;
   let steps = cfg.steps;
   let by_addr = cfg.by_addr;
   if steps.is_empty() || steps.iter().any(flow::jumps_away) {
      return None;
   }
   let mut escaped_slots = std::collections::BTreeSet::new();
   let mut in_states = vec![ToolbarState::unreachable(); steps.len()];
   in_states[0] = ToolbarState::entry(isa, toolbar_arg);
   let mut factory = iced_x86::InstructionInfoFactory::new();

   for _ in 0..MAX_PASSES {
      let mut changed = false;
      for (idx, step) in steps.iter().enumerate() {
         if !in_states[idx].reachable {
            continue;
         }
         let before = in_states[idx].clone();
         let mut out = before.clone();
         clear_toolbar_regs(&mut out.regs, step.writes);
         clear_frame_regs(&mut out.frame, step.writes);
         if flow::calls(step) {
            for reg in
               std::iter::once(isa.sret()).chain((0..8).filter_map(|index| isa.arg(index)))
            {
               match before.frame[usize::from(reg)] {
                  FramePtr::Stack(escaped) => {
                     if escaped_slots.insert(escaped) {
                        changed = true;
                        for state in &mut in_states {
                           state
                              .slots
                              .retain(|&slot, _| !slot_escaped(&escaped_slots, slot));
                           if state
                              .entry_caller_slots
                              .iter()
                              .any(|&slot| slot_escaped(&escaped_slots, slot))
                           {
                              state.all_stack_escaped = true;
                              state.slots.clear();
                              state.entry_caller_slots.clear();
                           }
                        }
                     }
                     out.slots.retain(|&slot, _| !slot_escaped(&escaped_slots, slot));
                     if out
                        .entry_caller_slots
                        .iter()
                        .any(|&slot| slot_escaped(&escaped_slots, slot))
                     {
                        out.all_stack_escaped = true;
                        out.slots.clear();
                        out.entry_caller_slots.clear();
                     }
                  },
                  FramePtr::EntryCaller | FramePtr::MayAliasStack => {
                     out.all_stack_escaped = true;
                     out.slots.clear();
                     out.entry_caller_slots.clear();
                  },
                  FramePtr::Disjoint | FramePtr::Unset => {},
               }
            }
            if !out.slots.is_empty() || !out.entry_caller_slots.is_empty() {
               match before.frame[usize::from(isa.sp())] {
                  FramePtr::Stack(sp_off) => {
                     let home = if matches!(isa, Isa::X86_64 { win64: true }) {
                        0x20
                     } else {
                        0
                     };
                     let min_safe = match step.op {
                        Op::Call(callee) => {
                           callee_stack_args(callee)
                              .and_then(|arg_bytes| sp_off.checked_add(home)?.checked_add(arg_bytes))
                        },
                        _ => None,
                     };
                     if let Some(min_safe) = min_safe {
                        if out.entry_caller_slots.iter().any(|&slot| slot < min_safe) {
                           out.all_stack_escaped = true;
                           out.slots.clear();
                           out.entry_caller_slots.clear();
                        } else {
                           out.slots.retain(|&slot, _| slot >= min_safe);
                        }
                     } else {
                        if !out.entry_caller_slots.is_empty() {
                           out.all_stack_escaped = true;
                           out.entry_caller_slots.clear();
                        }
                        out.slots.clear();
                     }
                  },
                  FramePtr::Disjoint
                  | FramePtr::EntryCaller
                  | FramePtr::MayAliasStack
                  | FramePtr::Unset => {
                     if !out.entry_caller_slots.is_empty() {
                        out.all_stack_escaped = true;
                        out.entry_caller_slots.clear();
                     }
                     out.slots.clear();
                  },
               }
            }
            clear_toolbar_regs(&mut out.regs, isa.caller_saved());
            clear_frame_regs(&mut out.frame, isa.caller_saved());
         } else {
            let mut handled_mem_write = false;
            match step.op {
               Op::Move { dst, src } if !step.narrow => {
                  out.regs[usize::from(dst)] = before.regs[usize::from(src)];
                  out.frame[usize::from(dst)] = before.frame[usize::from(src)];
               },
               Op::Addr { reg, .. } => {
                  out.frame[usize::from(reg)] = FramePtr::Disjoint;
               },
               Op::Imm { reg, .. } if !step.narrow => {
                  out.frame[usize::from(reg)] = FramePtr::Disjoint;
               },
               Op::Offset { reg, base, offset } if !step.narrow => {
                  let base_frame = before.frame[usize::from(base)];
                  let next_frame = base_frame.offset(offset);
                  out.frame[usize::from(reg)] = next_frame;
                  if offset == 0 {
                     out.regs[usize::from(reg)] = before.regs[usize::from(base)];
                  } else if offset == children_off
                     && before.regs[usize::from(base)] == ToolbarPtr::Toolbar
                  {
                     out.regs[usize::from(reg)] = ToolbarPtr::Children;
                  }
               },
               Op::Store {
                  value,
                  base,
                  offset,
                  size,
               } => {
                  handled_mem_write = true;
                  let stack_slot = match before.frame[usize::from(base)] {
                     FramePtr::Stack(base_off) => base_off.checked_add(offset),
                     _ => None,
                  };
                  if let Value::Reg(src) = value
                     && (isa != Isa::Aarch64 || src != 31)
                  {
                     match before.frame[usize::from(src)] {
                        FramePtr::Stack(escaped) => {
                           if escaped_slots.insert(escaped) {
                              changed = true;
                              out.slots.retain(|&slot, _| !slot_escaped(&escaped_slots, slot));
                              if out
                                 .entry_caller_slots
                                 .iter()
                                 .any(|&slot| slot_escaped(&escaped_slots, slot))
                              {
                                 out.all_stack_escaped = true;
                                 out.slots.clear();
                                 out.entry_caller_slots.clear();
                              }
                              for state in &mut in_states {
                                 state
                                    .slots
                                    .retain(|&slot, _| !slot_escaped(&escaped_slots, slot));
                                 if state
                                    .entry_caller_slots
                                    .iter()
                                    .any(|&slot| slot_escaped(&escaped_slots, slot))
                                 {
                                    state.all_stack_escaped = true;
                                    state.slots.clear();
                                    state.entry_caller_slots.clear();
                                 }
                              }
                           }
                        },
                        FramePtr::EntryCaller if let Some(slot) = stack_slot => {
                           out.record_entry_caller_slot(slot, &escaped_slots);
                        },
                        FramePtr::EntryCaller | FramePtr::MayAliasStack => {
                           out.all_stack_escaped = true;
                           out.slots.clear();
                           out.entry_caller_slots.clear();
                        },
                        FramePtr::Disjoint | FramePtr::Unset => {},
                     }
                  }
                  match before.frame[usize::from(base)] {
                     FramePtr::Stack(base_off) => {
                        if let Some(slot) = base_off.checked_add(offset) {
                           out.invalidate_slot_range(slot, usize::from(size));
                           if size == 8
                              && !out.all_stack_escaped
                              && !slot_escaped(&escaped_slots, slot)
                              && let Value::Reg(src) = value
                              && (isa != Isa::Aarch64 || src != 31)
                              && matches!(
                                 before.regs[usize::from(src)],
                                 ToolbarPtr::Toolbar | ToolbarPtr::Children
                              )
                           {
                              out.slots.insert(slot, before.regs[usize::from(src)]);
                           }
                        } else {
                           out.slots.clear();
                        }
                     },
                     FramePtr::Disjoint => {},
                     FramePtr::EntryCaller | FramePtr::MayAliasStack | FramePtr::Unset => {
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
                  let pair_base_slot = match before.frame[usize::from(base)] {
                     FramePtr::Stack(base_off) => base_off.checked_add(offset),
                     _ => None,
                  };
                  for (lane, src) in [first, second].into_iter().enumerate() {
                     if isa == Isa::Aarch64 && src == 31 {
                        continue;
                     }
                     let lane_slot = pair_base_slot.and_then(|s| {
                        s.checked_add(isize::try_from(lane).ok()?.checked_mul(isize::from(size))?)
                     });
                     match before.frame[usize::from(src)] {
                        FramePtr::Stack(escaped) => {
                           if escaped_slots.insert(escaped) {
                              changed = true;
                              out.slots.retain(|&slot, _| !slot_escaped(&escaped_slots, slot));
                              if out
                                 .entry_caller_slots
                                 .iter()
                                 .any(|&slot| slot_escaped(&escaped_slots, slot))
                              {
                                 out.all_stack_escaped = true;
                                 out.slots.clear();
                                 out.entry_caller_slots.clear();
                              }
                              for state in &mut in_states {
                                 state
                                    .slots
                                    .retain(|&slot, _| !slot_escaped(&escaped_slots, slot));
                                 if state
                                    .entry_caller_slots
                                    .iter()
                                    .any(|&slot| slot_escaped(&escaped_slots, slot))
                                 {
                                    state.all_stack_escaped = true;
                                    state.slots.clear();
                                    state.entry_caller_slots.clear();
                                 }
                              }
                           }
                        },
                        FramePtr::EntryCaller if let Some(slot) = lane_slot => {
                           out.record_entry_caller_slot(slot, &escaped_slots);
                        },
                        FramePtr::EntryCaller | FramePtr::MayAliasStack => {
                           out.all_stack_escaped = true;
                           out.slots.clear();
                           out.entry_caller_slots.clear();
                        },
                        FramePtr::Disjoint | FramePtr::Unset => {},
                     }
                  }
                  match before.frame[usize::from(base)] {
                     FramePtr::Stack(base_off) => {
                        if let Some(slot) = base_off.checked_add(offset) {
                           out.invalidate_slot_range(slot, usize::from(size) * 2);
                           if size == 8 && !out.all_stack_escaped {
                              if !slot_escaped(&escaped_slots, slot)
                                 && (isa != Isa::Aarch64 || first != 31)
                                 && matches!(
                                    before.regs[usize::from(first)],
                                    ToolbarPtr::Toolbar | ToolbarPtr::Children
                                 )
                              {
                                 out.slots.insert(slot, before.regs[usize::from(first)]);
                              }
                              if let Some(next_slot) = slot.checked_add(8)
                                 && !slot_escaped(&escaped_slots, next_slot)
                                 && (isa != Isa::Aarch64 || second != 31)
                                 && matches!(
                                    before.regs[usize::from(second)],
                                    ToolbarPtr::Toolbar | ToolbarPtr::Children
                                 )
                              {
                                 out.slots.insert(next_slot, before.regs[usize::from(second)]);
                              }
                           }
                        } else {
                           out.slots.clear();
                        }
                     },
                     FramePtr::Disjoint => {},
                     FramePtr::EntryCaller | FramePtr::MayAliasStack | FramePtr::Unset => {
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
                  if isa != Isa::Aarch64 || reg != 31 {
                     if size == 8
                        && let FramePtr::Stack(base_off) = before.frame[usize::from(base)]
                        && let Some(slot) = base_off.checked_add(offset)
                        && let Some(&val) = before.slots.get(&slot)
                     {
                        out.regs[usize::from(reg)] = val;
                        out.frame[usize::from(reg)] = FramePtr::Disjoint;
                     } else if escaped_slots.is_empty() && !before.all_stack_escaped {
                        out.frame[usize::from(reg)] = FramePtr::EntryCaller;
                     }
                  }
               },
               Op::LoadPair {
                  regs: [first, second],
                  base,
                  offset,
                  size,
               } => {
                  let default_frame = if escaped_slots.is_empty() && !before.all_stack_escaped {
                     FramePtr::EntryCaller
                  } else {
                     FramePtr::MayAliasStack
                  };
                  if isa != Isa::Aarch64 || first != 31 {
                     out.frame[usize::from(first)] = default_frame;
                  }
                  if isa != Isa::Aarch64 || second != 31 {
                     out.frame[usize::from(second)] = default_frame;
                  }
                  if size == 8
                     && let FramePtr::Stack(base_off) = before.frame[usize::from(base)]
                     && let Some(slot) = base_off.checked_add(offset)
                  {
                     if (isa != Isa::Aarch64 || first != 31)
                        && let Some(&val) = before.slots.get(&slot)
                     {
                        out.regs[usize::from(first)] = val;
                        out.frame[usize::from(first)] = FramePtr::Disjoint;
                     }
                     if (isa != Isa::Aarch64 || second != 31)
                        && let Some(next_slot) = slot.checked_add(8)
                        && let Some(&val) = before.slots.get(&next_slot)
                     {
                        out.regs[usize::from(second)] = val;
                        out.frame[usize::from(second)] = FramePtr::Disjoint;
                     }
                  }
               },
               _ => {
                  if let Some((read_mask, only_mem_base)) =
                     unmodeled_escaped_regs(isa, image, step, &mut factory)
                  {
                     let mem_base_slot = if only_mem_base
                        && let MemWrite::Base { base, offset, .. } = step.mem_write
                        && let FramePtr::Stack(base_off) = before.frame[usize::from(base)]
                     {
                        base_off.checked_add(offset)
                     } else {
                        None
                     };
                     for reg in 0..32usize {
                        if read_mask & (1u32 << reg) == 0 {
                           continue;
                        }
                        match before.frame[reg] {
                           FramePtr::Stack(escaped) => {
                              if escaped_slots.insert(escaped) {
                                 changed = true;
                                 out.slots
                                    .retain(|&slot, _| !slot_escaped(&escaped_slots, slot));
                                 if out
                                    .entry_caller_slots
                                    .iter()
                                    .any(|&slot| slot_escaped(&escaped_slots, slot))
                                 {
                                    out.all_stack_escaped = true;
                                    out.slots.clear();
                                    out.entry_caller_slots.clear();
                                 }
                                 for state in &mut in_states {
                                    state
                                       .slots
                                       .retain(|&slot, _| !slot_escaped(&escaped_slots, slot));
                                    if state
                                       .entry_caller_slots
                                       .iter()
                                       .any(|&slot| slot_escaped(&escaped_slots, slot))
                                    {
                                       state.all_stack_escaped = true;
                                       state.slots.clear();
                                       state.entry_caller_slots.clear();
                                    }
                                 }
                              }
                           },
                           FramePtr::EntryCaller if let Some(slot) = mem_base_slot => {
                              out.record_entry_caller_slot(slot, &escaped_slots);
                           },
                           FramePtr::EntryCaller | FramePtr::MayAliasStack => {
                              out.all_stack_escaped = true;
                              out.slots.clear();
                              out.entry_caller_slots.clear();
                           },
                           FramePtr::Disjoint | FramePtr::Unset => {},
                        }
                     }
                  }
               },
            }
            if !handled_mem_write {
               match step.mem_write {
                  MemWrite::None => {
                     if let Op::Atomic { base, .. } = step.op
                        && before.frame[usize::from(base)] != FramePtr::Disjoint
                     {
                        out.slots.clear();
                     }
                  },
                  MemWrite::Base { base, offset, size } => {
                     match before.frame[usize::from(base)] {
                        FramePtr::Stack(base_off) => {
                           if let Some(slot) = base_off.checked_add(offset) {
                              out.invalidate_slot_range(slot, usize::from(size));
                           } else {
                              out.slots.clear();
                           }
                        },
                        FramePtr::Disjoint => {},
                        FramePtr::EntryCaller | FramePtr::MayAliasStack | FramePtr::Unset => {
                           out.slots.clear();
                        },
                     }
                  },
                  MemWrite::Unknown => {
                     out.slots.clear();
                  },
               }
            }
         }
         if let Some((reg, by)) = step.writeback {
            out.regs[usize::from(reg)] = ToolbarPtr::Unknown;
            out.frame[usize::from(reg)] = before.frame[usize::from(reg)].offset(by);
         }
         match step.op {
            Op::Branch(target) => {
               if idx + 1 < steps.len() {
                  changed |= in_states[idx + 1].meet_from(&out);
               }
               let &target_idx = by_addr.get(&target)?;
               changed |= in_states[target_idx].meet_from(&out);
            },
            Op::Jump(target) => {
               if func_range.contains(&target) {
                  let &target_idx = by_addr.get(&target)?;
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
         return Some(in_states);
      }
   }
   None
}

/// Checks that `steps` is a straight-line forwarding thunk (no branches, no
/// indirect jumps, no intervening calls, no writes to `arg1`) that transforms
/// `arg0` from `toolbar` to `toolbar + children_off` and jumps or calls into
/// `div_push_any`.
fn check_div_push_thunk_steps(
   steps: &[Step],
   arg0: Reg,
   arg1: Reg,
   children_off: isize,
   div_push_any: usize,
) -> bool {
   let mut regs = [ToolbarPtr::Unknown; 32];
   regs[usize::from(arg0)] = ToolbarPtr::Toolbar;
   let mut called_push = false;
   for step in steps.iter().take(6) {
      if matches!(step.op, Op::Branch(_)) || flow::jumps_away(step) {
         return false;
      }
      if called_push {
         match step.op {
            Op::Ret => return true,
            Op::Call(_) | Op::Jump(_) => return false,
            _ if flow::calls(step) => return false,
            _ => {},
         }
      } else {
         match step.op {
            Op::Jump(target) if target == div_push_any => {
               return regs[usize::from(arg0)] == ToolbarPtr::Children;
            },
            Op::Call(target) if target == div_push_any => {
               if regs[usize::from(arg0)] != ToolbarPtr::Children {
                  return false;
               }
               called_push = true;
               continue;
            },
            Op::Call(_) | Op::Jump(_) | Op::Ret => return false,
            _ if flow::calls(step) => return false,
            _ => {},
         }
         if step.writes & (1 << arg1) != 0 || step.writeback.is_some_and(|(reg, _)| reg == arg1) {
            return false;
         }
         let before = regs;
         clear_toolbar_regs(&mut regs, step.writes);
         match step.op {
            Op::Move { dst, src } if !step.narrow => regs[usize::from(dst)] = before[usize::from(src)],
            Op::Offset {
               reg,
               base,
               offset: 0,
            } if !step.narrow => regs[usize::from(reg)] = before[usize::from(base)],
            Op::Offset { reg, base, offset }
               if !step.narrow
                  && offset == children_off
                  && before[usize::from(base)] == ToolbarPtr::Toolbar =>
            {
               regs[usize::from(reg)] = ToolbarPtr::Children;
            },
            _ => {},
         }
         if let Some((reg, _)) = step.writeback {
            regs[usize::from(reg)] = ToolbarPtr::Unknown;
         }
      }
   }
   false
}

/// Whether `append` pushes directly onto a GPUI `Div`'s children list.
///
/// Checks that `toolbar_size == div_size` and that `append` calls `div_push_any`
/// with `toolbar + div_children` (proven on every incoming path), either
/// directly or through a straight-line offset-and-jump thunk.
#[must_use]
pub fn toolbar_is_div(
   ix: &Index<'_>,
   append: usize,
   toolbar_size: usize,
   div_size: usize,
   div_children: usize,
   div_push_any: usize,
) -> bool {
   if toolbar_size != div_size {
      return false;
   }
   let (Some(toolbar_arg), Some(arg0), Some(arg1)) =
      (ix.isa.slot_arg(0), ix.isa.arg(0), ix.isa.arg(1))
   else {
      return false;
   };
   let Ok(func) = ix.func(append) else {
      return false;
   };
   let (steps, by_addr) = flatten_with_addr_map(ix, &func);
   let Ok(children_off) = isize::try_from(div_children) else {
      return false;
   };
   let stack_args = |callee: usize| super::modal::toolbar_callee_stack_arg_bytes(ix, callee);
   let cfg = ToolbarCfg {
      isa:        ix.isa,
      image:      Some(ix.image),
      func_range: func.start..func.end,
      steps:      &steps,
      by_addr:    &by_addr,
   };
   let Some(in_states) = analyze_toolbar_ptrs(&cfg, toolbar_arg, children_off, &stack_args) else {
      return false;
   };
   for (step, state) in steps.iter().zip(&in_states) {
      if !state.reachable {
         continue;
      }
      let callee = match step.op {
         Op::Call(callee) => callee,
         Op::Jump(callee) if !(func.start..func.end).contains(&callee) => callee,
         _ => continue,
      };
      if callee == div_push_any {
         if state.regs[usize::from(arg0)] == ToolbarPtr::Children {
            return true;
         }
         continue;
      }
      if state.regs[usize::from(arg0)] == ToolbarPtr::Toolbar
         && is_div_push_thunk(ix, callee, arg0, arg1, children_off, div_push_any)
      {
         return true;
      }
   }
   false
}

/// Whether `callee` is a small straight-line forwarding thunk that offsets
/// `arg0` by `children_off` without touching `arg1` and tails into
/// `div_push_any`.
fn is_div_push_thunk(
   ix: &Index<'_>,
   callee: usize,
   arg0: Reg,
   arg1: Reg,
   children_off: isize,
   div_push_any: usize,
) -> bool {
   // Win64 leaf thunks (`add rcx, 0x40; jmp div_push_any`) omit `.pdata`
   // entries, so fall back to decoding a short window starting at `callee`.
   let steps = ix.func(callee).map_or_else(
      |_| op::decode(ix.image, ix.isa, callee, callee + 0x20),
      |func| func.flat_steps(),
   );
   check_div_push_thunk_steps(&steps, arg0, arg1, children_off, div_push_any)
}

/// Where a click handler setter stores the handler in the button it takes,
/// and the button's bytes it then copies out: the `Rc` data word and the
/// vtable address after it, both stored off the button.
fn handler_store(ix: &Index<'_>, setter: usize) -> Option<(usize, usize)> {
   let button = ix.isa.slot_arg(0)?;
   let steps = ix.func(setter).ok()?.flat_steps();
   let held = holders(ix.isa, &steps, button);
   let mut words = Vec::new();
   let mut vtables = Vec::new();
   flow::walk(ix.isa, &steps, |index, step, regs| {
      let holds = |reg: Reg| held[index] & 1 << reg != 0;
      let vtable = |reg: Reg| matches!(regs[usize::from(reg)], Val::Addr(_));
      match step.op {
         Op::Store {
            value: Value::Reg(value),
            base,
            offset,
            size: 8,
         } if holds(base) => {
            words.push(offset);
            if vtable(value) {
               vtables.push(offset - 8);
            }
         },
         Op::StorePair {
            values: [_, value],
            base,
            offset,
            size: 8,
         } if holds(base) && vtable(value) => {
            words.push(offset);
            vtables.push(offset);
         },
         _ => {},
      }
   });
   let mut on_clicks = vtables
      .into_iter()
      .filter(|offset| words.contains(offset))
      .filter_map(|offset| usize::try_from(offset).ok())
      .collect::<Vec<_>>();
   on_clicks.sort_unstable();
   on_clicks.dedup();
   let [on_click] = on_clicks[..] else {
      return None;
   };
   let [size] = copies_from(ix, &steps, button)[..] else {
      return None;
   };
   Some((on_click, size))
}

/// The sizes `steps` copy from what `src` held on entry, through a call taking
/// `(dst, src, len)` or x86's `rep movs`, each once.
fn copies_from(ix: &Index<'_>, steps: &[Step], src: Reg) -> Vec<usize> {
   let held = holders(ix.isa, steps, src);
   let (Some(from), Some(len)) = (ix.isa.arg(1), ix.isa.arg(2)) else {
      return Vec::new();
   };
   let mut sizes = Vec::new();
   flow::walk(ix.isa, steps, |index, step, regs| {
      let holds = |reg: Reg| held[index] & 1 << reg != 0;
      let imm = |reg: Reg| {
         match regs[usize::from(reg)] {
            Val::Imm(value) => usize::try_from(value).ok(),
            _ => None,
         }
      };
      let size = match (step.op, step.native) {
         (Op::Call(_) | Op::Jump(_), _) if holds(from) => imm(len),
         (_, Native::X86(Mnemonic::Movsb)) if holds(6) => imm(1),
         (_, Native::X86(Mnemonic::Movsq)) if holds(6) => imm(1).map(|words| words * 8),
         _ => None,
      };
      sizes.extend(size);
   });
   sizes.sort_unstable();
   sizes.dedup();
   sizes
}

/// The calls in `func`'s flattened steps, with their indices.
fn flat_calls(func: &Func<'_>) -> Vec<(usize, usize)> {
   func
      .flat_steps()
      .iter()
      .enumerate()
      .filter_map(|(index, step)| {
         match step.op {
            Op::Call(callee) => Some((index, callee)),
            _ => None,
         }
      })
      .collect()
}

/// The one load of `id`'s exact address, and that address. Ids are packed back
/// to back without a NUL, so a load of an earlier literal doesn't count.
fn exact_load(ix: &Index<'_>, id: &[u8]) -> Found<(usize, usize)> {
   let loads = ix
      .text(id)
      .into_iter()
      .flat_map(|at| ix.loads_of(at..at + 1))
      .collect::<Vec<_>>();
   one(&format!("{} load", String::from_utf8_lossy(id)), &loads)
}

/// The channel row's element id, keyed by its channel.
const CHANNEL_ROW_ID: &[u8] = b"sidebar-channel";
/// The id of the channel name's element in the row.
const CHANNEL_NAME_ID: &[u8] = b"ch-name";
/// mana-html's list item, whose label setter the row hands the name to.
const LIST_ITEM_SOURCE: &str = "list_item.rs";
/// Label setters are a few dozen instructions.
const MAX_LABEL_SETTER: usize = 0x100;
/// How far from the name id's load the row keys it by the channel.
const ID_WINDOW: usize = 8;
/// How far back a register is traced to the instruction setting it.
const TRACE: usize = 64;
/// Win64 frames address their slots from `rbp`.
const RBP: Reg = 5;
/// How many instructions into the row its prologue spills its arguments.
const PROLOGUE: usize = 32;

/// The channel list's row renderer, and where the channel's name joins it.
///
/// The row builds the name element with an id of its own (`ch-name`, keyed by
/// the channel id it reads from a frame slot) and hands it to mana-html's
/// `ListItem` label setter, `(sret, item, &name) -> ListItem`, which converts
/// it into the `AnyElement` kept in one of the item's slots.
#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
pub struct ChannelRow {
   pub func:    usize,
   /// The one call setting a `ListItem` label in the row.
   pub site:    usize,
   pub setter:  usize,
   /// What the island hands the detour, which the slot is read from.
   pub frame:   Frame,
   /// `[frame+channel]` is the row's channel id.
   pub channel: usize,
   /// `frame+name` is the name the setter is handed, from which arm64's
   /// entry hook on the setter finds the frame.
   pub name:    usize,
   /// The label's `AnyElement` in the list item the setter returns.
   pub label:   usize,
   /// Where the row keeps its `window` and `cx`, when its prologue spills
   /// them as decoded.
   pub args:    Option<RenderArgs>,
   /// Where the row sets the item's start slot, which holds the channel's
   /// type icon, when found. Win64 only.
   pub start:   Option<StartSlot>,
}

/// The row's call to the `ListItem` setter that stores the start slot,
/// `(sret, item, &element) -> ListItem` like the label's, after the label.
#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
pub struct StartSlot {
   pub site: usize,
   /// The slot's `AnyElement` in the list item the setter returns.
   pub slot: usize,
}

/// Where the row's prologue spills `RenderOnce::render(self, window, cx)`'s
/// last two arguments.
///
/// `[frame+window]` is the `&mut Window` and `[frame+app]` the `&mut App`
/// rendering the channel list, unchanged up to the label call.
#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
pub struct RenderArgs {
   pub window: usize,
   pub app:    usize,
}

/// Finds [`ChannelRow`] from the row's `sidebar-channel` id.
///
/// ```text
/// mov rcx,[rbp+channel]
/// lea rdx,["ch-name"]
/// mov [rax+18h],rdx
/// mov [rax+8],rcx
/// ```
pub fn channel_row(ix: &Index<'_>) -> Found<ChannelRow> {
   // A second view keys its element by the same id but builds no name label.
   crate::locate::one_decoded("channel row", ix.literal(CHANNEL_ROW_ID), |func| {
      if ix.isa == (Isa::X86_64 { win64: true }) {
         frame_row(ix, func)
      } else {
         stack_row(ix, func)
      }
   })
}

/// [`channel_row`] for Win64 frames addressed from `rbp`.
fn frame_row(ix: &Index<'_>, func: Func<'_>) -> Found<ChannelRow> {
   let steps = func.steps();
   let names = ix.text(CHANNEL_NAME_ID);
   let loads = steps
      .iter()
      .enumerate()
      .filter_map(|(at, step)| {
         match step.op {
            Op::Addr { reg, target } if names.contains(&target) => Some((at, reg)),
            _ => None,
         }
      })
      .collect::<Vec<_>>();
   let (name_at, name) = one("channel name id load", &loads)?;
   let keyed = name_at + 1..steps.len().min(name_at + 1 + ID_WINDOW);
   let ids = keyed
      .clone()
      .filter_map(|at| {
         match steps[at].op {
            Op::Store {
               value: Value::Reg(reg),
               base,
               size: 8,
               ..
            } if reg == name && setter_of(ix, &steps, at, reg) == Some(name_at) => Some(base),
            _ => None,
         }
      })
      .collect::<Vec<_>>();
   let id = one("channel name id store", &ids)?;
   let channels = keyed
      .filter_map(|at| {
         match steps[at].op {
            Op::Store {
               value: Value::Reg(reg),
               base,
               offset: 8,
               size: 8,
            } if base == id => Some((at, reg)),
            _ => None,
         }
      })
      .collect::<Vec<_>>();
   let (stored_at, channel) = one("channel id store", &channels)?;
   let (loaded_at, channel) = setter_of(ix, &steps, stored_at, channel)
      .and_then(|at| {
         match steps[at].op {
            Op::Load {
               base: RBP,
               offset,
               size: 8,
               ..
            } => Some((at, usize::try_from(offset).ok()?)),
            _ => None,
         }
      })
      .ok_or("the channel id is not loaded from the frame")?;
   let (call_at, label, name) = label_call(ix, &steps, stored_at, (loaded_at, channel))?;
   let call = steps[call_at];
   let Op::Call(setter) = call.op else {
      return Err(format!("the label call at {:#x} is no direct call", call.at));
   };
   if !rows::hookable(ix, &call) {
      return Err(format!("the label call at {:#x} cannot be hooked", call.at));
   }
   Ok(ChannelRow {
      func: func.start,
      site: call.at,
      setter,
      frame: Frame::Reg(iced_x86::Register::RBP),
      channel,
      name: usize::try_from(name).map_err(|_| "the name sits below the frame")?,
      label,
      args: render_args(ix, &steps, call_at),
      start: start_slot_call(ix, &steps, call_at, setter, label).ok(),
   })
}

/// The channel id's offset in its `ElementId` below the name's pointer.
const CHANNEL_BELOW_NAME: isize = 0x10;

/// [`channel_row`] for frames addressed from the stack pointer, System V's
/// and arm64's, whose outlined stubs store the id's fields straight to `sp`.
///
/// The row stores the `ch-name` literal into the name's id and the channel id
/// it loaded from a stack slot 16 bytes below it, then hands the label setter
/// three stack slots, the name last. Slots are relative to the stack pointer
/// at that call.
fn stack_row(ix: &Index<'_>, func: Func<'_>) -> Found<ChannelRow> {
   let steps = func.flat_steps();
   let names = ix.text(CHANNEL_NAME_ID);
   let window = ix.isa.slot_arg(1).ok_or("no window argument register")?;
   let app = ix.isa.slot_arg(2).ok_or("no app argument register")?;
   let FrameAccesses {
      stores,
      writes,
      spills,
      calls,
   } = frame_accesses(ix, &steps, [window, app]);

   let literal_stores = stores
      .iter()
      .filter(|(_, _, val)| matches!(val, Val::Addr(target) if names.contains(target)))
      .map(|&(index, slot, _)| (index, slot))
      .collect::<Vec<_>>();
   let (name_at, name_field) = one("channel name id store", &literal_stores)?;
   let channels = stores
      .iter()
      .filter(|&&(index, slot, _)| {
         index.abs_diff(name_at) <= ID_WINDOW && slot == name_field - CHANNEL_BELOW_NAME
      })
      .filter_map(|&(index, _, val)| {
         match val {
            Val::Spilled { slot, bias: 0 } => Some((index, slot)),
            _ => None,
         }
      })
      .collect::<Vec<_>>();
   let (stored_at, channel) = one("channel id store", &channels)?;

   let setters = calls
      .iter()
      .filter_map(|&(index, callee, sp, passed)| {
         Some((index, callee, sp, passed, label_slot(ix, callee)?))
      })
      .collect::<Vec<_>>();
   let (call_at, setter, sp_at, passed, label) = one("channel row label setter call", &setters)?;
   let call = steps[call_at];
   if call_at < stored_at || ix.function(call.at).map(|it| it.start) != Some(func.start) {
      return Err(format!(
         "the label call at {:#x} is not the row's own after the name",
         call.at
      ));
   }
   let Val::Stack(sp_at) = sp_at else {
      return Err(format!("the stack pointer is lost at the label call {:#x}", call.at));
   };
   let Some(Val::Stack(name)) = passed[2] else {
      return Err(format!("the label call at {:#x} passes no name slot", call.at));
   };
   if !passed.iter().all(|arg| matches!(arg, Some(Val::Stack(_)))) {
      return Err(format!("the label call at {:#x} passes no stack slots", call.at));
   }
   if matches!(ix.isa, Isa::X86_64 { .. }) && !rows::hookable(ix, &call) {
      return Err(format!("the label call at {:#x} cannot be hooked", call.at));
   }
   let overlaps = |slot: isize, from: usize| {
      writes.iter().any(|&(index, at, size)| {
         (from..call_at).contains(&index)
            && if size == 0 { at == slot } else { at < slot + 8 && slot < at + size }
      })
   };
   if overlaps(channel, stored_at) {
      return Err("the channel id slot changes before the label call".to_owned());
   }
   let from_sp = |slot: isize| usize::try_from(slot - sp_at).ok();
   let spill = |reg: Reg| {
      let (index, _, slot) = spills.iter().find(|&&(index, of, _)| of == reg && index < call_at)?;
      (!overlaps(*slot, index + 1)).then_some(())?;
      from_sp(*slot)
   };
   let args = spill(window).zip(spill(app)).map(|(window, app)| RenderArgs { window, app });
   Ok(ChannelRow {
      func: func.start,
      site: call.at,
      setter,
      frame: Frame::Stack,
      channel: from_sp(channel).ok_or("the channel id sits below the stack pointer")?,
      name: from_sp(name).ok_or("the name sits below the stack pointer")?,
      label,
      args,
      start: None,
   })
}

/// What one walk over a row addressing its frame from the stack pointer finds,
/// each with its step's index and slots relative to the stack pointer on
/// entry.
struct FrameAccesses {
   /// 8-byte register stores, with the value stored.
   stores: Vec<(usize, isize, Val)>,
   /// Every write and its bytes, 0 for taking a slot's address.
   writes: Vec<(usize, isize, isize)>,
   /// Stores of what an argument register held on entry, with the register.
   spills: Vec<(usize, Reg, isize)>,
   /// Direct calls with the stack pointer and the return slot, first and
   /// second slot arguments.
   calls:  Vec<(usize, usize, Val, [Option<Val>; 3])>,
}

fn frame_accesses(ix: &Index<'_>, steps: &[Step], args: [Reg; 2]) -> FrameAccesses {
   let held = args.map(|reg| holders(ix.isa, steps, reg));
   let sp = usize::from(ix.isa.sp());
   let mut found = FrameAccesses {
      stores: Vec::new(),
      writes: Vec::new(),
      spills: Vec::new(),
      calls:  Vec::new(),
   };
   flow::walk(ix.isa, steps, |index, step, regs| {
      let at = |base: Reg, offset: isize| {
         match regs[usize::from(base)] {
            Val::Stack(slot) => Some(slot + offset),
            _ => None,
         }
      };
      match step.op {
         Op::Store {
            value,
            base,
            offset,
            size,
         } => {
            let Some(slot) = at(base, offset) else {
               return;
            };
            found.writes.push((index, slot, isize::from(size)));
            if let (Value::Reg(reg), 8) = (value, size) {
               found.stores.push((index, slot, regs[usize::from(reg)]));
               let spilled = args
                  .iter()
                  .zip(&held)
                  .find(|(_, mask)| mask[index] & 1 << reg != 0);
               found
                  .spills
                  .extend(spilled.map(|(&arg, _)| (index, arg, slot)));
            }
         },
         Op::StorePair {
            base, offset, size, ..
         } => {
            let write = at(base, offset).map(|slot| (index, slot, 2 * isize::from(size)));
            found.writes.extend(write);
         },
         Op::Offset { base, offset, .. } => {
            found.writes.extend(at(base, offset).map(|slot| (index, slot, 0)));
         },
         Op::Call(callee) => {
            let arg = |reg: Option<Reg>| reg.map(|reg| regs[usize::from(reg)]);
            let passed = [
               Some(regs[usize::from(ix.isa.sret())]),
               arg(ix.isa.slot_arg(0)),
               arg(ix.isa.slot_arg(1)),
            ];
            found.calls.push((index, callee, regs[sp], passed));
         },
         _ => {},
      }
   });
   found
}

/// Where the row's prologue spills its third and fourth arguments, both left
/// alone up to the label call at `call_at`.
fn render_args(ix: &Index<'_>, steps: &[Step], call_at: usize) -> Option<RenderArgs> {
   let spill = |arg| {
      let reg = ix.isa.arg(arg)?;
      let at = steps.iter().take(PROLOGUE).position(|step| {
         matches!(step.op, Op::Store { value: Value::Reg(r), base: RBP, size: 8, .. } if r == reg)
      })?;
      if steps[..at].iter().any(|step| step.writes & 1 << reg != 0) {
         return None;
      }
      let Op::Store { offset, .. } = steps[at].op else {
         return None;
      };
      let slot = usize::try_from(offset).ok()?;
      steps
         .get(at + 1..call_at)?
         .iter()
         .all(|step| !touches_slot(step, slot))
         .then_some(slot)
   };
   Some(RenderArgs {
      window: spill(2)?,
      app:    spill(3)?,
   })
}

/// The one `ListItem` label setter call in the row, after the channel id's
/// store at `stored_at`, with the label's field. The call must pass three
/// frame slots, the third the name built after its id, and nothing from the
/// channel id's load at `loaded_at` to the call may change its `slot`.
fn label_call(
   ix: &Index<'_>,
   steps: &[Step],
   stored_at: usize,
   (loaded_at, slot): (usize, usize),
) -> Found<(usize, usize, isize)> {
   let setters = steps
      .iter()
      .enumerate()
      .filter_map(|(at, step)| {
         match step.op {
            Op::Call(callee) => Some((at, label_slot(ix, callee)?)),
            _ => None,
         }
      })
      .collect::<Vec<_>>();
   let (call_at, label) = one("channel row label setter call", &setters)?;
   if call_at < stored_at {
      return Err(format!(
         "the label is set at {:#x}, before the name",
         steps[call_at].at
      ));
   }
   let call = steps[call_at];
   let args = (0..3)
      .map(|arg| {
         ix.isa
            .arg(arg)
            .and_then(|reg| frame_arg(ix, steps, call_at, reg))
      })
      .collect::<Option<Vec<_>>>()
      .ok_or_else(|| format!("the label call at {:#x} passes no frame slots", call.at))?;
   // The name element is built by a call after its id, into the slot the
   // setter is handed. Before 2.0.3 it is the first call after the id; 2.0.3
   // builds it elsewhere first and may wrap it into that slot.
   let first = ix.isa.arg(0).ok_or("no first argument register")?;
   let built = (stored_at + 1..call_at)
      .any(|at| flow::calls(&steps[at]) && frame_arg(ix, steps, at, first) == Some(args[2]));
   if !built {
      return Err(format!(
         "the label call at {:#x} is not handed the name",
         call.at
      ));
   }
   if let Some(step) = steps[loaded_at + 1..call_at]
      .iter()
      .find(|step| touches_slot(step, slot))
   {
      return Err(format!("the channel id slot changes at {:#x}", step.at));
   }
   Ok((call_at, label, args[2]))
}

/// The index of the instruction that last set `reg` before `at`, or `None`
/// when a call clobbering it comes first or nothing does within [`TRACE`].
fn setter_of(ix: &Index<'_>, steps: &[Step], at: usize, reg: Reg) -> Option<usize> {
   let bit = 1 << reg;
   let clobbered = ix.isa.caller_saved() & bit != 0;
   (at.saturating_sub(TRACE)..at).rev().find_map(|before| {
      let step = &steps[before];
      if flow::calls(step) && clobbered {
         return Some(None);
      }
      (step.writes & bit != 0).then_some(Some(before))
   })?
}

/// The frame slot whose address `reg` holds at `at`: `lea reg,[rbp+slot]`,
/// directly or through one `mov`.
fn frame_arg(ix: &Index<'_>, steps: &[Step], at: usize, reg: Reg) -> Option<isize> {
   let set = setter_of(ix, steps, at, reg)?;
   match steps[set].op {
      Op::Offset {
         base: RBP, offset, ..
      } => Some(offset),
      Op::Move { src, .. } => {
         match steps[setter_of(ix, steps, set, src)?].op {
            Op::Offset {
               base: RBP, offset, ..
            } => Some(offset),
            _ => None,
         }
      },
      _ => None,
   }
}

/// Whether `step` writes the 8-byte frame slot at `slot` or takes its
/// address.
fn touches_slot(step: &Step, slot: usize) -> bool {
   let Ok(slot) = isize::try_from(slot) else {
      return true;
   };
   match step.op {
      Op::Store {
         base: RBP,
         offset,
         size,
         ..
      } => offset < slot + 8 && slot < offset + isize::from(size),
      Op::StorePair {
         base: RBP,
         offset,
         size,
         ..
      } => offset < slot + 8 && slot < offset + 2 * isize::from(size),
      Op::Offset {
         base: RBP, offset, ..
      } => offset == slot,
      _ => false,
   }
}

/// The item slot `setter` stores the label in, when it is a `ListItem` label
/// setter: a short function naming `list_item.rs` in a panic location that
/// saves the item it gets, takes the address of one field of it, and returns
/// the `sret` it was handed.
fn label_slot(ix: &Index<'_>, setter: usize) -> Option<usize> {
   let func = ix.func(setter).ok()?;
   if func.size() > MAX_LABEL_SETTER {
      return None;
   }
   // macOS builds can load the location in an outlined stub.
   let named = func.flat_steps().iter().any(|step| {
      let (Op::Addr { target, .. } | Op::Global { target, .. }) = step.op else {
         return false;
      };
      ix.location_at(target)
         .is_some_and(|location| ix.str_of(location.file).ends_with(LIST_ITEM_SOURCE))
   });
   if !named {
      return None;
   }
   if ix.isa != (Isa::X86_64 { win64: true }) {
      return item_field(ix, &func);
   }
   win64_field(ix, &func).map(|setter| setter.field)
}

/// The field a Win64 `ListItem` setter stores in, and the function it drops
/// the field's old value with where it calls one.
struct SetterField {
   field: usize,
   drop:  Option<usize>,
}

/// A Win64 `ListItem` setter's field: a function that saves the item it
/// gets, takes the address of one field of it, drops what the field held,
/// and returns the `sret` it was handed.
fn win64_field(ix: &Index<'_>, func: &Func<'_>) -> Option<SetterField> {
   let steps = func.steps();
   if !returns_sret(ix, &steps) {
      return None;
   }
   let item = ix.isa.arg(1)?;
   let saves = steps
      .iter()
      .filter_map(|step| {
         match step.op {
            Op::Store {
               value: Value::Reg(reg),
               base,
               offset,
               size: 8,
            } if reg == item => Some((base, offset)),
            _ => None,
         }
      })
      .collect::<Vec<_>>();
   let (base, offset) = one("saved list item", &saves).ok()?;
   let mut fields = steps
      .windows(2)
      .enumerate()
      .filter_map(|(at, pair)| {
         match (pair[0].op, pair[1].op) {
            (
               Op::Load {
                  reg,
                  base: from,
                  offset: slot,
                  size: 8,
               },
               Op::Offset {
                  base: field_of,
                  offset: field,
                  ..
               },
            ) if from == base && slot == offset && field_of == reg => {
               Some((at + 1, usize::try_from(field).ok()?))
            },
            _ => None,
         }
      })
      .collect::<Vec<_>>();
   fields.dedup_by_key(|&mut (_, field)| field);
   let (at, field) = one("list item field", &fields).ok()?;
   let drop = steps[at + 1..].iter().find_map(|step| {
      match step.op {
         Op::Call(callee) => Some(callee),
         _ => None,
      }
   });
   Some(SetterField { field, drop })
}

/// The Win64 channel row's start slot, or why it is not found, which
/// [`channel_row`] leaves out of its result: the row works without it.
pub fn channel_row_start(ix: &Index<'_>) -> Found<StartSlot> {
   let row = channel_row(ix)?;
   let steps = ix.func(row.func)?.steps();
   let label_at = steps
      .iter()
      .position(|step| step.at == row.site)
      .ok_or("the label call is not in the row")?;
   start_slot_call(ix, &steps, label_at, row.setter, row.label)
}

/// The row's one call after the label's at `label_at` to a `ListItem` setter
/// that stores an element like the label's, by dropping its field's old value
/// with the function the label setter uses, into another field: the start
/// slot holding the channel's type icon. Its site and the field.
fn start_slot_call(
   ix: &Index<'_>,
   steps: &[Step],
   label_at: usize,
   label_setter: usize,
   label: usize,
) -> Found<StartSlot> {
   let func = ix.func(label_setter)?;
   let element_drop = win64_field(ix, &func)
      .and_then(|setter| setter.drop)
      .ok_or("the label setter's drop is not found")?;
   let calls = steps[label_at + 1..]
      .iter()
      .filter_map(|step| {
         let Op::Call(callee) = step.op else {
            return None;
         };
         let func = ix.func(callee).ok()?;
         if func.size() > MAX_LABEL_SETTER {
            return None;
         }
         let setter = win64_field(ix, &func)?;
         (setter.drop == Some(element_drop) && setter.field != label)
            .then_some((*step, setter.field))
      })
      .collect::<Vec<_>>();
   let (call, slot) = one("channel row start slot setter call", &calls)?;
   if !rows::hookable(ix, &call) {
      return Err(format!("the start slot call at {:#x} cannot be hooked", call.at));
   }
   Ok(StartSlot {
      site: call.at,
      slot,
   })
}

/// Whether the one `ret` in `steps` returns the `sret` the function got,
/// kept in a callee-saved register across its calls.
fn returns_sret(ix: &Index<'_>, steps: &[Step]) -> bool {
   let rets = steps
      .iter()
      .enumerate()
      .filter(|(_, step)| step.op == Op::Ret)
      .map(|(at, _)| at)
      .collect::<Vec<_>>();
   let Ok(ret) = one("label setter ret", &rets) else {
      return false;
   };
   let sret = ix.isa.sret();
   let Some(returned) = setter_of(ix, steps, ret, ix.isa.ret()) else {
      return false;
   };
   let Op::Move { src: kept, .. } = steps[returned].op else {
      return false;
   };
   setter_of(ix, steps, returned, kept).is_some_and(
      |saved| matches!(steps[saved].op, Op::Move { dst, src } if dst == kept && src == sret),
   )
}

/// The one field of the item a System V or arm64 label setter takes the
/// address of, to drop the old label in place. The item stays in a
/// callee-saved register, where Win64 spills it.
fn item_field(ix: &Index<'_>, func: &Func<'_>) -> Option<usize> {
   let steps = func.flat_steps();
   let held = holders(ix.isa, &steps, ix.isa.slot_arg(0)?);
   let mut fields = steps
      .iter()
      .zip(&held)
      .filter_map(|(step, mask)| {
         match step.op {
            Op::Offset { base, offset, .. } if mask & 1 << base != 0 && offset > 0 => {
               usize::try_from(offset).ok()
            },
            _ => None,
         }
      })
      .collect::<Vec<_>>();
   fields.sort_unstable();
   fields.dedup();
   one("list item label field", &fields).ok()
}

#[cfg(test)]
mod tests {
   use super::{
      ToolbarPtr,
      analyze_toolbar_ptrs,
      check_div_push_thunk_steps,
   };
   use crate::index::{
      Isa,
      Native,
      Op,
      Step,
      Value,
   };

   const fn step(at: usize, op: Op, writes: u32) -> Step {
      Step {
         at,
         len: 4,
         op,
         writes,
         writeback: None,
         mem_write: crate::index::MemWrite::None,
         narrow: false,
         native: Native::X86(iced_x86::Mnemonic::Nop),
      }
   }

   fn run_toolbar_dataflow_with_args(
      isa: Isa,
      steps: &[Step],
      toolbar: crate::index::Reg,
      children_off: isize,
      win64_stack_args: &dyn Fn(usize) -> Option<isize>,
   ) -> Option<Vec<super::ToolbarState>> {
      let mut by_addr = std::collections::HashMap::with_capacity(steps.len());
      for (idx, item) in steps.iter().enumerate() {
         by_addr.insert(item.at, idx);
      }
      let cfg = super::ToolbarCfg {
         isa,
         image: None,
         func_range: 0x1000..0x2000,
         steps,
         by_addr: &by_addr,
      };
      analyze_toolbar_ptrs(&cfg, toolbar, children_off, win64_stack_args)
   }

   fn run_toolbar_dataflow_img(
      isa: Isa,
      image: &phoenix_hook::image::Image<'_>,
      steps: &[Step],
      toolbar: crate::index::Reg,
      children_off: isize,
   ) -> Option<Vec<super::ToolbarState>> {
      let mut by_addr = std::collections::HashMap::with_capacity(steps.len());
      for (idx, item) in steps.iter().enumerate() {
         by_addr.insert(item.at, idx);
      }
      let cfg = super::ToolbarCfg {
         isa,
         image: Some(image),
         func_range: 0x1000..0x2000,
         steps,
         by_addr: &by_addr,
      };
      analyze_toolbar_ptrs(&cfg, toolbar, children_off, &|_| Some(0))
   }

   fn run_toolbar_dataflow(
      isa: Isa,
      steps: &[Step],
      toolbar: crate::index::Reg,
      children_off: isize,
   ) -> Option<Vec<super::ToolbarState>> {
      run_toolbar_dataflow_with_args(isa, steps, toolbar, children_off, &|_| Some(0))
   }

   #[test]
   fn toolbar_dataflow_clears_children_on_call_and_branch_join() {
      let isa = Isa::X86_64 { win64: true };
      let toolbar = isa.slot_arg(0).unwrap();
      let arg0 = isa.arg(0).unwrap();
      let ret = isa.ret();

      // Clobbering call after `mov eax, imm` still clears caller-saved arg0.
      let clobbered = [
         step(
            0x1000,
            Op::Offset {
               reg:    arg0,
               base:   toolbar,
               offset: 0x40,
            },
            1 << arg0,
         ),
         step(0x1004, Op::Imm { reg: ret, value: 1 }, 1 << ret),
         step(0x1008, Op::Call(0x2000), 0),
         step(0x100C, Op::Call(0x3000), 0),
      ];
      let states = run_toolbar_dataflow(isa, &clobbered, toolbar, 0x40).unwrap();
      assert_eq!(states[3].regs[usize::from(arg0)], ToolbarPtr::Unknown);

      // Branch bypassing `rcx = rdx + 0x40` joins with Unknown at the call.
      let bypassed = [
         step(0x1000, Op::Branch(0x1008), 0),
         step(
            0x1004,
            Op::Offset {
               reg:    arg0,
               base:   toolbar,
               offset: 0x40,
            },
            1 << arg0,
         ),
         step(0x1008, Op::Call(0x3000), 0),
      ];
      let states = run_toolbar_dataflow(isa, &bypassed, toolbar, 0x40).unwrap();
      assert_eq!(states[2].regs[usize::from(arg0)], ToolbarPtr::Unknown);

      // Branch targeting an unmapped address fails the analysis cleanly.
      let unmapped_branch = [
         step(0x1000, Op::Branch(0x1099), 0),
         step(0x1004, Op::Ret, 0),
      ];
      assert!(run_toolbar_dataflow(isa, &unmapped_branch, toolbar, 0x40).is_none());

      // Straight-line `rcx = rdx + 0x40; call push` proves Children.
      let direct = [
         step(
            0x1000,
            Op::Offset {
               reg:    arg0,
               base:   toolbar,
               offset: 0x40,
            },
            1 << arg0,
         ),
         step(0x1004, Op::Call(0x3000), 0),
      ];
      let states = run_toolbar_dataflow(isa, &direct, toolbar, 0x40).unwrap();
      assert_eq!(states[1].regs[usize::from(arg0)], ToolbarPtr::Children);
   }

   #[test]
   #[expect(clippy::too_many_lines, reason = "regression suite of toolbar spill, escape, and aliasing cases")]
   fn toolbar_dataflow_handles_spills_escapes_and_aliasing_stores() {
      let isa = Isa::X86_64 { win64: true };
      let toolbar = isa.slot_arg(0).unwrap();
      let arg0 = isa.arg(0).unwrap();

      // Unescaped frame spill survives a call and reloads Toolbar into arg0.
      let sp = isa.sp();
      let spilled = [
         step(
            0x1000,
            Op::Store {
               value:  crate::index::Value::Reg(toolbar),
               base:   sp,
               offset: 0x20,
               size:   8,
            },
            0,
         ),
         step(0x1004, Op::Call(0x2000), 0),
         step(
            0x1008,
            Op::Load {
               reg:    arg0,
               base:   sp,
               offset: 0x20,
               size:   8,
            },
            1 << arg0,
         ),
         step(0x100C, Op::Call(0x3000), 0),
      ];
      let states = run_toolbar_dataflow(isa, &spilled, toolbar, 0x40).unwrap();
      assert_eq!(states[3].regs[usize::from(arg0)], ToolbarPtr::Toolbar);

      // Escape into the middle of an 8-byte spill disqualifies tracking it.
      let mid_escaped = [
         step(
            0x1000,
            Op::Store {
               value:  crate::index::Value::Reg(toolbar),
               base:   sp,
               offset: 0x20,
               size:   8,
            },
            0,
         ),
         step(
            0x1004,
            Op::Offset {
               reg:    arg0,
               base:   sp,
               offset: 0x24,
            },
            1 << arg0,
         ),
         step(0x1008, Op::Call(0x2000), 0),
         step(
            0x100C,
            Op::Load {
               reg:    arg0,
               base:   sp,
               offset: 0x20,
               size:   8,
            },
            1 << arg0,
         ),
         step(0x1010, Op::Call(0x3000), 0),
      ];
      let states = run_toolbar_dataflow(isa, &mid_escaped, toolbar, 0x40).unwrap();
      assert_eq!(states[4].regs[usize::from(arg0)], ToolbarPtr::Unknown);

      // Store through a register that may alias the stack clears spills.
      let alias_reg = 6;
      let aliasing_store = [
         step(
            0x1000,
            Op::Store {
               value:  crate::index::Value::Reg(toolbar),
               base:   sp,
               offset: 0x20,
               size:   8,
            },
            0,
         ),
         step(
            0x1004,
            Op::Store {
               value:  crate::index::Value::Imm(0),
               base:   alias_reg,
               offset: 0,
               size:   8,
            },
            0,
         ),
         step(
            0x1008,
            Op::Load {
               reg:    arg0,
               base:   sp,
               offset: 0x20,
               size:   8,
            },
            1 << arg0,
         ),
         step(0x100C, Op::Call(0x3000), 0),
      ];
      let states = run_toolbar_dataflow(isa, &aliasing_store, toolbar, 0x40).unwrap();
      assert_eq!(states[3].regs[usize::from(arg0)], ToolbarPtr::Unknown);
   }

   #[test]
   fn toolbar_dataflow_invalidates_spills_exposed_by_moved_sp() {
      let isa = Isa::X86_64 { win64: false };
      let toolbar = isa.slot_arg(0).unwrap();
      let arg0 = isa.arg(0).unwrap();
      let sp = isa.sp();

      // Passing SP to a helper via Move exposes the spill at `[sp + 0]`.
      let sp_moved_to_call = [
         step(
            0x1000,
            Op::Store {
               value:  crate::index::Value::Reg(toolbar),
               base:   sp,
               offset: 0,
               size:   8,
            },
            0,
         ),
         step(0x1004, Op::Move { dst: arg0, src: sp }, 1 << arg0),
         step(0x1008, Op::Call(0x2000), 0),
         step(
            0x100C,
            Op::Load {
               reg:    arg0,
               base:   sp,
               offset: 0,
               size:   8,
            },
            1 << arg0,
         ),
         step(0x1010, Op::Call(0x3000), 0),
      ];
      let states = run_toolbar_dataflow(isa, &sp_moved_to_call, toolbar, 0x40).unwrap();
      assert_eq!(states[4].regs[usize::from(arg0)], ToolbarPtr::Unknown);
   }

   fn test_image(code: &[u8], addr: usize) -> phoenix_hook::image::Image<'_> {
      phoenix_hook::image::Image {
         path:            String::new(),
         format:          phoenix_hook::image::Format::Pe,
         build_id:        None,
         segments:        vec![phoenix_hook::image::Segment {
            addr,
            bytes: std::borrow::Cow::Borrowed(code),
            executable: true,
            writable: false,
         }],
         eh_frame_hdr:    None,
         arm_exidx:       None,
         pdata:           None,
         pointer_width:   8,
         function_starts: None,
         data_hits:       phoenix_hook::image::DataHits::default(),
      }
   }

   #[test]
   fn toolbar_dataflow_invalidates_win64_home_space_and_atomics() {
      let isa = Isa::X86_64 { win64: true };
      let toolbar = isa.slot_arg(0).unwrap();
      let arg0 = isa.arg(0).unwrap();
      let sp = isa.sp();

      // Win64 home space `[rsp + 0x18]` can be overwritten by a callee, while
      // `[rsp + 0x20]` is outside the 32-byte home area and survives.
      let home_spill = [
         step(
            0x1000,
            Op::Store {
               value:  crate::index::Value::Reg(toolbar),
               base:   sp,
               offset: 0x18,
               size:   8,
            },
            0,
         ),
         step(0x1004, Op::Call(0x2000), 0),
         step(
            0x1008,
            Op::Load {
               reg:    arg0,
               base:   sp,
               offset: 0x18,
               size:   8,
            },
            1 << arg0,
         ),
         step(0x100C, Op::Call(0x3000), 0),
      ];
      let states = run_toolbar_dataflow(isa, &home_spill, toolbar, 0x40).unwrap();
      assert_eq!(states[3].regs[usize::from(arg0)], ToolbarPtr::Unknown);

      // `lock inc qword ptr [rsp + 0x20]` invalidates `[rsp + 0x20]` while
      // leaving a disjoint spill at `[rsp + 0x28]` intact.
      let code: &[u8] = &[
         0x48, 0x89, 0x54, 0x24, 0x20, // mov [rsp + 0x20], rdx
         0x48, 0x89, 0x54, 0x24, 0x28, // mov [rsp + 0x28], rdx
         0xF0, 0x48, 0xFF, 0x44, 0x24, 0x20, // lock inc qword ptr [rsp + 0x20]
         0x48, 0x8B, 0x4C, 0x24, 0x20, // mov rcx, [rsp + 0x20]
         0x48, 0x8B, 0x44, 0x24, 0x28, // mov rax, [rsp + 0x28]
      ];
      let image = test_image(code, 0x1000);
      let decoded = crate::index::op::decode(&image, isa, 0x1000, 0x1000 + code.len());
      let states = run_toolbar_dataflow_img(isa, &image, &decoded, toolbar, 0x40).unwrap();
      assert_eq!(states[4].regs[usize::from(arg0)], ToolbarPtr::Unknown);
      let mut extended = decoded;
      extended.push(step(0x1000 + code.len(), Op::Ret, 0));
      let states = run_toolbar_dataflow_img(isa, &image, &extended, toolbar, 0x40).unwrap();
      assert_eq!(states[5].regs[0], ToolbarPtr::Toolbar);
   }

   #[test]
   fn toolbar_dataflow_rejects_narrow_offsets_realigned_sp_and_arm64_simd_stores() {
      let win64 = Isa::X86_64 { win64: true };
      let toolbar = win64.slot_arg(0).unwrap();
      let arg0 = win64.arg(0).unwrap();
      let arg1 = win64.arg(1).unwrap();

      // 32-bit `lea ecx, [rdx + 0x40]` truncates pointers above 4 GiB and must
      // be rejected by both dataflow and thunk proofs.
      let narrow_x86: &[u8] = &[
         0x8D, 0x4A, 0x40, // lea ecx, [rdx + 0x40]
         0xC3, // ret
      ];
      let image = test_image(narrow_x86, 0x1000);
      let decoded = crate::index::op::decode(&image, win64, 0x1000, 0x1000 + narrow_x86.len());
      assert!(decoded[0].narrow);
      let states = run_toolbar_dataflow(win64, &decoded, toolbar, 0x40).unwrap();
      assert_eq!(states[1].regs[usize::from(arg0)], ToolbarPtr::Unknown);

      let mut narrow_thunk = decoded[..1].to_vec();
      narrow_thunk[0].op = Op::Offset {
         reg:    arg0,
         base:   arg0,
         offset: 0x40,
      };
      narrow_thunk.push(step(0x1003, Op::Jump(0x5000), 0));
      assert!(!check_div_push_thunk_steps(
         &narrow_thunk,
         arg0,
         arg1,
         0x40,
         0x5000
      ));

      // `and rsp, -32` drops exact SP provenance so a later `[rsp + 0x20]` load
      // cannot recover the pre-realignment spill.
      let realign_x86: &[u8] = &[
         0x48, 0x89, 0x54, 0x24, 0x20, // mov [rsp + 0x20], rdx
         0x48, 0x83, 0xE4, 0xE0, // and rsp, -32
         0x48, 0x8B, 0x4C, 0x24, 0x20, // mov rcx, [rsp + 0x20]
         0xC3, // ret
      ];
      let image = test_image(realign_x86, 0x1000);
      let decoded = crate::index::op::decode(&image, win64, 0x1000, 0x1000 + realign_x86.len());
      assert_ne!(decoded[1].writes & (1 << win64.sp()), 0);
      let states = run_toolbar_dataflow(win64, &decoded, toolbar, 0x40).unwrap();
      assert_eq!(states[3].regs[usize::from(arg0)], ToolbarPtr::Unknown);

      // ARM64 SIMD `stp q0, q1, [sp, #0x20]` invalidates `[sp + 0x20]` while
      // leaving a disjoint spill at `[sp + 0x40]` intact.
      let arm64 = Isa::Aarch64;
      let a_toolbar = arm64.slot_arg(0).unwrap();
      let words: [u32; 6] = [
         0xF900_13E0, // str x0, [sp, #0x20]
         0xF900_23E0, // str x0, [sp, #0x40]
         0xAD01_07E0, // stp q0, q1, [sp, #0x20]
         0xF940_13E1, // ldr x1, [sp, #0x20]
         0xF940_23E2, // ldr x2, [sp, #0x40]
         0xD65F_03C0, // ret
      ];
      let bytes: Vec<u8> = words.into_iter().flat_map(u32::to_le_bytes).collect();
      let image = test_image(&bytes, 0x1000);
      let decoded = crate::index::op::decode(&image, arm64, 0x1000, 0x1000 + bytes.len());
      assert_eq!(
         decoded[2].mem_write,
         crate::index::MemWrite::Base {
            base:   31,
            offset: 0x20,
            size:   32,
         }
      );
      let states = run_toolbar_dataflow_img(arm64, &image, &decoded, a_toolbar, 0x40).unwrap();
      assert_eq!(states[5].regs[1], ToolbarPtr::Unknown);
      assert_eq!(states[5].regs[2], ToolbarPtr::Toolbar);
      // `pop rsp` overwrites SP with the popped word (not SP + 8), dropping
      // exact SP provenance so `[rsp + 0x18]` cannot match old `[rsp + 0x20]`.
      let pop_rsp_x86: &[u8] = &[
         0x48, 0x89, 0x54, 0x24, 0x20, // mov [rsp + 0x20], rdx
         0x5C, // pop rsp
         0x48, 0x8B, 0x4C, 0x24, 0x18, // mov rcx, [rsp + 0x18]
         0xC3, // ret
      ];
      let image = test_image(pop_rsp_x86, 0x1000);
      let decoded = crate::index::op::decode(&image, win64, 0x1000, 0x1000 + pop_rsp_x86.len());
      assert_eq!(decoded[1].writeback, None);
      assert_ne!(decoded[1].writes & (1 << win64.sp()), 0);
      let states = run_toolbar_dataflow(win64, &decoded, toolbar, 0x40).unwrap();
      assert_eq!(states[3].regs[usize::from(arg0)], ToolbarPtr::Unknown);

      // Post-indexed ARM64 SIMD structure load `ld1 {v0.16b}, [x9], #16`
      // records writeback `(9, 16)`: without writeback `[x9, #0x20]` recovers
      // the `[sp, #0x20]` spill, whereas with writeback it reads `[sp, #0x30]`.
      let without_ld1_words: [u32; 4] = [
         0xF900_13E0, // str x0, [sp, #0x20]
         0x9100_03E9, // mov x9, sp
         0xF940_1121, // ldr x1, [x9, #0x20]
         0xD65F_03C0, // ret
      ];
      let without_ld1_bytes: Vec<u8> =
         without_ld1_words.into_iter().flat_map(u32::to_le_bytes).collect();
      let image = test_image(&without_ld1_bytes, 0x1000);
      let decoded =
         crate::index::op::decode_unrebased(&image, arm64, 0x1000, 0x1000 + without_ld1_bytes.len());
      let states = run_toolbar_dataflow(arm64, &decoded, a_toolbar, 0x40).unwrap();
      assert_eq!(states[3].regs[1], ToolbarPtr::Toolbar);

      let ld1_words: [u32; 5] = [
         0xF900_13E0, // str x0, [sp, #0x20]
         0x9100_03E9, // mov x9, sp
         0x4CDF_7120, // ld1 {v0.16b}, [x9], #16
         0xF940_1121, // ldr x1, [x9, #0x20]
         0xD65F_03C0, // ret
      ];
      let ld1_bytes: Vec<u8> = ld1_words.into_iter().flat_map(u32::to_le_bytes).collect();
      let image = test_image(&ld1_bytes, 0x1000);
      let decoded = crate::index::op::decode_unrebased(&image, arm64, 0x1000, 0x1000 + ld1_bytes.len());
      assert_eq!(decoded[2].writeback, Some((9, 16)));
      let states = run_toolbar_dataflow(arm64, &decoded, a_toolbar, 0x40).unwrap();
      assert_eq!(states[4].regs[1], ToolbarPtr::Unknown);
   }

   #[test]
   fn toolbar_dataflow_handles_x86_width_rip_rbp_cfg_and_arm64_adrp_umov_xzr() {
      let win64 = Isa::X86_64 { win64: true };
      let arg0 = win64.arg(0).unwrap();
      let toolbar = win64.arg(1).unwrap();
      let arm64 = Isa::Aarch64;
      let a_toolbar = arm64.arg(0).unwrap();

      // 16-bit x86 `push ax` moves SP by 2 bytes (not 8), so `[rsp + 0x28]`
      // reads entry `[rsp + 0x26]`, not the `[rsp + 0x20]` spill.
      let push_ax_x86: &[u8] = &[
         0x48, 0x89, 0x54, 0x24, 0x20, // mov [rsp + 0x20], rdx
         0x66, 0x50, // push ax
         0x48, 0x8B, 0x4C, 0x24, 0x28, // mov rcx, [rsp + 0x28]
         0xC3, // ret
      ];
      let image = test_image(push_ax_x86, 0x1000);
      let decoded =
         crate::index::op::decode_unrebased(&image, win64, 0x1000, 0x1000 + push_ax_x86.len());
      assert_eq!(decoded[1].writeback, Some((win64.sp(), -2)));
      assert_eq!(
         decoded[1].mem_write,
         crate::index::MemWrite::Base {
            base:   win64.sp(),
            offset: -2,
            size:   2,
         }
      );
      let states = run_toolbar_dataflow(win64, &decoded, toolbar, 0x40).unwrap();
      assert_eq!(states[3].regs[usize::from(arg0)], ToolbarPtr::Unknown);

      // RIP-relative global write `inc qword ptr [rip + 0x100]` is disjoint
      // from stack spills (`MemWrite::None`).
      let rip_inc_x86: &[u8] = &[
         0x48, 0x89, 0x54, 0x24, 0x20, // mov [rsp + 0x20], rdx
         0x48, 0xFF, 0x05, 0x00, 0x01, 0x00, 0x00, // inc qword ptr [rip + 0x100]
         0x48, 0x8B, 0x4C, 0x24, 0x20, // mov rcx, [rsp + 0x20]
         0xC3, // ret
      ];
      let image = test_image(rip_inc_x86, 0x1000);
      let decoded =
         crate::index::op::decode_unrebased(&image, win64, 0x1000, 0x1000 + rip_inc_x86.len());
      assert_eq!(decoded[1].mem_write, crate::index::MemWrite::None);
      let states = run_toolbar_dataflow_img(win64, &image, &decoded, toolbar, 0x40).unwrap();
      assert_eq!(states[3].regs[usize::from(arg0)], ToolbarPtr::Toolbar);

      // Unrebased x86 RBP-frame CFG: skipping `sub rsp, 0x20` must NOT cause
      // `[rbp - 0x30]` to alias `[rbp - 0x10]`, while `[rbp - 0x10]` recovers.
      let rbp_branch_x86: &[u8] = &[
         0x55, // push rbp
         0x48, 0x89, 0xE5, // mov rbp, rsp
         0x48, 0x89, 0x55, 0xF0, // mov [rbp - 0x10], rdx
         0x74, 0x04, // je +4 (skip sub rsp, 0x20)
         0x48, 0x83, 0xEC, 0x20, // sub rsp, 0x20
         0x48, 0x8B, 0x4D, 0xD0, // mov rcx, [rbp - 0x30]
         0x48, 0x8B, 0x45, 0xF0, // mov rax, [rbp - 0x10]
         0xC3, // ret
      ];
      let image = test_image(rbp_branch_x86, 0x1000);
      let decoded =
         crate::index::op::decode_unrebased(&image, win64, 0x1000, 0x1000 + rbp_branch_x86.len());
      let states = run_toolbar_dataflow_img(win64, &image, &decoded, toolbar, 0x40).unwrap();
      assert_eq!(states[7].regs[usize::from(arg0)], ToolbarPtr::Unknown);
      assert_eq!(states[7].regs[usize::from(win64.ret())], ToolbarPtr::Toolbar);

      // ARM64 `umov x0, v0.d[0]` clears GPR provenance for `x0`, while stale
      // `adrp x9` followed by `mov x9, sp; str x1, [x9, #0x20]` invalidates
      // the `[sp, #0x20]` spill, and `ldr`/`ldp` into `xzr` preserve `sp`.
      let arm64_edge_words: [u32; 9] = [
         0xF900_13E0, // str x0, [sp, #0x20]
         0xF900_17E0, // str x0, [sp, #0x28]
         0x9000_0009, // adrp x9, #0x1000
         0x9100_03E9, // mov x9, sp (must clear pages[9])
         0xF900_1121, // str x1, [x9, #0x20] (must invalidate [sp, #0x20])
         0xF940_13FF, // ldr xzr, [sp, #0x20] (must NOT overwrite sp frame)
         0xA942_07FF, // ldp xzr, x1, [sp, #0x20] (x1 reads [sp, #0x28], xzr ignored)
         0x4E08_3C00, // umov x0, v0.d[0] (must clear x0 Toolbar provenance)
         0xD65F_03C0, // ret
      ];
      let arm64_edge_bytes: Vec<u8> =
         arm64_edge_words.into_iter().flat_map(u32::to_le_bytes).collect();
      let image = test_image(&arm64_edge_bytes, 0x1000);
      let decoded =
         crate::index::op::decode_unrebased(&image, arm64, 0x1000, 0x1000 + arm64_edge_bytes.len());
      assert_eq!(
         decoded[4].mem_write,
         crate::index::MemWrite::Base {
            base:   9,
            offset: 0x20,
            size:   8,
         }
      );
      assert_ne!(decoded[7].writes & (1 << 0), 0);
      let states = run_toolbar_dataflow_img(arm64, &image, &decoded, a_toolbar, 0x40).unwrap();
      assert_eq!(states[8].regs[0], ToolbarPtr::Unknown);
      assert_eq!(states[8].regs[1], ToolbarPtr::Toolbar);
      assert_eq!(states[8].frame[31], super::FramePtr::Stack(0));
   }

   #[test]
   fn toolbar_dataflow_handles_pop_mem_partial_imm_and_32bit_base() {
      let win64 = Isa::X86_64 { win64: true };
      let arg0 = win64.arg(0).unwrap();
      let toolbar = win64.arg(1).unwrap();

      // `pop qword ptr [rsp+0x18]` writes `[old_rsp + 0x20]`, invalidating the
      // toolbar spill at `[rsp + 0x20]` without double-adding the 8-byte pop.
      let pop_mem_x86: &[u8] = &[
         0x48, 0x89, 0x54, 0x24, 0x20, // mov [rsp + 0x20], rdx
         0x8F, 0x44, 0x24, 0x18, // pop qword ptr [rsp + 0x18]
         0x48, 0x8B, 0x4C, 0x24, 0x18, // mov rcx, [rsp + 0x18] (old rsp + 0x20)
         0xC3, // ret
      ];
      let image = test_image(pop_mem_x86, 0x1000);
      let decoded =
         crate::index::op::decode_unrebased(&image, win64, 0x1000, 0x1000 + pop_mem_x86.len());
      assert_eq!(
         decoded[1].mem_write,
         crate::index::MemWrite::Base {
            base:   win64.sp(),
            offset: 0x20,
            size:   8,
         }
      );
      let states = run_toolbar_dataflow(win64, &decoded, toolbar, 0x40).unwrap();
      assert_eq!(states[3].regs[usize::from(arg0)], ToolbarPtr::Unknown);

      // 8-bit `mov r8b, 0` after `mov r8, rsp` leaves `r8` as `MayAliasStack`
      // (not `Disjoint`), so an immediate store through `[r8 + 0x20]`
      // invalidates `[rsp + 0x20]` (depending on `r8`, not on a source reg).
      let partial_imm_x86: &[u8] = &[
         0x48, 0x89, 0x54, 0x24, 0x20, // mov [rsp + 0x20], rdx
         0x49, 0x89, 0xE0, // mov r8, rsp
         0x41, 0xB0, 0x00, // mov r8b, 0
         0x49, 0xC7, 0x40, 0x20, 0x00, 0x00, 0x00, 0x00, // mov qword ptr [r8 + 0x20], 0
         0x48, 0x8B, 0x4C, 0x24, 0x20, // mov rcx, [rsp + 0x20]
         0xC3, // ret
      ];
      let image = test_image(partial_imm_x86, 0x1000);
      let decoded = crate::index::op::decode_unrebased(
         &image,
         win64,
         0x1000,
         0x1000 + partial_imm_x86.len(),
      );
      assert!(decoded[2].narrow);
      let states = run_toolbar_dataflow_img(win64, &image, &decoded, toolbar, 0x40).unwrap();
      assert_eq!(states[5].regs[usize::from(arg0)], ToolbarPtr::Unknown);

      // Local `lea rax, [rsp + 0x40]; mov rcx, [rax]` reloads toolbar
      // provenance without prematurely escaping `[rsp + 0x40]`, while copying
      // `rax` into an untracked XMM register (`movq xmm0, rax`) escapes it.
      let local_lea_reload: &[u8] = &[
         0x48, 0x89, 0x54, 0x24, 0x40, // mov [rsp + 0x40], rdx
         0x48, 0x8D, 0x44, 0x24, 0x40, // lea rax, [rsp + 0x40]
         0x48, 0x8B, 0x08, // mov rcx, [rax]
         0xC3, // ret
      ];
      let image = test_image(local_lea_reload, 0x1000);
      let decoded = crate::index::op::decode_unrebased(
         &image,
         win64,
         0x1000,
         0x1000 + local_lea_reload.len(),
      );
      let states = run_toolbar_dataflow_img(win64, &image, &decoded, toolbar, 0x40).unwrap();
      assert_eq!(states[3].regs[usize::from(arg0)], ToolbarPtr::Toolbar);

      let xmm_escape: &[u8] = &[
         0x48, 0x89, 0x54, 0x24, 0x40, // mov [rsp + 0x40], rdx
         0x48, 0x8D, 0x44, 0x24, 0x40, // lea rax, [rsp + 0x40]
         0x66, 0x48, 0x0F, 0x6E, 0xC0, // movq xmm0, rax
         0xE8, 0x00, 0x00, 0x00, 0x00, // call callee
         0x48, 0x8B, 0x4C, 0x24, 0x40, // mov rcx, [rsp + 0x40]
         0xC3, // ret
      ];
      let image = test_image(xmm_escape, 0x1000);
      let decoded = crate::index::op::decode_unrebased(
         &image,
         win64,
         0x1000,
         0x1000 + xmm_escape.len(),
      );
      let states = run_toolbar_dataflow_img(win64, &image, &decoded, toolbar, 0x40).unwrap();
      assert_eq!(states[5].regs[usize::from(arg0)], ToolbarPtr::Unknown);

      // 32-bit address-size override `mov [esp + 0x20], rdx` is NOT lowered as
      // a full-width `[rsp + 0x20]` spill.
      let esp_store_x86: &[u8] = &[
         0x67, 0x48, 0x89, 0x54, 0x24, 0x20, // mov [esp + 0x20], rdx
         0x48, 0x8B, 0x4C, 0x24, 0x20, // mov rcx, [rsp + 0x20]
         0xC3, // ret
      ];
      let image = test_image(esp_store_x86, 0x1000);
      let decoded = crate::index::op::decode_unrebased(
         &image,
         win64,
         0x1000,
         0x1000 + esp_store_x86.len(),
      );
      assert_eq!(decoded[0].op, Op::Other);
      let states = run_toolbar_dataflow(win64, &decoded, toolbar, 0x40).unwrap();
      assert_eq!(states[2].regs[usize::from(arg0)], ToolbarPtr::Unknown);
   }

   #[test]
   fn toolbar_dataflow_invalidates_win64_stack_args() {
      let win64 = Isa::X86_64 { win64: true };
      let arg0 = win64.arg(0).unwrap();
      let toolbar = win64.arg(1).unwrap();

      // A five-argument Win64 call (8 stack-arg bytes at `[rsp + 0x20]`)
      // invalidates `[rsp + 0x20]` while preserving `[rsp + 0x28]`.
      let five_arg_call = [
         step(
            0x1000,
            Op::Store {
               value:  crate::index::Value::Reg(toolbar),
               base:   win64.sp(),
               offset: 0x20,
               size:   8,
            },
            0,
         ),
         step(
            0x1004,
            Op::Store {
               value:  crate::index::Value::Reg(toolbar),
               base:   win64.sp(),
               offset: 0x28,
               size:   8,
            },
            0,
         ),
         step(0x1008, Op::Call(0x5000), 0),
         step(
            0x100C,
            Op::Load {
               reg:    arg0,
               base:   win64.sp(),
               offset: 0x20,
               size:   8,
            },
            1 << arg0,
         ),
         step(
            0x1010,
            Op::Load {
               reg:    win64.ret(),
               base:   win64.sp(),
               offset: 0x28,
               size:   8,
            },
            1 << win64.ret(),
         ),
         step(0x1014, Op::Ret, 0),
      ];
      let states =
         run_toolbar_dataflow_with_args(win64, &five_arg_call, toolbar, 0x40, &|_| Some(8))
            .unwrap();
      assert_eq!(states[5].regs[usize::from(arg0)], ToolbarPtr::Unknown);
      assert_eq!(states[5].regs[usize::from(win64.ret())], ToolbarPtr::Toolbar);
   }

   #[test]
   fn div_push_thunk_rejects_bypassing_branch_and_accepts_straight_line() {
      let isa = Isa::X86_64 { win64: true };
      let arg0 = isa.arg(0).unwrap();
      let arg1 = isa.arg(1).unwrap();

      let valid = [
         step(
            0x1000,
            Op::Offset {
               reg:    arg0,
               base:   arg0,
               offset: 0x40,
            },
            1 << arg0,
         ),
         step(0x1004, Op::Jump(0x5000), 0),
      ];
      assert!(check_div_push_thunk_steps(&valid, arg0, arg1, 0x40, 0x5000));

      let mut writeback_arg0 = [
         step(
            0x1000,
            Op::Offset {
               reg:    arg0,
               base:   arg0,
               offset: 0x40,
            },
            1 << arg0,
         ),
         step(0x1004, Op::Other, 0),
         step(0x1008, Op::Call(0x5000), 0),
         step(0x100C, Op::Ret, 0),
      ];
      writeback_arg0[1].writeback = Some((arg0, 8));
      assert!(!check_div_push_thunk_steps(
         &writeback_arg0,
         arg0,
         arg1,
         0x40,
         0x5000
      ));

      let branched = [
         step(0x1000, Op::Branch(0x1008), 0),
         step(
            0x1004,
            Op::Offset {
               reg:    arg0,
               base:   arg0,
               offset: 0x40,
            },
            1 << arg0,
         ),
         step(0x1008, Op::Jump(0x5000), 0),
      ];
      assert!(!check_div_push_thunk_steps(
         &branched, arg0, arg1, 0x40, 0x5000
      ));
   }

   #[test]
   fn toolbar_dataflow_does_not_treat_arm64_xzr_store_as_stack_escape() {
      let arm64 = Isa::Aarch64;
      let sp = arm64.sp();
      let toolbar = arm64.arg(0).unwrap();
      let steps = [
         step(
            0x1000,
            Op::Store {
               value:  super::Value::Reg(toolbar),
               base:   sp,
               offset: 0,
               size:   8,
            },
            0,
         ),
         // `str xzr, [sp, #8]` must clear `[sp+8]` as zero without marking SP escaped.
         step(
            0x1004,
            Op::Store {
               value:  super::Value::Reg(31),
               base:   sp,
               offset: 8,
               size:   8,
            },
            0,
         ),
         step(
            0x1008,
            Op::StorePair {
               values: [31, 31],
               base:   sp,
               offset: 16,
               size:   8,
            },
            0,
         ),
         step(
            0x100C,
            Op::Load {
               reg:    toolbar,
               base:   sp,
               offset: 0,
               size:   8,
            },
            1 << toolbar,
         ),
         step(0x1010, Op::Ret, 0),
      ];
      let states = run_toolbar_dataflow(arm64, &steps, toolbar, 0x40).unwrap();
      assert_eq!(states[4].regs[usize::from(toolbar)], ToolbarPtr::Toolbar);
   }

   #[test]
   #[expect(clippy::too_many_lines, reason = "regression suite of escape, ARM64 global/stack-arg, and x86 probe cases")]
   fn toolbar_dataflow_persists_unresolved_escape_checks_arm64_global_and_stack_args_and_x86_probe() {
      let win64 = Isa::X86_64 { win64: true };
      let arg0 = win64.arg(0).unwrap();
      let toolbar = win64.arg(1).unwrap();
      let arm64 = Isa::Aarch64;
      let a_toolbar = arm64.arg(0).unwrap();

      // 1. Joined `MayAliasStack` escaped to a call persists across a later spill at `[sp+0x30]`.
      let persisted_escape: &[u8] = &[
         0x48, 0x83, 0xEC, 0x58, // 0x00: sub rsp, 0x58
         0x45, 0x85, 0xC0, // 0x04: test r8d, r8d
         0x74, 0x07, // 0x07: je +7 -> 0x10
         0x48, 0x8D, 0x4C, 0x24, 0x30, // 0x09: lea rcx, [rsp+0x30]
         0xEB, 0x05, // 0x0E: jmp +5 -> 0x15
         0x48, 0x8D, 0x4C, 0x24, 0x38, // 0x10: lea rcx, [rsp+0x38]
         0xE8, 0x00, 0x00, 0x00, 0x00, // 0x15: call helper1 (rcx = MayAliasStack -> all_stack_escaped!)
         0x48, 0x89, 0x54, 0x24, 0x30, // 0x1A: mov [rsp+0x30], rdx (must NOT certify)
         0xE8, 0x00, 0x00, 0x00, 0x00, // 0x1F: call helper2
         0x48, 0x8B, 0x4C, 0x24, 0x30, // 0x24: mov rcx, [rsp+0x30]
         0xC3, // 0x29: ret
      ];
      let image = test_image(persisted_escape, 0x1000);
      let decoded =
         crate::index::op::decode_unrebased(&image, win64, 0x1000, 0x1000 + persisted_escape.len());
      let states = run_toolbar_dataflow_img(win64, &image, &decoded, toolbar, 0x40).unwrap();
      assert_eq!(states.last().unwrap().regs[usize::from(arg0)], ToolbarPtr::Unknown);

      // 2. ARM64 ADRP-relative global store of a stack pointer escapes `[sp+0x20]`,
      // while storing a disjoint register (`x1`) preserves `[sp+0x20]`.
      let arm64_global_escape: [u32; 7] = [
         0xF900_13E0, // str x0, [sp, #0x20]
         0x9100_83EA, // add x10, sp, #0x20
         0x9000_0009, // adrp x9, #0x1000
         0xF900_092A, // str x10, [x9, #0x10] (Op::Global { store: true } of stack ptr!)
         0x9400_0010, // bl helper
         0xF940_13E1, // ldr x1, [sp, #0x20]
         0xD65F_03C0, // ret
      ];
      let g_bytes: Vec<u8> =
         arm64_global_escape.into_iter().flat_map(u32::to_le_bytes).collect();
      let g_img = test_image(&g_bytes, 0x1000);
      let g_dec = crate::index::op::decode_unrebased(&g_img, arm64, 0x1000, 0x1000 + g_bytes.len());
      assert!(matches!(g_dec[3].op, Op::Global { store: true, .. }));
      let g_states = run_toolbar_dataflow_img(arm64, &g_img, &g_dec, a_toolbar, 0x40).unwrap();
      assert_eq!(g_states[6].regs[1], ToolbarPtr::Unknown);

      let mut arm64_global_disjoint = arm64_global_escape;
      arm64_global_disjoint[3] = 0xF900_0921; // str x1, [x9, #0x10] (x1 is Disjoint)
      let disj_bytes: Vec<u8> =
         arm64_global_disjoint.into_iter().flat_map(u32::to_le_bytes).collect();
      let disj_img = test_image(&disj_bytes, 0x1000);
      let disj_dec =
         crate::index::op::decode_unrebased(&disj_img, arm64, 0x1000, 0x1000 + disj_bytes.len());
      let disj_states =
         run_toolbar_dataflow_img(arm64, &disj_img, &disj_dec, a_toolbar, 0x40).unwrap();
      assert_eq!(disj_states[6].regs[1], ToolbarPtr::Toolbar);

      // 3. ARM64 outgoing stack-arg cutoff invalidates `[sp]` when callee uses 8 stack-arg bytes,
      // preserves `[sp + 8]`, and clears both when stack-arg bound is unknown (`None`).
      let arm64_stack_args = [
         step(0x1000, Op::Store { value: Value::Reg(a_toolbar), base: arm64.sp(), offset: 0, size: 8 }, 0),
         step(0x1004, Op::Store { value: Value::Reg(a_toolbar), base: arm64.sp(), offset: 8, size: 8 }, 0),
         step(0x1008, Op::Call(0x5000), 0),
         step(0x100C, Op::Load { reg: 1, base: arm64.sp(), offset: 0, size: 8 }, 1 << 1),
         step(0x1010, Op::Load { reg: 2, base: arm64.sp(), offset: 8, size: 8 }, 1 << 2),
         step(0x1014, Op::Ret, 0),
      ];
      let st_8 = run_toolbar_dataflow_with_args(arm64, &arm64_stack_args, a_toolbar, 0x40, &|_| Some(8)).unwrap();
      assert_eq!(st_8[5].regs[1], ToolbarPtr::Unknown);
      assert_eq!(st_8[5].regs[2], ToolbarPtr::Toolbar);
      let st_none = run_toolbar_dataflow_with_args(arm64, &arm64_stack_args, a_toolbar, 0x40, &|_| None).unwrap();
      assert_eq!(st_none[5].regs[1], ToolbarPtr::Unknown);
      assert_eq!(st_none[5].regs[2], ToolbarPtr::Unknown);

      // 4. x86 `mov eax, 0x20; call ordinary; sub rsp, rax` must NOT emit `-0x20` SP writeback.
      let fake_probe_x86: &[u8] = &[
         0x48, 0x89, 0x54, 0x24, 0x40, // mov [rsp+0x40], rdx
         0xB8, 0x20, 0x00, 0x00, 0x00, // mov eax, 0x20
         0xE8, 0x0B, 0x00, 0x00, 0x00, // call 0x101A (ordinary function: `mov eax, 0x40; ret`)
         0x48, 0x29, 0xC4, // sub rsp, rax
         0x48, 0x8B, 0x4C, 0x24, 0x60, // mov rcx, [rsp+0x60]
         0xC3, // ret
         0x90, 0x90,
         0xB8, 0x40, 0x00, 0x00, 0x00, // 0x101A: mov eax, 0x40
         0xC3, // ret
      ];
      let fp_img = test_image(fake_probe_x86, 0x1000);
      let fp_dec = crate::index::op::decode_unrebased(&fp_img, win64, 0x1000, 0x1018);
      assert_eq!(fp_dec[3].writeback, None);
      let fp_states = run_toolbar_dataflow_img(win64, &fp_img, &fp_dec, toolbar, 0x40).unwrap();
      assert_eq!(fp_states[5].regs[usize::from(arg0)], ToolbarPtr::Unknown);

      // 5. ARM64 `CASP` writes both `(Rs, Rs + 1)`, `CAS` writes only `Rs`;
      // `MOVK Wd` and 32-bit `ADD Wd` clear upper 32 bits; pre/post-indexed spills preserve typed ops.
      let arm64_op_words: [u32; 9] = [
         0x4820_7C82, // casp x0, x1, x2, x3, [x4]
         0xC8A0_7C82, // cas x0, x2, [x4]
         0xD2C0_002F, // movz x15, #1, lsl #32
         0x7280_002F, // movk w15, #1 -> x15 == 1 (upper 32 bits cleared!)
         0xCB2F_73FF, // sub sp, sp, x15, uxtx #4 -> writeback (31, -16)
         0xF81F_0FE0, // str x0, [sp, #-16]! -> typed Op::Store + writeback (31, -16)
         0xF841_07E1, // ldr x1, [sp], #16   -> typed Op::Load + writeback (31, 16)
         0x9000_0000, // adrp x0, #0 (page 0x1_0000_1000)
         0x1100_4000, // add w0, w0, #0x10 -> Op::Addr narrowed to 32 bits (0x1010)
      ];
      let op_bytes: Vec<u8> = arm64_op_words.into_iter().flat_map(u32::to_le_bytes).collect();
      let hi_base = 0x1_0000_1000usize;
      let op_img = test_image(&op_bytes, hi_base);
      let op_dec =
         crate::index::op::decode_unrebased(&op_img, arm64, hi_base, hi_base + op_bytes.len());
      assert_eq!(op_dec[0].writes, (1 << 0) | (1 << 1));
      assert_eq!(op_dec[1].writes, 1 << 0);
      assert_eq!(op_dec[4].writeback, Some((31, -16)));
      assert_eq!(
         op_dec[5].op,
         Op::Store {
            value:  Value::Reg(0),
            base:   31,
            offset: -16,
            size:   8,
         }
      );
      assert_eq!(op_dec[5].writeback, Some((31, -16)));
      assert_eq!(
         op_dec[6].op,
         Op::Load {
            reg:    1,
            base:   31,
            offset: 0,
            size:   8,
         }
      );
      assert_eq!(op_dec[6].writeback, Some((31, 16)));
      assert_eq!(
         op_dec[8].op,
         Op::Addr {
            reg:    0,
            target: 0x1010,
         }
      );
      let wb_steps = [op_dec[5], op_dec[6], step(hi_base + 0x1C, Op::Ret, 0)];
      let wb_states = run_toolbar_dataflow_img(arm64, &op_img, &wb_steps, a_toolbar, 0x40).unwrap();
      assert_eq!(wb_states[2].regs[1], ToolbarPtr::Toolbar);
   }
}
