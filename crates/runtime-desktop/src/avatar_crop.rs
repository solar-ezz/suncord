use std::{
   ffi::c_void,
   sync::{
      OnceLock,
      atomic::{AtomicU32, Ordering},
   },
};

use phoenix_hook::image::Image;

pub const PLUGIN: &str = "unlocked-avatar-zoom";

type StateNew = unsafe extern "C" fn(*mut c_void, f32, f32, f32) -> *mut c_void;

static ORIGINAL: OnceLock<StateNew> = OnceLock::new();
static LIMIT: AtomicU32 = AtomicU32::new(0);

pub fn install(image: &Image<'static>, ix: &crate::located::LazyIndex<'_>) {
   let site = match crate::located::get("slider::avatar_crop_range", || {
      phoenix_sigs::locate::hosted::slider::avatar_crop_range(ix)
   }) {
      Ok(site) => site,
      Err(err) => {
         log::warn!("avatar crop range: {err}");
         return;
      },
   };
   // SAFETY: prepare runs before the call, and the locator verifies the SliderState constructor.
   if let Some(original) = unsafe {
      crate::hook_call::<StateNew>(image, site, state_new as *const () as usize, "avatar crop range")
   } {
      let _ = ORIGINAL.set(original);
   }
}

pub fn available() -> bool {
   ORIGINAL.get().is_some()
}

pub fn set_limit(limit: u32) -> bool {
   if !(2..=16).contains(&limit) {
      return false;
   }
   LIMIT.store(limit, Ordering::Release);
   true
}

pub fn reset() {
   LIMIT.store(0, Ordering::Release);
}

unsafe extern "C" fn state_new(out: *mut c_void, min: f32, max: f32, value: f32) -> *mut c_void {
   let original = *ORIGINAL.wait();
   let limit = LIMIT.load(Ordering::Acquire);
   let max = u8::try_from(limit).ok().filter(|&value| value != 0).map_or(max, f32::from);
   // SAFETY: forwards the crop initializer's return slot and float inputs to its constructor.
   unsafe { original(out, min, max, value) }
}
