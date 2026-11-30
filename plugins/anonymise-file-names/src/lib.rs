use std::cell::{
   Cell,
   RefCell,
};

use exports::sunbird::plugin::discord_write_handler;
use sunbird::plugin::{
   discord::{
      Endpoint,
      Interceptor,
      Method,
      Request,
      Route,
   },
   discord_write::intercept_requests,
   entities::Body,
   host::now,
};

#[derive(Clone, Copy, sunbird_sdk::Tag)]
enum Hook {
   Upload,
   Message,
   Edit,
}

thread_local! {
   static SEED: Cell<u64> = const { Cell::new(0) };
   static HOOKS: RefCell<Vec<Interceptor>> = const { RefCell::new(Vec::new()) };
}

struct Rng {
   state: u64,
}

impl Rng {
   fn new() -> Self {
      let state = SEED.with(|seed| {
         let state = seed.get();
         if state == 0 { now() | 1 } else { state }
      });
      Self { state }
   }

   fn next(&mut self) -> u64 {
      let mut x = self.state;
      x ^= x << 13;
      x ^= x >> 7;
      x ^= x << 17;
      self.state = x;
      SEED.with(|seed| seed.set(x));
      x
   }
}

fn base36(mut n: u64) -> String {
   let mut out = String::new();
   loop {
      let digit = (n % 36) as u8;
      out.push(if digit < 10 {
         b'0' + digit
      } else {
         b'a' + digit - 10
      } as char);
      n /= 36;
      if n == 0 {
         break;
      }
   }
   out.chars().rev().collect()
}

/// The `.ext` or `.tar.ext` ending of `filename`, at most 16 alphanumerics.
fn extension(filename: &str) -> Option<&str> {
   let dot = filename.rfind('.')?;
   let tail = &filename[dot + 1..];
   if tail.is_empty() || tail.len() > 16 || !tail.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
      return None;
   }
   let start = filename[..dot]
      .strip_suffix(".tar")
      .or_else(|| filename[..dot].strip_suffix(".TAR"))
      .map_or(dot, str::len);
   Some(&filename[start..])
}

fn anonymise(filename: &str, rng: &mut Rng) -> String {
   let suffix = extension(filename)
      .filter(|suffix| !filename.starts_with(suffix))
      .unwrap_or("");
   let random = format!("{:0>10}", base36(rng.next() % 36u64.pow(10)));
   format!("file-{random}{suffix}")
}

fn alias_pattern(name: &str) -> bool {
   let lower = name.to_ascii_lowercase();
   let Some(rest) = lower.strip_prefix("file-") else {
      return false;
   };
   let Some((id, ext)) = rest.split_once('.') else {
      return rest.len() == 10 && rest.chars().all(|c| c.is_ascii_alphanumeric());
   };
   if id.len() != 10 || !id.chars().all(|c| c.is_ascii_alphanumeric()) {
      return false;
   }
   let ext_lower = ext.to_ascii_lowercase();
   let ext_lower = ext_lower.strip_prefix("tar.").unwrap_or(&ext_lower);
   !ext_lower.is_empty()
      && ext_lower.len() <= 16
      && ext_lower.chars().all(|c| c.is_ascii_alphanumeric())
}

fn anonymise_attachments(body: &Body, rng: &mut Rng) -> bool {
   let mut changed = false;
   for attachment in body.uploads() {
      let Some(filename) = attachment.filename() else {
         continue;
      };
      if filename.is_empty() {
         continue;
      }
      let new = anonymise(&filename, rng);
      if attachment.set_filename(&new).is_ok() {
         changed = true;
      }
   }
   changed
}

fn rename_message_attachments(body: &Body) -> bool {
   let mut changed = false;
   for message in body.messages() {
      for attachment in message.attachments() {
         let Some(uploaded) = attachment.uploaded_filename() else {
            continue;
         };
         let Some(filename) = attachment.filename() else {
            continue;
         };
         let Some(name) = uploaded.rsplit('/').next() else {
            continue;
         };
         if !alias_pattern(name) {
            continue;
         }
         if filename == name && attachment.title().is_none() {
            continue;
         }
         if attachment.set_filename(name).is_ok() {
            let _ = attachment.clear_title();
            changed = true;
         }
      }
   }
   changed
}

struct AnonymiseFileNames;

#[sunbird_sdk::plugin(tags: Hook, grants: [discord_write], description: "Randomizes filenames of new Discord cloud attachments while keeping their extensions", version: "1.1.0", author: "sh-ayu, amaanq")]
impl Plugin for AnonymiseFileNames {
   async fn init() -> Result<(), String> {
      let upload = intercept_requests(Hook::Upload.into(), &Route {
         method:   Some(Method::Post),
         endpoint: Endpoint::Attachments,
      });
      let message = intercept_requests(Hook::Message.into(), &Route {
         method:   Some(Method::Post),
         endpoint: Endpoint::Messages,
      });
      let edit = intercept_requests(Hook::Edit.into(), &Route {
         method:   Some(Method::Patch),
         endpoint: Endpoint::Message,
      });
      HOOKS.set(vec![upload, message, edit]);
      Ok(())
   }

   fn discord_request(
      tag: Hook,
      _request: Request,
      body: &Body,
   ) -> discord_write_handler::RequestVerdict {
      let mut rng = Rng::new();
      match tag {
         Hook::Upload => anonymise_attachments(body, &mut rng),
         Hook::Message | Hook::Edit => rename_message_attachments(body),
      };
      discord_write_handler::RequestVerdict::Keep
   }
}
