//! Voice Gateway WebSocket frame hooks (`phoenix.voiceGateway.onSend` and
//! `phoenix.voiceGateway.onReceive`).

use std::sync::{
   LazyLock, Mutex, PoisonError,
   atomic::{AtomicU64, AtomicUsize, Ordering},
};

use crate::{
   STATE,
   gateway::{SendAction, run_js},
};

/// Voice Gateway OP 0 (Identify) and OP 7 (Resume) carry session tokens; never
/// expose them to plugins.
pub const BLOCKED_SEND_OPS: [u32; 2] = [0, 7];

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Direction {
   Send,
   Receive,
}

struct VoiceHook {
   id: u64,
   plugin: String,
   direction: Direction,
   op: u32,
}

static HOOKS: LazyLock<Mutex<Vec<VoiceHook>>> = LazyLock::new(Mutex::default);
static SEND_HOOK_COUNT: AtomicUsize = AtomicUsize::new(0);
static RECV_HOOK_COUNT: AtomicUsize = AtomicUsize::new(0);
static NEXT_HOOK_ID: AtomicU64 = AtomicU64::new(1);

#[must_use]
pub fn register_hook(plugin: &str, direction: Direction, op: u32) -> u64 {
   let id = NEXT_HOOK_ID.fetch_add(1, Ordering::Relaxed);
   let mut list = HOOKS.lock().unwrap_or_else(PoisonError::into_inner);
   list.push(VoiceHook {
      id,
      plugin: plugin.to_owned(),
      direction,
      op,
   });
   recount(&list);
   drop(list);
   id
}

pub fn unregister_hook(id: u64) {
   let mut list = HOOKS.lock().unwrap_or_else(PoisonError::into_inner);
   list.retain(|hook| hook.id != id);
   recount(&list);
   drop(list);
}

pub fn forget_hooks(plugin: &str) {
   let mut list = HOOKS.lock().unwrap_or_else(PoisonError::into_inner);
   list.retain(|hook| hook.plugin != plugin);
   recount(&list);
   drop(list);
}

fn recount(list: &[VoiceHook]) {
   let send = list
      .iter()
      .filter(|hook| hook.direction == Direction::Send)
      .count();
   let recv = list.len() - send;
   SEND_HOOK_COUNT.store(send, Ordering::Release);
   RECV_HOOK_COUNT.store(recv, Ordering::Release);
}

#[must_use]
pub(crate) fn matching_hooks(direction: Direction, op: u32) -> Vec<u64> {
   let count = match direction {
      Direction::Send => {
         if BLOCKED_SEND_OPS.contains(&op) {
            return Vec::new();
         }
         SEND_HOOK_COUNT.load(Ordering::Acquire)
      },
      Direction::Receive => RECV_HOOK_COUNT.load(Ordering::Acquire),
   };
   if count == 0 {
      return Vec::new();
   }
   let list = HOOKS.lock().unwrap_or_else(PoisonError::into_inner);
   list
      .iter()
      .filter(|hook| hook.direction == direction && hook.op == op)
      .map(|hook| hook.id)
      .collect()
}

#[derive(serde::Deserialize)]
struct FrameOp {
   op: u32,
}

#[must_use]
pub fn observe_send(frame_json: &str) -> SendAction {
   observe(Direction::Send, frame_json)
}

#[must_use]
pub fn observe_recv(frame_json: &str) -> SendAction {
   observe(Direction::Receive, frame_json)
}

fn observe(direction: Direction, frame_json: &str) -> SendAction {
   let count = match direction {
      Direction::Send => SEND_HOOK_COUNT.load(Ordering::Acquire),
      Direction::Receive => RECV_HOOK_COUNT.load(Ordering::Acquire),
   };
   if count == 0 {
      return SendAction::Pass;
   }
   let Ok(FrameOp { op }) = serde_json::from_str::<FrameOp>(frame_json) else {
      return SendAction::Pass;
   };
   let matched = matching_hooks(direction, op);
   if matched.is_empty() {
      return SendAction::Pass;
   }
   let Some(state) = STATE.get() else {
      return SendAction::Pass;
   };
   run_js(state, |engine| {
      Ok(engine.intercept_voice_gateway(&matched, direction, op, frame_json))
   })
   .unwrap_or(SendAction::Pass)
}
