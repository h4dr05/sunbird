//! The host side of every `sunbird:plugin` import, and the dispatch from the
//! runtime's hook points into the guests that registered for them.
//!
//! Registrations live in process-wide lists keyed by plugin name. Each one is
//! owned by a resource in the guest's table, whose `Drop` takes it out, so a
//! store dropped after a trap or an unload leaves nothing behind.

use std::{
   collections::BTreeMap,
   sync::{
      Arc,
      Mutex,
      PoisonError,
      Weak,
      atomic::{
         AtomicU64,
         Ordering,
      },
      mpsc,
   },
   time::{
      Duration,
      SystemTime,
      UNIX_EPOCH,
   },
};

use futures::channel::oneshot;
use phoenix_sigs::registry::EventId;
use serde_json::Value as Json;
use wasmtime::component::{
   Accessor,
   HasSelf,
   Resource,
};

use crate::{
   ButtonSpec,
   Picker,
   Choice,
   Chosen,
   Control,
   Decoration,
   Holding,
   IconSpec,
   MountSlot,
   Setting,
   ShortcutSpec,
   Tweak,
   UiRefusal,
   discord::{
      Authorization,
      RequestAction,
   },
   gateway::Owner,
   permissions::Links,
   wasm::{
      Guest,
      OWNED,
      Plugin,
      actions,
      bindings::{
         exports::sunbird::plugin::{
            messages_handler::Verdict as SendVerdict,
            rewrite_handler::Verdict,
            ui_handler::Event as UiEvent,
         },
         sunbird::plugin::{
            commands,
            discord,
            discord_write,
            gateway,
            host,
            http,
            log as guest_log,
            messages,
            rewrite,
            settings,
            storage,
            stores,
            tweaks,
            types::{
               self,
               Icon,
               Place,
            },
            ui,
         },
      },
      endpoint,
      entities::{
         self,
         Body,
         Doc,
         Entity,
         Lease,
      },
      host as wasm_host,
      pages::{
         self,
         NodeData,
      },
      picks::PickHook,
      tabs::ProfileTab,
   },
};

static NEXT: AtomicU64 = AtomicU64::new(1);

pub(crate) fn next_id() -> u64 {
   OWNED | NEXT.fetch_add(1, Ordering::Relaxed)
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
   mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn snowflake(json: Option<&Json>) -> Option<u64> {
   json?.as_str()?.parse().ok()
}

impl types::Host for Guest {}

impl host::Host for Guest {
   fn running_on(&mut self) -> types::Platform {
      if cfg!(target_os = "android") {
         types::Platform::Android
      } else if cfg!(windows) {
         types::Platform::Windows
      } else if cfg!(target_os = "macos") {
         types::Platform::Macos
      } else {
         types::Platform::Linux
      }
   }

   fn sunbird_version(&mut self) -> String {
      crate::update::VERSION.to_owned()
   }

   fn current_user(&mut self) -> Option<u64> {
      crate::store::current_user(&crate::state()?.files_dir())
   }

   fn now(&mut self) -> u64 {
      SystemTime::now()
         .duration_since(UNIX_EPOCH)
         .map_or(0, |since| {
            u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
         })
   }

   fn defer(&mut self, tag: u32, id: u64) {
      let Some(plugin) = wasm_host().and_then(|host| host.plugin(&self.plugin.name)) else {
         return;
      };
      plugin.run(Box::new(move |accessor, exports| {
         Box::pin(async move { exports.lifecycle.call_deferred(accessor, tag, id).await })
      }));
   }
}

impl<T: Send> host::HostWithStore<T> for HasSelf<Guest> {
   async fn sleep(_accessor: &Accessor<T, Self>, ms: u32) {
      let ms = ms.min(3_600_000);
      let (tx, rx) = oneshot::channel::<()>();
      let spawned = std::thread::Builder::new()
         .name("sunbird-wasm-sleep".to_owned())
         .spawn(move || {
            std::thread::sleep(Duration::from_millis(ms.into()));
            let _ = tx.send(());
         });
      if spawned.is_ok() {
         let _ = rx.await;
      }
   }
}

impl guest_log::Host for Guest {
   fn write(&mut self, level: guest_log::Level, text: String) {
      let name = &self.plugin.name;
      match level {
         guest_log::Level::Debug => log::debug!("[{name}] {text}"),
         guest_log::Level::Info => log::info!("[{name}] {text}"),
         guest_log::Level::Warn => log::warn!("[{name}] {text}"),
         guest_log::Level::Error => log::error!("[{name}] {text}"),
      }
   }
}

impl Guest {
   fn stored(&self) -> serde_json::Map<String, Json> {
      std::fs::read(&self.plugin.storage)
         .ok()
         .and_then(|bytes| serde_json::from_slice(&bytes).ok())
         .unwrap_or_default()
   }
}

impl storage::Host for Guest {
   fn get(&mut self, key: String) -> Option<String> {
      self.stored().get(&key).map(Json::to_string)
   }

   fn set(&mut self, key: String, json: String) -> Result<(), storage::StorageError> {
      let value =
         serde_json::from_str::<Json>(&json).map_err(|_| storage::StorageError::BadJson)?;
      let mut stored = self.stored();
      stored.insert(key, value);
      self.save(&stored)
   }

   fn delete(&mut self, key: String) {
      let mut stored = self.stored();
      if stored.remove(&key).is_some()
         && let Err(err) = self.save(&stored)
      {
         log::error!("[{}] storage: {err:?}", self.plugin.name);
      }
   }

   fn keys(&mut self) -> Vec<String> {
      self.stored().keys().cloned().collect()
   }
}

impl Guest {
   fn save(&self, stored: &serde_json::Map<String, Json>) -> Result<(), storage::StorageError> {
      let path = &self.plugin.storage;
      let bytes = serde_json::to_vec(stored).map_err(|_| storage::StorageError::BadJson)?;
      if let Some(dir) = path.parent() {
         std::fs::create_dir_all(dir).map_err(|_| storage::StorageError::Disk)?;
      }
      crate::atomic_file::replace(path, &bytes).map_err(|_| storage::StorageError::Disk)
   }
}

#[must_use]
pub fn value_of(chosen: &Chosen) -> settings::Value {
   match chosen {
      Chosen::Switch(on) => settings::Value::Switch(*on),
      Chosen::Number(number) => settings::Value::Number(*number),
      Chosen::Text(text) => settings::Value::Text(text.clone()),
   }
}

/// The setting as the platform's settings page shows it.
#[must_use]
pub fn setting_of(spec: &settings::Spec, chosen: Option<&Chosen>) -> Setting {
   let control = match (&spec.kind, chosen) {
      (settings::Kind::Switch(_), Some(Chosen::Switch(on))) => Control::Switch(*on),
      (settings::Kind::Switch(switch), _) => Control::Switch(switch.default),
      (settings::Kind::Text(_) | settings::Kind::Multiline(_), Some(Chosen::Text(text))) => {
         Control::Text(text.clone())
      },
      (settings::Kind::Text(default) | settings::Kind::Multiline(default), _) => {
         Control::Text(default.clone())
      },
      (settings::Kind::Secret(_), Some(Chosen::Text(text))) => Control::Secret(text.clone()),
      (settings::Kind::Secret(default), _) => Control::Secret(default.clone()),
      (settings::Kind::Select(select), chosen) => {
         let chosen = match chosen {
            Some(Chosen::Text(value))
               if select.options.iter().any(|option| option.value == *value) =>
            {
               value.clone()
            },
            _ => select.default.clone(),
         };
         Control::Select {
            options: select
               .options
               .iter()
               .map(|option| {
                  Choice {
                     value: option.value.clone(),
                     label: option.label.clone(),
                  }
               })
               .collect(),
            chosen,
         }
      },
      (settings::Kind::Number(_), Some(Chosen::Number(number))) => Control::Number(*number),
      (settings::Kind::Number(default), _) => Control::Number(*default),
      (settings::Kind::Button(_), _) => Control::Button,
   };
   Setting {
      key: spec.key.clone(),
      title: spec.title.clone(),
      description: spec.description.clone(),
      control,
      multiline: matches!(spec.kind, settings::Kind::Multiline(_)),
   }
}

impl settings::Host for Guest {
   fn define(&mut self, specs: Vec<settings::Spec>) {
      *lock(&self.plugin.specs) = specs;
      self.sync_holds();
      crate::refresh_settings();
   }

   fn get(&mut self, key: String) -> settings::Value {
      let Some(spec) = lock(&self.plugin.specs)
         .iter()
         .find(|spec| spec.key == key)
         .cloned()
      else {
         return settings::Value::None;
      };
      let chosen = lock(&self.plugin.chosen).get(&key).cloned();
      match setting_of(&spec, chosen.as_ref()).control {
         Control::Switch(on) => settings::Value::Switch(on),
         Control::Text(text) | Control::Secret(text) => settings::Value::Text(text),
         Control::Select { chosen, .. } => settings::Value::Text(chosen),
         Control::Number(number) => settings::Value::Number(number),
         Control::Button => settings::Value::None,
      }
   }
}

/// A gateway registration, either side of Discord's handler.
struct Hook {
   id:      u64,
   plugin:  String,
   tag:     u32,
   event:   EventId,
   filter:  gateway::Filter,
   rewrite: bool,
}

static HOOKS: Mutex<Vec<Hook>> = Mutex::new(Vec::new());

pub struct Subscription {
   id:    u64,
   event: EventId,
}

impl Drop for Subscription {
   fn drop(&mut self) {
      let mut hooks = lock(&HOOKS);
      hooks.retain(|hook| hook.id != self.id);
      if !hooks.iter().any(|hook| hook.event == self.event) {
         crate::gateway::uninstall(self.event, Owner::Wasm);
      }
   }
}

const fn dispatch_name(event: gateway::Event) -> &'static str {
   match event {
      gateway::Event::Ready => "READY",
      gateway::Event::UserUpdate => "USER_UPDATE",
      gateway::Event::MessageCreate => "MESSAGE_CREATE",
      gateway::Event::MessageUpdate => "MESSAGE_UPDATE",
      gateway::Event::MessageDelete => "MESSAGE_DELETE",
      gateway::Event::MessageDeleteBulk => "MESSAGE_DELETE_BULK",
      gateway::Event::GuildCreate => "GUILD_CREATE",
      gateway::Event::GuildEmojisUpdate => "GUILD_EMOJIS_UPDATE",
   }
}

fn typed_event(name: &str) -> Option<gateway::Event> {
   [
      gateway::Event::Ready,
      gateway::Event::UserUpdate,
      gateway::Event::MessageCreate,
      gateway::Event::MessageUpdate,
      gateway::Event::MessageDelete,
      gateway::Event::MessageDeleteBulk,
      gateway::Event::GuildCreate,
      gateway::Event::GuildEmojisUpdate,
   ]
   .into_iter()
   .find(|event| dispatch_name(*event) == name)
}

impl Guest {
   fn hook(
      &mut self,
      tag: u32,
      name: &str,
      filter: gateway::Filter,
      rewrite: bool,
   ) -> Result<Resource<Subscription>, gateway::GatewayError> {
      let event = crate::gateway::event(name).ok_or(gateway::GatewayError::NotInThisBuild)?;
      let id = next_id();
      lock(&HOOKS).push(Hook {
         id,
         plugin: self.plugin.name.clone(),
         tag,
         event,
         filter,
         rewrite,
      });
      crate::gateway::install(event, Owner::Wasm);
      self
         .table
         .push(Subscription { id, event })
         .map_err(|_| gateway::GatewayError::NotInThisBuild)
   }
}

impl gateway::Host for Guest {
   fn subscribe(
      &mut self,
      tag: u32,
      event: gateway::Event,
      filter: gateway::Filter,
   ) -> Result<Resource<Subscription>, gateway::GatewayError> {
      self.hook(tag, dispatch_name(event), filter, false)
   }

   fn subscribe_raw(
      &mut self,
      tag: u32,
      name: String,
      filter: gateway::Filter,
   ) -> Result<Resource<Subscription>, gateway::GatewayError> {
      self.hook(tag, &name, filter, false)
   }
}

impl gateway::HostSubscription for Guest {
   fn drop(&mut self, subscription: Resource<Subscription>) -> wasmtime::Result<()> {
      self.table.delete(subscription)?;
      Ok(())
   }
}

impl rewrite::Host for Guest {
   fn intercept(
      &mut self,
      tag: u32,
      event: gateway::Event,
      filter: gateway::Filter,
   ) -> Result<Resource<Subscription>, gateway::GatewayError> {
      self.hook(tag, dispatch_name(event), filter, true)
   }

   fn intercept_raw(
      &mut self,
      tag: u32,
      name: String,
      filter: gateway::Filter,
   ) -> Result<Resource<Subscription>, gateway::GatewayError> {
      self.hook(tag, &name, filter, true)
   }

   fn set_content(
      &mut self,
      payload: Resource<Payload>,
      text: String,
   ) -> Result<(), gateway::GatewayError> {
      let payload = self
         .table
         .get(&payload)
         .map_err(|_| gateway::GatewayError::TooLate)?;
      if !payload.lease.writable() {
         return Err(gateway::GatewayError::TooLate);
      }
      let mut event = lock(payload.lease.doc());
      let Some(object) = event.parsed.as_object_mut() else {
         return Err(gateway::GatewayError::BadJson);
      };
      object.insert("content".to_owned(), Json::String(text));
      event.changed = true;
      drop(event);
      Ok(())
   }

   fn set_raw_json(
      &mut self,
      payload: Resource<Payload>,
      json: String,
   ) -> Result<(), gateway::GatewayError> {
      let parsed =
         serde_json::from_str::<Json>(&json).map_err(|_| gateway::GatewayError::BadJson)?;
      let payload = self
         .table
         .get(&payload)
         .map_err(|_| gateway::GatewayError::TooLate)?;
      if !payload.lease.writable() {
         return Err(gateway::GatewayError::TooLate);
      }
      let mut event = lock(payload.lease.doc());
      event.parsed = parsed;
      event.changed = true;
      drop(event);
      Ok(())
   }

   fn enqueue(&mut self, event: gateway::Event, json: String) -> Result<(), gateway::GatewayError> {
      let id = crate::gateway::event(dispatch_name(event))
         .ok_or(gateway::GatewayError::NotInThisBuild)?;
      serde_json::from_str::<Json>(&json).map_err(|_| gateway::GatewayError::BadJson)?;
      let links = Links::scan(&json);
      if self.plugin.permissions.foreign(&links, |_| false).is_some() {
         return Err(gateway::GatewayError::Refused);
      }
      crate::gateway::enqueue(id, json);
      Ok(())
   }

   fn enqueue_update(&mut self, message: Resource<Entity>) -> Result<(), gateway::GatewayError> {
      let json = self
         .table
         .get(&message)
         .ok()
         .and_then(Entity::to_json)
         .ok_or(gateway::GatewayError::TooLate)?;
      self.enqueue(gateway::Event::MessageUpdate, json)
   }
}

pub struct Payload {
   lease: Lease,
   typed: Option<gateway::Event>,
   name:  String,
}

impl gateway::HostPayload for Guest {
   fn event(&mut self, payload: Resource<Payload>) -> Option<gateway::Event> {
      self.table.get(&payload).ok()?.typed
   }

   fn id(&mut self, payload: Resource<Payload>) -> Option<u64> {
      self.field(&payload, |json| snowflake(json.get("id")))
   }

   fn channel(&mut self, payload: Resource<Payload>) -> Option<u64> {
      self.field(&payload, |json| snowflake(json.get("channel_id")))
   }

   fn guild(&mut self, payload: Resource<Payload>) -> Option<u64> {
      self.field(&payload, |json| snowflake(json.get("guild_id")))
   }

   fn author(&mut self, payload: Resource<Payload>) -> Option<u64> {
      self.field(&payload, |json| snowflake(json.get("author")?.get("id")))
   }

   fn content(&mut self, payload: Resource<Payload>) -> Option<String> {
      self.field(&payload, |json| {
         json.get("content")?.as_str().map(str::to_owned)
      })
   }

   fn message(&mut self, payload: Resource<Payload>) -> Option<Resource<Entity>> {
      let message = self.table.get(&payload).ok().and_then(|payload| {
         matches!(
            payload.typed,
            Some(gateway::Event::MessageCreate | gateway::Event::MessageUpdate)
         )
         .then(|| payload.lease.root())
      });
      self.give_one(message)
   }

   fn channels(&mut self, payload: Resource<Payload>) -> Vec<Resource<Entity>> {
      let channels = self.table.get(&payload).map_or_else(
         |_| Vec::new(),
         |payload| entities::channels(&payload.lease.root(), &payload.name),
      );
      self.give(channels)
   }

   fn json(&mut self, payload: Resource<Payload>) -> wasmtime::Result<Resource<Entity>> {
      let root = self.table.get(&payload)?.lease.root();
      Ok(self.table.push(root)?)
   }

   fn drop(&mut self, payload: Resource<Payload>) -> wasmtime::Result<()> {
      self.table.delete(payload)?;
      Ok(())
   }
}

impl Guest {
   fn field<R>(
      &self,
      payload: &Resource<Payload>,
      read: impl FnOnce(&Json) -> Option<R>,
   ) -> Option<R> {
      let payload = self.table.get(payload).ok()?;
      read(&lock(payload.lease.doc()).parsed)
   }
}

fn matches(filter: &gateway::Filter, json: &Json) -> bool {
   let wants = |want: Option<u64>, got: Option<u64>| want.is_none_or(|want| Some(want) == got);
   wants(filter.channel, snowflake(json.get("channel_id")))
      && wants(filter.guild, snowflake(json.get("guild_id")))
      && wants(
         filter.author,
         snowflake(json.get("author").and_then(|author| author.get("id"))),
      )
}

/// The registrations for `event` on one side of the handler, by plugin.
fn hooks_for(event: EventId, rewrite: bool, json: &Json) -> Vec<(String, u32)> {
   lock(&HOOKS)
      .iter()
      .filter(|hook| hook.event == event && hook.rewrite == rewrite && matches(&hook.filter, json))
      .map(|hook| (hook.plugin.clone(), hook.tag))
      .collect()
}

pub fn before(event: EventId, name: &str, json: &mut String) -> bool {
   let Some(host) = wasm_host() else {
      return false;
   };
   let Ok(parsed) = serde_json::from_str::<Json>(json) else {
      return false;
   };
   let hooks = hooks_for(event, true, &parsed);
   if hooks.is_empty() {
      return false;
   }
   let current = Doc::shared(parsed);
   let typed = typed_event(name);
   for (plugin_name, tag) in hooks {
      let Some(plugin) = host.plugin(&plugin_name) else {
         continue;
      };
      let before = lock(&current).parsed.clone();
      let lease = Lease::new(&current, true);
      let verdict = host.blocking(&plugin, async |accessor, exports| {
         let Some(handler) = exports.rewrite.as_ref() else {
            return Ok(Verdict::Keep);
         };
         let payload = accessor.with(|mut access| {
            access.get().table.push(Payload {
               lease: lease.clone(),
               typed,
               name: name.to_owned(),
            })
         })?;
         let borrowed = Resource::new_borrow(payload.rep());
         let verdict = handler.call_on_event(accessor, tag, borrowed).await;
         accessor.with(|mut access| access.get().table.delete(payload))?;
         verdict
      });
      lease.end();
      match verdict {
         Some(Verdict::Drop) => return true,
         Some(Verdict::Keep) => {},
         None => {
            lock(&current).parsed = before;
            continue;
         },
      }
      let mut shared = lock(&current);
      if shared.changed && refused(&plugin, &before, &shared.parsed) {
         shared.parsed = before;
      }
   }
   let shared = lock(&current);
   if shared.changed {
      *json = shared.parsed.to_string();
   }
   false
}

/// Whether `after` points Discord at a host the plugin has no grant for.
fn refused(plugin: &Plugin, before: &Json, after: &Json) -> bool {
   let (before, after) = (
      Links::scan(&before.to_string()),
      Links::scan(&after.to_string()),
   );
   let Some(host) = plugin.shared.permissions.added(&before, &after, |_| false) else {
      return false;
   };
   log::warn!("[{}] dropped a rewrite adding {host:?}", plugin.shared.name);
   true
}

pub fn after(event: EventId, name: &str, json: &str) {
   let Some(host) = wasm_host() else {
      return;
   };
   let Ok(parsed) = serde_json::from_str::<Json>(json) else {
      return;
   };
   let hooks = hooks_for(event, false, &parsed);
   if hooks.is_empty() {
      return;
   }
   let current = Doc::shared(parsed);
   let typed = typed_event(name);
   for (plugin_name, tag) in hooks {
      let Some(plugin) = host.plugin(&plugin_name) else {
         continue;
      };
      let lease = Lease::new(&current, false);
      let name = name.to_owned();
      plugin.run(Box::new(move |accessor, exports| {
         Box::pin(async move {
            let Some(handler) = exports.gateway.as_ref() else {
               return Ok(());
            };
            let payload = accessor.with(|mut access| {
               access.get().table.push(Payload {
                  lease: lease.clone(),
                  typed,
                  name,
               })
            })?;
            let borrowed = Resource::new_borrow(payload.rep());
            let outcome = handler.call_on_event(accessor, tag, borrowed).await;
            accessor.with(|mut access| access.get().table.delete(payload))?;
            lease.end();
            outcome
         })
      }));
   }
}

struct Outgoing {
   id:     u64,
   plugin: String,
   tag:    u32,
}

static SENDS: Mutex<Vec<Outgoing>> = Mutex::new(Vec::new());

pub struct SendHook {
   id: u64,
}

impl Drop for SendHook {
   fn drop(&mut self) {
      lock(&SENDS).retain(|send| send.id != self.id);
   }
}

impl messages::Host for Guest {
   fn hook_send(&mut self, tag: u32) -> Resource<SendHook> {
      let id = next_id();
      lock(&SENDS).push(Outgoing {
         id,
         plugin: self.plugin.name.clone(),
         tag,
      });
      self
         .table
         .push(SendHook { id })
         .expect("a fresh table entry fits")
   }

   fn hook_emoji_picks(&mut self, tag: u32) -> Resource<PickHook> {
      self.hook_picks(Picker::Emoji, tag)
   }

   fn hook_sticker_picks(&mut self, tag: u32) -> Resource<PickHook> {
      self.hook_picks(Picker::Sticker, tag)
   }
}

impl messages::HostSendHook for Guest {
   fn drop(&mut self, hook: Resource<SendHook>) -> wasmtime::Result<()> {
      self.table.delete(hook)?;
      Ok(())
   }
}

/// Whether any wasm plugin intercepts sends.
#[must_use]
pub fn intercepts_sends() -> bool {
   !lock(&SENDS).is_empty()
}

/// `text` after every wasm send hook, or `None` when one drops the send.
#[must_use]
pub fn on_send(text: String, channel: Option<&str>) -> Option<String> {
   let Some(host) = wasm_host() else {
      return Some(text);
   };
   let sends = lock(&SENDS)
      .iter()
      .map(|send| (send.plugin.clone(), send.tag))
      .collect::<Vec<_>>();
   let place = Place {
      channel: channel.and_then(|channel| channel.parse().ok()),
      guild:   None,
   };
   let mut current = text;
   for (plugin_name, tag) in sends {
      let Some(plugin) = host.plugin(&plugin_name) else {
         continue;
      };
      let input = current.clone();
      let verdict = host.blocking(&plugin, async |accessor, exports| {
         let Some(handler) = exports.messages.as_ref() else {
            return Ok(SendVerdict::Keep);
         };
         handler.call_on_send(accessor, tag, input, place).await
      });
      match verdict {
         Some(SendVerdict::Drop) => return None,
         Some(SendVerdict::Replace(text)) => {
            let (before, after) = (Links::scan(&current), Links::scan(&text));
            if let Some(host) = plugin.shared.permissions.added(&before, &after, |_| false) {
               log::warn!("[{plugin_name}] dropped a send rewrite adding {host:?}");
               continue;
            }
            current = text;
         },
         Some(SendVerdict::Keep) | None => {},
      }
   }
   Some(current)
}

/// Paths whose bodies carry passwords, MFA codes and tokens.
fn private(path: &str) -> bool {
   ["/auth/", "/oauth2/"]
      .iter()
      .any(|prefix| path.starts_with(prefix))
}

struct Watch {
   id:       u64,
   plugin:   String,
   tag:      u32,
   writes:   bool,
   endpoint: discord::Endpoint,
}

static WATCHES: Mutex<Vec<Watch>> = Mutex::new(Vec::new());

pub struct Interceptor {
   id:       u64,
   requests: bool,
}

impl Drop for Interceptor {
   fn drop(&mut self) {
      lock(&WATCHES).retain(|watch| watch.id != self.id);
      if self.requests {
         crate::discord::remove_request_hook(self.id);
      } else {
         crate::discord::remove_response_hook(self.id);
      }
   }
}

const fn method_name(method: discord::Method) -> &'static str {
   match method {
      discord::Method::Get => "GET",
      discord::Method::Post => "POST",
      discord::Method::Put => "PUT",
      discord::Method::Patch => "PATCH",
      discord::Method::Delete => "DELETE",
   }
}

fn method_of(name: &str) -> Option<discord::Method> {
   match name.to_ascii_uppercase().as_str() {
      "GET" => Some(discord::Method::Get),
      "POST" => Some(discord::Method::Post),
      "PUT" => Some(discord::Method::Put),
      "PATCH" => Some(discord::Method::Patch),
      "DELETE" => Some(discord::Method::Delete),
      _ => None,
   }
}

impl Guest {
   fn watch(
      &mut self,
      tag: u32,
      route: discord::Route,
      requests: bool,
      writes: bool,
   ) -> Resource<Interceptor> {
      let id = next_id();
      let filter = endpoint::filter(route.method.map(method_name), &route.endpoint);
      let permissions = Arc::clone(&self.plugin.permissions);
      if requests {
         crate::discord::add_request_hook(id, self.plugin.name.clone(), filter, permissions);
      } else {
         crate::discord::add_response_hook(id, self.plugin.name.clone(), filter, permissions);
      }
      lock(&WATCHES).push(Watch {
         id,
         plugin: self.plugin.name.clone(),
         tag,
         writes,
         endpoint: route.endpoint,
      });
      self
         .table
         .push(Interceptor { id, requests })
         .expect("a fresh table entry fits")
   }
}

impl discord::Host for Guest {
   fn observe(&mut self, tag: u32, route: discord::Route) -> Resource<Interceptor> {
      self.watch(tag, route, false, false)
   }
}

impl discord::HostInterceptor for Guest {
   fn drop(&mut self, interceptor: Resource<Interceptor>) -> wasmtime::Result<()> {
      self.table.delete(interceptor)?;
      Ok(())
   }
}

impl discord_write::Host for Guest {
   fn intercept_requests(&mut self, tag: u32, route: discord::Route) -> Resource<Interceptor> {
      self.watch(tag, route, true, true)
   }

   fn intercept_responses(&mut self, tag: u32, route: discord::Route) -> Resource<Interceptor> {
      self.watch(tag, route, false, true)
   }
}

/// Runs `work` on a fresh thread and waits for it without blocking the
/// guest's store.
pub(crate) async fn off_thread<R: Send + 'static>(
   name: &str,
   work: impl FnOnce() -> R + Send + 'static,
) -> Option<R> {
   let (tx, rx) = oneshot::channel();
   std::thread::Builder::new()
      .name(name.to_owned())
      .spawn(move || {
         let _ = tx.send(work());
      })
      .ok()?;
   rx.await.ok()
}

async fn api(
   method: &'static str,
   path: String,
   body: Option<String>,
) -> Result<discord::Response, discord::RequestError> {
   if !path.starts_with('/') {
      return Err(discord::RequestError::BadPath);
   }
   let sent = off_thread("sunbird-wasm-discord", move || {
      let platform = crate::platform().ok_or(discord::RequestError::NoSessionYet)?;
      let headers = body
         .is_some()
         .then(|| ("Content-Type".to_owned(), "application/json".to_owned()))
         .into_iter()
         .collect();
      platform
         .discord(method, &path, headers, body.map_or_default(String::into_bytes))
         .map_err(|err| {
            match err {
               crate::discord::DiscordError::NoSession => discord::RequestError::NoSessionYet,
               crate::discord::DiscordError::Path { .. } => discord::RequestError::BadPath,
               _ => discord::RequestError::Network,
            }
         })
   })
   .await
   .ok_or(discord::RequestError::Network)??;
   Ok(discord::Response {
      status: u16::try_from(sent.status).unwrap_or(0),
      body:   String::from_utf8_lossy(&sent.body).into_owned(),
   })
}

impl<T: Send> discord::HostWithStore<T> for HasSelf<Guest> {
   async fn get(
      _accessor: &Accessor<T, Self>,
      path: String,
   ) -> Result<discord::Response, discord::RequestError> {
      api("GET", path, None).await
   }
}

impl<T: Send> discord_write::HostWithStore<T> for HasSelf<Guest> {
   async fn send(
      _accessor: &Accessor<T, Self>,
      request: discord_write::Write,
   ) -> Result<discord::Response, discord::RequestError> {
      let method = match request.method {
         discord_write::WriteMethod::Post => "POST",
         discord_write::WriteMethod::Put => "PUT",
         discord_write::WriteMethod::Patch => "PATCH",
         discord_write::WriteMethod::Delete => "DELETE",
      };
      api(method, request.path, request.body).await
   }

   async fn command(
      _accessor: &Accessor<T, Self>,
      name: String,
      args: String,
   ) -> Result<String, String> {
      off_thread("sunbird-wasm-command", move || {
         crate::discord::command(&name, &args).map_err(|err| err.to_string())
      })
      .await
      .ok_or("no thread")?
   }

   async fn authorize(
      _accessor: &Accessor<T, Self>,
      client_id: u64,
      redirect_uri: String,
      scopes: Vec<String>,
   ) -> Result<String, String> {
      let request = Authorization {
         client_id: client_id.to_string(),
         redirect_uri,
         scopes,
         response_type: "code".to_owned(),
      };
      off_thread("sunbird-wasm-authorize", move || {
         crate::discord::authorize(&request).map_err(|err| err.to_string())
      })
      .await
      .ok_or("no thread")?
   }
}

/// A body as the guests see it: parsed when it is JSON, with its text.
fn body_of(bytes: &[u8], writable: bool) -> (Lease, Body) {
   let text = std::str::from_utf8(bytes).ok().map(str::to_owned);
   let parsed = text
      .as_deref()
      .and_then(|text| serde_json::from_str::<Json>(text).ok());
   let json = parsed.is_some();
   let lease = Lease::new(&Doc::shared(parsed.unwrap_or(Json::Null)), writable);
   let body = Body {
      root: lease.root(),
      text,
      json,
   };
   (lease, body)
}

/// The body after a handler's edits, when it made any.
fn edited(lease: &Lease) -> Option<String> {
   let doc = lock(lease.doc());
   doc.changed.then(|| doc.parsed.to_string())
}

/// Whether `after` adds a host `plugin` has no grant for to `before`.
fn adds_foreign(plugin: &Plugin, before: &[u8], after: &str) -> bool {
   let (before, after) = (
      Links::scan(&String::from_utf8_lossy(before)),
      Links::scan(after),
   );
   plugin
      .shared
      .permissions
      .added(&before, &after, |_| false)
      .is_some()
}

/// Runs the wasm request interceptors among `matched` on a request the client
/// is about to send.
#[must_use]
pub fn intercept_request(matched: &[u64], method: &str, path: &str, body: &[u8]) -> RequestAction {
   use crate::wasm::bindings::exports::sunbird::plugin::discord_write_handler::RequestVerdict;
   let Some(host) = wasm_host() else {
      return RequestAction::Pass;
   };
   if private(path) {
      return RequestAction::Pass;
   }
   let Some(method_enum) = method_of(method) else {
      return RequestAction::Pass;
   };
   let watches = lock(&WATCHES)
      .iter()
      .filter(|watch| {
         matched.contains(&watch.id) && watch.writes && endpoint::is(&watch.endpoint, path)
      })
      .map(|watch| (watch.plugin.clone(), watch.tag))
      .collect::<Vec<_>>();
   let mut current = body.to_vec();
   let mut changed = false;
   for (plugin_name, tag) in watches {
      let Some(plugin) = host.plugin(&plugin_name) else {
         continue;
      };
      let request = endpoint::request(method_enum, path);
      let (lease, body) = body_of(&current, true);
      let verdict = host.blocking(&plugin, async |accessor, exports| {
         let Some(handler) = exports.discord_write.as_ref() else {
            return Ok(RequestVerdict::Keep);
         };
         let body = accessor.with(|mut access| access.get().table.push(body))?;
         let borrowed = Resource::new_borrow(body.rep());
         let verdict = handler
            .call_on_request(accessor, tag, request, borrowed)
            .await;
         accessor.with(|mut access| access.get().table.delete(body))?;
         verdict
      });
      lease.end();
      let text = match verdict {
         Some(RequestVerdict::Drop) => return RequestAction::Drop,
         Some(RequestVerdict::Replace(text)) => text,
         Some(RequestVerdict::Keep) => {
            let Some(text) = edited(&lease) else {
               continue;
            };
            text
         },
         None => continue,
      };
      if adds_foreign(&plugin, &current, &text) {
         log::warn!("[{plugin_name}] dropped a request rewrite adding a foreign host");
         continue;
      }
      current = text.into_bytes();
      changed = true;
   }
   if changed {
      RequestAction::Replace(current)
   } else {
      RequestAction::Pass
   }
}

/// Runs the wasm response hooks among `matched`, in order, and returns the
/// response the client sees.
#[must_use]
pub fn intercept_response(
   matched: &[u64],
   method: &str,
   path: &str,
   status: i32,
   body: Vec<u8>,
) -> (i32, Vec<u8>) {
   let Some(host) = wasm_host() else {
      return (status, body);
   };
   let Some(method_enum) = method_of(method) else {
      return (status, body);
   };
   if private(path) {
      return (status, body);
   }
   let watches = lock(&WATCHES)
      .iter()
      .filter(|watch| matched.contains(&watch.id) && endpoint::is(&watch.endpoint, path))
      .map(|watch| (watch.plugin.clone(), watch.tag, watch.writes))
      .collect::<Vec<_>>();
   let (mut status, mut body) = (status, body);
   for (plugin_name, tag, writes) in watches {
      let Some(plugin) = host.plugin(&plugin_name) else {
         continue;
      };
      let request = endpoint::request(method_enum, path);
      let code = u16::try_from(status).unwrap_or(0);
      let (lease, view) = body_of(&body, writes);
      let held = lease.clone();
      let (tx, rx) = mpsc::channel::<Option<discord::Response>>();
      plugin.run(Box::new(move |accessor, exports| {
         Box::pin(async move {
            let view = accessor.with(|mut access| access.get().table.push(view))?;
            let borrowed = Resource::new_borrow(view.rep());
            let replaced = if writes {
               match exports.discord_write.as_ref() {
                  Some(handler) => {
                     handler
                        .call_on_response(accessor, tag, request, code, borrowed)
                        .await?
                  },
                  None => None,
               }
            } else {
               if let Some(handler) = exports.discord.as_ref() {
                  handler
                     .call_on_response(accessor, tag, request, code, borrowed)
                     .await?;
               }
               None
            };
            accessor.with(|mut access| access.get().table.delete(view))?;
            held.end();
            let _ = tx.send(replaced);
            Ok(())
         })
      }));
      if !writes {
         continue;
      }
      let Ok(replaced) = rx.recv_timeout(crate::discord::TIMEOUT) else {
         lease.end();
         continue;
      };
      let (code, text) = if let Some(replaced) = replaced {
         (i32::from(replaced.status), replaced.body)
      } else {
         let Some(text) = edited(&lease) else {
            continue;
         };
         (status, text)
      };
      if adds_foreign(&plugin, &body, &text) {
         log::warn!("[{plugin_name}] dropped a response rewrite adding a foreign host");
         continue;
      }
      status = code;
      body = text.into_bytes();
   }
   (status, body)
}

impl From<crate::store::Cell> for stores::Cell {
   fn from(cell: crate::store::Cell) -> Self {
      use crate::store::Cell;
      match cell {
         Cell::Null => Self::Null,
         Cell::Integer(value) => Self::Integer(value),
         Cell::Float(value) => Self::Real(value),
         Cell::Text(text) => Self::Text(text),
         Cell::Blob(bytes) => Self::Blob(bytes),
      }
   }
}

impl stores::Host for Guest {}

impl<T: Send> stores::HostWithStore<T> for HasSelf<Guest> {
   async fn sql(
      _accessor: &Accessor<T, Self>,
      query: String,
      args: Vec<String>,
   ) -> Result<stores::Rows, String> {
      let files = crate::state().ok_or("the runtime has not started")?.files_dir();
      off_thread("sunbird-wasm-sql", move || {
         let found = crate::store::database(&files)
            .and_then(|database| crate::store::query(&database, &query, &args))
            .map_err(|err| err.to_string())?;
         Ok(stores::Rows {
            columns: found.columns,
            rows:    found
               .rows
               .into_iter()
               .map(|row| row.into_iter().map(stores::Cell::from).collect())
               .collect(),
         })
      })
      .await
      .ok_or("no thread")?
   }
}

impl http::Host for Guest {}

impl<T: Send> http::HostWithStore<T> for HasSelf<Guest> {
   async fn fetch(
      accessor: &Accessor<T, Self>,
      request: http::Request,
   ) -> Result<http::Response, http::FetchError> {
      let permissions = accessor.with(|mut access| Arc::clone(&access.get().plugin.permissions));
      if !permissions.fetch(&request.url) {
         return Err(http::FetchError::BadUrl);
      }
      let method = match request.method {
         http::Method::Get => "GET",
         http::Method::Head => "HEAD",
         http::Method::Post => "POST",
         http::Method::Put => "PUT",
         http::Method::Patch => "PATCH",
         http::Method::Delete => "DELETE",
      };
      let fetch = crate::fetch::Request {
         url:     request.url,
         method:  method.to_owned(),
         headers: request.headers,
         body:    request.body,
      };
      let sent = off_thread("sunbird-wasm-fetch", move || crate::fetch::send(&fetch))
         .await
         .ok_or_else(|| http::FetchError::Network("no thread".to_owned()))?;
      match sent {
         Ok(response) => {
            Ok(http::Response {
               status:  u16::try_from(response.status).unwrap_or(0),
               headers: Vec::new(),
               body:    response.body,
            })
         },
         Err(crate::fetch::FetchError::TooLarge { .. }) => Err(http::FetchError::TooLarge),
         Err(crate::fetch::FetchError::NotHttp { .. }) => Err(http::FetchError::BadUrl),
         Err(err) => Err(http::FetchError::Network(err.to_string())),
      }
   }
}

pub struct Command;

impl commands::Host for Guest {
   fn register(
      &mut self,
      _tag: u32,
      _name: String,
      _description: String,
      _icon: Option<Icon>,
   ) -> Result<Resource<Command>, commands::CommandError> {
      Err(commands::CommandError::NotOnThisPlatform)
   }
}

impl commands::HostCommand for Guest {
   fn drop(&mut self, command: Resource<Command>) -> wasmtime::Result<()> {
      self.table.delete(command)?;
      Ok(())
   }
}

/// Which mounted node a platform id belongs to.
struct Mount {
   plugin: String,
   tag:    u32,
}

static MOUNTS: Mutex<BTreeMap<u64, Mount>> = Mutex::new(BTreeMap::new());

pub struct Node(pub(crate) Arc<Mutex<NodeData>>);

/// A mounted button, a held shortcut or an open page, which comes down when
/// dropped.
pub enum Mounted {
   Button(u64),
   Shortcut(u64),
   DoubleTap(u64),
   Page(u64),
}

impl Mounted {
   pub(crate) const fn page(id: u64) -> Self {
      Self::Page(id)
   }
}

impl Drop for Mounted {
   fn drop(&mut self) {
      match *self {
         Self::Button(id) => {
            lock(&MOUNTS).remove(&id);
            if let Some(platform) = crate::platform() {
               platform.unmount(id);
            }
         },
         Self::Shortcut(id) => {
            lock(&MOUNTS).remove(&id);
            if let Some(platform) = crate::platform() {
               platform.remove_shortcut(id);
            }
         },
         Self::DoubleTap(id) => actions::remove_tap(id),
         Self::Page(id) => pages::close(id),
      }
   }
}

/// A [`tweaks`] switch or hidden view a plugin holds.
pub struct Held(Holding);

impl Drop for Held {
   fn drop(&mut self) {
      if let Some(platform) = crate::platform() {
         platform.let_go(self.0);
      }
   }
}

impl tweaks::Host for Guest {
   fn take(&mut self, tweak: tweaks::Tweak) -> Result<Resource<Held>, ui::UiError> {
      let holding = self.hold(&settings::Hold::Tweak(tweak))?;
      Ok(self.held(holding))
   }

   fn hide(&mut self, id: String) -> Result<Resource<Held>, ui::UiError> {
      let holding = self.hold(&settings::Hold::Hide(id))?;
      Ok(self.held(holding))
   }
}

impl From<tweaks::Tweak> for Tweak {
   fn from(tweak: tweaks::Tweak) -> Self {
      match tweak {
         tweaks::Tweak::HideFriendRequestCount => Self::HideFriendRequestCount,
         tweaks::Tweak::HideMessageRequestCount => Self::HideMessageRequestCount,
         tweaks::Tweak::KeepDmCalls => Self::KeepDmCalls,
         tweaks::Tweak::NoAfkMove => Self::NoAfkMove,
         tweaks::Tweak::SaveAvatars => Self::SaveAvatars,
         tweaks::Tweak::CollapseChannels => Self::CollapseChannels,
         tweaks::Tweak::StayAfterForward => Self::StayAfterForward,
         tweaks::Tweak::NoHaptics => Self::NoHaptics,
         tweaks::Tweak::SpotifyKeepPlayingInVoice => Self::SpotifyKeepPlayingInVoice,
         tweaks::Tweak::SpotifyKeepActivityWhenIdle => Self::SpotifyKeepActivityWhenIdle,
         tweaks::Tweak::UnlockStreamQuality => Self::UnlockStreamQuality,
      }
   }
}

impl tweaks::HostHeld for Guest {
   fn drop(&mut self, held: Resource<Held>) -> wasmtime::Result<()> {
      self.table.delete(held)?;
      Ok(())
   }
}

impl Guest {
   fn hold(&self, hold: &settings::Hold) -> Result<Holding, ui::UiError> {
      let platform = crate::platform().ok_or(ui::UiError::NotOnThisPlatform)?;
      match hold {
         settings::Hold::Tweak(tweak) => platform.take(&self.plugin.name, (*tweak).into()),
         settings::Hold::Hide(id) => platform.hide(&self.plugin.name, id),
      }
      .map_err(refusal)
   }

   /// Takes what each switch that is on holds, and lets go of the rest.
   pub(crate) fn sync_holds(&mut self) {
      let wanted = {
         let chosen = lock(&self.plugin.chosen);
         lock(&self.plugin.specs)
            .iter()
            .filter_map(|spec| {
               let settings::Kind::Switch(switch) = &spec.kind else {
                  return None;
               };
               let hold = switch.holds.clone()?;
               let on = matches!(
                  setting_of(spec, chosen.get(&spec.key)).control,
                  Control::Switch(true)
               );
               on.then(|| (spec.key.clone(), hold))
            })
            .collect::<BTreeMap<_, _>>()
      };
      self.holds.retain(|key, _| wanted.contains_key(key));
      for (key, hold) in wanted {
         if self.holds.contains_key(&key) {
            continue;
         }
         match self.hold(&hold) {
            Ok(holding) => {
               self.holds.insert(key, Held(holding));
            },
            // Desktop-only tweaks are switches with nothing to hold on phones.
            Err(ui::UiError::NotOnThisPlatform) => {},
            Err(err) => log::warn!("[{}] {key} holds nothing: {err:?}", self.plugin.name),
         }
      }
   }

   fn held(&mut self, holding: Holding) -> Resource<Held> {
      self
         .table
         .push(Held(holding))
         .expect("a fresh table entry fits")
   }
}

const fn kind_of(component: &ui::Component) -> u8 {
   match component {
      ui::Component::Row(_) => 0,
      ui::Component::Column(_) => 1,
      ui::Component::Text(_) => 2,
      ui::Component::Button(_) => 3,
      ui::Component::Input(_) => 4,
      ui::Component::Scroll(_) => 5,
      ui::Component::Image(_) => 6,
      ui::Component::Icon(_) => 7,
      ui::Component::Toggle(_) => 8,
      ui::Component::Divider => 9,
   }
}

impl From<Icon> for IconSpec {
   fn from(icon: Icon) -> Self {
      match icon {
         Icon::Mana(name) => Self::Mana(name),
         Icon::Svg(svg) => Self::Svg(svg),
         Icon::Url(url) => Self::Url(url),
      }
   }
}

pub(crate) fn icon_uri(icon: &Icon) -> Option<&str> {
   match icon {
      Icon::Url(url) => Some(url),
      Icon::Mana(_) | Icon::Svg(_) => None,
   }
}

impl Guest {
   fn allowed(&self, component: &ui::Component) -> Result<(), ui::UiError> {
      let uri = match component {
         ui::Component::Image(image) => Some(image.url.as_str()),
         ui::Component::Icon(icon) => icon_uri(icon),
         ui::Component::Button(button) => button.icon.as_ref().and_then(icon_uri),
         _ => None,
      };
      match uri {
         Some(uri) if !self.plugin.permissions.image(uri) => Err(ui::UiError::Refused),
         _ => Ok(()),
      }
   }
}

fn button_of(component: &ui::Component) -> Option<ButtonSpec> {
   let ui::Component::Button(button) = component else {
      return None;
   };
   Some(ButtonSpec {
      label:    button.label.clone(),
      icon:     button.icon.clone().map(IconSpec::from),
      active:   button.active,
      disabled: button.disabled,
   })
}

pub(crate) const fn refusal(refused: UiRefusal) -> ui::UiError {
   match refused {
      UiRefusal::NotOnThisPlatform => ui::UiError::NotOnThisPlatform,
      UiRefusal::NotFoundInThisBuild => ui::UiError::NotFoundInThisBuild,
      UiRefusal::Failed => ui::UiError::Failed,
   }
}

impl ui::HostNode for Guest {
   fn create(&mut self, tag: u32, component: ui::Component) -> Result<Resource<Node>, ui::UiError> {
      self.allowed(&component)?;
      self
         .table
         .push(Node(NodeData::new(tag, component)))
         .map_err(|_| ui::UiError::NotOnThisPlatform)
   }

   fn update(&mut self, node: Resource<Node>, component: ui::Component) -> Result<(), ui::UiError> {
      self.allowed(&component)?;
      let tree = self.tree(&node)?;
      let mut data = lock(&tree);
      if kind_of(&data.component) != kind_of(&component) {
         return Err(ui::UiError::WrongKind);
      }
      data.component = component;
      let mounted = data.mounted.zip(button_of(&data.component));
      drop(data);
      if let (Some((id, button)), Some(platform)) = (mounted, crate::platform()) {
         platform.update_button(id, &button);
      }
      pages::redraw(&tree);
      Ok(())
   }

   fn insert(&mut self, node: Resource<Node>, child: Resource<Node>, before: Option<Resource<Node>>) {
      let (Ok(parent), Ok(child)) = (self.tree(&node), self.tree(&child)) else {
         return;
      };
      let before = before.and_then(|before| self.tree(&before).ok());
      if Arc::ptr_eq(&parent, &child) || lock(&child).page.is_some() {
         return;
      }
      let old = lock(&child).parent.upgrade();
      if let Some(old) = old {
         lock(&old).children.retain(|known| !Arc::ptr_eq(known, &child));
         pages::redraw(&old);
      }
      lock(&child).parent = Arc::downgrade(&parent);
      let mut data = lock(&parent);
      let at = before
         .and_then(|before| data.children.iter().position(|known| Arc::ptr_eq(known, &before)))
         .unwrap_or(data.children.len());
      data.children.insert(at, child);
      drop(data);
      pages::redraw(&parent);
   }

   fn remove(&mut self, node: Resource<Node>, child: Resource<Node>) {
      let (Ok(parent), Ok(child)) = (self.tree(&node), self.tree(&child)) else {
         return;
      };
      let mut data = lock(&parent);
      let before = data.children.len();
      data.children.retain(|known| !Arc::ptr_eq(known, &child));
      let removed = data.children.len() != before;
      drop(data);
      if removed {
         lock(&child).parent = Weak::new();
         pages::redraw(&parent);
      }
   }

   fn set_input(&mut self, node: Resource<Node>, text: String) {
      let Ok(tree) = self.tree(&node) else {
         return;
      };
      lock(&tree).typed = Some(text);
      pages::redraw(&tree);
   }

   fn drop(&mut self, node: Resource<Node>) -> wasmtime::Result<()> {
      self.table.delete(node)?;
      Ok(())
   }
}

impl Guest {
   fn tree(&self, node: &Resource<Node>) -> Result<Arc<Mutex<NodeData>>, ui::UiError> {
      self
         .table
         .get(node)
         .map(|node| Arc::clone(&node.0))
         .map_err(|_| ui::UiError::NotOnThisPlatform)
   }
}

impl ui::HostMounted for Guest {
   fn drop(&mut self, mounted: Resource<Mounted>) -> wasmtime::Result<()> {
      self.table.delete(mounted)?;
      Ok(())
   }
}

impl ui::Host for Guest {
   fn mount(
      &mut self,
      slot: ui::Slot,
      root: Resource<Node>,
   ) -> Result<Resource<Mounted>, ui::UiError> {
      let slot = match slot {
         ui::Slot::ComposerActions => MountSlot::ComposerActions,
         ui::Slot::HeaderActions => MountSlot::HeaderActions,
         ui::Slot::ServerList => MountSlot::ServerList,
         ui::Slot::SettingsPage => return Err(ui::UiError::NotOnThisPlatform),
      };
      let platform = crate::platform().ok_or(ui::UiError::NotOnThisPlatform)?;
      let tree = self.tree(&root)?;
      let mut node = lock(&tree);
      let button = button_of(&node.component).ok_or(ui::UiError::NotOnThisPlatform)?;
      let id = next_id();
      platform
         .mount_button(&self.plugin.name, slot, id, &button)
         .map_err(refusal)?;
      node.mounted = Some(id);
      lock(&MOUNTS).insert(id, Mount {
         plugin: self.plugin.name.clone(),
         tag:    node.tag,
      });
      drop(node);
      self
         .table
         .push(Mounted::Button(id))
         .map_err(|_| ui::UiError::NotOnThisPlatform)
   }

   fn add_shortcut(
      &mut self,
      tag: u32,
      shortcut: ui::Shortcut,
   ) -> Result<Resource<Mounted>, ui::UiError> {
      let platform = crate::platform().ok_or(ui::UiError::NotOnThisPlatform)?;
      let key = match shortcut.key.as_bytes() {
         [key] if key.is_ascii_alphanumeric() => key.to_ascii_uppercase(),
         _ => return Err(ui::UiError::Invalid),
      };
      if !shortcut.ctrl && !shortcut.alt {
         return Err(ui::UiError::Invalid);
      }
      let id = next_id();
      platform
         .add_shortcut(id, ShortcutSpec {
            key,
            ctrl: shortcut.ctrl,
            shift: shortcut.shift,
            alt: shortcut.alt,
         })
         .map_err(refusal)?;
      lock(&MOUNTS).insert(id, Mount {
         plugin: self.plugin.name.clone(),
         tag,
      });
      self
         .table
         .push(Mounted::Shortcut(id))
         .map_err(|_| ui::UiError::Failed)
   }

   fn add_double_tap(&mut self, tag: u32) -> Result<Resource<Mounted>, ui::UiError> {
      let id = next_id();
      actions::add_tap(id, &self.plugin.name, tag)?;
      self
         .table
         .push(Mounted::DoubleTap(id))
         .map_err(|_| ui::UiError::Failed)
   }

   fn open_page(
      &mut self,
      title: String,
      root: Resource<Node>,
   ) -> Result<Resource<Mounted>, ui::UiError> {
      self.show_page(title, &root, None)
   }

   fn decorate(
      &mut self,
      tag: u32,
      decoration: ui::Decoration,
      priority: i32,
   ) -> Result<Resource<crate::wasm::decorations::Decorator>, ui::UiError> {
      self.add_decorator(tag, decoration.into(), priority, String::new())
   }

   fn add_profile_section(
      &mut self,
      tag: u32,
      title: String,
      priority: i32,
   ) -> Result<Resource<crate::wasm::decorations::Decorator>, ui::UiError> {
      self.add_decorator(tag, Decoration::ProfileSection, priority, title)
   }

   fn add_profile_tab(
      &mut self,
      tag: u32,
      title: String,
      priority: i32,
   ) -> Result<Resource<ProfileTab>, ui::UiError> {
      self.add_tab(tag, title, priority)
   }

   fn add_message_action(
      &mut self,
      tag: u32,
      action: ui::MessageAction,
   ) -> Result<Resource<crate::wasm::actions::Action>, ui::UiError> {
      self.add_action(tag, action)
   }

   fn current_place(&mut self) -> Place {
      place_here()
   }

   fn insert_composer(&mut self, text: String) -> Result<(), ui::UiError> {
      crate::platform()
         .ok_or(ui::UiError::NotOnThisPlatform)?
         .insert_composer(&text)
         .map_err(refusal)
   }

   fn toast(&mut self, text: String) {
      crate::toast(&text);
   }

   fn notify(&mut self, title: String, body: Option<String>, sticky: bool) {
      if let Some(platform) = crate::platform() {
         platform.banner(&self.plugin.name, &title, body.as_deref(), sticky);
      }
   }

   fn copy(&mut self, text: String) {
      if let Some(platform) = crate::platform()
         && let Err(refused) = platform.copy(&text)
      {
         log::warn!("[{}] copy: {refused:?}", self.plugin.name);
      }
   }

   fn open_url(&mut self, url: String) -> Result<(), ui::UiError> {
      if !self.plugin.permissions.link(&url) {
         return Err(ui::UiError::Refused);
      }
      crate::platform()
         .ok_or(ui::UiError::NotOnThisPlatform)?
         .open_url(&url)
         .map_err(refusal)
   }
}

pub(crate) fn place_here() -> Place {
   let here = crate::platform().map_or_default(crate::Platform::here);
   Place {
      channel: here.channel.and_then(|id| id.parse().ok()),
      guild:   here.guild.and_then(|id| id.parse().ok()),
   }
}

/// Sends a press to the plugin that mounted the button with platform id `id`.
pub fn pressed(id: u64) {
   let Some(host) = wasm_host() else {
      return;
   };
   let Some((plugin_name, tag)) = lock(&MOUNTS)
      .get(&id)
      .map(|mount| (mount.plugin.clone(), mount.tag))
   else {
      return;
   };
   let Some(plugin) = host.plugin(&plugin_name) else {
      return;
   };
   let place = place_here();
   plugin.run(Box::new(move |accessor, exports| {
      Box::pin(async move {
         match exports.ui.as_ref() {
            Some(handler) => {
               handler
                  .call_on_event(accessor, tag, UiEvent::Press, place)
                  .await
            },
            None => Ok(()),
         }
      })
   }));
}
