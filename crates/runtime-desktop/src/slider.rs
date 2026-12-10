//! The drag behind a page's slider and two-thumb range sections.
//!
//! GPUI hands a listener mouse-down only, so a thumb follows the OS pointer
//! between frames the way a floating panel does. A page is rebuilt from its
//! spec every frame, so the value under the pointer also has to override that
//! spec until the button comes up, or the thumb would snap back to whatever
//! the plugin last set and fight the hand holding it.

use std::{
   sync::{
      Arc,
      Mutex,
      MutexGuard,
      PoisonError,
   },
   time::{
      Duration,
      Instant,
   },
};

/// How long a released thumb keeps the value it was dropped at before the
/// page's own spec takes over again. The plugin hears the last value on a
/// worker thread and redraws from it, which lands a frame or two later, and
/// without this grace the thumb flicks back to the old value in between.
const SETTLE: Duration = Duration::from_millis(400);

/// Which end of a range a drag holds. A plain slider holds [`Thumb::Low`].
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Thumb {
   Low,
   High,
}

/// Takes the pair a drag moved to, as fractions from 0 to 1. A plain slider
/// gets its value twice.
pub type OnSlide = Arc<dyn Fn(f32, f32) + Send + Sync>;

/// Maps a dragged fraction to the one its reported value draws at: a plugin's
/// step, not the pointer, decides where a thumb lands. Runs under the drag's
/// lock, so it stays arithmetic.
pub type Snap = Arc<dyn Fn(f32) -> f32 + Send + Sync>;

/// A track's own units, which the drag knows nothing of: it draws and drags
/// in fractions from 0 to 1, and a track maps those to the values a plugin
/// asked for.
#[derive(Clone, Copy)]
pub struct Scale {
   pub min:  f32,
   pub max:  f32,
   /// Zero leaves a value unsnapped.
   pub step: f32,
}

impl Scale {
   /// What the track spans, never zero: bounds a float cannot tell apart
   /// would divide by zero however far apart they were written.
   fn span(self) -> f32 {
      let span = self.max - self.min;
      if span == 0.0 { 1.0 } else { span }
   }

   pub fn to_fraction(self, value: f32) -> f32 {
      ((value - self.min) / self.span()).clamp(0.0, 1.0)
   }

   pub fn to_value(self, fraction: f32) -> f32 {
      let value = fraction.clamp(0.0, 1.0).mul_add(self.span(), self.min);
      if self.step > 0.0 {
         let steps = ((value - self.min) / self.step).round();
         steps
            .mul_add(self.step, self.min)
            .clamp(self.min.min(self.max), self.max.max(self.min))
      } else {
         value
      }
   }

   /// Where a thumb dragged to `fraction` is drawn: the value the track
   /// reports for it, back in fractions.
   pub fn snapped(self, fraction: f32) -> f32 {
      self.to_fraction(self.to_value(fraction))
   }
}

/// A thumb this frame drew, which its press listener names by index.
#[derive(Clone)]
pub struct Grab {
   pub page:     u64,
   pub section:  usize,
   /// The node that drew it inside a wasm plugin's tree, which is one
   /// section however many tracks it holds. Zero for a section of its own.
   pub node:     u32,
   pub thumb:    Thumb,
   pub range:    bool,
   /// How many pixels the track spans, so pointer travel maps to 0 to 1.
   pub span:     f32,
   pub snap:     Snap,
   pub low:      f32,
   pub high:     f32,
   pub on_slide: OnSlide,
}

/// A press on a plain track, away from its thumb. GPUI hands a listener no
/// position, so where on the track a press landed is which slice of it took
/// the press: the thumb's own grab, and the middle of that slice.
#[derive(Clone, Copy)]
pub struct Click {
   pub grab:     usize,
   pub fraction: f32,
}

struct Slide {
   grab: Grab,
   /// Pointer x when the press landed.
   from: f32,
   /// Where the thumbs are now.
   at:   (f32, f32),
   /// What the plugin was last told, so a still hand says nothing.
   sent: (f32, f32),
   /// When the button came up, after which the value holds for [`SETTLE`].
   done: Option<Instant>,
}

static GRABS: Mutex<Vec<Grab>> = Mutex::new(Vec::new());
static CLICKS: Mutex<Vec<Click>> = Mutex::new(Vec::new());
static SLIDE: Mutex<Option<Slide>> = Mutex::new(None);

fn grabs() -> MutexGuard<'static, Vec<Grab>> {
   GRABS.lock().unwrap_or_else(PoisonError::into_inner)
}

fn clicks() -> MutexGuard<'static, Vec<Click>> {
   CLICKS.lock().unwrap_or_else(PoisonError::into_inner)
}

fn slide() -> MutexGuard<'static, Option<Slide>> {
   SLIDE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Drops last frame's thumbs and track slices, like the page actions they
/// are drawn beside.
pub fn clear_grabs() {
   grabs().clear();
   clicks().clear();
}

/// Registers a slice of a track this frame drew, whose index rides in its
/// listener's data pointer the way a thumb's does.
pub fn add_click(click: Click) -> usize {
   let mut clicks = clicks();
   clicks.push(click);
   clicks.len() - 1
}

/// Registers a thumb this frame drew and returns its index, which rides in
/// its listener's data pointer.
pub fn add_grab(grab: Grab) -> usize {
   let mut grabs = grabs();
   grabs.push(grab);
   grabs.len() - 1
}

/// Starts a drag from the thumb at `index`, as its press listener saw it.
pub fn start(index: usize) {
   let Some(pointer) = phoenix_ui_desktop::pointer() else {
      return;
   };
   let grabs = grabs();
   let Some(grab) = grabs.get(index) else {
      return;
   };
   let at = (grab.low, grab.high);
   let grab = grab.clone();
   drop(grabs);
   *slide() = Some(Slide {
      grab,
      from: pointer.x,
      at,
      sent: at,
      done: None,
   });
   // A press on a thumb reached the card under it as well, which would drag
   // the whole floating panel along with the thumb.
   crate::floating_panels::cancel_drag();
   // Nothing else repaints while the pointer sits on a page, so the first
   // frame of the drag has to be asked for here.
   crate::modal::refresh_overlays();
}

/// Moves a plain track's thumb to where a press on the track landed, and
/// holds it as a drag, so a press that turns into one carries on from there
/// instead of pulling the thumb back to where it was.
pub fn jump(index: usize) {
   let clicks = clicks();
   let found = clicks.get(index).copied();
   drop(clicks);
   let Some(click) = found else {
      return;
   };
   let grabs = grabs();
   let found = grabs.get(click.grab).cloned();
   drop(grabs);
   // Both ends of a range would answer a press on the track with no way to
   // say which one the hand meant, so only a plain track jumps.
   let Some(grab) = found.filter(|grab| !grab.range) else {
      return;
   };
   let fraction = click.fraction.clamp(0.0, 1.0);
   let landed = (grab.snap)(fraction);
   let at = (landed, landed);
   let was = (grab.low, grab.high);
   let report = Arc::clone(&grab.on_slide);
   let pointer = phoenix_ui_desktop::pointer();
   *slide() = Some(Slide {
      from: pointer.map_or(0.0, |at| at.x),
      grab: Grab {
         low: fraction,
         ..grab
      },
      at,
      sent: at,
      // With no pointer to follow there is nothing to drag, so the press is
      // the whole of it and the value only holds for the settle.
      done: pointer.is_none().then(Instant::now),
   });
   if at != was {
      crate::modal::page_work(move || report(at.0, at.1));
   }
   // A press on the track reached the card under it as well, which would
   // drag the whole floating panel along with the thumb.
   crate::floating_panels::cancel_drag();
   crate::modal::refresh_overlays();
}

/// What the track at `page`, `section` and `node` is drawn with while a hand
/// holds one of its thumbs, or just after letting go, in place of the
/// plugin's own values.
pub fn live(page: u64, section: usize, node: u32) -> Option<(f32, f32)> {
   let held = slide();
   let found = held
      .as_ref()
      .filter(|slide| {
         slide.grab.page == page
            && slide.grab.section == section
            && slide.grab.node == node
            && slide.done.is_none_or(|done| done.elapsed() < SETTLE)
      })
      .map(|slide| slide.at);
   drop(held);
   found
}

/// Whether a thumb is being dragged right now, which a floating panel asks
/// before it starts a drag of its own.
pub fn sliding() -> bool {
   let held = slide();
   let found = held.as_ref().is_some_and(|slide| slide.done.is_none());
   drop(held);
   found
}

/// Advances a drag from the pointer and reports whether one is still live, so
/// the frame asks for the next one. Runs before the page is built, so this
/// frame already draws where the pointer is.
pub fn step() -> bool {
   let mut guard = slide();
   let Some(live) = guard.as_mut() else {
      return false;
   };
   // The value a released thumb keeps is only worth drawing for a moment.
   if let Some(done) = live.done {
      if done.elapsed() >= SETTLE {
         *guard = None;
      }
      return false;
   }
   // A pointer that answers nothing finishes the drag on the value the thumb
   // last held: on Linux the reader goes quiet while the pointer is outside
   // Discord's window, and a system with no reader never starts a drag. The
   // value is not recomputed, since every step reads the grab's own start and
   // a missing pointer would snap the thumb back to it.
   let Some(pointer) = phoenix_ui_desktop::pointer() else {
      live.done = Some(Instant::now());
      let (report, at) = (Arc::clone(&live.grab.on_slide), live.at);
      live.sent = at;
      drop(guard);
      crate::modal::page_work(move || report(at.0, at.1));
      return false;
   };
   let moved = (pointer.x - live.from) / live.grab.span.max(1.0);
   let value = |start: f32| (live.grab.snap)((start + moved).clamp(0.0, 1.0));
   let at = match (live.grab.thumb, live.grab.range) {
      (Thumb::Low, false) => (value(live.grab.low), value(live.grab.low)),
      // The ends hold each other apart rather than crossing, since the
      // readout beside them reads low to high.
      (Thumb::Low, true) => (value(live.grab.low).min(live.grab.high), live.grab.high),
      (Thumb::High, _) => (live.grab.low, value(live.grab.high).max(live.grab.low)),
   };
   live.at = at;
   // A released thumb reports once more even if it did not move on this
   // step, so a plugin that only watches the end of a drag sees where it
   // landed.
   let up = !pointer.primary_down;
   if up {
      live.done = Some(Instant::now());
   }
   if live.at != live.sent || up {
      live.sent = live.at;
      let (report, at) = (Arc::clone(&live.grab.on_slide), live.at);
      drop(guard);
      crate::modal::page_work(move || report(at.0, at.1));
   }
   !up
}
