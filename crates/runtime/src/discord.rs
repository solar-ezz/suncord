//! Discord's HTTP API hooks and client requests.
//!
//! Everything but the transport lives here for every platform: the session
//! Discord's own requests carry, `onRequest` filters and hooks, the requests
//! whose responses `onResponse` hooks wait for, and a plugin request's URL and
//! headers. A platform reads Discord's requests and responses, hands them to
//! [`observe_request`], [`watch_response`], [`track_response`] and
//! [`take_response`], and sends plugin requests through [`crate::Platform`].

use std::{
   collections::{
      HashMap,
      HashSet,
   },
   sync::{
      Arc,
      LazyLock,
      Mutex,
      MutexGuard,
      PoisonError,
      atomic::{
         AtomicU64,
         AtomicUsize,
         Ordering,
      },
      mpsc,
   },
   time::{
      Duration,
      Instant,
   },
};

use serde_json::value::RawValue;

use crate::{
   fetch::Response,
   permissions::{
      Permission,
      Permissions,
   },
};

pub const TIMEOUT: Duration = Duration::from_secs(30);
pub const AUTHORIZE_TIMEOUT: Duration = Duration::from_secs(600);

#[derive(Debug, flub::Error)]
pub enum DiscordError {
   #[error("Phoenix has not made an API request yet, so there is no session")]
   NoSession,
   #[error("{path}: not a path under the API base")]
   Path { path: String },
   #[error("Phoenix's bridge is not up yet")]
   NoBridge,
   #[error("this platform cannot reach Phoenix's session yet")]
   Unsupported,
   #[error("Phoenix's host names are not read yet")]
   NoHostNames,
   #[error("{path}: no answer in {} seconds", TIMEOUT.as_secs())]
   Timeout { path: String },
   #[error("{path}: {message}")]
   Network { path: String, message: String },
   #[error("authorize: could not open Phoenix's authorize screen: {message}")]
   Open { message: String },
   #[error("authorize: the user did not authorize in {} minutes", AUTHORIZE_TIMEOUT.as_secs() / 60)]
   NotAuthorized,
   #[error("authorize: the user declined")]
   Declined,
   #[error("phoenix has not started")]
   NotStarted,
   #[error("this client has no command layer, or no account has signed in yet")]
   NoCommands,
   #[error("{name} waits on Discord's async runtime, which plugins cannot run yet")]
   CommandPending { name: String },
   #[error("{name}: {message}")]
   Command { name: String, message: String },
}

/// libdiscord's named command `name` with `args` (a JSON object), through
/// the client's own command runner. Returns the command's `ok` value as JSON.
pub fn command(name: &str, args: &str) -> Result<String, DiscordError> {
   command_on(None, name, args)
}

/// [`command`] as the signed-in user `account`, or as the account in front
/// with `None`.
fn command_on(account: Option<&str>, name: &str, args: &str) -> Result<String, DiscordError> {
   #[derive(serde::Deserialize)]
   #[serde(untagged)]
   enum Reply {
      Ok { ok: serde_json::Value },
      Err { error: String },
   }
   let failed = |message: String| {
      DiscordError::Command {
         name: name.to_owned(),
         message,
      }
   };
   let mut request = serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(args)
      .map_err(|err| failed(format!("arguments are not a JSON object: {err}")))?;
   request.insert("type".to_owned(), name.into());
   let request = serde_json::Value::Object(request).to_string();
   let platform = crate::platform().ok_or(DiscordError::NotStarted)?;
   let reply = match account {
      Some(account) => platform.command_as(account, name, &request)?,
      None => platform.command(name, &request)?,
   };
   match serde_json::from_str::<Reply>(&reply) {
      Ok(Reply::Ok { ok }) => Ok(ok.to_string()),
      Ok(Reply::Err { error }) => Err(failed(error)),
      Err(_) => Err(failed("the reply has neither ok nor error".to_owned())),
   }
}

/// `phoenix.discord.setActivity` bookkeeping. Only held for quick reads and
/// writes, never while a Discord command runs, since the plugin engine takes
/// it on every `setActivity` call and unload.
#[derive(Default)]
struct Activities {
   /// The load whose `phoenix` object may set each plugin's activity. Ending
   /// the load removes it, so calls from an unloaded or failed load do nothing.
   loads:   HashMap<String, u64>,
   /// Each plugin's newest activity not yet applied.
   queued:  HashMap<String, Queued>,
   /// Plugins whose worker is running.
   running: HashSet<String>,
   /// What Phoenix holds for each plugin, until a clear is published.
   held:    HashMap<String, Held>,
}

/// A plugin's activity as Phoenix holds it.
struct Held {
   /// The load that set it, so a clear is owed once that load ends.
   load:     u64,
   /// The signed-in user holding it, so a clear reaches that account after
   /// a switch. `None` where the platform can't tell.
   account:  Option<String>,
   /// The activity, to set on the account in front after a switch. `None`
   /// once a clear reached Phoenix but was not published yet.
   activity: Option<Box<RawValue>>,
}

/// An activity waiting for its plugin's worker, with every call it settles:
/// its own and the ones it replaced before they were applied.
struct Queued {
   load:     u64,
   activity: Option<String>,
   waiters:  Vec<u64>,
}

static ACTIVITIES: LazyLock<Mutex<Activities>> = LazyLock::new(Mutex::default);

/// Held while activity commands run, by plugin workers, unload clears and
/// account switch moves alike, so activities reach Phoenix in the order they
/// were set. The plugin engine never takes it.
static PUBLISH: Mutex<()> = Mutex::new(());

/// How many plugins Phoenix holds an activity for, read without a lock by
/// [`front_changed`], which runs on Discord's UI thread.
static HELD_COUNT: AtomicUsize = AtomicUsize::new(0);

/// Waits before each try of an unload's clear, in seconds.
const CLEAR_RETRIES: [u64; 4] = [0, 2, 10, 30];

/// Load tokens, shared by every plugin so none repeats.
static NEXT_LOAD: AtomicU64 = AtomicU64::new(1);

/// libdiscord's `set_activity` arguments. An absent activity clears the
/// source's.
#[derive(serde::Serialize)]
struct SetActivity<'a> {
   source:   String,
   #[serde(skip_serializing_if = "Option::is_none")]
   activity: Option<&'a RawValue>,
}

fn lock_activities() -> MutexGuard<'static, Activities> {
   ACTIVITIES.lock().unwrap_or_else(PoisonError::into_inner)
}

fn lock_publish() -> MutexGuard<'static, ()> {
   PUBLISH.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Starts a load of `plugin` that may set its activity, until
/// [`forget_activity`] ends it.
pub fn start_activity_load(plugin: &str) -> u64 {
   let load = NEXT_LOAD.fetch_add(1, Ordering::Relaxed);
   lock_activities().loads.insert(plugin.to_owned(), load);
   load
}

/// Whether `plugin`'s `load` may still set its activity.
#[must_use]
pub fn activity_load_live(plugin: &str, load: u64) -> bool {
   lock_activities().loads.get(plugin) == Some(&load)
}

/// Queues `activity` (JSON, or `None` to clear) for the promise `waiter`.
///
/// Replaces an activity from `plugin` not yet applied. Returns whether the
/// caller starts the plugin's worker, which runs [`next_activity`] until it
/// returns `None`.
pub fn queue_activity(plugin: &str, load: u64, activity: Option<String>, waiter: u64) -> bool {
   let mut activities = lock_activities();
   let mut waiters = activities
      .queued
      .remove(plugin)
      .map_or_else(Vec::new, |queued| queued.waiters);
   waiters.push(waiter);
   let queued = Queued {
      load,
      activity,
      waiters,
   };
   activities.queued.insert(plugin.to_owned(), queued);
   activities.running.insert(plugin.to_owned())
}

/// Drops `plugin`'s queued activity and its worker mark when the worker
/// could not start, and returns the calls left waiting.
pub fn abandon_activities(plugin: &str) -> Vec<u64> {
   let mut activities = lock_activities();
   activities.running.remove(plugin);
   activities
      .queued
      .remove(plugin)
      .map_or_else(Vec::new, |queued| queued.waiters)
}

/// Applies `plugin`'s queued activity and returns the calls it settles.
///
/// Publishes the presence too. Returns `None`, ending the worker, when
/// nothing is queued. An activity from an ended load, or on a client without
/// commands, settles without doing anything.
#[must_use]
pub fn next_activity(plugin: &str) -> Option<(Vec<u64>, Result<(), DiscordError>)> {
   let _publish = lock_publish();
   let queued = {
      let mut activities = lock_activities();
      let Some(queued) = activities.queued.remove(plugin) else {
         activities.running.remove(plugin);
         return None;
      };
      if activities.loads.get(plugin) != Some(&queued.load) {
         return Some((queued.waiters, Ok(())));
      }
      drop(activities);
      queued
   };
   let result = queued.activity.as_deref().map_or_else(
      || clear_held(plugin),
      |activity| {
         serde_json::from_str::<&RawValue>(activity)
            .map_err(|err| {
               DiscordError::Command {
                  name:    "set_activity".to_owned(),
                  message: err.to_string(),
               }
            })
            .and_then(|activity| show_activity(plugin, queued.load, activity))
      },
   );
   Some((queued.waiters, result))
}

/// Ends `plugin`'s load and clears the activity it set, when it unloads or
/// fails to load.
///
/// The clear runs on its own thread, since unloading holds the engine, and
/// only while the activity Phoenix holds is from an ended load: the plugin's
/// next load owns it otherwise. A failed clear is tried again after
/// [`CLEAR_RETRIES`], since nothing else would clear it.
pub fn forget_activity(plugin: &str) {
   let mut activities = lock_activities();
   activities.loads.remove(plugin);
   let held = activities.held.contains_key(plugin);
   drop(activities);
   if !held {
      return;
   }
   let owner = plugin.to_owned();
   let spawned = std::thread::Builder::new()
      .name("sunbird-activity".to_owned())
      .spawn(move || {
         for wait in CLEAR_RETRIES {
            std::thread::sleep(Duration::from_secs(wait));
            let _publish = lock_publish();
            if !clear_owed(&owner) {
               return;
            }
            match clear_held(&owner) {
               Ok(()) => return,
               Err(err) => log::warn!("[{owner}] clearing its activity: {err}"),
            }
         }
      });
   if let Err(err) = spawned {
      log::warn!("[{plugin}] clearing its activity: could not start a thread: {err}");
   }
}

/// Whether Phoenix holds an activity for `plugin` from a load that ended.
fn clear_owed(plugin: &str) -> bool {
   let activities = lock_activities();
   activities
      .held
      .get(plugin)
      .is_some_and(|held| activities.loads.get(plugin) != Some(&held.load))
}

/// Moves every activity to the account now in front, after a switch.
///
/// Clears it on the account that held it and sets it again where commands
/// now run. Cheap when no plugin holds one, since Discord's UI thread calls
/// it.
pub fn front_changed() {
   if HELD_COUNT.load(Ordering::Acquire) == 0 {
      return;
   }
   let spawned = std::thread::Builder::new()
      .name("sunbird-activity".to_owned())
      .spawn(move_activities);
   if let Err(err) = spawned {
      log::warn!("moving activities to the new account: could not start a thread: {err}");
   }
}

fn move_activities() {
   let _publish = lock_publish();
   let front = front_account();
   let moved = lock_activities()
      .held
      .iter()
      .filter(|(_, held)| held.account != front)
      .map(|(plugin, held)| (plugin.clone(), held.load, held.activity.clone()))
      .collect::<Vec<_>>();
   for (plugin, load, activity) in moved {
      if let Err(err) = clear_held(&plugin) {
         log::warn!("[{plugin}] clearing its activity on the previous account: {err}");
         continue;
      }
      let Some(activity) = activity.filter(|_| activity_load_live(&plugin, load)) else {
         continue;
      };
      if let Err(err) = show_activity(&plugin, load, &activity) {
         log::warn!("[{plugin}] setting its activity on the new account: {err}");
      }
   }
}

fn front_account() -> Option<String> {
   crate::platform().and_then(crate::Platform::command_account)
}

/// Sets `plugin`'s activity from `load` on the account in front and
/// publishes the presence there. Runs under [`PUBLISH`].
///
/// An activity held by another account (the one in front before a switch)
/// is cleared there first. A set is recorded once Phoenix holds it, and one
/// whose load ended while it ran is cleared again right away.
fn show_activity(plugin: &str, load: u64, activity: &RawValue) -> Result<(), DiscordError> {
   let front = front_account();
   let elsewhere = lock_activities()
      .held
      .get(plugin)
      .is_some_and(|held| held.account != front);
   if elsewhere {
      clear_held(plugin)?;
   }
   if !set_source(plugin, front.as_deref(), Some(activity))? {
      return Ok(());
   }
   let live = {
      let mut activities = lock_activities();
      activities.held.insert(plugin.to_owned(), Held {
         load,
         account: front.clone(),
         activity: Some(activity.to_owned()),
      });
      HELD_COUNT.store(activities.held.len(), Ordering::Release);
      activities.loads.get(plugin) == Some(&load)
   };
   if !live {
      return clear_held(plugin);
   }
   command_on(front.as_deref(), "publish_presence", "{}").map(drop)
}

/// Clears `plugin`'s activity on the account holding it and publishes that
/// account's presence, then forgets it. Runs under [`PUBLISH`].
///
/// A clear is only forgotten once published, so a failed publish leaves it
/// owed. An account that has no commands any more (signed out) has nothing
/// left to clear.
fn clear_held(plugin: &str) -> Result<(), DiscordError> {
   let Some((account, set)) = lock_activities()
      .held
      .get(plugin)
      .map(|held| (held.account.clone(), held.activity.is_some()))
   else {
      return Ok(());
   };
   if !set || set_source(plugin, account.as_deref(), None)? {
      if let Some(held) = lock_activities().held.get_mut(plugin) {
         held.activity = None;
      }
      match command_on(account.as_deref(), "publish_presence", "{}") {
         Ok(_) | Err(DiscordError::NoCommands) => {},
         Err(err) => return Err(err),
      }
   }
   let mut activities = lock_activities();
   activities.held.remove(plugin);
   HELD_COUNT.store(activities.held.len(), Ordering::Release);
   drop(activities);
   Ok(())
}

/// Runs libdiscord's `set_activity` for `plugin`'s own source, so plugins
/// don't replace each other's activities, as `account` (the account in front
/// with `None`). Returns false where commands don't run.
fn set_source(
   plugin: &str,
   account: Option<&str>,
   activity: Option<&RawValue>,
) -> Result<bool, DiscordError> {
   let args = SetActivity {
      source: format!("sunbird-{plugin}"),
      activity,
   };
   let args = serde_json::to_string(&args).map_err(|err| {
      DiscordError::Command {
         name:    "set_activity".to_owned(),
         message: err.to_string(),
      }
   })?;
   match command_on(account, "set_activity", &args) {
      Ok(_) => Ok(true),
      Err(DiscordError::NoCommands) => Ok(false),
      Err(err) => Err(err),
   }
}

/// Rust-side filter for `phoenix.discord.onRequest` and `onResponse` so
/// non-matching API calls never enter `QuickJS`.
#[derive(Clone, Default)]
pub struct RequestFilter {
   pub method:        Option<String>,
   pub path_prefix:   Option<String>,
   pub path_suffix:   Option<String>,
   pub path_includes: Option<String>,
}

impl RequestFilter {
   #[must_use]
   pub fn matches(&self, method: &str, path: &str) -> bool {
      if let Some(expected) = &self.method
         && !method.eq_ignore_ascii_case(expected)
      {
         return false;
      }
      let clean = path.split(['?', '#']).next().unwrap_or(path);
      if let Some(prefix) = &self.path_prefix
         && !clean.starts_with(prefix.as_str())
      {
         return false;
      }
      if let Some(suffix) = &self.path_suffix
         && !clean.ends_with(suffix.as_str())
      {
         return false;
      }
      if let Some(needle) = &self.path_includes
         && !path.contains(needle.as_str())
      {
         return false;
      }
      true
   }
}

struct RequestHook {
   id:          u64,
   plugin:      String,
   filter:      RequestFilter,
   permissions: Arc<Permissions>,
   /// `DiscordWrite` for request hooks, which can change what goes out, and
   /// `DiscordRead` for response hooks.
   needs:       Permission,
}

impl RequestHook {
   fn matches(&self, method: &str, path: &str) -> bool {
      self.filter.matches(method, path) && self.permissions.allows(self.needs)
   }
}

static REQUEST_HOOKS: LazyLock<Mutex<Vec<RequestHook>>> = LazyLock::new(Mutex::default);
static REQUEST_HOOK_COUNT: AtomicUsize = AtomicUsize::new(0);
static RESPONSE_HOOKS: LazyLock<Mutex<Vec<RequestHook>>> = LazyLock::new(Mutex::default);
static RESPONSE_HOOK_COUNT: AtomicUsize = AtomicUsize::new(0);

/// Outcome of running matching `phoenix.discord.onRequest` hooks.
pub enum RequestAction {
   Pass,
   Drop,
   Replace(Vec<u8>),
}

/// Headers Discord sets per request, or the transport sets itself, which a
/// plugin's request must not inherit.
const PER_REQUEST: [&str; 8] = [
   "accept-encoding",
   "connection",
   "content-length",
   "content-type",
   "host",
   "transfer-encoding",
   "x-audit-log-reason",
   "x-context-properties",
];

/// What Discord's own API requests carry, in memory only.
#[derive(Clone)]
struct Session {
   /// Up to and including the version, like `https://discord.com/api/v9`.
   base:    String,
   headers: Vec<(String, String)>,
}

static SESSION: Mutex<Option<Session>> = Mutex::new(None);

/// A request whose response `onResponse` hooks wait for.
pub struct InFlight {
   method:  String,
   path:    String,
   hooks:   Vec<u64>,
   /// The platform's own change to the body, made before the hooks run.
   rewrite: Option<fn(Vec<u8>) -> Vec<u8>>,
   at:      Instant,
   /// Its id in the debug shell's network log.
   logged:  Option<u64>,
}

/// By the platform's id for the request.
static IN_FLIGHT: LazyLock<Mutex<HashMap<u64, InFlight>>> = LazyLock::new(Mutex::default);
static IN_FLIGHT_COUNT: AtomicUsize = AtomicUsize::new(0);

/// Keeps the base and session headers of one of Discord's own API requests.
/// Never logs them.
fn record_session(url: &str, headers: &[(String, String)]) {
   let Some(base) = api_base(url) else {
      return;
   };
   let headers = headers
      .iter()
      .filter(|(name, _)| !PER_REQUEST.contains(&name.to_ascii_lowercase().as_str()))
      .cloned()
      .collect::<Vec<_>>();
   if !headers
      .iter()
      .any(|(name, _)| name.eq_ignore_ascii_case("authorization"))
   {
      return;
   }
   let mut session = SESSION.lock().unwrap_or_else(PoisonError::into_inner);
   if session.is_none() {
      log::info!("discord: API session found at {base}");
   }
   *session = Some(Session {
      base: base.to_owned(),
      headers,
   });
}

/// Whether one of Discord's own API requests has carried a session yet.
#[must_use]
pub fn signed_in() -> bool {
   SESSION.lock().unwrap_or_else(PoisonError::into_inner).is_some()
}

/// Keeps the session of one of Discord's own API requests and runs matching
/// `phoenix.discord.onRequest` hooks on it, filtered here so other requests
/// never enter `QuickJS`. Session headers never reach JS.
#[must_use]
pub fn observe_request(
   method: &str,
   url: &str,
   headers: &[(String, String)],
   body: &[u8],
) -> RequestAction {
   record_session(url, headers);
   let Some(path) = api_path(url) else {
      return RequestAction::Pass;
   };
   // The query can hold search terms, so the trace keeps the path only.
   crate::remote::record(&crate::remote::Trace::Http {
      method,
      path: path.split('?').next().unwrap_or(path),
      bytes: body.len(),
   });
   let matched = matching_request_hooks(method, path);
   if matched.is_empty() {
      return RequestAction::Pass;
   }
   crate::intercept_request(&matched, method, path, body)
}

/// The `onResponse` hooks waiting for the response to `method url`, if any.
#[must_use]
pub fn watch_response(method: &str, url: &str) -> Option<InFlight> {
   let path = api_path(url)?;
   let hooks = matching_response_hooks(method, path);
   (!hooks.is_empty()).then(|| {
      InFlight {
         method: method.to_owned(),
         path: path.to_owned(),
         hooks,
         rewrite: None,
         at: Instant::now(),
         logged: None,
      }
   })
}

/// Like [`watch_response`], with `rewrite` changing the body before any hook
/// sees it.
#[must_use]
pub fn watch_rewritten(
   method: &str,
   url: &str,
   rewrite: fn(Vec<u8>) -> Vec<u8>,
) -> Option<InFlight> {
   let path = api_path(url)?;
   Some(InFlight {
      method:  method.to_owned(),
      path:    path.to_owned(),
      hooks:   matching_response_hooks(method, path),
      rewrite: Some(rewrite),
      at:      Instant::now(),
      logged:  None,
   })
}

/// Logs one of Discord's own requests in the debug shell's network log.
///
/// While the shell is on, logs the headers and body it goes out with (the
/// credential headers masked) and ties it to `watched`, or a watch with no
/// hooks, so its response is logged too.
#[must_use]
pub fn watch_logged(
   method: &str,
   url: &str,
   headers: &[(String, String)],
   body: &[u8],
   watched: Option<InFlight>,
) -> Option<InFlight> {
   let Some(path) = api_path(url) else {
      return watched;
   };
   let Some(id) = crate::traffic::start(method, path, headers, body) else {
      return watched;
   };
   let mut in_flight = watched.unwrap_or_else(|| {
      InFlight {
         method:  method.to_owned(),
         path:    path.to_owned(),
         hooks:   Vec::new(),
         rewrite: None,
         at:      Instant::now(),
         logged:  None,
      }
   });
   in_flight.logged = Some(id);
   Some(in_flight)
}

/// Logs the response headers of a request [`watch_logged`] logged.
pub fn log_response_headers(in_flight: &InFlight, headers: &[(String, String)]) {
   if let Some(id) = in_flight.logged {
      crate::traffic::response_headers(id, headers);
   }
}

/// Holds `in_flight` until [`take_response`] asks for request `id`.
pub fn track_response(id: u64, in_flight: InFlight) {
   let mut tracked = IN_FLIGHT.lock().unwrap_or_else(PoisonError::into_inner);
   if tracked.len() >= 64 {
      tracked.retain(|_, entry| entry.at.elapsed() < Duration::from_secs(60));
   }
   tracked.insert(id, in_flight);
   IN_FLIGHT_COUNT.store(tracked.len(), Ordering::Relaxed);
}

/// Whether any request waits for [`take_response`].
pub fn responses_pending() -> bool {
   IN_FLIGHT_COUNT.load(Ordering::Relaxed) > 0
}

/// The hooks tracked for request `id`, once its response arrives.
pub fn take_response(id: u64) -> Option<InFlight> {
   if !responses_pending() {
      return None;
   }
   let mut tracked = IN_FLIGHT.lock().unwrap_or_else(PoisonError::into_inner);
   let in_flight = tracked.remove(&id);
   IN_FLIGHT_COUNT.store(tracked.len(), Ordering::Relaxed);
   in_flight
}

/// Runs `in_flight`'s `onResponse` hooks on `body` and returns the status and
/// body to deliver, the originals when they take longer than 4 seconds. Blocks.
#[must_use]
pub fn run_response_hooks(in_flight: InFlight, status: i32, body: Vec<u8>) -> (i32, Vec<u8>) {
   if let Some(id) = in_flight.logged {
      crate::traffic::finish(id, status, &body, in_flight.at.elapsed());
   }
   let body = match in_flight.rewrite {
      Some(rewrite) => rewrite(body),
      None => body,
   };
   if in_flight.hooks.is_empty() {
      return (status, body);
   }
   let original = body.clone();
   let (sender, receiver) = mpsc::channel::<(i32, Vec<u8>)>();
   crate::intercept_response(
      in_flight.hooks,
      in_flight.method.clone(),
      in_flight.path.clone(),
      status,
      body,
      sender,
   );
   receiver
      .recv_timeout(Duration::from_secs(4))
      .unwrap_or_else(|_| {
         log::warn!(
            "discord onResponse: {} {} timed out, delivering original",
            in_flight.method,
            in_flight.path
         );
         (status, original)
      })
}

/// The URL and headers of a plugin's request to `path`: Discord's session
/// headers, any of them replaced by `headers`.
pub fn session_request(
   path: &str,
   headers: Vec<(String, String)>,
) -> Result<(String, Vec<(String, String)>), DiscordError> {
   if !path.starts_with('/') {
      return Err(DiscordError::Path {
         path: path.to_owned(),
      });
   }
   let Session {
      base,
      headers: mut merged,
   } = SESSION
      .lock()
      .unwrap_or_else(PoisonError::into_inner)
      .clone()
      .ok_or(DiscordError::NoSession)?;
   merged.retain(|(name, _)| {
      !headers
         .iter()
         .any(|(own, _)| own.eq_ignore_ascii_case(name))
   });
   merged.extend(headers);
   Ok((format!("{base}{path}"), merged))
}

/// What [`authorize`] asks Discord for.
pub struct Authorization {
   pub client_id:     String,
   pub redirect_uri:  String,
   pub scopes:        Vec<String>,
   pub response_type: String,
}

pub fn add_request_hook(
   id: u64,
   plugin: String,
   filter: RequestFilter,
   permissions: Arc<Permissions>,
) {
   let mut hooks = REQUEST_HOOKS.lock().unwrap_or_else(PoisonError::into_inner);
   hooks.push(RequestHook {
      id,
      plugin,
      filter,
      permissions,
      needs: Permission::DiscordWrite,
   });
   REQUEST_HOOK_COUNT.store(hooks.len(), Ordering::Relaxed);
}

pub fn remove_request_hook(id: u64) {
   let mut hooks = REQUEST_HOOKS.lock().unwrap_or_else(PoisonError::into_inner);
   hooks.retain(|hook| hook.id != id);
   REQUEST_HOOK_COUNT.store(hooks.len(), Ordering::Relaxed);
}

pub fn forget_request_hooks(plugin: &str) {
   let mut hooks = REQUEST_HOOKS.lock().unwrap_or_else(PoisonError::into_inner);
   hooks.retain(|hook| hook.plugin != plugin);
   REQUEST_HOOK_COUNT.store(hooks.len(), Ordering::Relaxed);
}

pub fn add_response_hook(
   id: u64,
   plugin: String,
   filter: RequestFilter,
   permissions: Arc<Permissions>,
   needs: Permission,
) {
   let mut hooks = RESPONSE_HOOKS
      .lock()
      .unwrap_or_else(PoisonError::into_inner);
   hooks.push(RequestHook {
      id,
      plugin,
      filter,
      permissions,
      needs,
   });
   RESPONSE_HOOK_COUNT.store(hooks.len(), Ordering::Relaxed);
}

pub fn remove_response_hook(id: u64) {
   let mut hooks = RESPONSE_HOOKS
      .lock()
      .unwrap_or_else(PoisonError::into_inner);
   hooks.retain(|hook| hook.id != id);
   RESPONSE_HOOK_COUNT.store(hooks.len(), Ordering::Relaxed);
}

pub fn forget_response_hooks(plugin: &str) {
   let mut hooks = RESPONSE_HOOKS
      .lock()
      .unwrap_or_else(PoisonError::into_inner);
   hooks.retain(|hook| hook.plugin != plugin);
   RESPONSE_HOOK_COUNT.store(hooks.len(), Ordering::Relaxed);
}

/// Returns the registered `onRequest` hook ids matching `(method, path)`.
#[must_use]
pub fn matching_request_hooks(method: &str, path: &str) -> Vec<u64> {
   if REQUEST_HOOK_COUNT.load(Ordering::Relaxed) == 0 {
      return Vec::new();
   }
   let hooks = REQUEST_HOOKS.lock().unwrap_or_else(PoisonError::into_inner);
   hooks
      .iter()
      .filter(|hook| hook.matches(method, path))
      .map(|hook| hook.id)
      .collect()
}

/// Returns the registered `onResponse` hook ids matching `(method, path)`.
#[must_use]
pub fn matching_response_hooks(method: &str, path: &str) -> Vec<u64> {
   if RESPONSE_HOOK_COUNT.load(Ordering::Relaxed) == 0 {
      return Vec::new();
   }
   let hooks = RESPONSE_HOOKS
      .lock()
      .unwrap_or_else(PoisonError::into_inner);
   hooks
      .iter()
      .filter(|hook| hook.matches(method, path))
      .map(|hook| hook.id)
      .collect()
}

/// `https://host/api/v9` out of an API URL.
#[must_use]
pub fn api_base(url: &str) -> Option<&str> {
   let after = url.find("/api/v")? + "/api/v".len();
   let digits = url[after..]
      .find(|char: char| !char.is_ascii_digit())
      .unwrap_or(url.len() - after);
   (url.starts_with("https://") && digits > 0).then(|| &url[..after + digits])
}

/// Relative path under the API base (e.g. `https://discord.com/api/v9/foo` -> `/foo`).
#[must_use]
pub fn api_path(url: &str) -> Option<&str> {
   let base = api_base(url)?;
   let rest = &url[base.len()..];
   rest.starts_with('/').then_some(rest)
}

/// Sends `method path` with Phoenix's session headers and waits for the answer.
pub fn send(
   method: &str,
   path: &str,
   headers: Vec<(String, String)>,
   body: Vec<u8>,
) -> Result<Response, DiscordError> {
   crate::platform()
      .ok_or(DiscordError::NotStarted)?
      .discord(method, path, headers, body)
}

/// Opens Phoenix's `OAuth2` authorize flow for `request` and returns the
/// redirect URL.
pub fn authorize(request: &Authorization) -> Result<String, DiscordError> {
   crate::platform()
      .ok_or(DiscordError::NotStarted)?
      .authorize(request)
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn parses_api_base_and_path() {
      assert_eq!(
         api_base("https://discord.com/api/v9/users/@me/badges"),
         Some("https://discord.com/api/v9")
      );
      assert_eq!(
         api_path("https://discord.com/api/v9/users/@me/badges"),
         Some("/users/@me/badges")
      );
      assert_eq!(api_path("https://example.com/users/1/badges"), None);
   }

   #[test]
   fn matches_request_filter() {
      let filter = RequestFilter {
         method:        Some("GET".to_owned()),
         path_prefix:   Some("/users/".to_owned()),
         path_suffix:   Some("/badges".to_owned()),
         path_includes: None,
      };
      assert!(filter.matches("get", "/users/@me/badges?with_hidden=true"));
      assert!(!filter.matches("POST", "/users/@me/badges"));
      assert!(!filter.matches("GET", "/users/@me/profile"));
   }
}
