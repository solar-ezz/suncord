//! Disables H.265 hardware (`DXVA`) decoding on Windows so WebRTC falls back
//! to H.264 / AV1 / VP8 instead of rendering corrupted frames on affected GPUs
//! such as AMD Radeon RX 580.

use std::{
   ffi::c_void,
   sync::OnceLock,
};

use phoenix_hook::image::Image;

use crate::located::LazyIndex;

/// `VideoCodec::H265` discriminant in Discord's host decoder support check.
const CODEC_H265: u8 = 1;

type HwDecodeSupportedFn = unsafe extern "C" fn(*const c_void, u8) -> bool;

static ORIG: OnceLock<HwDecodeSupportedFn> = OnceLock::new();
static LOGGED_ONCE: OnceLock<()> = OnceLock::new();

/// Hooks Discord's Windows hardware-decoder support queries from `prepare`
/// so neither Media Foundation nor DXVA offers H.265.
pub fn install(image: &Image<'static>, ix: &LazyIndex<'_>) {
   if !crate::X86_CODE {
      return;
   }
   install_mf(image, ix);
   install_dxva(image, ix);
}

fn install_mf(image: &Image<'static>, ix: &LazyIndex<'_>) {
   let func = match crate::located::get("video_decode::hw_decode_supported", || {
      phoenix_sigs::locate::video_decode::hw_decode_supported(ix)
   }) {
      Ok(func) => func,
      Err(err) => {
         log::warn!("video decode hw: {err}, H265 Media Foundation decode stays on");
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
