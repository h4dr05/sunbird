use std::cell::RefCell;

use exports::sunbird::plugin::{
   messages_handler,
   rewrite_handler,
};
use sunbird::plugin::{
   gateway::{
      Event,
      Filter,
      Payload,
      Subscription,
   },
   messages::{
      SendHook,
      hook_send,
   },
   rewrite::{
      intercept,
      set_content,
   },
   types::Place,
};

const TRACKERS: [&str; 21] = [
   "ref_src",
   "ref_url",
   "fbclid",
   "gclid",
   "dclid",
   "gbraid",
   "wbraid",
   "msclkid",
   "yclid",
   "twclid",
   "ttclid",
   "igshid",
   "igsh",
   "mc_eid",
   "mc_cid",
   "_hsenc",
   "_hsmi",
   "mkt_tok",
   "oly_anon_id",
   "oly_enc_id",
   "vero_id",
];
const MORE_TRACKERS: [&str; 2] = ["wickedid", "__s"];
const SOCIAL: [&str; 3] = ["twitter.com", "x.com", "tiktok.com"];
const YOUTUBE: [&str; 2] = ["youtube.com", "youtu.be"];
const SHARED: [&str; 4] = ["youtube.com", "youtu.be", "spotify.com", "soundcloud.com"];

/// Whether `host` is one of `domains` or under one.
fn on(host: &str, domains: &[&str]) -> bool {
   domains.iter().any(|domain| {
      host == *domain
         || host
            .strip_suffix(domain)
            .is_some_and(|rest| rest.ends_with('.'))
   })
}

/// Short parameter names are tracking only on some hosts. Elsewhere they are
/// often real parameters, such as a YouTube start time.
fn tracker(key: &str, host: &str) -> bool {
   match key {
      "s" | "t" => on(host, &SOCIAL),
      "feature" | "pp" => on(host, &YOUTUBE),
      "si" => on(host, &SHARED),
      _ => key.starts_with("utm_") || TRACKERS.contains(&key) || MORE_TRACKERS.contains(&key),
   }
}

/// `%XX` escapes decoded, or `None` for a malformed escape or bad UTF-8.
fn percent_decoded(text: &str) -> Option<String> {
   let bytes = text.as_bytes();
   let mut out = Vec::with_capacity(bytes.len());
   let mut at = 0;
   while at < bytes.len() {
      if bytes[at] == b'%' {
         let hex = text.get(at + 1..at + 3)?;
         out.push(u8::from_str_radix(hex, 16).ok()?);
         at += 3;
      } else {
         out.push(bytes[at]);
         at += 1;
      }
   }
   String::from_utf8(out).ok()
}

fn clean(url: &str) -> String {
   let query = url.find('?');
   let hash = url.find('#');
   let Some(query) = query.filter(|query| hash.is_none_or(|hash| hash > *query)) else {
      return url.to_owned();
   };
   let end = hash.unwrap_or(url.len());
   let authority = url
      .find("//")
      .map_or("", |start| &url[start + 2..])
      .split(['/', '?', '#'])
      .next()
      .unwrap_or_default();
   let host = authority
      .rsplit('@')
      .next()
      .unwrap_or_default()
      .split(':')
      .next()
      .unwrap_or_default()
      .to_ascii_lowercase();
   let host = host.trim_end_matches('.');
   let pairs = url[query + 1..end].split('&').collect::<Vec<_>>();
   let kept = pairs
      .iter()
      .filter(|pair| {
         !pair.is_empty()
            && percent_decoded(pair.split('=').next().unwrap_or_default())
               .is_none_or(|key| !tracker(&key, host))
      })
      .copied()
      .collect::<Vec<_>>();
   if kept.len() == pairs.len() {
      return url.to_owned();
   }
   let mut cleaned = url[..query].to_owned();
   if !kept.is_empty() {
      cleaned.push('?');
      cleaned.push_str(&kept.join("&"));
   }
   cleaned.push_str(&url[end..]);
   cleaned
}

const fn stops(byte: u8) -> bool {
   byte.is_ascii_whitespace() || matches!(byte, b'<' | b'>' | b'(' | b')' | b'`' | b'|')
}

/// The length of the link starting at `text`, which starts with a scheme,
/// taking balanced parentheses like a Wikipedia URL.
fn link_length(text: &str) -> usize {
   let bytes = text.as_bytes();
   let mut at = 0;
   while at < bytes.len() {
      if !stops(bytes[at]) {
         at += 1;
         continue;
      }
      if bytes[at] != b'(' {
         break;
      }
      let inner = bytes[at + 1..]
         .iter()
         .position(|byte| stops(*byte))
         .map(|offset| at + 1 + offset);
      match inner {
         Some(close) if bytes[close] == b')' => at = close + 1,
         _ => break,
      }
   }
   at
}

/// The punctuation after a link that belongs to the sentence.
fn trailing(link: &str) -> usize {
   let mut rest = link;
   loop {
      if let Some(stripped) = rest.strip_suffix("**").or_else(|| rest.strip_suffix("~~")) {
         rest = stripped;
      } else if let Some(stripped) = rest.strip_suffix(['.', ',', '!', '?', ';', ':', ']']) {
         rest = stripped;
      } else {
         return link.len() - rest.len();
      }
   }
}

fn clean_links(text: &str) -> String {
   let mut out = String::with_capacity(text.len());
   let mut rest = text;
   loop {
      let lower = rest.to_ascii_lowercase();
      let start = [lower.find("https://"), lower.find("http://")]
         .into_iter()
         .flatten()
         .min();
      let Some(start) = start else {
         out.push_str(rest);
         return out;
      };
      out.push_str(&rest[..start]);
      let link = &rest[start..start + link_length(&rest[start..])];
      let (url, suffix) = link.split_at(link.len() - trailing(link));
      out.push_str(&clean(url));
      out.push_str(suffix);
      rest = &rest[start + link.len()..];
   }
}

/// The handles that keep the plugin's hooks registered.
struct Hooks {
   _rewrites: [Subscription; 2],
   _send:     SendHook,
}

thread_local! {
   static HOOKS: RefCell<Option<Hooks>> = const { RefCell::new(None) };
}

struct ClearUrls;

#[sunbird_sdk::plugin(
   grants: [rewrite, messages],
   description: "Removes tracking parameters from links you send and receive",
   version: "0.2.0",
   author: "amaanq",
)]
impl Plugin for ClearUrls {
   async fn init() -> Result<(), String> {
      let all = || {
         Filter {
            channel: None,
            guild:   None,
            author:  None,
         }
      };
      let create = intercept(0, Event::MessageCreate, all())?;
      let update = intercept(0, Event::MessageUpdate, all())?;
      HOOKS.set(Some(Hooks {
         _rewrites: [create, update],
         _send:     hook_send(0),
      }));
      Ok(())
   }

   fn rewrite(_tag: u32, payload: &Payload) -> rewrite_handler::Verdict {
      if let Some(content) = payload.content().filter(|content| content.contains('?')) {
         let cleaned = clean_links(&content);
         if cleaned != content {
            let _ = set_content(payload, &cleaned);
         }
      }
      rewrite_handler::Verdict::Keep
   }

   fn send(_tag: u32, text: String, _place: Place) -> messages_handler::Verdict {
      if !text.contains('?') {
         return messages_handler::Verdict::Keep;
      }
      let cleaned = clean_links(&text);
      if cleaned == text {
         messages_handler::Verdict::Keep
      } else {
         messages_handler::Verdict::Replace(cleaned)
      }
   }
}
