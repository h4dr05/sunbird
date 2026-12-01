use std::cell::{
   Cell,
   RefCell,
};

use exports::sunbird::plugin::ui_handler::Event;
use sunbird::plugin::{
   discord::get,
   host::running_on,
   http::open_url,
   json::{
      Kind,
      Value,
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

struct Connection {
   service:  String,
   name:     String,
   id:       String,
   verified: bool,
}

impl Connection {
   fn read(row: &Value) -> Option<Self> {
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
   tag:      u32,
   _mounted: Mounted,
   actions:  Vec<(u32, Action)>,
}

thread_local! {
   static TAB: RefCell<Option<ProfileTab>> = const { RefCell::new(None) };
   static PAGE: RefCell<Option<Page>> = const { RefCell::new(None) };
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

async fn connections(user: u64) -> Option<Vec<Connection>> {
   let res = get(format!("/users/{user}/profile")).await.ok()?;
   if !(200..300).contains(&res.status) {
      return None;
   }
   let accounts = Value::parse(&res.body)?.get("connected_accounts")?;
   (accounts.kind() == Kind::Array).then(|| {
      accounts
         .items()
         .iter()
         .filter_map(Connection::read)
         .collect()
   })
}

async fn show(user: u64) -> Result<(), String> {
   let id = tag();
   let root = column(id)?;
   let loading = column(0)?;
   text(&loading, "Loading connections…", TextStyle::Muted)?;
   root.insert(&loading, None);
   PAGE.set(None);
   let mounted = TAB
      .with_borrow(|tab| tab.as_ref().map(|tab| tab.show(user, &root)))
      .ok_or("Connections tab unavailable")??;
   PAGE.set(Some(Page {
      tag:      id,
      _mounted: mounted,
      actions:  Vec::new(),
   }));

   let result = connections(user).await;
   if !PAGE.with_borrow(|page| page.as_ref().is_some_and(|p| p.tag == id)) {
      return Ok(());
   }

   let body = column(0)?;
   let mut actions = Vec::new();
   match result {
      Some(rows) if rows.is_empty() => text(&body, "No public connections.", TextStyle::Muted)?,
      Some(rows) => {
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
            button(&body, &mut actions, "Copy name", Action::CopyName(row.name))?;
         }
      },
      None => {
         text(
            &body,
            "Couldn't load public connections. Reopen to try again.",
            TextStyle::Muted,
         )?
      },
   }
   PAGE.with_borrow_mut(|page| {
      if let Some(p) = page {
         p.actions = actions;
      }
   });
   root.remove(&loading);
   root.insert(&body, None);
   Ok(())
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
      Ok(())
   }

   async fn ui_event(tag: u32, event: Event, _place: Place) {
      match event {
         Event::Opened(user) => {
            if show(user).await.is_err() {
               toast("Couldn't show connections");
            }
         },
         Event::Dismissed => {
            PAGE.with_borrow_mut(|page| {
               if page.as_ref().is_some_and(|p| p.tag == tag) {
                  *page = None;
               }
            })
         },
         Event::Press => {
            PAGE.with_borrow(|page| {
               let Some((_, action)) = page
                  .as_ref()
                  .and_then(|p| p.actions.iter().find(|(id, _)| *id == tag))
               else {
                  return;
               };
               match action {
                  Action::CopyName(name) => {
                     copy(name);
                     toast("Account name copied");
                  },
                  Action::ProfileLink(url) if mobile() => {
                     copy(url);
                     toast("Profile link copied");
                  },
                  Action::ProfileLink(url) => {
                     if open_url(url).is_err() {
                        toast("Couldn't open the profile.");
                     }
                  },
               }
            })
         },
         _ => {},
      }
   }
}
