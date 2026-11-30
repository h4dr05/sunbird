//! `messages.hook-emoji-picks` and `hook-sticker-picks`: presses in the
//! picker under the message box, asked of wasm plugins.

use std::sync::Mutex;

use wasmtime::component::Resource;

use crate::{
   Picker,
   wasm::{
      Guest,
      bindings::sunbird::plugin::{
         messages,
         types::Place,
      },
      host,
      imports::next_id,
      lock,
   },
};

struct Pick {
   id:     u64,
   picker: Picker,
   plugin: String,
   tag:    u32,
}

static PICKS: Mutex<Vec<Pick>> = Mutex::new(Vec::new());

pub struct PickHook(u64);

impl Drop for PickHook {
   fn drop(&mut self) {
      let picker = {
         let mut picks = lock(&PICKS);
         let Some(at) = picks.iter().position(|pick| pick.id == self.0) else {
            return;
         };
         let picker = picks.remove(at).picker;
         (!picks.iter().any(|pick| pick.picker == picker)).then_some(picker)
      };
      if let Some(picker) = picker
         && let Some(platform) = crate::platform()
      {
         platform.pickers(picker, false);
      }
   }
}

impl Guest {
   pub(crate) fn hook_picks(&mut self, picker: Picker, tag: u32) -> Resource<PickHook> {
      let id = next_id();
      let first = {
         let mut picks = lock(&PICKS);
         let first = !picks.iter().any(|pick| pick.picker == picker);
         picks.push(Pick {
            id,
            picker,
            plugin: self.plugin.name.clone(),
            tag,
         });
         first
      };
      if first && let Some(platform) = crate::platform() {
         platform.pickers(picker, true);
      }
      self
         .table
         .push(PickHook(id))
         .expect("a fresh table entry fits")
   }
}

impl messages::HostPickHook for Guest {
   fn drop(&mut self, hook: Resource<PickHook>) -> wasmtime::Result<()> {
      self.table.delete(hook)?;
      Ok(())
   }
}

fn hooks(picker: Picker) -> Vec<(String, u32)> {
   lock(&PICKS)
      .iter()
      .filter(|pick| pick.picker == picker)
      .map(|pick| (pick.plugin.clone(), pick.tag))
      .collect()
}

/// What the first plugin to answer puts in the message box for a press on
/// custom emoji `emoji`.
#[must_use]
pub fn emoji(emoji: u64, channel: Option<u64>) -> Option<String> {
   let host = host()?;
   let place = Place {
      channel,
      guild: None,
   };
   hooks(Picker::Emoji).into_iter().find_map(|(name, tag)| {
      let plugin = host.plugin(&name)?;
      host
         .blocking(&plugin, async |accessor, exports| {
            match exports.messages.as_ref() {
               Some(handler) => handler.call_on_emoji_pick(accessor, tag, emoji, place).await,
               None => Ok(None),
            }
         })
         .flatten()
   })
}

/// Whether a plugin took the pick of sticker `sticker`.
#[must_use]
pub fn sticker(sticker: u64, channel: Option<u64>) -> bool {
   let Some(host) = host() else {
      return false;
   };
   let place = Place {
      channel,
      guild: None,
   };
   hooks(Picker::Sticker).into_iter().any(|(name, tag)| {
      host.plugin(&name).is_some_and(|plugin| {
         host
            .blocking(&plugin, async |accessor, exports| {
               match exports.messages.as_ref() {
                  Some(handler) => {
                     handler
                        .call_on_sticker_pick(accessor, tag, sticker, place)
                        .await
                  },
                  None => Ok(false),
               }
            })
            .unwrap_or(false)
      })
   })
}
