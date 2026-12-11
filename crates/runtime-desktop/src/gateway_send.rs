// hooks libdiscord_gateway's SocketSink::start_send vtable slot for
// phoenix.gateway.onSend

use std::{
   ffi::c_void,
   panic::{
      self,
      AssertUnwindSafe,
   },
   ptr,
   slice,
   str,
   sync::{Mutex, OnceLock, PoisonError},
};

use phoenix_hook::image::Image;
use phoenix_runtime::gateway::{
   SendAction,
   observe_send,
};
use phoenix_sigs::locate::gateway::{
   self,
   WS_MESSAGE_TEXT_TAG,
};

use crate::{
   discord::{
      HostAllocFn,
      HostDeallocFn,
      RawVec,
      host_allocator,
   },
   located::LazyIndex,
};

const MAX_FRAME_LEN: usize = 16 * 1024 * 1024;

#[repr(C)]
struct RawWsMessage {
   tag:     u64,
   payload: RawVec,
}

// sret in arg 0, self in arg 1, indirect WsMessage* in arg 2 on both Win64 and SysV
type StartSendFn = unsafe extern "C" fn(*mut c_void, *mut c_void, *mut RawWsMessage) -> *mut c_void;

struct Installed {
   start_send:   StartSendFn,
   ok_tag:       u64,
   host_alloc:   Option<HostAllocFn>,
   host_dealloc: Option<HostDeallocFn>,
}

static INSTALLED: OnceLock<Installed> = OnceLock::new();
static PRESENCE_PLATFORMS: Mutex<Vec<(String, &'static str)>> = Mutex::new(Vec::new());

pub fn set_presence_platform(plugin: &str, platform: Option<&str>) -> Result<(), &'static str> {
   let browser = match platform {
      Some("desktop") => Some("Discord Client"),
      Some("web") => Some("Discord Web"),
      Some("android") => Some("Discord Android"),
      Some("ios") => Some("Discord iOS"),
      Some("xbox" | "playstation") => Some("Discord Embedded"),
      Some("vr") => Some("Discord VR"),
      None => None,
      Some(_) => return Err("Unknown presence platform"),
   };
   let mut platforms = PRESENCE_PLATFORMS.lock().unwrap_or_else(PoisonError::into_inner);
   platforms.retain(|(owner, _)| owner != plugin);
   if let Some(browser) = browser {
      platforms.push((plugin.to_owned(), browser));
   }
   drop(platforms);
   Ok(())
}

fn rewrite_presence_platform(text: &str) -> Option<String> {
   #[derive(serde::Deserialize)]
   struct Opcode {
      op: u32,
   }
   let browser = PRESENCE_PLATFORMS.lock().unwrap_or_else(PoisonError::into_inner).last()?.1;
   if serde_json::from_str::<Opcode>(text).ok()?.op != 2 {
      return None;
   }
   let mut frame: serde_json::Value = serde_json::from_str(text).ok()?;
   let properties = frame.get_mut("d")?.get_mut("properties")?.as_object_mut()?;
   let field = if properties.contains_key("browser") {
      "browser"
   } else if properties.contains_key("$browser") {
      "$browser"
   } else {
      return None;
   };
   properties.insert(field.to_owned(), browser.into());
   serde_json::to_string(&frame).ok()
}

pub fn install(image: &Image<'static>, ix: &LazyIndex<'_>) {
   let found = match crate::located::get("gateway::send", || gateway::send(ix)) {
      Ok(found) => found,
      Err(err) => {
         log::warn!("gateway send: {err}, phoenix.gateway.onSend inactive");
         return;
      },
   };
   let (start_send_addr, detour_addr) = if crate::X86_CODE {
      (found.start_send_fn, start_send_detour as *const () as usize)
   } else {
      let (Some(orig), Some(detour)) = (
         phoenix_hook::image::sret_caller(found.start_send_fn),
         phoenix_hook::image::sret_callee(start_send_detour as *const () as usize),
      ) else {
         log::warn!("gateway send: no memory for arm64 sret thunks");
         return;
      };
      (orig, detour)
   };

   let (host_alloc, host_dealloc) = host_allocator();
   // SAFETY: start_send_addr is the verified SocketSink::start_send entry (or
   // its arm64 sret_caller thunk).
   let start_send = unsafe { std::mem::transmute::<usize, StartSendFn>(start_send_addr) };
   let _ = INSTALLED.set(Installed {
      start_send,
      ok_tag: found.ok_tag,
      host_alloc,
      host_dealloc,
   });

   let writes = found
      .start_send_slots
      .iter()
      .map(|&slot| (slot, detour_addr))
      .collect::<Vec<_>>();
   // SAFETY: each slot is a verified .rdata vtable slot holding start_send_fn.
   match unsafe { image.swap_words(&writes) } {
      Ok(_) => log::info!(
         "gateway send: hooked {} SocketSink::start_send slots",
         found.start_send_slots.len(),
      ),
      Err(err) => log::error!("gateway send: failed to swap vtable slots: {err}"),
   }
}

unsafe extern "C" fn start_send_detour(
   sret: *mut c_void,
   this: *mut c_void,
   item: *mut RawWsMessage,
) -> *mut c_void {
   let installed = INSTALLED
      .get()
      .expect("start_send_detour only runs after INSTALLED is set");

   let mut dropped = false;
   if !item.is_null()
      && panic::catch_unwind(AssertUnwindSafe(|| {
         // SAFETY: item is an owned WsMessage passed indirectly to start_send.
         let msg = unsafe { &mut *item };
         if msg.tag != WS_MESSAGE_TEXT_TAG
            || msg.payload.ptr.is_null()
            || msg.payload.len == 0
            || msg.payload.len > msg.payload.cap
            || msg.payload.len > MAX_FRAME_LEN
         {
            return;
         }
         // SAFETY: msg.payload is a valid host String for msg.payload.len bytes.
         let bytes = unsafe { slice::from_raw_parts(msg.payload.ptr, msg.payload.len) };
         let Ok(text) = str::from_utf8(bytes) else {
            return;
         };
         if !text.trim_start().starts_with('{') {
            return;
         }
         let action = rewrite_presence_platform(text)
            .map_or_else(|| observe_send(text), SendAction::Replace);
         match action {
            SendAction::Pass => {},
            SendAction::Drop => {
               // SAFETY: msg.payload is owned by start_send and will not be forwarded.
               unsafe { free_host_vec(&mut msg.payload, installed) };
               dropped = true;
            },
            SendAction::Replace(new_json) => {
               // SAFETY: msg.payload is an owned host String.
               unsafe { replace_host_string(&mut msg.payload, new_json.as_bytes(), installed) };
            },
         }
      }))
      .is_err()
   {
      log::error!("gateway send: start_send_detour panicked");
   }

   if dropped {
      if !sret.is_null() {
         // SAFETY: sret points to caller's Result<(), WsError>; writing ok_tag constructs Ok(()).
         unsafe { sret.cast::<u64>().write(installed.ok_tag) };
      }
      return sret;
   }

   // SAFETY: forwards to original SocketSink::start_send with the original or rewritten message.
   unsafe { (installed.start_send)(sret, this, item) }
}

unsafe fn free_host_vec(vec: &mut RawVec, installed: &Installed) {
   if vec.cap > 0
      && !vec.ptr.is_null()
      && let Some(dealloc) = installed.host_dealloc
   {
      // SAFETY: buffer came from host's global allocator with align 1.
      unsafe { dealloc(vec.ptr, vec.cap, 1) };
   }
   vec.cap = 0;
   vec.ptr = ptr::null_mut();
   vec.len = 0;
}

unsafe fn replace_host_string(vec: &mut RawVec, new_bytes: &[u8], installed: &Installed) {
   if new_bytes.len() <= vec.cap && !vec.ptr.is_null() {
      // SAFETY: existing host allocation has enough capacity.
      unsafe { ptr::copy_nonoverlapping(new_bytes.as_ptr(), vec.ptr, new_bytes.len()) };
      vec.len = new_bytes.len();
      return;
   }
   let (Some(alloc), Some(dealloc)) = (installed.host_alloc, installed.host_dealloc) else {
      log::warn!("gateway.onSend: cannot grow outgoing payload without host allocator");
      return;
   };
   let new_len = new_bytes.len();
   // SAFETY: host __rust_alloc(new_len, 1).
   let new_ptr = unsafe { alloc(new_len, 1) };
   if new_ptr.is_null() {
      return;
   }
   // SAFETY: freshly allocated buffer of new_len bytes.
   unsafe { ptr::copy_nonoverlapping(new_bytes.as_ptr(), new_ptr, new_len) };
   if vec.cap > 0 && !vec.ptr.is_null() {
      // SAFETY: frees old host buffer with matching align 1.
      unsafe { dealloc(vec.ptr, vec.cap, 1) };
   }
   vec.cap = new_len;
   vec.ptr = new_ptr;
   vec.len = new_len;
}

#[cfg(test)]
mod presence_tests {
   use super::{rewrite_presence_platform, set_presence_platform};

   #[test]
   fn presence_platform_changes_only_the_identify_browser() {
      let identify = r#"{"op":2,"d":{"properties":{"os":"Windows","browser":"Phoenix","device":"Phoenix"},"compress":true}}"#;
      let resume = r#"{"op":6,"d":{"properties":{"browser":"Phoenix"}}}"#;
      assert!(rewrite_presence_platform(identify).is_none());
      assert!(set_presence_platform("test", Some("android")).is_ok());
      let rewritten: serde_json::Value = serde_json::from_str(
         &rewrite_presence_platform(identify).expect("an Identify message is rewritten"),
      )
      .expect("an Identify message remains valid JSON");
      assert_eq!(rewritten["d"]["properties"]["browser"], "Discord Android");
      assert_eq!(rewritten["d"]["properties"]["os"], "Windows");
      assert_eq!(rewritten["d"]["properties"]["device"], "Phoenix");
      assert_eq!(rewritten["d"]["compress"], true);
      assert!(rewrite_presence_platform(resume).is_none());
      assert!(set_presence_platform("test", None).is_ok());
      assert!(rewrite_presence_platform(identify).is_none());
   }
}
