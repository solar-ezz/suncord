//! Plugin decorations before channel names in the channel list
//! (`phoenix.ui.addChannelDecoration`).
//!
//! The channel row hands the name to mana-html's `ListItem` label setter,
//! found by [`channel::channel_row`]. That call is pointed at a detour that
//! runs the setter, then wraps the label it stored in a row with the
//! decorations in front.

use std::{
   ffi::c_void,
   sync::{
      OnceLock,
      atomic::{
         AtomicUsize,
         Ordering,
      },
   },
};

use phoenix_hook::image::Image;
use phoenix_sigs::locate::channel;

use crate::{
   gpui,
   members::{
      CHANNELS,
      MIN_SNOWFLAKE,
   },
};

/// The label setter, `(sret, item, &name) -> ListItem`.
type LabelFn = unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void) -> *mut c_void;

static ORIG_LABEL: OnceLock<LabelFn> = OnceLock::new();
static CHANNEL_SLOT: AtomicUsize = AtomicUsize::new(0);
static LABEL_SLOT: AtomicUsize = AtomicUsize::new(0);

/// Space between the decorations and the name.
const GAP: f32 = 4.0;

/// Locates the channel row and hooks its label call, from `DllMain`.
pub fn install(image: &Image<'static>, ix: &crate::located::LazyIndex<'_>) {
   if !crate::X86_CODE {
      log::warn!("desktop channels: not located on arm64, skipping");
      return;
   }
   if !gpui::supports_accessories() {
      log::warn!("desktop channels: GPUI text/push primitives unavailable, skipping");
      return;
   }
   // Without it, decorations show their text instead of icons.
   gpui::locate_svg(image);
   let row = match crate::located::get("channel::channel_row", || channel::channel_row(ix)) {
      Ok(row) => row,
      Err(err) => {
         log::warn!("desktop channels: {err}, skipping");
         return;
      },
   };
   let Some(target) = image
      .read(row.site, 6)
      .and_then(|code| phoenix_hook::x86::call_target(image, code, row.site))
      .map(|(_, callee)| callee)
   else {
      log::warn!("desktop channels: no call at {:#x}, skipping", row.site);
      return;
   };
   CHANNEL_SLOT.store(row.channel, Ordering::Release);
   LABEL_SLOT.store(row.label, Ordering::Release);
   // SAFETY: `target` is the call's own label setter, stored before the call
   // can reach the detour.
   let _ = ORIG_LABEL.set(unsafe { std::mem::transmute::<usize, LabelFn>(target) });
   let frame = row.frame.island(phoenix_hook::x86::Abi::of(image).arg(3));
   // SAFETY: runs from `prepare` before Discord's threads; the island only
   // sets the fourth argument register, which the three-argument setter does
   // not read.
   match unsafe { image.hook_call(row.site, &frame, label_detour as *const () as usize) } {
      Ok(_) => log::info!("desktop channels: hooked the channel name @ {:#x}", row.site),
      Err(err) => log::warn!("desktop channels: channel name hook failed: {err}"),
   }
}

unsafe extern "C" fn label_detour(
   out: *mut c_void,
   item: *mut c_void,
   name: *mut c_void,
   frame: *const u8,
) -> *mut c_void {
   let Some(orig) = ORIG_LABEL.get().copied() else {
      return out;
   };
   // SAFETY: forwards the setter's own arguments.
   let item = unsafe { orig(out, item, name) };
   if !CHANNELS.active() || item.is_null() || frame.is_null() {
      return item;
   }
   // SAFETY: `frame` is the row's `rbp`, which the decoded slot holding the
   // channel id is addressed from.
   let channel_id = unsafe {
      frame
         .add(CHANNEL_SLOT.load(Ordering::Relaxed))
         .cast::<u64>()
         .read_unaligned()
   };
   if channel_id < MIN_SNOWFLAKE {
      return item;
   }
   if let Some((start, end)) = pieces_for(channel_id) {
      // SAFETY: the setter just stored the label's `AnyElement` at the
      // decoded slot of the item it returned.
      #[expect(clippy::cast_ptr_alignment, reason = "the label is a word-aligned field of the item")]
      let slot = unsafe {
         item
            .cast::<u8>()
            .add(LABEL_SLOT.load(Ordering::Relaxed))
            .cast::<gpui::RawAnyElement>()
      };
      let _ = std::panic::catch_unwind(|| gpui::decorate_label(slot, &start, &end, GAP));
   }
   item
}

/// What the channel decorations drew for `channel_id`, before the name and at
/// the row's end, queueing them when unknown.
fn pieces_for(channel_id: u64) -> Option<(Vec<gpui::Piece>, Vec<gpui::Piece>)> {
   let items = CHANNELS.lookup(channel_id)?;
   let (mut start, mut end) = (Vec::new(), Vec::new());
   for item in items
      .iter()
      .filter(|item| !item.text.is_empty() || !item.icons.is_empty())
   {
      if item.end { &mut end } else { &mut start }.push(item.piece());
   }
   (!start.is_empty() || !end.is_empty()).then_some((start, end))
}
