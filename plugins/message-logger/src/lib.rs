use std::{
   cell::RefCell,
   collections::{
      HashMap,
      HashSet,
   },
};

use sunbird::plugin::{
   discord::{
      Endpoint,
      Method,
      Pattern,
      Request as DiscordRequest,
      Response,
      Route,
   },
   discord_write::intercept_responses,
   entities::{
      Attachment,
      Body,
      Message,
   },
   gateway::{
      Event,
      Filter,
      Payload,
      Subscription,
      subscribe,
   },
   host::{
      current_user,
      defer,
      now,
      running_on,
      sleep,
   },
   log::{
      Level,
      write,
   },
   rewrite::{
      enqueue,
      intercept,
      set_raw_json,
   },
   settings::{
      Kind,
      Spec,
      SwitchSpec,
   },
   storage,
   types::{
      Platform,
      Snowflake,
   },
   ui::{
      Decoration,
      Decorator,
      Piece,
      Rendered,
      decorate,
      toast,
   },
};

#[derive(sunbird_sdk::Settings)]
struct Options {
   #[setting(
      key = "keepDeleted",
      title = "Keep deleted messages",
      description = "Keep deleted messages, in red",
      default = true
   )]
   keep_deleted:         bool,
   #[setting(
      key = "keepEdits",
      title = "Keep edit history",
      description = "Show earlier versions under edited messages",
      default = true
   )]
   keep_edits:           bool,
   #[setting(
      key = "keepAttachments",
      title = "Keep removed attachments",
      description = "Leave attachments an edit took off the message in place",
      default = true
   )]
   keep_attachments:     bool,
   #[setting(
      key = "ignoreBots",
      title = "Ignore bots",
      description = "Skip messages sent by bots",
      default = true
   )]
   ignore_bots:          bool,
   #[setting(
      key = "ignoreUsers",
      title = "Ignored users",
      description = "User IDs separated by commas or spaces",
      default = ""
   )]
   ignore_users:         String,
   #[setting(
      key = "ignoreChannels",
      title = "Ignored channels",
      description = "Channel IDs separated by commas or spaces",
      default = ""
   )]
   ignore_channels:      String,
   #[setting(
      key = "ignoreGuilds",
      title = "Ignored servers",
      description = "Server IDs separated by commas or spaces",
      default = ""
   )]
   ignore_guilds:        String,
   #[setting(
      key = "keepAcrossRestarts",
      title = "Keep history across restarts",
      description = "Save deleted messages and edit history on this device. Turning it off erases \
                     what was saved",
      default = false
   )]
   keep_across_restarts: bool,
   #[setting(
      key = "daysToKeep",
      title = "Days to keep saved history",
      description = "0 keeps it until newer history pushes it out",
      default = 30.0
   )]
   days_to_keep:         f64,
}

#[derive(Clone, Copy, PartialEq, Eq, sunbird_sdk::Tag)]
enum Hook {
   History,
   Deleted,
   Create,
   Update,
   Delete,
   Bulk,
   Ready,
   MessagesGet,
   DeleteConfirm,
   Restore,
}

const EPHEMERAL: u64 = 64;
const RED: u32 = 0xFFF23F43;
const LIMIT: usize = 8192;
const RESTORE_DELAY_MS: u32 = 300;
const SAVED: &str = "history:";
const SAVED_LIMIT: usize = 512;
const SAVED_CHARS: usize = 1_000_000;
const DAY: u64 = 86_400_000;

#[derive(Clone, Debug, sunbird_sdk::FromJson, sunbird_sdk::ToJson)]
struct AttachmentData {
   id:       u64,
   filename: String,
}

#[derive(Clone, Debug, sunbird_sdk::FromJson, sunbird_sdk::ToJson)]
struct Change {
   text:    String,
   removed: bool,
   at:      u64,
}

#[derive(Clone, Debug, Default, sunbird_sdk::FromJson, sunbird_sdk::ToJson)]
struct Entry {
   #[json(default)]
   content:     String,
   #[json(default)]
   attachments: Vec<AttachmentData>,
   #[json(default)]
   changes:     Vec<Change>,
   deleted_at:  Option<u64>,
   channel:     Option<u64>,
   guild:       Option<u64>,
   author:      Option<u64>,
   message:     Option<String>,
   #[json(default)]
   repainted:   bool,
}

#[derive(Clone, Debug, sunbird_sdk::FromJson, sunbird_sdk::ToJson)]
struct SavedRow {
   id:          u64,
   content:     String,
   attachments: Vec<AttachmentData>,
   changes:     Vec<Change>,
   deleted_at:  Option<u64>,
   channel:     Option<u64>,
   guild:       Option<u64>,
   author:      Option<u64>,
   message:     Option<String>,
}

#[derive(sunbird_sdk::ToJson)]
struct AuthorLite {
   id:       Option<u64>,
   username: Option<String>,
   bot:      bool,
}

#[derive(sunbird_sdk::ToJson)]
struct AttachmentLite {
   id:           Option<u64>,
   filename:     Option<String>,
   content_type: Option<String>,
   url:          Option<String>,
   proxy_url:    Option<String>,
   title:        Option<String>,
   flags:        u64,
}

#[derive(sunbird_sdk::ToJson)]
struct MessageLite {
   id:          Option<u64>,
   channel_id:  Option<u64>,
   guild_id:    Option<u64>,
   content:     Option<String>,
   flags:       u64,
   nonce:       Option<String>,
   author:      Option<AuthorLite>,
   attachments: Vec<String>,
}

#[derive(sunbird_sdk::ToJson)]
struct RemovedAttachment {
   id:       u64,
   filename: String,
}

#[derive(sunbird_sdk::ToJson)]
struct Repainted {
   id:         u64,
   channel_id: Option<u64>,
   #[json(skip_if_none)]
   guild_id:   Option<u64>,
}

thread_local! {
   static STATE: RefCell<State> = RefCell::new(State::new());
   static HOOKS: RefCell<Vec<Subscription>> = const { RefCell::new(Vec::new()) };
   static INTERCEPTORS: RefCell<Vec<sunbird::plugin::discord::Interceptor>> = const { RefCell::new(Vec::new()) };
   static HISTORY: RefCell<Option<Decorator>> = const { RefCell::new(None) };
   static DELETED: RefCell<Option<Decorator>> = const { RefCell::new(None) };
}

struct State {
   seen:    HashMap<u64, Entry>,
   account: Option<u64>,
}

impl State {
   fn new() -> State {
      State {
         seen:    HashMap::new(),
         account: None,
      }
   }
}

fn is_desktop() -> bool {
   matches!(
      running_on(),
      Platform::Windows | Platform::Linux | Platform::Macos
   )
}

fn ids(text: &str) -> Vec<String> {
   text
      .split(|c: char| c == ',' || c.is_ascii_whitespace())
      .filter(|part| !part.is_empty())
      .map(String::from)
      .collect()
}

fn ignored_place(author: Option<u64>, channel: Option<u64>, guild: Option<u64>) -> bool {
   let options = Options::load();
   let users = ids(&options.ignore_users);
   let channels = ids(&options.ignore_channels);
   let guilds = ids(&options.ignore_guilds);
   (author.is_some_and(|id| users.contains(&id.to_string())))
      || (channel.is_some_and(|id| channels.contains(&id.to_string())))
      || (guild.is_some_and(|id| guilds.contains(&id.to_string())))
}

fn ignored(message: &Message) -> bool {
   let options = Options::load();
   if message.flags() & EPHEMERAL != 0 {
      return true;
   }
   if options.ignore_bots && message.author().is_some_and(|author| author.bot()) {
      return true;
   }
   ignored_place(
      message.author().and_then(|author| author.id()),
      message.channel(),
      message.guild(),
   )
}

fn attachment_json(attachment: &Attachment) -> String {
   let lite = AttachmentLite {
      id:           attachment.id(),
      filename:     attachment.filename(),
      content_type: attachment.content_type(),
      url:          attachment.url(),
      proxy_url:    attachment.proxy_url(),
      title:        attachment.title(),
      flags:        attachment.flags(),
   };
   lite.to_json()
}

fn message_json(message: &Message) -> String {
   let author = message.author().map(|author| {
      AuthorLite {
         id:       author.id(),
         username: author.username(),
         bot:      author.bot(),
      }
   });
   let lite = MessageLite {
      id: message.id(),
      channel_id: message.channel(),
      guild_id: message.guild(),
      content: message.content(),
      flags: message.flags(),
      nonce: message.nonce(),
      author,
      attachments: message.attachments().iter().map(attachment_json).collect(),
   };
   lite.to_json()
}

fn remember(message: &Message) {
   let Some(id) = message.id() else {
      return;
   };
   let Some(content) = message.content() else {
      return;
   };
   STATE.with_borrow_mut(|state| {
      if state.seen.len() >= LIMIT {
         let oldest = state.seen.keys().next().copied();
         if let Some(oldest) = oldest {
            state.seen.remove(&oldest);
         }
      }
      let entry = state.seen.entry(id).or_default();
      entry.content = content;
      entry.attachments = message
         .attachments()
         .iter()
         .filter_map(|attachment| {
            Some(AttachmentData {
               id:       attachment.id()?,
               filename: attachment.filename().unwrap_or_default(),
            })
         })
         .collect();
      entry.channel = message.channel().or(entry.channel);
      entry.guild = message.guild().or(entry.guild);
      entry.author = message
         .author()
         .and_then(|author| author.id())
         .or(entry.author);
      entry.message = Some(message_json(message));
   });
}

fn last_at(entry: &Entry) -> u64 {
   let mut at = entry.deleted_at.unwrap_or(0);
   for change in &entry.changes {
      at = at.max(change.at);
   }
   at
}

fn has_history(entry: &Entry) -> bool {
   entry.deleted_at.is_some() || !entry.changes.is_empty()
}

fn save() {
   let Some(account) = STATE.with_borrow(|state| state.account) else {
      return;
   };
   let options = Options::load();
   if !options.keep_across_restarts {
      return;
   }
   let days = if options.days_to_keep.is_finite() {
      options.days_to_keep.max(0.0).floor() as u64
   } else {
      30
   };
   let cutoff = if days > 0 {
      now().saturating_sub(days * DAY)
   } else {
      0
   };
   let mut rows = STATE.with_borrow(|state| {
      let mut rows = state
         .seen
         .iter()
         .filter(|(_, entry)| has_history(entry) && last_at(entry) >= cutoff)
         .map(|(id, entry)| {
            SavedRow {
               id:          id.to_owned(),
               content:     entry.content.clone(),
               attachments: entry.attachments.clone(),
               changes:     entry.changes.clone(),
               deleted_at:  entry.deleted_at,
               channel:     entry.channel,
               guild:       entry.guild,
               author:      entry.author,
               message:     if entry.deleted_at.is_some() {
                  entry.message.clone()
               } else {
                  None
               },
            }
         })
         .collect::<Vec<_>>();
      rows.sort_by_key(last_at_row);
      if rows.len() > SAVED_LIMIT {
         rows = rows.split_off(rows.len() - SAVED_LIMIT);
      }
      rows
   });
   while !rows.is_empty() && rows.to_json().len() > SAVED_CHARS {
      let drop = rows.len().div_ceil(8);
      rows.drain(..drop);
   }
   let key = format!("{SAVED}{account}");
   if rows.is_empty() {
      storage::delete(&key);
      return;
   }
   if let Err(err) = storage::set(&key, &rows.to_json()) {
      write(Level::Warn, &format!("saving history: {err}"));
   }
}

fn last_at_row(row: &SavedRow) -> u64 {
   let mut at = row.deleted_at.unwrap_or(0);
   for change in &row.changes {
      at = at.max(change.at);
   }
   at
}

fn erase() {
   for key in storage::keys() {
      if key.starts_with(SAVED) {
         storage::delete(&key);
      }
   }
}

fn bind(id: Option<u64>) {
   let Some(id) = id else {
      return;
   };
   let state = STATE.with_borrow_mut(|state| {
      if state.account == Some(id) {
         return None;
      }
      if state.account.is_some() {
         state.seen.clear();
      }
      state.account = Some(id);
      Some(())
   });
   if state.is_none() {
      return;
   }
   let options = Options::load();
   if !options.keep_across_restarts {
      return;
   }
   let key = format!("{SAVED}{id}");
   let Some(text) = storage::get(&key) else {
      return;
   };
   let Some(rows) = Vec::<SavedRow>::parse(&text) else {
      return;
   };
   STATE.with_borrow_mut(|state| {
      for row in rows {
         if state.seen.contains_key(&row.id) {
            continue;
         }
         if !row.changes.iter().all(|change| change.at > 0) {
            continue;
         }
         if ignored_place(row.author, row.channel, row.guild) {
            continue;
         }
         let message = row.message.filter(|message| {
            sunbird::plugin::json::Value::parse(message)
               .is_some_and(|value| value.get("id").and_then(|id| id.unsigned()) == Some(row.id))
         });
         state.seen.insert(row.id, Entry {
            content: row.content,
            attachments: row.attachments,
            changes: row.changes,
            deleted_at: row.deleted_at,
            channel: row.channel,
            guild: row.guild,
            author: row.author,
            message,
            repainted: false,
         });
      }
   });
}

fn read_account() {
   bind(current_user());
}

fn clock(at: u64) -> String {
   let secs = at / 1000;
   let hour = (secs / 3600) % 24;
   let minute = (secs / 60) % 60;
   format!("{hour:02}:{minute:02}")
}

fn history_text(entry: &Entry) -> String {
   entry
      .changes
      .iter()
      .map(|change| {
         if change.removed {
            format!("Removed {} · {}", change.text, clock(change.at))
         } else {
            format!(
               "{} · edited {}",
               if change.text.is_empty() {
                  "(empty)"
               } else {
                  &change.text
               },
               clock(change.at)
            )
         }
      })
      .collect::<Vec<_>>()
      .join("\n")
}

fn is_deleted(id: u64) -> bool {
   STATE.with_borrow(|state| {
      state
         .seen
         .get(&id)
         .is_some_and(|entry| entry.deleted_at.is_some())
   })
}

fn mark_deleted(id: u64, channel: Option<u64>, guild: Option<u64>) -> bool {
   let options = Options::load();
   let entry = STATE.with_borrow_mut(|state| {
      if let std::collections::hash_map::Entry::Vacant(entry) = state.seen.entry(id) {
         if !is_desktop() {
            return None;
         }
         if channel.is_some_and(|id| ids(&options.ignore_channels).contains(&id.to_string()))
            || guild.is_some_and(|id| ids(&options.ignore_guilds).contains(&id.to_string()))
         {
            return None;
         }
         entry.insert(Entry {
            content: String::new(),
            attachments: Vec::new(),
            changes: Vec::new(),
            deleted_at: None,
            channel,
            guild,
            author: None,
            message: None,
            repainted: false,
         });
         if state.seen.len() > LIMIT {
            let oldest = state.seen.keys().next().copied();
            if let Some(oldest) = oldest {
               state.seen.remove(&oldest);
            }
         }
      }
      state.seen.get_mut(&id).map(|entry| {
         if entry.deleted_at.is_none() {
            entry.deleted_at = Some(now());
            true
         } else {
            false
         }
      })
   });
   let Some(changed) = entry else {
      return false;
   };
   if changed {
      DELETED.with_borrow(|decorator| {
         if let Some(decorator) = decorator.as_ref() {
            decorator.invalidate(Some(id));
         }
      });
      let has_changes = STATE.with_borrow(|state| {
         state
            .seen
            .get(&id)
            .is_some_and(|entry| !entry.changes.is_empty())
      });
      if has_changes {
         HISTORY.with_borrow(|decorator| {
            if let Some(decorator) = decorator.as_ref() {
               decorator.invalidate(Some(id));
            }
         });
      }
   }
   if is_desktop() && channel.is_some() {
      let repainted = STATE.with_borrow_mut(|state| {
         let entry = state.seen.get_mut(&id);
         let Some(entry) = entry else {
            return false;
         };
         if entry.repainted {
            return false;
         }
         entry.repainted = true;
         true
      });
      if repainted {
         let payload = Repainted {
            id,
            channel_id: channel,
            guild_id: guild,
         };
         let _ = enqueue(Event::MessageUpdate, &payload.to_json());
      }
   }
   true
}

fn clear_saved() {
   let ids = STATE.with_borrow_mut(|state| {
      let mut ids = Vec::new();
      for (id, entry) in state.seen.iter() {
         if has_history(entry) {
            ids.push(*id);
         }
      }
      for id in &ids {
         state.seen.remove(id);
      }
      ids
   });
   for id in &ids {
      HISTORY.with_borrow(|decorator| {
         if let Some(decorator) = decorator.as_ref() {
            decorator.invalidate(Some(*id));
         }
      });
      DELETED.with_borrow(|decorator| {
         if let Some(decorator) = decorator.as_ref() {
            decorator.invalidate(Some(*id));
         }
      });
   }
   if let Some(account) = STATE.with_borrow(|state| state.account) {
      storage::delete(&format!("{SAVED}{account}"));
   }
   toast("Cleared the saved history");
}

fn query_pairs(request: &DiscordRequest) -> Vec<(String, String)> {
   request.query.clone()
}

fn deleted_in(
   channel_id: u64,
   page: &[sunbird::plugin::json::Value],
   query: &[(String, String)],
) -> Vec<sunbird::plugin::json::Value> {
   let options = Options::load();
   if !options.keep_deleted {
      return Vec::new();
   }
   let limit = query
      .iter()
      .find(|(key, _)| key == "limit")
      .and_then(|(_, value)| value.parse::<usize>().ok())
      .unwrap_or(50);
   let full = page.len() >= limit;
   let span = page
      .iter()
      .filter_map(|message| message.get("id").and_then(|id| id.unsigned()))
      .collect::<Vec<_>>();
   let oldest = span.iter().copied().min();
   let newest = span.iter().copied().max();
   let before = query
      .iter()
      .find(|(key, _)| key == "before")
      .map(|(_, value)| value.clone());
   let after = query
      .iter()
      .find(|(key, _)| key == "after")
      .map(|(_, value)| value.clone());
   let around = query
      .iter()
      .find(|(key, _)| key == "around")
      .map(|(_, value)| value.clone());
   let mut low = if full { oldest } else { None };
   let mut high: Option<u64> = None;
   if let Some(after) = after {
      if let Ok(after) = after.parse::<u64>() {
         low = Some(after);
         high = if full { newest } else { None };
      }
   } else if let Some(before) = before {
      if let Ok(before) = before.parse::<u64>() {
         high = Some(before);
      }
   } else if around.is_some() {
      low = oldest;
      high = newest;
   }
   let shown = page
      .iter()
      .filter_map(|message| message.get("id").and_then(|id| id.unsigned()))
      .collect::<HashSet<_>>();
   STATE.with_borrow(|state| {
      state
         .seen
         .iter()
         .filter(|(id, entry)| {
            if entry.deleted_at.is_none() {
               return false;
            }
            if entry.channel != Some(channel_id) {
               return false;
            }
            if shown.contains(id) {
               return false;
            }
            let at = **id;
            (low.is_none() || at > low.unwrap()) && (high.is_none() || at < high.unwrap())
         })
         .filter_map(|(_, entry)| {
            entry
               .message
               .clone()
               .and_then(|text| sunbird::plugin::json::Value::parse(&text))
         })
         .collect()
   })
}

fn newest_first(
   a: &sunbird::plugin::json::Value,
   b: &sunbird::plugin::json::Value,
) -> std::cmp::Ordering {
   let a_id = a.get("id").and_then(|id| id.unsigned()).unwrap_or(0);
   let b_id = b.get("id").and_then(|id| id.unsigned()).unwrap_or(0);
   b_id.cmp(&a_id)
}

struct MessageLogger;

#[sunbird_sdk::plugin(
   grants: [rewrite, discord_write],
   description: "Keeps deleted messages and edit history",
   version: "0.4.0",
   author: "amaanq",
   tags: Hook,
   settings: Options,
)]
impl Plugin for MessageLogger {
   async fn init() -> Result<(), String> {
      let options = Options::load();
      if !options.keep_across_restarts {
         erase();
      }

      let all = Filter {
         channel: None,
         guild:   None,
         author:  None,
      };
      let hooks = vec![
         intercept(Hook::Create.into(), Event::MessageCreate, all)?,
         intercept(Hook::Update.into(), Event::MessageUpdate, all)?,
         intercept(Hook::Delete.into(), Event::MessageDelete, all)?,
         intercept(Hook::Bulk.into(), Event::MessageDeleteBulk, all)?,
         subscribe(Hook::Ready.into(), Event::Ready, all)?,
      ];
      let history = decorate(Hook::History.into(), Decoration::MessageContent, 1)?;
      let deleted = decorate(Hook::Deleted.into(), Decoration::MessageContent, 1)?;
      HISTORY.set(Some(history));
      DELETED.set(Some(deleted));

      let messages_get = intercept_responses(Hook::MessagesGet.into(), &Route {
         method:   Some(Method::Get),
         endpoint: Endpoint::Messages,
      });
      let delete_confirm = intercept_responses(Hook::DeleteConfirm.into(), &Route {
         method:   Some(Method::Delete),
         endpoint: Endpoint::Path(Pattern {
            prefix: "/channels/".to_owned(),
            suffix: None,
         }),
      });
      INTERCEPTORS.set(vec![messages_get, delete_confirm]);
      HOOKS.set(hooks);

      define_settings();
      read_account();
      Ok(())
   }

   fn rewrite(tag: Hook, payload: &Payload) -> exports::sunbird::plugin::rewrite_handler::Verdict {
      use exports::sunbird::plugin::rewrite_handler::Verdict;
      match tag {
         Hook::Create => {
            let Some(message) = payload.message() else {
               return Verdict::Keep;
            };
            if message.id().is_some() && message.content().is_some() && !ignored(&message) {
               remember(&message);
            }
            Verdict::Keep
         },
         Hook::Update => {
            let Some(message) = payload.message() else {
               return Verdict::Keep;
            };
            let Some(id) = message.id() else {
               return Verdict::Keep;
            };
            let Some(channel) = message.channel() else {
               return Verdict::Keep;
            };
            let Some(content) = message.content() else {
               return Verdict::Keep;
            };
            if ignored(&message) {
               return Verdict::Keep;
            }
            let old = STATE.with_borrow(|state| state.seen.get(&id).cloned());
            let at = now();
            let mut removed = Vec::new();
            if let Some(old) = &old {
               let kept = message
                  .attachments()
                  .iter()
                  .filter_map(|attachment| attachment.id())
                  .collect::<HashSet<_>>();
               for attachment in &old.attachments {
                  if !kept.contains(&attachment.id) {
                     removed.push(attachment.clone());
                  }
               }
            }
            let mut changes = old
               .as_ref()
               .map(|entry| entry.changes.clone())
               .unwrap_or_default();
            let known = changes.len();
            if let Some(old) = &old
               && old.content != content
            {
               changes.push(Change {
                  text: old.content.clone(),
                  removed: false,
                  at,
               });
            }
            let keep_attachments = Options::load().keep_attachments;
            if !removed.is_empty() && keep_attachments {
               let Some(value) = sunbird::plugin::json::Value::parse(&message_json(&message))
               else {
                  return Verdict::Keep;
               };
               let mut attachments = value
                  .get("attachments")
                  .map(|value| value.items())
                  .unwrap_or_default();
               for attachment in &removed {
                  let lite = RemovedAttachment {
                     id:       attachment.id,
                     filename: attachment.filename.clone(),
                  };
                  if let Some(value) = sunbird::plugin::json::Value::parse(&lite.to_json()) {
                     attachments.push(value);
                  }
               }
               value.set("attachments", &attachments.to_json());
               let _ = set_raw_json(payload, &value.to_text());
               changes.push(Change {
                  text: removed
                     .iter()
                     .map(|attachment| attachment.filename.clone())
                     .collect::<Vec<_>>()
                     .join(", "),
                  removed: true,
                  at,
               });
            }
            STATE.with_borrow_mut(|state| {
               let entry = state.seen.entry(id).or_default();
               entry.content = content;
               entry.attachments = message
                  .attachments()
                  .iter()
                  .filter_map(|attachment| {
                     Some(AttachmentData {
                        id:       attachment.id()?,
                        filename: attachment.filename().unwrap_or_default(),
                     })
                  })
                  .collect();
               entry.channel = Some(channel);
               entry.guild = message.guild().or(entry.guild);
               entry.author = message
                  .author()
                  .and_then(|author| author.id())
                  .or(entry.author);
               entry.message = Some(message_json(&message));
               entry.changes = changes.clone();
            });
            if old.is_some() {
               HISTORY.with_borrow(|decorator| {
                  if let Some(decorator) = decorator.as_ref() {
                     decorator.invalidate(Some(id));
                  }
               });
            }
            if changes.len() != known {
               save();
            }
            Verdict::Keep
         },
         Hook::Delete => {
            let Some(message) = payload.message() else {
               return Verdict::Keep;
            };
            let Some(id) = message.id() else {
               return Verdict::Keep;
            };
            if !Options::load().keep_deleted {
               return Verdict::Keep;
            }
            if mark_deleted(id, message.channel(), message.guild()) {
               save();
            }
            if is_deleted(id) {
               Verdict::Drop
            } else {
               Verdict::Keep
            }
         },
         Hook::Bulk => {
            let bulk = payload.json();
            if !Options::load().keep_deleted {
               return Verdict::Keep;
            }
            let ids = bulk
               .get("ids")
               .map(|ids| ids.items())
               .unwrap_or_default()
               .iter()
               .filter_map(|id| id.unsigned())
               .collect::<Vec<_>>();
            let channel = bulk.get("channel_id").and_then(|id| id.unsigned());
            let guild = bulk.get("guild_id").and_then(|id| id.unsigned());
            let mut remaining = Vec::new();
            let mut marked = 0;
            for id in ids {
               if mark_deleted(id, channel, guild) {
                  marked += 1;
               } else {
                  remaining.push(id);
               }
            }
            if marked > 0 {
               save();
            }
            if remaining.is_empty() {
               return Verdict::Drop;
            }
            if marked > 0 {
               bulk.set("ids", &remaining.to_json());
               let _ = set_raw_json(payload, &bulk.to_text());
            }
            Verdict::Keep
         },
         _ => Verdict::Keep,
      }
   }

   async fn gateway_event(tag: Hook, _payload: &Payload) {
      if tag == Hook::Ready {
         read_account();
      }
   }

   fn render(tag: Hook, id: Snowflake) -> Option<Rendered> {
      bind(current_user());
      let entry = STATE.with_borrow(|state| state.seen.get(&id).cloned())?;
      match tag {
         Hook::History => {
            if !Options::load().keep_edits || entry.changes.is_empty() {
               return None;
            }
            let text = history_text(&entry);
            Some(Rendered {
               pieces: vec![Piece {
                  text,
                  color: if entry.deleted_at.is_some() {
                     Some(RED)
                  } else {
                     None
                  },
                  icons: Vec::new(),
               }],
               tint:   None,
            })
         },
         Hook::Deleted => {
            let at = entry.deleted_at?;
            Some(Rendered {
               pieces: vec![Piece {
                  text:  format!("Deleted · {}", clock(at)),
                  color: Some(RED),
                  icons: Vec::new(),
               }],
               tint:   Some(RED),
            })
         },
         _ => None,
      }
   }

   async fn discord_rewrite_response(
      tag: Hook,
      request: DiscordRequest,
      status: u16,
      body: &Body,
   ) -> Option<Response> {
      match tag {
         Hook::MessagesGet => {
            if !(200..300).contains(&status) {
               return None;
            }
            let text = body.text()?;
            let Some(list) = sunbird::plugin::json::Value::parse(&text) else {
               return None;
            };
            if list.kind() != sunbird::plugin::json::Kind::Array {
               return None;
            }
            let items = list.items();
            let page_len = items.len();
            let mut page = Vec::new();
            for item in items {
               let Some(id) = item.get("id").and_then(|id| id.unsigned()) else {
                  continue;
               };
               let Some(content) = item.get("content").and_then(|content| content.text()) else {
                  continue;
               };
               let _ = (id, content);
               page.push(item);
               let Some(message) = body
                  .messages()
                  .into_iter()
                  .find(|message| message.id() == Some(id))
               else {
                  continue;
               };
               if !ignored(&message) && !STATE.with_borrow(|state| state.seen.contains_key(&id)) {
                  remember(&message);
               }
            }
            if page.len() != page_len {
               return None;
            }
            let channel_id = request.channel.or_else(|| {
               request
                  .path
                  .split('?')
                  .next()
                  .and_then(|path| path.split('/').nth(2))
                  .and_then(|text| text.parse::<u64>().ok())
            })?;
            let kept = deleted_in(channel_id, &page, &query_pairs(&request));
            if kept.is_empty() {
               return None;
            }
            let mut merged = page;
            merged.extend(kept);
            merged.sort_by(newest_first);
            Some(Response {
               status,
               body: merged.to_json(),
            })
         },
         Hook::DeleteConfirm => {
            if !(200..300).contains(&status) || !Options::load().keep_deleted {
               return None;
            }
            let path = request.path.split('?').next().unwrap_or("");
            let parts = path.split('/').collect::<Vec<_>>();
            let channel_id = parts.get(2).and_then(|text| text.parse::<u64>().ok())?;
            let message_id = parts.get(4).and_then(|text| text.parse::<u64>().ok())?;
            if parts.len() != 5 {
               return None;
            }
            let message = STATE.with_borrow(|state| state.seen.get(&message_id).cloned())?;
            if message.channel != Some(channel_id) {
               return None;
            }
            // The gateway's MESSAGE_DELETE often lands first and marks it.
            if mark_deleted(message_id, Some(channel_id), message.guild) {
               save();
            } else if !is_deleted(message_id) {
               return None;
            }
            // Phoenix drops the message when it reads this 204, after the
            // handler returns, so the copy goes back once it has.
            defer(Hook::Restore.into(), message_id);
            None
         },
         _ => None,
      }
   }

   async fn deferred(tag: Hook, id: u64) {
      if !matches!(tag, Hook::Restore) {
         return;
      }
      sleep(RESTORE_DELAY_MS).await;
      let Some(restored) = STATE
         .with_borrow(|state| state.seen.get(&id)?.message.clone())
         .and_then(|message| sunbird::plugin::json::Value::parse(&message))
      else {
         return;
      };
      restored.set("nonce", "null");
      let _ = enqueue(Event::MessageCreate, &restored.to_text());
   }

   async fn setting_changed(key: OptionsKey, _settings: Options) {
      match key {
         OptionsKey::KeepAcrossRestarts => {
            if Options::load().keep_across_restarts {
               save();
            } else {
               erase();
            }
         },
         OptionsKey::DaysToKeep => save(),
         _ => {},
      }
   }

   async fn setting_pressed(key: String) {
      if key == "clearSaved" {
         clear_saved();
      }
   }
}

fn define_settings() {
   let options = Options::load();
   let _ = options;
   sunbird::plugin::settings::define(&[
      Spec {
         key:         "keepDeleted".to_owned(),
         title:       "Keep deleted messages".to_owned(),
         description: Some("Keep deleted messages, in red".to_owned()),
         kind:        Kind::Switch(SwitchSpec {
            default: true,
            holds:   None,
         }),
      },
      Spec {
         key:         "keepEdits".to_owned(),
         title:       "Keep edit history".to_owned(),
         description: Some("Show earlier versions under edited messages".to_owned()),
         kind:        Kind::Switch(SwitchSpec {
            default: true,
            holds:   None,
         }),
      },
      Spec {
         key:         "keepAttachments".to_owned(),
         title:       "Keep removed attachments".to_owned(),
         description: Some("Leave attachments an edit took off the message in place".to_owned()),
         kind:        Kind::Switch(SwitchSpec {
            default: true,
            holds:   None,
         }),
      },
      Spec {
         key:         "ignoreBots".to_owned(),
         title:       "Ignore bots".to_owned(),
         description: Some("Skip messages sent by bots".to_owned()),
         kind:        Kind::Switch(SwitchSpec {
            default: true,
            holds:   None,
         }),
      },
      Spec {
         key:         "ignoreUsers".to_owned(),
         title:       "Ignored users".to_owned(),
         description: Some("User IDs separated by commas or spaces".to_owned()),
         kind:        Kind::Text(String::new()),
      },
      Spec {
         key:         "ignoreChannels".to_owned(),
         title:       "Ignored channels".to_owned(),
         description: Some("Channel IDs separated by commas or spaces".to_owned()),
         kind:        Kind::Text(String::new()),
      },
      Spec {
         key:         "ignoreGuilds".to_owned(),
         title:       "Ignored servers".to_owned(),
         description: Some("Server IDs separated by commas or spaces".to_owned()),
         kind:        Kind::Text(String::new()),
      },
      Spec {
         key:         "keepAcrossRestarts".to_owned(),
         title:       "Keep history across restarts".to_owned(),
         description: Some(
            "Save deleted messages and edit history on this device. Turning it off erases what \
             was saved"
               .to_owned(),
         ),
         kind:        Kind::Switch(SwitchSpec {
            default: false,
            holds:   None,
         }),
      },
      Spec {
         key:         "daysToKeep".to_owned(),
         title:       "Days to keep saved history".to_owned(),
         description: Some("0 keeps it until newer history pushes it out".to_owned()),
         kind:        Kind::Number(30.0),
      },
      Spec {
         key:         "clearSaved".to_owned(),
         title:       "Clear saved history".to_owned(),
         description: None,
         kind:        Kind::Button(None),
      },
   ]);
}
