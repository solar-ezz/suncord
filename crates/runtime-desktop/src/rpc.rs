//! Discord RPC compatibility: local applications set an activity on this
//! process's `discord-ipc-{n}` endpoint and it joins Phoenix's presence.
//!
//! Each activity is also mirrored to Phoenix's own RPC endpoint, which resolves
//! asset keys for the local profile card. One worker coalesces updates so a
//! stalled host cannot queue stale activities or leave a thread per app.

use std::{
   collections::BTreeMap,
   sync::{
      Arc,
      Condvar,
      Mutex,
      Once,
      PoisonError,
   },
   time::Duration,
};

use phoenix_rpc::{
   client::Client,
   server::{
      Config,
      ReadyUser,
      Server,
      Sink,
   },
   transport,
};
use serde_json::Value;

use crate::{
   discord,
   gateway_send,
};

/// How long a missing endpoint is retried: an old Discord client may still be
/// releasing its pipes while Phoenix starts.
const BIND_ATTEMPTS: u32 = 12;
const BIND_RETRY: Duration = Duration::from_secs(5);
/// A host that accepts a command and stops answering must not hold a worker.
const HOST_REPLY_TIMEOUT: Duration = Duration::from_secs(5);
/// Application names are small and never change for an id.
const NAMES_KEPT: usize = 32;

struct DesktopSink {
   /// Phoenix's own endpoint, when this process owns the one before it.
   host: Option<String>,
}

impl Sink for DesktopSink {
   fn ready(&self, _client_id: &str) -> Option<ReadyUser> {
      self_user()
   }

   fn application_name(&self, client_id: &str) -> Option<String> {
      application_name(client_id)
   }

   fn set_activity(&self, client_id: &str, activity: Option<Value>) -> Result<(), String> {
      if let Some(host) = self.host.as_deref() {
         forward(host, client_id, activity.clone());
      }
      publish(client_id, activity);
      Ok(())
   }
}

/// Starts the local RPC endpoint once per process.
pub fn start() {
   static STARTED: Once = Once::new();
   STARTED.call_once(|| {
      let spawned = std::thread::Builder::new()
         .name("phoenix-rpc".to_owned())
         .spawn(|| {
            let mut attempt = 0;
            loop {
               match Server::bind(Config::default()) {
                  Ok(server) => {
                     let host = transport::next_endpoint(server.endpoint());
                     log::info!("rpc: listening on {}", server.endpoint());
                     if let Some(host) = &host {
                        log::info!("rpc: mirroring activities to {host}");
                     } else {
                        log::warn!(
                           "rpc: no host endpoint after {}, the local profile stays empty",
                           server.endpoint()
                        );
                     }
                     let sink: Arc<dyn Sink> = Arc::new(DesktopSink { host });
                     server.serve(&sink);
                     return;
                  }
                  Err(err) => {
                     attempt += 1;
                     if attempt == 1 {
                        log::info!("rpc: {err}, retrying");
                     }
                     if attempt >= BIND_ATTEMPTS {
                        log::warn!("rpc: {err}, local apps cannot set rich presence");
                        return;
                     }
                     std::thread::sleep(BIND_RETRY);
                  }
               }
            }
         });
      if let Err(err) = spawned {
         log::warn!("rpc: could not start the server thread: {err}");
         // No thread will accept, so give the name back.
         transport::release_prebound();
      }
   });
}

/// The activities of every connected RPC application, by its id.
static ACTIVITIES: Mutex<BTreeMap<String, Value>> = Mutex::new(BTreeMap::new());

/// The latest activity per application waiting for the mirror worker. A
/// `None` value is a clear, and an absent key means nothing is queued.
static PENDING: Mutex<BTreeMap<String, Option<Value>>> = Mutex::new(BTreeMap::new());
static WAKE: Condvar = Condvar::new();
static WORKER: Once = Once::new();

fn forward(host: &str, client_id: &str, activity: Option<Value>) {
   PENDING
      .lock()
      .unwrap_or_else(PoisonError::into_inner)
      .insert(client_id.to_owned(), activity);
   WAKE.notify_one();

   let host = host.to_owned();
   WORKER.call_once(move || {
      let spawned = std::thread::Builder::new()
         .name("phoenix-rpc-host".to_owned())
         .spawn(move || serve(&host));
      if let Err(err) = spawned {
         log::warn!("rpc: could not start the mirror thread: {err}");
      }
   });
}

/// Sends the newest activity of each application to Phoenix's endpoint.
/// Updates coalesce per id, so a stalled host cannot queue stale activity.
fn serve(host: &str) {
   let mut clients: BTreeMap<String, Client> = BTreeMap::new();
   let mut backoff = Duration::from_millis(250);
   loop {
      let batch = {
         let mut pending = PENDING.lock().unwrap_or_else(PoisonError::into_inner);
         while pending.is_empty() {
            pending = WAKE
               .wait(pending)
               .unwrap_or_else(PoisonError::into_inner);
         }
         std::mem::take(&mut *pending)
      };
      let mut failed = false;
      for (client_id, activity) in batch {
         let clear = activity.is_none();
         let args = serde_json::json!({
            "pid": std::process::id(),
            "activity": activity,
         });
         let mut delivered = false;
         for _ in 0..2 {
            if !clients.contains_key(&client_id)
               && let Some(client) = connect_host(host, &client_id)
            {
               clients.insert(client_id.clone(), client);
            }
            let accepted = clients
               .get_mut(&client_id)
               .is_some_and(|active| active.command("SET_ACTIVITY", &args).is_ok());
            if accepted {
               delivered = true;
               break;
            }
            log::debug!("rpc: the host dropped {client_id}'s activity");
            clients.remove(&client_id);
         }
         if delivered {
            // Phoenix applied it, so the next presence carries its asset ids.
            gateway_send::refresh_presence();
         }
         if clear {
            clients.remove(&client_id);
         } else if !delivered {
            failed = true;
            PENDING
               .lock()
               .unwrap_or_else(PoisonError::into_inner)
               .entry(client_id)
               .or_insert(activity);
         }
      }
      if failed {
         std::thread::sleep(backoff);
         backoff = (backoff * 2).min(Duration::from_secs(5));
      } else {
         backoff = Duration::from_millis(250);
      }
   }
}

/// A host connection that belongs to this process. The endpoint name alone
/// does not prove ownership, so the peer process id is checked first.
fn connect_host(host: &str, client_id: &str) -> Option<Client> {
   let mut client = match Client::connect(host) {
      Ok(client) => client,
      Err(err) => {
         log::debug!("rpc: cannot reach the host at {host}: {err}");
         return None;
      }
   };
   match client.peer_pid() {
      Ok(pid) if pid == std::process::id() => {},
      Ok(pid) => {
         log::debug!("rpc: {host} belongs to process {pid}, not mirroring to it");
         return None;
      }
      Err(err) => {
         log::debug!("rpc: cannot identify the host at {host}: {err}");
         return None;
      }
   }
   client.set_reply_timeout(HOST_REPLY_TIMEOUT);
   match client.handshake(client_id) {
      Ok(ready) if ready.get("evt").and_then(Value::as_str) == Some("READY") => Some(client),
      Ok(_) => {
         log::debug!("rpc: {host} did not answer the handshake with READY");
         None
      }
      Err(err) => {
         log::debug!("rpc: the host refused {client_id}: {err}");
         None
      }
   }
}

fn publish(client_id: &str, activity: Option<Value>) {
   let list = {
      let mut activities = ACTIVITIES
         .lock()
         .unwrap_or_else(PoisonError::into_inner);
      match activity {
         Some(activity) => {
            activities.insert(client_id.to_owned(), activity);
         }
         None => {
            activities.remove(client_id);
         }
      }
      if activities.is_empty() {
         None
      } else {
         Some(Value::Array(activities.values().cloned().collect()))
      }
   };
   gateway_send::set_presence_activities(list);
}

#[derive(serde::Deserialize)]
struct Me {
   id:            String,
   username:      String,
   #[serde(default)]
   discriminator: String,
   #[serde(default)]
   avatar:        Option<String>,
}

/// Phoenix's signed-in user, which Discord's RPC hands a client in `READY`.
/// Without a session the handshake is refused, as Discord's client would not
/// be signed in either.
fn self_user() -> Option<ReadyUser> {
   let response = discord::send("GET", "/users/@me", Vec::new(), Vec::new()).ok()?;
   if !(200..300).contains(&response.status) {
      return None;
   }
   let me: Me = serde_json::from_slice(&response.body).ok()?;
   Some(ReadyUser {
      id: me.id,
      username: me.username,
      discriminator: me.discriminator,
      avatar: me.avatar,
   })
}

static NAMES: Mutex<BTreeMap<String, String>> = Mutex::new(BTreeMap::new());

/// The application's name, which Discord's own RPC takes from the API so the
/// presence reads "Playing <name>" rather than the numeric id.
fn application_name(client_id: &str) -> Option<String> {
   if let Some(name) = NAMES
      .lock()
      .unwrap_or_else(PoisonError::into_inner)
      .get(client_id)
   {
      return Some(name.clone());
   }
   // Only a real name is cached: a lookup that failed can succeed next time,
   // and caching the failure would pin the numeric id on this application.
   let name = fetch_application_name(client_id)?;
   let mut names = NAMES.lock().unwrap_or_else(PoisonError::into_inner);
   if names.len() >= NAMES_KEPT
      && let Some(oldest) = names.keys().next().cloned()
   {
      names.remove(&oldest);
   }
   names.insert(client_id.to_owned(), name.clone());
   drop(names);
   Some(name)
}

#[derive(serde::Deserialize)]
struct Application {
   name: String,
}

fn fetch_application_name(client_id: &str) -> Option<String> {
   let path = format!("/applications/{client_id}/rpc");
   let response = discord::send("GET", &path, Vec::new(), Vec::new()).ok()?;
   if !(200..300).contains(&response.status) {
      return None;
   }
   serde_json::from_slice::<Application>(&response.body)
      .ok()
      .map(|application| application.name)
}
