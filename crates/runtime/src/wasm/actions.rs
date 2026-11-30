//! `ui.add-message-action` and `ui.choose`: wasm plugins' rows in the
//! message long-press menu, and pickers.

use std::sync::{
   Mutex,
   atomic::{
      AtomicU64,
      Ordering,
   },
};

use futures::channel::oneshot;
use serde_json::Value as Json;
use wasmtime::component::{
   Accessor,
   HasSelf,
   Resource,
};

use crate::{
   ChoiceSpec,
   Gesture,
   IconSpec,
   WasmAction,
   wasm::{
      Guest,
      bindings::sunbird::plugin::ui,
      entities::{
         Doc,
         Lease,
      },
      host,
      imports::{
         icon_uri,
         refusal,
      },
      lock,
   },
};

struct Registration {
   action: WasmAction,
   tag:    u32,
}

static REGISTRATIONS: Mutex<Vec<Registration>> = Mutex::new(Vec::new());

/// A plugin's row, which it takes down when dropped.
pub struct Action(WasmAction);

impl Drop for Action {
   fn drop(&mut self) {
      lock(&REGISTRATIONS).retain(|registration| registration.action.id != self.0.id);
      if let Some(platform) = crate::platform() {
         platform.action_removed(&self.0);
      }
   }
}

impl ui::HostAction for Guest {
   fn drop(&mut self, action: Resource<Action>) -> wasmtime::Result<()> {
      self.table.delete(action)?;
      Ok(())
   }
}

impl Guest {
   /// `choice` for the platform, refused when its icon is on a host the
   /// plugin has no grant for.
   fn choice(&self, choice: ui::Choice) -> Result<ChoiceSpec, ui::UiError> {
      if choice
         .icon
         .as_ref()
         .and_then(icon_uri)
         .is_some_and(|uri| !self.plugin.permissions.image(uri))
      {
         return Err(ui::UiError::Refused);
      }
      Ok(ChoiceSpec {
         label:  choice.label,
         icon:   choice.icon.map(IconSpec::from),
         danger: choice.danger,
      })
   }

   pub(crate) fn add_action(
      &mut self,
      tag: u32,
      action: ui::MessageAction,
   ) -> Result<Resource<Action>, ui::UiError> {
      static NEXT: AtomicU64 = AtomicU64::new(1);
      let platform = crate::platform().ok_or(ui::UiError::NotOnThisPlatform)?;
      let action = WasmAction {
         id:          NEXT.fetch_add(1, Ordering::Relaxed),
         plugin:      self.plugin.name.clone(),
         row:         self.choice(action.row)?,
         priority:    action.priority,
         conditional: action.conditional,
         children:    action
            .children
            .into_iter()
            .map(|child| self.choice(child))
            .collect::<Result<_, _>>()?,
      };
      let resource = self
         .table
         .push(Action(action.clone()))
         .map_err(|_| ui::UiError::Failed)?;
      lock(&REGISTRATIONS).push(Registration {
         action: action.clone(),
         tag,
      });
      platform.action_added(&action);
      Ok(resource)
   }

   pub(crate) fn choices(&self, options: Vec<ui::Choice>) -> Result<Vec<ChoiceSpec>, ui::UiError> {
      options
         .into_iter()
         .map(|option| self.choice(option))
         .collect()
   }
}

impl<T: Send> ui::HostWithStore<T> for HasSelf<Guest> {
   async fn choose(
      accessor: &Accessor<T, Self>,
      title: Option<String>,
      message: Option<String>,
      options: Vec<ui::Choice>,
   ) -> Option<u32> {
      let options = accessor
         .with(|mut access| access.get().choices(options))
         .ok()?;
      let platform = crate::platform()?;
      let (tx, rx) = oneshot::channel();
      // The platform waits on the user, so it waits on its own thread.
      std::thread::Builder::new()
         .name("sunbird-wasm-choose".to_owned())
         .spawn(move || {
            let picked = platform
               .choose(title.as_deref(), message.as_deref(), &options)
               .inspect_err(|refused| log::warn!("choose: {:?}", refusal(*refused)))
               .ok()
               .flatten();
            let _ = tx.send(picked);
         })
         .ok()?;
      rx.await.ok().flatten()
   }
}

/// `tag` and plugin of action `id`.
fn registered(id: u64) -> Option<(String, u32)> {
   lock(&REGISTRATIONS)
      .iter()
      .find(|registration| registration.action.id == id)
      .map(|registration| (registration.action.plugin.clone(), registration.tag))
}

/// Plugins asking about double taps, as `(plugin, tag)` by mount id.
static TAPS: Mutex<Vec<(u64, String, u32)>> = Mutex::new(Vec::new());

pub(crate) fn add_tap(id: u64, plugin: &str, tag: u32) -> Result<(), ui::UiError> {
   let platform = crate::platform().ok_or(ui::UiError::NotOnThisPlatform)?;
   let first = lock(&TAPS).is_empty();
   if first {
      platform.double_taps(true).map_err(refusal)?;
   }
   lock(&TAPS).push((id, plugin.to_owned(), tag));
   Ok(())
}

pub(crate) fn remove_tap(id: u64) {
   let last = {
      let mut taps = lock(&TAPS);
      taps.retain(|(tap, ..)| *tap != id);
      taps.is_empty()
   };
   if last && let Some(platform) = crate::platform() {
      let _ = platform.double_taps(false);
   }
}

#[must_use]
pub fn double_tapped(message: &str) -> Option<Gesture> {
   let host = host()?;
   let taps = lock(&TAPS).clone();
   let lease = lease_of(message);
   let gesture = taps.into_iter().find_map(|(_, name, tag)| {
      let plugin = host.plugin(&name)?;
      let root = lease.root();
      host
         .blocking(&plugin, async |accessor, exports| {
            let Some(handler) = exports.ui.as_ref() else {
               return Ok(None);
            };
            let message = accessor.with(|mut access| access.get().table.push(root))?;
            let borrowed = Resource::new_borrow(message.rep());
            let gesture = handler.call_double_tapped(accessor, tag, borrowed).await;
            accessor.with(|mut access| access.get().table.delete(message))?;
            gesture
         })
         .flatten()
   });
   lease.end();
   gesture.map(|gesture| {
      match gesture {
         ui::Gesture::Reply => Gesture::Reply,
         ui::Gesture::Edit => Gesture::Edit,
      }
   })
}

fn lease_of(message: &str) -> Lease {
   let parsed = serde_json::from_str::<Json>(message).unwrap_or(Json::Null);
   Lease::new(&Doc::shared(parsed), false)
}

#[must_use]
pub fn visible(id: u64, message: &str) -> bool {
   let Some((name, tag)) = registered(id) else {
      return false;
   };
   let Some(host) = host() else {
      return false;
   };
   let Some(plugin) = host.plugin(&name) else {
      return false;
   };
   let lease = lease_of(message);
   let root = lease.root();
   let shown = host.blocking(&plugin, async |accessor, exports| {
      let Some(handler) = exports.ui.as_ref() else {
         return Ok(false);
      };
      let message = accessor.with(|mut access| access.get().table.push(root))?;
      let borrowed = Resource::new_borrow(message.rep());
      let shown = handler.call_action_visible(accessor, tag, borrowed).await;
      accessor.with(|mut access| access.get().table.delete(message))?;
      shown
   });
   lease.end();
   shown.unwrap_or(false)
}

pub fn press(id: u64, child: Option<u32>, message: &str) {
   let Some((name, tag)) = registered(id) else {
      return;
   };
   let Some(plugin) = host().and_then(|host| host.plugin(&name)) else {
      return;
   };
   let lease = lease_of(message);
   plugin.run(Box::new(move |accessor, instance| {
      Box::pin(async move {
         let Some(handler) = instance.ui.as_ref() else {
            return Ok(());
         };
         let root = lease.root();
         let message = accessor.with(|mut access| access.get().table.push(root))?;
         let borrowed = Resource::new_borrow(message.rep());
         let pressed = handler
            .call_on_message_action(accessor, tag, child, borrowed)
            .await;
         accessor.with(|mut access| access.get().table.delete(message))?;
         lease.end();
         pressed
      })
   }));
}
