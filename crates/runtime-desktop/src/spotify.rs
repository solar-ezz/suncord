use std::{
   collections::BTreeMap,
   sync::{
      Mutex,
      OnceLock,
      PoisonError,
   },
};

use phoenix_runtime::discord::{
   InFlight,
   watch_url,
};
use phoenix_sigs::locate::{
   CodePatch,
   apply_all,
   spotify,
};
use serde_json::value::RawValue;

/// Spotify's web API, whose profile response carries the account's `product`.
const SPOTIFY_API: &str = "https://api.spotify.com/";
/// What a profile's `product` reads as once rewritten.
const PREMIUM: &str = "premium";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tweak {
   NoAutoPause,
   IdleActivity,
   /// Spotify's profile says the account is premium, which is what makes
   /// Discord offer Listen Along to a free one.
   FreeListenAlong,
}

impl Tweak {
   const fn index(self) -> usize {
      match self {
         Self::NoAutoPause => 0,
         Self::IdleActivity => 1,
         Self::FreeListenAlong => 2,
      }
   }
}

static PATCHES: [OnceLock<CodePatch>; 2] = [OnceLock::new(), OnceLock::new()];
static HOLDERS_PER_TWEAK: Mutex<[usize; 3]> = Mutex::new([0; 3]);

/// The code patch behind `tweak`, absent for the profile rewrite, which needs
/// no site in Discord's own code.
fn patch(tweak: Tweak) -> Option<&'static CodePatch> {
   PATCHES.get(tweak.index())?.get()
}

pub fn install(ix: &crate::located::LazyIndex<'_>) {
   let found = [
      (
         Tweak::NoAutoPause,
         crate::located::get("spotify::auto_pause", || spotify::auto_pause(ix)),
      ),
      (
         Tweak::IdleActivity,
         crate::located::get("spotify::idle_activity", || spotify::idle_activity(ix)),
      ),
   ];
   for (tweak, patch) in found {
      match patch {
         Ok(patch) => {
            let _ = PATCHES[tweak.index()].set(patch);
         },
         Err(err) => log::warn!("spotify {tweak:?}: {err}, left as Discord ships it"),
      }
   }
}

/// Whether the profile rewrite can apply on this build: the transport has to
/// run response rewrites, and the other tweaks need their located site.
pub fn ready(tweak: Tweak) -> bool {
   match tweak {
      Tweak::FreeListenAlong => crate::discord::rewrites_responses(),
      Tweak::NoAutoPause | Tweak::IdleActivity => patch(tweak).is_some(),
   }
}

/// Takes a hold on `tweak`, patching it in on the first one. False when this
/// build's site was not found or not writable.
pub fn acquire(tweak: Tweak) -> bool {
   if !ready(tweak) {
      return false;
   }
   let mut holders = HOLDERS_PER_TWEAK
      .lock()
      .unwrap_or_else(PoisonError::into_inner);
   if holders[tweak.index()] == 0
      && let Some(patch) = patch(tweak)
      && !write(tweak, patch, true)
   {
      return false;
   }
   holders[tweak.index()] += 1;
   true
}

/// Drops a hold [`acquire`] took, restoring Discord's code after the last.
pub fn release(tweak: Tweak) {
   let mut holders = HOLDERS_PER_TWEAK
      .lock()
      .unwrap_or_else(PoisonError::into_inner);
   let last = {
      let held = &mut holders[tweak.index()];
      *held = held.saturating_sub(1);
      *held == 0
   };
   if last && let Some(patch) = patch(tweak) {
      write(tweak, patch, false);
   }
   // Held through the write, so an acquire cannot patch in between.
   drop(holders);
}

fn write(tweak: Tweak, patch: &CodePatch, on: bool) -> bool {
   let Some(state) = phoenix_runtime::state() else {
      return false;
   };
   // SAFETY: the locator patches one x86 opcode byte or one aligned arm64
   // instruction, so a thread at the site runs the old or the new
   // instruction whole.
   unsafe { apply_all(&state.image, std::slice::from_ref(patch), on) }
      .inspect_err(|err| log::error!("spotify {tweak:?}: {err}"))
      .is_ok()
}

/// The Spotify profile response `method url` carries, with its `product`
/// rewritten so the client reads the account as premium while the tweak is
/// held. Discord fetches the profile at startup and when Spotify reconnects,
/// so a hold applies from the next fetch.
#[must_use]
pub fn watch(method: &str, url: &str) -> Option<InFlight> {
   if !is_profile(method, url) || !held() {
      return None;
   }
   Some(watch_url(method, url, premium))
}

/// Whether `method url` asks Spotify's web API for the profile, `/v1/me`. The
/// player is polled every few seconds and never carries `product`, so only this
/// one response is worth holding back to rewrite.
fn is_profile(method: &str, url: &str) -> bool {
   if !method.eq_ignore_ascii_case("GET") {
      return false;
   }
   let Some(path) = url.strip_prefix(SPOTIFY_API) else {
      return false;
   };
   path.split(['?', '#']).next() == Some("v1/me")
}

/// Whether any plugin holds the profile rewrite.
fn held() -> bool {
   HOLDERS_PER_TWEAK
      .lock()
      .unwrap_or_else(PoisonError::into_inner)[Tweak::FreeListenAlong.index()]
      > 0
}

/// `body` with `product` set to `premium`, unless the tweak was let go while
/// the response was in flight.
fn premium(body: Vec<u8>) -> Vec<u8> {
   if !held() {
      return body;
   }
   rewrite(body)
}

/// `body` with `product` set to `premium`, left byte for byte alone when it is
/// not a JSON object carrying one, so nothing else Discord reads changes.
fn rewrite(body: Vec<u8>) -> Vec<u8> {
   let Ok(mut profile) = serde_json::from_slice::<BTreeMap<String, Box<RawValue>>>(&body) else {
      return body;
   };
   let Some(product) = profile.get("product") else {
      return body;
   };
   let Ok(product) = serde_json::from_str::<String>(product.get()) else {
      return body;
   };
   if product == PREMIUM {
      return body;
   }
   let Ok(premium) = serde_json::value::to_raw_value(PREMIUM) else {
      return body;
   };
   profile.insert("product".to_owned(), premium);
   log::info!("spotify: profile reads as premium for Listen Along");
   serde_json::to_vec(&profile).unwrap_or(body)
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn a_free_profile_reads_as_premium() {
      #[derive(serde::Deserialize)]
      struct Profile {
         country: String,
         product: String,
         id:      String,
      }

      let rewritten = rewrite(br#"{"country":"GB","product":"free","id":"x"}"#.to_vec());
      let profile: Profile = serde_json::from_slice(&rewritten).unwrap();
      assert_eq!(profile.product, PREMIUM);
      assert_eq!(profile.country, "GB");
      assert_eq!(profile.id, "x");
   }

   #[test]
   fn anything_else_is_left_alone() {
      for body in [
         br#"{"product":"premium"}"#.to_vec(),
         br#"{"product":null}"#.to_vec(),
         b"<html>nope</html>".to_vec(),
      ] {
         assert_eq!(rewrite(body.clone()), body);
      }
   }

   #[test]
   fn a_released_tweak_leaves_the_profile_alone() {
      let body = br#"{"product":"free"}"#.to_vec();
      assert_eq!(premium(body.clone()), body);
   }

   #[test]
   fn only_the_spotify_profile_gets_watched() {
      assert!(is_profile("GET", "https://api.spotify.com/v1/me"));
      assert!(is_profile("get", "https://api.spotify.com/v1/me?market=GB"));
      assert!(!is_profile("GET", "https://api.spotify.com/v1/me/player"));
      assert!(!is_profile("GET", "https://discord.com/api/v9/users/@me"));
      assert!(!is_profile("GET", "https://api.spotify.com.example/v1/me"));
      assert!(!is_profile("POST", "https://api.spotify.com/v1/me"));
   }
}
