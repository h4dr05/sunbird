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
   path::{
      Path,
      PathBuf,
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
         AtomicUsize,
         Ordering,
      },
      mpsc,
   },
   thread,
   time::{
      Duration,
      Instant,
   },
};

use futures::{
   StreamExt,
   channel::mpsc as async_mpsc,
};
use wasmtime::{
   Config,
   Engine,
   Store,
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

/// Epoch ticks a blocking call may run, one tick per [`TICK`].
const BLOCKING_TICKS: u64 = 10;
const TICK: Duration = Duration::from_millis(1);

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
   #[error("{name}: {message}")]
   Start { name: String, message: String },
   #[error("the wasm host is not running")]
   NotStarted,
}

/// The `sunbird:manifest` custom section `sunbird_sdk::plugin!` writes.
#[derive(Clone, Debug, Default, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
struct Manifest {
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
   plugin: Arc<Shared>,
   table:  ResourceTable,
   /// What each held switch holds, by setting key.
   holds:  BTreeMap<String, imports::Held>,
}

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
      )
         -> std::pin::Pin<Box<dyn Future<Output = wasmtime::Result<()>> + Send + 'a>>
      + Send,
>;

struct Plugin {
   shared:  Arc<Shared>,
   bytes:   Arc<[u8]>,
   header:  Header,
   live:    Mutex<Option<Live>>,
   jobs:    Mutex<Option<async_mpsc::UnboundedSender<Job>>>,
   /// Wakes the worker out of `run_concurrent` so a blocking hook can lock.
   nudge:   Mutex<Option<async_mpsc::UnboundedSender<()>>>,
   traps:   AtomicU32,
   enabled: AtomicBool,
   failed:  Mutex<Option<String>>,
}

pub struct Host {
   engine:   Engine,
   linker:   Linker<Guest>,
   plugins:  Mutex<BTreeMap<String, Arc<Plugin>>>,
   /// The components the patcher bundled, which a Discord update carries over.
   bundled:  Mutex<BTreeMap<String, Arc<[u8]>>>,
   /// Blocking calls in flight, which the ticker thread advances the epoch for.
   blocking: AtomicUsize,
   ticker:   Mutex<Option<thread::Thread>>,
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
   let host = HOST.get_or_init(|| {
      Host {
         engine,
         linker,
         plugins: Mutex::new(BTreeMap::new()),
         bundled: Mutex::new(BTreeMap::new()),
         blocking: AtomicUsize::new(0),
         ticker: Mutex::new(None),
         cache,
      }
   });
   host.spawn_ticker();
   Ok(host)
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
   fn spawn_ticker(&'static self) {
      let ticker = thread::Builder::new()
         .name("sunbird-wasm-epoch".to_owned())
         .spawn(move || {
            loop {
               if self.blocking.load(Ordering::Acquire) == 0 {
                  thread::park();
                  continue;
               }
               thread::sleep(TICK);
               self.engine.increment_epoch();
            }
         });
      match ticker {
         Ok(handle) => *lock(&self.ticker) = Some(handle.thread().clone()),
         Err(err) => log::error!("wasm: no epoch thread, blocking hooks run unbounded: {err}"),
      }
   }

   /// Compiles `bytes`, or loads the cached code for them.
   fn compile(&self, name: &str, bytes: &[u8]) -> Result<Component, WasmError> {
      let cached = self
         .cache
         .join(format!("{:08x}.cwasm", crc32fast::hash(bytes)));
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

   /// Loads or replaces the plugin `name` from `bytes`, starting it when the
   /// user has it on.
   pub fn load(
      &'static self,
      name: &str,
      bytes: Vec<u8>,
      choices: Choices,
   ) -> Result<(), WasmError> {
      let manifest = manifest(&bytes).ok_or_else(|| {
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
      let component = self.compile(name, &bytes)?;
      let grants = self.grants(name, &component)?;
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
      });
      lock(&self.plugins).insert(name.to_owned(), Arc::clone(&plugin));
      if on {
         self.boot(&plugin, &component);
      }
      Ok(())
   }

   fn boot(&'static self, plugin: &Arc<Plugin>, component: &Component) {
      let guest = Guest {
         plugin: Arc::clone(&plugin.shared),
         table:  ResourceTable::new(),
         holds:  BTreeMap::new(),
      };
      let mut store = Store::new(&self.engine, guest);
      store.epoch_deadline_async_yield_and_update(u64::MAX / 2);
      let instance = self.linker.instantiate_pre(component).and_then(|pre| {
         let instance = futures::executor::block_on(pre.instantiate_async(&mut store))?;
         Exports::load(&mut store, &pre, &instance)
      });
      let instance = match instance {
         Ok(instance) => Arc::new(instance),
         Err(err) => {
            plugin.fail(format!("{err:#}"));
            return;
         },
      };
      *lock(&plugin.live) = Some(Live { store, instance });
      *lock(&plugin.failed) = None;
      self.spawn_worker(plugin);
      let name = plugin.shared.name.clone();
      plugin.run(Box::new(move |accessor, instance| {
         Box::pin(async move {
            let started = instance.lifecycle.call_init(accessor).await?;
            if let Err(message) = started {
               log::error!("[{name}] init: {message}");
            }
            Ok(())
         })
      }));
   }

   fn spawn_worker(&'static self, plugin: &Arc<Plugin>) {
      let (jobs, mut queue) = async_mpsc::unbounded::<Job>();
      let (nudge, mut nudged) = async_mpsc::unbounded::<()>();
      *lock(&plugin.jobs) = Some(jobs);
      *lock(&plugin.nudge) = Some(nudge);
      let name = plugin.shared.name.clone();
      let plugin = Arc::clone(plugin);
      let spawned = thread::Builder::new()
         .name(format!("sunbird-wasm-{}", plugin.shared.name))
         .spawn(move || {
            let mut pending = 0usize;
            let (done, finished) = mpsc::channel::<()>();
            loop {
               if pending == 0 {
                  let Some(job) = futures::executor::block_on(queue.next()) else {
                     return;
                  };
                  if !plugin.spawn_job(job, &done) {
                     return;
                  }
                  pending += 1;
               }
               while plugin.shared.wanted.load(Ordering::Acquire) > 0 {
                  thread::yield_now();
               }
               let mut live = lock(&plugin.live);
               let Some(Live { store, .. }) = live.as_mut() else {
                  return;
               };
               let outcome = futures::executor::block_on(store.run_concurrent(async |_| {
                  futures::select! {
                     job = queue.next() => job,
                     _ = nudged.next() => None,
                  }
               }));
               drop(live);
               pending -= finished.try_iter().count();
               match outcome {
                  Ok(Some(job)) => {
                     if plugin.spawn_job(job, &done) {
                        pending += 1;
                     }
                  },
                  Ok(None) => {},
                  Err(err) => {
                     self.trapped(&plugin, &err);
                     return;
                  },
               }
            }
         });
      if let Err(err) = spawned {
         log::error!("[{name}] no worker thread: {err}");
      }
   }

   fn trapped(&'static self, plugin: &Arc<Plugin>, err: &wasmtime::Error) {
      let name = plugin.shared.name.clone();
      plugin.stop();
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
            let current = lock(&self.plugins).get(&name).cloned();
            if current.is_some_and(|current| Arc::ptr_eq(&current, &restarting))
               && restarting.enabled.load(Ordering::Acquire)
            {
               match self.compile(&name, &restarting.bytes) {
                  Ok(component) => self.boot(&restarting, &component),
                  Err(err) => restarting.fail(err.to_string()),
               }
            }
         });
      if let Err(err) = restart {
         log::error!(
            "[{}] could not schedule a restart: {err}",
            plugin.shared.name
         );
      }
   }

   /// Runs `call` on the caller's thread against the plugin's live instance,
   /// within [`BLOCKING_TICKS`]. `None` when the plugin is busy past
   /// [`LOCK_WAIT`], not running, or trapped.
   fn blocking<R>(
      &'static self,
      plugin: &Arc<Plugin>,
      call: impl AsyncFnOnce(&wasmtime::component::Accessor<Guest>, &Exports) -> wasmtime::Result<R>,
   ) -> Option<R> {
      let mut live = plugin.take_store()?;
      let Live { store, instance } = live.as_mut()?;
      let instance = Arc::clone(instance);
      // The store yields at its deadline for async work, and a yield here
      // would just be resumed, so a blocking call traps instead.
      store.epoch_deadline_trap();
      store.set_epoch_deadline(BLOCKING_TICKS);
      self.blocking.fetch_add(1, Ordering::AcqRel);
      if let Some(ticker) = lock(&self.ticker).as_ref() {
         ticker.unpark();
      }
      let outcome = futures::executor::block_on(
         store.run_concurrent(async |accessor| call(accessor, &instance).await),
      );
      self.blocking.fetch_sub(1, Ordering::AcqRel);
      store.epoch_deadline_async_yield_and_update(u64::MAX / 2);
      drop(live);
      match outcome {
         Ok(Ok(value)) => Some(value),
         Ok(Err(err)) | Err(err) => {
            self.trapped(plugin, &err);
            None
         },
      }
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
         match self.compile(name, &plugin.bytes) {
            Ok(component) => self.boot(&plugin, &component),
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
            .and_then(|bytes| self.load(&name, bytes, choices(choices_path, &name)));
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
      match self.compile(name, &plugin.bytes) {
         Ok(component) => self.boot(&plugin, &component),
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
      plugin.run(Box::new(move |accessor, instance| {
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
      plugin.run(Box::new(move |accessor, instance| {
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

   /// Queues async work for the worker.
   fn run(&self, job: Job) {
      if let Some(jobs) = lock(&self.jobs).as_ref() {
         let _ = jobs.unbounded_send(job);
      }
   }

   /// Starts `job` as a task in the store, signalling `done` when it ends.
   fn spawn_job(&self, job: Job, done: &mpsc::Sender<()>) -> bool {
      let mut live = lock(&self.live);
      let Some(Live { store, instance }) = live.as_mut() else {
         return false;
      };
      let instance = Arc::clone(instance);
      let done = done.clone();
      let name = self.shared.name.clone();
      let spawned = store.spawn(
         async move |accessor: &wasmtime::component::Accessor<Guest>| {
            let outcome = job(accessor, instance).await;
            let _ = done.send(());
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
      *lock(&self.jobs) = None;
      *lock(&self.nudge) = None;
      *lock(&self.live) = None;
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
         state:       match (failed, self.enabled.load(Ordering::Acquire)) {
            (Some(error), _) => PluginState::Failed(error),
            (None, true) => PluginState::On,
            (None, false) => PluginState::Off,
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

/// Plugin `name`'s entry in the choices file the JS engine keeps.
#[must_use]
pub fn choices(path: &Path, name: &str) -> Choices {
   let Some(mut saved) = std::fs::read(path)
      .ok()
      .and_then(|bytes| serde_json::from_slice::<SavedChoices>(&bytes).ok())
   else {
      return Choices::default();
   };
   let enabled = if saved.disabled.contains(name) {
      Some(false)
   } else if saved.enabled.contains(name) {
      Some(true)
   } else {
      None
   };
   Choices {
      enabled,
      chosen: saved.settings.remove(name).unwrap_or_default(),
   }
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
