//! Native GPUI message accessories (`phoenix.ui.addMessageAccessory`) for
//! Desktop Phoenix. A detour on `MessageRow::render` wraps the rendered row in
//! a `Div` with the plugins' lines underneath and an optional tinted accent
//! bar, and a detour on the body builder recolors the body text for a tint.

use std::{
   collections::HashSet,
   ffi::c_void,
   ptr,
   sync::{
      Condvar,
      LazyLock,
      Mutex,
      OnceLock,
      PoisonError,
      RwLock,
      atomic::{
         AtomicBool,
         AtomicU64,
         AtomicUsize,
         Ordering,
      },
      mpsc,
   },
   time::{
      Duration,
      Instant,
   },
};

use phoenix_hook::image::Image;
use phoenix_runtime::js::Engine;
use phoenix_runtime::{
   Decoration,
   Glyph,
   Piece,
   Rendered,
};
use phoenix_sigs::locate::{
   message,
   settings,
};

use crate::{
   cache::{
      BoundedCache,
      batch,
   },
   double_click,
   gpui::{
      self,
      RawAnyElement,
   },
};

/// Offset of the pending/sending message text color inside `RowColors`
/// (verified at `0x14a741c1f`: `mov edx, [r12 + 0x34]`).
const ROW_COLORS_MUTED_DELTA: usize = 0x34;

/// Three arguments before build 2383, six from it and nine, the return slot
/// first, from 2.0.100825 ([`settings::DeleteIds`]). Passing nine to older
/// builds only hands them registers and stack slots they never read, and the
/// return value goes back whole, a `bool` or the return slot.
type OptimisticDeleteFn = unsafe extern "C" fn(
   a0: u64,
   a1: u64,
   a2: u64,
   a3: u64,
   a4: u64,
   a5: u64,
   a6: u64,
   a7: u64,
   a8: u64,
) -> u64;

/// Six arguments up to build 2383, which adds a seventh. Passing it to older
/// builds only hands them a stack slot they never read.
type BuildMessageBodyFn = unsafe extern "C" fn(
   msg: *const c_void,
   config: *mut c_void,
   a2: u64,
   a3: u64,
   s0: u64,
   s1: u64,
   s2: u64,
) -> *mut c_void;

type RenderRowFn = unsafe extern "C" fn(
   sret: *mut RawAnyElement,
   row: *const c_void,
   a2: usize,
   a3: usize,
   s0: usize,
   s1: usize,
   s2: usize,
   s3: usize,
   s4: usize,
   s5: usize,
   s6: usize,
   #[cfg(not(windows))] f0: f32,
) -> *mut RawAnyElement;

/// A clickable inline action link drawn beside a message accessory line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccessoryAction {
   pub id:    u64,
   pub label: String,
   pub color: Option<u32>,
}

/// One rendered plugin message accessory line for Desktop GPUI.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RenderedAccessory {
   pub priority:     i32,
   pub text:         String,
   pub color:        Option<u32>,
   pub tint:         Option<u32>,
   /// Discord's own SVG icons with their colors, drawn in place of `text`
   /// where icons can be drawn.
   pub icons:        Vec<gpui::Icon>,
   /// Clickable inline action links drawn beside `text`.
   pub actions:      Vec<AccessoryAction>,
   /// Optional render-time body text override (hovering the row for 150 ms
   /// peeks the original Discord message without mutating the store).
   pub replace_text: Option<String>,
   /// Pulses the message body text opacity while async work is in flight.
   pub pending:      bool,
   /// Where in a channel row it draws.
   pub side:         Side,
   /// From a `message-header` decorator: drawn after the author's name where
   /// the message has a header, under its content where it has none.
   pub header:       bool,
}

/// Where a channel decoration draws in its row.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Side {
   /// Before the channel's name, the default.
   #[default]
   Start,
   /// At the row's left edge, before the channel's type icon, from
   /// `side: "leading"`.
   Leading,
   /// At the row's right end, from `side: "end"`.
   End,
}

impl RenderedAccessory {
   /// What a wasm decorator drew, with its icons registered for drawing.
   pub fn from_wasm(rendered: &Rendered, side: Side) -> Self {
      Self {
         priority: rendered.priority,
         text: rendered.text(),
         color: rendered.color(),
         tint: rendered.tint,
         icons: rendered.icons().take(8).filter_map(icon_of).collect(),
         actions: Vec::new(),
         replace_text: None,
         pending: false,
         side,
         header: false,
      }
   }

   /// One piece of what a wasm decorator drew, with its icons registered.
   pub fn piece_of(piece: &Piece) -> gpui::Piece {
      gpui::Piece {
         text:  piece.text.clone(),
         color: piece.color,
         icons: piece.icons.iter().take(8).filter_map(icon_of).collect(),
      }
   }

   pub fn piece(&self) -> gpui::Piece {
      gpui::Piece {
         text:  self.text.clone(),
         color: self.color,
         icons: self.icons.clone(),
      }
   }
}

/// `glyph`'s frames registered for drawing, or `None` when none is drawable.
fn icon_of(glyph: &Glyph) -> Option<gpui::Icon> {
   /// Frames an animated icon keeps, so one plugin cannot fill the icon store.
   const MAX_FRAMES: usize = 60;
   let frames = glyph
      .frames
      .iter()
      .take(MAX_FRAMES)
      .map(|svg| crate::icons::register(svg))
      .collect::<Option<std::sync::Arc<[_]>>>()
      .filter(|frames| !frames.is_empty())?;
   // A wasm glyph's `uri` stays undrawn: nothing here knows the plugin's
   // permissions to check it against.
   Some(gpui::Icon {
      frames,
      frame_ms: glyph.frame_ms.clamp(16, 10_000),
      color: glyph.color,
      uri: None,
      radius: 0,
   })
}

#[derive(PartialEq, Eq)]
enum CacheEntry {
   Pending,
   /// What JS plugins drew, shown while the worker asks wasm decorators.
   Partial(Vec<RenderedAccessory>),
   Ready(Vec<RenderedAccessory>),
}

static ORIG_RENDER_ROW: OnceLock<RenderRowFn> = OnceLock::new();
static RENDER_ARGS: OnceLock<phoenix_sigs::locate::gpui::RenderArgs> = OnceLock::new();
static ORIG_BUILD_BODY: OnceLock<BuildMessageBodyFn> = OnceLock::new();
static ORIG_OPT_DELETE: [OnceLock<(OptimisticDeleteFn, settings::DeleteIds)>; MAX_DELETES] =
   [const { OnceLock::new() }; MAX_DELETES];
static MSG_ID_OFFSET: AtomicUsize = AtomicUsize::new(0);
/// `[row + ROW_RC] + ROW_VALUE` is the row's live `Message`.
static ROW_RC: AtomicUsize = AtomicUsize::new(0);
static ROW_VALUE: AtomicUsize = AtomicUsize::new(0);
static BODY_MSG_ID_OFFSET: AtomicUsize = AtomicUsize::new(0);
static ROW_COLORS_OFFSET: AtomicUsize = AtomicUsize::new(0);
/// Whether the hooked render returns an `AnyElement` that rows may be wrapped
/// in. Wrapping any other element corrupts it
/// ([`phoenix_sigs::locate::message::MessageRow::any_element`]).
static WRAPS_ROWS: AtomicBool = AtomicBool::new(false);

fn wraps_rows(row: &phoenix_sigs::locate::message::MessageRow) -> bool {
   if !row.any_element {
      log::warn!(
         "desktop accessories: this build's row render returns no AnyElement, so rows get no \
          accessories or double clicks"
      );
   }
   row.any_element
}
/// JS plugins' `addMessageAccessory` registrations.
static ACTIVE_COUNT: AtomicUsize = AtomicUsize::new(0);

/// Whether any plugin draws message accessories.
pub fn active() -> bool {
   ACTIVE_COUNT.load(Ordering::Relaxed) > 0 || wasm_active()
}

fn wasm_active() -> bool {
   phoenix_runtime::wasm_decorates(Decoration::MessageContent)
      || phoenix_runtime::wasm_decorates(Decoration::MessageHeader)
}

/// Forgets what was drawn for `message_id`, or for every message, so wasm
/// decorators are asked again.
pub fn redecorate(message_id: Option<u64>) {
   if active() {
      ensure_worker();
   }
   if let Ok(mut map) = CACHE.write() {
      if let Some(id) = message_id {
         if let Some(removed) = map.remove(id) {
            note_action_msg_removed(id, &removed);
         }
      } else {
         map.clear();
         note_action_cache_clear();
      }
   }
   redraw();
}
static CACHE: LazyLock<RwLock<BoundedCache<CacheEntry>>> =
   LazyLock::new(|| RwLock::new(BoundedCache::new(MAX_CACHE_ENTRIES)));
static WORKER_TX: OnceLock<mpsc::Sender<u64>> = OnceLock::new();
static ACTION_CLEAR_EPOCH: AtomicU64 = AtomicU64::new(0);
static ACTION_OVERFLOW: AtomicBool = AtomicBool::new(false);
static EVICTED_ACTION_MSGS: LazyLock<Mutex<HashSet<u64>>> =
   LazyLock::new(|| Mutex::new(HashSet::new()));

fn entry_has_actions(entry: &CacheEntry) -> bool {
   matches!(
      entry,
      CacheEntry::Ready(items) | CacheEntry::Partial(items)
         if items.iter().any(|item| !item.actions.is_empty())
   )
}

fn note_action_cache_clear() {
   ACTION_CLEAR_EPOCH.fetch_add(1, Ordering::AcqRel);
   ACTION_OVERFLOW.store(false, Ordering::Release);
   EVICTED_ACTION_MSGS
      .lock()
      .unwrap_or_else(PoisonError::into_inner)
      .clear();
}

fn note_action_msg_removed(message_id: u64, entry: &CacheEntry) {
   if !entry_has_actions(entry) {
      return;
   }
   let mut set = EVICTED_ACTION_MSGS
      .lock()
      .unwrap_or_else(PoisonError::into_inner);
   if ACTION_OVERFLOW.load(Ordering::Acquire) {
      return;
   }
   if set.len() >= MAX_CACHE_ENTRIES && !set.contains(&message_id) {
      set.clear();
      ACTION_OVERFLOW.store(true, Ordering::Release);
   } else {
      set.insert(message_id);
   }
}

/// Returns `(clear_epoch, overflowed, removed_message_ids)` so the JS registry
/// can prune accessory action callbacks whose cache entries were cleared or
/// evicted without unbounded growth.
pub fn take_stale_action_state() -> (u64, bool, HashSet<u64>) {
   let epoch = ACTION_CLEAR_EPOCH.load(Ordering::Acquire);
   let overflowed = ACTION_OVERFLOW.swap(false, Ordering::AcqRel);
   let removed = std::mem::take(
      &mut *EVICTED_ACTION_MSGS
         .lock()
         .unwrap_or_else(PoisonError::into_inner),
   );
   (epoch, overflowed, removed)
}

/// Drops entries from `actions` that are no longer referenced by any live
/// cached accessory. When `check_all` is false, only messages in `removed`
/// are checked against `CACHE`.
pub fn prune_cached_actions<T>(
   actions: &mut std::collections::HashMap<u64, T>,
   removed: &HashSet<u64>,
   check_all: bool,
   msg_id: impl Fn(&T) -> u64,
) {
   if !check_all && removed.is_empty() {
      return;
   }
   let Ok(map) = CACHE.read() else {
      return;
   };
   actions.retain(|&action_id, entry| {
      let mid = msg_id(entry);
      if !check_all && !removed.contains(&mid) {
         return true;
      }
      matches!(
         map.get(mid),
         Some(CacheEntry::Ready(items) | CacheEntry::Partial(items))
            if items
               .iter()
               .any(|item| item.actions.iter().any(|action| action.id == action_id))
      )
   });
}

const MAX_CACHE_ENTRIES: usize = 8192;

pub fn set_active_count(count: usize) {
   ACTIVE_COUNT.store(count, Ordering::Release);
   if count > 0 {
      ensure_worker();
   }
}

pub fn clear_cache() {
   SLOW.store(false, Ordering::Relaxed);
   if let Ok(mut map) = CACHE.write() {
      map.clear();
   }
   note_action_cache_clear();
}

/// An explicit update supersedes the previous render and its promises.
pub fn begin_render(message_id: u64) -> Option<u64> {
   let mut map = CACHE.write().ok()?;
   let (replaced, evicted) = map.insert_evicting(message_id, CacheEntry::Pending);
   if let Some(old) = replaced {
      note_action_msg_removed(message_id, &old);
   }
   if let Some((evicted_id, old)) = evicted {
      note_action_msg_removed(evicted_id, &old);
   }
   map.revision(message_id)
}

/// Keep the synchronous result only if no promise already completed this
/// render. JS results wait as `Partial` for the worker while wasm decorators
/// are active, which adds the wasm results to them.
fn publish(message_id: u64, items: Vec<RenderedAccessory>, revision: u64) -> bool {
   let wasm_after = wasm_active();
   let changed = CACHE.write().is_ok_and(|mut map| {
      if !matches!(map.get(message_id), Some(CacheEntry::Pending)) {
         return false;
      }
      let entry = settled(items, wasm_after);
      let previous = map.replace_at(message_id, revision, entry);
      previous.is_some_and(|old| Some(&old) != map.get(message_id))
   });
   if changed && wasm_after {
      let _ = ensure_worker().send(message_id);
   }
   changed
}

fn settled(mut items: Vec<RenderedAccessory>, wasm_after: bool) -> CacheEntry {
   items.sort_by_key(|a| a.priority);
   if wasm_after { CacheEntry::Partial(items) } else { CacheEntry::Ready(items) }
}

pub fn set_rendered(message_id: u64, items: Vec<RenderedAccessory>, revision: u64) -> bool {
   let any_replace = items
      .iter()
      .any(|item| item.replace_text.as_deref().is_some_and(|s| !s.is_empty()));
   let changed = publish(message_id, items, revision);
   if changed {
      if any_replace {
         maybe_wake_peek_for(message_id);
      }
      redraw();
   }
   changed
}

pub fn is_current(message_id: u64, revision: u64) -> bool {
   CACHE
      .read()
      .is_ok_and(|map| map.revision(message_id) == Some(revision))
}

/// Result of [`add_resolved`], distinguishing whether the resolved item was
/// committed and whether the synchronous fallback items were consumed.
#[derive(Clone, Copy, Debug)]
pub struct ResolveOutcome {
   pub committed: bool,
   pub used_sync: bool,
}

/// Adds what a promise resolved to beside what this render already shows, so
/// each async accessory keeps its result. `sync` runs only while the render's
/// own results are still out, and outside the lock, since it calls plugins.
/// Late promises cannot restore an evicted, cleared or superseded entry.
pub fn add_resolved(
   message_id: u64,
   item: RenderedAccessory,
   revision: u64,
   sync: impl FnOnce() -> Vec<RenderedAccessory>,
) -> ResolveOutcome {
   let pending = CACHE
      .read()
      .is_ok_and(|map| matches!(map.get(message_id), Some(CacheEntry::Pending)));
   let sync = if pending { sync() } else { Vec::new() };
   let wasm_after = pending && wasm_active();
   let item_replace = item
      .replace_text
      .as_deref()
      .is_some_and(|s| !s.is_empty())
      || sync
         .iter()
         .any(|s| s.replace_text.as_deref().is_some_and(|t| !t.is_empty()));
   let outcome = CACHE.write().map_or(
      ResolveOutcome {
         committed: false,
         used_sync: false,
      },
      |mut map| {
         let (mut items, partial, used_sync) = match map.get(message_id) {
            Some(CacheEntry::Ready(items)) => (items.clone(), false, false),
            Some(CacheEntry::Partial(items)) => (items.clone(), true, false),
            Some(CacheEntry::Pending) => (sync, wasm_after, true),
            None => {
               return ResolveOutcome {
                  committed: false,
                  used_sync: false,
               };
            },
         };
         items.push(item);
         let committed = map
            .replace_at(message_id, revision, settled(items, partial))
            .is_some();
         ResolveOutcome {
            committed,
            used_sync: committed && used_sync,
         }
      },
   );
   if outcome.committed && outcome.used_sync && wasm_after {
      let _ = ensure_worker().send(message_id);
   }
   if outcome.committed {
      if item_replace {
         maybe_wake_peek_for(message_id);
      }
      redraw();
   }
   outcome
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CompleteOutcome {
   Rejected,
   WasmOnly,
   WithJs,
}

/// Settles a `Pending` or `Partial` entry with what the worker drew. If JS
/// already published `Partial` while the worker ran, merges only `wasm_items`
/// so stale worker JS results and action IDs are discarded.
fn complete(
   message_id: u64,
   js_items: Option<Vec<RenderedAccessory>>,
   wasm_items: Vec<RenderedAccessory>,
   revision: u64,
) -> CompleteOutcome {
   CACHE.write().map_or(CompleteOutcome::Rejected, |mut map| {
      let (items, with_js) = match map.get(message_id) {
         Some(CacheEntry::Pending) => {
            let mut combined = js_items.unwrap_or_default();
            combined.extend(wasm_items);
            (combined, true)
         },
         Some(CacheEntry::Partial(js)) => {
            let mut combined = js.clone();
            combined.extend(wasm_items);
            (combined, false)
         },
         _ => return CompleteOutcome::Rejected,
      };
      let previous = map.replace_at(message_id, revision, settled(items, false));
      if previous.is_some_and(|old| Some(&old) != map.get(message_id)) {
         if with_js {
            CompleteOutcome::WithJs
         } else {
            CompleteOutcome::WasmOnly
         }
      } else {
         CompleteOutcome::Rejected
      }
   })
}

fn ensure_worker() -> &'static mpsc::Sender<u64> {
   WORKER_TX.get_or_init(|| {
      let (tx, rx) = mpsc::channel::<u64>();
      let _ = std::thread::Builder::new()
         .name("sunbird-msg-acc".to_owned())
         .spawn(move || {
            while let Ok(id) = rx.recv() {
               let mut any_visible = false;
               for mid in batch(id, &rx) {
                  if !active() {
                     break;
                  }
                  let Some((revision, partial)) = CACHE.read().ok().and_then(|map| {
                     let partial = match map.get(mid)? {
                        CacheEntry::Pending => false,
                        CacheEntry::Partial(_) => true,
                        CacheEntry::Ready(_) => return None,
                     };
                     Some((map.revision(mid)?, partial))
                  }) else {
                     continue;
                  };
                  let mut wasm_items = Vec::new();
                  for decoration in [Decoration::MessageContent, Decoration::MessageHeader] {
                     wasm_items.extend(
                        phoenix_runtime::wasm_decorate(decoration, mid)
                           .into_iter()
                           .map(|rendered| {
                              RenderedAccessory {
                                 header: decoration == Decoration::MessageHeader,
                                 ..RenderedAccessory::from_wasm(&rendered, Side::Start)
                              }
                           }),
                     );
                  }
                  let wasm_non_empty = !wasm_items.is_empty();
                  if partial {
                     if complete(mid, None, wasm_items, revision) != CompleteOutcome::Rejected {
                        any_visible |= wasm_non_empty;
                     }
                     continue;
                  }
                  if let Some(engine) = phoenix_runtime::engine() {
                     crate::js::ui::render_accessories_committed(
                        &engine,
                        mid,
                        revision,
                        |js_items| {
                           let js_non_empty = !js_items.is_empty();
                           let any_replace = js_items
                              .iter()
                              .any(|item| item.replace_text.as_deref().is_some_and(|s| !s.is_empty()));
                           let outcome = complete(mid, Some(js_items), wasm_items, revision);
                           if outcome == CompleteOutcome::WithJs {
                              if any_replace {
                                 maybe_wake_peek_for(mid);
                              }
                              any_visible |= js_non_empty || wasm_non_empty;
                              true
                           } else {
                              if outcome == CompleteOutcome::WasmOnly {
                                 any_visible |= wasm_non_empty;
                              }
                              false
                           }
                        },
                     );
                  } else if complete(mid, None, wasm_items, revision) != CompleteOutcome::Rejected {
                     any_visible |= wasm_non_empty;
                  }
               }
               if any_visible {
                  redraw();
               }
            }
         });
      tx
   })
}

fn lookup_cached(message_id: u64, render: RenderContext) -> Option<Vec<RenderedAccessory>> {
   let in_header = crate::headers::has_header(message_id);
   let cached = || {
      let items = match CACHE.read().ok()?.get(message_id)? {
         CacheEntry::Ready(items) | CacheEntry::Partial(items) => items
            .iter()
            .filter(|item| !(in_header && item.header))
            .cloned()
            .collect::<Vec<_>>(),
         CacheEntry::Pending => return None,
      };
      (!items.is_empty()).then_some(items)
   };
   if CACHE.read().is_ok_and(|map| map.contains_key(message_id)) {
      return cached();
   }
   let revision = CACHE.write().ok().and_then(|mut map| {
      if map.contains_key(message_id) {
         return None;
      }
      if let (_, Some((evicted_id, old))) = map.insert_evicting(message_id, CacheEntry::Pending) {
         note_action_msg_removed(evicted_id, &old);
      }
      map.revision(message_id)
   })?;
   let Some(()) = render_now(&SLOW, |engine| {
      crate::js::ui::render_accessories_committed(engine, message_id, revision, |items| {
         // The body's tint, pending pulse, and text swap were read earlier in
         // this render, so any of them needs another frame right away.
         let any_replace = items
            .iter()
            .any(|item| item.replace_text.as_deref().is_some_and(|s| !s.is_empty()));
         let needs_body_redraw = items
            .iter()
            .any(|item| item.tint.is_some() || item.pending || item.replace_text.is_some());
         if publish(message_id, items, revision) {
            if any_replace {
               maybe_wake_peek_for(message_id);
            }
            if needs_body_redraw {
               render.redraw_tint();
            }
            true
         } else {
            false
         }
      });
   }) else {
      let _ = ensure_worker().send(message_id);
      return None;
   };
   cached()
}

/// Whether message accessories took too long to render inline.
static SLOW: AtomicBool = AtomicBool::new(false);

/// Runs `render` on the calling render thread when the plugin engine is free,
/// so the first frame shows what it draws without a forced redraw. `None`
/// leaves it to a worker: when another thread holds the engine, or for good
/// once one render takes over [`INLINE_BUDGET`] (until the plugins change).
pub fn render_now<T>(slow: &AtomicBool, render: impl FnOnce(&Engine) -> T) -> Option<T> {
   if slow.load(Ordering::Relaxed) {
      return None;
   }
   let engine = phoenix_runtime::try_engine()?;
   let started = Instant::now();
   let out = render(&engine);
   drop(engine);
   let took = started.elapsed();
   if took > INLINE_BUDGET && !slow.swap(true, Ordering::Relaxed) {
      log::warn!("desktop decorations: a render took {took:?}, rendering off the UI thread");
   }
   Some(out)
}

/// What one inline render may cost Discord's frame before renders move to
/// workers.
const INLINE_BUDGET: Duration = Duration::from_millis(2);

/// What `message-header` decorators drew for `message_id`, for its header.
pub fn header_items(message_id: u64) -> Vec<RenderedAccessory> {
   match CACHE.read().ok().as_deref().and_then(|map| map.get(message_id)) {
      Some(CacheEntry::Ready(items) | CacheEntry::Partial(items)) => {
         items.iter().filter(|item| item.header).cloned().collect()
      },
      _ => Vec::new(),
   }
}

/// Fast read-only tint lookup for the body and header detours (called inside
/// `MessageRow::render`). Cache misses are queued right afterward by
/// `render_row_detour`, which triggers a repaint.
pub fn cached_tint(message_id: u64) -> Option<u32> {
   match CACHE.read().ok()?.get(message_id)? {
      CacheEntry::Ready(items) | CacheEntry::Partial(items) => {
         items.iter().rev().find_map(|item| item.tint)
      },
      CacheEntry::Pending => None,
   }
}

/// Whether any cached accessory for `message_id` requests the pending pulse.
fn cached_pending(message_id: u64) -> bool {
   CACHE.read().is_ok_and(|map| {
      matches!(
         map.get(message_id),
         Some(CacheEntry::Ready(items) | CacheEntry::Partial(items))
            if items.iter().any(|item| item.pending)
      )
   })
}

/// The active render-time text replacement for `message_id`, if any.
fn cached_replace_text(message_id: u64) -> Option<String> {
   match CACHE.read().ok()?.get(message_id)? {
      CacheEntry::Ready(items) | CacheEntry::Partial(items) => {
         items.iter().rev().find_map(|item| {
            item.replace_text
               .as_deref()
               .filter(|text| !text.is_empty())
               .map(str::to_owned)
         })
      },
      CacheEntry::Pending => None,
   }
}

struct PulseState {
   active:     bool,
   last_frame: u64,
}

static PULSE: LazyLock<(Mutex<PulseState>, Condvar)> = LazyLock::new(|| {
   (
      Mutex::new(PulseState {
         active:     false,
         last_frame: 0,
      }),
      Condvar::new(),
   )
});
static PULSE_STARTED: OnceLock<()> = OnceLock::new();

/// Records a rendered pending message frame and wakes the idle-zero pulse
/// ticker. Serializes `last_frame` and `active` under one lock so the ticker
/// can never shut down on an obsolete timestamp while a fresh frame arrives.
fn note_pending_frame() {
   PULSE_STARTED.get_or_init(|| {
      let _ = std::thread::Builder::new()
         .name("sunbird-msg-pulse".to_owned())
         .spawn(|| {
            const FRAME_GAP: Duration = Duration::from_millis(55);
            const IDLE_AFTER_MS: u64 = 400;
            loop {
               let (lock, cvar) = &*PULSE;
               let mut state = lock.lock().unwrap_or_else(PoisonError::into_inner);
               while !state.active {
                  state = cvar.wait(state).unwrap_or_else(PoisonError::into_inner);
               }
               drop(state);
               loop {
                  std::thread::sleep(FRAME_GAP);
                  let mut state = lock.lock().unwrap_or_else(PoisonError::into_inner);
                  if gpui::now_ms().saturating_sub(state.last_frame) > IDLE_AFTER_MS {
                     state.active = false;
                     break;
                  }
                  drop(state);
                  redraw();
               }
            }
         });
   });
   let (lock, cvar) = &*PULSE;
   let mut state = lock.lock().unwrap_or_else(PoisonError::into_inner);
   state.last_frame = gpui::now_ms();
   let wake = !state.active;
   state.active = true;
   drop(state);
   if wake {
      cvar.notify_one();
   }
}

/// Scales the alpha byte of a packed `0xRRGGBBAA` color by `factor` (0.0..=1.0).
#[expect(
   clippy::cast_possible_truncation,
   clippy::cast_sign_loss,
   clippy::cast_precision_loss,
   reason = "alpha byte 0..=255 scaled by clamped 0..=1 factor"
)]
fn scale_rgba_alpha(rgba: u32, factor: f32) -> u32 {
   let a = ((rgba & 0xFF) as f32 * factor.clamp(0.0, 1.0)).round() as u32;
   (rgba & 0xFFFF_FF00) | (a & 0xFF)
}

/// Smooth 1.3 s cosine pulse across 0.42..0.92 opacity for pending messages.
#[expect(
   clippy::cast_precision_loss,
   reason = "modulo 1300 ms fits cleanly in f32"
)]
fn pending_pulse_factor() -> f32 {
   let phase = (gpui::now_ms() % 1300) as f32 / 1300.0;
   0.25_f32.mul_add((phase * std::f32::consts::TAU).cos(), 0.67)
}

/// Converts plugin ARGB (`0xAARRGGBB`, with `0x00RRGGBB` treated as opaque)
/// into Discord GPUI's packed `0xRRGGBBAA` `u32` token format.
pub const fn argb_to_rgba(argb: u32) -> u32 {
   let raw_a = (argb >> 24) & 0xFF;
   let a = if raw_a == 0 && argb != 0 { 0xFF } else { raw_a };
   ((argb & 0x00FF_FFFF) << 8) | a
}

/// Re-renders the Discord windows so changed decorations show. A forced
/// redraw rebuilds every view on Discord's main thread, and decorations land
/// in bursts (87 a second while a member list loads), so requests share one
/// redraw at most every 100 ms, the first drawn right away.
pub fn invalidate_discord_windows() {
   const GAP: Duration = Duration::from_millis(100);
   static PENDING: AtomicBool = AtomicBool::new(false);
   static WORKER: OnceLock<mpsc::Sender<()>> = OnceLock::new();
   if PENDING.swap(true, Ordering::AcqRel) {
      return;
   }
   let worker = WORKER.get_or_init(|| {
      let (tx, rx) = mpsc::channel::<()>();
      let _ = std::thread::Builder::new()
         .name("sunbird-redraw".to_owned())
         .spawn(move || {
            while rx.recv().is_ok() {
               PENDING.store(false, Ordering::Release);
               crate::modal::force_redraw();
               std::thread::sleep(GAP);
            }
         });
      tx
   });
   if worker.send(()).is_err() {
      PENDING.store(false, Ordering::Release);
      crate::modal::force_redraw();
   }
}

pub fn redraw() {
   #[cfg(any(x86_desktop, target_os = "macos"))]
   crate::redraw::invalidate_or_fallback(&[crate::redraw::Target::Messages]);
   #[cfg(not(any(x86_desktop, target_os = "macos")))]
   invalidate_discord_windows();
}

#[derive(Clone, Copy)]
struct RenderContext {
   window: *mut c_void,
   app:    *mut c_void,
}

impl RenderContext {
   /// # Safety
   ///
   /// The slots hold the arguments of the current UI-thread render.
   unsafe fn capture(args: Option<phoenix_sigs::locate::gpui::RenderArgs>, slots: &[usize]) -> Self {
      let pointer = |slot| ptr::with_exposed_provenance_mut(slots.get(slot).copied().unwrap_or(0));
      let render = Self {
         window: args.map_or(ptr::null_mut(), |args| pointer(args.window)),
         app:    args.and_then(|args| args.app).map_or(ptr::null_mut(), pointer),
      };
      #[cfg(any(x86_desktop, target_os = "macos"))]
      // SAFETY: the locator verified these arguments and this render owns them.
      unsafe {
         crate::redraw::observe_app(render.app);
         crate::redraw::capture(crate::redraw::Target::Messages, render.window);
      }
      render
   }

   fn redraw_tint(self) {
      // SAFETY: tint lookup runs during the same UI-thread render that supplied
      // these pointers, or they are null when argument decoding failed.
      if !unsafe { crate::modal::request_animation_frame(self.window, self.app) } {
         redraw();
      }
   }
}

std::thread_local! {
   /// The message the render on this thread is drawing, read by header hooks.
   static RENDERING: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// The message id currently being rendered on this thread.
pub fn current_rendering_message_id() -> u64 {
   RENDERING.with(std::cell::Cell::get)
}

/// Locates and hooks Discord's GPUI `MessageRow::render` from `DllMain`.
pub fn install(image: &Image<'static>, ix: &crate::located::LazyIndex<'_>) {
   if !gpui::supports_accessories() {
      log::warn!("desktop accessories: GPUI text/push primitives unavailable, skipping");
      return;
   }

   let row = match crate::located::MESSAGE_ROW.get(ix) {
      Ok(row) => row,
      Err(err) => {
         log::warn!("desktop accessories: {err}, skipping");
         return;
      },
   };
   let can_wrap = wraps_rows(&row);
   if !crate::X86_CODE {
      #[cfg(arm64_desktop)]
      if arm64::install(image, row) {
         WRAPS_ROWS.store(can_wrap, Ordering::Release);
         install_body_tint(image, ix, row.func);
      }
      return;
   }

   let render_row = row.func;
   MSG_ID_OFFSET.store(row.id, Ordering::Release);
   ROW_RC.store(row.rc, Ordering::Release);
   ROW_VALUE.store(row.value, Ordering::Release);
   if let Some(args) = row.redraw {
      let _ = RENDER_ARGS.set(args);
   }

   // SAFETY: runs from `prepare` before Discord threads execute;
   // the detour forwards the render's sret, integer slots, and SysV float.
   let Some(orig) = (unsafe {
      crate::hook::<RenderRowFn>(
         image,
         render_row,
         render_row_detour as *const () as usize,
         "desktop accessories: MessageRow hook failed",
      )
   }) else {
      return;
   };
   let _ = ORIG_RENDER_ROW.set(orig);
   WRAPS_ROWS.store(can_wrap, Ordering::Release);
   log::info!(
      "desktop accessories: hooked MessageRow render @ {render_row:#x} (msg_id +{:#x})",
      row.id
   );

   install_body_tint(image, ix, render_row);
}

/// Hooks Discord's inner message body builder (`build_message_body`, called
/// once per row from `MessageRow::render`) so message tints also recolor the
/// rendered message body text natively via `config.row_colors` (`0xRRGGBBAA`).
fn install_body_tint(
   image: &Image<'static>,
   ix: &crate::located::LazyIndex<'_>,
   render_row: usize,
) {
   let body = match crate::located::get("message::message_body", || {
      message::message_body(ix, render_row)
   }) {
      Ok(body) => body,
      Err(err) => {
         log::warn!("desktop accessories: {err}, skipping body tint");
         return;
      },
   };
   let (body_fn, msg_id_off, colors_off) = (body.func, body.message_id, body.row_colors);
   BODY_MSG_ID_OFFSET.store(msg_id_off, Ordering::Release);
   ROW_COLORS_OFFSET.store(colors_off, Ordering::Release);
   if !crate::X86_CODE {
      #[cfg(arm64_desktop)]
      arm64::install_body_tint(image, body_fn);
      return;
   }

   // SAFETY: runs from `prepare` before Discord threads execute;
   // `build_body_detour` forwards all of `build_message_body`'s arguments
   // (six, or seven from build 2383).
   let Some(orig) = (unsafe {
      crate::hook::<BuildMessageBodyFn>(
         image,
         body_fn,
         build_body_detour as *const () as usize,
         "desktop accessories: message body tint hook failed",
      )
   }) else {
      return;
   };
   let _ = ORIG_BUILD_BODY.set(orig);
   log::info!(
      "desktop accessories: hooked message body tint @ {body_fn:#x} (msg_id +{msg_id_off:#x}, \
       row_colors +{colors_off:#x})"
   );
   install_message_text(image, ix, body_fn);
}

/// `MarkdownStyle` layout passed to Discord's normal-message `render_markdown`.
#[repr(C)]
#[derive(Clone, Copy)]
struct MarkdownStyle {
   hsla:        [f32; 4],
   font_size:   f32,
   line_height: f32,
}

/// `render_markdown(parsed, ctx, theme, style, suffix, prefix, prefix_width) -> Rc<Node>`.
type RenderMarkdownFn = unsafe extern "C" fn(
   *const c_void,
   usize,
   *const c_void,
   *const MarkdownStyle,
   *mut c_void,
   *mut c_void,
   f32,
) -> *mut c_void;
/// `node_new() -> Rc<Node>`.
type NodeNewFn = unsafe extern "C" fn() -> *mut c_void;
/// `child_node(parent, child) -> parent`.
type ChildNodeFn = unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void;
/// `push_text(node, &SharedString) -> node`, moving the 24-byte `SmolStr`
/// into a child node so Discord frees its `Arc<str>` with the node.
type PushTextFn = unsafe extern "C" fn(*mut c_void, *const gpui::SharedString) -> *mut c_void;
/// Unary `Node` style setter (`flex`, `flex_col`, `min_w_0`).
type NodeUnaryFn = unsafe extern "C" fn(*mut c_void) -> *mut c_void;
/// `scale(px) -> px`.
type ScaleFn = unsafe extern "C" fn(f32) -> f32;
/// `text_size(node, px)` / `line_height(node, px) -> node`.
type NodeFloatFn = unsafe extern "C" fn(*mut c_void, f32) -> *mut c_void;
/// `text_color(node, &Hsla) -> node`.
type NodeHslaFn = unsafe extern "C" fn(*mut c_void, *const [f32; 4]) -> *mut c_void;

struct TextReplaceSymbols {
   render_markdown: RenderMarkdownFn,
   enabled:         bool,
   node_new:        NodeNewFn,
   child_node:      ChildNodeFn,
   push_text:       PushTextFn,
   flex:            NodeUnaryFn,
   flex_col:        NodeUnaryFn,
   min_w_0:         NodeUnaryFn,
   scale:           ScaleFn,
   text_size:       NodeFloatFn,
   line_height:     NodeFloatFn,
   text_color:      NodeHslaFn,
}

static TEXT_REPLACE: OnceLock<TextReplaceSymbols> = OnceLock::new();
static LOGGED_FIRST_REPLACE: AtomicBool = AtomicBool::new(false);

/// Hooks the `call render_markdown` inside Discord's normal message content
/// callback, enabling non-destructive inline text swap with hover-to-peek
/// original.
fn install_message_text(
   image: &Image<'static>,
   ix: &crate::located::LazyIndex<'_>,
   body_fn: usize,
) {
   let found = match crate::located::get("message::message_text", || {
      message::message_text(ix, body_fn)
   }) {
      Ok(found) => found,
      Err(err) => {
         log::warn!("desktop accessories: {err}, inline text replacement stays off");
         return;
      },
   };
   let Some(bytes) = image.read(found.site, 5) else {
      log::warn!("desktop accessories: message text site {:#x} unreadable", found.site);
      return;
   };
   if bytes[0] != 0xE8 {
      log::warn!(
         "desktop accessories: message text site {:#x} is not a relative call",
         found.site
      );
      return;
   }
   let Ok(disp) = isize::try_from(i32::from_le_bytes([bytes[1], bytes[2], bytes[3], bytes[4]]))
   else {
      return;
   };
   let actual = found.site.wrapping_add(5).wrapping_add_signed(disp);
   if actual != found.render_markdown {
      log::warn!(
         "desktop accessories: message text site {:#x} calls {actual:#x} (expected {:#x}), \
          skipping",
         found.site,
         found.render_markdown
      );
      return;
   }
   // SAFETY: runs from `prepare` before Discord threads execute; `found.site`
   // was verified above as a direct `call` to `found.render_markdown`, and the
   // detour forwards all seven arguments verbatim when no replacement is active.
   let (target, enabled) = match unsafe {
      image.hook_call(
         found.site,
         &[],
         render_markdown_detour as *const () as usize,
      )
   } {
      Ok(target) if target == found.render_markdown => {
         log::info!(
            "desktop accessories: hooked normal message text @ {:#x} (content {:#x}, render {:#x})",
            found.site,
            found.content_fn,
            found.render_markdown
         );
         (target, true)
      },
      Ok(target) => {
         log::warn!(
            "desktop accessories: message text site {:#x} called {target:#x} (expected {:#x}), \
             passing through",
            found.site,
            found.render_markdown
         );
         (target, false)
      },
      Err(err) => {
         log::warn!("desktop accessories: message text hook failed: {err}");
         return;
      },
   };
   // SAFETY: signatures decoded directly from `message::message_text`,
   // `header::message_header`, `header::node_text`, and `header::name_style`
   // on Discord's own calls.
   let syms = unsafe {
      TextReplaceSymbols {
         render_markdown: std::mem::transmute::<usize, RenderMarkdownFn>(target),
         enabled,
         node_new: std::mem::transmute::<usize, NodeNewFn>(found.node_new),
         child_node: std::mem::transmute::<usize, ChildNodeFn>(found.child_node),
         push_text: std::mem::transmute::<usize, PushTextFn>(found.push_text),
         flex: std::mem::transmute::<usize, NodeUnaryFn>(found.flex),
         flex_col: std::mem::transmute::<usize, NodeUnaryFn>(found.flex_col),
         min_w_0: std::mem::transmute::<usize, NodeUnaryFn>(found.min_w_0),
         scale: std::mem::transmute::<usize, ScaleFn>(found.scale),
         text_size: std::mem::transmute::<usize, NodeFloatFn>(found.text_size),
         line_height: std::mem::transmute::<usize, NodeFloatFn>(found.line_height),
         text_color: std::mem::transmute::<usize, NodeHslaFn>(found.text_color),
      }
   };
   let _ = TEXT_REPLACE.set(syms);
}

unsafe extern "C" fn render_markdown_detour(
   parsed: *const c_void,
   ctx: usize,
   theme: *const c_void,
   style: *const MarkdownStyle,
   suffix: *mut c_void,
   prefix: *mut c_void,
   prefix_width: f32,
) -> *mut c_void {
   let Some(syms) = TEXT_REPLACE.get() else {
      return ptr::null_mut();
   };
   let replacement = if syms.enabled && active() {
      std::panic::catch_unwind(|| {
         let msg_id = current_rendering_message_id();
         if msg_id == 0 || is_peeking(msg_id) {
            return None;
         }
         cached_replace_text(msg_id)
      })
      .ok()
      .flatten()
   } else {
      None
   };
   if let Some(text) = replacement {
      let smol = gpui::SharedString::from_str(&text);
      if !LOGGED_FIRST_REPLACE.swap(true, Ordering::Relaxed) {
         log::info!("desktop accessories: inline message text replacement active");
      }
      let (hsla, font_size, line_height) = if style.is_null() {
         ([0.0, 0.0, 0.9, 1.0], 16.0_f32, 22.0_f32)
      } else {
         // SAFETY: `style` points to `content_fn`'s live `MarkdownStyle` stack
         // value (`hsla`, `font_size`, `line_height`), already tinted or
         // pending-pulsed by `tinting_body`.
         let raw = unsafe { ptr::read_unaligned(style) };
         let fs = if (8.0..=64.0).contains(&raw.font_size) {
            raw.font_size
         } else {
            16.0
         };
         let lh = if (10.0..=96.0).contains(&raw.line_height) {
            raw.line_height
         } else {
            22.0
         };
         (raw.hsla, fs, lh)
      };
      // SAFETY: builds an `Rc<Node>` styled identically to Discord's own
      // markdown container, pushes the replacement `SmolStr`, and takes
      // ownership of any `suffix` (`(edited)`) or `prefix` (compact header)
      // node via `child_node` so nothing leaks.
      unsafe {
         let mut node = (syms.node_new)();
         node = (syms.flex)(node);
         node = (syms.flex_col)(node);
         node = (syms.min_w_0)(node);
         let font_px = (syms.scale)(font_size);
         let line_px = (syms.scale)(line_height);
         node = (syms.text_size)(node, font_px);
         node = (syms.line_height)(node, line_px);
         node = (syms.text_color)(node, &raw const hsla);
         node = (syms.push_text)(node, &raw const smol);
         if !suffix.is_null() {
            node = (syms.child_node)(node, suffix);
         }
         if !prefix.is_null() {
            let mut row = (syms.node_new)();
            row = (syms.flex)(row);
            row = (syms.min_w_0)(row);
            row = (syms.child_node)(row, prefix);
            row = (syms.child_node)(row, node);
            node = row;
         }
         return node;
      }
   }
   // SAFETY: forwards `render_markdown`'s exact seven arguments verbatim.
   unsafe { (syms.render_markdown)(parsed, ctx, theme, style, suffix, prefix, prefix_width) }
}

/// Restores the thread-local rendering message id on exit or unwind.
struct RenderingGuard(Option<u64>);

impl Drop for RenderingGuard {
   fn drop(&mut self) {
      if let Some(prev) = self.0 {
         RENDERING.with(|slot| slot.set(prev));
      }
   }
}

unsafe extern "C" fn build_body_detour(
   msg: *const c_void,
   config: *mut c_void,
   a2: u64,
   a3: u64,
   s0: u64,
   s1: u64,
   s2: u64,
) -> *mut c_void {
   let Some(orig) = ORIG_BUILD_BODY.get().copied() else {
      return ptr::null_mut();
   };
   // SAFETY: these are the body builder's own arguments, forwarded verbatim.
   unsafe { tinting_body(msg, config, || orig(msg, config, a2, a3, s0, s1, s2)) }
}

/// Runs `build` with the body text colors set to the tint of the message
/// `msg` views, if it has one.
///
/// # Safety
///
/// `msg` and `config` are the live arguments `build` passes to the body
/// builder.
unsafe fn tinting_body<R>(msg: *const c_void, config: *mut c_void, build: impl FnOnce() -> R) -> R {
   if !active() || msg.is_null() || config.is_null() {
      return build();
   }

   let msg_off = BODY_MSG_ID_OFFSET.load(Ordering::Relaxed);
   // SAFETY: `msg` is Discord's live `&MessageViewData` and `msg_off` was
   // decoded from `build_message_body`'s own `message_id` read.
   let message_id = unsafe { ptr::read_unaligned(msg.cast::<u8>().add(msg_off).cast::<u64>()) };
   if message_id == 0 {
      return build();
   }

   let _rendering = RenderingGuard(RENDERING.with(|slot| {
      if slot.get() == 0 {
         Some(slot.replace(message_id))
      } else {
         None
      }
   }));

   let tint = cached_tint(message_id);
   let pending = cached_pending(message_id);
   if tint.is_none() && !pending {
      return build();
   }

   let base_off = ROW_COLORS_OFFSET.load(Ordering::Relaxed);
   // SAFETY: `config` lives on `MessageRow::render`'s thread-local stack frame;
   // we temporarily override the two POD `u32` `0xRRGGBBAA` body text color
   // slots (`row_colors + 0x00` default and `+ 0x34` pending/muted) and restore
   // them on return.
   unsafe {
      let default_ptr = config.cast::<u8>().add(base_off);
      let muted_ptr = config.cast::<u8>().add(base_off + ROW_COLORS_MUTED_DELTA);
      let saved_default = default_ptr.cast::<u32>().read_unaligned();
      let saved_muted = muted_ptr.cast::<u32>().read_unaligned();
      let (mut next_default, mut next_muted) = tint.map_or((saved_default, saved_muted), |argb| {
         let rgba = argb_to_rgba(argb);
         (rgba, rgba)
      });
      if pending {
         note_pending_frame();
         let factor = pending_pulse_factor();
         next_default = scale_rgba_alpha(next_default, factor);
         next_muted = scale_rgba_alpha(next_muted, factor);
      }
      default_ptr.cast::<u32>().write_unaligned(next_default);
      muted_ptr.cast::<u32>().write_unaligned(next_muted);
      let out = build();
      default_ptr.cast::<u32>().write_unaligned(saved_default);
      muted_ptr.cast::<u32>().write_unaligned(saved_muted);
      out
   }
}

#[allow(clippy::too_many_arguments)]
unsafe extern "C" fn render_row_detour(
   sret: *mut RawAnyElement,
   row: *const c_void,
   a2: usize,
   a3: usize,
   s0: usize,
   s1: usize,
   s2: usize,
   s3: usize,
   s4: usize,
   s5: usize,
   s6: usize,
   #[cfg(not(windows))] f0: f32,
) -> *mut RawAnyElement {
   let Some(orig) = ORIG_RENDER_ROW.get().copied() else {
      return sret;
   };
   // SAFETY: only decoded Window and App slots are read from these arguments.
   let render = unsafe {
      RenderContext::capture(
         RENDER_ARGS.get().copied(),
         &[sret.addr(), row.addr(), a2, a3, s0, s1, s2, s3, s4, s5, s6],
      )
   };
   let message_id = if row.is_null() {
      0
   } else {
      let offset = MSG_ID_OFFSET.load(Ordering::Relaxed);
      // SAFETY: `row` is Discord's live `&MessageRow` and `offset` was decoded
      // from its `message-content-{id}` formatting read.
      unsafe { row.cast::<u8>().add(offset).cast::<u64>().read_unaligned() }
   };
   if !row.is_null() {
      double_click::pane::note(message_id, &[a2]);
      // SAFETY: the row holds its message's `Arc` at the decoded `ROW_RC`, the
      // message `ROW_VALUE` into it, alive while the row renders.
      unsafe {
         let rc = row
            .cast::<u8>()
            .add(ROW_RC.load(Ordering::Relaxed))
            .cast::<[u8; 8]>()
            .read_unaligned();
         let rc = std::ptr::with_exposed_provenance::<u8>(usize::from_ne_bytes(rc));
         if !rc.is_null() {
            crate::rows::rendering(rc.add(ROW_VALUE.load(Ordering::Relaxed)), message_id);
         }
      }
   }
   let prev = RENDERING.with(|slot| slot.replace(message_id));
   // SAFETY: forwards all arguments verbatim to the original
   // `MessageRow::render`.
   let out = unsafe {
      orig(sret, row, a2, a3, s0, s1, s2, s3, s4, s5, s6, #[cfg(not(windows))] f0)
   };
   RENDERING.with(|slot| slot.set(prev));

   if !sret.is_null() {
      decorate(sret, message_id, render);
   }
   out
}

/// A plugin button shown on hovered message rows (`phoenix.ui.addMessageHoverButton`).
#[derive(Clone)]
pub struct HoverButton {
   pub id:          u64,
   pub label:       String,
   pub icon:        Option<&'static str>,
   pub tint:        Option<u32>,
   pub priority:    i32,
   pub has_visible: bool,
}

static HOVER_BUTTONS: RwLock<Vec<HoverButton>> = RwLock::new(Vec::new());
static HOVER_GEN: AtomicU64 = AtomicU64::new(0);

/// Whether the desktop runtime resolved all hooks needed to render and click
/// floating message hover buttons.
pub fn supports_hover_buttons() -> bool {
   WRAPS_ROWS.load(Ordering::Acquire)
      && crate::edge_scroll::mouse_move().is_some()
      && crate::modal::supports_mouse_buttons()
}

pub fn set_hover_button(button: HoverButton) {
   let mut list = HOVER_BUTTONS
      .write()
      .unwrap_or_else(PoisonError::into_inner);
   let added = if let Some(entry) = list.iter_mut().find(|entry| entry.id == button.id) {
      *entry = button;
      false
   } else {
      list.push(button);
      true
   };
   list.sort_by_key(|entry| entry.priority);
   drop(list);
   if added {
      refresh_hovered_buttons();
   }
   redraw();
}

pub fn remove_hover_buttons(ids: &[u64]) {
   let mut list = HOVER_BUTTONS
      .write()
      .unwrap_or_else(PoisonError::into_inner);
   let before = list.len();
   list.retain(|entry| !ids.contains(&entry.id));
   let changed = list.len() != before;
   drop(list);
   if changed {
      refresh_hovered_buttons();
      redraw();
   }
}

fn refresh_hovered_buttons() {
   HOVER_GEN.fetch_add(1, Ordering::AcqRel);
   let has_hovered = {
      let mut state = HOVER_STATE.lock().unwrap_or_else(PoisonError::into_inner);
      state.visible_buttons = None;
      state.hovered.is_some()
   };
   if has_hovered && hover_buttons_active() {
      wake_hover_visibility();
   }
}

pub fn hover_buttons_active() -> bool {
   HOVER_BUTTONS
      .read()
      .is_ok_and(|list| !list.is_empty())
}

/// Wakes hover button visibility re-evaluation when a hovered message's live
/// row allocation (and JSON content) changes in [`crate::rows`].
pub fn on_message_updated(message_id: u64) {
   if CURRENT_HOVER_MSG.load(Ordering::Acquire) == message_id && hover_buttons_active() {
      wake_hover_visibility();
   }
}

struct VisibleButtonsCache {
   message_id: u64,
   hover_seq:  u64,
   epoch:      u64,
   msg_rev:    u64,
   ids:        Vec<u64>,
}

impl VisibleButtonsCache {
   const fn matches(&self, message_id: u64, hover_seq: u64, epoch: u64, msg_rev: u64) -> bool {
      self.message_id == message_id
         && self.hover_seq == hover_seq
         && self.epoch == epoch
         && self.msg_rev == msg_rev
   }
}

struct HoverState {
   hovered:         Option<u64>,
   entered:         Option<Instant>,
   peeking:         Option<u64>,
   hover_seq:       u64,
   visible_buttons: Option<VisibleButtonsCache>,
}

fn cached_visible_buttons(
   state: &HoverState,
   message_id: u64,
   epoch: u64,
   msg_rev: u64,
) -> Option<Vec<u64>> {
   if state.hovered != Some(message_id) {
      return None;
   }
   state
      .visible_buttons
      .as_ref()
      .filter(|cached| cached.matches(message_id, state.hover_seq, epoch, msg_rev))
      .map(|cached| cached.ids.clone())
}

#[derive(Clone, Copy)]
struct HoverVisKey {
   message_id: u64,
   hover_seq:  u64,
   epoch:      u64,
   msg_rev:    u64,
}

fn store_visible_buttons(
   state: &mut HoverState,
   req: HoverVisKey,
   live_epoch: u64,
   live_rev: u64,
   ids: Vec<u64>,
) -> bool {
   let current = state.hovered == Some(req.message_id)
      && state.hover_seq == req.hover_seq
      && live_epoch == req.epoch
      && live_rev == req.msg_rev;
   if current {
      state.visible_buttons = Some(VisibleButtonsCache {
         message_id: req.message_id,
         hover_seq:  req.hover_seq,
         epoch:      req.epoch,
         msg_rev:    req.msg_rev,
         ids,
      });
   }
   current
}

static HOVER_STATE: LazyLock<Mutex<HoverState>> = LazyLock::new(|| {
   Mutex::new(HoverState {
      hovered:         None,
      entered:         None,
      peeking:         None,
      hover_seq:       0,
      visible_buttons: None,
   })
});

static CURRENT_HOVER_MSG: AtomicU64 = AtomicU64::new(0);
static HOVER_SEQ: AtomicU64 = AtomicU64::new(0);
static PEEKING_MSG: AtomicU64 = AtomicU64::new(0);
static PEEK_SIGNAL: LazyLock<(Mutex<bool>, Condvar)> =
   LazyLock::new(|| (Mutex::new(false), Condvar::new()));
static PEEK_STARTED: Mutex<bool> = Mutex::new(false);

fn is_awaiting_accessory(message_id: u64) -> bool {
   CACHE.read().is_ok_and(|map| {
      matches!(
         map.get(message_id),
         Some(CacheEntry::Pending | CacheEntry::Partial(_))
      )
   })
}

fn text_replace_hooked() -> bool {
   TEXT_REPLACE.get().is_some_and(|syms| syms.enabled)
}

/// Clears owned hover and peek state for `message_id` when a row stops
/// attaching a mouse-move listener so a removed replacement cannot leave
/// `peeking` stuck on it.
fn clear_hover_if(message_id: u64) {
   if CURRENT_HOVER_MSG.load(Ordering::Acquire) != message_id
      && PEEKING_MSG.load(Ordering::Acquire) != message_id
   {
      return;
   }
   let mut state = HOVER_STATE.lock().unwrap_or_else(PoisonError::into_inner);
   let mut cleared_peek = false;
   if state.hovered == Some(message_id) {
      state.hover_seq = state.hover_seq.wrapping_add(1);
      HOVER_SEQ.store(state.hover_seq, Ordering::Release);
      state.hovered = None;
      state.entered = None;
      state.visible_buttons = None;
      CURRENT_HOVER_MSG.store(0, Ordering::Release);
   }
   if state.peeking == Some(message_id) {
      state.peeking = None;
      PEEKING_MSG.store(0, Ordering::Release);
      cleared_peek = true;
   }
   drop(state);
   if cleared_peek {
      redraw();
   }
}

/// Wakes the hover-to-peek timer when replacement text arrives for a row the
/// cursor is already over.
fn maybe_wake_peek_for(message_id: u64) {
   let should_wake = {
      let state = HOVER_STATE.lock().unwrap_or_else(PoisonError::into_inner);
      state.hovered == Some(message_id) && state.peeking != Some(message_id)
   };
   if should_wake {
      wake_peek_timer();
   }
}

/// Whether `message_id` is currently hovered past the 150 ms hover-to-peek
/// delay and should render its original Discord text.
fn is_peeking(message_id: u64) -> bool {
   PEEKING_MSG.load(Ordering::Acquire) == message_id
}

fn start_once_worker(
   started: &Mutex<bool>,
   name: &str,
   body: impl FnOnce() + Send + 'static,
) -> bool {
   let mut flag = started.lock().unwrap_or_else(PoisonError::into_inner);
   if *flag {
      return true;
   }
   match std::thread::Builder::new().name(name.to_owned()).spawn(body) {
      Ok(_) => {
         *flag = true;
         drop(flag);
         true
      },
      Err(err) => {
         drop(flag);
         log::warn!("desktop accessories: {name} spawn failed: {err}");
         false
      },
   }
}

fn send_worker<T: Send + 'static>(
   slot: &Mutex<Option<mpsc::Sender<T>>>,
   name: &str,
   mut msg: T,
   handle: impl Fn(T) + Send + 'static,
) {
   let mut guard = slot.lock().unwrap_or_else(PoisonError::into_inner);
   if let Some(tx) = guard.as_ref() {
      match tx.send(msg) {
         Ok(()) => return,
         Err(mpsc::SendError(unsent)) => {
            msg = unsent;
            *guard = None;
         },
      }
   }
   let (tx, rx) = mpsc::channel::<T>();
   match std::thread::Builder::new()
      .name(name.to_owned())
      .spawn(move || {
         while let Ok(item) = rx.recv() {
            handle(item);
         }
      }) {
      Ok(_) => {
         if tx.send(msg).is_ok() {
            *guard = Some(tx);
         }
         drop(guard);
      },
      Err(err) => {
         drop(guard);
         log::warn!("desktop accessories: {name} spawn failed: {err}");
      },
   }
}

fn wake_peek_timer() {
   const PEEK_DELAY: Duration = Duration::from_millis(150);
   if !start_once_worker(&PEEK_STARTED, "sunbird-msg-peek", || {
      loop {
         let wait_for = {
            let mut state = HOVER_STATE.lock().unwrap_or_else(PoisonError::into_inner);
            match (state.hovered, state.entered, state.peeking) {
               (Some(id), Some(entered), peek) if peek != Some(id) => {
                  let elapsed = entered.elapsed();
                  if elapsed >= PEEK_DELAY {
                     if cached_replace_text(id).is_some() {
                        state.peeking = Some(id);
                        PEEKING_MSG.store(id, Ordering::Release);
                        drop(state);
                        redraw();
                     }
                     None
                  } else {
                     PEEK_DELAY.checked_sub(elapsed)
                  }
               },
               _ => None,
            }
         };
         let (lock, cvar) = &*PEEK_SIGNAL;
         let mut armed = lock.lock().unwrap_or_else(PoisonError::into_inner);
         if let Some(dur) = wait_for {
            if !*armed {
               let (next, _) = cvar
                  .wait_timeout(armed, dur)
                  .unwrap_or_else(PoisonError::into_inner);
               armed = next;
            }
         } else {
            while !*armed {
               armed = cvar.wait(armed).unwrap_or_else(PoisonError::into_inner);
            }
         }
         *armed = false;
      }
   }) {
      return;
   }
   let (lock, cvar) = &*PEEK_SIGNAL;
   let mut armed = lock.lock().unwrap_or_else(PoisonError::into_inner);
   *armed = true;
   drop(armed);
   cvar.notify_one();
}

static HOVER_VIS_WAKE: LazyLock<(Mutex<bool>, Condvar)> =
   LazyLock::new(|| (Mutex::new(false), Condvar::new()));
static HOVER_VIS_STARTED: Mutex<bool> = Mutex::new(false);

/// Wakes the hover visibility worker so it evaluates against the latest live
/// `(hovered, hover_seq, HOVER_GEN, rows::revision)` state rather than an
/// enqueue-ordered queue.
fn wake_hover_visibility() {
   if !start_once_worker(&HOVER_VIS_STARTED, "sunbird-hover-vis", || {
      loop {
         let target = {
            let state = HOVER_STATE.lock().unwrap_or_else(PoisonError::into_inner);
            let epoch = HOVER_GEN.load(Ordering::Acquire);
            state.hovered.and_then(|mid| {
               let msg_rev = crate::rows::revision(mid);
               state
                  .visible_buttons
                  .as_ref()
                  .is_none_or(|cached| !cached.matches(mid, state.hover_seq, epoch, msg_rev))
                  .then_some(HoverVisKey {
                     message_id: mid,
                     hover_seq:  state.hover_seq,
                     epoch,
                     msg_rev,
                  })
            })
         };
         let Some(req) = target else {
            let (lock, cvar) = &*HOVER_VIS_WAKE;
            let mut armed = lock.lock().unwrap_or_else(PoisonError::into_inner);
            while !*armed {
               armed = cvar.wait(armed).unwrap_or_else(PoisonError::into_inner);
            }
            *armed = false;
            drop(armed);
            continue;
         };
         let buttons = HOVER_BUTTONS
            .read()
            .map_or_else(|_| Vec::new(), |list| list.clone());
         if buttons.is_empty() {
            let (lock, cvar) = &*HOVER_VIS_WAKE;
            let mut armed = lock.lock().unwrap_or_else(PoisonError::into_inner);
            while !*armed {
               armed = cvar.wait(armed).unwrap_or_else(PoisonError::into_inner);
            }
            *armed = false;
            drop(armed);
            continue;
         }
         let is_still_current = || {
            CURRENT_HOVER_MSG.load(Ordering::Acquire) == req.message_id
               && HOVER_SEQ.load(Ordering::Acquire) == req.hover_seq
               && HOVER_GEN.load(Ordering::Acquire) == req.epoch
               && crate::rows::revision(req.message_id) == req.msg_rev
         };
         let mut shown = Vec::new();
         let mut aborted = false;
         for button in &buttons {
            if !is_still_current() {
               aborted = true;
               break;
            }
            let visible = if button.has_visible {
               let engine = phoenix_runtime::engine();
               if !is_still_current() {
                  aborted = true;
                  break;
               }
               engine.as_ref().is_none_or(|eng| {
                  crate::js::ui::check_hover_button_visible(eng, button.id, req.message_id)
               })
            } else {
               true
            };
            if visible {
               shown.push(button.id);
            }
         }
         if aborted {
            continue;
         }
         let mut state = HOVER_STATE.lock().unwrap_or_else(PoisonError::into_inner);
         let current = store_visible_buttons(
            &mut state,
            req,
            HOVER_GEN.load(Ordering::Acquire),
            crate::rows::revision(req.message_id),
            shown,
         );
         drop(state);
         if current {
            redraw();
         }
      }
   }) {
      return;
   }
   let (lock, cvar) = &*HOVER_VIS_WAKE;
   let mut armed = lock.lock().unwrap_or_else(PoisonError::into_inner);
   *armed = true;
   drop(armed);
   cvar.notify_one();
}

static ROW_HOVER_VTBL: gpui::RcFnVtbl = gpui::RcFnVtbl::zst(on_row_mouse_move as *const c_void);

static HOVER_BTN_VTBL: gpui::RcFnVtbl = gpui::RcFnVtbl::zst(on_hover_button_press as *const c_void);

/// Tracks pointer enter/leave on a message row using GPUI's `MouseMove`
/// capture event, driving both 150 ms hover-to-peek original and floating
/// message hover buttons.
unsafe fn on_row_mouse_move(
   data: *const u8,
   event: *const u8,
   phase: u8,
   hitbox: *const u8,
   _window: *const c_void,
   _app: *mut u8,
) {
   let _ = std::panic::catch_unwind(|| {
      if phase != crate::modal::PHASE_CAPTURE || event.is_null() || hitbox.is_null() {
         return;
      }
      let Some(moves) = crate::edge_scroll::mouse_move() else {
         return;
      };
      let msg_id = data as u64;
      if msg_id == 0 {
         return;
      }
      // SAFETY: `event` and `hitbox` are GPUI's live mouse-move event and row
      // hitbox, read at the offsets `scroll::mouse_move` decoded.
      let ([x, y], [left, top, width, height]) = unsafe {
         (
            event.add(moves.position).cast::<[f32; 2]>().read_unaligned(),
            hitbox
               .add(moves.hitbox_bounds)
               .cast::<[f32; 4]>()
               .read_unaligned(),
         )
      };
      let inside = x >= left && x <= left + width && y >= top && y <= top + height;
      if inside {
         let mut state = HOVER_STATE.lock().unwrap_or_else(PoisonError::into_inner);
         if state.hovered != Some(msg_id) {
            let prev_peeking = state.peeking.take();
            if prev_peeking.is_some() {
               PEEKING_MSG.store(0, Ordering::Release);
            }
            state.hover_seq = state.hover_seq.wrapping_add(1);
            HOVER_SEQ.store(state.hover_seq, Ordering::Release);
            state.hovered = Some(msg_id);
            state.entered = Some(Instant::now());
            state.visible_buttons = None;
            CURRENT_HOVER_MSG.store(msg_id, Ordering::Release);
            let has_btns = hover_buttons_active();
            drop(state);
            if has_btns {
               wake_hover_visibility();
            }
            if cached_replace_text(msg_id).is_some() {
               wake_peek_timer();
            }
            if prev_peeking.is_some() || has_btns {
               redraw();
            }
         }
      } else {
         let mut state = HOVER_STATE.lock().unwrap_or_else(PoisonError::into_inner);
         if state.hovered == Some(msg_id) {
            state.hover_seq = state.hover_seq.wrapping_add(1);
            HOVER_SEQ.store(state.hover_seq, Ordering::Release);
            state.hovered = None;
            state.entered = None;
            state.visible_buttons = None;
            let was_peeking = state.peeking.take().is_some();
            if was_peeking {
               PEEKING_MSG.store(0, Ordering::Release);
            }
            CURRENT_HOVER_MSG.store(0, Ordering::Release);
            drop(state);
            if was_peeking || hover_buttons_active() {
               redraw();
            }
         }
      }
   });
}

unsafe fn on_hover_button_press(
   data: *const u8,
   event: *mut u8,
   phase: u8,
   hitbox: *const c_void,
   window: *const c_void,
   _app: *mut u8,
) {
   static HOVER_CLICK_WORKER: Mutex<Option<mpsc::Sender<(u64, u64, bool)>>> = Mutex::new(None);
   let _ = std::panic::catch_unwind(|| {
      if phase != crate::modal::PHASE_BUBBLE || !crate::modal::hovered(hitbox, window) {
         return;
      }
      // SAFETY: `event` is GPUI's live `MouseDownEvent`.
      let right = match unsafe { crate::modal::mouse_button(event) } {
         Some(crate::modal::MouseButton::Left) => false,
         Some(crate::modal::MouseButton::Right) => true,
         Some(crate::modal::MouseButton::Other) | None => return,
      };
      let msg_id = CURRENT_HOVER_MSG.load(Ordering::Acquire);
      if msg_id == 0 {
         return;
      }
      send_worker(
         &HOVER_CLICK_WORKER,
         "sunbird-hover-btn",
         (data as u64, msg_id, right),
         |(btn_id, mid, right)| {
            if let Some(engine) = phoenix_runtime::engine() {
               crate::js::ui::press_hover_button(&engine, btn_id, mid, right);
            }
         },
      );
   });
}

/// Draws one icon or label button cell inside the floating message hover bar.
fn hover_icon_button(btn: &HoverButton) -> Option<RawAnyElement> {
   const PAD_REMS: f32 = 0.18;
   const ICON_REMS: f32 = 1.0;
   let color = btn.tint.map_or_else(
      || crate::mana_theme::color_to_hsla(crate::mana_theme::sunbird_palette().icon, None),
      gpui::argb_to_hsla,
   );
   let mut cell = gpui::h_row(0.0, false)?;
   gpui::pointing(&mut cell);
   gpui::style_div(&mut cell, |s| {
      s.lengths(&s.at.padding, gpui::gpui_rems(PAD_REMS));
   });
   if let Some(mut svg) = btn
      .icon
      .and_then(|path| gpui::svg_any(path, gpui::gpui_rems(ICON_REMS), color))
   {
      gpui::push_any(&mut cell, &mut svg);
   } else {
      let mut label = gpui::raw_div()?;
      gpui::style_div(&mut label, |s| {
         s.length(s.at.font_size, gpui::gpui_px(13.0));
         s.length(s.at.line_height, gpui::gpui_px(18.0));
         s.hsla(s.at.text_color, color);
      });
      let mut text = gpui::str_to_any(&btn.label)?;
      gpui::push_any(&mut label, &mut text);
      cell = gpui::push_div(cell, label);
   }
   crate::modal::listen_mouse_down(&mut cell, btn.id as *mut u8, &HOVER_BTN_VTBL);
   gpui::div_any(cell)
}

fn attach_row_hover(outer: &mut gpui::RawDiv, message_id: u64, has_hover_btns: bool) {
   type MovePushFn = unsafe extern "C" fn(*mut c_void, *mut u8, *const gpui::RcFnVtbl);
   const POSITION_ABSOLUTE: u8 = 1;

   if let Some(moves) = crate::edge_scroll::mouse_move()
      && let Some(interactivity) = crate::modal::interactivity(outer)
   {
      // SAFETY: `interactivity` is `outer`'s live `Interactivity`, `moves.push`
      // is Discord's own mouse-move listener `Vec` push, and `ROW_HOVER_VTBL`
      // is zero-sized so `message_id` rides in its data pointer safely.
      unsafe {
         std::mem::transmute::<usize, MovePushFn>(moves.push)(
            interactivity.add(moves.listeners).cast::<c_void>(),
            message_id as *mut u8,
            &raw const ROW_HOVER_VTBL,
         );
      }
   }

   if !has_hover_btns || !crate::modal::supports_mouse_buttons() {
      return;
   }
   let epoch = HOVER_GEN.load(Ordering::Acquire);
   let msg_rev = crate::rows::revision(message_id);
   let visible_ids = {
      let state = HOVER_STATE.lock().unwrap_or_else(PoisonError::into_inner);
      if state.hovered != Some(message_id) {
         return;
      }
      let ids = cached_visible_buttons(&state, message_id, epoch, msg_rev);
      drop(state);
      ids
   };
   let buttons = HOVER_BUTTONS
      .read()
      .map_or_else(|_| Vec::new(), |list| list.clone());
   let shown: Vec<HoverButton> = buttons
      .into_iter()
      .filter(|btn| {
         if btn.has_visible {
            visible_ids
               .as_ref()
               .is_some_and(|ids| ids.contains(&btn.id))
         } else {
            true
         }
      })
      .collect();
   if shown.is_empty() {
      return;
   }
   let Some(mut pill) = gpui::h_row(2.0, false) else {
      return;
   };
   let pal = crate::mana_theme::sunbird_palette();
   gpui::style_div(&mut pill, |s| {
      s.set(s.at.position, POSITION_ABSOLUTE);
      s.length(s.at.inset[0], gpui::gpui_px(1.0));
      s.length(s.at.inset[1], gpui::gpui_px(276.0));
      s.solid_background(crate::mana_theme::color_to_hsla(pal.bg_surface, Some(0.96)));
      s.lengths(&s.at.border_widths, gpui::gpui_px(1.0));
      s.hsla(
         s.at.border_color,
         crate::mana_theme::color_to_hsla(pal.border, Some(0.5)),
      );
      s.lengths(&s.at.corner_radii, gpui::gpui_px(6.0));
      let [top, right, bottom, left] = s.at.padding;
      s.length(top, gpui::gpui_px(2.0));
      s.length(bottom, gpui::gpui_px(2.0));
      s.length(left, gpui::gpui_px(3.0));
      s.length(right, gpui::gpui_px(3.0));
   });
   let mut added = false;
   for btn in &shown {
      if let Some(mut elem) = hover_icon_button(btn) {
         gpui::push_any(&mut pill, &mut elem);
         added = true;
      }
   }
   if added && let Some(mut pill_any) = gpui::div_any(pill) {
      gpui::push_any(outer, &mut pill_any);
   }
}

/// Dispatches a click on an inline accessory action link off the UI thread.
pub fn press_action(action_id: u64) {
   static ACTION_WORKER: Mutex<Option<mpsc::Sender<u64>>> = Mutex::new(None);
   send_worker(&ACTION_WORKER, "sunbird-acc-act", action_id, |id| {
      if let Some(engine) = phoenix_runtime::engine() {
         crate::js::ui::press_accessory_action(&engine, id);
      }
   });
}

/// Wraps the row `sret` rendered for `message_id` with the accessories
/// plugins returned for it, hover tracking for hover-to-peek, and any floating
/// message hover buttons.
fn decorate(sret: *mut RawAnyElement, message_id: u64, render: RenderContext) {
   if message_id == 0 || !WRAPS_ROWS.load(Ordering::Acquire) {
      return;
   }
   double_click::wrap_row(sret, message_id);
   let has_hover_btns = hover_buttons_active();
   let acc_active = active();
   if !acc_active && !has_hover_btns {
      clear_hover_if(message_id);
      return;
   }

   let items = if acc_active {
      lookup_cached(message_id, render).unwrap_or_default()
   } else {
      Vec::new()
   };

   let tint = items.iter().rev().find_map(|item| item.tint);
   let has_replace = items
      .iter()
      .any(|item| item.replace_text.as_deref().is_some_and(|s| !s.is_empty()));
   let awaiting_replace =
      acc_active && text_replace_hooked() && is_awaiting_accessory(message_id);
   // A message without a header draws its `message-header` pieces as one row,
   // icons included, under the content.
   let (header, rest): (Vec<_>, Vec<_>) = items.into_iter().partition(|item| item.header);
   let header = header.iter().map(RenderedAccessory::piece).collect::<Vec<_>>();
   let lines = rest
      .into_iter()
      .filter(|item| !item.text.is_empty() || !item.actions.is_empty())
      .map(|item| {
         gpui::AccessoryLine {
            text:    item.text,
            color:   item.color,
            actions: item.actions,
         }
      })
      .collect::<Vec<_>>();
   let need_hover = (has_hover_btns || has_replace || awaiting_replace)
      && crate::edge_scroll::mouse_move().is_some();
   if !need_hover {
      clear_hover_if(message_id);
   }
   if lines.is_empty() && header.is_empty() && tint.is_none() && !need_hover {
      return;
   }

   let _ = std::panic::catch_unwind(|| {
      let hook = |outer: &mut gpui::RawDiv| attach_row_hover(outer, message_id, has_hover_btns);
      gpui::wrap_with_accessories(
         sret,
         &header,
         &lines,
         tint,
         need_hover.then_some(&hook as &dyn Fn(&mut gpui::RawDiv)),
      );
   });
}

/// Locates and hooks Desktop Phoenix's same-client optimistic message delete
/// (`Store::delete_message`), so deleting a message from this client respects
/// `MESSAGE_DELETE` `before` hooks (such as `message-logger`).
pub fn install_optimistic_delete(image: &Image<'static>, ix: &crate::located::LazyIndex<'_>) {
   let Some(del_fn) = phoenix_runtime::gateway::original_handler("MESSAGE_DELETE") else {
      log::warn!(
         "desktop accessories: MESSAGE_DELETE handler not found, skipping optimistic delete hook"
      );
      return;
   };
   let found = crate::located::get("settings::optimistic_delete", || {
      ix.func(del_fn)
         .and_then(|handler| settings::optimistic_delete(ix, handler))
   })
   .map(|found| found.hooked(crate::X86_CODE));
   let (funcs, ids) = match found {
      Ok(Some(hooked)) => hooked,
      // 2.0.100825 deletes a message once the server confirms it, so the
      // `MESSAGE_DELETE` hooks see every delete and nothing is left to hook.
      Ok(None) => {
         log::info!(
            "desktop accessories: no same-client optimistic delete outside ephemeral dismissals"
         );
         return;
      },
      Err(err) => {
         log::warn!("desktop accessories: {err}, skipping optimistic delete hook");
         return;
      },
   };
   if let settings::DeleteIds::Args {
      channel, message, ..
   } = ids
      && usize::from(channel.max(message)) >= DELETE_ARGS
   {
      log::warn!(
         "desktop accessories: delete ids past argument {DELETE_ARGS}, skipping optimistic delete"
      );
      return;
   }
   for (index, &func) in funcs.iter().take(MAX_DELETES).enumerate() {
      // SAFETY: runs from `prepare` before Discord threads execute; each
      // detour forwards every argument of the store delete, in every form.
      let Some(orig) = (unsafe { hook_delete(image, func, DETOURS[index], ids) }) else {
         continue;
      };
      let _ = ORIG_OPT_DELETE[index].set((orig, ids));
      log::info!("desktop accessories: hooked same-client optimistic delete @ {func:#x}");
   }
}

/// Hooks one delete. One returning through `x8` on arm64 goes through sret
/// thunks that move the slot first and carry all eight argument registers.
///
/// # Safety
///
/// As for [`crate::hook`], with `func` taking `ids`' arguments.
unsafe fn hook_delete(
   image: &Image<'static>,
   func: usize,
   detour: OptimisticDeleteFn,
   ids: settings::DeleteIds,
) -> Option<OptimisticDeleteFn> {
   const WHAT: &str = "desktop accessories: optimistic delete hook failed";
   let detour = detour as *const () as usize;
   #[cfg(arm64_desktop)]
   if matches!(ids, settings::DeleteIds::Args { sret: true, .. }) {
      // SAFETY: forwarded from the caller; the detour takes the slot first.
      return unsafe { crate::typed(image.hook_sret_entry_full(func, detour), WHAT) };
   }
   #[cfg(not(arm64_desktop))]
   let _ = ids;
   // SAFETY: forwarded from the caller.
   unsafe { crate::hook::<OptimisticDeleteFn>(image, func, detour, WHAT) }
}

/// The client's own message deletes, one detour and original each; arm64
/// Discord has two.
const MAX_DELETES: usize = 2;
const DETOURS: [OptimisticDeleteFn; MAX_DELETES] = [
   optimistic_delete_detour::<0>,
   optimistic_delete_detour::<1>,
];

/// Integer arguments each detour takes and forwards.
const DELETE_ARGS: usize = 9;

/// A message id no snowflake reaches, for a delete told to remove nothing.
static NO_MESSAGE: u64 = u64::MAX;

unsafe extern "C" fn optimistic_delete_detour<const N: usize>(
   a0: u64,
   a1: u64,
   a2: u64,
   a3: u64,
   a4: u64,
   a5: u64,
   a6: u64,
   a7: u64,
   a8: u64,
) -> u64 {
   let Some(&(orig, ids)) = ORIG_OPT_DELETE[N].get() else {
      return 0;
   };
   let mut args = [a0, a1, a2, a3, a4, a5, a6, a7, a8];
   let (ch_ptr, msg_ptr) = match ids {
      settings::DeleteIds::Array => {
         let ids = a1 as *const *const u64;
         if ids.is_null() {
            (ptr::null(), ptr::null())
         } else {
            // SAFETY: `ids` points to `[&channel_id, &message_id]` in
            // `Command::DeleteMessage`.
            unsafe { (ptr::read(ids), ptr::read(ids.add(1))) }
         }
      },
      settings::DeleteIds::Args {
         channel, message, ..
      } => {
         (
            args[usize::from(channel)] as *const u64,
            args[usize::from(message)] as *const u64,
         )
      },
      settings::DeleteIds::NoMessage => (ptr::null(), ptr::null()),
   };
   if !ch_ptr.is_null() && !msg_ptr.is_null() {
      // SAFETY: both point to the caller's live `u64` ids for this call.
      let (channel_id, message_id) = unsafe { (ptr::read(ch_ptr), ptr::read(msg_ptr)) };
      if channel_id != 0
         && message_id != 0
         && std::panic::catch_unwind(|| {
            phoenix_runtime::gateway::check_optimistic_delete(channel_id, message_id)
         })
         .unwrap_or(false)
      {
         let settings::DeleteIds::Args {
            message,
            sret: true,
            ..
         } = ids
         else {
            return 0;
         };
         // A delete returning through a slot has to fill it, so it runs on
         // an id it finds nothing under and returns that it removed nothing.
         args[usize::from(message)] = ptr::from_ref(&NO_MESSAGE) as u64;
      }
   }
   let [a0, a1, a2, a3, a4, a5, a6, a7, a8] = args;
   // SAFETY: forwards every argument word to the original optimistic delete,
   // the message id swapped only for one it never stored.
   unsafe { orig(a0, a1, a2, a3, a4, a5, a6, a7, a8) }
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn argb_to_rgba_preserves_channels_and_alpha() {
      assert_eq!(argb_to_rgba(0xFFF2_3F43), 0xF23F_43FF);
      assert_eq!(argb_to_rgba(0x8058_65F2), 0x5865_F280);
      assert_eq!(argb_to_rgba(0x00F2_3F43), 0xF23F_43FF);
      assert_eq!(argb_to_rgba(0), 0);
   }

   #[test]
   fn hover_visibility_cache_invalidates_on_message_revision_and_keeps_unchanged_frames() {
      let msg_id = 0x5555_1234_5678;
      let rev1 = crate::rows::set_test_entry(msg_id, 0x1000, Some(r#"{"content":"[mark]"}"#));
      assert_eq!(crate::rows::revision(msg_id), rev1);
      // Same allocation tag on an unchanged frame keeps the exact revision.
      let rev1_same = crate::rows::set_test_entry(msg_id, 0x1000, Some(r#"{"content":"[mark]"}"#));
      assert_eq!(rev1_same, rev1);

      let mut state = HoverState {
         hovered:         Some(msg_id),
         entered:         None,
         peeking:         None,
         hover_seq:       7,
         visible_buttons: None,
      };
      let key1 = HoverVisKey {
         message_id: msg_id,
         hover_seq:  7,
         epoch:      3,
         msg_rev:    rev1,
      };
      assert!(store_visible_buttons(&mut state, key1, 3, rev1, vec![11, 22]));
      // Unchanged frame hits cached visibility.
      assert_eq!(
         cached_visible_buttons(&state, msg_id, 3, crate::rows::revision(msg_id)),
         Some(vec![11, 22])
      );

      // An edit allocates a new Message and bumps the message revision.
      let rev2 = crate::rows::set_test_entry(msg_id, 0x2000, Some(r#"{"content":"edited"}"#));
      assert_ne!(rev2, rev1);
      assert_eq!(crate::rows::revision(msg_id), rev2);

      // Lookup immediately rejects the stale visibility cached for rev1.
      assert_eq!(
         cached_visible_buttons(&state, msg_id, 3, crate::rows::revision(msg_id)),
         None
      );
      // Late worker result computed for rev1 is rejected once rev2 is live.
      assert!(!store_visible_buttons(&mut state, key1, 3, rev2, vec![11, 22]));
      assert_eq!(cached_visible_buttons(&state, msg_id, 3, rev2), None);

      // Fresh worker result computed for rev2 is stored and reused on subsequent frames.
      let key2 = HoverVisKey {
         message_id: msg_id,
         hover_seq:  7,
         epoch:      3,
         msg_rev:    rev2,
      };
      assert!(store_visible_buttons(&mut state, key2, 3, rev2, vec![22]));
      assert_eq!(cached_visible_buttons(&state, msg_id, 3, rev2), Some(vec![22]));
   }
}

/// `MessageRow::render` on macOS, arm64 ([`message::message_row`]).
///
/// It takes `x0` the row, `x1`..`x7`, `d0` and one stack word, and returns
/// the 0x20-byte `AnyElement` through `x8`, which a Rust `extern "C"` function
/// returning [`RawAnyElement`] does too, so the detour is native. Extra stack
/// words are read from the caller's frame and passed back unchanged.
#[cfg(arm64_desktop)]
mod arm64 {
   use std::{
      ffi::c_void,
      sync::OnceLock,
   };

   use phoenix_hook::image::Image;
   use phoenix_sigs::locate::message::MessageRow;

   use super::{
      RENDERING,
      RawAnyElement,
      RenderContext,
      decorate,
   };

   type RenderFn = unsafe extern "C" fn(
      row: *const u8,
      a1: usize,
      a2: usize,
      a3: usize,
      a4: usize,
      a5: usize,
      a6: usize,
      a7: usize,
      f0: f64,
      f1: f64,
      f2: f64,
      f3: f64,
      s0: usize,
      s1: usize,
      s2: usize,
      s3: usize,
   ) -> RawAnyElement;

   static ORIG: OnceLock<RenderFn> = OnceLock::new();
   static ROW: OnceLock<MessageRow> = OnceLock::new();

   /// Hooks the row render, returning whether it did.
   pub fn install(image: &Image<'static>, row: MessageRow) -> bool {
      // SAFETY: runs from `prepare` before Discord's threads; `detour` has the
      // render's arm64 signature.
      let Some(orig) = (unsafe {
         crate::hook::<RenderFn>(
            image,
            row.func,
            detour as *const () as usize,
            "desktop accessories: MessageRow hook failed",
         )
      }) else {
         return false;
      };
      let _ = ORIG.set(orig);
      let _ = ROW.set(row);
      log::info!("desktop accessories: hooked MessageRow render {row:x?}");
      true
   }

   type BodyFn = unsafe extern "C" fn(
      *const c_void,
      *mut c_void,
      usize,
      usize,
      usize,
      usize,
      usize,
   ) -> Returned;

   /// What the builder leaves in `x0` and `x1`, passed back as is.
   #[repr(C)]
   struct Returned(usize, usize);

   static BODY: OnceLock<BodyFn> = OnceLock::new();

   pub fn install_body_tint(image: &Image<'static>, func: usize) {
      // SAFETY: runs from `prepare` before Discord's threads; `body_detour` has
      // the builder's arm64 signature.
      let Some(orig) = (unsafe {
         crate::hook::<BodyFn>(
            image,
            func,
            body_detour as *const () as usize,
            "desktop accessories: message body tint hook failed",
         )
      }) else {
         return;
      };
      let _ = BODY.set(orig);
      log::info!("desktop accessories: hooked message body tint @ {func:#x}");
   }

   unsafe extern "C" fn body_detour(
      view: *const c_void,
      config: *mut c_void,
      a2: usize,
      a3: usize,
      a4: usize,
      a5: usize,
      a6: usize,
   ) -> Returned {
      let orig = *BODY.get().expect("the detour only runs once BODY is set");
      // SAFETY: these are the body builder's own arguments, forwarded verbatim.
      unsafe { super::tinting_body(view, config, || orig(view, config, a2, a3, a4, a5, a6)) }
   }

   /// The message the row renders, `row.rc -> Rc<Message>`, and its id.
   ///
   /// # Safety
   ///
   /// `row` is the live row the render was called with.
   unsafe fn row_message(row: *const u8) -> Option<(*const u8, u64)> {
      let at = ROW.get()?;
      // SAFETY: the render loads the `Rc` from `row + rc` and hands
      // `rc + value` to the helper that formats `id`.
      unsafe {
         let rc = row.add(at.rc).cast::<*const u8>().read_unaligned();
         if rc.is_null() {
            return None;
         }
         let message = rc.add(at.value);
         Some((message, message.add(at.message_id).cast::<u64>().read_unaligned()))
      }
   }

   unsafe extern "C" fn detour(
      row: *const u8,
      a1: usize,
      a2: usize,
      a3: usize,
      a4: usize,
      a5: usize,
      a6: usize,
      a7: usize,
      f0: f64,
      f1: f64,
      f2: f64,
      f3: f64,
      s0: usize,
      s1: usize,
      s2: usize,
      s3: usize,
   ) -> RawAnyElement {
      let orig = *ORIG.get().expect("the detour only runs once ORIG is set");
      // SAFETY: only decoded Window and App slots are read from the live render.
      let render = unsafe {
         RenderContext::capture(
            ROW.get().and_then(|row| row.redraw),
            &[row.addr(), a1, a2, a3, a4, a5, a6, a7, s0, s1, s2, s3],
         )
      };
      let (message, id) = if row.is_null() {
         (std::ptr::null(), 0)
      } else {
         // SAFETY: `row` is the render's live row.
         unsafe { row_message(row) }.unwrap_or((std::ptr::null(), 0))
      };
      let valid = (1 << 32..1 << 63).contains(&id);
      if valid {
         // SAFETY: the row's message stays alive while it renders.
         unsafe { crate::rows::rendering(message, id) };
         // `x1` is the frame pointer x86 passes third; the next two are tried
         // too since this ABI is untested.
         crate::double_click::pane::note(id, &[a1, a2, a3]);
      }
      let prev = RENDERING.with(|slot| slot.replace(if valid { id } else { 0 }));
      crate::headers::arm64::clear_last_name_node();
      // SAFETY: forwards every register and the stack words to the render.
      let mut out = unsafe {
         orig(
            row, a1, a2, a3, a4, a5, a6, a7, f0, f1, f2, f3, s0, s1, s2, s3,
         )
      };
      crate::headers::arm64::clear_last_name_node();
      RENDERING.with(|slot| slot.set(prev));
      if valid {
         decorate(&raw mut out, id, render);
      }
      out
   }
}
