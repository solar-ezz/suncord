//! Element layout rules from the active theme, written into Discord's own
//! GPUI `Div`s.
//!
//! A selector like `#member-list-rows { width: 200px; }` parses into a
//! [`LayoutRule`](phoenix_themes::layout::LayoutRule). Every `Div` reaches
//! `Drawable<Div>::request_layout` once per frame before GPUI reads its base
//! style, and `.id(..)` wraps the `Div` in `Stateful`, a second entry. The
//! hooks here read the element id out of `Interactivity`, look the declarations
//! up for the client's mode, and write them into `base_style` before the
//! original runs, so layout and the paint that later reads the same box both
//! see them.
//!
//! The rules table is swapped with an `AtomicPtr` and retired tables are only
//! freed once no reader is inside the previous one, so the theme thread never
//! blocks a frame. No rules leaves a single relaxed atomic load in the hook.
//! The hooks are installed on the first theme that carries layout rules, or
//! when an operator starts element capture for `/themes/elements`. Nothing
//! else installs them: opening `DevTools` or the debug shell only serves what a
//! capture already recorded.

use std::{
   collections::HashMap,
   panic::{
      self,
      AssertUnwindSafe,
   },
   str,
   sync::{
      LazyLock,
      Mutex,
      OnceLock,
      PoisonError,
      atomic::{
         AtomicBool,
         AtomicPtr,
         AtomicU8,
         AtomicU64,
         AtomicUsize,
         Ordering,
      },
   },
};

use phoenix_sigs::locate::div_layout::{
   DivLayoutHook,
   ElementIdLayout,
};
use phoenix_themes::{
   ThemeMode,
   layout::{
      AlignItems,
      Corners,
      Display,
      FlexDirection,
      FlexWrap,
      GapSize,
      JustifyContent,
      LayoutLookup,
      LayoutStyle,
      Length,
      Overflow,
      Position,
      Sides,
   },
};
use serde::Serialize;

use crate::gpui::{
   self,
   Style,
};

/// The longest element id string a rule can match. Discord's ids are short
/// (`member-list-rows`); anything longer is a corrupt or hostile `SharedString`
/// and is skipped.
const MAX_ID: usize = 256;

/// `gpui::SharedString`'s size, which the inline form borrows from.
const SHARED_STRING_LEN: usize = 24;

/// `Length::Auto` in `StyleRefinement`'s 8-byte encoding: the tag word is
/// `DefiniteLength`'s two variants (`0` pixels, `1` rems, `2` fraction) plus
/// `Length::Auto` as `3`, matching gpui's declaration order.
const LENGTH_AUTO: u64 = 3;

/// Taffy's `Display { Block, Flex, Grid, None }`.
const DISPLAY_BLOCK: u8 = 0;
const DISPLAY_FLEX: u8 = 1;
const DISPLAY_GRID: u8 = 2;
const DISPLAY_NONE: u8 = 3;

/// `Position { Relative, Absolute }`.
const POSITION_RELATIVE: u8 = 0;
const POSITION_ABSOLUTE: u8 = 1;

/// `FlexDirection { Row, Column, RowReverse, ColumnReverse }`.
const DIRECTION_ROW: u8 = 0;
const DIRECTION_COLUMN: u8 = 1;
const DIRECTION_ROW_REVERSE: u8 = 2;
const DIRECTION_COLUMN_REVERSE: u8 = 3;

/// `FlexWrap { NoWrap, Wrap, WrapReverse }`.
const WRAP_NONE: u8 = 0;
const WRAP_WRAP: u8 = 1;
const WRAP_REVERSE: u8 = 2;

/// `AlignItems { Start, End, FlexStart, FlexEnd, Center, Baseline, Stretch }`.
const ALIGN_FLEX_START: u8 = 2;
const ALIGN_FLEX_END: u8 = 3;
const ALIGN_CENTER: u8 = 4;
const ALIGN_BASELINE: u8 = 5;
const ALIGN_STRETCH: u8 = 6;

/// `AlignContent`, which `JustifyContent` aliases: `Start`, `End`,
/// `FlexStart`, `FlexEnd`, `Center`, `Stretch`, `SpaceBetween`, `SpaceEvenly`,
/// `SpaceAround`.
const JUSTIFY_FLEX_START: u8 = 2;
const JUSTIFY_FLEX_END: u8 = 3;
const JUSTIFY_CENTER: u8 = 4;
const JUSTIFY_SPACE_BETWEEN: u8 = 6;
const JUSTIFY_SPACE_EVENLY: u8 = 7;
const JUSTIFY_SPACE_AROUND: u8 = 8;

/// `Overflow { Visible, Clip, Hidden, Scroll }`.
const OVERFLOW_VISIBLE: u8 = 0;
const OVERFLOW_HIDDEN: u8 = 2;
const OVERFLOW_SCROLL: u8 = 3;

/// How many distinct element ids the debug shell records.
const MAX_SEEN: usize = 4096;

/// The rules published for the current theme, kept alive while any frame may
/// still be reading it. The mode travels with the rules because a hook must
/// read both from the same commit, not from two atomics a publish can split.
struct Table {
   lookup: LayoutLookup,
   mode:   ThemeMode,
}

/// [`STATE`] bits: whether a rules table is published, and whether element
/// ids are being recorded. The upper bits hold the capture epoch.
const RULES: u64 = 1;
const RECORD: u64 = 2;
const EPOCH_SHIFT: u32 = 2;

/// The rules flag, the record flag and the capture epoch in one word, so a
/// frame reads a consistent pair: a start or stop cannot show it the previous
/// session's epoch with the new session's record bit.
static STATE: AtomicU64 = AtomicU64::new(0);
static TABLE: AtomicPtr<Table> = AtomicPtr::new(std::ptr::null_mut());
/// Frames inside [`with_table`], counted before the table is loaded.
static READERS: AtomicUsize = AtomicUsize::new(0);
/// The client's mode, as an index into [`ThemeMode`]. Only reporting reads
/// this; a hook takes the mode from the table it applies.
static MODE: AtomicU8 = AtomicU8::new(0);

/// Accepts layout snapshots in publish order and holds the retired tables.
/// One instance guards the live table; tests construct their own, so the
/// ordering can be checked without touching the process-wide publication.
struct Publisher {
   /// Generation of the table installed last.
   generation: u64,
   /// Tables replaced by a later publish, freed once `READERS` is zero. Stored
   /// as addresses so the mutex stays `Sync`.
   retired:    Vec<usize>,
}

impl Publisher {
   const fn new() -> Self {
      Self {
         generation: 0,
         retired:    Vec::new(),
      }
   }

   /// Whether `generation` may replace the table installed last. A snapshot
   /// older than the installed one is dropped. Equal generations are accepted:
   /// a mode change that reuses a commit's generation (Discord switching its
   /// own theme) must still replace the table.
   const fn accept(&mut self, generation: u64) -> bool {
      if generation < self.generation {
         return false;
      }
      self.generation = generation;
      true
   }

   fn retire(&mut self, table: usize) {
      self.retired.push(table);
   }

   fn take_retired(&mut self) -> Vec<usize> {
      std::mem::take(&mut self.retired)
   }

   const fn has_retired(&self) -> bool {
      !self.retired.is_empty()
   }
}

/// Set while [`PUBLISHER`] holds retired tables, so the last reader out knows
/// to free them without taking the lock on every frame.
static RETIRED_WAITING: AtomicBool = AtomicBool::new(false);

/// Frees every retired table if no frame can still be reading one.
///
/// Called by `publish` after a swap and by the last reader to leave, so a
/// backlog left by overlapping readers is freed as soon as they are gone,
/// not only at the next publication. A reader entering later only ever loads
/// the table installed now, never a retired one, so a zero count under the
/// publisher lock means the retired tables have no readers left.
fn reclaim(publisher: &mut Publisher) {
   if READERS.load(Ordering::SeqCst) != 0 {
      return;
   }
   for stale in publisher.take_retired() {
      // SAFETY: every retired table was swapped out of `TABLE` before it was
      // retired, and no frame is inside `with_table` now, so none can hold it.
      drop(unsafe { Box::from_raw(stale as *mut Table) });
   }
   RETIRED_WAITING.store(false, Ordering::Release);
}

static PUBLISHER: Mutex<Publisher> = Mutex::new(Publisher::new());

static HOOK_FACTS: OnceLock<DivLayoutHook> = OnceLock::new();
static PLAIN_HOOKED: AtomicBool = AtomicBool::new(false);
static STATEFUL_HOOKED: AtomicBool = AtomicBool::new(false);
static HOOKING: Mutex<()> = Mutex::new(());
static PLAIN_ORIG: AtomicUsize = AtomicUsize::new(0);
static STATEFUL_ORIG: AtomicUsize = AtomicUsize::new(0);

static PLAIN_WARNED: AtomicBool = AtomicBool::new(false);
static STATEFUL_WARNED: AtomicBool = AtomicBool::new(false);
static DEGRADED_WARNED: AtomicBool = AtomicBool::new(false);
static LENGTH_WARNED: AtomicBool = AtomicBool::new(false);

static DIRECTION_WARNED: AtomicBool = AtomicBool::new(false);
static GROW_WARNED: AtomicBool = AtomicBool::new(false);

/// One capture session's counts. The epoch identifies the session: a frame
/// that sampled a previous one must not add to it, and a start or stop bumps
/// it under this lock so that admission is one decision.
#[derive(Default)]
struct Record {
   /// The epoch this session's counts belong to, matching [`STATE`]'s upper
   /// bits while the session is live.
   epoch:   u64,
   /// [`phoenix_runtime::remote::generation`] when the session started. Any
   /// change means the shell was turned off or on, which ends the session even
   /// if no frame saw the shell between the two.
   shell:   u64,
   seen:    HashMap<String, Seen>,
   dropped: u64,
}

impl Record {
   fn begin(&mut self, epoch: u64, shell: u64, clear: bool) {
      self.epoch = epoch;
      self.shell = shell;
      if clear {
         self.seen.clear();
         self.dropped = 0;
      }
   }

   /// Whether a frame that sampled `epoch` still belongs to this session.
   const fn admits(&self, epoch: u64) -> bool {
      self.epoch == epoch
   }

   /// Whether the shell this session started under is still the live one. A
   /// close and reopen moves the generation, ending the session even though
   /// the shell is on again.
   const fn shell_live(&self, shell: u64, on: bool) -> bool {
      on && self.shell == shell
   }

   /// Whether this session holds anything (a live record bit or counts) that
   /// belongs to a shell that is no longer the running one.
   fn outlived_shell(&self, recording: bool, shell: u64, on: bool) -> bool {
      let holds = recording || !self.seen.is_empty() || self.dropped > 0;
      holds && !self.shell_live(shell, on)
   }

   fn add(&mut self, id: &str) {
      if let Some(seen) = self.seen.get_mut(id) {
         seen.count = seen.count.saturating_add(1);
         return;
      }
      if self.seen.len() >= MAX_SEEN {
         self.dropped = self.dropped.saturating_add(1);
         return;
      }
      self.seen.insert(id.to_owned(), Seen { count: 1 });
   }
}

struct Seen {
   count: u64,
}

static RECORDED: LazyLock<Mutex<Record>> = LazyLock::new(|| Mutex::new(Record::default()));

/// One element id the hook saw while an operator had capture on.
#[derive(Serialize)]
pub struct SeenElement {
   pub id:      String,
   pub count:   u64,
   pub matched: bool,
}

/// The `/themes/elements` payload: every id captured, with how often it laid
/// out and whether the rules published for the current mode match it now.
#[derive(Serialize)]
#[expect(
   clippy::struct_excessive_bools,
   reason = "one flag per independent hook, capture and truncation state"
)]
pub struct DebugElements {
   /// Whether layout rules can reach elements by id and capture can record
   /// them: the `Stateful<Div>` entry every `.id(..)` Div goes through is
   /// hooked.
   pub supported: bool,
   /// Whether the plain `Drawable<Div>` entry is hooked.
   pub plain:     bool,
   /// Whether the `Drawable<Stateful<Div>>` entry is hooked.
   pub stateful:  bool,
   /// Only one of the two entries is hooked. Without the stateful one, rules
   /// reach no element with an id; without the plain one, rules still apply
   /// to every identified element.
   pub degraded:  bool,
   pub recording: bool,
   pub mode:      &'static str,
   pub rules:     usize,
   pub truncated: bool,
   pub elements:  Vec<SeenElement>,
}

/// Keeps [`READERS`] counted for as long as a table reference lives, including
/// through an unwind.
struct Readers(());

impl Readers {
   fn enter() -> Self {
      READERS.fetch_add(1, Ordering::SeqCst);
      Self(())
   }
}

impl Drop for Readers {
   fn drop(&mut self) {
      // The last reader out frees what publications retired while it read.
      // `try_lock` keeps the frame from waiting on a publish in progress;
      // that publish runs its own reclaim after the swap, and any later
      // reader's exit tries again.
      if READERS.fetch_sub(1, Ordering::SeqCst) == 1
         && RETIRED_WAITING.load(Ordering::Acquire)
         && let Ok(mut publisher) = PUBLISHER.try_lock()
      {
         reclaim(&mut publisher);
      }
   }
}

/// The `Drawable<Div>::request_layout` signature on x86-64: the drawable, the
/// window, the app, and the `LayoutId` back in `rax`.
type LayoutFn = unsafe extern "C" fn(*mut u8, *mut u8, *mut u8) -> u64;

/// Locates the hook and layout offsets once, during `prepare`. Nothing is
/// hooked until a theme with layout rules or the debug shell asks for it.
pub fn locate(ix: &crate::located::LazyIndex<'_>) {
   // Every write goes through `gpui::style_at`, which needs the decoded
   // `StyleRefinement` layout. Without it the hooks would install and report
   // `supported` while writing nothing, so the feature stays off and the
   // warning marks it failed in patch health.
   if !crate::gpui::located() {
      log::warn!("element style: GPUI builders did not decode, theme layout rules stay off");
      return;
   }
   match crate::located::DIV_LAYOUT.get(ix) {
      Ok(facts) => {
         log::info!(
            "element style: div layout at {:#x} (stateful {:#x?})",
            facts.plain,
            facts.stateful
         );
         let _ = HOOK_FACTS.set(facts);
      }
      Err(err) => log::warn!("element style: {err}, theme layout rules stay off"),
   }
}

/// Publishes `lookup` (or clears the rules when it is empty) and the mode to
/// apply them in, for the commit numbered `generation`.
///
/// The theme thread copies a snapshot under its own lock and publishes it
/// after releasing that lock, so two theme changes can reach here in either
/// order. A snapshot older than the table already installed is dropped, which
/// keeps the last publication equal to the newest commit. Equal generations
/// are accepted: a mode change that reuses a commit's generation (Discord
/// switching its own theme) must still replace the table.
pub fn publish(generation: u64, lookup: Option<&LayoutLookup>, mode: ThemeMode) {
   let snapshot = lookup.filter(|lookup| !lookup.is_empty());
   let mut publisher = PUBLISHER.lock().unwrap_or_else(PoisonError::into_inner);
   if !publisher.accept(generation) {
      log::debug!("element style: dropped stale layout snapshot {generation}");
      return;
   }
   MODE.store(mode_byte(mode), Ordering::Relaxed);
   let fresh = snapshot.map_or(std::ptr::null_mut(), |lookup| {
      Box::into_raw(Box::new(Table {
         lookup: lookup.clone(),
         mode,
      }))
   });
   let old = TABLE.swap(fresh, Ordering::SeqCst);
   // The flag follows the swap. A reader still holding the old flag value
   // loads a table that is either the one just installed or null, and a null
   // table applies nothing, so a clear never leaves superseded rules behind.
   set_flag(RULES, !fresh.is_null());
   if !old.is_null() {
      publisher.retire(old as usize);
   }
   if publisher.has_retired() {
      RETIRED_WAITING.store(true, Ordering::Release);
   }
   // Every reader counts itself before loading the table, so a zero count
   // after the swap means no frame can still hold a retired table; otherwise
   // the last of those readers frees them on its way out.
   reclaim(&mut publisher);
   drop(publisher);
   // A reader that left while this publish held the lock could not take it,
   // so look once more now that it is free.
   if RETIRED_WAITING.load(Ordering::Acquire) {
      reclaim(&mut PUBLISHER.lock().unwrap_or_else(PoisonError::into_inner));
   }
   if snapshot.is_some() {
      let _ = ensure_hooked();
   }
}

/// Starts or stops element capture, which is an explicit operator action:
/// installing the detours here is why neither `DevTools` nor the debug shell may
/// call it. Both directions move to a new session epoch under the record lock,
/// so a frame admitted by the previous session cannot write into the next one.
/// Stopping discards what was recorded, and `reset` clears the counts of a
/// capture left on.
///
/// `shell` is the debug shell generation that accepted the request's
/// connection. A request a closed shell let in changes nothing, installs no
/// hook, and leaves any capture the current shell started untouched.
pub fn capture(record: bool, reset: bool, shell: u64) -> DebugElements {
   if !shell_admits(shell) {
      return debug_elements();
   }
   if record {
      // Ids are read in the stateful detour, so that hook decides whether a
      // session can see anything; the plain entry alone records nothing.
      if !ensure_hooked() {
         // An unsupported build, or the locator or hook missed the stateful
         // entry. Revoke to a stopped session rather than report
         // `recording: true` with an empty table; `supported` says why.
         end_session(shell);
         return debug_elements();
      }
      begin_session(reset, shell);
   } else {
      // Capture is over, so the ids it collected are of no use to a later
      // session and would only mislead a reader of the endpoint.
      end_session(shell);
   }
   debug_elements()
}

/// Whether a request accepted under shell generation `shell` still speaks
/// for the running shell.
fn shell_admits(shell: u64) -> bool {
   admits_start(
      shell,
      phoenix_runtime::remote::generation(),
      phoenix_runtime::remote::enabled(),
   )
}

/// Starts a new capture session. The epoch moves under the record lock, and
/// the record bit is stored with it in one atomic write, so a frame reads
/// either the previous session or this one, never a mix.
#[expect(
   clippy::significant_drop_tightening,
   reason = "the epoch store must stay under the record lock so a frame cannot \
             join a session between its epoch and its record bit"
)]
fn begin_session(clear: bool, admitted: u64) {
   let mut record = RECORDED.lock().unwrap_or_else(PoisonError::into_inner);
   // Checked again under the lock every session change takes: the shell can
   // close while the hooks install. A stale start leaves whatever session is
   // live alone.
   if !shell_admits(admitted) {
      return;
   }
   // A session from a shell that has since closed is over even if it was
   // never told, so a start without `reset` must not carry its counts on.
   end_if_shell_closed(&mut record);
   let epoch = next_epoch();
   record.begin(epoch, admitted, clear);
   set_record_state(epoch, true);
}

/// Whether a capture request admitted under shell generation `admitted` may
/// act while generation `live` is running.
const fn admits_start(admitted: u64, live: u64, on: bool) -> bool {
   on && admitted == live
}

/// Ends the live capture session and discards its counts under the record
/// lock, so a frame already past the record-flag check is rejected by the
/// epoch it sampled. A stop from a closed shell's request does nothing.
#[expect(
   clippy::significant_drop_tightening,
   reason = "the epoch store must stay under the record lock so a frame cannot \
             record after the stop returns"
)]
fn end_session(admitted: u64) {
   let mut record = RECORDED.lock().unwrap_or_else(PoisonError::into_inner);
   if !shell_admits(admitted) {
      return;
   }
   let epoch = next_epoch();
   record.begin(epoch, admitted, true);
   set_record_state(epoch, false);
}

/// The next capture epoch. Callers hold the record lock, and only a start or
/// stop moves the epoch, so the value cannot change between this read and the
/// store that publishes it.
fn next_epoch() -> u64 {
   (STATE.load(Ordering::SeqCst) >> EPOCH_SHIFT).wrapping_add(1)
}

/// Publishes `epoch` with the record bit on or off, keeping the rules bit.
fn set_record_state(epoch: u64, record: bool) {
   let mut current = STATE.load(Ordering::SeqCst);
   loop {
      let next = (current & RULES)
         | (epoch << EPOCH_SHIFT)
         | if record { RECORD } else { 0 };
      match STATE.compare_exchange_weak(current, next, Ordering::AcqRel, Ordering::Acquire) {
         Ok(_) => return,
         Err(seen) => current = seen,
      }
   }
}

/// Ends the live session and discards its counts if the shell it started
/// under has been turned off, or off and on again. Every path that records
/// into, reads, or joins a session calls this under the record lock, so a
/// closed shell's ids are never served or reused, whether or not a frame ran
/// in between.
fn end_if_shell_closed(record: &mut Record) {
   let recording = STATE.load(Ordering::SeqCst) & RECORD != 0;
   let shell = phoenix_runtime::remote::generation();
   if !record.outlived_shell(recording, shell, phoenix_runtime::remote::enabled()) {
      return;
   }
   let epoch = next_epoch();
   record.begin(epoch, shell, true);
   set_record_state(epoch, false);
}

/// What `/themes/elements` returns. Read-only: the detours only exist when an
/// operator started a capture, and each id's `matched` is computed against the
/// rules published for the current mode now, not against the frames that saw
/// it, so a removed rule stops reporting a match while its count stays.
pub fn debug_elements() -> DebugElements {
   // The counts are copied out first: a lookup per id under the record lock
   // would hold up the render path's `record_id` for as long as the operator's
   // request takes.
   // The record bit is read under the same lock as the counts, so a stop
   // cannot land between them and the reply always describes one session.
   let (recording, truncated, seen) = {
      let mut record = RECORDED.lock().unwrap_or_else(PoisonError::into_inner);
      end_if_shell_closed(&mut record);
      (
         STATE.load(Ordering::SeqCst) & RECORD != 0,
         record.dropped > 0,
         record
            .seen
            .iter()
            .map(|(id, seen)| (id.clone(), seen.count))
            .collect::<Vec<_>>(),
      )
   };
   let (mode, rules, elements) = with_table(|table| {
      (
         table.mode,
         table.lookup.len(),
         seen_elements(&seen, Some((&table.lookup, table.mode))),
      )
   })
   .unwrap_or_else(|| (mode(), 0, seen_elements(&seen, None)));
   let mut elements = elements;
   elements.sort_unstable_by(|a, b| b.count.cmp(&a.count).then_with(|| a.id.cmp(&b.id)));
   let plain = PLAIN_HOOKED.load(Ordering::Acquire);
   let stateful = STATEFUL_HOOKED.load(Ordering::Acquire);
   DebugElements {
      supported: stateful,
      plain,
      stateful,
      degraded: plain != stateful,
      recording,
      mode: mode_name(mode),
      rules,
      truncated,
      elements,
   }
}

/// One row per recorded id, `matched` against the rules that are live now.
fn seen_elements(
   seen: &[(String, u64)],
   lookup: Option<(&LayoutLookup, ThemeMode)>,
) -> Vec<SeenElement> {
   seen.iter()
      .map(|(id, count)| SeenElement {
         id:      id.clone(),
         count:   *count,
         matched: lookup.is_some_and(|(lookup, mode)| lookup.style_for(id, mode).is_some()),
      })
      .collect()
}

fn set_flag(flag: u64, on: bool) {
   let mut current = STATE.load(Ordering::Acquire);
   loop {
      let next = if on { current | flag } else { current & !flag };
      match STATE.compare_exchange_weak(current, next, Ordering::AcqRel, Ordering::Acquire) {
         Ok(_) => return,
         Err(seen) => current = seen,
      }
   }
}

fn with_table<R>(work: impl FnOnce(&Table) -> R) -> Option<R> {
   let _readers = Readers::enter();
   let table = TABLE.load(Ordering::SeqCst);
   if table.is_null() {
      return None;
   }
   // SAFETY: `publish` frees a retired table only after a swap with `READERS`
   // at zero, and this frame counted itself before loading, so `table` is
   // still allocated and is never mutated after publication.
   Some(work(unsafe { &*table }))
}

const fn mode_byte(mode: ThemeMode) -> u8 {
   match mode {
      ThemeMode::Dark => 0,
      ThemeMode::Light => 1,
   }
}

fn mode() -> ThemeMode {
   if MODE.load(Ordering::Relaxed) == 0 {
      ThemeMode::Dark
   } else {
      ThemeMode::Light
   }
}

const fn mode_name(mode: ThemeMode) -> &'static str {
   match mode {
      ThemeMode::Dark => "dark",
      ThemeMode::Light => "light",
   }
}

/// Whether every entry the locator found is hooked, which is the point where
/// another attempt cannot add anything.
fn complete(facts: &DivLayoutHook) -> bool {
   PLAIN_HOOKED.load(Ordering::Acquire)
      && (STATEFUL_HOOKED.load(Ordering::Acquire) || facts.stateful.is_none())
}

/// Installs the Div detours. Both entries are tracked separately: `.id(..)`
/// wraps a Div in `Stateful`, so the stateful copy is the one every identified
/// element goes through, and a plain hook alone covers no element a theme can
/// name. A failed entry is retried on the next publish or capture start, and
/// the hook crate's unique mode refuses a second hook on an entry already
/// installed, so the retry cannot double-hook. Returns whether the stateful
/// entry, the one ids are read through, is hooked.
fn ensure_hooked() -> bool {
   let Some(facts) = HOOK_FACTS.get() else {
      return false;
   };
   if complete(facts) {
      return STATEFUL_HOOKED.load(Ordering::Acquire);
   }
   let _held = HOOKING.lock().unwrap_or_else(PoisonError::into_inner);
   if complete(facts) {
      return STATEFUL_HOOKED.load(Ordering::Acquire);
   }
   let Some(state) = phoenix_runtime::state() else {
      // The runtime is not up yet (a saved theme loads before it starts);
      // `started` and the next apply publish again.
      return false;
   };
   // `.id(..)` produces `Stateful<Div>`, so that copy is the one ids go
   // through and is tried first.
   if let Some(stateful) = facts.stateful
      && !STATEFUL_HOOKED.load(Ordering::Acquire)
   {
      // SAFETY: `stateful` is `Drawable<Stateful<Div>>::request_layout` as the
      // locator decoded it, and the detour forwards its three arguments.
      match unsafe { state.image.hook_entry(stateful, stateful_detour as *const () as usize) } {
         Ok(orig) => {
            STATEFUL_ORIG.store(orig, Ordering::Release);
            STATEFUL_HOOKED.store(true, Ordering::Release);
            log::info!("element style: hooked stateful div request_layout @ {stateful:#x}");
         }
         Err(err) => {
            if !STATEFUL_WARNED.swap(true, Ordering::Relaxed) {
               log::warn!("element style: hooking stateful request_layout: {err}");
            }
         }
      }
   }
   if !PLAIN_HOOKED.load(Ordering::Acquire) {
      // SAFETY: `facts.plain` is `Drawable<Div>::request_layout`, and the
      // detour forwards its three arguments.
      match unsafe { state.image.hook_entry(facts.plain, plain_detour as *const () as usize) } {
         Ok(orig) => {
            PLAIN_ORIG.store(orig, Ordering::Release);
            PLAIN_HOOKED.store(true, Ordering::Release);
            log::info!("element style: hooked div request_layout @ {:#x}", facts.plain);
         }
         Err(err) => {
            if !PLAIN_WARNED.swap(true, Ordering::Relaxed) {
               log::warn!("element style: hooking request_layout: {err}");
            }
         }
      }
   }
   let plain = PLAIN_HOOKED.load(Ordering::Acquire);
   let stateful = STATEFUL_HOOKED.load(Ordering::Acquire);
   if plain && !stateful {
      warn_once(
         &DEGRADED_WARNED,
         "only the plain Div entry is hooked, so layout rules reach no element \
          with an id and /themes/elements reports degraded",
      );
   } else if stateful && !plain {
      warn_once(
         &DEGRADED_WARNED,
         "only the stateful Div entry is hooked; rules still reach every \
          element with an id, and /themes/elements reports degraded",
      );
   }
   stateful
}

/// The trampoline a hook stored, waiting out the few instructions between the
/// jump being written and the address being published.
fn original(slot: &AtomicUsize) -> usize {
   let mut orig = slot.load(Ordering::Acquire);
   while orig == 0 {
      std::thread::yield_now();
      orig = slot.load(Ordering::Acquire);
   }
   orig
}

unsafe extern "C" fn plain_detour(drawable: *mut u8, window: *mut u8, app: *mut u8) -> u64 {
   tune(drawable);
   // SAFETY: the trampoline runs the hooked wrapper's displaced instructions
   // and takes the same arguments and return slot.
   let orig = unsafe { std::mem::transmute::<usize, LayoutFn>(original(&PLAIN_ORIG)) };
   // SAFETY: forwarded unchanged from the caller.
   unsafe { orig(drawable, window, app) }
}

unsafe extern "C" fn stateful_detour(drawable: *mut u8, window: *mut u8, app: *mut u8) -> u64 {
   tune(drawable);
   // SAFETY: the trampoline runs the hooked wrapper's displaced instructions
   // and takes the same arguments and return slot.
   let orig = unsafe { std::mem::transmute::<usize, LayoutFn>(original(&STATEFUL_ORIG)) };
   // SAFETY: forwarded unchanged from the caller.
   unsafe { orig(drawable, window, app) }
}

/// Applies the theme's rules to one `Drawable<Div>`'s base style before GPUI
/// reads it. A panic must not escape into Discord, so the work is fenced.
fn tune(drawable: *mut u8) {
   let state = STATE.load(Ordering::Relaxed);
   if state & (RULES | RECORD) == 0 || drawable.is_null() {
      return;
   }
   let Some(facts) = HOOK_FACTS.get() else {
      return;
   };
   // The epoch is part of the same load as the record bit, so a frame admitted
   // by one session records under that session or not at all.
   let epoch = (state & RECORD != 0).then_some(state >> EPOCH_SHIFT);
   let _ = panic::catch_unwind(AssertUnwindSafe(|| {
      // SAFETY: `drawable` is the live `Drawable<Div>` the hooked wrapper was
      // called with, and `facts` offsets were decoded from this binary.
      unsafe { tune_div(drawable, facts, epoch) }
   }));
}

/// # Safety
///
/// `drawable` is a live `Drawable<Div>` the hooked `request_layout` was called
/// with.
unsafe fn tune_div(drawable: *mut u8, facts: &DivLayoutHook, epoch: Option<u64>) {
   // SAFETY: the caller's drawable holds the `Div` at the decoded offset.
   let div = unsafe { drawable.add(facts.element) };
   // SAFETY: `Div::interactivity` is the boxed `Interactivity` pointer at the
   // decoded offset.
   let boxed = unsafe {
      div.add(facts.interactivity)
         .cast::<usize>()
         .read_unaligned()
   };
   if boxed == 0 {
      return;
   }
   // SAFETY: the non-null box belongs to this live `Div`.
   let interactivity = std::ptr::with_exposed_provenance::<u8>(boxed);
   // SAFETY: `element_id` is the `Option<ElementId>` offset in the box.
   let id_at = unsafe { interactivity.add(facts.element_id) };
   // SAFETY: the tag byte starts the option.
   if unsafe { id_at.read() } == facts.id.none {
      return;
   }
   let mut buffer = [0u8; MAX_ID];
   // SAFETY: `id_at` is the live `Option<ElementId>` and `buffer` is local.
   let Some(id) = (unsafe { element_id(id_at, &facts.id, &mut buffer) }) else {
      return;
   };
   // Rules and mode come from one table entry, so a frame never applies one
   // commit's rules in another's mode.
   let (style, mode) = with_table(|table| (table.lookup.style_for(id, table.mode), table.mode))
      .unwrap_or_else(|| (None, mode()));
   if let Some(epoch) = epoch {
      record_id(id, epoch);
   }
   let Some(style) = style else {
      return;
   };
   // SAFETY: `base_style` holds the boxed `StyleRefinement` pointer of the
   // current `Div`, the same box `Div::style_mut` hands out.
   let base = unsafe {
      interactivity.add(facts.base_style)
         .cast::<usize>()
         .read_unaligned()
   };
   if base == 0 {
      return;
   }
   // SAFETY: `base` is the non-null boxed `StyleRefinement` the live `Div`'s
   // `Interactivity` owns, sized by the layout the locator decoded, and both
   // stay live for this frame's layout pass while `writer` is used. GPUI only
   // reads it in the `request_layout` this detour runs ahead of, on this same
   // thread, so nothing else touches it until `apply` returns.
   let Some(writer) =
      (unsafe { gpui::style_at(std::ptr::with_exposed_provenance_mut::<u8>(base)) })
   else {
      return;
   };
   apply(&writer, &style, mode);
}

/// Reads an `ElementId::Name` or `ElementId::NamedInteger` into `buffer`.
///
/// # Safety
///
/// `id` points to a live `ElementId` of at least `layout.size` bytes, and
/// `layout` was decoded from the same build.
unsafe fn element_id<'a>(
   id: *const u8,
   layout: &ElementIdLayout,
   buffer: &'a mut [u8; MAX_ID],
) -> Option<&'a str> {
   // SAFETY: the caller's element id, whose tag byte starts it.
   let tag = unsafe { id.read() };
   let at = if tag == layout.name {
      layout.name_string
   } else if tag == layout.named_integer {
      layout.named_string
   } else {
      // View, Integer, Uuid, FocusHandle, Path, CodeLocation, NamedChild and
      // OpaqueId carry nothing a theme can name.
      return None;
   };
   if at.checked_add(SHARED_STRING_LEN)? > layout.size {
      return None;
   }
   // SAFETY: the bounds check above keeps the `SharedString` inside the enum.
   unsafe { shared_string(id.add(at), buffer) }
}

/// Copies a `SharedString`'s text into `buffer` and returns it as a `&str`.
///
/// # Safety
///
/// `ss` points to a live `SharedString`.
unsafe fn shared_string(ss: *const u8, buffer: &mut [u8; MAX_ID]) -> Option<&str> {
   // SAFETY: the caller's `SharedString`, whose first byte is always its tag.
   let tag = unsafe { ss.read() };
   // The pointer and length words exist only in the pointer forms; an inline
   // string keeps its text there, possibly with uninitialized padding, so
   // they are read only once the tag says they hold words.
   // SAFETY: called only for a `STATIC` or `ARC` tag, where the 8 bytes at
   // +8 are the text pointer and the 8 at +16 its length, both inside the
   // 24-byte `SharedString`.
   let words = || unsafe {
      (
         ss.add(8).cast::<usize>().read_unaligned(),
         ss.add(16).cast::<usize>().read_unaligned(),
      )
   };
   let (source, len) = if tag == gpui::SharedString::STATIC {
      let (inner, len) = words();
      (std::ptr::with_exposed_provenance::<u8>(inner), len)
   } else if tag == gpui::SharedString::ARC {
      let (inner, len) = words();
      // `ArcInner<str>`: strong and weak counts, then the bytes.
      if inner == 0 {
         return None;
      }
      // SAFETY: the arc's allocation holds 16 bytes before its text.
      (
         unsafe { std::ptr::with_exposed_provenance::<u8>(inner).add(16) },
         len,
      )
   } else if tag < gpui::SharedString::STATIC {
      // The tag is the inline length, and the bytes follow it.
      // SAFETY: the inline form stores up to 23 bytes after the tag.
      (unsafe { ss.add(1) }, usize::from(tag))
   } else {
      return None;
   };
   if source.is_null() || len == 0 || len > MAX_ID {
      return None;
   }
   // SAFETY: `source` points at `len` bytes of text, either in the string's
   // own allocation or inside the `SharedString` buffer, and `buffer` holds
   // `MAX_ID` bytes.
   unsafe { std::ptr::copy_nonoverlapping(source, buffer.as_mut_ptr(), len) };
   str::from_utf8(&buffer[..len]).ok()
}

fn record_id(id: &str, epoch: u64) {
   let mut record = RECORDED.lock().unwrap_or_else(PoisonError::into_inner);
   // A start or stop moved on since this frame sampled the epoch, so its work
   // belongs to a session that is over.
   if !record.admits(epoch) {
      return;
   }
   // Shell shutdown is a capture boundary even when no frame saw the shell
   // off: the generation moved, so the session is over and its counts are
   // discarded here, under the same lock a frame records through.
   let epoch_before = record.epoch;
   end_if_shell_closed(&mut record);
   if record.epoch != epoch_before {
      return;
   }
   record.add(id);
}

/// What a `StyleRefinement` field can hold. GPUI types each length field
/// differently, and a JSON theme can carry a length the field has no variant
/// for: `gap` is `Size<DefiniteLength>` with no `auto`, and padding, border
/// widths and corner radii are stored as pixels only. Writing a tag a field
/// cannot hold would leave GPUI reading an enum discriminant that does not
/// exist, so the declaration is dropped instead.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LengthField {
   /// `Option<Length>`: pixels, a fraction of the parent, or `auto`.
   Length,
   /// `Size<DefiniteLength>`: pixels or a fraction, no `auto`.
   Definite,
   /// Pixels only.
   Pixels,
}

/// Writes every set declaration of `rules` into `style`.
fn apply(style: &Style, rules: &LayoutStyle, mode: ThemeMode) {
   let at = style.at;
   if let Some(display) = rules.display {
      style.set(at.display, display_byte(display));
   }
   if let Some(position) = rules.position {
      style.set(at.position, position_byte(position));
   }
   put_length(style, at.size[0], rules.width, LengthField::Length);
   put_length(style, at.size[1], rules.height, LengthField::Length);
   put_length(style, at.min_size[0], rules.min_width, LengthField::Length);
   put_length(style, at.min_size[1], rules.min_height, LengthField::Length);
   put_length(style, at.max_size[0], rules.max_width, LengthField::Length);
   put_length(style, at.max_size[1], rules.max_height, LengthField::Length);
   put_edges(style, &at.padding, &rules.padding, LengthField::Pixels);
   put_edges(style, &at.inset, &rules.inset, LengthField::Length);
   put_edges(
      style,
      &at.border_widths,
      &rules.border_width,
      LengthField::Pixels,
   );
   put_gap(style, &rules.gap);
   if let Some(color) = rules.border_color.and_then(|color| color.resolve(mode)) {
      style.hsla(at.border_color, hsla(color));
   }
   if let Some(color) = rules.background.and_then(|color| color.resolve(mode)) {
      style.solid_background(hsla(color));
   }
   if !rules.border_radius.is_empty() {
      put_corners(style, &rules.border_radius);
   }
   if let Some(overflow) = rules.overflow_x {
      style.set(at.overflow_x, overflow_byte(overflow));
   }
   if let Some(overflow) = rules.overflow_y {
      style.set(at.overflow_y, overflow_byte(overflow));
   }
   if let Some(wrap) = rules.flex_wrap {
      style.set(at.flex_wrap, wrap_byte(wrap));
   }
   if let Some(items) = rules.align_items {
      style.set(at.align_items, align_byte(items));
   }
   if let Some(justify) = rules.justify_content {
      style.set(at.justify_content, justify_byte(justify));
   }
   if let Some(direction) = rules.flex_direction {
      if let Some(field) = at.flex_direction {
         style.set(field, direction_byte(direction));
      } else {
         warn_once(&DIRECTION_WARNED, "flex-direction is not in this build's StyleRefinement");
      }
   }
   if let Some(grow) = rules.flex_grow.filter(|value| value.is_finite()) {
      if let Some(field) = at.flex_grow {
         style.float(field, grow);
      } else {
         warn_once(&GROW_WARNED, "flex-grow is not in this build's StyleRefinement");
      }
   }
   if let Some(shrink) = rules.flex_shrink.filter(|value| value.is_finite()) {
      style.float(at.flex_shrink, shrink);
   }
   if let Some(opacity) = rules.opacity.filter(|value| value.is_finite()) {
      style.float(at.opacity, opacity.clamp(0.0, 1.0));
   }
}

fn warn_once(flag: &AtomicBool, message: &str) {
   if !flag.swap(true, Ordering::Relaxed) {
      log::warn!("element style: {message}");
   }
}

fn put_length(style: &Style, field: usize, length: Option<Length>, into: LengthField) {
   let Some(length) = length else {
      return;
   };
   match encode_length(length, into) {
      Some(encoded) => style.length(field, encoded),
      None => warn_once(
         &LENGTH_WARNED,
         "a layout length does not fit its GPUI field (auto or percent where only pixels \
          fit, or a non-finite value), skipping it",
      ),
   }
}

/// `Length` in `StyleRefinement`'s 8-byte form: the value's `f32` bits in the
/// high word and the unit tag in the low word.
fn encode_length(length: Length, into: LengthField) -> Option<u64> {
   match (length, into) {
      (Length::Px(px), _) if px.is_finite() => Some(gpui::gpui_px(px)),
      // GPUI has no percent length; a fraction of the parent is the same
      // intent for every property that accepts one.
      (Length::Percent(percent), LengthField::Length | LengthField::Definite)
         if percent.is_finite() =>
      {
         Some(gpui::fraction(percent / 100.0))
      }
      (Length::Auto, LengthField::Length) => Some(LENGTH_AUTO),
      (Length::Px(_) | Length::Percent(_) | Length::Auto, _) => None,
   }
}

fn put_edges(style: &Style, fields: &[usize; 4], sides: &Sides, into: LengthField) {
   for (field, value) in fields
      .iter()
      .zip([sides.top, sides.right, sides.bottom, sides.left])
   {
      put_length(style, *field, value, into);
   }
}

fn put_corners(style: &Style, corners: &Corners) {
   for (field, value) in style.at.corner_radii.iter().zip([
      corners.top_left,
      corners.top_right,
      corners.bottom_right,
      corners.bottom_left,
   ]) {
      put_length(style, *field, value, LengthField::Pixels);
   }
}

/// `gap` is `Size<DefiniteLength>`: width is the column gap, height the row
/// gap, so the theme's row goes to the second field.
fn put_gap(style: &Style, gap: &GapSize) {
   let [column, row] = style.at.gap;
   put_length(style, column, gap.column, LengthField::Definite);
   put_length(style, row, gap.row, LengthField::Definite);
}

fn hsla(color: phoenix_themes::Color) -> [f32; 4] {
   let hsla = color.to_hsla();
   [hsla.h, hsla.s, hsla.l, hsla.a]
}

const fn display_byte(display: Display) -> u8 {
   match display {
      Display::Block => DISPLAY_BLOCK,
      Display::Flex => DISPLAY_FLEX,
      Display::Grid => DISPLAY_GRID,
      Display::None => DISPLAY_NONE,
   }
}

const fn position_byte(position: Position) -> u8 {
   match position {
      Position::Relative => POSITION_RELATIVE,
      Position::Absolute => POSITION_ABSOLUTE,
   }
}

const fn direction_byte(direction: FlexDirection) -> u8 {
   match direction {
      FlexDirection::Row => DIRECTION_ROW,
      FlexDirection::Column => DIRECTION_COLUMN,
      FlexDirection::RowReverse => DIRECTION_ROW_REVERSE,
      FlexDirection::ColumnReverse => DIRECTION_COLUMN_REVERSE,
   }
}

const fn wrap_byte(wrap: FlexWrap) -> u8 {
   match wrap {
      FlexWrap::NoWrap => WRAP_NONE,
      FlexWrap::Wrap => WRAP_WRAP,
      FlexWrap::WrapReverse => WRAP_REVERSE,
   }
}

const fn align_byte(items: AlignItems) -> u8 {
   match items {
      AlignItems::FlexStart => ALIGN_FLEX_START,
      AlignItems::FlexEnd => ALIGN_FLEX_END,
      AlignItems::Center => ALIGN_CENTER,
      AlignItems::Baseline => ALIGN_BASELINE,
      AlignItems::Stretch => ALIGN_STRETCH,
   }
}

const fn justify_byte(justify: JustifyContent) -> u8 {
   match justify {
      JustifyContent::FlexStart => JUSTIFY_FLEX_START,
      JustifyContent::FlexEnd => JUSTIFY_FLEX_END,
      JustifyContent::Center => JUSTIFY_CENTER,
      JustifyContent::SpaceBetween => JUSTIFY_SPACE_BETWEEN,
      JustifyContent::SpaceAround => JUSTIFY_SPACE_AROUND,
      JustifyContent::SpaceEvenly => JUSTIFY_SPACE_EVENLY,
   }
}

const fn overflow_byte(overflow: Overflow) -> u8 {
   match overflow {
      Overflow::Visible => OVERFLOW_VISIBLE,
      Overflow::Hidden => OVERFLOW_HIDDEN,
      Overflow::Scroll => OVERFLOW_SCROLL,
   }
}

#[cfg(test)]
mod tests {
   use phoenix_sigs::locate::{
      div_layout::ElementIdLayout,
      gpui_layout::StyleOffsets,
   };
   use phoenix_themes::layout::{
      ColorValue,
      ElementSelector,
      LayoutRule,
   };

   use super::*;

   const NAME: u8 = 2;
   const NAMED_INTEGER: u8 = 5;
   const NOT_UTF8: [u8; 2] = [0xff, 0xfe];

   fn id_layout() -> ElementIdLayout {
      ElementIdLayout {
         size:          0x28,
         none:          0xFF,
         name:          NAME,
         named_integer: NAMED_INTEGER,
         name_string:   8,
         named_value:   8,
         named_string:  0x10,
      }
   }

   fn write_static(element: &mut [u8; 0x28], at: usize, text: &'static str) {
      element[at] = gpui::SharedString::STATIC;
      element[at + 8..at + 16].copy_from_slice(&(text.as_ptr() as usize).to_ne_bytes());
      element[at + 16..at + 24].copy_from_slice(&text.len().to_ne_bytes());
   }

   fn decode(element: &[u8; 0x28]) -> Option<String> {
      let mut buffer = [0u8; MAX_ID];
      // SAFETY: `element` holds an `ElementId` laid out like the real build's,
      // and `buffer` is a local `MAX_ID` byte scratch.
      unsafe { element_id(element.as_ptr(), &id_layout(), &mut buffer) }
         .map(str::to_owned)
   }

   #[test]
   fn decodes_name_shared_strings() {
      let mut element = [0u8; 0x28];
      element[0] = NAME;
      write_static(&mut element, 8, "member-list-rows");
      assert_eq!(decode(&element).as_deref(), Some("member-list-rows"));

      let text = "inline-id";
      let mut inline = [0u8; 0x28];
      inline[0] = NAME;
      inline[8] = u8::try_from(text.len()).expect("short");
      inline[9..9 + text.len()].copy_from_slice(text.as_bytes());
      // The length word is garbage for the inline form; the tag is the length.
      inline[24..32].copy_from_slice(&999_usize.to_ne_bytes());
      assert_eq!(decode(&inline).as_deref(), Some(text));

      let text = "arc-element-id";
      let mut inner = vec![0u8; 16 + text.len()];
      inner[16..].copy_from_slice(text.as_bytes());
      let mut arc = [0u8; 0x28];
      arc[0] = NAME;
      arc[8] = gpui::SharedString::ARC;
      arc[16..24].copy_from_slice(&(inner.as_ptr() as usize).to_ne_bytes());
      arc[24..32].copy_from_slice(&text.len().to_ne_bytes());
      assert_eq!(decode(&arc).as_deref(), Some(text));
   }

   #[test]
   fn decodes_named_integer_names() {
      let mut element = [0u8; 0x28];
      element[0] = NAMED_INTEGER;
      element[8..16].copy_from_slice(&7_u64.to_ne_bytes());
      write_static(&mut element, 0x10, "member");
      assert_eq!(decode(&element).as_deref(), Some("member"));
   }

   #[test]
   fn skips_ids_it_cannot_name() {
      let mut none = [0u8; 0x28];
      none[0] = 0xFF;
      assert_eq!(decode(&none), None);

      let mut unknown = [0u8; 0x28];
      unknown[0] = 9;
      assert_eq!(decode(&unknown), None);

      let mut empty = [0u8; 0x28];
      empty[0] = NAME;
      write_static(&mut empty, 8, "");
      assert_eq!(decode(&empty), None);

      let mut long = [0u8; 0x28];
      long[0] = NAME;
      long[8] = gpui::SharedString::STATIC;
      long[16..24].copy_from_slice(&(MAX_ID + 1).to_ne_bytes());
      long[24..32].copy_from_slice(&(MAX_ID + 1).to_ne_bytes());
      assert_eq!(decode(&long), None);

      let mut bad_tag = [0u8; 0x28];
      bad_tag[0] = NAME;
      bad_tag[8] = 0x77;
      assert_eq!(decode(&bad_tag), None);

      let mut bad_utf8 = [0u8; 0x28];
      bad_utf8[0] = NAME;
      bad_utf8[8] = gpui::SharedString::STATIC;
      bad_utf8[16..24].copy_from_slice(&(NOT_UTF8.as_ptr() as usize).to_ne_bytes());
      bad_utf8[24..32].copy_from_slice(&2_usize.to_ne_bytes());
      assert_eq!(decode(&bad_utf8), None);

      let mut null = [0u8; 0x28];
      null[0] = NAME;
      null[8] = gpui::SharedString::STATIC;
      null[24..32].copy_from_slice(&4_usize.to_ne_bytes());
      assert_eq!(decode(&null), None);
   }

   #[test]
   fn skips_ids_past_the_enum() {
      let mut element = [0u8; 0x28];
      element[0] = NAME;
      write_static(&mut element, 8, "a");
      let mut layout = id_layout();
      layout.name_string = 0x20;
      let mut buffer = [0u8; MAX_ID];
      // SAFETY: `element` is a live buffer, and the offset check in
      // `element_id` rejects the reading before it happens.
      assert_eq!(
         unsafe { element_id(element.as_ptr(), &layout, &mut buffer) },
         None
      );
   }

   fn style_offsets() -> StyleOffsets {
      StyleOffsets {
         bytes:           0x400,
         font_size:       0x000,
         line_height:     0x008,
         font_family:     0x010,
         font_weight:     Some(0x028),
         text_color:      0x030,
         white_space:     0x044,
         flex_shrink:     0x048,
         flex_direction:  Some(0x188),
         flex_grow:       Some(0x190),
         opacity:         0x058,
         background:      0x060,
         border_color:    0x0a8,
         overflow_x:      0x0bc,
         restrict_scroll: Some(0x0bd),
         overflow_y:      0x0be,
         position:        0x0c0,
         flex_wrap:       0x0c1,
         display:         0x0c2,
         align_items:     0x0c3,
         justify_content: 0x0c4,
         mouse_cursor:    0x0c5,
         border_widths:   [0x0c8, 0x0d0, 0x0d8, 0x0e0],
         corner_radii:    [0x0e8, 0x0f0, 0x0f8, 0x100],
         padding:         [0x108, 0x110, 0x118, 0x120],
         inset:           [0x128, 0x130, 0x138, 0x140],
         gap:             [0x148, 0x150],
         size:            [0x158, 0x160],
         min_size:        [0x168, 0x170],
         max_size:        [0x178, 0x180],
      }
   }

   fn word(buffer: &[u8], at: usize) -> u64 {
      u64::from_ne_bytes(buffer[at..at + 8].try_into().expect("word"))
   }

   fn float(buffer: &[u8], at: usize) -> f32 {
      f32::from_bits(u32::from_ne_bytes(
         buffer[at..at + 4].try_into().expect("word"),
      ))
   }

   fn full_style() -> LayoutStyle {
      LayoutStyle {
         display:         Some(Display::None),
         width:           Some(Length::Px(200.0)),
         height:          Some(Length::Percent(50.0)),
         min_width:       Some(Length::Auto),
         min_height:      None,
         max_width:       None,
         max_height:      Some(Length::Px(10.0)),
         padding:         Sides {
            top:    Some(Length::Px(4.0)),
            right:  Some(Length::Px(6.0)),
            bottom: None,
            left:   Some(Length::Px(8.0)),
         },
         gap:             GapSize {
            row:    Some(Length::Px(2.0)),
            column: Some(Length::Px(3.0)),
         },
         position:        Some(Position::Absolute),
         inset:           Sides {
            top:    Some(Length::Px(1.0)),
            right:  None,
            bottom: None,
            left:   None,
         },
         flex_direction:  Some(FlexDirection::Column),
         flex_wrap:       Some(FlexWrap::Wrap),
         flex_grow:       Some(2.0),
         flex_shrink:     Some(0.0),
         align_items:     Some(AlignItems::Center),
         justify_content: Some(JustifyContent::SpaceBetween),
         opacity:         Some(0.5),
         border_width:    Sides {
            top:    Some(Length::Px(1.0)),
            right:  None,
            bottom: None,
            left:   None,
         },
         border_color:    Some(ColorValue::Fixed(phoenix_themes::Color::rgb(0x11, 0x22, 0x33))),
         border_radius:   Corners {
            top_left:     Some(Length::Px(24.0)),
            top_right:    None,
            bottom_right: None,
            bottom_left:  None,
         },
         background:      Some(ColorValue::Fixed(phoenix_themes::Color::rgb(0xff, 0x00, 0x00))),
         overflow_x:      Some(Overflow::Hidden),
         overflow_y:      Some(Overflow::Scroll),
      }
   }

   #[test]
   fn applies_every_writable_property() {
      let offsets: &'static StyleOffsets = Box::leak(Box::new(style_offsets()));
      let mut buffer = vec![0u8; offsets.bytes];
      // SAFETY: `buffer` is a live `Vec` of `offsets.bytes` bytes that outlives
      // `style`.
      let style = unsafe { Style::from_ptr(buffer.as_mut_ptr(), offsets) };
      let rules = full_style();
      apply(&style, &rules, ThemeMode::Dark);

      assert_eq!(buffer[offsets.display], DISPLAY_NONE);
      assert_eq!(word(&buffer, offsets.size[0]), gpui::gpui_px(200.0));
      assert_eq!(word(&buffer, offsets.size[1]), gpui::fraction(0.5));
      assert_eq!(word(&buffer, offsets.min_size[0]), LENGTH_AUTO);
      assert_eq!(word(&buffer, offsets.min_size[1]), 0);
      assert_eq!(word(&buffer, offsets.max_size[1]), gpui::gpui_px(10.0));
      assert_eq!(word(&buffer, offsets.padding[0]), gpui::gpui_px(4.0));
      assert_eq!(word(&buffer, offsets.padding[1]), gpui::gpui_px(6.0));
      assert_eq!(word(&buffer, offsets.padding[2]), 0);
      assert_eq!(word(&buffer, offsets.padding[3]), gpui::gpui_px(8.0));
      // Width is the column gap and height the row gap.
      assert_eq!(word(&buffer, offsets.gap[0]), gpui::gpui_px(3.0));
      assert_eq!(word(&buffer, offsets.gap[1]), gpui::gpui_px(2.0));
      assert_eq!(buffer[offsets.position], POSITION_ABSOLUTE);
      assert_eq!(word(&buffer, offsets.inset[0]), gpui::gpui_px(1.0));
      assert_eq!(word(&buffer, offsets.inset[1]), 0);
      assert_eq!(
         buffer[offsets.flex_direction.expect("direction")],
         DIRECTION_COLUMN
      );
      assert_eq!(buffer[offsets.flex_wrap], WRAP_WRAP);
      let grow = offsets.flex_grow.expect("grow");
      assert_eq!(u32::from_ne_bytes(buffer[grow..grow + 4].try_into().expect("tag")), 1);
      assert!((float(&buffer, grow + 4) - 2.0).abs() < f32::EPSILON);
      let shrink = offsets.flex_shrink;
      assert_eq!(
         u32::from_ne_bytes(buffer[shrink..shrink + 4].try_into().expect("tag")),
         1
      );
      assert!(float(&buffer, shrink + 4).abs() < f32::EPSILON);
      assert_eq!(buffer[offsets.align_items], ALIGN_CENTER);
      assert_eq!(buffer[offsets.justify_content], JUSTIFY_SPACE_BETWEEN);
      assert!((float(&buffer, offsets.opacity + 4) - 0.5).abs() < f32::EPSILON);
      assert_eq!(word(&buffer, offsets.border_widths[0]), gpui::gpui_px(1.0));
      assert_eq!(
         u32::from_ne_bytes(
            buffer[offsets.border_color..offsets.border_color + 4]
               .try_into()
               .expect("tag")
         ),
         1
      );
      assert_eq!(
         word(&buffer, offsets.corner_radii[0]),
         gpui::gpui_px(24.0)
      );
      assert_eq!(word(&buffer, offsets.background), 0);
      let background = offsets.background + 8;
      let got = [
         float(&buffer, background),
         float(&buffer, background + 4),
         float(&buffer, background + 8),
         float(&buffer, background + 12),
      ];
      let expected = hsla(phoenix_themes::Color::rgb(0xff, 0x00, 0x00));
      for (got, expected) in got.iter().zip(expected) {
         assert!((got - expected).abs() < 1e-6, "{got} != {expected}");
      }
      assert_eq!(buffer[offsets.overflow_x], OVERFLOW_HIDDEN);
      assert_eq!(buffer[offsets.overflow_y], OVERFLOW_SCROLL);
   }

   #[test]
   fn applying_twice_writes_the_same_bytes() {
      let offsets: &'static StyleOffsets = Box::leak(Box::new(style_offsets()));
      let mut buffer = vec![0u8; offsets.bytes];
      // SAFETY: `buffer` is a live `Vec` of `offsets.bytes` bytes that outlives
      // `style`.
      let style = unsafe { Style::from_ptr(buffer.as_mut_ptr(), offsets) };
      apply(&style, &full_style(), ThemeMode::Dark);
      let once = buffer.clone();
      apply(&style, &full_style(), ThemeMode::Dark);
      assert_eq!(buffer, once);
   }

   #[test]
   fn mode_scoped_colours_resolve_per_mode() {
      let offsets: &'static StyleOffsets = Box::leak(Box::new(style_offsets()));
      let color = phoenix_themes::Color::rgb(0x10, 0x20, 0x30);
      let other = phoenix_themes::Color::rgb(0xa0, 0xb0, 0xc0);
      let rules = LayoutStyle {
         background: Some(ColorValue::Themed {
            dark:  Some(color),
            light: Some(other),
         }),
         ..LayoutStyle::default()
      };
      let mut dark = vec![0u8; offsets.bytes];
      let mut light = vec![0u8; offsets.bytes];
      // SAFETY: `dark` and `light` are live `Vec`s of `offsets.bytes` bytes
      // that outlive the `apply` calls.
      apply(
         &unsafe { Style::from_ptr(dark.as_mut_ptr(), offsets) },
         &rules,
         ThemeMode::Dark,
      );
      apply(
         &unsafe { Style::from_ptr(light.as_mut_ptr(), offsets) },
         &rules,
         ThemeMode::Light,
      );
      assert_ne!(dark, light);
      assert_ne!(word(&dark, offsets.background + 8), 0);
   }

   #[test]
   fn skips_properties_this_build_cannot_write() {
      let mut offsets = style_offsets();
      offsets.flex_direction = None;
      offsets.flex_grow = None;
      let offsets: &'static StyleOffsets = Box::leak(Box::new(offsets));
      let mut buffer = vec![0u8; offsets.bytes];
      // SAFETY: `buffer` is a live `Vec` of `offsets.bytes` bytes that outlives
      // `style`.
      let style = unsafe { Style::from_ptr(buffer.as_mut_ptr(), offsets) };
      let rules = LayoutStyle {
         flex_direction: Some(FlexDirection::Column),
         flex_grow:      Some(1.0),
         ..LayoutStyle::default()
      };
      apply(&style, &rules, ThemeMode::Dark);
      assert!(buffer.iter().all(|&byte| byte == 0));
   }

   #[test]
   fn unresolved_mode_colour_is_skipped() {
      let offsets: &'static StyleOffsets = Box::leak(Box::new(style_offsets()));
      let mut buffer = vec![0u8; offsets.bytes];
      // SAFETY: `buffer` is a live `Vec` of `offsets.bytes` bytes that outlives
      // `style`.
      let style = unsafe { Style::from_ptr(buffer.as_mut_ptr(), offsets) };
      let rules = LayoutStyle {
         background: Some(ColorValue::Themed {
            dark:  Some(phoenix_themes::Color::rgb(0x10, 0x20, 0x30)),
            light: None,
         }),
         ..LayoutStyle::default()
      };
      apply(&style, &rules, ThemeMode::Light);
      assert!(buffer.iter().all(|&byte| byte == 0));
   }

   #[test]
   fn encodes_lengths() {
      assert_eq!(
         encode_length(Length::Px(2.0), LengthField::Length),
         Some(gpui::gpui_px(2.0))
      );
      assert_eq!(
         encode_length(Length::Percent(50.0), LengthField::Length),
         Some(gpui::fraction(0.5))
      );
      assert_eq!(
         encode_length(Length::Auto, LengthField::Length),
         Some(LENGTH_AUTO)
      );
      assert_eq!(encode_length(Length::Px(f32::INFINITY), LengthField::Length), None);
      assert_eq!(encode_length(Length::Percent(f32::NAN), LengthField::Length), None);
   }

   #[test]
   fn refuses_lengths_a_field_cannot_hold() {
      // `gap` is `DefiniteLength`: a fraction is fine, auto has no variant.
      assert_eq!(
         encode_length(Length::Percent(50.0), LengthField::Definite),
         Some(gpui::fraction(0.5))
      );
      assert_eq!(encode_length(Length::Auto, LengthField::Definite), None);
      assert_eq!(encode_length(Length::Percent(50.0), LengthField::Pixels), None);
      assert_eq!(encode_length(Length::Auto, LengthField::Pixels), None);
      assert_eq!(
         encode_length(Length::Px(3.0), LengthField::Pixels),
         Some(gpui::gpui_px(3.0))
      );
   }

   #[test]
   fn skips_lengths_a_gpui_field_cannot_hold() {
      let offsets: &'static StyleOffsets = Box::leak(Box::new(style_offsets()));
      let mut buffer = vec![0u8; offsets.bytes];
      // SAFETY: `buffer` is a live `Vec` of `offsets.bytes` bytes that outlives
      // `style`.
      let style = unsafe { Style::from_ptr(buffer.as_mut_ptr(), offsets) };
      let rules = LayoutStyle {
         gap:           GapSize {
            row:    Some(Length::Auto),
            column: Some(Length::Percent(50.0)),
         },
         padding:       Sides {
            top: Some(Length::Percent(10.0)),
            ..Sides::default()
         },
         border_width:  Sides {
            left: Some(Length::Auto),
            ..Sides::default()
         },
         border_radius: Corners {
            top_left:  Some(Length::Auto),
            top_right: Some(Length::Percent(5.0)),
            ..Corners::default()
         },
         ..LayoutStyle::default()
      };
      apply(&style, &rules, ThemeMode::Dark);
      // Width is the column gap; an auto row gap is dropped.
      assert_eq!(word(&buffer, offsets.gap[0]), gpui::fraction(0.5));
      assert_eq!(word(&buffer, offsets.gap[1]), 0);
      assert_eq!(word(&buffer, offsets.padding[0]), 0);
      assert_eq!(word(&buffer, offsets.border_widths[3]), 0);
      assert_eq!(word(&buffer, offsets.corner_radii[0]), 0);
      assert_eq!(word(&buffer, offsets.corner_radii[1]), 0);
   }

   fn lookup_with(selector: &str, style: LayoutStyle, mode: Option<ThemeMode>) -> LayoutLookup {
      LayoutLookup::new(&[LayoutRule {
         selector: ElementSelector::Exact(selector.to_owned()),
         mode,
         style,
      }])
   }

   #[test]
   fn matched_follows_the_live_rules() {
      let seen = vec![("rail".to_owned(), 3)];
      let dark_only = lookup_with(
         "rail",
         LayoutStyle {
            width: Some(Length::Px(10.0)),
            ..LayoutStyle::default()
         },
         Some(ThemeMode::Dark),
      );
      let rows = seen_elements(&seen, Some((&dark_only, ThemeMode::Dark)));
      assert_eq!(rows.len(), 1);
      assert!(rows[0].matched);
      assert_eq!(rows[0].count, 3);
      // Same history, but the rule is dark-scoped and the client is light.
      let rows = seen_elements(&seen, Some((&dark_only, ThemeMode::Light)));
      assert!(!rows[0].matched);
      assert_eq!(rows[0].count, 3);
      // A cleared theme keeps the counts and drops every match.
      let rows = seen_elements(&seen, None);
      assert!(!rows[0].matched);
      assert_eq!(rows[0].count, 3);
      let rows = seen_elements(&seen, Some((&LayoutLookup::default(), ThemeMode::Dark)));
      assert!(!rows[0].matched);
   }

   #[test]
   fn publication_ignores_older_snapshots() {
      // The ordering lives in `Publisher`, so this sequence runs against an
      // instance of its own instead of the process-wide table the theme thread
      // and the other tests publish to.
      let mut publisher = Publisher::new();
      assert!(publisher.accept(2));
      assert!(
         !publisher.accept(1),
         "an older snapshot must not replace a newer one"
      );
      assert!(
         !publisher.accept(1),
         "a stale clear must not drop the newer table"
      );
      assert!(
         publisher.accept(2),
         "a mode change republishes at the same generation"
      );
      assert!(publisher.accept(3));
      assert_eq!(publisher.generation, 3);
   }

   #[test]
   fn publisher_hands_retired_tables_back_once() {
      let mut publisher = Publisher::new();
      publisher.retire(7);
      publisher.retire(9);
      assert_eq!(publisher.take_retired(), vec![7, 9]);
      assert_eq!(publisher.take_retired(), Vec::<usize>::new());
   }

   #[test]
   fn a_restart_ends_the_previous_session() {
      let mut record = Record::default();
      record.begin(4, 10, true);
      record.add("rail");
      // A frame that sampled the previous epoch arrived after a restart.
      record.begin(5, 10, false);
      assert!(!record.admits(4));
      assert!(record.admits(5));
      // Without a reset the counts carry over into the new session.
      assert_eq!(record.seen["rail"].count, 1);
   }

   #[test]
   fn a_shell_change_ends_the_session() {
      let mut record = Record::default();
      record.begin(1, 10, true);
      assert!(record.shell_live(10, true));
      // Turned off, or turned off and back on before a frame looked.
      assert!(!record.shell_live(10, false));
      assert!(!record.shell_live(11, true));
   }

   #[test]
   fn a_start_from_a_closed_shell_begins_nothing() {
      assert!(admits_start(4, 4, true));
      // Closed, or closed and reopened, while the start was on its way.
      assert!(!admits_start(4, 4, false));
      assert!(!admits_start(4, 6, true));
   }

   #[test]
   fn a_closed_shell_session_is_over_before_anyone_reads_it() {
      let mut record = Record::default();
      record.begin(1, 10, true);
      // A stopped, empty session has nothing to discard.
      assert!(!record.outlived_shell(false, 11, true));
      record.add("rail");
      assert!(!record.outlived_shell(true, 10, true));
      // Reopened, or still closed: the counts belong to the old shell whether
      // the reader is a frame, a GET, or a start without reset.
      assert!(record.outlived_shell(true, 11, true));
      assert!(record.outlived_shell(false, 11, true));
      assert!(record.outlived_shell(true, 10, false));
   }

   #[test]
   fn record_counts_and_truncates() {
      let mut record = Record::default();
      record.begin(1, 0, true);
      record.add("rail");
      record.add("rail");
      assert_eq!(record.seen["rail"].count, 2);
      for i in 0..MAX_SEEN {
         record.add(&format!("id-{i}"));
      }
      assert_eq!(record.seen.len(), MAX_SEEN);
      assert!(record.dropped > 0);
   }
}
