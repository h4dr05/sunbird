use std::cell::RefCell;

use sunbird::plugin::{
   entities::Message,
   host::current_user,
   ui::{
      Gesture,
      Mounted,
      add_double_tap,
   },
};

#[derive(sunbird_sdk::Settings)]
struct Options {
   #[setting(
      key = "reply",
      title = "Double-tap to reply",
      description = "Double-tap any message to start replying to it",
      default = true
   )]
   reply:    bool,
   #[setting(
      key = "editOwn",
      title = "Edit own messages",
      description = "Double-tap your own messages to edit them instead of replying",
      default = true
   )]
   edit_own: bool,
}

thread_local! {
   static TAPS: RefCell<Option<Mounted>> = const { RefCell::new(None) };
}

struct Taptap;

#[sunbird_sdk::plugin(
   settings: Options,
   grants: [],
   description: "Double-tap a message to reply, or your own to edit",
   version: "1.2.0",
   author: "mantikafasi",
)]
impl Plugin for Taptap {
   async fn init() -> Result<(), String> {
      let taps = add_double_tap(0).map_err(|err| err.name().to_owned())?;
      TAPS.set(Some(taps));
      Ok(())
   }

   fn double_tapped(_tag: u32, message: &Message) -> Option<Gesture> {
      let options = Options::load();
      let own = current_user().is_some_and(|me| {
         message
            .author()
            .and_then(|author| author.id())
            .is_some_and(|author| author == me)
      });
      if own && options.edit_own {
         Some(Gesture::Edit)
      } else {
         options.reply.then_some(Gesture::Reply)
      }
   }
}
