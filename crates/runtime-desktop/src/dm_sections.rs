//! Collapsible sections at the top of the DM list, for
//! `phoenix.ui.setDmListSections` ([`phoenix_sigs::locate::dm_list`]).
//!
//! The DM list is a keyed virtual list over the `DmListOrder` selector's ids.
//! Its own reads of that selector (the sync building its keys, the scroll to
//! a newly selected DM, the row renderer and its index lookup) are pointed at
//! detours that hand out the sectioned order: per section a header
//! placeholder id, then its shown ids, then every other DM in Discord's
//! order (under the catch-all section's header when there is one). The row
//! renderer draws a header for a placeholder and leaves every
//! other row to Discord, so DM rows keep their avatars, unread marks, hover,
//! selection and menus. Discord's navigation and analytics keep its own order.
//!
//! The list takes new keys only from a forced sync, which its per-render
//! callback runs when the DM order changes. New sections wait for that
//! callback: it applies them and forces the sync, so the keys and the order
//! the rows read always come from the same sections. Everything stays
//! Discord's until every hook is in.

use std::{
   collections::{
      HashSet,
      VecDeque,
   },
   ffi::c_void,
   panic::{
      self,
      AssertUnwindSafe,
   },
   ptr,
   sync::{
      Arc,
      Mutex,
      OnceLock,
      PoisonError,
      RwLock,
      atomic::{
         AtomicBool,
         Ordering,
      },
      mpsc,
   },
};

use phoenix_hook::image::Image;
use phoenix_sigs::locate::dm_list::{
   self,
   DmList,
};

use crate::{
   accessories,
   gpui::{
      self,
      RawAnyElement,
      RawDiv,
      RcFnVtbl,
      W_FULL,
      argb_to_hsla,
      gpui_px,
      h_row,
      push_any,
      push_div,
      raw_div,
      str_to_any,
      style_div,
      write_any,
   },
   js,
   mana_theme::{
      color_to_hsla,
      sunbird_palette,
   },
   modal,
};

/// A plugin's section, as `setDmListSections` describes it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Section {
   pub id:          String,
   pub title:       String,
   /// `0xAARRGGBB` for the title and chevron.
   pub color:       Option<u32>,
   pub collapsed:   bool,
   pub badge:       Option<String>,
   /// Every DM in the section, taken out of Discord's order.
   pub channel_ids: Vec<u64>,
   /// The DMs drawn under the header, in order.
   pub shown_ids:   Vec<u64>,
   /// The catch-all: every DM no other section claims, in Discord's order
   /// when expanded, its `shown_ids` when collapsed. Only the last section
   /// can be one.
   pub rest:        bool,
}

/// A `&[ChannelId]` as the selector read returns it, in `rax` and `rdx`.
#[repr(C)]
#[derive(Clone, Copy)]
struct Ids {
   ptr: *const u64,
   len: usize,
}

/// `index_of`'s `(found, id)`, in `rax` and `rdx`.
#[repr(C)]
struct IndexOf {
   found: u64,
   id:    u64,
}

type OrderFn = unsafe extern "C" fn(*const c_void, *const c_void) -> Ids;
type IndexOfFn = unsafe extern "C" fn(usize, usize, usize, usize) -> IndexOf;
/// `(out, view, model, index, &fixed, _, &cx) -> out`.
type ItemFn = unsafe extern "C" fn(
   *mut RawAnyElement,
   usize,
   usize,
   usize,
   *const u8,
   usize,
   *const usize,
) -> *mut RawAnyElement;
/// `(_, model, &gate, live, force, _, _)`.
type SyncFn = unsafe extern "C" fn(usize, usize, *const u64, usize, usize, usize, usize);

/// Header placeholders: `PLACEHOLDER | k` for header `k`. Snowflakes stay
/// below 2^63, and the list's fixed rows key far lower.
const PLACEHOLDER: u64 = 0xFFFF_FFFF_FFFF_0000;
const MAX_HEADERS: usize = 0x1_0000;
/// More DMs than any account has, so a read that returns more is garbage.
const MAX_IDS: usize = 1 << 20;
/// Sectioned orders kept alive after they are replaced, for callers still
/// reading one.
const KEPT: usize = 8;

const CHEVRON_OPEN: &str = "icons/ChevronSmallDown.svg";
const CHEVRON_SHUT: &str = "icons/ChevronSmallRight.svg";
const FONT_PX: f32 = 12.0;
const LINE_PX: f32 = 16.0;
const SEMIBOLD: f32 = 600.0;
const ROW_PX: f32 = 28.0;
const ICON_PX: f32 = 14.0;
/// The DM rows' inset from the list's sides.
const INSET_PX: f32 = 8.0;
/// `CursorStyle::PointingHand`.
const CURSOR_POINTING_HAND: u8 = 5;
/// `WhiteSpace::Nowrap`, `Overflow::Hidden`.
const NOWRAP: u8 = 1;
const OVERFLOW_HIDDEN: u8 = 2;

/// A header as the list draws it.
#[derive(Clone, Debug)]
struct Header {
   token:     u64,
   title:     String,
   color:     Option<u32>,
   collapsed: bool,
   badge:     Option<String>,
}

/// One sectioned order: the ids the list reads, and the headers its
/// placeholders stand for.
struct Order {
   ids:     Vec<u64>,
   headers: Vec<Header>,
}

impl Order {
   const fn read(&self) -> Ids {
      Ids {
         ptr: self.ids.as_ptr(),
         len: self.ids.len(),
      }
   }
}

static FOUND: OnceLock<DmList> = OnceLock::new();
static ORDER: OnceLock<OrderFn> = OnceLock::new();
static INDEX_OF: OnceLock<IndexOfFn> = OnceLock::new();
static ITEM: OnceLock<ItemFn> = OnceLock::new();
static SYNC: OnceLock<SyncFn> = OnceLock::new();
/// Set once every hook is in.
static ACTIVE: AtomicBool = AtomicBool::new(false);
/// The plugin's latest sections, and whether the list has yet to take them.
static WANTED: Mutex<Vec<Section>> = Mutex::new(Vec::new());
static DIRTY: AtomicBool = AtomicBool::new(false);
/// The sections the list's keys were last built from, UI thread only.
static APPLIED: Mutex<Vec<Section>> = Mutex::new(Vec::new());
/// The order the list's keys were last built from, `None` for Discord's.
static CURRENT: RwLock<Option<Arc<Order>>> = RwLock::new(None);
static RETIRED: Mutex<VecDeque<Arc<Order>>> = Mutex::new(VecDeque::new());

/// Hooks the DM list from [`crate::prepare`], before Discord's threads run.
pub fn install(image: &Image<'static>, ix: &crate::located::LazyIndex<'_>) {
   let found = match crate::located::DM_LIST.get(ix) {
      Ok(found) => found,
      Err(err) if err == dm_list::LINUX_ONLY => {
         log::info!("dm list sections: {err}");
         return;
      },
      Err(err) => {
         log::warn!("dm list sections: {err}, the DM list stays as shipped");
         return;
      },
   };
   if !gpui::supports_push_any() || !modal::supports_div_id() {
      log::warn!("dm list sections: GPUI builders unavailable, the DM list stays as shipped");
      return;
   }
   // SAFETY: the locator found the selector read, `fn(view, cx) -> &[u64]`,
   // and the index lookup, `fn(view, model, index, cx) -> (bool, u64)`.
   let (order, index_of) = unsafe {
      (
         std::mem::transmute::<usize, OrderFn>(found.order),
         std::mem::transmute::<usize, IndexOfFn>(found.index_of),
      )
   };
   let _ = ORDER.set(order);
   let _ = INDEX_OF.set(index_of);
   // SAFETY: runs before Discord's threads, and `item` has the row
   // renderer's ABI with the return slot first.
   let Some(item) = (unsafe {
      crate::hook_sret::<ItemFn>(image, found.item, item as *const () as usize, "DM rows")
   }) else {
      log::warn!("dm list sections: the DM rows are not hooked");
      return;
   };
   let _ = ITEM.set(item);
   // SAFETY: as above, `sync` has the sync caller's seven-argument ABI.
   let Some(sync) = (unsafe {
      crate::hook::<SyncFn>(
         image,
         found.sync_caller,
         sync as *const () as usize,
         "DM list sync",
      )
   }) else {
      log::warn!("dm list sections: the DM list sync is not hooked");
      return;
   };
   let _ = SYNC.set(sync);
   let sites = std::iter::once((found.keys, keys as *const () as usize)).chain(
      found
         .shown
         .iter()
         .map(|&site| (site, shown as *const () as usize)),
   );
   for (site, detour) in sites {
      // SAFETY: as above, both detours take the read's `(view, cx)` and
      // return its slice the same way.
      match unsafe { image.hook_call(site, &[], detour) } {
         Ok(target) if target == found.order => {},
         Ok(target) => {
            log::warn!("dm list sections: the read at {site:#x} calls {target:#x}");
            return;
         },
         Err(err) => {
            log::warn!("dm list sections: {err}");
            return;
         },
      }
   }
   let _ = FOUND.set(found.clone());
   ACTIVE.store(true, Ordering::Release);
   log::info!("dm list sections: hooked the DM rows @ {:#x}", found.item);
}

/// Whether sections can be drawn: every hook is in.
pub fn ready() -> bool {
   ACTIVE.load(Ordering::Acquire)
}

/// Replaces the sections, which the list takes on its next render. An empty
/// list brings back Discord's.
pub fn set(sections: Vec<Section>) {
   let mut wanted = WANTED.lock().unwrap_or_else(PoisonError::into_inner);
   if *wanted == sections {
      return;
   }
   *wanted = sections;
   drop(wanted);
   DIRTY.store(true, Ordering::Release);
   accessories::invalidate_discord_windows();
}

/// The id of the section whose header carries `token`.
pub fn section_id(token: u64) -> Option<String> {
   WANTED
      .lock()
      .unwrap_or_else(PoisonError::into_inner)
      .iter()
      .find(|section| token_of(&section.id) == token)
      .map(|section| section.id.clone())
}

/// A header's press token, never 0 so it fits a non-null data pointer.
fn token_of(id: &str) -> u64 {
   id.bytes().fold(0xCBF2_9CE4_8422_2325_u64, |hash, byte| {
      (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01B3)
   }) | 1
}

/// The sectioned order of Discord's `ids`: each section's header and the
/// shown ids Discord lists, then the ids no section holds, under the
/// catch-all's header when the last section is one. Other catch-alls are
/// left out.
fn sectioned(ids: &[u64], sections: &[Section]) -> Order {
   let (folders, rest) = match sections.split_last() {
      Some((last, folders)) if last.rest => (folders, Some(last)),
      _ => (sections, None),
   };
   let folders = folders
      .iter()
      .filter(|section| !section.rest)
      .take(MAX_HEADERS - 1)
      .collect::<Vec<_>>();
   let listed = ids.iter().copied().collect::<HashSet<u64>>();
   let mut taken = HashSet::new();
   for section in &folders {
      taken.extend(section.channel_ids.iter().filter(|id| listed.contains(id)));
   }
   let mut order = Vec::with_capacity(ids.len() + folders.len() + 1);
   let mut headers = Vec::with_capacity(folders.len() + 1);
   let mut header = |order: &mut Vec<u64>, section: &Section| {
      order.push(PLACEHOLDER | headers.len() as u64);
      headers.push(Header {
         token:     token_of(&section.id),
         title:     section.title.clone(),
         color:     section.color,
         collapsed: section.collapsed,
         badge:     section.badge.clone(),
      });
   };
   let mut placed = HashSet::new();
   for section in folders {
      header(&mut order, section);
      for &id in &section.shown_ids {
         // An id twice in the list would give two rows one key.
         if listed.contains(&id) && placed.insert(id) {
            taken.insert(id);
            order.push(id);
         }
      }
   }
   match rest {
      Some(rest) if rest.collapsed => {
         header(&mut order, rest);
         for &id in &rest.shown_ids {
            if listed.contains(&id) && !taken.contains(&id) && placed.insert(id) {
               order.push(id);
            }
         }
      },
      Some(rest) => {
         header(&mut order, rest);
         order.extend(ids.iter().filter(|id| !taken.contains(id)));
      },
      None => order.extend(ids.iter().filter(|id| !taken.contains(id))),
   }
   Order {
      ids: order,
      headers,
   }
}

const fn placeholder(id: u64) -> Option<usize> {
   if id & PLACEHOLDER == PLACEHOLDER {
      Some((id & !PLACEHOLDER) as usize)
   } else {
      None
   }
}

/// Discord's order, read through the selector.
fn discord_order(view: *const c_void, cx: *const c_void) -> Ids {
   // The sites are hooked after `ORDER` is set, all before Discord runs.
   let order = ORDER.wait();
   // SAFETY: the read with the arguments Discord passed it.
   unsafe { order(view, cx) }
}

fn current() -> Option<Arc<Order>> {
   CURRENT
      .read()
      .unwrap_or_else(PoisonError::into_inner)
      .clone()
}

/// Makes `order` the one the list reads, keeping the last few alive for any
/// caller still holding their ids.
fn replace(order: Option<Arc<Order>>) {
   let old = std::mem::replace(
      &mut *CURRENT.write().unwrap_or_else(PoisonError::into_inner),
      order,
   );
   if let Some(old) = old {
      let mut retired = RETIRED.lock().unwrap_or_else(PoisonError::into_inner);
      retired.push_back(old);
      let excess = retired.len().saturating_sub(KEPT);
      retired.drain(..excess);
      drop(retired);
   }
}

/// The read building the list's keys: the order from the applied sections.
extern "C" fn keys(view: *const c_void, cx: *const c_void) -> Ids {
   let shipped = discord_order(view, cx);
   if !ACTIVE.load(Ordering::Acquire) {
      return shipped;
   }
   panic::catch_unwind(|| rebuild(shipped)).unwrap_or(shipped)
}

fn rebuild(shipped: Ids) -> Ids {
   let applied = APPLIED.lock().unwrap_or_else(PoisonError::into_inner);
   let readable = shipped.len <= MAX_IDS
      && (shipped.len == 0 || !shipped.ptr.is_null() && shipped.ptr.is_aligned());
   if applied.is_empty() || !readable {
      drop(applied);
      replace(None);
      return shipped;
   }
   let ids = if shipped.len == 0 {
      &[][..]
   } else {
      // SAFETY: the selector's live `&[ChannelId]`, checked above, which
      // nothing changes on this thread while the list syncs.
      unsafe { std::slice::from_raw_parts(shipped.ptr, shipped.len) }
   };
   let order = Arc::new(sectioned(ids, &applied));
   drop(applied);
   let read = order.read();
   replace(Some(order));
   read
}

/// The list's other reads: the order its keys were built from.
extern "C" fn shown(view: *const c_void, cx: *const c_void) -> Ids {
   let shipped = discord_order(view, cx);
   if !ACTIVE.load(Ordering::Acquire) {
      return shipped;
   }
   current().map_or(shipped, |order| order.read())
}

/// The list's per-render callback. It takes new sections and forces a sync
/// only where it would sync: `live` set and `[gate]` zero. Otherwise a forced
/// call tears the list's state down.
extern "C" fn sync(
   a0: usize,
   model: usize,
   gate: *const u64,
   live: usize,
   force: usize,
   a5: usize,
   a6: usize,
) {
   // The jump is written just before `SYNC` is set, all before Discord runs.
   let original = *SYNC.wait();
   let mut force = force;
   #[expect(clippy::cast_possible_truncation, reason = "`live` is a u32")]
   let syncs = live as u32 != 0;
   // SAFETY: the callback itself reads `[gate]` whenever `live` is set.
   if ACTIVE.load(Ordering::Acquire)
      && syncs
      && !gate.is_null()
      && unsafe { gate.read() } == 0
      && DIRTY.swap(false, Ordering::AcqRel)
   {
      let wanted = WANTED
         .lock()
         .unwrap_or_else(PoisonError::into_inner)
         .clone();
      *APPLIED.lock().unwrap_or_else(PoisonError::into_inner) = wanted;
      force = (force & !0xFF) | 1;
   }
   // SAFETY: the trampoline runs the original with Phoenix's arguments.
   unsafe { original(a0, model, gate, live, force, a5, a6) }
}

/// The row renderer: a header for a placeholder, Discord's row otherwise.
extern "C" fn item(
   out: *mut RawAnyElement,
   view: usize,
   model: usize,
   index: usize,
   fixed: *const u8,
   a5: usize,
   cx: *const usize,
) -> *mut RawAnyElement {
   // The jump is written just before `ITEM` is set, all before Discord runs.
   let original = *ITEM.wait();
   if ACTIVE.load(Ordering::Acquire)
      && let Ok(Some(header)) = panic::catch_unwind(AssertUnwindSafe(|| {
         header_at(view, model, index, fixed, cx)
      }))
   {
      let drawn = panic::catch_unwind(AssertUnwindSafe(|| draw(&header)))
         .ok()
         .flatten()
         .or_else(raw_div);
      if let Some(div) = drawn {
         write_any(div, out);
         return out;
      }
   }
   // SAFETY: the trampoline runs the original with Phoenix's arguments.
   unsafe { original(out, view, model, index, fixed, a5, cx) }
}

/// The header row `index` stands for, if any: past the fixed rows (their
/// entries, Message Requests, the "Direct Messages" header), the id Discord
/// would draw there is a placeholder.
fn header_at(
   view: usize,
   model: usize,
   index: usize,
   fixed: *const u8,
   cx: *const usize,
) -> Option<Header> {
   let order = current()?;
   if order.headers.is_empty() || fixed.is_null() || cx.is_null() {
      return None;
   }
   let found = FOUND.get()?;
   // SAFETY: the row renderer's live description of its fixed rows, whose
   // count and flag the locator read at these offsets, and its `&cx`.
   let (count, requests, cx) = unsafe {
      (
         fixed.offset(found.count).cast::<usize>().read_unaligned(),
         fixed.offset(found.requests).read(),
         cx.read(),
      )
   };
   let first = count
      .checked_add(usize::from(requests != 0))?
      .checked_add(1)?;
   if index < first {
      return None;
   }
   let index_of = INDEX_OF.get()?;
   // SAFETY: the row renderer's own lookup with its own arguments.
   let at = unsafe { index_of(view, model, index, cx) };
   if at.found & 1 == 0 {
      return None;
   }
   order.headers.get(placeholder(at.id)?).cloned()
}

/// `chevron title ... badge`, inset like the DM rows, pressable.
fn draw(header: &Header) -> Option<RawDiv> {
   let palette = sunbird_palette();
   let muted = color_to_hsla(palette.text_muted, None);
   let color = header.color.map_or(muted, argb_to_hsla);
   let mut row = h_row(4.0, true)?;
   style_div(&mut row, |s| {
      s.length(s.at.size[0], W_FULL);
      s.length(s.at.size[1], gpui_px(ROW_PX));
      s.lengths(&[s.at.padding[1], s.at.padding[3]], gpui_px(INSET_PX));
      s.lengths(&s.at.corner_radii, gpui_px(4.0));
      s.set(s.at.mouse_cursor, CURSOR_POINTING_HAND);
   });
   #[cfg(x86_desktop)]
   gpui::hover_style(
      &mut row,
      &format!("sunbird-dm-section-{:x}", header.token),
      |s| s.solid_background(color_to_hsla(palette.text, Some(0.06))),
   );
   let mut lead = h_row(4.0, false)?;
   style_div(&mut lead, |s| s.set(s.at.overflow_x, OVERFLOW_HIDDEN));
   let chevron = if header.collapsed {
      CHEVRON_SHUT
   } else {
      CHEVRON_OPEN
   };
   if let Some(mut icon) = gpui::svg_any(chevron, gpui_px(ICON_PX), color) {
      push_any(&mut lead, &mut icon);
   }
   lead = push_div(lead, label(&header.title, color)?);
   row = push_div(row, lead);
   if let Some(badge) = header.badge.as_deref().filter(|badge| !badge.is_empty()) {
      row = push_div(row, label(badge, muted)?);
   }
   modal::listen_mouse_down(&mut row, header.token as *mut u8, &PRESS_VTBL);
   let mut inset = raw_div()?;
   style_div(&mut inset, |s| {
      s.length(s.at.size[0], W_FULL);
      s.lengths(&[s.at.padding[1], s.at.padding[3]], gpui_px(INSET_PX));
      s.length(s.at.padding[0], gpui_px(4.0));
   });
   Some(push_div(inset, row))
}

fn label(text: &str, color: [f32; 4]) -> Option<RawDiv> {
   let mut label = raw_div()?;
   style_div(&mut label, |s| {
      s.length(s.at.font_size, gpui_px(FONT_PX));
      s.length(s.at.line_height, gpui_px(LINE_PX));
      s.hsla(s.at.text_color, color);
      s.set(s.at.white_space, NOWRAP);
      s.set(s.at.overflow_x, OVERFLOW_HIDDEN);
      if let Some(field) = s.at.font_weight {
         // `Some(FontWeight(weight))`, laid out as `Some(f32)`.
         s.float(field, SEMIBOLD);
      }
   });
   let mut text = str_to_any(text)?;
   push_any(&mut label, &mut text).then_some(label)
}

/// A press on a header. It is zero-sized, so the header's token rides in its
/// data pointer, which GPUI never reads or frees.
static PRESS_VTBL: RcFnVtbl = RcFnVtbl {
   drop_in_place: noop_drop as *const c_void,
   size:          0,
   align:         1,
   call_once:     press as *const c_void,
   call_mut:      press as *const c_void,
   call:          press as *const c_void,
   extra:         ptr::null(),
};

const unsafe extern "C" fn noop_drop(_data: *mut u8) {}

/// Rust ABI like the `Fn::call` slot it fills, see `modal::scrim_press`.
unsafe fn press(
   data: *const u8,
   _event: *mut u8,
   phase: u8,
   hitbox: *const c_void,
   window: *const c_void,
   _app: *mut u8,
) {
   let _ = panic::catch_unwind(|| {
      if phase == modal::PHASE_BUBBLE
         && modal::hovered(hitbox, window)
         && let Some(tx) = worker()
      {
         let _ = tx.send(data as u64);
      }
   });
}

/// The thread that hands presses to the plugin, kept only once it started.
fn worker() -> Option<&'static mpsc::Sender<u64>> {
   static WORKER: OnceLock<mpsc::Sender<u64>> = OnceLock::new();
   static STARTING: Mutex<()> = Mutex::new(());
   if let Some(tx) = WORKER.get() {
      return Some(tx);
   }
   let _starting = STARTING.lock().unwrap_or_else(PoisonError::into_inner);
   if let Some(tx) = WORKER.get() {
      return Some(tx);
   }
   let (tx, rx) = mpsc::channel::<u64>();
   let spawned = std::thread::Builder::new()
      .name("sunbird-dm-sections".to_owned())
      .spawn(move || {
         while let Ok(token) = rx.recv() {
            if let (Some(id), Some(engine)) = (section_id(token), phoenix_runtime::engine()) {
               js::ui::toggle_dm_section(&engine, &id);
            }
         }
      });
   match spawned {
      Ok(_) => Some(WORKER.get_or_init(|| tx)),
      Err(err) => {
         log::warn!("dm list sections: no thread for header presses: {err}");
         None
      },
   }
}

#[cfg(test)]
mod tests {
   use super::{
      PLACEHOLDER,
      Section,
      placeholder,
      sectioned,
   };

   fn section(id: &str, channels: &[u64], shown: &[u64]) -> Section {
      Section {
         id: id.to_owned(),
         channel_ids: channels.to_vec(),
         shown_ids: shown.to_vec(),
         ..Section::default()
      }
   }

   #[test]
   fn sections_lead_and_keep_discords_order_for_the_rest() {
      let ids = [10, 20, 30, 40, 50];
      let sections = [
         section("a", &[40, 20], &[40, 20]),
         section("b", &[50, 30], &[30]),
      ];
      let order = sectioned(&ids, &sections);
      assert_eq!(order.ids, [PLACEHOLDER, 40, 20, PLACEHOLDER | 1, 30, 10]);
      assert_eq!(order.headers.len(), 2);
   }

   #[test]
   fn ids_discord_does_not_list_or_already_placed_are_skipped() {
      let ids = [10, 20];
      let sections = [
         section("a", &[20, 99], &[99, 20, 20]),
         section("b", &[20], &[20]),
         section("empty", &[], &[]),
      ];
      let order = sectioned(&ids, &sections);
      assert_eq!(order.ids, [
         PLACEHOLDER,
         20,
         PLACEHOLDER | 1,
         PLACEHOLDER | 2,
         10
      ]);
   }

   #[test]
   fn placeholders_are_never_snowflakes() {
      assert_eq!(placeholder(PLACEHOLDER | 7), Some(7));
      assert_eq!(placeholder(1_100_000_000_000_000_001), None);
      assert_eq!(placeholder(i64::MAX as u64), None);
   }

   #[test]
   fn the_catch_all_takes_every_unclaimed_dm_in_discords_order() {
      let ids = [10, 20, 30, 40, 50];
      let mut rest = section("rest", &[99], &[50, 20, 30]);
      rest.rest = true;
      let mut ignored = section("early", &[10], &[10]);
      ignored.rest = true;
      let sections = [ignored, section("a", &[20], &[20]), rest.clone()];
      let order = sectioned(&ids, &sections);
      assert_eq!(order.ids, [
         PLACEHOLDER,
         20,
         PLACEHOLDER | 1,
         10,
         30,
         40,
         50
      ]);
      rest.collapsed = true;
      let order = sectioned(&ids, &[section("a", &[20], &[20]), rest]);
      assert_eq!(order.ids, [PLACEHOLDER, 20, PLACEHOLDER | 1, 50, 30]);
   }

   #[test]
   fn a_catch_all_that_is_not_last_is_left_out() {
      let mut rest = section("rest", &[], &[]);
      rest.rest = true;
      let order = sectioned(&[10, 20], &[rest, section("a", &[20], &[20])]);
      assert_eq!(order.ids, [PLACEHOLDER, 20, 10]);
      assert_eq!(order.headers.len(), 1);
   }
}
