//! Which `discord.endpoint` a request path is, and the ids in it.

use crate::{
   discord::RequestFilter,
   remote::percent_decode,
   wasm::bindings::sunbird::plugin::discord::{
      Endpoint,
      Method,
      Request,
   },
};

/// A request path taken apart.
#[derive(Default)]
struct Parts {
   endpoint: Option<Endpoint>,
   channel:  Option<u64>,
   guild:    Option<u64>,
   message:  Option<u64>,
   user:     Option<u64>,
}

impl Parts {
   fn of(path: &str, me: Option<u64>) -> Self {
      let id = |text: &str| text.parse::<u64>().ok();
      let segments = path.trim_start_matches('/').split('/').collect::<Vec<_>>();
      let (endpoint, mut parts) = match segments.as_slice() {
         ["channels", channel, "messages"] => (Endpoint::Messages, Self::channel(id(channel))),
         ["channels", channel, "messages", "search"]
         | ["channels", channel, "messages", "search", "tabs"] => {
            (Endpoint::Search, Self::channel(id(channel)))
         },
         ["channels", channel, "pins"] | ["channels", channel, "messages", "pins"] => {
            (Endpoint::Pins, Self::channel(id(channel)))
         },
         ["channels", channel, "messages", message] => {
            (Endpoint::Message, Self {
               message: id(message),
               ..Self::channel(id(channel))
            })
         },
         ["channels", channel, "attachments"] => {
            (Endpoint::Attachments, Self::channel(id(channel)))
         },
         ["channels", channel, "typing"] => (Endpoint::Typing, Self::channel(id(channel))),
         ["guilds", guild, "messages", "search"]
         | ["guilds", guild, "messages", "search", "tabs"] => {
            (Endpoint::Search, Self {
               guild: id(guild),
               ..Self::default()
            })
         },
         ["users", "@me", "messages", "search", "tabs"] => (Endpoint::Search, Self::default()),
         ["users", user, "profile"] => (Endpoint::Profile, Self::user(user, me)),
         ["users", user, "badges"] => (Endpoint::Badges, Self::user(user, me)),
         ["users", "@me", "relationships"] => (Endpoint::Relationships, Self::user("@me", me)),
         _ => return Self::default(),
      };
      parts.endpoint = Some(endpoint);
      parts
   }

   fn channel(channel: Option<u64>) -> Self {
      Self {
         channel,
         ..Self::default()
      }
   }

   fn user(user: &str, me: Option<u64>) -> Self {
      Self {
         user: if user == "@me" { me } else { user.parse().ok() },
         ..Self::default()
      }
   }
}

/// The request a hook sees for `method` on `path`.
#[must_use]
pub fn request(method: Method, path: &str) -> Request {
   let (bare, query) = path.split_once('?').unwrap_or((path, ""));
   let me = crate::state().and_then(|state| crate::store::current_user(&state.files_dir()));
   let parts = Parts::of(bare, me);
   Request {
      method,
      path: path.to_owned(),
      endpoint: parts.endpoint,
      channel: parts.channel,
      guild: parts.guild,
      message: parts.message,
      user: parts.user,
      query: query
         .split('&')
         .filter(|pair| !pair.is_empty())
         .map(|pair| {
            let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
            (percent_decode(name), percent_decode(value))
         })
         .collect(),
   }
}

/// Whether `path` is `endpoint`.
#[must_use]
pub fn is(endpoint: &Endpoint, path: &str) -> bool {
   let bare = path.split(['?', '#']).next().unwrap_or(path);
   if let Endpoint::Path(pattern) = endpoint {
      return bare.starts_with(&pattern.prefix)
         && pattern
            .suffix
            .as_deref()
            .is_none_or(|suffix| bare.ends_with(suffix));
   }
   Parts::of(bare, None)
      .endpoint
      .is_some_and(|parsed| std::mem::discriminant(&parsed) == std::mem::discriminant(endpoint))
}

/// A filter that lets through at least every path of `endpoint`, for the
/// runtime's hook lists. [`is`] narrows it to the endpoint itself.
#[must_use]
pub fn filter(method: Option<&str>, endpoint: &Endpoint) -> RequestFilter {
   let (prefix, suffix) = match endpoint {
      Endpoint::Path(pattern) => (pattern.prefix.as_str(), pattern.suffix.as_deref()),
      Endpoint::Messages => ("/channels/", Some("/messages")),
      Endpoint::Message | Endpoint::Pins => ("/channels/", None),
      Endpoint::Search => ("/", None),
      Endpoint::Attachments => ("/channels/", Some("/attachments")),
      Endpoint::Typing => ("/channels/", Some("/typing")),
      Endpoint::Profile => ("/users/", Some("/profile")),
      Endpoint::Badges => ("/users/", Some("/badges")),
      Endpoint::Relationships => ("/users/@me/relationships", None),
   };
   RequestFilter {
      method:        method.map(str::to_owned),
      path_prefix:   Some(prefix.to_owned()),
      path_suffix:   suffix.map(str::to_owned),
      path_includes: matches!(endpoint, Endpoint::Search).then(|| "/messages/search".to_owned()),
   }
}
