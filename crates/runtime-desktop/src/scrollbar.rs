//! A scrollbar for a box the window caps, from GPUI's scroll handle
//! ([`phoenix_sigs::locate::scroll`]), which paints none of its own. GPUI
//! writes the box's laid-out bounds and how far it scrolls into the handle it
//! tracks, so a thumb is drawn from what the last frame measured.
//!
//! The wheel needs no help: Discord's own components in a body end the hovered
//! prefix a press reads, but not the list GPUI takes a scroll from, so a
//! scroll still reaches the box behind them.

use std::{
   collections::HashMap,
   ffi::c_void,
   sync::{
      LazyLock,
      Mutex,
      MutexGuard,
      OnceLock,
      PoisonError,
   },
};

use phoenix_sigs::locate::scroll::ScrollHandle;

use crate::gpui::{
   self,
   RawDiv,
   RcFnVtbl,
   gpui_px,
};

type ScrollNewFn = unsafe extern "C" fn() -> usize;
type SetOffsetFn = unsafe extern "C" fn(*const usize, f32, f32);

/// The thumb's width, the clear space left of it, and the shortest it is
/// drawn, so a very long body still leaves one to grab. The thumb itself sits
/// against the box's right edge, so a card's own padding is the only space
/// outside it and both sides of the card read the same.
const WIDTH: f32 = 6.0;
const GAP: f32 = 4.0;
const MIN_THUMB: f32 = 24.0;
/// The strip kept clear for the thumb, so a box's content never runs under
/// it. Only while a thumb is drawn, so a box that does not scroll is as wide
/// as the rest of its card.
const GUTTER: f32 = GAP + WIDTH;
/// Overflow under this is a rounding difference, not content to scroll.
const WORTH_IT: f32 = 1.0;
const POSITION_ABSOLUTE: u8 = 1;

static LAYOUT: OnceLock<ScrollHandle> = OnceLock::new();

pub fn install(ix: &crate::located::LazyIndex<'_>) {
   match crate::located::get("scroll::scroll_handle", || {
      phoenix_sigs::locate::scroll::scroll_handle(ix)
   }) {
      Ok(layout) => {
         let _ = LAYOUT.set(layout);
      },
      Err(err) => log::warn!("scrollbar: {err}, a capped body scrolls without a bar"),
   }
}

/// One box's scroll handle. Leaked, since a press listener names it for as
/// long as GPUI keeps the box.
struct Bar {
   /// The `ScrollHandle`'s `Rc`, one reference ours for good.
   handle: usize,
}

/// Every bar by its box's element id, and in the order a press names them.
struct Bars {
   by_id: HashMap<String, usize>,
   all:   Vec<&'static Bar>,
}

static BARS: LazyLock<Mutex<Bars>> = LazyLock::new(|| {
   Mutex::new(Bars {
      by_id: HashMap::new(),
      all:   Vec::new(),
   })
});

fn bars() -> MutexGuard<'static, Bars> {
   BARS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The thumb a press took: its bar, where the pointer was, and where the
/// thumb's top sat then, so the box follows how far the pointer travelled
/// rather than jumping under it. The pointer is the OS one, in its own
/// coordinates, so only its travel means anything against a GPUI layout.
#[derive(Clone, Copy)]
struct Drag {
   bar:   usize,
   from:  f32,
   thumb: f32,
}

static DRAG: Mutex<Option<Drag>> = Mutex::new(None);

fn drag() -> MutexGuard<'static, Option<Drag>> {
   DRAG.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Whether a thumb is held, for the pump that keeps frames coming.
pub fn dragging() -> bool {
   drag().is_some()
}

/// The strip a drawn bar keeps clear of the box with element id `id`, which
/// a caller mapping pointer travel onto a track inside that box has to leave
/// out of its span. Zero where the box does not overflow, since then no
/// strip is kept and the content is as wide as the card allows.
pub fn gutter(id: &str) -> f32 {
   let Some(&layout) = LAYOUT.get() else {
      return 0.0;
   };
   let held = bars();
   let bar = held
      .by_id
      .get(id)
      .and_then(|&index| held.all.get(index).copied());
   drop(held);
   // The same measurement `bar` draws from, so both agree within a frame.
   let shown = bar
      .and_then(|bar| travel(layout, bar))
      .is_some_and(|at| at.overflow > WORTH_IT);
   if shown { GUTTER } else { 0.0 }
}

/// What the last frame measured of a box, in the points GPUI lays out in.
#[derive(Clone, Copy)]
struct Travel {
   viewport: f32,
   /// How far its content runs past that.
   overflow: f32,
   /// How far it is scrolled, which GPUI keeps in `-overflow..=0`.
   scrolled: f32,
   /// Sideways, kept as it is when a thumb scrolls the box.
   sideways: f32,
}

/// Reads `bar`'s geometry, or `None` before a frame has measured the box or
/// while GPUI holds its offset cell.
fn travel(layout: ScrollHandle, bar: &Bar) -> Option<Travel> {
   // SAFETY: `handle` is the live `ScrollHandle` this bar holds a counted
   // reference to, read at the offsets `sigs` decoded. Its `offset` is an
   // `Rc<RefCell<Point>>`, whose cell is read only when nothing borrows it.
   let (bounds, overflow, point) = unsafe {
      let handle = std::ptr::with_exposed_provenance::<u8>(bar.handle);
      let cell = handle
         .add(layout.offset)
         .cast::<*const u8>()
         .read_unaligned();
      if cell.is_null() || cell.add(layout.borrow).cast::<isize>().read_unaligned() != 0 {
         return None;
      }
      (
         handle
            .add(layout.bounds)
            .cast::<[f32; 4]>()
            .read_unaligned(),
         handle
            .add(layout.max_offset)
            .cast::<[f32; 2]>()
            .read_unaligned()[1],
         cell.add(layout.point).cast::<[f32; 2]>().read_unaligned(),
      )
   };
   (bounds[3] > 0.0).then_some(Travel {
      viewport: bounds[3],
      overflow: overflow.max(0.0),
      scrolled: point[1],
      sideways: point[0],
   })
}

/// The thumb's height, and how far down the box its top sits. Only for a box
/// whose overflow is worth a bar, so the content is taller than the box.
fn thumb_at(at: Travel) -> (f32, f32) {
   let content = at.viewport + at.overflow;
   let height = (at.viewport * at.viewport / content)
      .max(MIN_THUMB)
      .min(at.viewport);
   let progress = (-at.scrolled / at.overflow).clamp(0.0, 1.0);
   (height, progress * (at.viewport - height).max(0.0))
}

/// Scrolls the box with element id `id` back to its top and drops a drag on
/// its thumb, for a caller handing the id to another box: GPUI keeps one
/// scroll handle per element id, so the offset would carry over.
pub fn rewind(id: &str) {
   let Some(&layout) = LAYOUT.get() else {
      return;
   };
   let held = bars();
   let found = held.by_id.get(id).copied();
   let bar = found.and_then(|index| held.all.get(index).copied());
   drop(held);
   let Some(bar) = bar else {
      return;
   };
   drag().take_if(|live| Some(live.bar) == found);
   // SAFETY: `set_offset` takes the address of a `ScrollHandle`, here our
   // copy of its `Rc` pointer; the offset cell is free between frames.
   unsafe {
      std::mem::transmute::<usize, SetOffsetFn>(layout.set_offset)(&raw const bar.handle, 0.0, 0.0);
   }
}

/// Tracks `div`, a box with element id `id` that scrolls, and draws a bar
/// over it where its content runs past it. The box comes back as it was
/// where nothing scrolls, the handle did not decode, or a frame has yet to
/// measure it.
pub fn bar(mut div: RawDiv, id: &str) -> RawDiv {
   let Some(&layout) = LAYOUT.get() else {
      return div;
   };
   let Some(interactivity) = crate::modal::interactivity(&mut div) else {
      return div;
   };
   let mut held = bars();
   let index = if let Some(&index) = held.by_id.get(id) {
      index
   } else {
      // SAFETY: `sigs` checked `new` takes nothing and returns the `Rc`.
      let handle = unsafe { std::mem::transmute::<usize, ScrollNewFn>(layout.new)() };
      held.all.push(Box::leak(Box::new(Bar { handle })));
      let index = held.all.len() - 1;
      held.by_id.insert(id.to_owned(), index);
      // Nothing has measured the box yet, so its bar needs one more frame.
      crate::modal::refresh_overlays();
      index
   };
   let bar = held.all[index];
   drop(held);
   // SAFETY: `interactivity` is the div's live `Interactivity`, whose
   // `tracked_scroll_handle` starts empty and takes one counted reference,
   // which GPUI drops with the interactivity at the end of the frame.
   unsafe {
      let strong = std::ptr::with_exposed_provenance_mut::<usize>(bar.handle);
      strong.write(strong.read() + 1);
      interactivity
         .add(layout.tracked)
         .cast::<usize>()
         .write_unaligned(bar.handle);
   }
   let Some(at) = travel(layout, bar).filter(|at| at.overflow > WORTH_IT) else {
      return div;
   };
   let Some(thumb) = thumb(index, at) else {
      return div;
   };
   // A column around the box, since a thumb inside it would scroll away with
   // the content. Its right padding is the thumb's strip, which the box itself
   // never gets, so nothing a plugin drew is overwritten.
   let Some(mut over) = gpui::v_stack(0.0) else {
      return div;
   };
   gpui::style_div(&mut over, |s| {
      s.length(s.at.size[0], gpui::W_FULL);
      s.length(s.at.padding[1], gpui_px(GUTTER));
      // It gives way with the box it wraps, or its own content height would
      // hold a capped parent open and the box would never scroll.
      s.length(s.at.min_size[1], gpui_px(0.0));
      s.float(s.at.flex_shrink, 1.0);
   });
   gpui::push_div(gpui::push_div(over, div), thumb)
}

/// The grabbable thumb, over the box's right edge.
fn thumb(index: usize, at: Travel) -> Option<RawDiv> {
   let (height, top) = thumb_at(at);
   let pal = crate::mana_theme::sunbird_palette();
   let mut div = gpui::raw_div()?;
   gpui::style_div(&mut div, |s| {
      s.set(s.at.position, POSITION_ABSOLUTE);
      s.length(s.at.inset[0], gpui_px(top));
      s.length(s.at.inset[1], gpui_px(0.0));
      s.length(s.at.size[0], gpui_px(WIDTH));
      s.length(s.at.size[1], gpui_px(height));
      s.lengths(&s.at.corner_radii, gpui_px(WIDTH / 2.0));
      s.solid_background(crate::mana_theme::color_to_hsla(pal.border, Some(0.9)));
   });
   gpui::pointing(&mut div);
   // The data pointer is the bar's index plus one, as page presses do, since
   // zero is the null a listener is never given.
   crate::modal::listen_mouse_down(&mut div, (index + 1) as *mut u8, &PRESS_VTBL).then_some(div)
}

static PRESS_VTBL: RcFnVtbl = RcFnVtbl::zst(press as *const c_void);

/// Rust ABI like the `Fn::call` slot it fills, see `modal::thumb_press`.
///
/// # Safety
///
/// Called by GPUI with a live event, hitbox, window and app.
unsafe fn press(
   data: *const u8,
   _event: *const c_void,
   phase: u8,
   hitbox: *const c_void,
   window: *const c_void,
   _app: *mut u8,
) {
   let _ = std::panic::catch_unwind(|| {
      if phase == crate::modal::PHASE_BUBBLE && crate::modal::hovered(hitbox, window) {
         start((data as usize).wrapping_sub(1));
      }
   });
}

/// Takes bar `index`'s thumb for the pointer, and drops the panel drag the
/// same press armed in the capture phase, as a page's slider does.
fn start(index: usize) {
   let Some(&layout) = LAYOUT.get() else {
      return;
   };
   let held = bars();
   let Some(&bar) = held.all.get(index) else {
      return;
   };
   drop(held);
   let Some(at) = travel(layout, bar).filter(|at| at.overflow > WORTH_IT) else {
      return;
   };
   let Some(pointer) = phoenix_ui_desktop::pointer() else {
      return;
   };
   let (_, top) = thumb_at(at);
   *drag() = Some(Drag {
      bar:   index,
      from:  pointer.y,
      thumb: top,
   });
   crate::floating_panels::cancel_drag();
   crate::modal::refresh_overlays();
}

/// Follows a thumb's drag, scrolling its box. True while one is live, so the
/// caller keeps asking for frames.
pub fn step() -> bool {
   let Some(&layout) = LAYOUT.get() else {
      return false;
   };
   let Some(live) = *drag() else {
      return false;
   };
   let Some(pointer) = phoenix_ui_desktop::pointer().filter(|at| at.primary_down) else {
      *drag() = None;
      return false;
   };
   let held = bars();
   let found = held.all.get(live.bar).copied();
   drop(held);
   let Some(bar) = found else {
      *drag() = None;
      return false;
   };
   let Some(at) = travel(layout, bar).filter(|at| at.overflow > WORTH_IT) else {
      return true;
   };
   let (height, _) = thumb_at(at);
   let room = at.viewport - height;
   if room <= 0.0 {
      return true;
   }
   let progress = ((live.thumb + pointer.y - live.from) / room).clamp(0.0, 1.0);
   // SAFETY: `set_offset` takes the address of a `ScrollHandle`, here our
   // copy of its `Rc` pointer; the offset cell is free between frames.
   unsafe {
      std::mem::transmute::<usize, SetOffsetFn>(layout.set_offset)(
         &raw const bar.handle,
         at.sideways,
         -progress * at.overflow,
      );
   }
   true
}
