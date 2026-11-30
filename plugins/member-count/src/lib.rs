use std::{
   cell::RefCell,
   collections::{
      HashMap,
      HashSet,
   },
};

use sunbird::plugin::{
   discord::get,
   discord_write::command,
   host::{
      defer,
      now,
      sleep,
   },
   json::Value,
   log::{
      Level,
      write,
   },
   ui::{
      Decoration,
      Decorator,
      Glyph,
      GlyphArt,
      Piece,
      Rendered,
      decorate,
   },
};

#[derive(Clone, Copy, sunbird_sdk::Tag)]
enum Hook {
   Tooltip,
}

const ONLINE: u32 = 0xFF23A55A;
const OFFLINE: u32 = 0xFF80848E;
const DOT: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><circle cx="12" cy="12" r="7"/></svg>"#;
const RING: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><path fill-rule="evenodd" d="M12 5a7 7 0 1 0 0 14a7 7 0 1 0 0-14zm0 2.6a4.4 4.4 0 1 1 0 8.8a4.4 4.4 0 1 1 0-8.8z"/></svg>"#;

const NBSP: char = '\u{a0}';

const SEPARATORS: [(&str, char); 23] = [
   ("fr", NBSP),
   ("cs", NBSP),
   ("fi", NBSP),
   ("hu", NBSP),
   ("no", NBSP),
   ("pl", NBSP),
   ("ru", NBSP),
   ("sv", NBSP),
   ("uk", NBSP),
   ("bg", NBSP),
   ("da", '.'),
   ("de", '.'),
   ("el", '.'),
   ("es", '.'),
   ("hr", '.'),
   ("id", '.'),
   ("it", '.'),
   ("lt", '.'),
   ("nl", '.'),
   ("pt", '.'),
   ("ro", '.'),
   ("tr", '.'),
   ("vi", '.'),
];

/// How long an online count is kept before the tooltip asks again.
const FRESH_MS: u64 = 5 * 60_000;
/// How long the pointer stays on a server before its online count is asked for.
const HOVER_MS: u32 = 1000;

#[derive(Clone, Default)]
struct Counts {
   members:   Option<u64>,
   online:    Option<u64>,
   /// When `online` came, 0 before it has.
   online_at: u64,
}

struct State {
   counts:    HashMap<u64, Counts>,
   /// Servers being counted, so a tooltip opening again does not count twice.
   counting:  HashSet<u64>,
   /// The server whose tooltip opened last.
   latest:    Option<u64>,
   separator: Option<char>,
   tooltip:   Option<Decorator>,
}

thread_local! {
   static STATE: RefCell<State> = RefCell::new(State {
      counts:    HashMap::new(),
      counting:  HashSet::new(),
      latest:    None,
      separator: None,
      tooltip:   None,
   });
}

fn number_of(record: &Value, key: &str) -> Option<u64> {
   record.get(key).and_then(|value| value.unsigned())
}

fn grouped(n: u64, separator: char) -> String {
   let digits = n.to_string();
   let mut out = String::new();
   for (index, digit) in digits.chars().enumerate() {
      if index > 0 && (digits.len() - index) % 3 == 0 {
         out.push(separator);
      }
      out.push(digit);
   }
   out
}

fn tooltip_row(guild: u64) -> Option<Rendered> {
   let (counts, separator) = STATE.with_borrow(|state| {
      (
         state.counts.get(&guild).cloned(),
         state.separator.unwrap_or(','),
      )
   });
   let counts = counts?;
   let members = counts.members?;
   let icon = |svg: &str, color: u32| {
      Piece {
         text:  String::new(),
         color: None,
         icons: vec![Glyph {
            art:   GlyphArt::Svg(svg.to_owned()),
            color: Some(color),
            uri:   None,
         }],
      }
   };
   let number = |n: u64, color: u32| {
      Piece {
         text:  grouped(n, separator),
         color: Some(color),
         icons: Vec::new(),
      }
   };
   let mut pieces = Vec::new();
   if let Some(online) = counts.online {
      pieces.push(icon(DOT, ONLINE));
      pieces.push(number(online, ONLINE));
      // A wider gap between the two counts than within each.
      pieces.push(Piece {
         text:  "  ".to_owned(),
         color: None,
         icons: Vec::new(),
      });
   }
   pieces.push(icon(RING, OFFLINE));
   pieces.push(number(members, OFFLINE));
   Some(Rendered { pieces, tint: None })
}

/// Discord's language, for the thousands separator. The client is up once a
/// tooltip opens, not yet when the plugin loads.
async fn localize() {
   let language = command("get_locale".to_owned(), "{}".to_owned())
      .await
      .ok()
      .and_then(|answer| Value::parse(&answer))
      .and_then(|answer| answer.get("locale"))
      .and_then(|value| value.text())
      .unwrap_or_default();
   let language = language.split('-').next().unwrap_or("");
   let separator = SEPARATORS
      .iter()
      .find(|(key, _)| *key == language)
      .map_or(',', |(_, separator)| *separator);
   STATE.with_borrow_mut(|state| state.separator = Some(separator));
}

fn update(guild: u64, change: impl FnOnce(&mut Counts)) {
   STATE.with_borrow_mut(|state| {
      change(state.counts.entry(guild).or_default());
      if let Some(tooltip) = &state.tooltip {
         tooltip.invalidate(Some(guild));
      }
   });
}

/// The total from the client's own store at once, then the online count from
/// the server's profile, which Discord's own Server Profile settings read, once
/// the pointer stays on the server for [`HOVER_MS`].
async fn count(guild: u64) -> Result<(), String> {
   if STATE.with_borrow(|state| state.separator.is_none()) {
      localize().await;
   }
   let local = command(
      "guild_member_counts".to_owned(),
      format!("{{\"guild_id\":\"{guild}\"}}"),
   )
   .await?;
   let local = Value::parse(&local).ok_or("guild member counts are not JSON")?;
   // The store knows who is online only in servers whose member list is open.
   let online = number_of(&local, "online");
   update(guild, |found| {
      found.members = number_of(&local, "members").or(found.members);
      if online.is_some() {
         found.online = online;
         found.online_at = now();
      }
   });
   if online.is_some() {
      return Ok(());
   }
   sleep(HOVER_MS).await;
   if STATE.with_borrow(|state| state.latest != Some(guild)) {
      return Ok(());
   }
   let res = get(format!("/guilds/{guild}/profile"))
      .await
      .map_err(|err| err.name().to_owned())?;
   if res.status != 200 {
      return Err(format!("HTTP {}", res.status));
   }
   let profile = Value::parse(&res.body).ok_or("server profile is not JSON")?;
   update(guild, |found| {
      found.members = number_of(&profile, "member_count").or(found.members);
      found.online = number_of(&profile, "online_count").or(found.online);
      found.online_at = now();
   });
   Ok(())
}

struct MemberCount;

#[sunbird_sdk::plugin(
   grants: [discord_write],
   description: "Shows how many members a server has, and how many are online, in its tooltip in the server list",
   version: "1.0.0",
   author: "acasamit",
   tags: Hook,
)]
impl Plugin for MemberCount {
   async fn init() -> Result<(), String> {
      let decorator = decorate(Hook::Tooltip.into(), Decoration::ServerTooltip, 0)?;
      STATE.with_borrow_mut(|state| state.tooltip = Some(decorator));
      Ok(())
   }

   fn render(_tag: Hook, id: u64) -> Option<Rendered> {
      let stale = STATE.with_borrow_mut(|state| {
         state.latest = Some(id);
         let fetched = state.counts.get(&id).map_or(0, |found| found.online_at);
         !state.counting.contains(&id) && now().saturating_sub(fetched) > FRESH_MS
      });
      if stale {
         STATE.with_borrow_mut(|state| state.counting.insert(id));
         defer(Hook::Tooltip.into(), id);
      }
      tooltip_row(id)
   }

   async fn deferred(_tag: Hook, id: u64) {
      if let Err(err) = count(id).await {
         write(Level::Warn, &format!("member-count: {err}"));
      }
      STATE.with_borrow_mut(|state| state.counting.remove(&id));
   }
}
