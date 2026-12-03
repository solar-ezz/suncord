//! Read-only plugin rows measured by the Windows channel list.

use std::{
   cell::Cell,
   collections::{
      BTreeMap,
      BTreeSet,
   },
   ffi::c_void,
   sync::{
      Arc, Mutex, OnceLock, PoisonError,
      atomic::{AtomicBool, Ordering},
   },
};

use phoenix_hook::{image::Image, x86::Abi};
use phoenix_sigs::locate::channel;
use rquickjs::{Array, Ctx, Exception, Function, Object, Value};

use crate::gpui::{self, Icon, Piece, RawAnyElement, RawDiv};

type Render = unsafe extern "C" fn(
   *mut RawDiv,
   *mut c_void,
   *mut c_void,
   *mut c_void,
) -> *mut RawDiv;
type Convert = unsafe extern "C" fn(*mut RawAnyElement, *mut RawDiv) -> *mut RawAnyElement;
type CollectHeights = unsafe extern "C" fn(*mut HeightVector, *const HeightInput) -> *mut HeightVector;
type RowSize = unsafe extern "C" fn(*const u8) -> f32;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Kind { Text, Voice, Stage, Announcement, Forum, Media, Category }

impl Kind {
   const COUNT: usize = 7;

   const fn from_channel_type(ty: u16) -> Self {
      match ty {
         2 => Self::Voice,
         5 => Self::Announcement,
         13 => Self::Stage,
         15 => Self::Forum,
         16 => Self::Media,
         _ => Self::Text,
      }
   }

   const fn fallback(self) -> Self {
      match self {
         Self::Stage => Self::Voice,
         _ => Self::Text,
      }
   }

   const fn icon(self) -> Option<&'static str> {
      Some(match self {
         Self::Text => "icons/Text.svg",
         Self::Voice => "icons/VoiceNormal.svg",
         Self::Stage => "icons/Stage.svg",
         Self::Announcement => "icons/Announcements.svg",
         Self::Forum => "icons/Forum.svg",
         Self::Media => "icons/Images.svg",
         Self::Category => return None,
      })
   }
}

/// The most rows one rendered anchor may carry after every plugin's rows merge.
const MAX_ROWS: usize = 512;

/// How many call members one anchor may draw under its row.
const MAX_PEOPLE: usize = 64;

/// One injected row: the kind it stands for, plus the call members the masked
/// channel it replaces had, drawn under it like the call's own members.
#[derive(Clone, Debug, Eq, PartialEq)]
struct Row {
   kind:   Kind,
   people: Vec<Person>,
}

/// One call member row, with the avatar the plugin resolved from the cache.
#[derive(Clone, Debug, Eq, PartialEq)]
struct Person {
   user:   u64,
   name:   String,
   avatar: Option<String>,
}

#[derive(Clone, Default, Eq, PartialEq)]
struct Rows {
   before: Vec<Row>,
   after: Vec<Row>,
   fallback: Vec<u64>,
}

impl Rows {
   const fn len(&self) -> usize {
      self.before.len() + self.after.len()
   }

   const fn is_empty(&self) -> bool {
      self.before.is_empty() && self.after.is_empty()
   }

   /// Drops rows past [`MAX_ROWS`], keeping `before` ahead of `after`.
   fn cap(&mut self) {
      self.before.truncate(MAX_ROWS);
      self.after.truncate(MAX_ROWS - self.before.len());
   }

   fn height(&self, metrics: Metrics) -> u32 {
      self.before.iter().chain(&self.after).map(|row| row.height(metrics)).sum()
   }
}

impl Row {
   /// One row plus the call members it carries under it, each taking the row's
   /// own measured sample because a person row is the same height class as the
   /// masked channel row it answers for.
   fn height(&self, metrics: Metrics) -> u32 {
      let count = u32::try_from(self.people.len().saturating_add(1)).unwrap_or(u32::MAX);
      metrics.kinds[self.kind as usize].saturating_mul(count)
   }
}

#[derive(Clone, Copy)]
struct Metrics {
   anchor: u32,
   kinds: [u32; Kind::COUNT],
}

type Anchors = BTreeMap<u64, Rows>;

struct MeasuredRows {
   rows: Rows,
   metrics: Metrics,
}

#[derive(Default)]
struct Registry {
   plugins: BTreeMap<String, Anchors>,
   rows: Anchors,
   measured: BTreeMap<u64, Arc<MeasuredRows>>,
}

static REGISTRY: Mutex<Option<Registry>> = Mutex::new(None);
static READY: AtomicBool = AtomicBool::new(false);
static SIZED: AtomicBool = AtomicBool::new(false);

#[repr(C)]
struct HeightEntry {
   _key: u64,
   tag: u64,
   quarters: u32,
   _flags: u16,
}

#[repr(C)]
struct HeightVector {
   capacity: usize,
   entries: *mut HeightEntry,
   len: usize,
}

#[repr(C)]
struct ChannelRecords {
   _capacity: usize,
   data: *const u8,
   len: usize,
}

#[repr(C)]
struct HeightInput {
   _keys: *const u64,
   _keys_end: *const u64,
   items: *const u8,
   items_end: *const u8,
   start: usize,
   end: usize,
   channels: *const ChannelRecords,
}

struct Heights {
   located: channel::ChannelListHeights,
   collect: CollectHeights,
   row_size: RowSize,
}

static HEIGHTS: OnceLock<Heights> = OnceLock::new();
static BUILDER: OnceLock<Render> = OnceLock::new();
static CONVERTER: OnceLock<Convert> = OnceLock::new();
static ROW_PIECES: OnceLock<[Vec<Piece>; Kind::COUNT]> = OnceLock::new();

thread_local! {
   static BUILDING: Cell<bool> = const { Cell::new(false) };
   static ROW: Cell<u64> = const { Cell::new(0) };
}

pub fn capturing() -> bool {
   BUILDING.get()
}

pub fn record(channel: u64) {
   ROW.set(channel);
}

pub fn install(image: &Image<'static>, ix: &crate::located::LazyIndex<'_>) {
   if !gpui::supports_accessories() {
      log::warn!("channel sidebar rows: this GPUI build has no accessories");
      return;
   }
   if !gpui::supports_push_any() {
      log::warn!("channel sidebar rows: this GPUI build cannot push AnyElement");
      return;
   }
   let Some(into_any) = gpui::div_into_any_addr() else {
      log::warn!("channel sidebar rows: Div::into_any is not located");
      return;
   };
   let heights = match crate::located::get("channel::channel_list_heights", || {
      channel::channel_list_heights(ix)
   }) {
      Ok(heights) => heights,
      Err(err) => {
         log::warn!("channel sidebar rows: {err}");
         return;
      },
   };
   let found = match crate::located::get("channel::channel_row_conversions", || {
      let row = crate::located::get("channel::channel_row", || channel::channel_row(ix))?;
      channel::channel_row_conversions(ix, &row, into_any)
   }) {
      Ok(found) => found,
      Err(err) => {
         log::warn!("channel sidebar rows: {err}");
         return;
      },
   };
   // SAFETY: the locator matched the row builder and the following `Div::into_any` call.
   let _ = BUILDER.set(unsafe { std::mem::transmute::<usize, Render>(found.render) });
   let _ = CONVERTER.set(unsafe { std::mem::transmute::<usize, Convert>(into_any) });
   // SAFETY: the locator matched the native height vector collector and row size call.
   let _ = HEIGHTS.set(unsafe {
      Heights {
         located: heights,
         collect: std::mem::transmute::<usize, CollectHeights>(heights.collect),
         row_size: std::mem::transmute::<usize, RowSize>(heights.row_size),
      }
   });
   let abi = Abi::of(image);
   let model = heights.row_model.island(abi.arg(1));
   let mut undo = Vec::new();
   if let Err(err) = install_hooks(image, &found, &heights, &model, &mut undo) {
      for (site, bytes) in undo.into_iter().rev() {
         // SAFETY: these are the bytes this install replaced at `site`.
         if let Err(err) = unsafe { image.write_code(site, &bytes) } {
            log::error!("channel sidebar rows: could not restore {site:#x}: {err}");
         }
      }
      log::warn!("channel sidebar rows: {err}");
      return;
   }
   READY.store(true, Ordering::Release);
   log::info!("channel sidebar rows: installed");
}

fn install_hooks(
   image: &Image<'static>,
   found: &channel::ChannelRowConversions,
   heights: &channel::ChannelListHeights,
   model: &[u8],
   undo: &mut Vec<(usize, Vec<u8>)>,
) -> Result<(), phoenix_hook::Error> {
   for &(render, convert) in &found.sites {
      // SAFETY: installed before Phoenix renders, with the original call signatures.
      patch(image, undo, convert, &[], convert_row as *const () as usize)?;
      patch(image, undo, render, &[], build_row as *const () as usize)?;
   }
   // SAFETY: forwards the native call's argument and return storage unchanged.
   patch(image, undo, heights.collect_site, &[], collect_heights as *const () as usize)?;
   // SAFETY: the locator checked the register holding the model and the one-argument height call.
   patch(image, undo, heights.row_size_site, model, rendered_row_size as *const () as usize)?;
   Ok(())
}

/// Points one call at `detour`, recording the bytes it held so a later failure
/// can restore every site this install touched.
fn patch(
   image: &Image<'static>,
   undo: &mut Vec<(usize, Vec<u8>)>,
   site: usize,
   prefix: &[u8],
   detour: usize,
) -> Result<(), phoenix_hook::Error> {
   let original = image
      .read(site, 6)
      .or_else(|| image.read(site, 5))
      .map(<[u8]>::to_vec);
   // SAFETY: forwarded from `install`, which runs before Phoenix calls these sites.
   unsafe { image.hook_call(site, prefix, detour)? };
   if let Some(bytes) = original {
      undo.push((site, bytes));
   }
   Ok(())
}

/// The call members one row draws under it, from the row's `participants` array
/// of `{ userId, name }`.
fn people_of<'js>(ctx: &Ctx<'js>, entry: &Object<'js>) -> rquickjs::Result<Vec<Person>> {
   let Some(list) = entry.get::<_, Option<Array<'js>>>("participants")? else {
      return Ok(Vec::new());
   };
   let mut people = Vec::new();
   for item in list.iter::<Object<'js>>() {
      let Ok(person) = item else {
         continue;
      };
      let user = person
         .get::<_, String>("userId")?
         .parse::<u64>()
         .ok()
         .filter(|&id| id >= crate::members::MIN_SNOWFLAKE)
         .ok_or_else(|| Exception::throw_type(ctx, "invalid channel row participant"))?;
      let name = person.get::<_, Option<String>>("name")?.unwrap_or_default();
      people.push(Person {
         user,
         name,
         avatar: None,
      });
      if people.len() == MAX_PEOPLE {
         break;
      }
   }
   Ok(people)
}

fn kind_of(ctx: &Ctx<'_>, kind: &str) -> rquickjs::Result<Kind> {
   match kind {
      "text" => Ok(Kind::Text),
      "voice" => Ok(Kind::Voice),
      "stage" => Ok(Kind::Stage),
      "announcement" => Ok(Kind::Announcement),
      "forum" => Ok(Kind::Forum),
      "media" => Ok(Kind::Media),
      "category" => Ok(Kind::Category),
      _ => Err(Exception::throw_type(ctx, "invalid channel row type")),
   }
}

/// The rows under `key`, accepting both the current `{ kind, participants }`
/// objects and the plain kinds older bundles send.
fn rows_of<'js>(ctx: &Ctx<'js>, entry: &Object<'js>, key: &str) -> rquickjs::Result<Vec<Row>> {
   let Some(list) = entry.get::<_, Option<Array<'js>>>(key)? else {
      return Ok(Vec::new());
   };
   let mut rows = Vec::new();
   for item in list.iter::<Value<'js>>() {
      let item = item?;
      let (kind, people) = if let Some(kind) = item.as_string() {
         (kind_of(ctx, &kind.to_string()?)?, Vec::new())
      } else if let Some(row) = item.into_object() {
         let kind = kind_of(ctx, &row.get::<_, String>("kind")?)?;
         (kind, people_of(ctx, &row)?)
      } else {
         return Err(Exception::throw_type(ctx, "invalid channel row"));
      };
      rows.push(Row { kind, people });
   }
   Ok(rows)
}

pub fn install_api<'js>(ctx: &Ctx<'js>, ui: &Object<'js>, owner: &str) -> rquickjs::Result<()> {
   let ready = READY.load(Ordering::Acquire);
   let owner = owner.to_owned();
   ui.set("setChannelSidebarRows", Function::new(ctx.clone(), move |ctx: Ctx<'js>, input: Vec<Object<'js>>| {
      if !ready {
         return Ok(());
      }
      let mut anchors = Anchors::new();
      if input.len() > 32_768 {
         return Err(Exception::throw_type(&ctx, "too many channel row anchors"));
      }
      for entry in input {
         let id = entry.get::<_, String>("channelId")?.parse::<u64>()
            .ok().filter(|&id| id >= crate::members::MIN_SNOWFLAKE)
            .ok_or_else(|| Exception::throw_type(&ctx, "invalid channel row anchor"))?;
         let fallback = entry.get::<_, Option<Vec<String>>>("fallbackChannelIds")?
            .unwrap_or_default().into_iter().take(16)
            .filter_map(|value| value.parse::<u64>().ok())
            .filter(|&candidate| candidate >= crate::members::MIN_SNOWFLAKE && candidate != id)
            .collect();
         let mut before = rows_of(&ctx, &entry, "before")?;
         let mut after = rows_of(&ctx, &entry, "after")?;
         // Older bundles send one flat participant list for the first masked
         // voice row, so keep that shape working.
         let mut people = people_of(&ctx, &entry)?;
         for rows in [&mut before, &mut after] {
            for row in rows.iter_mut() {
               if people.is_empty() {
                  break;
               }
               if row.people.is_empty() && matches!(row.kind, Kind::Voice | Kind::Stage) {
                  row.people = std::mem::take(&mut people);
               }
            }
         }
         let rows = Rows { before, after, fallback };
         if rows.len() > MAX_ROWS {
            return Err(Exception::throw_type(
               &ctx,
               &format!("channel {id} has {} rows, more than {MAX_ROWS}", rows.len()),
            ));
         }
         if !rows.is_empty() {
            anchors.insert(id, rows);
         }
      }
      // A promise job of an unloaded plugin can still reach this binding after
      // reading its rows, so re-check the original instance just before publishing.
      if phoenix_runtime::js::granted(&ctx, &owner).is_none() {
         return Ok(());
      }
      replace_rows(&owner, anchors);
      Ok::<(), rquickjs::Error>(())
   })?)
}

/// Replaces `owner`'s rows with the ones a wasm plugin sent.
pub fn publish(owner: &str, anchors: &[phoenix_runtime::SidebarAnchor]) {
   let mut converted = Anchors::new();
   // The JS API refuses more anchors than this; a wasm call has no way to
   // report it, so the rest are ignored.
   for anchor in anchors.iter().take(32_768) {
      if anchor.channel < crate::members::MIN_SNOWFLAKE {
         continue;
      }
      let mut rows = Rows {
         before:   anchor.before.iter().map(row_of).collect(),
         after:    anchor.after.iter().map(row_of).collect(),
         fallback: anchor
            .fallback
            .iter()
            .copied()
            .take(16)
            .filter(|&id| id >= crate::members::MIN_SNOWFLAKE && id != anchor.channel)
            .collect(),
      };
      rows.cap();
      if !rows.is_empty() {
         converted.insert(anchor.channel, rows);
      }
   }
   replace_rows(owner, converted);
}

fn row_of(row: &phoenix_runtime::SidebarRow) -> Row {
   Row {
      kind:   match row.kind {
         phoenix_runtime::SidebarKind::Text => Kind::Text,
         phoenix_runtime::SidebarKind::Voice => Kind::Voice,
         phoenix_runtime::SidebarKind::Stage => Kind::Stage,
         phoenix_runtime::SidebarKind::Announcement => Kind::Announcement,
         phoenix_runtime::SidebarKind::Forum => Kind::Forum,
         phoenix_runtime::SidebarKind::Media => Kind::Media,
         phoenix_runtime::SidebarKind::Category => Kind::Category,
      },
      people: row
         .participants
         .iter()
         .take(MAX_PEOPLE)
         .map(|person| Person {
            user:   person.user,
            name:   person.name.clone(),
            avatar: person.avatar.clone(),
         })
         .collect(),
   }
}

pub fn unload(owner: &str) {
   replace_rows(owner, Anchors::new());
}

fn replace_rows(owner: &str, anchors: Anchors) {
   let mut guard = REGISTRY.lock().unwrap_or_else(PoisonError::into_inner);
   let registry = guard.get_or_insert_with(Registry::default);
   if registry.plugins.get(owner) == Some(&anchors)
      || (anchors.is_empty() && !registry.plugins.contains_key(owner))
   {
      return;
   }
   if anchors.is_empty() {
      registry.plugins.remove(owner);
   } else {
      registry.plugins.insert(owner.to_owned(), anchors);
   }
   let mut merged = Anchors::new();
   for anchors in registry.plugins.values() {
      for (&id, add) in anchors {
         let rows = merged.entry(id).or_default();
         rows.before.extend(add.before.iter().cloned());
         rows.after.extend(add.after.iter().cloned());
         rows.fallback.extend(&add.fallback);
      }
   }
   registry.rows = merged;
   // Keep the rows measured outside the current viewport. A height collection
   // only covers the items it lays out, so dropping the rest made the rows of
   // every channel that scrolled out vanish until the next collection drew
   // them again. Entries of anchors this owner no longer carries still go.
   let mut keep = BTreeSet::new();
   for (&id, rows) in &registry.rows {
      keep.insert(id);
      keep.extend(rows.fallback.iter().copied());
   }
   registry.measured.retain(|id, _| keep.contains(id));
   if registry.rows.is_empty() {
      registry.measured.clear();
   }
   drop(guard);
   crate::channels::redraw_soon();
}

fn has_measured_rows() -> bool {
   REGISTRY.lock().unwrap_or_else(PoisonError::into_inner).as_ref().is_some_and(|registry| !registry.measured.is_empty())
}

fn measured_rows(id: u64) -> Option<Arc<MeasuredRows>> {
   let guard = REGISTRY.lock().unwrap_or_else(PoisonError::into_inner);
   guard.as_ref()?.measured.get(&id).map(Arc::clone)
}

fn resolve_rows(rows: &Anchors, visible: &BTreeMap<u64, Kind>) -> Anchors {
   let mut resolved = Anchors::new();
   for (&id, rows) in rows {
      let anchor = std::iter::once(id).chain(rows.fallback.iter().copied())
         .find_map(|candidate| visible.get(&candidate).map(|&kind| (candidate, kind)));
      if let Some((anchor, kind)) = anchor {
         let entry = resolved.entry(anchor).or_default();
         entry.before.extend(rows.before.iter().cloned());
         // Native participant rows follow the voice or stage header as separate list items.
         if matches!(kind, Kind::Voice | Kind::Stage) {
            entry.before.extend(rows.after.iter().cloned());
         } else {
            entry.after.extend(rows.after.iter().cloned());
         }
      }
   }
   resolved
}

/// Resolves each plugin's anchors against its own fallback list, then merges
/// them per rendered anchor within [`MAX_ROWS`].
fn resolve_owners(plugins: &BTreeMap<String, Anchors>, visible: &BTreeMap<u64, Kind>) -> Anchors {
   let mut resolved = Anchors::new();
   for anchors in plugins.values() {
      for (id, rows) in resolve_rows(anchors, visible) {
         let entry = resolved.entry(id).or_default();
         entry.before.extend(rows.before.iter().cloned());
         entry.after.extend(rows.after.iter().cloned());
      }
   }
   for rows in resolved.values_mut() {
      rows.cap();
   }
   resolved
}

unsafe extern "C" fn collect_heights(
   out: *mut HeightVector,
   input: *const HeightInput,
) -> *mut HeightVector {
   let heights = HEIGHTS.wait();
   // SAFETY: forwards the native vector return slot and iterator inputs unchanged.
   let result = unsafe { (heights.collect)(out, input) };
   if result == out
      && !out.is_null()
      && !input.is_null()
      && out.is_aligned()
      && input.is_aligned()
   {
      // SAFETY: the collector has initialized the output, and the iterator still borrows
      // its native model slices. Phoenix has yet to hand this vector to the viewport.
      unsafe { add_row_heights(&heights.located, &mut *out, &*input) };
   }
   result
}

#[expect(
   clippy::significant_drop_tightening,
   reason = "the registry stays borrowed for the whole collection"
)]
unsafe fn add_row_heights(
   found: &channel::ChannelListHeights,
   out: &mut HeightVector,
   input: &HeightInput,
) {
   let mut guard = REGISTRY.lock().unwrap_or_else(PoisonError::into_inner);
   let Some(registry) = guard.as_mut().filter(|registry| !registry.rows.is_empty()) else {
      return;
   };
   let item_bytes = input.items_end.addr().saturating_sub(input.items.addr());
   if input.items.is_null()
      || input.channels.is_null()
      || out.entries.is_null()
      || !input.channels.is_aligned()
      || !out.entries.is_aligned()
      || out.len == 0
      || out.len > out.capacity
      || input.end > 65_536
      || input.end > item_bytes / 24
      || input.end.checked_sub(input.start) != Some(out.len)
   {
      return;
   }
   // SAFETY: the iterator's channel vector and computed height entries are live until
   // the native caller applies them. There is one entry for each item in the iterator range.
   let channels = unsafe { &*input.channels };
   let entries = unsafe { std::slice::from_raw_parts_mut(out.entries, out.len) };
   let mut samples = [None; Kind::COUNT];
   let mut channels_by_index = Vec::new();
   let mut visible = BTreeMap::new();
   for (index, entry) in entries.iter().enumerate() {
      // SAFETY: the checked iterator range fits inside the native item slice.
      let item = unsafe { input.items.add((input.start + index) * 24) };
      let kind = if unsafe { item.read() } == found.category_tag {
         Kind::Category
      } else if let Some((id, kind)) = unsafe { item_channel(found, channels.data, channels.len, item) } {
         visible.insert(id, kind);
         channels_by_index.push((index, id));
         kind
      } else {
         continue;
      };
      if entry.tag == 0 && (1..=512).contains(&entry.quarters) {
         let sample = &mut samples[kind as usize];
         // An item with padding or attachments must not size every placeholder of its kind.
         *sample = Some(sample.map_or(entry.quarters, |old: u32| old.min(entry.quarters)));
      }
   }
   let resolved = resolve_owners(&registry.plugins, &visible);
   for (index, id) in channels_by_index {
      if let Some(rows) = resolved.get(&id)
         && let Some(metrics) = reserve_height(&mut entries[index], rows, samples)
      {
         registry.measured.insert(id, Arc::new(MeasuredRows { rows: rows.clone(), metrics }));
         if !SIZED.swap(true, Ordering::Relaxed) {
            log::info!("channel sidebar rows: sized rows during native list collection");
         }
      } else {
         registry.measured.remove(&id);
      }
   }
}

fn reserve_height(
   entry: &mut HeightEntry,
   rows: &Rows,
   samples: [Option<u32>; Kind::COUNT],
) -> Option<Metrics> {
   if entry.tag != 0 || !(1..=512).contains(&entry.quarters) {
      return None;
   }
   let metrics = Metrics {
      anchor: entry.quarters,
      kinds: sidebar_kinds().map(|kind| samples[kind as usize]
         .or_else(|| samples[kind.fallback() as usize])
         .unwrap_or(entry.quarters)),
   };
   entry.quarters = entry.quarters.checked_add(rows.height(metrics))?;
   Some(metrics)
}

const unsafe fn item_channel(
   found: &channel::ChannelListHeights,
   channels: *const u8,
   count: usize,
   item: *const u8,
) -> Option<(u64, Kind)> {
   if item.is_null() || channels.is_null() || count > 65_536 {
      return None;
   }
   // SAFETY: both callers have live model records and item references. The locator
   // verified the lookup and the offsets of the channel id and type.
   unsafe {
      if !matches!(item.read(), 5 | 6) {
         return None;
      }
      let index = item.add(8).cast::<usize>().read_unaligned();
      if index >= count {
         return None;
      }
      let record = channels.add(index * 216);
      let id = record.add(found.channel_id).cast::<u64>().read_unaligned();
      let ty = record.add(found.channel_type).cast::<u16>().read_unaligned();
      Some((id, Kind::from_channel_type(ty)))
   }
}

#[expect(
   clippy::cast_precision_loss,
   reason = "row heights stay far below f32's exact integer range"
)]
unsafe extern "C" fn rendered_row_size(item: *const u8, model: *const u8) -> f32 {
   let heights = HEIGHTS.wait();
   // SAFETY: forwards the original native argument.
   let original = unsafe { (heights.row_size)(item) };
   if model.is_null() || !has_measured_rows() { return original; }
   let found = &heights.located;
   // SAFETY: the locator supplies the live model register, plus its channel pointer and count.
   let (channels, count) = unsafe {
      (
         model.add(found.channels).cast::<*const u8>().read_unaligned(),
         model.add(found.channels + 8).cast::<usize>().read_unaligned(),
      )
   };
   // SAFETY: the original row size call received an item from this model.
   let extra = unsafe { item_channel(found, channels, count, item) }
      .and_then(|(id, _)| measured_rows(id))
      .map_or(0, |entry| entry.rows.height(entry.metrics));
   original + extra as f32 / 4.0
}

unsafe extern "C" fn build_row(
   out: *mut RawDiv,
   inputs: *mut c_void,
   window: *mut c_void,
   context: *mut c_void,
) -> *mut RawDiv {
   ROW.set(0);
   let prev = BUILDING.replace(has_measured_rows());
   // SAFETY: passes the original row builder's four arguments unchanged.
   let built = unsafe { BUILDER.wait()(out, inputs, window, context) };
   BUILDING.set(prev);
   built
}

#[expect(
   clippy::cast_precision_loss,
   reason = "row heights stay far below f32's exact integer range"
)]
unsafe extern "C" fn convert_row(out: *mut RawAnyElement, div: *mut RawDiv) -> *mut RawAnyElement {
   // SAFETY: passes the conversion's arguments unchanged, with the original return slot.
   let element = unsafe { CONVERTER.wait()(out, div) };
   let channel = ROW.replace(0);
   if channel != 0 && !element.is_null()
      && let Some(entry) = measured_rows(channel)
   {
      let rows = &entry.rows;
      let metrics = entry.metrics;
      let pieces = ROW_PIECES.get_or_init(|| sidebar_kinds().map(channel_pieces));
      let mut rendered: Vec<gpui::RowRender> = Vec::new();
      let mut before = 0;
      for row in &rows.before {
         rendered.push(gpui::RowRender {
            pieces: pieces[row.kind as usize].clone(),
            avatar: None,
            user: None,
            category: row.kind == Kind::Category,
            height: row_height(row, metrics),
         });
         before += 1;
         for person in &row.people {
            rendered.push(gpui::RowRender {
               pieces: person_pieces(person),
               avatar: person.avatar.clone(),
               user: Some(person.user),
               category: false,
               height: row_height(row, metrics),
            });
         }
         before += row.people.len();
      }
      for row in &rows.after {
         rendered.push(gpui::RowRender {
            pieces: pieces[row.kind as usize].clone(),
            avatar: None,
            user: None,
            category: row.kind == Kind::Category,
            height: row_height(row, metrics),
         });
         for person in &row.people {
            rendered.push(gpui::RowRender {
               pieces: person_pieces(person),
               avatar: person.avatar.clone(),
               user: Some(person.user),
               category: false,
               height: row_height(row, metrics),
            });
         }
      }
      // SAFETY: `element` is the live element this conversion just produced
      // for GPUI, and this detour exclusively owns its return slot.
      unsafe {
         gpui::wrap_with_channel_rows(
            element,
            channel,
            &rendered,
            before,
            metrics.anchor as f32 / 4.0,
         );
      }
   }
   element
}

const fn sidebar_kinds() -> [Kind; Kind::COUNT] {
   [Kind::Text, Kind::Voice, Kind::Stage, Kind::Announcement, Kind::Forum, Kind::Media, Kind::Category]
}

#[expect(
   clippy::cast_precision_loss,
   reason = "row heights stay far below f32's exact integer range"
)]
fn row_height(row: &Row, metrics: Metrics) -> f32 {
   let height = metrics.kinds[row.kind as usize] as f32 / 4.0;
   if row.kind == Kind::Category {
      height
   } else {
      (height - 2.0).max(1.0)
   }
}

fn channel_pieces(kind: Kind) -> Vec<Piece> {
   let mut pieces = Vec::with_capacity(2);
   if let Some(path) = kind.icon() {
      pieces.push(Piece {
         text: String::new(), color: None,
         icons: vec![Icon { frames: [path].into(), frame_ms: 1, color: None }],
      });
   }
   pieces.push(Piece { text: "No Access".to_owned(), color: None, icons: Vec::new() });
   pieces
}

fn person_pieces(person: &Person) -> Vec<Piece> {
   // Native voice member names use the live `channels-default` token, like
   // channel names, not `text-default`.
   let color = Some(crate::mana_theme::color_to_argb(
      crate::mana_theme::sunbird_palette().channel_text,
   ));
   let mut pieces = Vec::with_capacity(2);
   // The avatar is drawn from `RowRender.avatar`; the generic icon only stands
   // in for a member whose profile has not resolved yet.
   if person.avatar.is_none()
      && let Some(icon) = user_icon()
   {
      pieces.push(Piece { text: String::new(), color, icons: vec![icon] });
   }
   pieces.push(Piece {
      text: person.name.clone(),
      color,
      icons: Vec::new(),
   });
   pieces
}

fn user_icon() -> Option<Icon> {
   static USER: OnceLock<Option<Icon>> = OnceLock::new();
   USER.get_or_init(|| {
      crate::icons::register(USER_ICON_SVG).map(|path| Icon { frames: [path].into(), frame_ms: 1, color: None })
   }).clone()
}

const USER_ICON_SVG: &str = "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 24 24\"><path fill=\"currentColor\" d=\"M12 12c2.76 0 5-2.24 5-5s-2.24-5-5-5-5 2.24-5 5 2.24 5 5 5zm0 2c-3.34 0-10 1.67-10 5v3h20v-3c0-3.33-6.66-5-10-5z\"/></svg>";

#[cfg(test)]
mod tests {
   use std::collections::BTreeMap;

   use super::{
      Anchors,
      HeightEntry,
      Kind,
      MAX_ROWS,
      Person,
      Row,
      Rows,
      reserve_height,
      resolve_owners,
      resolve_rows,
   };

   /// A call member with no resolved avatar, for the row-shape tests.
   fn person(user: u64, name: &str) -> Person {
      Person { user, name: name.to_owned(), avatar: None }
   }

   #[test]
   fn preserves_native_voice_groups_at_primary_and_fallback_anchors() {
      let rows = Anchors::from([(1, Rows {
         before: vec![Row { kind: Kind::Category, people: Vec::new() }],
         after: vec![Row { kind: Kind::Forum, people: Vec::new() }],
         fallback: vec![2],
      })]);
      for (anchor, kind) in [(1, Kind::Voice), (2, Kind::Stage)] {
         let resolved = resolve_rows(&rows, &BTreeMap::from([(anchor, kind)]));
         assert_eq!(
            resolved[&anchor].before.iter().map(|row| row.kind).collect::<Vec<_>>(),
            [Kind::Category, Kind::Forum]
         );
         assert_eq!(resolved[&anchor].after, Vec::new());
      }
      let resolved = resolve_rows(&rows, &BTreeMap::from([(1, Kind::Text), (2, Kind::Voice)]));
      assert_eq!(
         resolved[&1].before.iter().map(|row| row.kind).collect::<Vec<_>>(),
         [Kind::Category]
      );
      assert_eq!(
         resolved[&1].after.iter().map(|row| row.kind).collect::<Vec<_>>(),
         [Kind::Forum]
      );
   }

   #[test]
   fn reserves_native_vector_height_with_the_same_metrics_used_to_render() {
      let rows = Rows {
         before: vec![Row { kind: Kind::Category, people: Vec::new() }],
         after: vec![Row { kind: Kind::Stage, people: Vec::new() }],
         fallback: vec![],
      };
      let mut samples = [None; Kind::COUNT];
      samples[Kind::Category as usize] = Some(160);
      samples[Kind::Voice as usize] = Some(132);
      let mut entry = HeightEntry { _key: 9, tag: 0, quarters: 128, _flags: 0 };
      let metrics = reserve_height(&mut entry, &rows, samples).unwrap();
      assert_eq!(metrics.anchor, 128);
      assert_eq!(entry.quarters, metrics.anchor + rows.height(metrics));
      assert_eq!(entry.quarters, 420);
      entry.tag = 1;
      assert!(reserve_height(&mut entry, &rows, samples).is_none());
      assert_eq!(entry.quarters, 420);
   }

   #[test]
   fn keeps_each_masked_voice_rows_participants_through_resolution() {
      let rows = Anchors::from([(1, Rows {
         before: vec![Row { kind: Kind::Text, people: vec![person(7, "seven")] }],
         after: vec![
            Row { kind: Kind::Voice, people: vec![person(8, "eight"), person(9, "nine")] },
            Row { kind: Kind::Voice, people: vec![person(10, "ten")] },
         ],
         fallback: vec![],
      })]);
      let resolved = resolve_rows(&rows, &BTreeMap::from([(1, Kind::Voice)]));
      let entry = &resolved[&1];
      assert_eq!(
         entry.before.iter().map(|row| row.kind).collect::<Vec<_>>(),
         [Kind::Text, Kind::Voice, Kind::Voice]
      );
      assert_eq!(entry.before[1].people, vec![person(8, "eight"), person(9, "nine")]);
      assert_eq!(entry.before[2].people, vec![person(10, "ten")]);
      assert_eq!(entry.after, Vec::new());
   }

   #[test]
   fn counts_participant_rows_in_the_reserved_height() {
      let rows = Rows {
         before: vec![Row {
            kind: Kind::Voice,
            people: vec![person(1, ""), person(2, "")],
         }],
         after: vec![],
         fallback: vec![],
      };
      let mut samples = [None; Kind::COUNT];
      samples[Kind::Voice as usize] = Some(132);
      let mut entry = HeightEntry { _key: 1, tag: 0, quarters: 128, _flags: 0 };
      reserve_height(&mut entry, &rows, samples).unwrap();
      assert_eq!(entry.quarters, 128 + 132 * 3);
   }

   #[test]
   fn resolves_each_plugin_against_its_own_fallback() {
      let plugins = BTreeMap::from([
         ("a".to_owned(), Anchors::from([(7, Rows {
            before: vec![Row { kind: Kind::Text, people: Vec::new() }],
            after: vec![],
            fallback: vec![1],
         })])),
         ("b".to_owned(), Anchors::from([(7, Rows {
            before: vec![Row { kind: Kind::Forum, people: Vec::new() }],
            after: vec![],
            fallback: vec![2],
         })])),
      ]);
      let visible = BTreeMap::from([(1, Kind::Voice), (2, Kind::Stage)]);
      let resolved = resolve_owners(&plugins, &visible);
      assert_eq!(
         resolved[&1].before.iter().map(|row| row.kind).collect::<Vec<_>>(),
         [Kind::Text]
      );
      assert_eq!(
         resolved[&2].before.iter().map(|row| row.kind).collect::<Vec<_>>(),
         [Kind::Forum]
      );
      assert!(!resolved.contains_key(&7));
   }

   #[test]
   fn caps_the_rows_merged_at_one_anchor() {
      let mut rows = Rows {
         before: vec![Row { kind: Kind::Text, people: Vec::new() }; MAX_ROWS],
         after: vec![Row { kind: Kind::Voice, people: Vec::new() }; MAX_ROWS],
         fallback: vec![],
      };
      rows.cap();
      assert_eq!(rows.len(), MAX_ROWS);
      assert_eq!(rows.before.len(), MAX_ROWS);
      assert_eq!(rows.after, Vec::new());
   }
}
