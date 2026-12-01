use std::cell::RefCell;

use sunbird::plugin::{
   entities::{
      Message,
      MessageFlags,
   },
   types::Icon,
   ui::{
      Action,
      Choice,
      MessageAction,
      add_message_action,
      copy,
      open_url,
      toast,
   },
};

thread_local! {
   static ACTION: RefCell<Option<Action>> = const { RefCell::new(None) };
}

fn voice_url(message: &Message) -> Option<String> {
   if !message.flags().contains(MessageFlags::IS_VOICE_MESSAGE) {
      return None;
   }
   let url = message.attachments().first()?.url()?;
   [
      "https://cdn.discordapp.com/",
      "https://media.discordapp.net/",
   ]
   .iter()
   .any(|prefix| url.starts_with(prefix))
   .then_some(url)
}

struct VoiceDownload;

#[sunbird_sdk::plugin(
   grants: [],
   description: "Opens a voice message's audio in your browser to save it, or copies its link",
   version: "1.0.0",
   author: "hadros, amaanq",
)]
impl Plugin for VoiceDownload {
   async fn init() -> Result<(), String> {
      let action = add_message_action(0, &MessageAction {
         row:         Choice {
            label:  "Download voice message".to_owned(),
            icon:   Some(Icon::Mana("BrowserLink".to_owned())),
            danger: false,
         },
         priority:    0,
         conditional: true,
         children:    vec![],
      })
      .map_err(|err| err.name())?;
      ACTION.set(Some(action));
      Ok(())
   }

   fn action_visible(_tag: u32, message: &Message) -> bool {
      voice_url(message).is_some()
   }

   async fn message_action(_tag: u32, _child: Option<u32>, message: &Message) {
      let Some(url) = voice_url(message) else {
         toast("Voice message attachment unavailable");
         return;
      };
      if open_url(&url).is_err() {
         copy(&url);
         toast("Voice message link copied");
      }
   }
}
