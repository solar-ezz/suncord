//! Wasm component plugins, run by wasmtime beside the `QuickJS` engine.
//!
//! - Each plugin owns a `Store` behind a mutex. Blocking hooks (gateway
//!   rewrites, send interceptors) take the lock and call into the guest on the
//!   caller's thread, since a hop to another thread costs up to 1.8 ms on
//!   phones against 2.4 µs for a direct call.
//! - A worker thread per plugin drives async exports (`init`, after-hooks,
//!   button presses) while they wait on the host, and gives the store up when a
//!   blocking hook asks for it. Pending guest tasks survive that.
//! - A trap leaves the guest's memory in an unknown state, so the store is
//!   dropped, which unregisters everything it held, and the plugin restarts
//!   after a backoff.
//! - Grants are the WIT interfaces the component imports.

pub mod actions;
pub mod appearance;
mod bindings;
pub mod decorations;
pub mod endpoint;
pub mod entities;
pub mod imports;
pub mod json;
pub mod pages;
pub mod picks;
pub mod regex;
pub mod tabs;

use std::{
   collections::{
      BTreeMap,
      BTreeSet,
   },
   fmt::Write,
   path::{
      Path,
      PathBuf,
   },
   pin::{
      Pin,
      pin,
   },
   sync::{
      Arc,
      Mutex,
      MutexGuard,
      OnceLock,
      PoisonError,
      atomic::{
         AtomicBool,
         AtomicU32,
         AtomicU64,
         AtomicUsize,
         Ordering,
      },
   },
   task::{
      Context,
      Poll,
      Waker,
   },
   thread,
   time::{
      Duration,
      Instant,
   },
};

use futures::{
   FutureExt,
   StreamExt,
   channel::mpsc as async_mpsc,
};
use sha2::Digest;
use wasmtime::{
   Config,
   Engine,
   Store,
   UpdateDeadline,
   component::{
      Component,
      HasSelf,
      Linker,
      ResourceTable,
      types::ComponentItem,
   },
};

use crate::{
   Chosen,
   Header,
   PluginInfo,
   PluginState,
   Setting,
   permissions::{
      Permission,
      Permissions,
   },
};

/// Ids the wasm host hands out for registries it shares with the JS engine
/// carry this bit, so callers route them without a lookup.
pub const OWNED: u64 = 1 << 63;

/// How long a blocking hook waits for a plugin busy with async work.
const LOCK_WAIT: Duration = Duration::from_millis(2);

/// Epoch ticks a blocking call may run, one tick per [`TICK`]. Ticks count
/// wall time, so time the OS keeps the thread paused counts too. A 10 ms
/// budget killed a healthy plugin on a Windows VM while others compiled, and
/// hooks measured at most 0.87 ms on the Fold.
const BLOCKING_TICKS: u64 = 100;
/// A blocking call longer than this is logged, well before it is killed.
const BLOCKING_SLOW: Duration = Duration::from_millis(10);
const TICK: Duration = Duration::from_millis(1);
/// The tick while only async work runs, which yields once per tick.
const ASYNC_TICK: Duration = Duration::from_millis(10);
/// Yields this close together mean the guest ran in between without waiting
/// on the host.
const ASYNC_GAP: Duration = Duration::from_millis(30);
/// How long async guest code may run without waiting on the host.
const ASYNC_BUDGET: Duration = Duration::from_secs(5);
/// Callbacks queued for a plugin's worker before more are dropped.
const QUEUED: usize = 256;
/// Callbacks a plugin may have running at once, waiting on the host.
const IN_FLIGHT: usize = 64;

/// Restarts after a trap, in order. A plugin that traps once more stays off.
const BACKOFF: [Duration; 3] = [
   Duration::from_secs(1),
   Duration::from_secs(5),
   Duration::from_secs(30),
];

#[derive(Debug, flub::Error)]
pub enum WasmError {
   #[error("{name}: not a component wasmtime can compile: {message}")]
   Compile { name: String, message: String },
   #[error("{name}: imports {import}, which no grant provides")]
   UnknownImport { name: String, import: String },
   #[error("{name}: the sunbird:manifest section is missing or not JSON")]
   Manifest { name: String },
   #[error("{name}: needs Sunbird {min} or newer")]
   TooOld { name: String, min: String },
   /// The plugin imports a function or type this host lacks. The WIT only
   /// grows, so the plugin was built for a newer Sunbird.
   #[error("{name}: needs a newer Sunbird ({detail})")]
   Outdated { name: String, detail: String },
   #[error("{name}: {message}")]
   Start { name: String, message: String },
   #[error("the wasm host is not running")]
   NotStarted,
}

/// The `sunbird:manifest` custom section `sunbird_sdk::plugin!` writes.
#[derive(Clone, Debug, Default, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct Manifest {
   description: Option<String>,
   version:     Option<String>,
   author:      Option<String>,
   #[serde(default)]
   enabled:     Option<bool>,
   min_sunbird: Option<String>,
}

/// One interface a plugin may import, and the grant that allows it.
const GRANTED: [(&str, Option<Permission>); 21] = [
   ("types", None),
   ("entities", None),
   ("host", None),
   ("log", None),
   ("storage", None),
   ("settings", None),
   ("ui", None),
   ("tweaks", None),
   ("appearance", None),
   ("commands", None),
   ("regex", None),
   ("json", None),
   ("gateway", Some(Permission::Gateway)),
   ("stores", Some(Permission::Gateway)),
   ("rewrite", Some(Permission::Rewrite)),
   ("discord", Some(Permission::DiscordRead)),
   ("discord-write", Some(Permission::DiscordWrite)),
   ("http", Some(Permission::Http)),
   ("messages", Some(Permission::Messages)),
   ("lifecycle", None),
   ("settings-handler", None),
];

/// What a guest's store holds: the host side of every resource it created.
pub struct Guest {
   plugin:   Arc<Shared>,
   /// This store's id, which registrations carry so a callback never reaches
   /// the store that replaced it.
   store:    u64,
   table:    ResourceTable,
   /// What each held switch holds, by setting key.
   holds:    BTreeMap<String, imports::Held>,
   blocking: bool,
   /// When the guest last hit its deadline, and how long it has run since it
   /// last waited on the host.
   slice:    Instant,
   busy:     Duration,
}

static STORES: AtomicU64 = AtomicU64::new(1);

/// A plugin's state that outlives its store across restarts.
pub struct Shared {
   name:        String,
   permissions: Arc<Permissions>,
   specs:       Mutex<Vec<bindings::sunbird::plugin::settings::Spec>>,
   chosen:      Mutex<BTreeMap<String, Chosen>>,
   storage:     PathBuf,
   /// Blocking callers waiting for the worker to give the store up.
   wanted:      AtomicUsize,
}

/// The handler interfaces a plugin exports. Only `lifecycle` is required,
/// the rest come with the grants whose worlds export them.
pub struct Exports {
   lifecycle:     handlers::lifecycle::Guest,
   settings:      Option<handlers::settings_handler::Guest>,
   ui:            Option<handlers::ui_handler::Guest>,
   gateway:       Option<handlers::gateway_handler::Guest>,
   rewrite:       Option<handlers::rewrite_handler::Guest>,
   discord:       Option<handlers::discord_handler::Guest>,
   discord_write: Option<handlers::discord_write_handler::Guest>,
   messages:      Option<handlers::messages_handler::Guest>,
}

use bindings::exports::sunbird::plugin as handlers;

impl Exports {
   fn load(
      store: &mut Store<Guest>,
      pre: &wasmtime::component::InstancePre<Guest>,
      instance: &wasmtime::component::Instance,
   ) -> wasmtime::Result<Self> {
      macro_rules! optional {
         ($interface:ident) => {
            handlers::$interface::GuestIndices::new(pre)
               .ok()
               .map(|indices| indices.load(&mut *store, instance))
               .transpose()?
         };
      }
      Ok(Self {
         lifecycle:     handlers::lifecycle::GuestIndices::new(pre)?.load(&mut *store, instance)?,
         settings:      optional!(settings_handler),
         ui:            optional!(ui_handler),
         gateway:       optional!(gateway_handler),
         rewrite:       optional!(rewrite_handler),
         discord:       optional!(discord_handler),
         discord_write: optional!(discord_write_handler),
         messages:      optional!(messages_handler),
      })
   }
}

struct Live {
   store:    Store<Guest>,
   instance: Arc<Exports>,
}

/// Work the worker runs inside `run_concurrent`.
type Job = Box<
   dyn for<'a> FnOnce(
         &'a wasmtime::component::Accessor<Guest>,
         Arc<Exports>,
      ) -> Pin<Box<dyn Future<Output = wasmtime::Result<()>> + Send + 'a>>
      + Send,
>;

/// Why the worker left `run_concurrent`.
enum Woke {
   Job(u64, Job),
   /// Every task ended.
   Idle,
   /// A blocking hook wants the store.
   Nudged,
   /// The plugin stopped, or its `init` failed.
   Closed,
}

struct Plugin {
   shared:     Arc<Shared>,
   bytes:      Arc<[u8]>,
   header:     Header,
   live:       Mutex<Option<Live>>,
   jobs:       Mutex<Option<async_mpsc::Sender<(u64, Job)>>>,
   /// Wakes the worker out of `run_concurrent` so a blocking hook can lock.
   nudge:      Mutex<Option<async_mpsc::UnboundedSender<()>>>,
   traps:      AtomicU32,
   enabled:    AtomicBool,
   failed:     Mutex<Option<String>>,
   /// The store whose `init` refused and why, which the worker turns into the
   /// failed state once it lets go of the store.
   refused:    Mutex<Option<(u64, String)>>,
   /// Bumped on every stop and start, so a restart scheduled before one of
   /// them never boots.
   generation: AtomicU64,
   /// The id of the store that runs now.
   current:    AtomicU64,
}

pub struct Host {
   engine:   Engine,
   linker:   Linker<Guest>,
   plugins:  Mutex<BTreeMap<String, Arc<Plugin>>>,
   /// The components the patcher bundled, which a Discord update carries over.
   bundled:  Mutex<BTreeMap<String, Arc<[u8]>>>,
   /// Blocking calls in flight, which the ticker advances the epoch for every
   /// [`TICK`].
   blocking: AtomicUsize,
   /// Workers running guest tasks, which the ticker advances the epoch for
   /// every [`ASYNC_TICK`].
   running:  AtomicUsize,
   /// Blocking callers waiting out their deadline, woken every tick.
   waiting:  Mutex<Vec<Waker>>,
   ticker:   thread::Thread,
   cache:    PathBuf,
}

static HOST: OnceLock<Host> = OnceLock::new();

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
   mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[must_use]
pub fn host() -> Option<&'static Host> {
   HOST.get()
}

/// Starts the engine. Plugins load afterwards through [`Host::load`].
pub fn start(home: &Path) -> Result<&'static Host, WasmError> {
   if let Some(host) = HOST.get() {
      return Ok(host);
   }
   let mut config = Config::new();
   config
      .wasm_component_model_async(true)
      .concurrency_support(true)
      .epoch_interruption(true)
      .max_wasm_stack(256 << 10)
      .memory_reservation(128 << 20);
   // iOS forbids writable executable pages, so it runs Pulley bytecode
   // there, without the signal handlers native code traps through.
   let pulley = if cfg!(target_pointer_width = "32") {
      Some("pulley32")
   } else if cfg!(target_os = "ios") {
      config.signals_based_traps(false);
      Some("pulley64")
   } else {
      None
   };
   if let Some(pulley) = pulley {
      config.target(pulley).map_err(|err| {
         WasmError::Start {
            name:    "engine".to_owned(),
            message: err.to_string(),
         }
      })?;
   }
   let engine = Engine::new(&config).map_err(|err| {
      WasmError::Start {
         name:    "engine".to_owned(),
         message: err.to_string(),
      }
   })?;
   let mut linker = Linker::new(&engine);
   bindings::Plugin::add_to_linker::<Guest, HasSelf<Guest>>(&mut linker, |guest| guest).map_err(
      |err| {
         WasmError::Start {
            name:    "linker".to_owned(),
            message: err.to_string(),
         }
      },
   )?;
   let cache = home.join("cache").join("wasm").join(format!(
      "{:016x}",
      hash(&engine.precompile_compatibility_hash())
   ));
   let ticker = thread::Builder::new()
      .name("sunbird-wasm-epoch".to_owned())
      .spawn(tick)
      .map_err(|err| {
         WasmError::Start {
            name:    "epoch thread".to_owned(),
            message: err.to_string(),
         }
      })?;
   let host = HOST.get_or_init(|| {
      Host {
         engine,
         linker,
         plugins: Mutex::new(BTreeMap::new()),
         bundled: Mutex::new(BTreeMap::new()),
         blocking: AtomicUsize::new(0),
         running: AtomicUsize::new(0),
         waiting: Mutex::new(Vec::new()),
         ticker: ticker.thread().clone(),
         cache,
      }
   });
   ticker.thread().unpark();
   Ok(host)
}

/// Advances the epoch while guest code runs, once [`HOST`] is set.
fn tick() {
   let host = loop {
      match HOST.get() {
         Some(host) => break host,
         None => thread::park(),
      }
   };
   loop {
      let tick = if host.blocking.load(Ordering::Acquire) > 0 {
         TICK
      } else if host.running.load(Ordering::Acquire) > 0 {
         ASYNC_TICK
      } else {
         thread::park();
         continue;
      };
      thread::park_timeout(tick);
      host.engine.increment_epoch();
      for waker in lock(&host.waiting).drain(..) {
         waker.wake();
      }
   }
}

/// Resolves once `at` passes, polled again on every tick.
struct Deadline {
   host: &'static Host,
   at:   Instant,
}

impl Future for Deadline {
   type Output = ();

   fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
      if Instant::now() >= self.at {
         return Poll::Ready(());
      }
      lock(&self.host.waiting).push(cx.waker().clone());
      Poll::Pending
   }
}

fn hash(value: &impl std::hash::Hash) -> u64 {
   use std::hash::{
      BuildHasher,
      BuildHasherDefault,
      DefaultHasher,
   };
   BuildHasherDefault::<DefaultHasher>::default().hash_one(value)
}

impl Host {
   /// Counts a thread into `counter` and wakes the ticker when it was idle.
   fn count_in(&self, counter: &AtomicUsize) {
      if counter.fetch_add(1, Ordering::AcqRel) == 0 {
         self.ticker.unpark();
      }
   }

   /// Compiles `bytes`, or loads the cached code for them.
   fn compile(&self, name: &str, bytes: &[u8]) -> Result<Component, WasmError> {
      let mut file = sha2::Sha256::digest(bytes)
         .iter()
         .fold(String::new(), |mut file, byte| {
            let _ = write!(file, "{byte:02x}");
            file
         });
      file.push_str(".cwasm");
      let cached = self.cache.join(file);
      // SAFETY: the cache directory is keyed by this engine's compatibility
      // hash and only this process writes `.cwasm` files into it.
      if let Ok(component) = unsafe { Component::deserialize_file(&self.engine, &cached) } {
         return Ok(component);
      }
      let started = Instant::now();
      let component = Component::new(&self.engine, bytes).map_err(|err| {
         WasmError::Compile {
            name:    name.to_owned(),
            message: format!("{err:#}"),
         }
      })?;
      log::info!("wasm: compiled {name} in {:?}", started.elapsed());
      if let Ok(code) = component.serialize()
         && std::fs::create_dir_all(&self.cache).is_ok()
         && let Err(err) = crate::atomic_file::replace(&cached, &code)
      {
         log::warn!("wasm: could not cache {name}: {err}");
      }
      Ok(component)
   }

   /// The grants `component` asks for by importing their interfaces.
   fn grants(&self, name: &str, component: &Component) -> Result<BTreeSet<Permission>, WasmError> {
      let mut grants = BTreeSet::new();
      for (import, item) in component.component_type().imports(&self.engine) {
         if !matches!(item.ty, ComponentItem::ComponentInstance(_)) {
            continue;
         }
         let interface = import
            .strip_prefix("sunbird:plugin/")
            .and_then(|rest| rest.split('@').next());
         let Some((_, grant)) =
            interface.and_then(|interface| GRANTED.iter().find(|(known, _)| *known == interface))
         else {
            return Err(WasmError::UnknownImport {
               name:   name.to_owned(),
               import: import.to_owned(),
            });
         };
         grants.extend(*grant);
      }
      Ok(grants)
   }

   /// What `bytes` would load as plugin `name`: its manifest, code and grants,
   /// or why this host can't run it.
   pub fn check(
      &self,
      name: &str,
      bytes: &[u8],
   ) -> Result<(Manifest, Component, BTreeSet<Permission>), WasmError> {
      let manifest = manifest(bytes).ok_or_else(|| {
         WasmError::Manifest {
            name: name.to_owned(),
         }
      })?;
      if let Some(min) = &manifest.min_sunbird
         && crate::update::outdated(min)
      {
         return Err(WasmError::TooOld {
            name: name.to_owned(),
            min:  min.clone(),
         });
      }
      let component = self.compile(name, bytes)?;
      let grants = self.grants(name, &component)?;
      let pre = self.linker.instantiate_pre(&component).map_err(|err| {
         WasmError::Outdated {
            name:   name.to_owned(),
            detail: err.to_string(),
         }
      })?;
      if let Err(err) = handlers::lifecycle::GuestIndices::new(&pre) {
         return Err(WasmError::Start {
            name:    name.to_owned(),
            message: format!("{err:#}"),
         });
      }
      Ok((manifest, component, grants))
   }

   /// Loads or replaces the plugin `name` from `bytes`, starting it when the
   /// user has it on.
   pub fn load(
      &'static self,
      name: &str,
      bytes: Vec<u8>,
      choices: Choices,
   ) -> Result<(), WasmError> {
      let (manifest, component, grants) = self.check(name, &bytes)?;
      let header = Header {
         description: manifest.description,
         version:     manifest.version,
         author:      manifest.author,
         default_off: manifest.enabled == Some(false),
         min_sunbird: manifest.min_sunbird,
      };
      let old = lock(&self.plugins).remove(name);
      if let Some(old) = old {
         old.stop();
      }
      let Choices { enabled, chosen } = choices;
      let on = enabled.unwrap_or(!header.default_off);
      let state = crate::state().ok_or(WasmError::NotStarted)?;
      let plugin = Arc::new(Plugin {
         shared: Arc::new(Shared {
            name:        name.to_owned(),
            permissions: Arc::new(Permissions::Declared(grants)),
            specs:       Mutex::new(Vec::new()),
            chosen:      Mutex::new(chosen),
            storage:     state.storage_path(name),
            wanted:      AtomicUsize::new(0),
         }),
         bytes: bytes.into(),
         header,
         live: Mutex::new(None),
         jobs: Mutex::new(None),
         nudge: Mutex::new(None),
         traps: AtomicU32::new(0),
         enabled: AtomicBool::new(on),
         failed: Mutex::new(None),
         refused: Mutex::new(None),
         generation: AtomicU64::new(0),
         current: AtomicU64::new(0),
      });
      lock(&self.plugins).insert(name.to_owned(), Arc::clone(&plugin));
      if on {
         self.boot(&plugin, &component, 0);
      }
      Ok(())
   }

   /// Starts a store for `plugin` unless it stopped or started again since
   /// `generation`.
   fn boot(&'static self, plugin: &Arc<Plugin>, component: &Component, generation: u64) {
      let guest = Guest {
         plugin:   Arc::clone(&plugin.shared),
         store:    STORES.fetch_add(1, Ordering::Relaxed),
         table:    ResourceTable::new(),
         holds:    BTreeMap::new(),
         blocking: false,
         slice:    Instant::now(),
         busy:     Duration::ZERO,
      };
      let id = guest.store;
      let mut store = Store::new(&self.engine, guest);
      store.epoch_deadline_callback(|mut state| {
         let guest = state.data_mut();
         if guest.blocking {
            wasmtime::bail!("a blocking hook ran past {BLOCKING_TICKS} ticks");
         }
         let now = Instant::now();
         let gap = now.duration_since(guest.slice);
         guest.busy = if gap <= ASYNC_GAP {
            guest.busy + gap
         } else {
            Duration::ZERO
         };
         guest.slice = now;
         if guest.busy > ASYNC_BUDGET {
            wasmtime::bail!("ran {ASYNC_BUDGET:?} without waiting on the host");
         }
         Ok(UpdateDeadline::Yield(1))
      });
      // A yield outside `run_concurrent` is never resumed, and instantiating
      // runs outside it, so the yielding deadline starts after.
      store.set_epoch_deadline(u64::MAX / 2);
      let instance = self.linker.instantiate_pre(component).and_then(|pre| {
         let instance = futures::executor::block_on(pre.instantiate_async(&mut store))?;
         Exports::load(&mut store, &pre, &instance)
      });
      store.set_epoch_deadline(1);
      let instance = match instance {
         Ok(instance) => Arc::new(instance),
         Err(err) => {
            plugin.fail(format!("{err:#}"));
            return;
         },
      };
      let mut live = lock(&plugin.live);
      if plugin.generation.load(Ordering::Acquire) != generation
         || !plugin.enabled.load(Ordering::Acquire)
      {
         return;
      }
      *live = Some(Live { store, instance });
      plugin.current.store(id, Ordering::Release);
      drop(live);
      *lock(&plugin.failed) = None;
      *lock(&plugin.refused) = None;
      if let Err(err) = self.spawn_worker(plugin, id) {
         plugin.fail(format!("no worker thread: {err}"));
         return;
      }
      let refusing = Arc::clone(plugin);
      plugin.run(
         id,
         Box::new(move |accessor, instance| {
            Box::pin(async move {
               let started = instance.lifecycle.call_init(accessor).await?;
               if let Err(message) = started {
                  *lock(&refusing.refused) = Some((id, message));
               }
               Ok(())
            })
         }),
      );
   }

   fn spawn_worker(&'static self, plugin: &Arc<Plugin>, id: u64) -> std::io::Result<()> {
      let (jobs, mut queue) = async_mpsc::channel::<(u64, Job)>(QUEUED);
      let (nudge, mut nudged) = async_mpsc::unbounded::<()>();
      let worker = Arc::clone(plugin);
      let spawned = thread::Builder::new()
         .name(format!("sunbird-wasm-{}", plugin.shared.name))
         .spawn(move || {
            let plugin = worker;
            let mut pending = 0usize;
            let (done, mut finished) = async_mpsc::unbounded::<()>();
            loop {
               if pending == 0 {
                  let Some((id, job)) = futures::executor::block_on(queue.next()) else {
                     return;
                  };
                  if plugin.spawn_job(id, job, &done) {
                     pending += 1;
                  }
                  continue;
               }
               while plugin.shared.wanted.load(Ordering::Acquire) > 0 {
                  thread::yield_now();
               }
               let mut live = lock(&plugin.live);
               let Some(Live { store, .. }) = live.as_mut() else {
                  return;
               };
               self.count_in(&self.running);
               let outcome = futures::executor::block_on(store.run_concurrent(async |_| {
                  let mut ended = 0;
                  let woke = loop {
                     let event = if pending - ended < IN_FLIGHT {
                        futures::select! {
                           job = queue.next() => job.map(|(id, job)| Some(Woke::Job(id, job))),
                           end = finished.next() => end.map(|()| None),
                           nudge = nudged.next() => nudge.map(|()| Some(Woke::Nudged)),
                        }
                     } else {
                        futures::select! {
                           end = finished.next() => end.map(|()| None),
                           nudge = nudged.next() => nudge.map(|()| Some(Woke::Nudged)),
                        }
                     };
                     match event {
                        None => break Woke::Closed,
                        Some(Some(woke)) => break woke,
                        Some(None) => {
                           ended += 1;
                           if lock(&plugin.refused).as_ref().is_some_and(|(by, _)| *by == id) {
                              break Woke::Closed;
                           }
                           if ended == pending {
                              break Woke::Idle;
                           }
                        },
                     }
                  };
                  (woke, ended)
               }));
               self.running.fetch_sub(1, Ordering::AcqRel);
               drop(live);
               let woke = match outcome {
                  Ok((woke, ended)) => {
                     pending -= ended;
                     woke
                  },
                  Err(err) => {
                     self.trapped(&plugin, &err);
                     return;
                  },
               };
               let refused = {
                  let mut refused = lock(&plugin.refused);
                  refused
                     .as_ref()
                     .is_some_and(|(by, _)| *by == id)
                     .then(|| refused.take())
                     .flatten()
               };
               if let Some((_, message)) = refused {
                  plugin.fail_store(id, format!("init: {message}"));
                  return;
               }
               match woke {
                  Woke::Job(id, job) => {
                     if plugin.spawn_job(id, job, &done) {
                        pending += 1;
                     }
                  },
                  Woke::Idle | Woke::Nudged => {},
                  Woke::Closed => return,
               }
            }
         });
      spawned?;
      *lock(&plugin.jobs) = Some(jobs);
      *lock(&plugin.nudge) = Some(nudge);
      Ok(())
   }

   fn trapped(&'static self, plugin: &Arc<Plugin>, err: &wasmtime::Error) {
      let name = plugin.shared.name.clone();
      plugin.stop();
      let generation = plugin.generation.load(Ordering::Acquire);
      let traps = plugin.traps.fetch_add(1, Ordering::AcqRel);
      let Some(wait) = BACKOFF.get(traps as usize).copied() else {
         plugin.fail(format!("trapped {} times, last: {err:#}", traps + 1));
         log::error!(
            "[{name}] turned off after trapping {} times: {err:#}",
            traps + 1
         );
         return;
      };
      log::error!("[{name}] trapped, restarting in {wait:?}: {err:#}");
      let restarting = Arc::clone(plugin);
      let restart = thread::Builder::new()
         .name(format!("sunbird-wasm-restart-{name}"))
         .spawn(move || {
            thread::sleep(wait);
            if restarting.generation.load(Ordering::Acquire) != generation {
               return;
            }
            match self.compile(&name, &restarting.bytes) {
               Ok(component) => self.boot(&restarting, &component, generation),
               Err(err) => restarting.fail(err.to_string()),
            }
         });
      if let Err(err) = restart {
         plugin.fail(format!("could not schedule a restart: {err}"));
      }
   }

   /// Runs `call` on the caller's thread against the store `id` of `plugin`,
   /// within [`BLOCKING_TICKS`], waits on the host included. `None` when that
   /// store is gone, busy past [`LOCK_WAIT`], or trapped.
   fn blocking<R>(
      &'static self,
      plugin: &Arc<Plugin>,
      id: u64,
      call: impl AsyncFnOnce(&wasmtime::component::Accessor<Guest>, &Exports) -> wasmtime::Result<R>,
   ) -> Option<R> {
      let mut live = plugin.take_store()?;
      let Live { store, instance } = live.as_mut()?;
      if store.data().store != id {
         return None;
      }
      let instance = Arc::clone(instance);
      // A yield would just be resumed here, so the deadline traps instead.
      store.data_mut().blocking = true;
      store.set_epoch_deadline(BLOCKING_TICKS);
      self.count_in(&self.blocking);
      let started = Instant::now();
      let budget = Deadline {
         host: self,
         at:   started + TICK * u32::try_from(BLOCKING_TICKS).unwrap_or(u32::MAX),
      };
      let outcome = futures::executor::block_on(store.run_concurrent(async |accessor| {
         let mut call = pin!(call(accessor, &instance).fuse());
         let mut budget = budget.fuse();
         futures::select_biased! {
            outcome = call => outcome.map(Some),
            () = budget => Ok(None),
         }
      }));
      let took = started.elapsed();
      self.blocking.fetch_sub(1, Ordering::AcqRel);
      if took > BLOCKING_SLOW {
         log::warn!("[{}] a blocking hook took {took:?}", plugin.shared.name);
      }
      store.data_mut().blocking = false;
      store.set_epoch_deadline(1);
      drop(live);
      let failed = match outcome {
         Ok(Ok(Some(value))) => return Some(value),
         Ok(Ok(None)) => wasmtime::format_err!("a blocking hook waited past {took:?}"),
         Ok(Err(err)) | Err(err) => err,
      };
      self.trapped(plugin, &failed);
      None
   }

   fn plugin(&self, name: &str) -> Option<Arc<Plugin>> {
      lock(&self.plugins).get(name).cloned()
   }

   /// The component the patcher bundled as plugin `name`.
   #[must_use]
   pub fn bundled(&self, name: &str) -> Option<Arc<[u8]>> {
      lock(&self.bundled).get(name).cloned()
   }

   /// The component plugin `name` runs.
   #[must_use]
   pub fn code(&self, name: &str) -> Option<Arc<[u8]>> {
      self.plugin(name).map(|plugin| Arc::clone(&plugin.bytes))
   }

   /// What plugin `name`'s imports grant it.
   #[must_use]
   pub fn permissions(&self, name: &str) -> Option<Arc<Permissions>> {
      self
         .plugin(name)
         .map(|plugin| Arc::clone(&plugin.shared.permissions))
   }

   #[must_use]
   pub fn owns(&self, name: &str) -> bool {
      lock(&self.plugins).contains_key(name)
   }

   #[must_use]
   pub fn plugins(&self) -> Vec<PluginInfo> {
      lock(&self.plugins)
         .values()
         .map(|plugin| plugin.info())
         .collect()
   }

   pub fn set_enabled(&'static self, name: &str, enabled: bool) {
      let Some(plugin) = self.plugin(name) else {
         return;
      };
      if plugin.enabled.swap(enabled, Ordering::AcqRel) == enabled {
         return;
      }
      if enabled {
         plugin.traps.store(0, Ordering::Release);
         let generation = plugin.generation.fetch_add(1, Ordering::AcqRel) + 1;
         match self.compile(name, &plugin.bytes) {
            Ok(component) => self.boot(&plugin, &component, generation),
            Err(err) => plugin.fail(err.to_string()),
         }
      } else {
         plugin.stop();
      }
   }

   /// Loads `bundled` and every `*.wasm` file in `dir`, a file replacing the
   /// bundled plugin of its name, as the user left them in `choices_path`, and
   /// returns the names that started.
   pub fn load_installed(
      &'static self,
      dir: &Path,
      choices_path: &Path,
      bundled: BTreeMap<String, Vec<u8>>,
   ) -> Vec<String> {
      lock(&self.bundled).extend(
         bundled
            .iter()
            .map(|(name, bytes)| (name.clone(), Arc::<[u8]>::from(bytes.as_slice()))),
      );
      let mut found = bundled
         .into_iter()
         .map(|(name, bytes)| (name, Ok(bytes)))
         .collect::<BTreeMap<_, _>>();
      for path in std::fs::read_dir(dir)
         .into_iter()
         .flatten()
         .filter_map(Result::ok)
         .map(|entry| entry.path())
      {
         let Some(name) = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .filter(|_| path.extension().is_some_and(|ext| ext == "wasm"))
         else {
            continue;
         };
         found.insert(name.to_owned(), std::fs::read(&path));
      }
      let mut names = Vec::new();
      for (name, bytes) in found {
         let loaded = bytes
            .map_err(|err| {
               WasmError::Start {
                  name:    name.clone(),
                  message: err.to_string(),
               }
            })
            .and_then(|bytes| self.load(&name, bytes, choices(choices_path, &name)?));
         match loaded {
            Ok(()) => names.push(name),
            Err(err) => log::error!("{err}, loading the other plugins"),
         }
      }
      names
   }

   /// Starts `name` again from its file, with its settings kept.
   pub fn reload(&'static self, name: &str) {
      let Some(plugin) = self.plugin(name) else {
         return;
      };
      if !plugin.enabled.load(Ordering::Acquire) {
         return;
      }
      plugin.stop();
      plugin.traps.store(0, Ordering::Release);
      let generation = plugin.generation.load(Ordering::Acquire);
      match self.compile(name, &plugin.bytes) {
         Ok(component) => self.boot(&plugin, &component, generation),
         Err(err) => plugin.fail(err.to_string()),
      }
   }

   /// Each wasm plugin the user turned on or off against its default.
   #[must_use]
   pub fn toggled(&self) -> (Vec<String>, Vec<String>) {
      let (mut enabled, mut disabled) = (Vec::new(), Vec::new());
      for (name, plugin) in lock(&self.plugins).iter() {
         match (
            plugin.header.default_off,
            plugin.enabled.load(Ordering::Acquire),
         ) {
            (true, true) => enabled.push(name.clone()),
            (false, false) => disabled.push(name.clone()),
            _ => {},
         }
      }
      (enabled, disabled)
   }

   pub fn unload(&self, name: &str) {
      let plugin = lock(&self.plugins).remove(name);
      if let Some(plugin) = plugin {
         plugin.stop();
      }
   }

   pub fn set_setting(&self, name: &str, key: &str, value: Chosen) {
      let Some(plugin) = self.plugin(name) else {
         return;
      };
      lock(&plugin.shared.chosen).insert(key.to_owned(), value.clone());
      let key = key.to_owned();
      plugin.run_current(Box::new(move |accessor, instance| {
         Box::pin(async move {
            accessor.with(|mut access| access.get().sync_holds());
            match instance.settings.as_ref() {
               Some(handler) => {
                  handler
                     .call_on_change(accessor, key, imports::value_of(&value))
                     .await
               },
               None => Ok(()),
            }
         })
      }));
   }

   pub fn press(&self, name: &str, key: &str) {
      let Some(plugin) = self.plugin(name) else {
         return;
      };
      let key = key.to_owned();
      plugin.run_current(Box::new(move |accessor, instance| {
         Box::pin(async move {
            match instance.settings.as_ref() {
               Some(handler) => handler.call_on_press(accessor, key).await,
               None => Ok(()),
            }
         })
      }));
   }

   /// Each running plugin's settings choices, for `plugins.json`.
   #[must_use]
   pub fn chosen(&self) -> BTreeMap<String, BTreeMap<String, Chosen>> {
      lock(&self.plugins)
         .iter()
         .map(|(name, plugin)| (name.clone(), lock(&plugin.shared.chosen).clone()))
         .filter(|(_, chosen)| !chosen.is_empty())
         .collect()
   }
}

impl Plugin {
   /// Locks the store for a blocking call, asking the worker to give it up.
   fn take_store(&self) -> Option<MutexGuard<'_, Option<Live>>> {
      if let Ok(live) = self.live.try_lock() {
         return Some(live);
      }
      self.shared.wanted.fetch_add(1, Ordering::AcqRel);
      if let Some(nudge) = lock(&self.nudge).as_ref() {
         let _ = nudge.unbounded_send(());
      }
      let deadline = Instant::now() + LOCK_WAIT;
      let live = loop {
         if let Ok(live) = self.live.try_lock() {
            break Some(live);
         }
         if Instant::now() >= deadline {
            log::warn!(
               "[{}] busy past {LOCK_WAIT:?}, hook skipped",
               self.shared.name
            );
            break None;
         }
         thread::yield_now();
      };
      self.shared.wanted.fetch_sub(1, Ordering::AcqRel);
      live
   }

   /// Queues async work for the store that runs now.
   fn run_current(&self, job: Job) {
      self.run(self.current.load(Ordering::Acquire), job);
   }

   /// Queues async work for the worker of store `id`.
   fn run(&self, id: u64, job: Job) {
      let sent = match lock(&self.jobs).as_mut() {
         Some(jobs) => jobs.try_send((id, job)),
         None => return,
      };
      if let Err(err) = sent
         && err.is_full()
      {
         log::warn!(
            "[{}] {QUEUED} callbacks queued, dropped one",
            self.shared.name
         );
      }
   }

   /// Starts `job` as a task in store `id`, signalling `done` when it ends.
   fn spawn_job(&self, id: u64, job: Job, done: &async_mpsc::UnboundedSender<()>) -> bool {
      let mut live = lock(&self.live);
      let Some(Live { store, instance }) = live.as_mut() else {
         return false;
      };
      if store.data().store != id {
         return false;
      }
      let instance = Arc::clone(instance);
      let done = done.clone();
      let name = self.shared.name.clone();
      let spawned = store.spawn(
         async move |accessor: &wasmtime::component::Accessor<Guest>| {
            let outcome = job(accessor, instance).await;
            let _ = done.unbounded_send(());
            if let Err(err) = &outcome {
               log::error!("[{name}] {err:#}");
            }
            outcome
         },
      );
      drop(live);
      spawned.is_ok()
   }

   /// Drops the store, which drops every resource and so every registration.
   fn stop(&self) {
      self.generation.fetch_add(1, Ordering::AcqRel);
      *lock(&self.jobs) = None;
      *lock(&self.nudge) = None;
      *lock(&self.live) = None;
   }

   /// [`Self::fail`] if store `id` still runs, so a refusal from a store a
   /// reload replaced never stops its successor.
   fn fail_store(&self, id: u64, message: String) {
      let mut live = lock(&self.live);
      if live.as_ref().is_none_or(|live| live.store.data().store != id) {
         return;
      }
      log::error!("[{}] {message}", self.shared.name);
      *lock(&self.failed) = Some(message);
      self.generation.fetch_add(1, Ordering::AcqRel);
      *lock(&self.jobs) = None;
      *lock(&self.nudge) = None;
      let stopped = live.take();
      drop(live);
      drop(stopped);
   }

   fn fail(&self, message: String) {
      log::error!("[{}] {message}", self.shared.name);
      *lock(&self.failed) = Some(message);
      self.stop();
   }

   fn info(&self) -> PluginInfo {
      let specs = lock(&self.shared.specs).clone();
      let chosen = lock(&self.shared.chosen).clone();
      let failed = lock(&self.failed).clone();
      PluginInfo {
         name:        self.shared.name.clone(),
         state:       match (self.enabled.load(Ordering::Acquire), failed) {
            (false, _) => PluginState::Off,
            (true, Some(error)) => PluginState::Failed(error),
            (true, None) => PluginState::On,
         },
         installed:   true,
         header:      self.header.clone(),
         settings:    specs
            .iter()
            .map(|spec| imports::setting_of(spec, chosen.get(&spec.key)))
            .collect::<Vec<Setting>>(),
         permissions: self.shared.permissions.declared(),
      }
   }
}

/// How the user left a plugin in `plugins.json`.
#[derive(Default)]
pub struct Choices {
   /// `None` when the user never toggled it, so its default applies.
   enabled: Option<bool>,
   chosen:  BTreeMap<String, Chosen>,
}

#[derive(serde::Deserialize)]
struct SavedChoices {
   #[serde(default)]
   disabled: BTreeSet<String>,
   #[serde(default)]
   enabled:  BTreeSet<String>,
   #[serde(default)]
   settings: BTreeMap<String, BTreeMap<String, Chosen>>,
}

/// Plugin `name`'s entry in the choices file the JS engine keeps. A file that
/// exists but can't be read is an error, and one that doesn't parse gets the
/// defaults, as in the JS engine.
pub fn choices(path: &Path, name: &str) -> Result<Choices, WasmError> {
   let bytes = match std::fs::read(path) {
      Ok(bytes) => bytes,
      Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Choices::default()),
      Err(err) => {
         return Err(WasmError::Start {
            name:    name.to_owned(),
            message: format!("{}: {err}", path.display()),
         });
      },
   };
   let Ok(mut saved) = serde_json::from_slice::<SavedChoices>(&bytes) else {
      return Ok(Choices::default());
   };
   let enabled = if saved.disabled.contains(name) {
      Some(false)
   } else if saved.enabled.contains(name) {
      Some(true)
   } else {
      None
   };
   Ok(Choices {
      enabled,
      chosen: saved.settings.remove(name).unwrap_or_default(),
   })
}

/// What a component would be granted as plugin `name`.
///
/// Reads its import names without compiling it. Updates staged for a newer
/// loader may import interfaces this one lacks, which only that loader can
/// judge.
pub fn grants_of(name: &str, bytes: &[u8]) -> Result<Permissions, WasmError> {
   let broken = |err: wasmparser::BinaryReaderError| {
      WasmError::Compile {
         name:    name.to_owned(),
         message: err.to_string(),
      }
   };
   let mut grants = BTreeSet::new();
   for payload in wasmparser::Parser::new(0).parse_all(bytes) {
      let payload = payload.map_err(broken)?;
      let wasmparser::Payload::ComponentImportSection(imports) = payload else {
         continue;
      };
      for import in imports {
         let import = import.map_err(broken)?;
         let interface = import
            .name
            .name
            .strip_prefix("sunbird:plugin/")
            .and_then(|rest| rest.split('@').next());
         if let Some((_, grant)) =
            interface.and_then(|interface| GRANTED.iter().find(|(known, _)| *known == interface))
         {
            grants.extend(*grant);
         }
      }
   }
   Ok(Permissions::Declared(grants))
}

/// The version a component's manifest names.
#[must_use]
pub fn version_of(bytes: &[u8]) -> Option<String> {
   manifest(bytes)?.version
}

/// Reads the `sunbird:manifest` custom section, which the core module carries
/// inside the component.
fn manifest(bytes: &[u8]) -> Option<Manifest> {
   wasmparser::Parser::new(0)
      .parse_all(bytes)
      .find_map(|payload| {
         match payload.ok()? {
            wasmparser::Payload::CustomSection(section) if section.name() == "sunbird:manifest" => {
               Some(section.data())
            },
            _ => None,
         }
      })
      .and_then(|data| serde_json::from_slice(data).ok())
}
