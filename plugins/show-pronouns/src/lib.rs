use std::{
   cell::RefCell,
   collections::HashMap,
};

use sunbird::plugin::{
   discord::{
      observe,
      Interceptor,
      Method,
      Request,
      Route,
   },
   entities::Body,
   gateway::{
      Filter,
      Payload,
      Subscription,
      subscribe,
   },
   host::{
      current_user,
      now,
   },
   json::{
      Kind as JsonKind,
      Value,
   },
   log::{
      Level,
      write,
   },
   storage,
   ui::{
      decorate,
      Decorator,
      Piece,
      Rendered,
   },
};
use sunbird_sdk::{
   Api,
   Decoration,
   Event,
};

const CACHE_PREFIX: &str = "show-pronouns-cache:";
const CACHE_LIMIT: usize = 5_000;
const POSITIVE_TTL_MS: u64 = 7 * 24 * 60 * 60 * 1_000;
const EMPTY_TTL_MS: u64 = 12 * 60 * 60 * 1_000;
const DEFAULT_429_BACKOFF_MS: u64 = 30_000;
const MIN_429_BACKOFF_MS: u64 = 1_000;
const MAX_429_BACKOFF_MS: u64 = 60_000;
const PRONOUN_COLOR: u32 = 0xFF949BA4;

#[derive(Clone, Copy, PartialEq, Eq, sunbird_sdk::Choice)]
enum PronounFormat {
   #[choice(value = "written", label = "As written")]
   Written,
   #[choice(value = "lowercase", label = "lowercase")]
   Lowercase,
}

#[derive(sunbird_sdk::Settings)]
struct Options {
   #[setting(
      key = "format",
      title = "Pronoun format",
      description = "Preserve the capitalization entered by the user or display pronouns in lowercase.",
      default = PronounFormat::Written
   )]
   format: PronounFormat,
   #[setting(
      key = "showSelf",
      title = "Show my own pronouns",
      description = "Also display your pronouns next to your own name when Discord has loaded your profile.",
      default = true
   )]
   show_self: bool,
   #[setting(
      key = "fetchProfiles",
      title = "Observe profiles Discord loads",
      description = "Cache pronouns from profile responses Discord requests itself. This plugin never sends profile requests. Pronouns appear after Discord has loaded that user's profile.",
      default = false
   )]
   fetch_profiles: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, sunbird_sdk::Tag)]
enum Hook {
   Ready,
   Profile,
   AuthorName,
}

#[derive(Clone)]
struct Entry {
   text: String,
   fetched_at: u64,
   expires_at: u64,
}

#[derive(Clone, sunbird_sdk::FromJson, sunbird_sdk::ToJson)]
struct StoredEntry {
   user_id: String,
   text: String,
   fetched_at: u64,
   expires_at: u64,
}

#[derive(Default)]
struct State {
   account_id: Option<u64>,
   cache: HashMap<u64, Entry>,

   /// A 429 observed on Discord's own profile request suppresses cache writes
   /// briefly. There is no plugin request queue or automatic retry worker.
   observation_backoff_until: u64,

   decorator: Option<Decorator>,
   subscriptions: Vec<Subscription>,
   observers: Vec<Interceptor>,
}

thread_local! {
   static STATE: RefCell<State> = RefCell::new(State::default());
}

fn log(level: Level, message: &str) {
   write(level, &format!("show-pronouns: {message}"));
}

fn invalidate(user_id: Option<u64>) {
   STATE.with_borrow(|state| {
      if let Some(decorator) = state.decorator.as_ref() {
         decorator.invalidate(user_id);
      }
   });
}

fn cache_key(account_id: u64) -> String {
   format!("{CACHE_PREFIX}{account_id}")
}

fn rate_limit_key(account_id: u64) -> String {
   format!("{CACHE_PREFIX}{account_id}:rate-limit-until")
}

fn normalize(text: &str) -> String {
   text.chars()
      .map(|ch| if ch.is_control() { ' ' } else { ch })
      .collect::<String>()
      .split_whitespace()
      .collect::<Vec<_>>()
      .join(" ")
      .chars()
      .take(80)
      .collect()
}

fn trim_cache(state: &mut State) {
   while state.cache.len() > CACHE_LIMIT {
      let oldest_id = state
         .cache
         .iter()
         .min_by_key(|(_, entry)| entry.fetched_at)
         .map(|(user_id, _)| *user_id);

      let Some(oldest_id) = oldest_id else {
         break;
      };

      state.cache.remove(&oldest_id);
   }
}

/// Save the cache under the active Discord account's own storage key.
/// No profile data is stored in a global, account-independent cache.
fn save_cache() {
   let Some((key, json)) = STATE.with_borrow(|state| {
      let account_id = state.account_id?;
      let time = now();

      let rows = state
         .cache
         .iter()
         .filter(|(_, entry)| entry.expires_at > time)
         .map(|(user_id, entry)| StoredEntry {
            user_id: user_id.to_string(),
            text: entry.text.clone(),
            fetched_at: entry.fetched_at,
            expires_at: entry.expires_at,
         })
         .collect::<Vec<_>>();

      Some((cache_key(account_id), rows.to_json()))
   }) else {
      return;
   };

   if let Err(error) = storage::set(&key, &json) {
      log(
         Level::Warn,
         &format!("could not save the pronoun cache: {}", error.name()),
      );
   }
}

fn load_cache(account_id: u64) {
   let Some(json) = storage::get(&cache_key(account_id)) else {
      return;
   };

   let Some(rows) = Vec::<StoredEntry>::parse(&json) else {
      log(
         Level::Warn,
         "saved pronoun cache could not be parsed; starting with an empty cache",
      );
      return;
   };

   let time = now();

   STATE.with_borrow_mut(|state| {
      // A READY/account switch may have occurred while the cache was being parsed. Never load one account's rows into another account's memory.
      if state.account_id != Some(account_id) {
         return;
      }

      for row in rows {
         let Ok(user_id) = row.user_id.parse::<u64>() else {
            continue;
         };

         if row.fetched_at == 0
            || row.expires_at <= time
            || row.expires_at <= row.fetched_at
         {
            continue;
         }

         state.cache.insert(user_id, Entry {
            text: normalize(&row.text),
            fetched_at: row.fetched_at,
            expires_at: row.expires_at,
         });
      }

      trim_cache(state);
   });
}

fn load_rate_limit(account_id: u64) {
   let Some(value) = storage::get(&rate_limit_key(account_id)) else {
      return;
   };

   let Ok(until) = value.parse::<u64>() else {
      log(
         Level::Warn,
         "saved profile observation backoff could not be parsed",
      );
      return;
   };

   STATE.with_borrow_mut(|state| {
      if state.account_id == Some(account_id) && until > now() {
         state.observation_backoff_until = until;
      }
   });
}

/// Switch the in-memory cache to the newly authenticated account.
/// READY for the same account leaves its cache alone; a different account
/// always starts with its own persisted cache and its own rate-limit deadline.
fn set_account(account_id: Option<u64>) {
   let unchanged = STATE.with_borrow(|state| state.account_id == account_id);

   if unchanged {
      return;
   }

   // Preserve the previous account's cache before clearing it.
   save_cache();

   STATE.with_borrow_mut(|state| {
      state.account_id = account_id;
      state.cache.clear();
      state.observation_backoff_until = 0;
   });

   if let Some(account_id) = account_id {
      load_cache(account_id);
      load_rate_limit(account_id);
   }

   invalidate(None);
}

fn cached(user_id: u64) -> Option<Entry> {
   let time = now();

   STATE.with_borrow_mut(|state| {
      let expired = state
         .cache
         .get(&user_id)
         .is_some_and(|entry| entry.expires_at <= time);

      if expired {
         state.cache.remove(&user_id);
         return None;
      }

      state.cache.get(&user_id).cloned()
   })
}

/// Returns None for an invalid profile structure or a pronouns field with an
/// unexpected JSON type. Missing/null pronouns are valid empty values; a
/// number, boolean, array or object is not silently cached as "no pronouns".
fn pronouns_from_json(profile: &Value) -> Option<String> {
   let user_profile = profile.get("user_profile")?;

   match user_profile.kind() {
      JsonKind::Null => Some(String::new()),

      JsonKind::Object => match user_profile.get("pronouns") {
         None => Some(String::new()),

         Some(value) => match value.kind() {
            JsonKind::Null => Some(String::new()),
            JsonKind::Text => value.text().map(|text| text.to_owned()),
            _ => None,
         },
      },

      _ => None,
   }
}

/// Resolve the profile owner from the observed request. For `/users/@me`,
/// the host resolves `request.user` to the account ID used when that request
/// was created. Require it to still match the active account so a late self-
/// profile response cannot be placed in a different account's cache.
fn profile_id_from_request(request: &Request, active_account_id: u64) -> Option<u64> {
   let path = request.path.split(['?', '#']).next().unwrap_or(&request.path);
   let rest = path.strip_prefix("/users/")?;
   let (id, suffix) = rest.split_once('/')?;

   if suffix != "profile" {
      return None;
   }

   if id == "@me" {
      let resolved_id = request.user?;
      return (resolved_id == active_account_id).then_some(resolved_id);
   }

   id.parse::<u64>().ok()
}

fn store_pronouns(account_id: u64, user_id: u64, raw_text: &str) {
   let text = normalize(raw_text);
   let time = now();

   let ttl = if text.is_empty() {
      EMPTY_TTL_MS
   } else {
      POSITIVE_TTL_MS
   };

   let changed = STATE.with_borrow_mut(|state| {
      // A callback must never write into a cache after its account context has
      // changed between response inspection and the cache update.
      if state.account_id != Some(account_id) {
         return false;
      }

      let changed = state
         .cache
         .get(&user_id)
         .is_none_or(|entry| entry.text != text);

      if state.cache.len() >= CACHE_LIMIT && !state.cache.contains_key(&user_id) {
         trim_cache(state);

         if state.cache.len() >= CACHE_LIMIT {
            let oldest_id = state
               .cache
               .iter()
               .min_by_key(|(_, entry)| entry.fetched_at)
               .map(|(id, _)| *id);

            if let Some(oldest_id) = oldest_id {
               state.cache.remove(&oldest_id);
            }
         }
      }

      state.cache.insert(user_id, Entry {
         text,
         fetched_at: time,
         expires_at: time.saturating_add(ttl),
      });

      trim_cache(state);
      changed
   });

   if changed {
      invalidate(Some(user_id));
   }

   save_cache();
}

fn retry_after_ms(body: &Body) -> u64 {
   let seconds = body
      .json()
      .and_then(|json| json.get("retry_after"))
      .and_then(|value| match value.kind() {
         JsonKind::Number => value.number(),
         JsonKind::Text => value.text().and_then(|text| text.parse::<f64>().ok()),
         _ => None,
      })
      .filter(|seconds| seconds.is_finite() && *seconds >= 0.0);

   seconds
      .map(|seconds| (seconds * 1_000.0).ceil() as u64)
      .unwrap_or(DEFAULT_429_BACKOFF_MS)
      .clamp(MIN_429_BACKOFF_MS, MAX_429_BACKOFF_MS)
}

/// Record the observed 429 immediately, before returning from the observer.
/// The short deadline is account-scoped and prevents subsequent profile
/// responses from being cached during the cooldown. The plugin does not retry
/// or initiate the request itself; it waits for Discord to make another one.
fn record_observed_429(account_id: u64, body: &Body) {
   let until = now().saturating_add(retry_after_ms(body));

   let result = STATE.with_borrow_mut(|state| {
      if state.account_id != Some(account_id) {
         return None;
      }

      state.observation_backoff_until =
         state.observation_backoff_until.max(until);

      Some(state.observation_backoff_until)
   });

   let Some(until) = result else {
      return;
   };

   if let Err(error) = storage::set(
      &rate_limit_key(account_id),
      &until.to_string(),
   ) {
      log(
         Level::Warn,
         &format!(
            "could not save the observed profile rate limit: {}",
            error.name()
         ),
      );
   }

   log(
      Level::Debug,
      &format!(
         "Discord returned HTTP 429 for a profile request; profile caching is paused until {until}"
      ),
   );
}

fn active_account_for_observation() -> Option<(u64, bool)> {
   let time = now();

   STATE.with_borrow(|state| {
      state.account_id.map(|account_id| {
         (
            account_id,
            state.observation_backoff_until <= time,
         )
      })
   })
}

fn render_author(user_id: u64) -> Option<Rendered> {
   let options = Options::load();

   if !options.show_self
      && STATE.with_borrow(|state| state.account_id == Some(user_id))
   {
      return None;
   }

   let Some(entry) = cached(user_id) else {
      return None;
   };

   if entry.text.is_empty() {
      return None;
   }

   let pronouns = match options.format {
      PronounFormat::Written => entry.text,
      PronounFormat::Lowercase => entry.text.to_lowercase(),
   };

   Some(Rendered {
      pieces: vec![Piece {
         text: format!("• {pronouns}"),
         color: Some(PRONOUN_COLOR),
         icons: Vec::new(),
      }],
      tint: None,
   })
}

struct ShowPronouns;

#[sunbird_sdk::plugin(
   tags: Hook,
   settings: Options,
   grants: [gateway, discord_read],
   description: "Shows pronouns from Discord profile responses without making profile requests",
   version: "0.3.2",
   author: "Toxin.Zero",
)]
impl Plugin for ShowPronouns {
   async fn init() -> Result<(), String> {
      let all = Filter {
         channel: None,
         guild: None,
         author: None,
      };

      // READY is the only gateway event needed. Message subscriptions and
      // plugin-originated profile requests are intentionally absent.
      let subscriptions = vec![
         subscribe(Hook::Ready.into(), Event::Ready.name(), all)?,
      ];

      // Read-only observation of Discord's own profile requests. This does
      // not alter requests or responses and requires only discord_read.
      let profile_observer = observe(
         Hook::Profile.into(),
         &Route {
            method: Some(Method::Get),
            endpoint: Api::Profile.into(),
         },
      );

      let decorator = decorate(
         Hook::AuthorName.into(),
         Decoration::AuthorName.name(),
         0,
      )
      .map_err(|error| error.name().to_owned())?;

      STATE.with_borrow_mut(|state| {
         state.subscriptions = subscriptions;
         state.observers = vec![profile_observer];
         state.decorator = Some(decorator);
      });

      set_account(current_user());

      Ok(())
   }

   fn render(tag: Hook, id: u64) -> Option<Rendered> {
      if tag != Hook::AuthorName {
         return None;
      }

      render_author(id)
   }

   async fn gateway_event(tag: Hook, payload: &Payload) {
      if tag != Hook::Ready {
         return;
      }

      let json = payload.json();

      let account_id = json
         .get("user")
         .and_then(|user| user.get("id"))
         .and_then(|id| id.text())
         .and_then(|id| id.parse::<u64>().ok())
         .or_else(current_user);

      set_account(account_id);
   }

   /// Observe only responses to Discord's own profile requests. No request is
   /// created, rewritten, intercepted or retried by this plugin.
   async fn discord_response(
      tag: Hook,
      request: Request,
      status: u16,
      body: &Body,
   ) {
      if tag != Hook::Profile || !Options::load().fetch_profiles {
         return;
      }

      let Some((account_id, outside_backoff)) =
         active_account_for_observation()
      else {
         return;
      };

      if status == 429 {
         // Do not discard the rate-limit response without recording its
         // retry_after deadline.
         record_observed_429(account_id, body);
         return;
      }

      if !(200..300).contains(&status) {
         return;
      }

      if !outside_backoff {
         log(
            Level::Debug,
            "ignored a profile response during the observed 429 cooldown",
         );
         return;
      }

      let Some(user_id) = profile_id_from_request(&request, account_id) else {
         return;
      };

      let Some(profile) = body.json() else {
         log(
            Level::Debug,
            "profile response could not be decoded; it was not cached",
         );
         return;
      };

      let Some(pronouns) = pronouns_from_json(&profile) else {
         log(
            Level::Debug,
            &format!(
               "profile response for {user_id} contained an invalid pronouns field; it was not cached"
            ),
         );
         return;
      };

      store_pronouns(account_id, user_id, &pronouns);
   }

   async fn setting_changed(_key: OptionsKey, _options: Options) {
      // The decorator caches its rendered output, so all users need refreshing
      // when the format, self-visibility or observation setting changes.
      invalidate(None);
   }
}
