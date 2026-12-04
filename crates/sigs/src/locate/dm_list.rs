//! The DM list's rows, where `phoenix.ui.setDmListSections` puts its
//! sections.
//!
//! The DM list (`discord-desktop-private-channels`' `sidebar/dms.rs`) is a
//! keyed virtual list: Discord's fixed rows (Friends, Message Requests, the
//! "Direct Messages" header) and then one row per id of the
//! `Model<Plain<DmListOrder>>` selector, which `order` reads as a
//! `&[ChannelId]` in `(rax, rdx)`. Four places read it for the list:
//!
//! - `sync`, which the list's per-render callback `sync_caller` runs when its
//!   scroll or selection changed, or forced (its fifth argument) when the rows
//!   must be laid out anew. Its first read builds the list's keys, `[fixed
//!   rows] + ids + ["dm-spacer"]`, which a forced sync hands the list.
//! - `scroll`, `sync`'s callee scrolling to a newly selected DM by its place
//!   among the ids.
//! - `item`, the row renderer `(out, view, model, index, &fixed, _, &cx)`,
//!   whose `index_of` maps a list index past the fixed rows to its id.
//! - an analytics copy in `sync` and Discord's navigation, which keep Discord's
//!   order.
//!
//! The call sites in `sites` see the sectioned order. `item`'s fixed rows are
//! counted from its fourth argument: `[fixed + count]` entries, plus one more
//! when the byte `[fixed + requests]` is set, plus the header.

use phoenix_hook::image::Format;

use crate::{
   Found,
   index::{
      Func,
      Index,
      Isa,
      Op,
   },
   locate::{
      rail::loader,
      rows::hookable,
      stack_arity,
   },
};

/// Why a build other than Linux x86-64 reports no DM list: only its code was
/// read.
pub const LINUX_ONLY: &str = "Linux x86-64 only";

const ITEM: &[u8] = b"dm-top-item";
const ROW: &[u8] = b"dm-item";
const EMPTY: &[u8] = b"dm-empty";
const ORDER_MODEL: &[u8] =
   b"discord_desktop_shared::selectors::Model<libdiscord::selector_router::\
                              Plain<libdiscord_api::selectors::DmListOrder>>";
/// `item` and `sync_caller` each take six register arguments and one on the
/// stack.
const ARITY: usize = 7;
/// `index_of` is a few dozen instructions.
const SMALL: usize = 0x100;

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DmList {
   /// `fn(out, view, model, index, &fixed, _, &cx) -> out`, a row.
   pub item:        usize,
   /// Where the fixed rows' description keeps their entry count.
   pub count:       isize,
   /// Where it keeps the byte that adds the Message Requests row.
   pub requests:    isize,
   /// `fn(view, model, index, cx) -> (found: bool, ChannelId)`.
   pub index_of:    usize,
   /// `fn(_, model, &_, live: u32, force: bool, _, _)`, which syncs the
   /// list when `live` is set and `[third]` is zero.
   pub sync_caller: usize,
   /// `fn(view, cx) -> &[ChannelId]`, the selector read.
   pub order:       usize,
   /// The reads that build the list's keys, in `sync`.
   pub keys:        usize,
   /// The reads `scroll`, `item` and `index_of` make.
   pub shown:       Vec<usize>,
}

pub fn dm_list(ix: &Index<'_>) -> Found<DmList> {
   if ix.image.format != Format::Elf || ix.isa != (Isa::X86_64 { win64: false }) {
      return Err(LINUX_ONLY.to_owned());
   }
   let item = ix.func(loader(ix, ITEM)?)?;
   if loader(ix, ROW)? != item.start {
      return Err("the DM rows and fixed rows are drawn apart".to_owned());
   }
   arity(ix, &item, "DM row")?;
   let (count, requests) = fixed_rows(ix, &item)?;
   let order = order(ix, &item)?;
   let reads = |func: &Func<'_>| {
      func
         .calls_at()
         .into_iter()
         .filter(|&(_, callee)| callee == order)
         .map(|(site, _)| site)
         .collect::<Vec<_>>()
   };
   let index_of = calling(ix, &item, order, "DM row index")?;
   if index_of.size() > SMALL {
      return Err(format!(
         "the DM row index {:#x} is too long",
         index_of.start
      ));
   }
   let sync = ix.func(loader(ix, EMPTY)?)?;
   let sync_reads = reads(&sync);
   let &keys = sync_reads
      .iter()
      .min()
      .filter(|_| sync_reads.len() >= 2)
      .ok_or_else(|| {
         format!(
            "the DM list sync reads its order {} times",
            sync_reads.len()
         )
      })?;
   let scroll = calling(ix, &sync, order, "DM list scroll")?;
   let sync_caller = sync.callers().one("the DM list sync's caller")?;
   arity(ix, &sync_caller, "DM list sync caller")?;
   gates(ix, &sync_caller)?;
   let mut shown = Vec::new();
   for (func, what) in [
      (&scroll, "DM list scroll"),
      (&item, "DM row"),
      (&index_of, "DM row index"),
   ] {
      let sites = reads(func);
      if sites.is_empty() {
         return Err(format!("the {what} does not read the DM order"));
      }
      shown.extend(sites);
   }
   shown.sort_unstable();
   for &site in shown.iter().chain([&keys]) {
      let step = ix
         .function(site)
         .and_then(|func| func.steps().into_iter().find(|step| step.at == site))
         .ok_or_else(|| format!("the DM order read at {site:#x} did not decode"))?;
      if !hookable(ix, &step) {
         return Err(format!("the DM order read at {site:#x} cannot be hooked"));
      }
   }
   Ok(DmList {
      item: item.start,
      count,
      requests,
      index_of: index_of.start,
      sync_caller: sync_caller.start,
      order,
      keys,
      shown,
   })
}

fn arity(ix: &Index<'_>, func: &Func<'_>, what: &str) -> Found<()> {
   match stack_arity(ix, func) {
      Some(ARITY) => Ok(()),
      other => {
         Err(format!(
            "the {what} {:#x} takes {other:?} arguments, not {ARITY}",
            func.start
         ))
      },
   }
}

/// `count = [fixed + c]; requests = byte [fixed + r]`, the row's first loads
/// through its fourth argument.
fn fixed_rows(ix: &Index<'_>, item: &Func<'_>) -> Found<(isize, isize)> {
   let fixed = ix.isa.slot_arg(3).ok_or("no register for the fixed rows")?;
   let head = item.head(16);
   let mut count = None;
   let mut requests = None;
   for step in &head {
      if step.writes & 1 << fixed != 0 {
         break;
      }
      match step.op {
         Op::Load {
            base,
            offset,
            size: 8,
            ..
         } if base == fixed && count.is_none() => count = Some(offset),
         Op::Load {
            base,
            offset,
            size: 1,
            ..
         } if base == fixed && requests.is_none() => requests = Some(offset),
         _ => {},
      }
   }
   count
      .zip(requests)
      .ok_or_else(|| "the DM row's fixed rows did not decode".to_owned())
}

/// The selector read the row calls: the one callee naming the
/// `DmListOrder` model in its panic.
fn order(ix: &Index<'_>, item: &Func<'_>) -> Found<usize> {
   let names = ix.text(ORDER_MODEL);
   let mut found = item
      .calls()
      .into_iter()
      .filter(|&callee| {
         ix.func(callee)
            .is_ok_and(|func| func.loads().iter().any(|target| names.contains(target)))
      })
      .collect::<Vec<_>>();
   found.sort_unstable();
   found.dedup();
   crate::one("the DM order read", &found)
}

/// The one callee of `func` that reads the order itself.
fn calling<'ix>(ix: &'ix Index<'_>, func: &Func<'_>, order: usize, what: &str) -> Found<Func<'ix>> {
   let mut found = func
      .calls()
      .into_iter()
      .filter(|&callee| {
         callee != order
            && ix
               .func(callee)
               .is_ok_and(|callee| callee.calls().contains(&order))
      })
      .collect::<Vec<_>>();
   found.sort_unstable();
   found.dedup();
   ix.func(crate::one(&format!("the {what}"), &found)?)
}

/// The sync caller tests its fourth argument and `[third]` before syncing,
/// which the detour repeats before it forces a sync.
fn gates(ix: &Index<'_>, func: &Func<'_>) -> Found<()> {
   let third = ix.isa.arg(2).ok_or("no register for the third argument")?;
   let checks = func.head(16).iter().any(|step| {
      step.op
         == Op::CmpMem {
            base:   third,
            offset: 0,
            size:   8,
            value:  0,
         }
   });
   if checks {
      Ok(())
   } else {
      Err(format!(
         "the DM list sync caller {:#x} has no gate",
         func.start
      ))
   }
}
