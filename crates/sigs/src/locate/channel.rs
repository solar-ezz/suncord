//! The channel sidebar's width, the channel header toolbar's member list
//! button and the channel list's rows, which `phoenix.ui.collapseChannels`,
//! `addHeaderButton` and `addChannelDecoration` patch.

use iced_x86::Mnemonic;
use phoenix_hook::pattern::Pattern;

use crate::{
   Found,
   layout,
   index::{
      Func,
      Index,
      Isa,
      Native,
      Op,
      Reg,
      Step,
      Value,
      flow::{
         self,
         Val,
      },
   },
   locate::{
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
/// How many channel list row builders convert a rendered channel row, each
/// contributing one hook site.
const CONVERSION_CALLERS: usize = 3;

/// The register holding the channel list model in the Windows row renderer.
const ROW_MODEL: Reg = 12;

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct ChannelRowConversions {
   pub render: usize,
   pub sites:  Vec<(usize, usize)>,
}

/// The Windows channel list keeps item heights separately from rendered views.
#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
pub struct ChannelListHeights {
   pub collect_site: usize,
   pub collect:     usize,
   pub channels:    usize,
   pub channel_id:  usize,
   pub channel_type: usize,
   pub category_tag: u8,
   pub row_size_site: usize,
   pub row_size:    usize,
   pub row_model:   Frame,
}

/// The offset of the row renderer's channel record vector, from the count load
/// and the record address the bounds check guards between them.
fn channel_records(steps: &[Step], model: Reg) -> Found<usize> {
   let found = steps
      .iter()
      .enumerate()
      .filter_map(|(at, step)| {
         let Op::Load {
            base,
            offset: count,
            size: 8,
            ..
         } = step.op
         else {
            return None;
         };
         if base != model || count <= 8 {
            return None;
         }
         let tail = steps.get(at + 1..at + 7)?;
         let branch = tail.iter().any(|step| matches!(step.op, Op::Branch(_)));
         let records = tail.iter().any(|step| {
            matches!(step.op, Op::Offset { base, offset, .. }
               if base == model && offset == count + 8)
         });
         if branch && records {
            return usize::try_from(count - 8).ok();
         }
         None
      })
      .collect::<Vec<_>>();
   one("channel list channel records", &found)
}

/// The category renderer's jump table and the tag bound guarding its dispatch,
/// from `mov index, tag; lea table; movsxd index, [table + index * 4]`.
fn category_dispatch(steps: &[Step]) -> Found<(usize, u64)> {
   let found = steps
      .windows(4)
      .enumerate()
      .filter_map(|(at, window)| {
         let (
            Op::Move {
               dst: index,
               src: tag,
            },
            Op::Addr {
               reg: table_reg,
               target: table,
            },
            Op::Load {
               reg: loaded,
               base,
               offset: 0,
               size: 4,
            },
            Op::Other,
         ) = (window[0].op, window[1].op, window[2].op, window[3].op)
         else {
            return None;
         };
         (loaded == index
            && base == table_reg
            && matches!(window[3].native, Native::X86(Mnemonic::Add)))
         .then_some((at, table, tag))
      })
      .collect::<Vec<_>>();
   let (at, table, tag) = one("channel list category dispatch", &found)?;
   let bound = steps[..at]
      .iter()
      .rev()
      .find_map(|step| {
         match step.op {
            Op::Cmp { reg, value } if reg == tag => Some(value),
            _ => None,
         }
      })
      .ok_or("the channel list category dispatch has no tag bound")?;
   Ok((table, bound))
}

#[expect(
   clippy::items_after_statements,
   clippy::too_many_lines,
   reason = "the byte patterns sit next to the lookup that uses them"
)]
pub fn channel_list_heights(ix: &Index<'_>) -> Found<ChannelListHeights> {
   if ix.isa != (Isa::X86_64 { win64: true }) {
      return Err(WINDOWS_ONLY.to_owned());
   }
   const ITEMS: Pattern = Pattern::new("4C 6B A8 ?? ?? ?? ?? 18 4C 8B A0 ?? ?? ?? ?? 4D 01 E5");
   const MEASURE: Pattern = Pattern::new("48 89 F9 E8 ?? ?? ?? ?? 90 C6 85 ?? ?? ?? ?? 01 48 89 F1 4C 89 F2 49 89 F8 E8 ?? ?? ?? ?? 90 EB ??");
   const CLONE_CALL: Pattern = Pattern::new("48 8D 4D ?? 48 89 DA 4C 89 CB E8 ?? ?? ?? ?? 90 C6 85 ?? ?? ?? ?? 01 48 8D 4D ?? E8 ?? ?? ?? ?? 90 48 89 C2 49 89 04 DE 49 89 D9 48 FF 02");
   const CLONE_ID: Pattern = Pattern::new("4C 8B B2 ?? ?? ?? ?? 66 44 8B A2 ?? ?? ?? ?? 48 8D 8A ?? ?? ?? ?? E8 ?? ?? ?? ?? 49 89 C5");
   const RC_ID: Pattern = Pattern::new("48 89 95 ?? ?? ?? ?? 48 8B 82 ?? ?? ?? ?? 48 89 85 ?? ?? ?? ?? B0 01 84 C9 75 ?? 66 83 BA ?? ?? ?? ?? 02");
   const ROW_SIZE: Pattern = Pattern::new("49 3B 9C 24 ?? ?? ?? ?? 73 ?? 49 03 BC 24 ?? ?? ?? ?? C6 85 ?? ?? ?? ?? 01 48 89 F9 E8 ?? ?? ?? ?? 90 0F 28 F0 C6 85 ?? ?? ?? ?? 01 8A 8D ?? ?? ?? ?? E8 ?? ?? ?? ?? 90 F3 0F 58 F0");
   const HEIGHT_INPUT: Pattern = Pattern::new("48 8B 59 20 4C 8B 71 28 4C 8B 79 30 48 8B 41 38 48 89 45 ?? 4C 8B 69 40 48 8B 02 48 89 45 ?? 48 8B 42 08 49 29 DE 48 89 45 ?? 48 6B F0 18 48 03 72 10 48 6B FB 18 48 03 79 10");
   const HEIGHT_CHANNELS: Pattern = Pattern::new("4C 8B 24 D3 4D 8B 47 08 4D 8B 4F 10");
   const HEIGHT_ENTRY: Pattern = Pattern::new("48 8B 45 ?? 48 89 46 10 48 8B 45 ?? 48 89 06 48 8B 45 ?? 48 89 46 08 48 83 C6 18 48 83 C7 18");
   const HEIGHT_VECTOR: Pattern = Pattern::new("48 8B 45 ?? 48 89 46 10 0F 10 45 ?? 0F 11 06 48 89 F0");
   const HEIGHT_FORMAT: Pattern = Pattern::new("89 46 08 66 83 66 0C 00 48 83 26 00");
   const HEIGHT_SCALE: Pattern = Pattern::new("F3 0F 5F C6 F3 0F 59 05 ?? ?? ?? ?? E8 ?? ?? ?? ?? F3 48 0F 2C C0");
   let render = ix.literal(b"channel-list-box").one("channel list viewport")?;
   let bytes = |func: &Func<'_>| {
      ix.image.read(func.start, func.size()).ok_or_else(|| "missing channel list code".to_owned())
   };
   let code = bytes(&render)?;
   let items_at = one("channel list items", &ITEMS.find_in(code))?;
   let measure_at = one("channel list measure and update", &MEASURE.find_in(code))?;
   let offset = |code: &[u8], at: usize| -> Option<usize> {
      usize::try_from(i32::from_le_bytes(code.get(at..at + 4)?.try_into().ok()?)).ok()
   };
   let field = |code, at| offset(code, at).ok_or_else(|| "invalid channel list field".to_owned());
   let items = field(code, items_at + 11)?;
   if field(code, items_at + 3)? != items + 8 {
      return Err("channel list item count does not follow the item pointer".to_owned());
   }
   let row = ix.literal(b"discord_desktop::ui::sidebar::channel_row_view::ChannelRowView")
      .filter(|func| channel_records(&func.steps(), ROW_MODEL).is_ok())
      .one("channel list model row renderer")?;
   let row_code = bytes(&row)?;
   let row_steps = row.steps();
   let channels = channel_records(&row_steps, ROW_MODEL)?;
   let clone_at = one("channel list record clone", &CLONE_CALL.find_in(row_code))?;
   let row_size_at = one("channel list rendered row height", &ROW_SIZE.find_in(row_code))?;
   if field(row_code, row_size_at + 4)? != items + 8
      || field(row_code, row_size_at + 14)? != items
   {
      return Err("channel row renderer uses a different item vector".to_owned());
   }
   let row_call = |at| {
      row_steps.iter().find_map(|step| match step.op {
         Op::Call(target) if step.at == row.start + at => Some(target),
         _ => None,
      }).ok_or_else(|| "invalid channel list row call".to_owned())
   };
   let clone = row_call(clone_at + 10)?;
   let clone_code = bytes(&ix.func(clone)?)?;
   let id_at = one("channel list channel id", &CLONE_ID.find_in(clone_code))?;
   let channel_id = field(clone_code, id_at + 3)?;
   let channel_type = field(clone_code, id_at + 11)?;
   let rc_at = one("channel list retained channel id", &RC_ID.find_in(row_code))?;
   if channel_id + 16 != field(row_code, rc_at + 10)? || channel_id > 216 - 8
      || channel_type + 16 != field(row_code, rc_at + 30)? || channel_type > 216 - 2
   {
      return Err("channel list channel id is not in the cloned record".to_owned());
   }
   let category = ix.literal(b"section-category").one("channel list category renderer")?;
   // The row kinds the category renderer dispatches on.
   const CASES: usize = 13;
   let (table, bound) = category_dispatch(&category.steps())?;
   if bound < CASES as u64 {
      return Err(format!(
         "channel list category dispatch allows {bound} kinds, fewer than {CASES}"
      ));
   }
   let table_len = CASES
      .checked_mul(4)
      .ok_or("channel list category table is too large")?;
   let end = table
      .checked_add(table_len)
      .ok_or("channel list category table overflows")?;
   if !ix.image.segments.iter().any(|segment| {
      segment.addr <= table && end <= segment.addr + segment.bytes.len()
   }) {
      return Err("channel list category table is outside the image".to_owned());
   }
   let targets = ix.image
      .read(table, table_len)
      .ok_or_else(|| "missing channel list category targets".to_owned())?;
   let category_literal = one("channel list category id", &ix.text(b"section-category"))?;
   let category_site = one("channel list category id use", &ix.loads_of(category_literal..category_literal + 1))?.0;
   let mut cases = Vec::new();
   for target in targets.as_chunks::<4>().0 {
      let raw = i32::from_le_bytes(*target);
      let addr = table.wrapping_add_signed(raw as isize);
      if !(category.start..category.end).contains(&addr) {
         return Err("channel list case outside renderer".to_owned());
      }
      cases.push(addr);
   }
   let case = cases.iter().copied().filter(|&addr| addr <= category_site).max()
      .ok_or_else(|| "category layout has no matching row kind".to_owned())?;
   let tags = cases.iter().zip(0_u8..).filter_map(|(&addr, tag)| (addr == case).then_some(tag)).collect::<Vec<_>>();
   let category_tag = one("channel list category tag", &tags)?;
   if matches!(category_tag, 5 | 6 | 8 | 11) {
      return Err("unsupported channel list category tag".to_owned());
   }
   let render_steps = render.steps();
   let call = |at| {
      render_steps.iter().find_map(|step| match step.op {
         Op::Call(target) if step.at == render.start + at => Some(target),
         _ => None,
      }).ok_or_else(|| "invalid channel list call".to_owned())
   };
   let compute = call(measure_at + 3)?;
   let compute_func = ix.func(compute)?;
   let compute_code = bytes(&compute_func)?;
   if HEIGHT_FORMAT.find_in(compute_code).len() != 1 {
      return Err("channel list height methods use an unsupported layout".to_owned());
   }
   let entries = compute_func.callers().filter(|func| {
      bytes(func).is_ok_and(|code| {
         HEIGHT_INPUT.find_in(code).len() == 1 && HEIGHT_CHANNELS.find_in(code).len() == 1
            && HEIGHT_ENTRY.find_in(code).len() == 1
      })
   }).one("channel list height entry iterator")?;
   let extend = entries.callers().one("channel list height vector extension")?;
   let collect = extend.callers().one("channel list height vector collection")?;
   if HEIGHT_VECTOR.find_in(bytes(&collect)?).len() != 1 {
      return Err("invalid channel list height vector return".to_owned());
   }
   let owner = collect.callers().one("channel list model collecting heights")?;
   let sites = owner.steps().into_iter().filter_map(|step| match step.op {
      Op::Call(target) if target == collect.start => Some(step.at),
      _ => None,
   }).collect::<Vec<_>>();
   let collect_site = one("channel list height vector call site", &sites)?;
   let row_size_call = row_size_at + 28;
   let row_size = row_call(row_size_call)?;
   if !compute_func.calls().contains(&row_size) {
      return Err("channel list and renderer do not share the height method".to_owned());
   }
   let scale = one("channel list height scale", &HEIGHT_SCALE.find_in(compute_code))?;
   let displacement = i32::from_le_bytes(compute_code[scale + 8..scale + 12].try_into()
      .map_err(|_| "missing channel list height displacement".to_owned())?);
   let scale_addr = (compute + scale + 12).wrapping_add_signed(displacement as isize);
   if ix.image.read(scale_addr, 4) != Some(&4.0_f32.to_le_bytes()) {
      return Err("unknown channel list height unit".to_owned());
   }
   Ok(ChannelListHeights {
      collect_site,
      collect: collect.start,
      channels,
      channel_id,
      channel_type,
      category_tag,
      row_size_site: row.start + row_size_call,
      row_size,
      row_model: Frame::Reg(iced_x86::Register::R12),
   })
}

/// Finds the callbacks converting a constructed channel row to a list element.
pub fn channel_row_conversions(
   ix: &Index<'_>,
   row: &ChannelRow,
   into_any: usize,
) -> Found<ChannelRowConversions> {
   let adapter = ix.func(row.func)?.callers().one("channel row adapter")?;
   let renderer = adapter.callers().one("channel list row builder")?;
   let callers = renderer.callers();
   if callers.len() != CONVERSION_CALLERS {
      return Err(format!(
         "channel list row builder has {} callers, not {CONVERSION_CALLERS}",
         callers.len()
      ));
   }
   let mut sites = Vec::new();
   for caller in callers {
      let calls = caller.flat_steps().into_iter().filter_map(|step| match step.op {
         Op::Call(callee) => Some((step.at, callee)),
         _ => None,
      }).collect::<Vec<_>>();
      let pairs = calls
         .windows(2)
         .filter_map(|pair| {
            let [(render_site, render), (convert_site, convert)] = pair else {
               return None;
            };
            (*render == renderer.start && *convert == into_any)
               .then_some((*render_site, *convert_site))
         })
         .collect::<Vec<_>>();
      sites.push(one("channel row conversion", &pairs)?);
   }
   if sites.is_empty() {
      return Err("channel list row builder has no conversion callers".to_owned());
   }
   Ok(ChannelRowConversions { render: renderer.start, sites })
}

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
   /// `bool covered(&RootModel, ..)`, whose `true` leaves out the resize
   /// handle in `Workspace::render`.
   pub covered:      usize,
   /// `call covered` in `Workspace::render`. Build 2383 also calls `covered`
   /// from a helper that leaves the sidebar out of a position it computes, so
   /// x86 hooks this one call to leave that helper alone.
   pub covered_site: usize,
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
   let (covered, covered_site) = covered(ix, publish.start)?;
   Ok(ChannelSidebar {
      width: width.start,
      column: column.start,
      column_site,
      publish: publish.start,
      rail,
      covered,
      covered_site,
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
fn covered(ix: &Index<'_>, publish: usize) -> Found<(usize, usize)> {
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
   Ok((covered, site))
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
   let toolbar_size = one(
      "members toolbar append copy",
      &copies_from(ix, &ix.func(append)?.flat_steps(), toolbar_arg),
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

/// Why a build other than Windows reports no channel row.
pub const WINDOWS_ONLY: &str = "Windows only";

/// Finds [`ChannelRow`] from the row's `sidebar-channel` id.
///
/// ```text
/// mov rcx,[rbp+channel]
/// lea rdx,["ch-name"]
/// mov [rax+18h],rdx
/// mov [rax+8],rcx
/// ```
pub fn channel_row(ix: &Index<'_>) -> Found<ChannelRow> {
   if ix.isa != (Isa::X86_64 { win64: true }) {
      return stack_row(ix);
   }
   let func = ix.literal(CHANNEL_ROW_ID).one("channel row")?;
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
fn stack_row(ix: &Index<'_>) -> Found<ChannelRow> {
   let func = ix.literal(CHANNEL_ROW_ID).one("channel row")?;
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
   // The name element is built by the first call after its id, into the slot
   // the setter is handed.
   let built = (stored_at + 1..call_at)
      .find(|&at| flow::calls(&steps[at]))
      .and_then(|at| frame_arg(ix, steps, at, ix.isa.arg(0)?));
   if built != Some(args[2]) {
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
      .filter_map(|pair| {
         match (pair[0].op, pair[1].op) {
            (
               Op::Load {
                  reg,
                  base: from,
                  offset: at,
                  size: 8,
               },
               Op::Offset {
                  base: field_of,
                  offset: field,
                  ..
               },
            ) if from == base && at == offset && field_of == reg => usize::try_from(field).ok(),
            _ => None,
         }
      })
      .collect::<Vec<_>>();
   fields.dedup();
   one("list item label field", &fields).ok()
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
