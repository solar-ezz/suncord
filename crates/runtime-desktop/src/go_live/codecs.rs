//! Go Live codec choice for Windows Phoenix.
//!
//! A voice connection advertises the codec list `go_live::codecs` locates, built
//! with Phoenix's own A/V overrides applied: a denied codec keeps `decode` (it still plays
//! others' streams) and loses `encode`, and when the server picks it anyway Phoenix
//! re-advertises without it. This hook clears `encode` the same way for the codecs the plugin's
//! profile denies, so connections built after a change stop offering them. The server still
//! picks among what is left, so denying is a preference, not a guarantee of a codec.

use std::sync::OnceLock;

use phoenix_hook::image::Image;
use phoenix_sigs::locate::go_live::{
   self,
   Codecs,
};

use super::CodecSet;
use crate::located::LazyIndex;

// Win64 `(out, connection) -> out`; R8/R9 are forwarded unchanged in case the builder reads them.
type Build = unsafe extern "system" fn(*mut u8, *mut u8, usize, usize) -> *mut u8;

struct Hook {
   original: Build,
   layout:   Codecs,
}
static HOOK: OnceLock<Hook> = OnceLock::new();
/// A connection lists a handful of audio and video codecs; a longer list is not one.
const MAX_ENTRIES: usize = 64;
const MAX_TEXT: usize = 32;
const VIDEO: &[u8] = b"video";

pub fn install(image: &Image<'static>, ix: &LazyIndex<'_>) -> Result<(), String> {
   let codecs = crate::located::get("go_live::codecs", || go_live::codecs(ix))?;
   if codecs.stride > 0x400 || codecs.encode >= codecs.stride {
      return Err(format!("codec entry layout {codecs:x?} is implausible"));
   }
   if HOOK.get().is_some() {
      return Err("already installed".into());
   }
   // SAFETY: runs from prepare before voice connections exist. The locator matched the function
   // a connection calls as `build(out, connection)` before reading `out` back as the codec
   // list, and the image and trampoline live to exit.
   let original: Build = unsafe {
      crate::hook(image, codecs.build, build as *const () as usize, "Go Live codecs")
   }
   .ok_or("unable to install codec list hook")?;
   drop(HOOK.set(Hook {
      original,
      layout: codecs,
   }));
   Ok(())
}

/// Whether the hook installed, so `denyCodecs` takes effect.
pub fn installed() -> bool {
   HOOK.get().is_some()
}

/// One advertised codec.
#[derive(Clone, Copy, Debug)]
pub struct Entry<'a> {
   pub video:  bool,
   pub name:   &'a [u8],
   pub encode: u8,
}

/// Entries whose `encode` flag to clear: denied video codecs Phoenix would encode, unless that
/// would leave no video codec to encode.
pub fn to_clear(entries: &[Entry<'_>], deny: CodecSet) -> Vec<usize> {
   let encodable = |entry: &Entry<'_>| entry.video && entry.encode == 1;
   let clear = entries
      .iter()
      .enumerate()
      .filter(|(_, entry)| encodable(entry) && deny.denies(entry.name))
      .map(|(at, _)| at)
      .collect::<Vec<_>>();
   let left = entries.iter().filter(|entry| encodable(entry)).count() - clear.len();
   if left == 0 { Vec::new() } else { clear }
}

/// Text of the `String` whose pointer sits at `at` (its length 8 bytes later).
///
/// # Safety
/// `at` must point at a live `String`'s pointer and length.
const unsafe fn text<'a>(at: *const u8) -> Option<&'a [u8]> {
   // SAFETY: the caller passes a live String's pointer and length fields.
   let (ptr, len) = unsafe {
      (at.cast::<*const u8>().read_unaligned(), at.add(8).cast::<usize>().read_unaligned())
   };
   if ptr.is_null() || len > MAX_TEXT {
      return None;
   }
   // SAFETY: a String's pointer and length describe its initialized bytes.
   Some(unsafe { std::slice::from_raw_parts(ptr, len) })
}

/// Clears `encode` on the denied entries of the list at `out`.
///
/// # Safety
/// `out` must be the list the located builder just returned, laid out as `layout` describes.
unsafe fn deny_in(out: *mut u8, layout: &Codecs, deny: CodecSet) -> Result<(), String> {
   // SAFETY: the builder wrote the list's pointer, length and capacity at the located offsets.
   let (list, len, cap) = unsafe {
      (
         out.add(layout.list_ptr).cast::<*mut u8>().read_unaligned(),
         out.add(layout.list_len).cast::<usize>().read_unaligned(),
         out.add(layout.list_cap).cast::<usize>().read_unaligned(),
      )
   };
   if list.is_null() || len > cap || len > MAX_ENTRIES {
      return Err(format!("list of {len} entries in {cap} is not a codec list"));
   }
   let mut entries = Vec::with_capacity(len);
   for at in 0..len {
      // SAFETY: `at < len` entries of `stride` bytes each, all written by the builder.
      let entry = unsafe { list.add(at * layout.stride) };
      // SAFETY: the name and kind are Strings at their located offsets in a live entry, and
      // the encode flag is a byte inside it.
      let (name, kind, encode) = unsafe {
         (
            text(entry.add(layout.name)),
            text(entry.add(layout.kind)),
            entry.add(layout.encode).read(),
         )
      };
      let (Some(name), Some(kind)) = (name, kind) else {
         return Err(format!("entry {at} has no readable name or kind"));
      };
      // Phoenix keeps more than two states here (audio entries hold 2) and only encodes an
      // entry whose flag is exactly 1, so only those are cleared.
      entries.push(Entry { video: kind == VIDEO, name, encode });
   }
   for at in to_clear(&entries, deny) {
      // SAFETY: the same live entry's encode byte, written before the caller reads the list.
      unsafe { list.add(at * layout.stride + layout.encode).write(0) };
   }
   Ok(())
}

unsafe extern "system" fn build(
   out: *mut u8,
   connection: *mut u8,
   r8: usize,
   r9: usize,
) -> *mut u8 {
   let hook = HOOK.wait();
   // SAFETY: arguments are forwarded unchanged to the located original.
   let ret = unsafe { (hook.original)(out, connection, r8, r9) };
   let deny = super::denied_codecs();
   if !deny.is_empty() && !out.is_null() {
      // SAFETY: `out` is the codec list the original just built in the caller's frame.
      if let Err(why) = unsafe { deny_in(out, &hook.layout, deny) } {
         log::warn!("Go Live codecs: left the list alone: {why}");
      }
   }
   ret
}

#[cfg(test)]
mod tests {
   use super::{
      CodecSet,
      Entry,
      to_clear,
   };

   fn deny(json: &str) -> CodecSet {
      serde_json::from_str(json).unwrap()
   }

   fn video(name: &str, encode: u8) -> Entry<'_> {
      Entry { video: true, name: name.as_bytes(), encode }
   }

   #[test]
   fn denied_video_codecs_stop_encoding() {
      let list = [
         video("AV1", 1),
         video("H265", 1),
         video("H264", 1),
         video("VP8", 1),
         Entry { video: false, name: b"opus", encode: 1 },
      ];
      assert_eq!(to_clear(&list, deny(r#"["AV1"]"#)), [0]);
      assert_eq!(to_clear(&list, deny(r#"["AV1","H265"]"#)), [0, 1]);
      assert_eq!(to_clear(&list, CodecSet::default()), [0usize; 0]);
   }

   #[test]
   fn names_match_phoenix_spellings() {
      let set = deny(r#"["AV1","H265"]"#);
      assert!(set.denies(b"av1x") && set.denies(b"HEVC") && set.denies(b"h265"));
      assert!(!set.denies(b"H264") && !set.denies(b"VP9"));
   }

   #[test]
   fn never_leaves_nothing_to_encode() {
      let only = [video("AV1", 1), video("H265", 0)];
      assert_eq!(to_clear(&only, deny(r#"["AV1"]"#)), [0usize; 0]);
   }

   #[test]
   fn always_needed_codecs_cannot_be_denied() {
      assert!(serde_json::from_str::<CodecSet>(r#"["H264"]"#).is_err());
      assert!(serde_json::from_str::<CodecSet>(r#"["VP8"]"#).is_err());
   }
}
