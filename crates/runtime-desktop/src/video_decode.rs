//! Keeps H.265 hardware (`DXVA` / Media Foundation) decoding off on Windows.
//!
//! AMD Polaris cards (RX 400/500) advertise an H.265 decoder that renders
//! corrupted frames, and Phoenix then misses the first frames of a stream and
//! renegotiates a codec before it shows anything. Only H.265 is refused here:
//! Phoenix ships no software H.264 decoder, so a stream in H.264 (Go Live, or
//! any streamer on a non-Polaris peer) plays only while the host still reports
//! the hardware H.264 decoder. `SUNBIRD_ALLOW_HW_H265=1` lets H.265 through.

use std::{
   ffi::c_void,
   sync::OnceLock,
};

use phoenix_hook::image::Image;

use crate::located::LazyIndex;

/// `VideoCodec::H265` discriminant in Discord's host decoder support check
/// (`0 = AV1, 1 = H265, 2 = H264, 3 = VP8, 4 = VP9`).
const CODEC_H265: u8 = 1;

const ENV_ALLOW_HW_H265: &str = "SUNBIRD_ALLOW_HW_H265";

type HwDecodeSupportedFn = unsafe extern "C" fn(*const c_void, u8) -> bool;

static ORIG: OnceLock<HwDecodeSupportedFn> = OnceLock::new();
static LOGGED_ONCE: OnceLock<()> = OnceLock::new();

/// Whether this process leaves H.265 hardware decode on.
fn allow_hw_h265() -> bool {
   std::env::var(ENV_ALLOW_HW_H265)
      .is_ok_and(|value| matches!(value.trim(), "1" | "true" | "TRUE" | "yes" | "YES"))
}

/// Hooks Discord's Windows hardware-decoder support queries from `prepare`
/// so neither Media Foundation nor DXVA offers H.265.
pub fn install(image: &Image<'static>, ix: &LazyIndex<'_>) {
   if !crate::X86_CODE || allow_hw_h265() {
      log::info!("video decode: H265 hardware decode allowed by {ENV_ALLOW_HW_H265}");
      return;
   }
   install_mf(image, ix);
   install_dxva(image, ix);
}

/// Removes H.265 from the decoder capabilities Discord cached on disk.
///
/// 100825 and later build the pinned decoder list from `hw-caps-v1.json`,
/// which `video-codec-probe.exe` writes from its own process, so a patch in
/// Discord's code never reaches it. The probe runs again in the background
/// each start, after this loads, which is why this runs before Discord's media
/// engine reads the file. `home` is Sunbird's, beside Phoenix's `cache`.
pub(crate) fn suppress_cached_h265(home: &std::path::Path) {
   if allow_hw_h265() {
      return;
   }
   let root = home.parent().unwrap_or(home);
   let path = root.join("cache").join("hw-caps-v1.json");
   let Ok(text) = std::fs::read_to_string(&path) else {
      return;
   };
   let Ok(mut caps) = serde_json::from_str::<serde_json::Value>(&text) else {
      log::warn!("video decode cache: {} is not JSON", path.display());
      return;
   };
   let mut removed = 0_usize;
   if let Some(decoders) = caps
      .get_mut("decoders")
      .and_then(serde_json::Value::as_array_mut)
   {
      for entry in decoders {
         let Some(inner) = entry
            .get_mut("value")
            .and_then(|value| value.get_mut("decoders"))
            .and_then(serde_json::Value::as_array_mut)
         else {
            continue;
         };
         for decoder in inner {
            let Some(codecs) = decoder
               .get_mut("codecs")
               .and_then(serde_json::Value::as_array_mut)
            else {
               continue;
            };
            let before = codecs.len();
            codecs.retain(|codec| codec.as_str() != Some("H265"));
            removed += before - codecs.len();
         }
      }
   }
   if removed == 0 {
      return;
   }
   let Ok(out) = serde_json::to_string(&caps) else {
      return;
   };
   let temporary = path.with_extension("json.sunbird");
   if std::fs::write(&temporary, out).is_err() {
      return;
   }
   if let Err(err) = std::fs::rename(&temporary, &path) {
      let _ = std::fs::remove_file(&temporary);
      log::warn!("video decode cache: {err}");
      return;
   }
   log::info!(
      "video decode cache: dropped {removed} H265 decoder entries from {}",
      path.display()
   );
}

fn install_mf(image: &Image<'static>, ix: &LazyIndex<'_>) {
   let func = match crate::located::get("video_decode::hw_decode_supported", || {
      phoenix_sigs::locate::video_decode::hw_decode_supported(ix)
   }) {
      Ok(func) => func,
      Err(err) => {
         log::info!("video decode hw: {err}; H265 falls back to the DXVA gate");
         return;
      },
   };

   // SAFETY: runs from `prepare` before Discord's threads start, `detour`
   // matches `HwDecodeSupportedFn`, and `ORIG` is populated immediately from
   // the returned trampoline.
   if let Some(orig) = unsafe {
      crate::hook::<HwDecodeSupportedFn>(
         image,
         func,
         detour as *const () as usize,
         "video_decode",
      )
   } {
      let _ = ORIG.set(orig);
      log::info!("video decode hw: H265 Media Foundation decode disabled at {func:#x}");
   }
}

fn install_dxva(image: &Image<'static>, ix: &LazyIndex<'_>) {
   let patch = match crate::located::get("video_decode::dxva_h265_branch", || {
      phoenix_sigs::locate::video_decode::dxva_h265_branch(ix)
   }) {
      Ok(patch) => patch,
      Err(err) => {
         log::warn!("video decode dxva: {err}, H265 DXVA decode stays on");
         return;
      },
   };
   // SAFETY: `patch.site` is the `jne` inside DXVA `supports_codec`, rewritten to
   // `jmp` / `nop jmp` to return `false` before Discord's media threads start.
   if let Err(err) = unsafe { image.write_code(patch.site, &patch.patched[..patch.len]) } {
      log::warn!("video decode dxva patch: {err}");
   } else {
      log::info!("video decode dxva: H265 DXVA decode disabled at {:#x}", patch.site);
   }
}

unsafe extern "C" fn detour(ctx: *const c_void, codec: u8) -> bool {
   if codec == CODEC_H265 {
      LOGGED_ONCE.get_or_init(|| {
         log::info!("video decode hw: suppressing H265 hardware decode capability");
      });
      return false;
   }
   let orig = ORIG
      .get()
      .expect("video_decode trampoline initialized before detour runs");
   // SAFETY: `orig` is the hook trampoline for Discord's `hw_decode_supported`.
   unsafe { orig(ctx, codec) }
}
