//! The live message each chat row renders, as JSON from Discord's own
//! serializer ([`crate::message::json`]), for the decorations and plugins that
//! need a message before Phoenix writes it to its store a few seconds later.
//! Both `MessageRow::render` detours (x86 and arm64) report here.

use std::sync::{
   Arc,
   LazyLock,
   PoisonError,
   RwLock,
   atomic::{
      AtomicU64,
      Ordering,
   },
};

use crate::cache::BoundedCache;

/// Messages kept, about a few screens of chat.
const MAX_MESSAGES: usize = 512;

/// The `Message` allocation a row's JSON was serialized from, its monotonic
/// revision, and the JSON, `None` where Discord's serializer gave nothing
/// usable.
type Seen = (usize, u64, Option<Arc<str>>);

/// Message id to what its row last rendered.
static LIVE: LazyLock<RwLock<BoundedCache<Seen>>> =
   LazyLock::new(|| RwLock::new(BoundedCache::new(MAX_MESSAGES)));

/// Monotonic revision generator bumped whenever any row renders from a new
/// `Message` allocation.
static NEXT_REV: AtomicU64 = AtomicU64::new(1);

/// Notes the message a row is about to render. It is serialized once per
/// allocation: an edit replaces the shared `Message`, so a new address means
/// new content.
///
/// # Safety
///
/// `message` points to the live `Message` the row renders, for the call.
pub unsafe fn rendering(message: *const u8, id: u64) {
   if !crate::accessories::active()
      && !crate::accessories::hover_buttons_active()
      && !crate::members::HEADERS.active()
   {
      return;
   }
   let at = message.addr();
   if LIVE
      .read()
      .is_ok_and(|live| live.get(id).is_some_and(|(seen, _, _)| *seen == at))
   {
      return;
   }
   // SAFETY: the caller's guarantee.
   let json: Option<Arc<str>> = unsafe { crate::message::json(message, id) }.map(Into::into);
   let rev = NEXT_REV.fetch_add(1, Ordering::AcqRel);
   LIVE.write()
      .unwrap_or_else(PoisonError::into_inner)
      .insert(id, (at, rev, json.clone()));
   crate::headers::rendered(id, json.as_deref());
   crate::accessories::on_message_updated(id);
}

/// The JSON of message `id` as its row last rendered it.
pub fn json(id: u64) -> Option<Arc<str>> {
   LIVE.read().ok()?.get(id)?.2.clone()
}

/// Monotonic revision of message `id`'s cached row JSON, or `0` if unseen.
pub fn revision(id: u64) -> u64 {
   LIVE
      .read()
      .ok()
      .and_then(|live| live.get(id).map(|(_, rev, _)| *rev))
      .unwrap_or(0)
}

#[cfg(test)]
pub fn set_test_entry(id: u64, alloc_tag: usize, json: Option<&str>) -> u64 {
   if let Some(rev) = LIVE
      .read()
      .ok()
      .and_then(|live| live.get(id).filter(|(seen, _, _)| *seen == alloc_tag).map(|(_, rev, _)| *rev))
   {
      return rev;
   }
   let rev = NEXT_REV.fetch_add(1, Ordering::AcqRel);
   LIVE.write()
      .unwrap_or_else(PoisonError::into_inner)
      .insert(id, (alloc_tag, rev, json.map(Into::into)));
   rev
}
