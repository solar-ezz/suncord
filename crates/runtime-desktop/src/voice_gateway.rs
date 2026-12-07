//! Desktop Voice Gateway WebSocket send and receive hooks for
//! `phoenix.voiceGateway.onSend` and `phoenix.voiceGateway.onReceive`.

use std::{
   ffi::c_void,
   panic::{self, AssertUnwindSafe},
   ptr, slice, str,
   sync::{OnceLock, atomic::AtomicPtr},
};

use phoenix_hook::image::Image;
use phoenix_runtime::{
   gateway::SendAction,
   voice_gateway::{observe_recv, observe_send},
};
use phoenix_sigs::voice_gateway::DesktopVoiceGateway;

const MAX_FRAME_LEN: usize = 16 * 1024 * 1024;
const MESSAGE_TEXT_TAG: u64 = 0;
const START_SEND_OK_TAG: u8 = 0xFF;

#[repr(C)]
struct BytesVtable {
   clone: unsafe extern "C" fn(*const AtomicPtr<c_void>, *const u8, usize) -> RawBytes,
   to_vec: unsafe extern "C" fn(*const AtomicPtr<c_void>, *const u8, usize) -> RawVec,
   to_mut: unsafe extern "C" fn(*const AtomicPtr<c_void>, *const u8, usize) -> RawBytesMut,
   is_unique: unsafe extern "C" fn(*const AtomicPtr<c_void>) -> bool,
   drop: unsafe extern "C" fn(*mut AtomicPtr<c_void>, *const u8, usize),
}

#[repr(C)]
struct RawVec {
   cap: usize,
   ptr: *mut u8,
   len: usize,
}

#[repr(C)]
struct RawBytesMut {
   ptr: *mut u8,
   len: usize,
   cap: usize,
   data: *mut c_void,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct RawBytes {
   vtable: *const BytesVtable,
   ptr: *const u8,
   len: usize,
   data: *mut c_void,
}

#[repr(C)]
struct RawVoiceMessage {
   tag: u64,
   bytes: RawBytes,
   _pad: [u64; 2],
}

type VoiceSendFn =
   unsafe extern "C" fn(*mut c_void, *mut c_void, *mut RawVoiceMessage) -> *mut c_void;
type VoiceRecvFn = unsafe extern "C" fn(*mut c_void, *mut c_void, *const u8, usize) -> *mut c_void;

static ORIGINAL_SEND: OnceLock<VoiceSendFn> = OnceLock::new();
static ORIGINAL_RECV: OnceLock<VoiceRecvFn> = OnceLock::new();

static PHOENIX_BYTES_VTABLE: BytesVtable = BytesVtable {
   clone: arc_bytes_clone,
   to_vec: arc_bytes_to_vec,
   to_mut: arc_bytes_to_mut,
   is_unique: arc_bytes_is_unique,
   drop: arc_bytes_drop,
};

const unsafe extern "C" fn arc_bytes_clone(
   _data: *const AtomicPtr<c_void>,
   ptr: *const u8,
   len: usize,
) -> RawBytes {
   RawBytes {
      vtable: &raw const PHOENIX_BYTES_VTABLE,
      ptr,
      len,
      data: ptr::null_mut(),
   }
}

const unsafe extern "C" fn arc_bytes_to_vec(
   _data: *const AtomicPtr<c_void>,
   _ptr: *const u8,
   _len: usize,
) -> RawVec {
   RawVec {
      cap: 0,
      ptr: ptr::null_mut(),
      len: 0,
   }
}

const unsafe extern "C" fn arc_bytes_to_mut(
   _data: *const AtomicPtr<c_void>,
   _ptr: *const u8,
   _len: usize,
) -> RawBytesMut {
   RawBytesMut {
      ptr: ptr::null_mut(),
      len: 0,
      cap: 0,
      data: ptr::null_mut(),
   }
}

const unsafe extern "C" fn arc_bytes_is_unique(_data: *const AtomicPtr<c_void>) -> bool {
   false
}

const unsafe extern "C" fn arc_bytes_drop(
   _data: *mut AtomicPtr<c_void>,
   _ptr: *const u8,
   _len: usize,
) {
}

fn into_raw_bytes(text: String) -> RawBytes {
   let leaked: &'static [u8] = Box::leak(text.into_bytes().into_boxed_slice());
   RawBytes {
      vtable: &raw const PHOENIX_BYTES_VTABLE,
      ptr: leaked.as_ptr(),
      len: leaked.len(),
      data: ptr::null_mut(),
   }
}

pub fn install(image: &Image<'static>) {
   if !crate::X86_CODE {
      return;
   }
   let found = match crate::located::get("voice_gateway", || DesktopVoiceGateway::locate(image)) {
      Ok(found) => found,
      Err(err) => {
         log::warn!("voice gateway: {err}, phoenix.voiceGateway inactive");
         return;
      },
   };

   // SAFETY: `found.send_fn` is `WebSocketStream::start_send` with a clean prologue.
   if let Some(orig) = unsafe {
      crate::hook::<VoiceSendFn>(
         image,
         found.send_fn,
         send_detour as *const () as usize,
         "voice gateway send",
      )
   } {
      let _ = ORIGINAL_SEND.set(orig);
      log::info!("voice gateway: hooked send at {:#x}", found.send_fn);
   }

   // Note: `recv_fn` hook omitted while isolating 60s Voice WebSocket resets.
   let _ = recv_detour as *const () as usize;
   let _ = &ORIGINAL_RECV;
}

unsafe extern "C" fn send_detour(
   sret: *mut c_void,
   this: *mut c_void,
   item: *mut RawVoiceMessage,
) -> *mut c_void {
   let original = ORIGINAL_SEND
      .get()
      .expect("send_detour only runs after ORIGINAL_SEND is set");

   let mut dropped = false;
   if !item.is_null()
      && panic::catch_unwind(AssertUnwindSafe(|| {
         // SAFETY: `item` is an owned `tungstenite::Message` passed to `start_send`.
         let msg = unsafe { &mut *item };
         if msg.tag != MESSAGE_TEXT_TAG
            || msg.bytes.ptr.is_null()
            || msg.bytes.vtable.is_null()
            || msg.bytes.len == 0
            || msg.bytes.len > MAX_FRAME_LEN
         {
            return;
         }
         // SAFETY: `msg.bytes` points to valid UTF-8 for `msg.bytes.len` bytes.
         let bytes = unsafe { slice::from_raw_parts(msg.bytes.ptr, msg.bytes.len) };
         let Ok(text) = str::from_utf8(bytes) else {
            return;
         };
         if !text.trim_start().starts_with('{') {
            return;
         }
         match observe_send(text) {
            SendAction::Pass => {},
            SendAction::Drop => {
               msg.bytes.ptr = ptr::null();
               msg.bytes.len = 0;
               msg.bytes.data = ptr::null_mut();
               msg.bytes.vtable = ptr::null();
               dropped = true;
            },
            SendAction::Replace(new_json) => {
               msg.bytes = into_raw_bytes(new_json);
            },
         }
      }))
      .is_err()
   {
      log::error!("voice gateway: send_detour panicked");
   }

   if dropped {
      if !sret.is_null() {
         // SAFETY: `sret` points to `Result<(), WsError>`, where `0xFF` is `Ok(())`.
         unsafe { sret.cast::<u8>().write(START_SEND_OK_TAG) };
      }
      return sret;
   }

   // SAFETY: forwards to original `WebSocketStream::start_send`.
   unsafe { original(sret, this, item) }
}

unsafe extern "C" fn recv_detour(
   sret: *mut c_void,
   this: *mut c_void,
   ptr: *const u8,
   len: usize,
) -> *mut c_void {
   let original = ORIGINAL_RECV
      .get()
      .expect("recv_detour only runs after ORIGINAL_RECV is set");

   let action = if !ptr.is_null() && len > 0 && len <= MAX_FRAME_LEN {
      panic::catch_unwind(AssertUnwindSafe(|| {
         // SAFETY: `ptr` and `len` form a borrowed `&str` for the incoming frame.
         let bytes = unsafe { slice::from_raw_parts(ptr, len) };
         let Ok(text) = str::from_utf8(bytes) else {
            return SendAction::Pass;
         };
         if !text.trim_start().starts_with('{') {
            return SendAction::Pass;
         }
         observe_recv(text)
      }))
      .unwrap_or_else(|_| {
         log::error!("voice gateway: recv_detour panicked");
         SendAction::Pass
      })
   } else {
      SendAction::Pass
   };

   match action {
      SendAction::Pass => unsafe { original(sret, this, ptr, len) },
      SendAction::Drop => unsafe { original(sret, this, b"{}".as_ptr(), 2) },
      SendAction::Replace(new_json) => {
         // SAFETY: `new_json` stays alive on this frame until `original` returns.
         unsafe { original(sret, this, new_json.as_ptr(), new_json.len()) }
      },
   }
}
