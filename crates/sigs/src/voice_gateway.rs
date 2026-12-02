//! Locates Desktop Discord's Voice Gateway WebSocket send and receive paths.
//!
//! `voice gateway <-` uniquely identifies the incoming frame parser/dispatcher
//! (`fn(sret, self, ptr, len) -> sret`). `voice gateway ->` uniquely identifies
//! the outgoing send future, whose `WsSink::send` chain reaches
//! `WebSocketStream::start_send(sret, sink, msg)`.

use phoenix_hook::{
   image::Image,
   x86::{call_target, disasm, literal_loads},
};

use crate::Found;

const VOICE_RECV_ANCHOR: &[u8] = b"voice gateway <-";
const VOICE_SEND_ANCHOR: &[u8] = b"voice gateway ->";

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct DesktopVoiceGateway {
   pub send_fn: usize,
   pub recv_fn: usize,
}

impl DesktopVoiceGateway {
   pub fn locate(image: &Image<'_>) -> Found<Self> {
      if image.pointer_width != 8 {
         return Err("not a 64-bit image".to_owned());
      }
      let recv_fn = locate_recv(image)?;
      let send_fn = locate_send(image)?;
      Ok(Self { send_fn, recv_fn })
   }
}

fn locate_recv(image: &Image<'_>) -> Found<usize> {
   let anchor = crate::one(
      "voice gateway recv anchor",
      &image.find_bytes(VOICE_RECV_ANCHOR),
   )?;
   let mut fns = literal_loads(image, anchor)
      .into_iter()
      .map(|load| load.function)
      .collect::<Vec<_>>();
   fns.sort_unstable();
   fns.dedup();
   crate::one("voice gateway recv function", &fns)
}

fn locate_send(image: &Image<'_>) -> Found<usize> {
   let anchor = crate::one(
      "voice gateway send anchor",
      &image.find_bytes(VOICE_SEND_ANCHOR),
   )?;
   let loads = literal_loads(image, anchor);
   let mut fns = loads.iter().map(|load| load.function).collect::<Vec<_>>();
   fns.sort_unstable();
   fns.dedup();
   let send_future = crate::one("voice gateway send future", &fns)?;

   let anchor_site = crate::one(
      "voice gateway send anchor ref",
      &loads
         .into_iter()
         .filter(|load| load.function == send_future)
         .map(|load| load.line.addr)
         .collect::<Vec<_>>(),
   )?;

   // Inside the send future, `call sink_send` precedes `lea rdx, [voice gateway ->]`.
   // Walk backward through calls before `anchor_site` and follow:
   //   sink_send -> sink_send_inner -> start_send_wrapper -> WebSocketStream::start_send.
   let code = image
      .read(send_future, anchor_site - send_future)
      .ok_or("voice gateway send future is unreadable")?;
   let calls = calls_in(image, code, send_future);
   for &sink_send in calls.iter().rev() {
      if let Some(ws_start_send) = follow_sink_send(image, sink_send) {
         return Ok(ws_start_send);
      }
   }
   Err("voice gateway WebSocketStream::start_send not found".to_owned())
}

fn follow_sink_send(image: &Image<'_>, sink_send: usize) -> Option<usize> {
   let (s_start, s_end) = image.function_bounds(sink_send)?;
   let s_code = image.read(s_start, s_end - s_start)?;
   let s_calls = calls_in(image, s_code, s_start);
   let inner = *s_calls.first()?;

   let (i_start, i_end) = image.function_bounds(inner)?;
   let i_code = image.read(i_start, i_end - i_start)?;
   let i_calls = calls_in(image, i_code, i_start);
   if i_calls.len() < 2 {
      return None;
   }
   // The second call in `sink_send_inner` is the `start_send` wrapper (first is `poll_ready`).
   let wrapper = i_calls[1];
   let (wrap_start, wrap_end) = image.function_bounds(wrapper)?;
   if wrap_end - wrap_start > 128 {
      return None;
   }
   let wrap_code = image.read(wrap_start, wrap_end - wrap_start)?;
   let wrap_calls = calls_in(image, wrap_code, wrap_start);
   let &[ws_start_send] = wrap_calls.as_slice() else {
      return None;
   };
   let (ws_start, ws_end) = image.function_bounds(ws_start_send)?;
   if ws_end - ws_start < 128 {
      return None;
   }
   Some(ws_start)
}

fn calls_in(image: &Image<'_>, code: &[u8], base: usize) -> Vec<usize> {
   let mut out = Vec::new();
   for line in disasm(code, base, code.len()) {
      let off = line.addr - base;
      if let Some((_, target)) = call_target(image, &code[off..], line.addr) {
         out.push(target);
      }
   }
   out
}
