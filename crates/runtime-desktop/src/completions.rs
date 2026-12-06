//! Plugin rows in the message box's `:` autocomplete, after Discord's own
//! emoji matches.
//!
//! Each row is one of Discord's mention items without a user id, which draws
//! its label beside an avatar showing the label's first letter. Discord's
//! accept inserts its text and a space, as for any item. Rows match when the
//! state builder returns, against names lowercased once when a plugin adds
//! them.

use std::sync::{
   OnceLock,
   PoisonError,
   RwLock,
   atomic::{
      AtomicBool,
      Ordering,
   },
};

use phoenix_hook::image::Image;
use phoenix_runtime::WasmCompletions;
use phoenix_sigs::locate::autocomplete::Autocomplete;

use crate::discord::{
   HostAllocFn,
   HostDeallocFn,
};

/// `build(out, ..) -> out` with every argument word it may read: six in
/// registers and eight on the stack under System V.
type BuildFn = unsafe extern "C" fn(
   *mut u8,
   usize,
   usize,
   usize,
   usize,
   usize,
   usize,
   usize,
   usize,
   usize,
   usize,
   usize,
   usize,
   usize,
) -> *mut u8;

/// The argument words [`BuildFn`] forwards.
const WORDS: usize = 14;
/// Discord's emoji search keeps its first 20 matches (gbd95647), and plugin
/// rows stop at as many.
const MAX_ROWS: usize = 20;
/// The longest query read off the state.
const MAX_QUERY: usize = 256;
/// The most items a state is believed to hold.
const MAX_ITEMS: usize = 4096;
/// Items hold `u64`s and `String`s.
const ITEM_ALIGN: usize = 8;
const STRING: usize = 24;

/// A plugin's row, with its name lowercased for matching.
#[derive(Clone)]
struct Row {
   key:    String,
   name:   String,
   insert: String,
}

/// A `String` or `Vec` as its three words: capacity, pointer, length.
#[derive(Clone, Copy)]
struct Raw {
   cap: usize,
   ptr: *mut u8,
   len: usize,
}

static FOUND: OnceLock<Autocomplete> = OnceLock::new();
static BUILD: OnceLock<BuildFn> = OnceLock::new();
static ROWS: RwLock<Vec<(u64, Vec<Row>)>> = RwLock::new(Vec::new());
static ACTIVE: AtomicBool = AtomicBool::new(false);

/// Locates and hooks the autocomplete state builder.
pub fn install(image: &Image<'static>, ix: &crate::located::LazyIndex<'_>) {
   // arm64 returns the state through `x8`, which this detour doesn't take.
   if !crate::X86_CODE {
      return;
   }
   let found = match crate::located::AUTOCOMPLETE.get(ix) {
      Ok(found) => found,
      Err(err) => {
         log::warn!("autocomplete: {err}");
         return;
      },
   };
   if found.args > WORDS {
      log::warn!(
         "autocomplete: the builder takes {} words, more than {WORDS}",
         found.args
      );
      return;
   }
   let target = found.build;
   let _ = FOUND.set(found);
   // SAFETY: runs from `prepare` before Discord's threads; `build` takes and
   // forwards every argument word the builder reads, and waits for `BUILD`.
   let Some(orig) = (unsafe {
      crate::hook::<BuildFn>(
         image,
         target,
         build as *const () as usize,
         "autocomplete: hook failed",
      )
   }) else {
      return;
   };
   let _ = BUILD.set(orig);
   log::info!("autocomplete: hooked {target:#x}");
}

/// Adds or replaces `completions`' rows, or false when this build's
/// autocomplete isn't hooked or Discord's allocator isn't located.
pub fn added(completions: &WasmCompletions) -> bool {
   let (alloc, dealloc) = crate::discord::host_allocator();
   if BUILD.get().is_none() || alloc.is_none() || dealloc.is_none() {
      return false;
   }
   let rows = completions
      .rows
      .iter()
      .map(|row| {
         Row {
            key:    row.name.to_lowercase(),
            name:   row.name.clone(),
            insert: row.insert.clone(),
         }
      })
      .collect();
   let mut all = ROWS.write().unwrap_or_else(PoisonError::into_inner);
   all.retain(|&(id, _)| id != completions.id);
   all.push((completions.id, rows));
   drop(all);
   ACTIVE.store(true, Ordering::Release);
   true
}

pub fn removed(id: u64) {
   let mut all = ROWS.write().unwrap_or_else(PoisonError::into_inner);
   all.retain(|&(owner, _)| owner != id);
   ACTIVE.store(!all.is_empty(), Ordering::Release);
}

unsafe extern "C" fn build(
   out: *mut u8,
   a1: usize,
   a2: usize,
   a3: usize,
   a4: usize,
   a5: usize,
   a6: usize,
   a7: usize,
   a8: usize,
   a9: usize,
   a10: usize,
   a11: usize,
   a12: usize,
   a13: usize,
) -> *mut u8 {
   // The jump is written just before `BUILD` is set, all before Discord runs.
   let original = *BUILD.wait();
   // SAFETY: forwards Discord's arguments to the original builder.
   let ret = unsafe { original(out, a1, a2, a3, a4, a5, a6, a7, a8, a9, a10, a11, a12, a13) };
   if ACTIVE.load(Ordering::Acquire)
      && !out.is_null()
      && let Some(found) = FOUND.get()
   {
      // SAFETY: the builder just built its state in `out`, which its caller
      // owns on this thread.
      let _ = std::panic::catch_unwind(|| unsafe { append(found, out) });
   }
   ret
}

/// Appends the rows matching an open `:` query to the state at `state`.
///
/// # Safety
///
/// `state` is a live autocomplete state laid out as `found` says, which no
/// other thread touches.
unsafe fn append(found: &Autocomplete, state: *mut u8) {
   // SAFETY: the tag and the trigger are `u32`s inside the state.
   let (tag, trigger) = unsafe {
      (
         state.cast::<u32>().read_unaligned(),
         state.add(found.trigger).cast::<u32>().read_unaligned(),
      )
   };
   if tag == found.none || trigger != u32::from(':') {
      return;
   }
   // SAFETY: the query is a `String` inside the state.
   let Some(query) = (unsafe { query_at(state.add(found.query)) }) else {
      return;
   };
   let rows = matching(&query);
   if rows.is_empty() {
      return;
   }
   let (Some(alloc), Some(dealloc)) = crate::discord::host_allocator() else {
      return;
   };
   // SAFETY: the items are a `Vec` inside the state, from Discord's allocator.
   unsafe { push(found, state.add(found.items), &rows, alloc, dealloc) };
}

/// The lowercased text after `:`, when there is any.
///
/// # Safety
///
/// `field` is a live `String`.
unsafe fn query_at(field: *const u8) -> Option<String> {
   // SAFETY: the caller's `String`, three words.
   let raw = unsafe { read_raw(field) };
   if raw.ptr.is_null() || raw.len > raw.cap || raw.len > MAX_QUERY {
      return None;
   }
   // SAFETY: a `String`'s first `len` bytes are initialized and live with it.
   let bytes = unsafe { std::slice::from_raw_parts(raw.ptr, raw.len) };
   let text = std::str::from_utf8(bytes).ok()?;
   let text = text.strip_prefix(':').unwrap_or(text);
   (!text.is_empty()).then(|| text.to_lowercase())
}

/// The rows whose name starts with `query`, at most [`MAX_ROWS`].
fn matching(query: &str) -> Vec<Row> {
   ROWS
      .read()
      .unwrap_or_else(PoisonError::into_inner)
      .iter()
      .flat_map(|(_, rows)| rows)
      .filter(|row| row.key.starts_with(query))
      .take(MAX_ROWS)
      .cloned()
      .collect()
}

/// Pushes a mention item per row onto the items `Vec` at `vec`, growing it
/// through Discord's allocator.
///
/// # Safety
///
/// `vec` is a live `Vec` of `found.item_size`-byte items Discord allocated,
/// which no other thread touches.
unsafe fn push(
   found: &Autocomplete,
   vec: *mut u8,
   rows: &[Row],
   alloc: HostAllocFn,
   dealloc: HostDeallocFn,
) {
   let size = found.item_size;
   // SAFETY: the caller's `Vec`, three words.
   let raw = unsafe { read_raw(vec) };
   let (cap, data, len) = (raw.cap, raw.ptr, raw.len);
   if len > cap
      || cap > MAX_ITEMS
      || (cap > 0 && (data.is_null() || !data.addr().is_multiple_of(ITEM_ALIGN)))
   {
      return;
   }
   let items = rows
      .iter()
      .map_while(|row| item(found, row, alloc, dealloc))
      .collect::<Vec<_>>();
   if items.is_empty() {
      return;
   }
   let total = len + items.len();
   let data = if cap >= total {
      data
   } else {
      // SAFETY: `alloc` is Discord's allocator; the old buffer is `cap` items
      // it allocated, of which `len` are initialized.
      let Some(grown) = (unsafe { grow(data, cap, len, total, size, alloc, dealloc) }) else {
         for item in &items {
            // SAFETY: each item's strings came from `alloc` and are unused.
            unsafe { free_strings(found, item, dealloc) };
         }
         return;
      };
      // SAFETY: the `Vec`'s capacity and pointer words.
      unsafe {
         vec.cast::<usize>().write_unaligned(total);
         vec.add(8).cast::<*mut u8>().write_unaligned(grown);
      }
      grown
   };
   for (at, item) in items.iter().enumerate() {
      // SAFETY: the buffer holds `total` items, past the `len` already there.
      unsafe {
         std::ptr::copy_nonoverlapping(item.as_ptr(), data.add((len + at) * size), size);
      }
   }
   // SAFETY: the `Vec`'s length word, now counting the items written.
   unsafe { vec.add(16).cast::<usize>().write_unaligned(total) };
}

/// A buffer of `total` items holding the first `len` of `data`, which it
/// frees.
///
/// # Safety
///
/// `data` holds `cap` items of `size` bytes from Discord's allocator, `len`
/// of them initialized.
unsafe fn grow(
   data: *mut u8,
   cap: usize,
   len: usize,
   total: usize,
   size: usize,
   alloc: HostAllocFn,
   dealloc: HostDeallocFn,
) -> Option<*mut u8> {
   let bytes = total.checked_mul(size)?;
   // SAFETY: Discord's `__rust_alloc`, which returns null when it fails.
   let grown = unsafe { alloc(bytes, ITEM_ALIGN) };
   if grown.is_null() {
      return None;
   }
   if cap > 0 {
      // SAFETY: the old buffer's `len` items move to the new one, which no
      // longer overlaps it, and the old one goes back with its own layout.
      unsafe {
         std::ptr::copy_nonoverlapping(data, grown, len * size);
         dealloc(data, cap * size, ITEM_ALIGN);
      }
   }
   Some(grown)
}

/// A mention item showing `row`: all zero, its `Option<String>`s `None`, and
/// its label and insert on Discord's heap.
fn item(
   found: &Autocomplete,
   row: &Row,
   alloc: HostAllocFn,
   dealloc: HostDeallocFn,
) -> Option<Vec<u8>> {
   let mut item = vec![0; found.item_size];
   for &option in &found.options {
      put(&mut item, option, found.no_string.to_ne_bytes())?;
   }
   let fields = [
      (found.label, row.name.as_str()),
      (found.insert, row.insert.as_str()),
   ];
   if fields.iter().any(|&(field, _)| field + STRING > item.len()) {
      return None;
   }
   let mut made = Vec::with_capacity(fields.len());
   for (field, text) in fields {
      let Some(raw) = host_string(text, alloc) else {
         for raw in made {
            // SAFETY: each came from `alloc` just above and is unused.
            unsafe { free_string(raw, dealloc) };
         }
         return None;
      };
      made.push(raw);
      put_string(&mut item, field, raw)?;
   }
   Some(item)
}

fn put<const N: usize>(item: &mut [u8], field: usize, bytes: [u8; N]) -> Option<()> {
   item.get_mut(field..field + N)?.copy_from_slice(&bytes);
   Some(())
}

fn put_string(item: &mut [u8], field: usize, raw: Raw) -> Option<()> {
   put(item, field, raw.cap.to_ne_bytes())?;
   put(item, field + 8, raw.ptr.addr().to_ne_bytes())?;
   put(item, field + 16, raw.len.to_ne_bytes())
}

/// `text` copied to Discord's heap.
fn host_string(text: &str, alloc: HostAllocFn) -> Option<Raw> {
   if text.is_empty() {
      return Some(Raw {
         cap: 0,
         ptr: std::ptr::NonNull::<u8>::dangling().as_ptr(),
         len: 0,
      });
   }
   // SAFETY: Discord's `__rust_alloc`, which returns null when it fails.
   let ptr = unsafe { alloc(text.len(), 1) };
   if ptr.is_null() {
      return None;
   }
   // SAFETY: `ptr` holds `text.len()` fresh bytes.
   unsafe { std::ptr::copy_nonoverlapping(text.as_ptr(), ptr, text.len()) };
   Some(Raw {
      cap: text.len(),
      ptr,
      len: text.len(),
   })
}

/// Frees the strings [`item`] put in `item`.
///
/// # Safety
///
/// `item` is one [`item`] built, not handed to Discord.
unsafe fn free_strings(found: &Autocomplete, item: &[u8], dealloc: HostDeallocFn) {
   for field in [found.label, found.insert] {
      if field + STRING <= item.len() {
         // SAFETY: [`item`] wrote a `String` there, which the caller owns.
         unsafe { free_string(read_raw(item.as_ptr().add(field)), dealloc) };
      }
   }
}

/// # Safety
///
/// `raw` came from [`host_string`] and nothing else holds it.
unsafe fn free_string(raw: Raw, dealloc: HostDeallocFn) {
   if raw.cap > 0 {
      // SAFETY: allocated by Discord's allocator with this size and align.
      unsafe { dealloc(raw.ptr, raw.cap, 1) };
   }
}

/// # Safety
///
/// `field` points at three readable words.
const unsafe fn read_raw(field: *const u8) -> Raw {
   // SAFETY: the caller's three words.
   unsafe {
      Raw {
         cap: field.cast::<usize>().read_unaligned(),
         ptr: field.add(8).cast::<*mut u8>().read_unaligned(),
         len: field.add(16).cast::<usize>().read_unaligned(),
      }
   }
}
