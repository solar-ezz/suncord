// hooks libdiscord_gateway's SocketSink::start_send vtable slot for
// phoenix.gateway.onSend, and its streams' poll_next to hand the gateway frames
// Discord never sent

use std::{
   collections::VecDeque,
   ffi::c_void,
   panic::{
      self,
      AssertUnwindSafe,
   },
   ptr,
   slice,
   str,
   sync::{
      Mutex,
      OnceLock,
      PoisonError,
      atomic::{
         AtomicBool,
         Ordering,
      },
   },
   task::Waker,
   time::{
      Duration,
      Instant,
   },
};

use phoenix_hook::image::Image;
use phoenix_runtime::gateway::{
   SendAction,
   observe_send,
};
use phoenix_sigs::{
   Found,
   locate::gateway::{
      self,
      GatewayRecv,
      WS_MESSAGE_TEXT_TAG,
   },
};
use serde::Serialize;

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

// out (Poll<Option<WsMessage>>, sret), self, &mut Context
type PollNextFn = unsafe extern "C" fn(*mut RawWsMessage, *mut c_void, *mut c_void) -> *mut c_void;

const POLL_NEXT_DETOURS: [PollNextFn; 2] = [poll_next_detour::<0>, poll_next_detour::<1>];
static POLL_NEXT: [OnceLock<PollNextFn>; 2] = [OnceLock::new(), OnceLock::new()];

// a frame queued while no socket is open must not land on the next one's
// handshake
const FRAME_TTL: Duration = Duration::from_secs(10);

static FRAMES: Mutex<VecDeque<(Instant, String)>> = Mutex::new(VecDeque::new());
static WAKER: Mutex<Option<Waker>> = Mutex::new(None);

/// RPC activities to fold into Phoenix's next presence update, as the array
/// Discord's presence carries.
static PRESENCE: Mutex<Option<serde_json::Value>> = Mutex::new(None);
static PRESENCE_SET: AtomicBool = AtomicBool::new(false);

#[derive(Serialize)]
struct Dispatch<'a, T> {
   op: u8,
   s:  Option<u64>,
   t:  &'a str,
   d:  &'a T,
}

pub fn install(image: &Image<'static>, ix: &LazyIndex<'_>) {
   let found = match crate::located::get("gateway::send", || gateway::send(ix)) {
      Ok(found) => found,
      Err(err) => {
         log::warn!("gateway send: {err}, phoenix.gateway.onSend inactive");
         return;
      },
   };
   // located first, since the start_send swap hides the SocketSink
   let recv = crate::located::get("gateway::recv", || gateway::recv(ix));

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

   install_recv(image, recv, host_alloc.is_some());
}

fn install_recv(image: &Image<'static>, located: Found<GatewayRecv>, can_alloc: bool) {
   if !can_alloc {
      log::warn!("gateway receive: no host allocator, frames can't be injected");
      return;
   }
   let streams = match located {
      Ok(found) => found.streams,
      Err(err) => {
         log::warn!("gateway receive: {err}, frames can't be injected");
         return;
      },
   };
   if streams.len() > POLL_NEXT_DETOURS.len() {
      log::warn!(
         "gateway receive: {} streams, expected at most 2",
         streams.len()
      );
      return;
   }

   let mut writes = Vec::new();
   for ((stream, detour), original) in streams.iter().zip(POLL_NEXT_DETOURS).zip(&POLL_NEXT) {
      let (poll_next, detour) = if crate::X86_CODE {
         (Some(stream.poll_next), Some(detour as *const () as usize))
      } else {
         (
            phoenix_hook::image::sret_caller(stream.poll_next),
            phoenix_hook::image::sret_callee(detour as *const () as usize),
         )
      };
      let (Some(poll_next), Some(detour)) = (poll_next, detour) else {
         log::warn!("gateway receive: no memory for arm64 sret thunks");
         return;
      };
      // SAFETY: poll_next is a verified dyn Stream poll_next entry (or its
      // arm64 sret_caller thunk).
      let _ = original.set(unsafe { std::mem::transmute::<usize, PollNextFn>(poll_next) });
      writes.extend(stream.slots.iter().map(|&slot| (slot, detour)));
   }
   // SAFETY: each slot is a verified vtable slot holding its stream's
   // poll_next.
   match unsafe { image.swap_words(&writes) } {
      Ok(_) => {
         log::info!(
            "gateway receive: hooked {} stream poll_next slots",
            writes.len()
         );
      },
      Err(err) => log::error!("gateway receive: failed to swap vtable slots: {err}"),
   }
}

/// Hands the gateway a dispatch frame for `event` as if Discord sent it. It
/// carries no sequence number, so heartbeats and resumes keep Discord's.
pub fn inject(event: &str, data: &impl Serialize) {
   if POLL_NEXT[0].get().is_none() {
      log::warn!("gateway receive: not hooked, {event} dropped");
      return;
   }
   let frame = Dispatch {
      op: 0,
      s:  None,
      t:  event,
      d:  data,
   };
   let Ok(frame) = serde_json::to_string(&frame) else {
      return;
   };

   FRAMES
      .lock()
      .unwrap_or_else(PoisonError::into_inner)
      .push_back((Instant::now(), frame));
   let waker = WAKER.lock().unwrap_or_else(PoisonError::into_inner).clone();
   if let Some(waker) = waker {
      waker.wake();
   }
}

/// Replaces the activity list in Phoenix's next outgoing presence update with
/// `activities`, or with Phoenix's own list again when it is `None`. Discord's
/// own client sets a third-party application's activity the same way.
pub fn set_presence_activities(activities: Option<serde_json::Value>) {
   let present = activities.is_some();
   *PRESENCE.lock().unwrap_or_else(PoisonError::into_inner) = activities;
   PRESENCE_SET.store(present, Ordering::Release);
   refresh_presence();
}

/// Asks Phoenix to publish the presence it already holds, so the hook folds
/// the RPC activity list into that op 3. Starting a second `start_send` here
/// would break its one-message state, so the client's own command does the
/// send.
pub fn refresh_presence() {
   // RPC clients refresh from their own threads, so hold this across the read
   // and the publish: otherwise an older snapshot can land after a newer one.
   static REFRESH: Mutex<()> = Mutex::new(());
   let _refreshing = REFRESH.lock().unwrap_or_else(PoisonError::into_inner);
   let local = match crate::client_commands::run(r#"{"type":"get_local_presence"}"#) {
      Ok(local) => local,
      Err(err) => {
         log::warn!("rpc: local presence unavailable: {err:?}");
         return;
      }
   };
   let Ok(reply) = serde_json::from_str::<serde_json::Value>(&local) else {
      log::warn!("rpc: the local presence reply is not JSON");
      return;
   };
   let Some(presence) = reply.get("ok") else {
      log::warn!("rpc: the local presence reply has no presence");
      return;
   };
   let request = serde_json::json!({
      "type": "publish_presence",
      "presence": presence,
   })
   .to_string();
   match crate::client_commands::run(&request) {
      Ok(_) => log::debug!("rpc: published the client presence"),
      Err(err) => log::warn!("rpc: presence publish did not run: {err:?}"),
   }
}

/// A cheap prefilter; the caller still parses the frame and checks the number.
fn has_opcode(text: &str, opcode: &str) -> bool {
   text.match_indices("\"op\"").any(|(at, _)| {
      text[at + 4..]
         .trim_start()
         .strip_prefix(':')
         .is_some_and(|rest| rest.trim_start().starts_with(opcode))
   })
}

/// `text` with the RPC activity list in its presence update, or `None` when it
/// is not a presence frame or no RPC activity is set.
fn presence_frame(text: &str) -> Option<String> {
   // Skip the parse for frames that are not opcode 3, compact or spaced.
   if !has_opcode(text, "3") {
      return None;
   }
   let mut frame: serde_json::Value = serde_json::from_str(text).ok()?;
   if frame.get("op").and_then(serde_json::Value::as_u64) != Some(3) {
      return None;
   }
   if !PRESENCE_SET.load(Ordering::Acquire) {
      return None;
   }
   let activities = PRESENCE
      .lock()
      .unwrap_or_else(PoisonError::into_inner)
      .clone()?;
   let rpc = activities.as_array()?;
   let data = frame.get_mut("d")?.as_object_mut()?;
   let base = data
      .get("activities")
      .and_then(serde_json::Value::as_array)
      .cloned()
      .unwrap_or_default();
   data.insert(
      "activities".to_owned(),
      serde_json::Value::Array(merge_activities(base, rpc)),
   );
   serde_json::to_string(&frame).ok()
}

/// The client's own activity for an application carries the asset ids its
/// profile card draws, so keep those ids while the raw RPC entry supplies the
/// current details and timestamps. An application the client has not applied
/// is added whole.
fn merge_activities(
   mut base: Vec<serde_json::Value>,
   rpc: &[serde_json::Value],
) -> Vec<serde_json::Value> {
   for activity in rpc {
      let application = activity
         .get("application_id")
         .and_then(serde_json::Value::as_str);
      let Some(index) = application.and_then(|application| {
         base.iter().position(|existing| {
            existing
               .get("application_id")
               .and_then(serde_json::Value::as_str)
               == Some(application)
         })
      }) else {
         base.push(activity.clone());
         continue;
      };
      let resolved = base[index].get("assets").cloned();
      let mut merged = activity.clone();
      if let (Some(assets), Some(serde_json::Value::Object(resolved))) = (
         merged
            .get_mut("assets")
            .and_then(serde_json::Value::as_object_mut),
         resolved,
      ) {
         for key in ["large_image", "small_image"] {
            let keyed = assets
               .get(key)
               .and_then(serde_json::Value::as_str)
               .is_some_and(|value| !value.bytes().all(|byte| byte.is_ascii_digit()));
            if keyed
               && let Some(id) = resolved.get(key)
            {
               assets.insert(key.to_owned(), id.clone());
            }
         }
      }
      base[index] = merged;
   }
   base
}

unsafe extern "C" fn poll_next_detour<const STREAM: usize>(
   out: *mut RawWsMessage,
   this: *mut c_void,
   cx: *mut c_void,
) -> *mut c_void {
   let original = POLL_NEXT[STREAM]
      .get()
      .expect("poll_next_detour only runs after POLL_NEXT is set");

   let injected = panic::catch_unwind(AssertUnwindSafe(|| {
      // SAFETY: cx is the poll's &mut Context, whose first word is its &Waker.
      let waker = unsafe { &**cx.cast::<*const Waker>() };
      let mut saved = WAKER.lock().unwrap_or_else(PoisonError::into_inner);
      if !saved.as_ref().is_some_and(|known| known.will_wake(waker)) {
         *saved = Some(waker.clone());
      }
      drop(saved);

      let frame = {
         let mut frames = FRAMES.lock().unwrap_or_else(PoisonError::into_inner);
         frames.retain(|(at, _)| at.elapsed() < FRAME_TTL);
         frames.pop_front()
      };
      let Some((_, frame)) = frame else {
         return false;
      };
      // SAFETY: out is the caller's Poll<Option<WsMessage>> slot, and
      // Ready(Some(Text)) shares WsMessage's layout.
      unsafe { write_host_text(out, frame.as_bytes()) }
   }))
   .unwrap_or_else(|_| {
      log::error!("gateway receive: poll_next_detour panicked");
      false
   });

   if injected {
      return out.cast();
   }
   // SAFETY: forwards to the stream's original poll_next.
   unsafe { original(out, this, cx) }
}

unsafe fn write_host_text(out: *mut RawWsMessage, text: &[u8]) -> bool {
   let Some(alloc) = INSTALLED.get().and_then(|installed| installed.host_alloc) else {
      return false;
   };
   // SAFETY: host __rust_alloc(len, 1), freed by the gateway when it drops
   // the String.
   let ptr = unsafe { alloc(text.len(), 1) };
   if ptr.is_null() {
      return false;
   }
   // SAFETY: freshly allocated buffer of text.len() bytes.
   unsafe { ptr::copy_nonoverlapping(text.as_ptr(), ptr, text.len()) };
   // SAFETY: out is writable for a WsMessage.
   unsafe {
      out.write(RawWsMessage {
         tag:     WS_MESSAGE_TEXT_TAG,
         payload: RawVec {
            cap: text.len(),
            ptr,
            len: text.len(),
         },
      });
   }
   true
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
         match observe_send(text) {
            SendAction::Pass => {
               if let Some(merged) = presence_frame(text) {
                  // SAFETY: msg.payload is an owned host String.
                  unsafe { replace_host_string(&mut msg.payload, merged.as_bytes(), installed) };
               }
            },
            SendAction::Drop => {
               // SAFETY: msg.payload is owned by start_send and will not be forwarded.
               unsafe { free_host_vec(&mut msg.payload, installed) };
               dropped = true;
            },
            SendAction::Replace(new_json) => {
               let outgoing = presence_frame(&new_json).unwrap_or(new_json);
               // SAFETY: msg.payload is an owned host String.
               unsafe { replace_host_string(&mut msg.payload, outgoing.as_bytes(), installed) };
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
mod tests {
   use serde_json::json;

   use super::merge_activities;

   #[test]
   fn keeps_the_resolved_assets_with_the_new_activity() {
      let base = vec![json!({
         "application_id": "1",
         "name": "App",
         "type": 0,
         "details": "Older",
         "assets": {
            "large_image": "1551726612939014206",
            "small_image": "1551726612939014207",
         },
      })];
      let rpc = vec![json!({
         "application_id": "1",
         "name": "App",
         "type": 0,
         "details": "Newer",
         "assets": { "large_image": "freebuff", "small_image": "badge" },
      })];
      let merged = merge_activities(base, &rpc);
      assert_eq!(merged.len(), 1);
      assert_eq!(merged[0]["details"], "Newer");
      assert_eq!(merged[0]["assets"]["large_image"], "1551726612939014206");
      assert_eq!(merged[0]["assets"]["small_image"], "1551726612939014207");
   }

   #[test]
   fn adds_an_application_the_client_has_not_applied() {
      let base = vec![json!({ "type": 4, "state": "Busy" })];
      let rpc = vec![json!({
         "application_id": "2",
         "name": "App",
         "type": 0,
      })];
      let merged = merge_activities(base, &rpc);
      assert_eq!(merged.len(), 2);
      assert_eq!(merged[1]["application_id"], "2");
   }

   #[test]
   fn a_spaced_presence_opcode_still_gets_the_rpc_activity() {
      // A plugin rewrite can leave a space after the opcode key.
      super::set_presence_activities(Some(json!([{
         "application_id": "2",
         "name": "App",
         "type": 0,
      }])));
      let merged = super::presence_frame(r#"{"op": 3,"d":{"activities":[]}}"#)
         .expect("the spaced presence frame");
      let merged: serde_json::Value = serde_json::from_str(&merged).unwrap();
      assert_eq!(merged["d"]["activities"][0]["application_id"], "2");
      super::set_presence_activities(None);
   }
}
