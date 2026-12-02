//! Adds Discord's GIF star to the inline video player. Its render only asks
//! for the star in the animated branch (muted, looping GIF videos), so the
//! player branch's root gets the same accessory, in a hover layer, before it
//! is finished.

use std::{
   cell::Cell,
   sync::{
      OnceLock,
      atomic::{
         AtomicBool,
         Ordering,
      },
   },
};

use phoenix_hook::image::Image;
use phoenix_sigs::locate::favorite_media::{
   FavoriteMedia,
   VIDEO_DIV_CAP,
};

use super::{
   AccessoryFn,
   ENABLED,
   FOUND,
   Favorite,
};
use crate::gpui::{
   self,
   RawAnyElement,
};

type RenderFn = unsafe extern "C" fn(*mut u8, *mut u8, usize, usize) -> *mut u8;
type FinishFn = unsafe extern "C" fn(*mut u8, *mut u8) -> *mut u8;
type ChildrenFn = unsafe extern "C" fn(*mut u8, *mut u8, *mut u8) -> *mut u8;

static RENDER: OnceLock<RenderFn> = OnceLock::new();
static FINISH: OnceLock<FinishFn> = OnceLock::new();
static BROKEN: AtomicBool = AtomicBool::new(false);
const POSITION_ABSOLUTE: u8 = 1;

thread_local! {
   /// The component and app of the video render on this thread.
   static RENDERING: Cell<(usize, usize)> = const { Cell::new((0, 0)) };
}

#[repr(C, align(16))]
struct Root([u8; VIDEO_DIV_CAP]);

pub(super) fn install(image: &Image<'static>, found: &FavoriteMedia) {
   let video = &found.video;
   // SAFETY: the locator ties this site to the player branch's `into_any` on
   // the render's return slot, `(out, root)`. Installation runs before
   // Discord starts its threads.
   match unsafe { image.hook_call(video.finish, &[], finish as *const () as usize) } {
      // SAFETY: the original target keeps the call's ABI.
      Ok(original) => {
         let _ = FINISH.set(unsafe { std::mem::transmute::<usize, FinishFn>(original) });
      },
      Err(err) => {
         log::warn!("favorite video finish: {err}");
         return;
      },
   }
   // SAFETY: the locator found this render through its component, window and
   // app arguments after the return slot.
   if let Some(original) = unsafe {
      crate::hook_sret::<RenderFn>(
         image,
         video.render,
         render as *const () as usize,
         "favorite video render",
      )
   } {
      let _ = RENDER.set(original);
      log::info!("favorite media: video star hooks installed");
   }
}

extern "C" fn render(out: *mut u8, component: *mut u8, window: usize, app: usize) -> *mut u8 {
   let outer = RENDERING.replace((component as usize, app));
   // SAFETY: forwards Discord's arguments unchanged.
   let result = unsafe { RENDER.wait()(out, component, window, app) };
   RENDERING.set(outer);
   result
}

extern "C" fn finish(out: *mut u8, root: *mut u8) -> *mut u8 {
   let (component, app) = RENDERING.get();
   if ENABLED.load(Ordering::Acquire)
      && component != 0
      && let Some(found) = FOUND.get()
   {
      // SAFETY: this call runs inside the render that recorded the component,
      // and `root` is its player branch's live root.
      unsafe { add_star(root, component as *const u8, app, found) };
   }
   // SAFETY: forwards Discord's arguments, `root` holding the same type.
   unsafe { FINISH.wait()(out, root) }
}

unsafe fn add_star(root: *mut u8, component: *const u8, app: usize, found: &FavoriteMedia) {
   let video = &found.video;
   // SAFETY: the locator read these offsets from the render's own accessory
   // call on the same component.
   let (context, favorite, id) = unsafe {
      (
         component.add(video.context),
         component.add(video.favorite),
         component.add(video.id).cast::<usize>().read_unaligned(),
      )
   };
   // SAFETY: as above; the context starts with its tag.
   if unsafe { context.cast::<u32>().read_unaligned() } == video.no_accessory {
      return;
   }
   // SAFETY: the favorite is the component's validated Option<GifFavorite>.
   let star = if unsafe { favorite.cast::<usize>().read_unaligned() } == usize::MAX {
      // SAFETY: the source is the component's live String.
      let Some(src) = (unsafe { super::http_string(component.add(video.src)) }) else {
         return;
      };
      // SAFETY: the width and height are the component's f32 pair.
      let [width, height] = [0, 4].map(|at| {
         dimension(unsafe {
            component
               .add(video.size + at)
               .cast::<f32>()
               .read_unaligned()
         })
      });
      let metadata = Favorite::of_src(src, width, height, true).borrowed(&found.gif);
      // SAFETY: as below, with metadata borrowing `src`.
      unsafe { star_layer(context, metadata.0.as_ptr(), id, app, found) }
   } else {
      // SAFETY: the selector borrows the component's own metadata.
      unsafe { star_layer(context, favorite, id, app, found) }
   };
   let Some(mut layer) = star else {
      return;
   };
   let mut moved = Root([0; VIDEO_DIV_CAP]);
   // SAFETY: `children` moves the root (`div_size` bytes, within the buffer)
   // and the layer, a `Some(AnyElement)`, into `moved`; moving it back leaves
   // `root` live.
   unsafe {
      std::mem::transmute::<usize, ChildrenFn>(video.children)(
         moved.0.as_mut_ptr(),
         root,
         (&raw mut layer).cast(),
      );
      std::ptr::copy_nonoverlapping(moved.0.as_ptr(), root, video.div_size);
   }
}

/// Discord's GIF star for `metadata`, shown as if hovered, in a layer that
/// only shows it while the pointer is over the media.
///
/// # Safety
///
/// `context` is a live accessory context, `metadata` a `GifFavorite` (whose
/// borrowed Strings the selector only reads and copies), `id` the media id
/// Discord passes with them and `app` the rendering `App`.
pub(super) unsafe fn star_layer(
   context: *const u8,
   metadata: *const u8,
   id: usize,
   app: usize,
   found: &FavoriteMedia,
) -> Option<RawAnyElement> {
   let mut accessory = [0u64; 4];
   // SAFETY: the caller's guarantees; the other arguments are the ones the
   // animated branch passes, with the star allowed and selected.
   unsafe {
      std::mem::transmute::<usize, AccessoryFn>(found.accessory)(
         accessory.as_mut_ptr().cast(),
         context as usize,
         metadata,
         id,
         found.gif_format,
         1,
         1,
         app,
      );
   }
   if accessory[0] == 0 {
      return None;
   }
   hover_layer(accessory)
}

/// The star in a layer over the whole player, transparent until the pointer
/// is over it. Discord shows the star on GIFs from a hover state that only
/// their own tile sets, so the player gets a native hover style instead.
fn hover_layer(star: [u64; 4]) -> Option<RawAnyElement> {
   if BROKEN.load(Ordering::Relaxed) {
      return None;
   }
   let mut layer = gpui::raw_div()?;
   gpui::style_div(&mut layer, |s| {
      s.set(s.at.position, POSITION_ABSOLUTE);
      s.lengths(&s.at.inset, gpui::gpui_px(0.0));
      s.float(s.at.opacity, 0.0);
   });
   // SAFETY: both are the 32-byte AnyElement the selector wrote.
   let mut star = unsafe { std::mem::transmute::<[u64; 4], RawAnyElement>(star) };
   let shown = |s: &gpui::Style| s.float(s.at.opacity, 1.0);
   if !gpui::hover_style(&mut layer, "sunbird-video-star", shown)
      || !gpui::push_any(&mut layer, &mut star)
   {
      // ponytail: leaks this one Div and star, then stops trying.
      BROKEN.store(true, Ordering::Relaxed);
      log::warn!("favorite video: no native hover style");
      return None;
   }
   gpui::div_any(layer)
}

#[expect(
   clippy::cast_possible_truncation,
   clippy::cast_sign_loss,
   reason = "clamped to a positive pixel size first"
)]
pub(super) const fn dimension(value: f32) -> u32 {
   value.clamp(1.0, 16384.0).round() as u32
}
