use std::{
   cell::{
      Cell,
      RefCell,
   },
   collections::VecDeque,
};

use exports::sunbird::plugin::ui_handler::Event;
use sunbird::plugin::{
   discord::{
      Interceptor,
      Method,
      Request,
      Route,
      observe,
   },
   entities::Body,
   host::{
      current_user,
      defer,
      now,
      running_on,
      sleep,
   },
   http::open_url,
   json::{
      Kind,
      Value,
   },
   log::{
      Level,
      write,
   },
   types::{
      Place,
      Platform,
   },
   ui::{
      Align,
      Button,
      ButtonStyle,
      Component,
      Mounted,
      Node,
      ProfileTab,
      Space,
      Stack,
      Text,
      TextStyle,
      add_profile_tab,
      copy,
      toast,
   },
};
use sunbird_sdk::Api;

struct Connection {
   service:  String,
   name:     String,
   id:       String,
   verified: bool,
}

impl Connection {
   fn read(row: &Value) -> Option<Self> {
      // The profile endpoint returns public partial connections; visibility can be
      // absent.
      if row
         .get("visibility")
         .is_some_and(|v| v.number() != Some(1.0))
      {
         return None;
      }
      let service = row.get("type")?.text().filter(|s| !s.is_empty())?;
      let name = row.get("name")?.text().filter(|s| !s.is_empty())?;
      Some(Self {
         service,
         name,
         id: row.get("id").and_then(|v| v.text()).unwrap_or_default(),
         verified: row.get("verified").and_then(|v| v.boolean()) == Some(true),
      })
   }

   fn provider(&self) -> &str {
      match self.service.as_str() {
         "github" => "GitHub",
         "reddit" => "Reddit",
         "twitch" => "Twitch",
         "spotify" => "Spotify",
         "steam" => "Steam",
         "twitter" => "X",
         "youtube" => "YouTube",
         "xbox" => "Xbox",
         "playstation" => "PlayStation Network",
         "battlenet" => "Battle.net",
         other => other,
      }
   }

   fn url(&self) -> Option<String> {
      let slug = |s: &str, extra: &[u8]| {
         !s.is_empty()
            && s
               .bytes()
               .all(|b| b.is_ascii_alphanumeric() || extra.contains(&b))
      };
      let numeric = !self.id.is_empty() && self.id.bytes().all(|b| b.is_ascii_digit());
      let (base, key) = match self.service.as_str() {
         "github" if slug(&self.name, b"-") => ("https://github.com/", &self.name),
         "reddit" if slug(&self.name, b"_-") => ("https://www.reddit.com/user/", &self.name),
         "twitch" if slug(&self.name, b"_") => ("https://www.twitch.tv/", &self.name),
         "spotify" if slug(&self.id, b"_-") => ("https://open.spotify.com/user/", &self.id),
         "steam" if numeric => ("https://steamcommunity.com/profiles/", &self.id),
         "twitter" if numeric => ("https://x.com/i/user/", &self.id),
         "youtube" if self.id.starts_with("UC") && self.id.len() == 24 && slug(&self.id, b"_-") => {
            ("https://www.youtube.com/channel/", &self.id)
         },
         _ => return None,
      };
      Some(format!("{base}{key}"))
   }
}

enum Action {
   CopyName(String),
   ProfileLink(String),
}

struct Page {
   user:     u64,
   tag:      u32,
   root:     Node,
   body:     Option<Node>,
   _mounted: Mounted,
   actions:  Vec<(u32, Action)>,
}

type Connections = Result<Vec<Connection>, &'static str>;
const PROFILE_LIMIT: usize = 32;

const FRESH_MS: u32 = 30_000;

struct Observation {
   sequence: u64,
   user:     u64,
   at:       u64,
   data:     Connections,
}

#[derive(Default)]
struct Profiles {
   viewer:          Option<u64>,
   watch:           Option<(u32, Interceptor)>,
   cache:           VecDeque<Observation>,
   evicted_through: u64,
   wake_at:         Option<u64>,
   pages:           VecDeque<Page>,
}

impl Profiles {
   fn sync_account(&mut self) {
      let viewer = current_user();
      if self.viewer == viewer && self.watch.is_some() {
         return;
      }
      self.pages.clear();
      self.cache.clear();
      self.evicted_through = 0;
      self.wake_at = None;
      self.viewer = viewer;
      // A response already in flight still carries the old registration's tag.
      let id = tag();
      self.watch = Some((
         id,
         observe(id, &Route {
            method:   Some(Method::Get),
            endpoint: Api::Profile.into(),
         }),
      ));
   }
}

thread_local! {
   static TAB: RefCell<Option<ProfileTab>> = const { RefCell::new(None) };
   static PROFILES: RefCell<Profiles> = RefCell::new(Profiles::default());
   static NEXT: Cell<u32> = const { Cell::new(1) };
}

fn tag() -> u32 {
   let next = NEXT.get();
   NEXT.set(next.wrapping_add(1).max(1));
   next
}

fn mobile() -> bool {
   matches!(running_on(), Platform::Android | Platform::Ios)
}

fn column(id: u32) -> Result<Node, String> {
   Ok(Node::create(
      id,
      &Component::Column(Stack {
         gap:   Space::Sm,
         align: Align::Stretch,
         wrap:  false,
      }),
   )?)
}

fn text(parent: &Node, value: &str, style: TextStyle) -> Result<(), String> {
   let node = Node::create(
      0,
      &Component::Text(Text {
         value: value.to_owned(),
         style,
         color: None,
      }),
   )?;
   parent.insert(&node, None);
   Ok(())
}

fn button(
   parent: &Node,
   actions: &mut Vec<(u32, Action)>,
   label: &str,
   action: Action,
) -> Result<(), String> {
   let id = tag();
   let node = Node::create(
      id,
      &Component::Button(Button {
         label:    label.to_owned(),
         icon:     None,
         style:    ButtonStyle::Secondary,
         active:   false,
         disabled: false,
      }),
   )?;
   parent.insert(&node, None);
   actions.push((id, action));
   Ok(())
}

fn connections(status: u16, body: &Body) -> Connections {
   if !(200..300).contains(&status) {
      return Err("Discord could not load this profile.");
   }
   let json = body
      .json()
      .ok_or("The profile response was not valid JSON.")?;
   let accounts = json
      .get("connected_accounts")
      .filter(|accounts| accounts.kind() == Kind::Array)
      .ok_or("The profile response did not contain a connections list.")?;
   Ok(accounts
      .items()
      .iter()
      .filter_map(Connection::read)
      .collect())
}

fn content(
   viewer: Option<u64>,
   data: Option<&Connections>,
) -> Result<(Node, Vec<(u32, Action)>), String> {
   let body = column(0)?;
   let mut actions = Vec::new();
   match data {
      None if viewer.is_none() => {
         text(
            &body,
            "Sign in to view public connections.",
            TextStyle::Muted,
         )?
      },
      None => {
         text(
            &body,
            "Open this user's Discord profile to load public connections.",
            TextStyle::Muted,
         )?
      },
      Some(Err(reason)) => text(&body, reason, TextStyle::Muted)?,
      Some(Ok(rows)) if rows.is_empty() => text(&body, "No public connections.", TextStyle::Muted)?,
      Some(Ok(rows)) => {
         for row in rows {
            let title = if row.verified {
               format!("{} · Verified", row.provider())
            } else {
               row.provider().to_owned()
            };
            text(&body, &title, TextStyle::Heading)?;
            text(&body, &row.name, TextStyle::Body)?;
            if let Some(url) = row.url() {
               let label = if mobile() {
                  "Copy profile link"
               } else {
                  "Open profile"
               };
               button(&body, &mut actions, label, Action::ProfileLink(url))?;
            }
            button(
               &body,
               &mut actions,
               "Copy name",
               Action::CopyName(row.name.clone()),
            )?;
         }
      },
   }
   Ok((body, actions))
}

impl Profiles {
   fn show(&mut self, user: u64) -> Result<(), String> {
      let data = self
         .cache
         .iter()
         .find(|entry| entry.user == user)
         .map(|entry| &entry.data);
      let (body, actions) = content(self.viewer, data)?;
      let id = tag();
      let root = column(id)?;
      root.insert(&body, None);
      let mounted = TAB
         .with_borrow(|tab| tab.as_ref().map(|tab| tab.show(user, &root)))
         .ok_or("Connections tab unavailable")??;
      self.pages.retain(|page| page.user != user);
      if self.pages.len() == PROFILE_LIMIT {
         self.pages.pop_front();
      }
      self.pages.push_back(Page {
         user,
         tag: id,
         root,
         body: Some(body),
         _mounted: mounted,
         actions,
      });
      Ok(())
   }

   fn redraw(&mut self, user: u64) {
      let Some(page) = self.pages.iter_mut().find(|page| page.user == user) else {
         return;
      };
      let data = self
         .cache
         .iter()
         .find(|entry| entry.user == user)
         .map(|entry| &entry.data);
      page.actions.clear();
      if let Some(old) = page.body.take() {
         page.root.remove(&old);
      }
      match content(self.viewer, data) {
         Ok((body, actions)) => {
            page.root.insert(&body, None);
            page.body = Some(body);
            page.actions = actions;
         },
         Err(err) => write(Level::Warn, &format!("Could not update Connections: {err}")),
      }
   }

   fn expire(&mut self) {
      let time = now();
      while let Some(index) = self.cache.iter().position(|entry| {
         time
            .checked_sub(entry.at)
            .is_none_or(|age| age >= u64::from(FRESH_MS))
      }) {
         if let Some(old) = self.cache.remove(index) {
            self.evicted_through = self.evicted_through.max(old.sequence);
            self.redraw(old.user);
         }
      }
   }

   fn received(&mut self, observation: Observation) {
      let user = observation.user;
      self.cache.retain(|entry| entry.user != user);
      let index = self
         .cache
         .partition_point(|entry| entry.sequence < observation.sequence);
      self.cache.insert(index, observation);
      if self.cache.len() > PROFILE_LIMIT
         && let Some(old) = self.cache.pop_front()
      {
         self.evicted_through = self.evicted_through.max(old.sequence);
         self.redraw(old.user);
      }
      self.redraw(user);
      self.schedule_expiry();
   }

   fn schedule_expiry(&mut self) {
      let Some(first) = self.cache.iter().map(|entry| entry.at).min() else {
         return;
      };
      let deadline = first.saturating_add(u64::from(FRESH_MS));
      if self.wake_at.is_none_or(|due| deadline < due) {
         self.wake_at = Some(deadline);
         defer(0, deadline);
      }
   }
}

struct ShowConnections;

#[sunbird_sdk::plugin(
   grants: [discord_read, http],
   description: "Shows public linked accounts on profiles, or from a message's Connections action on desktop",
   version: "1.0.0",
   author: "hadros, port of Vencord's ShowConnections by TheKodeToad",
)]
impl Plugin for ShowConnections {
   async fn init() -> Result<(), String> {
      TAB.set(Some(add_profile_tab(0, "Connections", 0)?));
      PROFILES.with_borrow_mut(Profiles::sync_account);
      Ok(())
   }

   async fn deferred(_tag: u32, deadline: u64) {
      if PROFILES.with_borrow(|profiles| profiles.wake_at != Some(deadline)) {
         return;
      }
      let delay = u32::try_from(deadline.saturating_sub(now())).unwrap_or(FRESH_MS);
      if delay > 0 {
         sleep(delay.min(FRESH_MS)).await;
      }
      PROFILES.with_borrow_mut(|profiles| {
         if profiles.wake_at == Some(deadline) {
            profiles.wake_at = None;
            profiles.sync_account();
            profiles.expire();
            profiles.schedule_expiry();
         }
      });
   }

   async fn discord_response(tag: u32, request: Request, status: u16, body: &Body) {
      PROFILES.with_borrow_mut(|profiles| {
         profiles.sync_account();
         let Some(user) = request.user else { return };
         if profiles.viewer.is_none() || !profiles.watch.as_ref().is_some_and(|(id, _)| *id == tag)
         {
            return;
         }
         profiles.expire();
         let at = now();
         let Some(timing) = body.request_timing() else {
            return;
         };
         if timing.age_ms >= u64::from(FRESH_MS)
            || timing.sequence <= profiles.evicted_through
            || profiles
               .cache
               .iter()
               .any(|entry| entry.user == user && entry.sequence >= timing.sequence)
         {
            return;
         }
         let data = connections(status, body);
         if let Err(reason) = &data {
            write(Level::Warn, &format!("{reason} (HTTP {status})"));
         }
         profiles.received(Observation {
            sequence: timing.sequence,
            at: at.saturating_sub(timing.age_ms),
            user,
            data,
         });
      });
   }

   async fn ui_event(tag: u32, event: Event, _place: Place) {
      PROFILES.with_borrow_mut(|profiles| {
         profiles.sync_account();
         profiles.expire();
         match event {
            Event::Opened(user) => {
               if let Err(err) = profiles.show(user) {
                  write(Level::Warn, &format!("Could not show Connections: {err}"));
                  toast("Couldn't show connections.");
               }
            },
            Event::Dismissed => profiles.pages.retain(|page| page.tag != tag),
            Event::Press => {
               let action = profiles
                  .pages
                  .iter()
                  .flat_map(|page| &page.actions)
                  .find(|(id, _)| *id == tag);
               match action.map(|(_, action)| action) {
                  Some(Action::CopyName(name)) => copy(name),
                  Some(Action::ProfileLink(url)) if mobile() => copy(url),
                  Some(Action::ProfileLink(url)) => {
                     if open_url(url).is_err() {
                        toast("Couldn't open the profile.");
                     }
                  },
                  None => {},
               }
            },
            _ => {},
         }
      });
   }
}
