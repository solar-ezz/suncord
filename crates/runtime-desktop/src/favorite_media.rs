//! Gives still image attachments, linked images and inline videos Discord's
//! native GIF favorite star.

mod poster;
mod render;
mod video;

use std::{
   borrow::Cow,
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
   GIF_CAP,
   GifLayout,
};

type BuildFn = unsafe extern "C" fn(*mut u8, usize, usize, usize, usize) -> *mut u8;
type StringFn = unsafe extern "C" fn(*mut u8, *const u8, usize) -> *mut u8;
type AccessoryFn =
   unsafe extern "C" fn(*mut u8, usize, *const u8, usize, u8, u8, u8, usize) -> *mut u8;
type AnimatedFn = unsafe extern "C" fn(*const u8, usize, *const u8, usize, u8) -> bool;

static ORIGINAL: OnceLock<BuildFn> = OnceLock::new();
static ACCESSORY: OnceLock<AccessoryFn> = OnceLock::new();
static ANIMATED: OnceLock<AnimatedFn> = OnceLock::new();
static FOUND: OnceLock<FavoriteMedia> = OnceLock::new();
static ENABLED: AtomicBool = AtomicBool::new(false);

pub fn install(image: &Image<'static>, ix: &crate::located::LazyIndex<'_>) {
   let found = match crate::located::FAVORITE_MEDIA.get(ix) {
      Ok(found) => found,
      Err(err) => {
         log::warn!("favorite media: {err}");
         return;
      },
   };
   let _ = FOUND.set(found);
   render::install(image, &found);
   video::install(image, &found);
   poster::install(image, &found);
   // SAFETY: the locator validates the builder and its returned Vec layout;
   // installation runs before Discord starts its threads.
   if let Some(original) = unsafe {
      crate::hook_sret::<BuildFn>(
         image,
         found.build,
         build as *const () as usize,
         "favorite media",
      )
   } {
      let _ = ORIGINAL.set(original);
   }
   // SAFETY: the locator picks the builder's one attachment call to its
   // gif/webp/avif test, which takes two borrowed strs and a flag. Installation
   // runs before Discord starts its threads.
   // The embed helper's call to the same test decides for linked images.
   for site in [found.animated_call, found.embed_animated_call] {
      match unsafe { image.hook_call(site, &[], animated as *const () as usize) } {
         // SAFETY: the original target keeps the test's ABI.
         Ok(original) => {
            let _ = ANIMATED.set(unsafe { std::mem::transmute::<usize, AnimatedFn>(original) });
         },
         Err(err) => log::warn!("favorite media animated: {err}"),
      }
   }
   // SAFETY: the locator validates the native accessory selector's arguments
   // for this build's calling convention.
   if let Some(original) = unsafe {
      crate::hook_sret::<AccessoryFn>(
         image,
         found.accessory,
         accessory as *const () as usize,
         "favorite media accessory",
      )
   } {
      let _ = ACCESSORY.set(original);
   }
   if ready() {
      log::info!("favorite media: native star hooks installed");
   }
}

pub fn ready() -> bool {
   ORIGINAL.get().is_some()
      && ANIMATED.get().is_some()
      && ACCESSORY.get().is_some()
      && render::ready()
}

pub fn enable(on: bool) {
   ENABLED.store(on, Ordering::Release);
}

/// A `GifFavorite`'s values: the URL Discord keys it by, its source, size
/// and whether it is a video.
struct Favorite<'a> {
   key:    Cow<'a, [u8]>,
   src:    Cow<'a, [u8]>,
   width:  u32,
   height: u32,
   video:  bool,
}

/// A `GifFavorite` whose Strings borrow a [`Favorite`], for the star
/// selector, which only reads and copies them.
#[repr(C, align(8))]
struct Borrowed([u8; GIF_CAP]);

impl<'a> Favorite<'a> {
   /// A favorite for media at `src`, keyed by its cdn URL where `src` is the
   /// media proxy's.
   fn of_src(src: &'a [u8], width: u32, height: u32, video: bool) -> Self {
      const PROXY: &[u8] = b"https://media.discordapp.net/attachments/";
      const CDN: &[u8] = b"https://cdn.discordapp.com/attachments/";
      let key = src
         .strip_prefix(PROXY)
         .map_or(Cow::Borrowed(src), |rest| Cow::Owned([CDN, rest].concat()));
      Self {
         key,
         src: Cow::Borrowed(src),
         width,
         height,
         video,
      }
   }

   /// The values of the live `GifFavorite` at `at`.
   ///
   /// # Safety
   ///
   /// `at` is a live `GifFavorite` with `layout`, outliving `'a`.
   unsafe fn read(at: *const u8, layout: &GifLayout) -> Option<Self> {
      // SAFETY: the caller's guarantees.
      unsafe {
         Some(Self {
            key:    Cow::Borrowed(http_string(at.add(layout.url))?),
            src:    Cow::Borrowed(http_string(at.add(layout.src))?),
            width:  at.add(layout.width).cast::<u32>().read_unaligned(),
            height: at.add(layout.height).cast::<u32>().read_unaligned(),
            video:  at.add(layout.video).read() != 0,
         })
      }
   }

   fn into_owned(self) -> Favorite<'static> {
      Favorite {
         key:    Cow::Owned(self.key.into_owned()),
         src:    Cow::Owned(self.src.into_owned()),
         width:  self.width,
         height: self.height,
         video:  self.video,
      }
   }

   fn borrowed(&self, layout: &GifLayout) -> Borrowed {
      let mut out = Borrowed([0; GIF_CAP]);
      let words = |s: &[u8]| [s.len(), s.as_ptr() as usize, s.len()];
      let mut put = |at: usize, bytes: &[u8]| out.0[at..at + bytes.len()].copy_from_slice(bytes);
      for (at, string) in [(layout.url, &self.key), (layout.src, &self.src)] {
         put(at, &words(string).map(usize::to_le_bytes).concat());
      }
      put(layout.width, &self.width.to_le_bytes());
      put(layout.height, &self.height.to_le_bytes());
      put(layout.video, &[u8::from(self.video)]);
      out
   }

   /// Writes these values over the absent `GifFavorite` at `at`, as Strings
   /// Discord owns.
   ///
   /// # Safety
   ///
   /// `at` holds `layout.size` writable bytes owning nothing, and `clone` is
   /// Discord's `String::from(&str)`.
   unsafe fn write(&self, at: *mut u8, layout: &GifLayout, clone: StringFn) {
      // SAFETY: the caller's guarantees; the constructor copies each slice.
      unsafe {
         at.write_bytes(0, layout.size);
         clone(at.add(layout.url), self.key.as_ptr(), self.key.len());
         clone(at.add(layout.src), self.src.as_ptr(), self.src.len());
         at.add(layout.width)
            .cast::<u32>()
            .write_unaligned(self.width);
         at.add(layout.height)
            .cast::<u32>()
            .write_unaligned(self.height);
         at.add(layout.video).write(u8::from(self.video));
      }
   }
}

/// Discord renders the GIF star only from its animated media component, which
/// it picks for attachments this test calls animated. Still attachments pass,
/// so they take that component with their own URL.
extern "C" fn animated(
   url: *const u8,
   url_len: usize,
   proxy: *const u8,
   proxy_len: usize,
   flagged: u8,
) -> bool {
   // SAFETY: forwards the builder's arguments unchanged.
   let original = unsafe { ANIMATED.wait()(url, url_len, proxy, proxy_len, flagged) };
   if original || !ENABLED.load(Ordering::Acquire) {
      return original;
   }
   // Discord's test reads the first URL unless it is empty.
   let (url, len) = if url_len == 0 {
      (proxy, proxy_len)
   } else {
      (url, url_len)
   };
   if url.is_null() || len > 64 * 1024 {
      return false;
   }
   // SAFETY: the builder passes a live, initialized URL slice.
   still_image(unsafe { std::slice::from_raw_parts(url, len) })
}

fn still_image(url: &[u8]) -> bool {
   const STILLS: [&[u8]; 10] = [
      b"png", b"jpg", b"jpeg", b"jfif", b"webp", b"bmp", b"tif", b"tiff", b"heic", b"heif",
   ];
   let path = url
      .split(|&b| b == b'?' || b == b'#')
      .next()
      .unwrap_or_default();
   path.iter().rposition(|&b| b == b'.').is_some_and(|dot| {
      STILLS
         .iter()
         .any(|still| path[dot + 1..].eq_ignore_ascii_case(still))
   })
}

extern "C" fn accessory(
   out: *mut u8,
   window: usize,
   favorite: *const u8,
   id: usize,
   format: u8,
   allowed: u8,
   selected: u8,
   context: usize,
) -> *mut u8 {
   let enabled = ENABLED.load(Ordering::Acquire) && !favorite.is_null();
   let found = FOUND.get();
   if enabled && allowed == 0 && selected == 0 && found.is_some_and(|found| ours(favorite, found)) {
      // Discord shows its GIF badge here, which media we added stars to lack.
      // SAFETY: `out` is the selector's Option<AnyElement> slot, None when zero.
      unsafe { out.cast::<u64>().write_unaligned(0) };
      return out;
   }
   // The selector only accepts GIF metadata, so other formats pass as one.
   let format = match found {
      Some(found) if enabled => found.gif_format,
      _ => format,
   };
   // SAFETY: the arguments and metadata lifetime come from the original caller.
   unsafe {
      ACCESSORY.wait()(
         out, window, favorite, id, format, allowed, selected, context,
      )
   }
}

fn ours(favorite: *const u8, found: &FavoriteMedia) -> bool {
   // SAFETY: the selector borrows live GifFavorite metadata, whose source
   // String offset the locator verified.
   unsafe { http_string(favorite.add(found.gif.src)) }.is_some_and(render::is_promoted)
}

extern "C" fn build(
   out: *mut u8,
   context: usize,
   message: usize,
   options: usize,
   extra: usize,
) -> *mut u8 {
   let original = *ORIGINAL.wait();
   // SAFETY: these are the unmodified arguments from Discord's builder call.
   let result = unsafe { original(out, context, message, options, extra) };
   if ENABLED.load(Ordering::Acquire)
      && !result.is_null()
      && let Some(found) = FOUND.get()
   {
      // SAFETY: the original has initialized this Vec and retains exclusive
      // ownership until this hook returns it to its caller.
      unsafe { populate(result, found) };
   }
   result
}

unsafe fn populate(vector: *mut u8, found: &FavoriteMedia) {
   // SAFETY: vector is the initialized three-word Vec returned by the builder.
   let (capacity, items, len) = unsafe {
      (
         vector.cast::<usize>().read_unaligned(),
         vector.add(8).cast::<*mut u8>().read_unaligned(),
         vector.add(16).cast::<usize>().read_unaligned(),
      )
   };
   if len > capacity || len > 1024 || items.is_null() {
      return;
   }
   // SAFETY: the locator identified the host's String::from(&str) constructor.
   // Its allocator must own strings later freed by Discord.
   let clone: StringFn = unsafe { std::mem::transmute(found.string_from_slice) };
   for index in 0..len {
      // SAFETY: index is within the live Vec and the locator verified its stride.
      unsafe { populate_item(items.add(index * found.item_size), found, clone) };
   }
}

/// Gives a promoted still attachment the GIF metadata its star saves. Embeds
/// are left alone: Discord treats an embed with GIF metadata as a GIF embed,
/// which no longer opens the media viewer.
unsafe fn populate_item(item: *mut u8, found: &FavoriteMedia, clone: StringFn) {
   // SAFETY: the locator bounds all these fields within the live MediaItem, and
   // the favorite and animation start with their validated Option niches.
   let (favorite, promoted, width, height) = unsafe {
      (
         item.add(found.favorite),
         item.add(found.kind).read() == found.image_kind
            && item.add(found.animation).cast::<usize>().read_unaligned() != usize::MAX,
         dimension(item.add(found.width)),
         dimension(item.add(found.height)),
      )
   };
   // SAFETY: as above.
   if !promoted || unsafe { favorite.cast::<usize>().read_unaligned() } != usize::MAX {
      return;
   }
   let (Some(width), Some(height)) = (width, height) else {
      return;
   };
   // SAFETY: the locator confirms that the URL uses the host String layout.
   let Some(url) = (unsafe { http_string(item.add(found.url)) }) else {
      return;
   };
   render::promote(url);
   // SAFETY: the optional metadata was absent, so it owns no strings to drop,
   // and the parent MediaItem stays untouched until the writes finish.
   unsafe {
      Favorite::of_src(url, width, height, false).write(favorite, &found.gif, clone);
   }
}

unsafe fn dimension(field: *const u8) -> Option<u32> {
   // SAFETY: field is the validated native Option<u32>, with tag then value.
   unsafe {
      if field.cast::<u32>().read_unaligned() != 1 {
         return None;
      }
      let value = field.add(4).cast::<u32>().read_unaligned();
      (value > 0).then_some(value)
   }
}

unsafe fn http_string<'a>(field: *const u8) -> Option<&'a [u8]> {
   // SAFETY: field is a native String borrowed from the live MediaItem.
   let (capacity, ptr, len) = unsafe {
      (
         field.cast::<usize>().read_unaligned(),
         field.add(8).cast::<*const u8>().read_unaligned(),
         field.add(16).cast::<usize>().read_unaligned(),
      )
   };
   if ptr.is_null() || len > capacity || len > 64 * 1024 || len == 0 {
      return None;
   }
   // SAFETY: the String's initialized bytes stay alive for this builder call.
   let bytes = unsafe { std::slice::from_raw_parts(ptr, len) };
   (bytes.starts_with(b"https://") || bytes.starts_with(b"http://")).then_some(bytes)
}

#[cfg(test)]
mod tests {
   use phoenix_sigs::locate::favorite_media::GifLayout;

   use super::{
      Favorite,
      still_image,
   };

   #[test]
   fn only_still_image_paths_are_promoted() {
      assert!(still_image(
         b"https://cdn.discordapp.com/attachments/1/2/c.PNG?ex=1&hm=2"
      ));
      assert!(still_image(
         b"https://media.discordapp.net/attachments/1/2/photo.jpeg"
      ));
      assert!(!still_image(
         b"https://cdn.discordapp.com/attachments/1/2/c.gif?x=.png"
      ));
      assert!(!still_image(
         b"https://cdn.discordapp.com/attachments/1/2/clip.mp4"
      ));
      assert!(!still_image(
         b"https://cdn.discordapp.com/attachments/1/2/noext"
      ));
   }

   #[test]
   fn attachment_favorites_use_the_cdn_url() {
      let proxied = b"https://media.discordapp.net/attachments/1/2/a.mp4?ex=1";
      assert_eq!(
         &*Favorite::of_src(proxied, 1, 1, true).key,
         b"https://cdn.discordapp.com/attachments/1/2/a.mp4?ex=1"
      );
      let external = b"https://images-ext-1.discordapp.net/external/x/a.png";
      assert_eq!(&*Favorite::of_src(external, 1, 1, false).key, external);
   }

   #[test]
   fn borrowed_metadata_reads_back() {
      let layout = GifLayout {
         url:    0,
         src:    24,
         width:  48,
         height: 52,
         video:  56,
         size:   64,
      };
      let src = b"https://media.discordapp.net/attachments/1/2/a.png";
      let favorite = Favorite::of_src(src, 640, 480, true);
      let borrowed = favorite.borrowed(&layout);
      // SAFETY: `borrowed` lays out `layout` with Strings borrowing `favorite`.
      let read = unsafe { Favorite::read(borrowed.0.as_ptr(), &layout) }.unwrap();
      assert_eq!((&*read.key, &*read.src), (&*favorite.key, &src[..]));
      assert_eq!((read.width, read.height, read.video), (640, 480, true));
   }
}
