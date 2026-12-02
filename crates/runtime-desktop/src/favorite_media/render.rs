//! Routes promoted still images to Discord's animated media component, the
//! only attachment component that draws the GIF star.

use std::{
   collections::HashSet,
   hash::{
      DefaultHasher,
      Hash,
      Hasher,
   },
   sync::{
      LazyLock,
      Mutex,
      OnceLock,
      PoisonError,
      atomic::Ordering,
   },
};

use phoenix_hook::image::Image;
use phoenix_sigs::locate::favorite_media::FavoriteMedia;

use super::{
   ENABLED,
   FOUND,
};

type RenderFn = unsafe extern "C" fn(
   usize,
   usize,
   *const u8,
   f32,
   f32,
   f32,
   usize,
   u8,
   u8,
   u8,
   u8,
   u8,
   u8,
   usize,
   usize,
   u8,
   usize,
) -> usize;

/// `(builder, clickable, captures)`, the captures holding the `MediaItem`
/// second.
type ClickFn = unsafe extern "C" fn(usize, u8, *const usize) -> usize;

static ORIGINAL: OnceLock<RenderFn> = OnceLock::new();
static CLICK: OnceLock<ClickFn> = OnceLock::new();
/// URL hashes of still images promoted to animated items, whose favorite
/// metadata this module supplied.
static PROMOTED: LazyLock<Mutex<HashSet<u64>>> = LazyLock::new(Mutex::default);
// ponytail: cleared wholesale past this size, an LRU if long sessions lose
// stars.
const MAX_PROMOTED: usize = 4096;

pub(super) fn install(image: &Image<'static>, found: &FavoriteMedia) {
   // SAFETY: the locator checks the renderer reads exactly seventeen
   // arguments, three of them floats, a byte flag in the thirteenth, and the
   // MediaItem animation.
   if let Some(original) = unsafe {
      crate::hook_sret::<RenderFn>(
         image,
         found.render,
         render as *const () as usize,
         "favorite media render",
      )
   } {
      let _ = ORIGINAL.set(original);
   }
   // SAFETY: the locator ties this wrapper to the renderer's inverted playback
   // flag; it takes a builder, that byte, and a pointer to its captures.
   if let Some(original) = unsafe {
      crate::hook_sret::<ClickFn>(
         image,
         found.clickable,
         clickable as *const () as usize,
         "favorite media click",
      )
   } {
      let _ = CLICK.set(original);
   }
}

pub(super) fn ready() -> bool {
   ORIGINAL.get().is_some() && CLICK.get().is_some()
}

pub(super) fn key(url: &[u8]) -> u64 {
   let mut hasher = DefaultHasher::new();
   url.hash(&mut hasher);
   hasher.finish()
}

pub(super) fn promote(url: &[u8]) {
   let mut set = PROMOTED.lock().unwrap_or_else(PoisonError::into_inner);
   if set.len() >= MAX_PROMOTED {
      set.clear();
   }
   set.insert(key(url));
}

/// Whether `url` is a still image promoted here, so its favorite metadata is
/// ours rather than Discord's.
pub(super) fn is_promoted(url: &[u8]) -> bool {
   PROMOTED
      .lock()
      .unwrap_or_else(PoisonError::into_inner)
      .contains(&key(url))
}

fn promoted_image(item: *const u8, found: &FavoriteMedia) -> bool {
   // SAFETY: the renderer borrows a live MediaItem whose kind and URL offsets
   // the locator bounded within its stride.
   !item.is_null()
      && unsafe {
         item.add(found.kind).read() == found.image_kind
            && super::http_string(item.add(found.url)).is_some_and(is_promoted)
      }
}

/// Discord drops the click that opens the media viewer for media playing
/// inline. A promoted still only plays to reach the GIF star, so it keeps it.
extern "C" fn clickable(builder: usize, clickable: u8, captures: *const usize) -> usize {
   let clickable = if clickable == 0
      && !captures.is_null()
      && ENABLED.load(Ordering::Acquire)
      // SAFETY: the wrapper's captures are live pointers, the MediaItem second.
      && FOUND.get().is_some_and(|found| promoted_image(unsafe { captures.add(1).read() } as *const u8, found))
   {
      1
   } else {
      clickable
   };
   // SAFETY: forwards Discord's arguments with only the click flag changed.
   unsafe { CLICK.wait()(builder, clickable, captures) }
}

extern "C" fn render(
   message: usize,
   index: usize,
   item: *const u8,
   width: f32,
   height: f32,
   scale: f32,
   a7: usize,
   a8: u8,
   a9: u8,
   a10: u8,
   a11: u8,
   a12: u8,
   play: u8,
   a14: usize,
   a15: usize,
   a16: u8,
   context: usize,
) -> usize {
   let play = if play == 0
      && !item.is_null()
      && ENABLED.load(Ordering::Acquire)
      && FOUND.get().is_some_and(|found| promoted_image(item, found))
   {
      1
   } else {
      play
   };
   // SAFETY: forwards Discord's arguments, with playback requested only for a
   // still image whose animation is its own URL.
   let original = || unsafe {
      ORIGINAL.wait()(
         message, index, item, width, height, scale, a7, a8, a9, a10, a11, a12, play, a14, a15,
         a16, context,
      )
   };
   super::poster::rendering(
      super::poster::Media {
         id: index,
         item,
         context: context as *const u8,
         width,
         height,
      },
      original,
   )
}
