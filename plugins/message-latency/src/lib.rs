use std::cell::RefCell;

use exports::sunbird::plugin::rewrite_handler;
use sunbird::plugin::{
   gateway::{
      Event,
      Filter,
      Payload,
      Subscription,
   },
   rewrite::{
      intercept,
      set_content,
   },
};

#[derive(sunbird_sdk::Settings)]
struct Options {
   #[setting(
      key = "threshold",
      title = "Threshold",
      description = "Seconds a message must take to get marked",
      default = 2.0
   )]
   threshold: f64,
   #[setting(
      key = "showBots",
      title = "Mark bots",
      description = "Also mark messages sent by bots",
      default = false
   )]
   show_bots: bool,
}

const DISCORD_EPOCH: u64 = 1_420_070_400_000;
const DAY: u64 = 86_400_000;

thread_local! {
   static HOOK: RefCell<Option<Subscription>> = const { RefCell::new(None) };
}

fn sent_at(snowflake: u64) -> u64 {
   (snowflake >> 22) + DISCORD_EPOCH
}

fn digits(text: &str) -> bool {
   text.len() >= 17 && text.len() <= 20 && text.chars().all(|c| c.is_ascii_digit())
}

struct MessageLatency;

#[sunbird_sdk::plugin(settings: Options, grants: [rewrite], description: "Flags messages with high send latency", version: "0.2.0", author: "amaanq")]
impl Plugin for MessageLatency {
   async fn init() -> Result<(), String> {
      let hook = intercept(0, Event::MessageCreate, Filter {
         channel: None,
         guild:   None,
         author:  None,
      })?;
      HOOK.set(Some(hook));
      Ok(())
   }

   fn rewrite(_tag: u32, payload: &Payload) -> rewrite_handler::Verdict {
      let options = Options::load();
      let Some(message) = payload.message() else {
         return rewrite_handler::Verdict::Keep;
      };
      if !options.show_bots && message.author().is_some_and(|author| author.bot()) {
         return rewrite_handler::Verdict::Keep;
      }
      let Some(id) = message.id() else {
         return rewrite_handler::Verdict::Keep;
      };
      let Some(nonce) = message.nonce().and_then(|nonce| {
         if digits(&nonce) {
            nonce.parse().ok()
         } else {
            None
         }
      }) else {
         return rewrite_handler::Verdict::Keep;
      };
      let delay = sent_at(id).saturating_sub(sent_at(nonce));
      if delay < options.threshold as u64 * 1000 || delay > DAY {
         return rewrite_handler::Verdict::Keep;
      }
      let Some(content) = payload.content() else {
         return rewrite_handler::Verdict::Keep;
      };
      let marked = format!("{content}\n-# took {:.1}s to send", delay as f64 / 1000.0);
      let _ = set_content(payload, &marked);
      rewrite_handler::Verdict::Keep
   }
}
