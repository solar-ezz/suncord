//! `hooks`: the raw view tree, outgoing gateway frames, host module calls and
//! view patches, the grant JS plugins reach through `phoenix.ui` and
//! `phoenix.bridge`.

use std::{
   collections::HashSet,
   sync::{
      Mutex,
      Weak,
      atomic::{
         AtomicU64,
         AtomicUsize,
         Ordering,
      },
   },
};

use serde_json::Value as Json;
use wasmtime::component::Resource;

use crate::{
   gateway::SendAction,
   platform::{
      MountBefore,
      MountNodeSpec,
      NodeInfo,
      NodeMatch,
      PatchTarget,
      PropPatchSpec,
      Rendered,
      ViewEventInfo,
      ViewPatchSpec,
   },
   wasm::{
      Guest,
      bindings::sunbird::plugin::{
         gateway,
         hooks,
         ui,
      },
      lock,
      session::Session,
   },
};

/// What a subscription stops when dropped.
#[derive(Clone, Copy)]
enum Stop {
   Node(u64),
   Event(u64),
   Props(u64),
   Mount(u64),
}

/// A watcher, prop patch or mounted subtree. Dropping it stops it.
pub struct Subscription(Stop);

impl Drop for Subscription {
   fn drop(&mut self) {
      match self.0 {
         Stop::Node(id) => {
            let mut watchers = lock(&NODE_WATCHERS);
            let before = watchers.len();
            watchers.retain(|watcher| watcher.id != id);
            if watchers.len() != before {
               NODE_COUNT.fetch_sub(1, Ordering::AcqRel);
            }
         },
         Stop::Event(id) => {
            let mut watchers = lock(&EVENT_WATCHERS);
            let before = watchers.len();
            watchers.retain(|watcher| watcher.id != id);
            if watchers.len() != before {
               EVENT_COUNT.fetch_sub(1, Ordering::AcqRel);
            }
         },
         Stop::Props(id) => {
            if let Some(platform) = crate::platform() {
               platform.remove_prop_patch(id);
            }
         },
         Stop::Mount(id) => {
            let mut mounts = lock(&MOUNTS);
            let before = mounts.len();
            mounts.retain(|mount| u64::from(mount.id) != id);
            if mounts.len() != before {
               MOUNT_COUNT.fetch_sub(1, Ordering::AcqRel);
            }
            drop(mounts);
            if let Some(platform) = crate::platform() {
               platform.unmount_raw(id);
            }
         },
      }
   }
}

impl hooks::HostSubscription for Guest {
   fn drop(&mut self, subscription: Resource<Subscription>) -> wasmtime::Result<()> {
      self.table.delete(subscription)?;
      Ok(())
   }
}

struct NodeWatcher {
   id:      u64,
   session: Weak<Session>,
   tag:     u32,
   matcher: NodeMatch,
}

static NODE_WATCHERS: Mutex<Vec<NodeWatcher>> = Mutex::new(Vec::new());
static NODE_COUNT: AtomicUsize = AtomicUsize::new(0);

struct EventWatcher {
   id:        u64,
   session:   Weak<Session>,
   tag:       u32,
   event:     String,
   intercept: bool,
}

static EVENT_WATCHERS: Mutex<Vec<EventWatcher>> = Mutex::new(Vec::new());
static EVENT_COUNT: AtomicUsize = AtomicUsize::new(0);

/// An outgoing gateway frame hook. Dropping it stops the hook.
pub struct SendHook(u64);

impl Drop for SendHook {
   fn drop(&mut self) {
      let mut hooks = lock(&SEND_HOOKS);
      let before = hooks.len();
      hooks.retain(|hook| hook.id != self.0);
      if hooks.len() != before {
         SEND_COUNT.fetch_sub(1, Ordering::AcqRel);
      }
   }
}

impl hooks::HostSendHook for Guest {
   fn drop(&mut self, hook: Resource<SendHook>) -> wasmtime::Result<()> {
      self.table.delete(hook)?;
      Ok(())
   }
}

struct SendWatcher {
   id:      u64,
   session: Weak<Session>,
   tag:     u32,
   op:      i32,
}

static SEND_HOOKS: Mutex<Vec<SendWatcher>> = Mutex::new(Vec::new());
static SEND_COUNT: AtomicUsize = AtomicUsize::new(0);

struct RawMount {
   id:      u32,
   session: Weak<Session>,
   press:   Vec<u32>,
}

static MOUNTS: Mutex<Vec<RawMount>> = Mutex::new(Vec::new());
static MOUNT_COUNT: AtomicUsize = AtomicUsize::new(0);

/// A view patch a plugin holds. Dropping it takes the rows down.
pub struct ViewPatchHandle(u64);

impl Drop for ViewPatchHandle {
   fn drop(&mut self) {
      if let Some(platform) = crate::platform() {
         platform.remove_view_patch(self.0);
      }
   }
}

impl hooks::HostViewPatchHandle for Guest {
   fn update(&mut self, handle: Resource<ViewPatchHandle>, patch: hooks::ViewPatch) {
      let Ok(handle) = self.table.get(&handle) else {
         return;
      };
      let patch = view_patch(patch);
      if let Some(platform) = crate::platform() {
         platform.update_view_patch(handle.0, &patch);
      }
   }

   fn drop(&mut self, handle: Resource<ViewPatchHandle>) -> wasmtime::Result<()> {
      self.table.delete(handle)?;
      Ok(())
   }
}

fn next() -> u64 {
   static NEXT: AtomicU64 = AtomicU64::new(1);
   NEXT.fetch_add(1, Ordering::Relaxed)
}

/// Wasm mounts start above the JS API's ids, which count up from 1.
fn mount_id() -> u64 {
   static NEXT: AtomicU64 = AtomicU64::new(0x4000_0000);
   NEXT.fetch_add(1, Ordering::Relaxed)
}

fn matcher(matched: hooks::NodeMatch) -> NodeMatch {
   match matched.kind {
      hooks::NodeMatchKind::Exact => NodeMatch::Exact(matched.value),
      hooks::NodeMatchKind::Prefix => NodeMatch::Prefix(matched.value),
   }
}

const fn target(target: hooks::PropPatchTarget) -> PatchTarget {
   match target {
      hooks::PropPatchTarget::Node => PatchTarget::Node,
      hooks::PropPatchTarget::Sheet => PatchTarget::Sheet,
      hooks::PropPatchTarget::EnclosingList => PatchTarget::List,
   }
}

const fn mount_before(before: hooks::MountBefore) -> MountBefore {
   match before {
      hooks::MountBefore::Start => MountBefore::Start,
      hooks::MountBefore::End => MountBefore::End,
      hooks::MountBefore::Before(id) => MountBefore::Before(id),
   }
}

/// The most nodes one mounted subtree may hold.
const MOUNT_NODES: usize = 256;

/// One node of the flat list `mount` takes, and the index of its root.
fn mount_node(
   nodes: &[hooks::MountNode],
   at: u32,
   seen: &mut HashSet<u32>,
) -> Option<MountNodeSpec> {
   if seen.len() >= MOUNT_NODES || !seen.insert(at) {
      return None;
   }
   let node = nodes.get(usize::try_from(at).ok()?)?;
   let children = node
      .children
      .iter()
      .map(|child| mount_node(nodes, *child, seen))
      .collect::<Option<Vec<_>>>()?;
   Some(MountNodeSpec {
      kind: node.kind.clone(),
      props: node.props.clone(),
      children,
      press: node.press,
   })
}

fn rendered(rendered: ui::Rendered) -> Rendered {
   let tint = rendered.tint;
   Rendered {
      priority: 0,
      pieces: crate::wasm::decorations::pieces_of(rendered),
      tint,
   }
}

fn view_patch(patch: hooks::ViewPatch) -> ViewPatchSpec {
   ViewPatchSpec {
      before: patch.before.map(rendered),
      after:  patch.after.map(rendered),
      hidden: patch.hidden,
   }
}

fn node_info(info: NodeInfo) -> hooks::NodeInfo {
   hooks::NodeInfo {
      id:               info.id,
      kind:             info.kind,
      accessibility_id: info.accessibility_id,
      parent:           info.parent,
      children:         info.children,
      sheet:            info.sheet,
      enclosing_list:   info.list,
      on:               info.on,
   }
}

fn wit_view_event(info: &ViewEventInfo) -> hooks::ViewEvent {
   hooks::ViewEvent {
      node:             info.node,
      event:            info.event.clone(),
      payload:          info.payload.clone(),
      accessibility_id: info.accessibility_id.clone(),
      message_id:       info.message_id.clone(),
      channel_id:       info.channel_id.clone(),
      current_user_id:  info.current_user_id.clone(),
      message:          info.message.clone(),
   }
}

impl hooks::Host for Guest {
   fn watch_nodes(
      &mut self,
      tag: u32,
      matched: hooks::NodeMatch,
   ) -> Result<Resource<Subscription>, ui::UiError> {
      let id = next();
      let subscription = self
         .table
         .push(Subscription(Stop::Node(id)))
         .map_err(|_| ui::UiError::Failed)?;
      lock(&NODE_WATCHERS).push(NodeWatcher {
         id,
         session: self.session.clone(),
         tag,
         matcher: matcher(matched),
      });
      NODE_COUNT.fetch_add(1, Ordering::AcqRel);
      Ok(subscription)
   }

   fn watch_events(
      &mut self,
      tag: u32,
      event: String,
      intercept: bool,
   ) -> Result<Resource<Subscription>, ui::UiError> {
      let id = next();
      let subscription = self
         .table
         .push(Subscription(Stop::Event(id)))
         .map_err(|_| ui::UiError::Failed)?;
      lock(&EVENT_WATCHERS).push(EventWatcher {
         id,
         session: self.session.clone(),
         tag,
         event,
         intercept,
      });
      EVENT_COUNT.fetch_add(1, Ordering::AcqRel);
      Ok(subscription)
   }

   fn find(&mut self, matched: hooks::NodeMatch) -> Vec<i32> {
      crate::platform().map_or_else(Vec::new, |platform| platform.find(&matcher(matched)))
   }

   fn find_down(&mut self, root: i32, matched: hooks::NodeMatch, max_depth: u32) -> Option<i32> {
      crate::platform().and_then(|platform| {
         platform.find_down(root, &matcher(matched), usize::try_from(max_depth).ok()?)
      })
   }

   fn node(&mut self, id: i32) -> Option<hooks::NodeInfo> {
      crate::platform()?.node(id).map(node_info)
   }

   fn root(&mut self) -> Option<i32> {
      crate::platform()?.root()
   }

   fn patch_props(
      &mut self,
      matched: hooks::NodeMatch,
      props: String,
      add_on: Vec<String>,
      patch_target: hooks::PropPatchTarget,
      once: bool,
      timeout_ms: Option<u32>,
   ) -> Result<Resource<Subscription>, ui::UiError> {
      let platform = crate::platform().ok_or(ui::UiError::NotOnThisPlatform)?;
      let id = platform
         .patch_props(&self.plugin.name, &PropPatchSpec {
            matcher: matcher(matched),
            target: target(patch_target),
            props,
            add_on,
            once,
            timeout_ms: timeout_ms.filter(|ms| *ms > 0),
         })
         .map_err(crate::wasm::imports::refusal)?;
      self
         .table
         .push(Subscription(Stop::Props(id)))
         .map_err(|_| ui::UiError::Failed)
   }

   fn update(&mut self, id: i32, props: String) -> Result<(), ui::UiError> {
      crate::platform()
         .ok_or(ui::UiError::NotOnThisPlatform)?
         .update_node(id, &props)
         .map_err(crate::wasm::imports::refusal)
   }

   fn dispatch(&mut self, id: i32, event: String, payload: String) -> bool {
      crate::platform().is_some_and(|platform| platform.dispatch_view(id, &event, &payload))
   }

   fn mount(
      &mut self,
      parent: Option<i32>,
      before: hooks::MountBefore,
      nodes: Vec<hooks::MountNode>,
      root: u32,
   ) -> Result<Resource<Subscription>, ui::UiError> {
      let platform = crate::platform().ok_or(ui::UiError::NotOnThisPlatform)?;
      let mut seen = HashSet::new();
      let node = mount_node(&nodes, root, &mut seen).ok_or(ui::UiError::Invalid)?;
      let id = mount_id();
      let id = u32::try_from(id).map_err(|_| ui::UiError::Failed)?;
      platform
         .mount_raw(u64::from(id), parent, mount_before(before), &node)
         .map_err(crate::wasm::imports::refusal)?;
      let subscription = self
         .table
         .push(Subscription(Stop::Mount(u64::from(id))))
         .map_err(|_| ui::UiError::Failed)?;
      let mut press = Vec::new();
      press_tags(&node, &mut press);
      lock(&MOUNTS).push(RawMount {
         id,
         session: self.session.clone(),
         press,
      });
      MOUNT_COUNT.fetch_add(1, Ordering::AcqRel);
      Ok(subscription)
   }

   fn patch_view(
      &mut self,
      name: String,
      patch: hooks::ViewPatch,
   ) -> Result<Resource<ViewPatchHandle>, ui::UiError> {
      let platform = crate::platform().ok_or(ui::UiError::NotOnThisPlatform)?;
      let id = platform
         .add_view_patch(&self.plugin.name, &name, &view_patch(patch))
         .map_err(crate::wasm::imports::refusal)?;
      self
         .table
         .push(ViewPatchHandle(id))
         .map_err(|_| ui::UiError::Failed)
   }

   fn invoke_host(&mut self, module: u16, method: u16, args: String, body: Option<String>) -> bool {
      crate::platform()
         .is_some_and(|platform| platform.invoke_host(module, method, &args, body.as_deref()))
   }

   fn hook_send(&mut self, tag: u32, op: i32) -> Result<Resource<SendHook>, gateway::GatewayError> {
      let Ok(unsigned) = u32::try_from(op) else {
         return Err(gateway::GatewayError::Refused);
      };
      if crate::gateway::BLOCKED_SEND_OPS.contains(&unsigned) {
         return Err(gateway::GatewayError::Refused);
      }
      let id = next();
      let hook = self
         .table
         .push(SendHook(id))
         .map_err(|_| gateway::GatewayError::Refused)?;
      lock(&SEND_HOOKS).push(SendWatcher {
         id,
         session: self.session.clone(),
         tag,
         op,
      });
      SEND_COUNT.fetch_add(1, Ordering::AcqRel);
      Ok(hook)
   }
}

/// Whether any plugin watches nodes.
#[must_use]
pub fn watching_nodes() -> bool {
   NODE_COUNT.load(Ordering::Acquire) > 0
}

/// Whether any plugin watches view events.
#[must_use]
pub fn watching_events() -> bool {
   EVENT_COUNT.load(Ordering::Acquire) > 0
}

/// Whether any plugin watches this view event, and whether one intercepts it.
#[must_use]
pub fn event_watch(event: &str) -> (bool, bool) {
   if EVENT_COUNT.load(Ordering::Acquire) == 0 {
      return (false, false);
   }
   let watchers = lock(&EVENT_WATCHERS);
   let watching = watchers.iter().any(|watcher| watcher.event == event);
   let intercept = watchers
      .iter()
      .any(|watcher| watcher.event == event && watcher.intercept);
   drop(watchers);
   (watching, intercept)
}

/// Whether any plugin watches nodes with this accessibility id.
#[must_use]
pub fn watches_node(accessibility_id: &str) -> bool {
   if NODE_COUNT.load(Ordering::Acquire) == 0 {
      return false;
   }
   lock(&NODE_WATCHERS)
      .iter()
      .any(|watcher| watcher.matcher.matches(accessibility_id))
}

/// Whether any plugin hooks this outgoing opcode.
#[must_use]
pub fn watches_send(op: u32) -> bool {
   if crate::gateway::BLOCKED_SEND_OPS.contains(&op) || SEND_COUNT.load(Ordering::Acquire) == 0 {
      return false;
   }
   let Ok(op) = i32::try_from(op) else {
      return false;
   };
   lock(&SEND_HOOKS).iter().any(|hook| hook.op == op)
}

fn press_tags(node: &MountNodeSpec, out: &mut Vec<u32>) {
   if let Some(tag) = node.press {
      out.push(tag);
   }
   for child in &node.children {
      press_tags(child, out);
   }
}

/// Sends a press on wasm mount id to its press tag, returning whether a mount
/// owned it.
#[must_use]
pub fn mount_pressed(id: u32, tag: u32) -> bool {
   if MOUNT_COUNT.load(Ordering::Acquire) == 0 {
      return false;
   }
   let session = lock(&MOUNTS)
      .iter()
      .find(|mount| mount.id == id && mount.press.contains(&tag))
      .and_then(|mount| mount.session.upgrade());
   let Some(session) = session else {
      return false;
   };
   let place = crate::wasm::imports::place_here();
   session.run(Box::new(move |accessor, exports| {
      Box::pin(async move {
         if let Some(handler) = exports.ui.as_ref() {
            handler
               .call_on_event(
                  accessor,
                  tag,
                  crate::wasm::bindings::exports::sunbird::plugin::ui_handler::Event::Press,
                  place,
               )
               .await?;
         }
         Ok(())
      })
   }));
   true
}

/// Runs every node watcher matching `info`.
pub fn node_created(info: &NodeInfo) {
   if NODE_COUNT.load(Ordering::Acquire) == 0 {
      return;
   }
   let Some(accessibility_id) = info.accessibility_id.as_deref() else {
      return;
   };
   let watchers = lock(&NODE_WATCHERS)
      .iter()
      .filter(|watcher| watcher.matcher.matches(accessibility_id))
      .filter_map(|watcher| Some((watcher.session.upgrade()?, watcher.tag)))
      .collect::<Vec<_>>();
   for (session, tag) in watchers {
      let node = node_info(info.clone());
      session.run(Box::new(move |accessor, exports| {
         Box::pin(async move {
            if let Some(handler) = exports.hooks.as_ref() {
               handler.call_on_node(accessor, tag, node).await?;
            }
            Ok(())
         })
      }));
   }
}

/// Runs every view event watcher for `info`, returning whether an
/// intercepting one kept it from Phoenix.
#[must_use]
pub fn view_event(info: &ViewEventInfo) -> bool {
   if EVENT_COUNT.load(Ordering::Acquire) == 0 {
      return false;
   }
   let watchers = lock(&EVENT_WATCHERS)
      .iter()
      .filter(|watcher| watcher.event == info.event)
      .filter_map(|watcher| Some((watcher.session.upgrade()?, watcher.tag, watcher.intercept)))
      .collect::<Vec<_>>();
   let mut taken = false;
   for (session, tag, intercept) in watchers {
      let event = wit_view_event(info);
      let consumed = session
         .blocking(async |accessor, exports| {
            let Some(handler) = exports.hooks.as_ref() else {
               return Ok(false);
            };
            handler.call_on_view_event(accessor, tag, event).await
         })
         .unwrap_or(false);
      taken |= intercept && consumed;
   }
   taken
}

/// Runs every outgoing frame hook on `frame`'s `d`, in registration order.
#[must_use]
pub fn send_action(op: u32, frame: &str) -> SendAction {
   if !watches_send(op) {
      return SendAction::Pass;
   }
   let Ok(signed) = i32::try_from(op) else {
      return SendAction::Pass;
   };
   let Ok(mut root) = serde_json::from_str::<Json>(frame) else {
      return SendAction::Pass;
   };
   let Some(mut payload) = root.get("d").cloned() else {
      return SendAction::Pass;
   };
   let hooks = lock(&SEND_HOOKS)
      .iter()
      .filter(|hook| hook.op == signed)
      .filter_map(|hook| Some((hook.session.upgrade()?, hook.tag)))
      .collect::<Vec<_>>();
   let mut replaced = false;
   for (session, tag) in hooks {
      let text = payload.to_string();
      let verdict = session.blocking(async |accessor, exports| {
         let Some(handler) = exports.hooks.as_ref() else {
            return Ok(hooks::SendVerdict::Keep);
         };
         handler.call_on_send(accessor, tag, signed, text).await
      });
      match verdict {
         Some(hooks::SendVerdict::Drop) => return SendAction::Drop,
         Some(hooks::SendVerdict::Replace(text)) => {
            let Ok(parsed) = serde_json::from_str::<Json>(&text) else {
               continue;
            };
            payload = parsed;
            replaced = true;
         },
         Some(hooks::SendVerdict::Keep) | None => {},
      }
   }
   if !replaced {
      return SendAction::Pass;
   }
   root["d"] = payload;
   SendAction::Replace(root.to_string())
}

#[cfg(test)]
mod tests {
   use super::*;

   fn node(kind: &str, children: Vec<u32>) -> hooks::MountNode {
      hooks::MountNode {
         kind: kind.to_owned(),
         props: "{}".to_owned(),
         children,
         press: None,
      }
   }

   #[test]
   fn a_mount_tree_cannot_loop_or_leave_the_list() {
      let nodes = vec![node("view", vec![1]), node("text", vec![0])];
      assert!(mount_node(&nodes, 0, &mut HashSet::new()).is_none());
      assert!(mount_node(&nodes, 2, &mut HashSet::new()).is_none());
      let nodes = vec![node("view", vec![1]), node("text", vec![])];
      let tree = mount_node(&nodes, 0, &mut HashSet::new()).unwrap();
      assert_eq!(tree.children.len(), 1);
      assert_eq!(tree.children[0].kind, "text");
   }
}
