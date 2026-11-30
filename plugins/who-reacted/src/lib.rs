use std::cell::RefCell;

use exports::sunbird::plugin::ui_handler::Event;
use sunbird::plugin::{
   entities::Message,
   json::Value,
   log::{
      Level,
      write,
   },
   types::{
      Icon,
      Place,
   },
   ui::{
      Action,
      Align,
      Button,
      ButtonStyle,
      Choice,
      Component,
      MessageAction,
      Mounted,
      Node,
      Space,
      Stack,
      Text,
      TextStyle,
      add_message_action,
      choose,
      open_page,
      toast,
   },
};

#[derive(Clone, Copy, PartialEq, Eq, sunbird_sdk::Tag)]
enum Hook {
   Root,
   Next,
}

const PAGE_SIZE: usize = 50;

#[derive(sunbird_sdk::FromJson)]
struct Emoji {
   name: Option<String>,
   id:   Option<String>,
}

#[derive(sunbird_sdk::FromJson)]
struct CountDetails {
   normal: Option<i64>,
   burst:  Option<i64>,
}

#[derive(sunbird_sdk::FromJson)]
struct Reaction {
   emoji:         Emoji,
   count:         i64,
   count_details: Option<CountDetails>,
}

struct ReactionOption {
   key:   String,
   ty:    u8,
   label: String,
}

fn is_snowflake(value: &str) -> bool {
   !value.is_empty() && value.len() <= 20 && value.chars().all(|c| c.is_ascii_digit())
}

fn encode_component(value: &str) -> String {
   let mut out = String::new();
   for byte in value.bytes() {
      match byte {
         b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
            out.push(byte as char)
         },
         _ => out.push_str(&format!("%{byte:02X}")),
      }
   }
   out
}

fn choices(reactions: &[Reaction]) -> Vec<ReactionOption> {
   let mut out = Vec::new();
   for reaction in reactions {
      let Some(name) = reaction
         .emoji
         .name
         .as_deref()
         .filter(|name| !name.is_empty())
      else {
         continue;
      };
      if let Some(id) = reaction.emoji.id.as_deref()
         && !is_snowflake(id)
      {
         continue;
      }
      let label = match &reaction.emoji.id {
         Some(_) => format!(":{name}:"),
         None => name.to_owned(),
      };
      let key = match &reaction.emoji.id {
         Some(id) => encode_component(&format!("{name}:{id}")),
         None => encode_component(name),
      };
      let normal = reaction
         .count_details
         .as_ref()
         .and_then(|details| details.normal)
         .unwrap_or(reaction.count);
      let super_count = reaction
         .count_details
         .as_ref()
         .and_then(|details| details.burst)
         .unwrap_or(0);
      if normal > 0 {
         out.push(ReactionOption {
            key:   key.clone(),
            ty:    0,
            label: format!("{label} · {normal}"),
         });
      }
      if super_count > 0 {
         out.push(ReactionOption {
            key,
            ty: 1,
            label: format!("{label} · {super_count} super"),
         });
      }
   }
   out
}

fn display_name(user: &Value) -> String {
   let username = user
      .get("username")
      .and_then(|value| value.text())
      .unwrap_or_default();
   let discriminator = user
      .get("discriminator")
      .and_then(|value| value.text())
      .unwrap_or_default();
   let tag = if !discriminator.is_empty() && discriminator != "0" {
      format!("{username}#{discriminator}")
   } else {
      format!("@{username}")
   };
   let name = user
      .get("global_name")
      .and_then(|value| value.text())
      .map(|value| value.replace(['\r', '\n'], " ").trim().to_owned())
      .filter(|value| !value.is_empty());
   match name {
      Some(name) if name != username => format!("{name} ({tag})"),
      _ => tag,
   }
}

#[derive(sunbird_sdk::FromJson)]
struct MessagePayload {
   #[json(default)]
   reactions: Vec<Reaction>,
}

fn message_reactions(json: sunbird::plugin::json::Value) -> Option<Vec<Reaction>> {
   MessagePayload::from_json(json).map(|payload| payload.reactions)
}

fn stack(gap: Space, align: Align) -> Stack {
   Stack {
      gap,
      align,
      wrap: false,
   }
}

fn text_node(value: &str, style: TextStyle, tag: u32) -> Result<Node, String> {
   Node::create(
      tag,
      &Component::Text(Text {
         value: value.to_owned(),
         style,
         color: None,
      }),
   )
   .map_err(|err| err.name().to_owned())
}

struct Page {
   _mounted: Mounted,
   root:     Node,
   body:     Node,
   button:   Option<Node>,
   path:     String,
   key:      String,
   ty:       u8,
   after:    Option<String>,
}

thread_local! {
   static PAGE: RefCell<Option<Page>> = const { RefCell::new(None) };
   static ACTION: RefCell<Option<Action>> = const { RefCell::new(None) };
}

async fn fetch_users(path: &str, key: &str, ty: u8, after: Option<&str>) -> Result<String, String> {
   let mut query = format!("limit={PAGE_SIZE}&type={ty}");
   if let Some(after) = after {
      query.push_str(&format!("&after={after}"));
   }
   let response = sunbird::plugin::discord::get(format!("{path}/reactions/{key}?{query}"))
      .await
      .map_err(|err| err.name().to_owned())?;
   if !(200..300).contains(&response.status) {
      return Err(format!("reactions HTTP {}", response.status));
   }
   Ok(response.body)
}

async fn load_page() -> Result<(), String> {
   let Some((path, key, ty, after)) = PAGE.with_borrow(|page| {
      page.as_ref().map(|page| {
         (
            page.path.clone(),
            page.key.clone(),
            page.ty,
            page.after.clone(),
         )
      })
   }) else {
      return Err("no page".to_owned());
   };
   let body = fetch_users(&path, &key, ty, after.as_deref()).await?;
   let Some(users) = Value::parse(&body)
      .filter(|value| value.kind() == sunbird::plugin::json::Kind::Array)
      .map(|value| value.items())
   else {
      return Err("reactions JSON".to_owned());
   };
   PAGE.with_borrow_mut(|page| {
      let Some(page) = page.as_mut() else {
         return;
      };
      let text = users
         .iter()
         .map(display_name)
         .collect::<Vec<_>>()
         .join("\n");
      let text = if text.is_empty() {
         "No users on this page".to_owned()
      } else {
         text
      };
      let _ = page.body.update(&Component::Text(Text {
         value: text,
         style: TextStyle::Body,
         color: None,
      }));
      let next = users
         .last()
         .and_then(|user| user.get("id"))
         .and_then(|id| id.text());
      let has_more = users.len() == PAGE_SIZE
         && next
            .as_deref()
            .is_some_and(|value| Some(value) != page.after.as_deref() && is_snowflake(value));
      if has_more {
         page.after = next;
         if page.button.is_none() {
            match Node::create(
               u32::from(Hook::Next),
               &Component::Button(Button {
                  label:    "Next page".to_owned(),
                  icon:     None,
                  style:    ButtonStyle::Secondary,
                  active:   false,
                  disabled: false,
               }),
            ) {
               Ok(button) => {
                  page.root.insert(&button, None);
                  page.button = Some(button);
               },
               Err(err) => write(Level::Warn, &format!("who-reacted: button: {err:?}")),
            }
         }
      } else {
         page.after = None;
         if let Some(button) = page.button.take() {
            page.root.remove(&button);
         }
      }
   });
   Ok(())
}

async fn open_page_for(
   channel_id: &str,
   message_id: &str,
   option: &ReactionOption,
) -> Result<(), String> {
   let root = Node::create(
      u32::from(Hook::Root),
      &Component::Column(stack(Space::Md, Align::Stretch)),
   )
   .map_err(|err| err.name().to_owned())?;
   let body = text_node("Loading...", TextStyle::Body, 1)?;
   root.insert(&body, None);
   let mounted = open_page(&option.label, &root).map_err(|err| err.name().to_owned())?;
   PAGE.set(Some(Page {
      _mounted: mounted,
      root,
      body,
      button: None,
      path: format!("/channels/{channel_id}/messages/{message_id}"),
      key: option.key.clone(),
      ty: option.ty,
      after: None,
   }));
   if let Err(err) = load_page().await {
      write(Level::Warn, &format!("who-reacted: load failed: {err}"));
      toast("Could not load reactions");
   }
   Ok(())
}

struct WhoReacted;

#[sunbird_sdk::plugin(
   grants: [ discord_read ],
   tags: Hook,
   description: "Lists the users behind normal and super reactions from the message menu",
   version: "1.0.0",
   author: "sh-ayu",
)]
impl Plugin for WhoReacted {
   async fn init() -> Result<(), String> {
      let action = add_message_action(u32::from(Hook::Root), &MessageAction {
         row:         Choice {
            label:  "Who reacted?".to_owned(),
            icon:   Some(Icon::Mana("EmojiSmilingFaceWithSmilingEyes".to_owned())),
            danger: false,
         },
         priority:    0,
         conditional: true,
         children:    vec![],
      })
      .map_err(|err| err.name().to_owned())?;
      ACTION.set(Some(action));
      Ok(())
   }

   async fn ui_event(tag: Hook, event: Event, _place: Place) {
      match (tag, event) {
         (Hook::Root, Event::Dismissed) => {
            PAGE.set(None);
         },
         (Hook::Next, Event::Press) => {
            if let Err(err) = load_page().await {
               write(Level::Warn, &format!("who-reacted: load failed: {err}"));
               toast("Could not load reactions");
            }
         },
         _ => {},
      }
   }

   fn action_visible(_tag: Hook, message: &Message) -> bool {
      match message_reactions(message.json()) {
         Some(reactions) => !choices(&reactions).is_empty(),
         None => true,
      }
   }

   async fn message_action(_tag: Hook, _child: Option<u32>, message: &Message) {
      let Some(channel_id) = message.channel().map(|id| id.to_string()) else {
         return;
      };
      let Some(message_id) = message.id().map(|id| id.to_string()) else {
         return;
      };
      if !is_snowflake(&channel_id) || !is_snowflake(&message_id) {
         return;
      }
      let path = format!("/channels/{channel_id}/messages/{message_id}");

      let mut payload = message_reactions(message.json());
      if payload.is_none() {
         match sunbird::plugin::discord::get(path).await {
            Ok(response) if (200..300).contains(&response.status) => {
               payload = MessagePayload::parse(&response.body).map(|payload| payload.reactions);
            },
            Ok(response) => {
               toast(&format!("Could not load message ({})", response.status));
               return;
            },
            Err(_) => {
               toast("Could not load message");
               return;
            },
         }
      }
      let Some(reactions) = payload else {
         toast("Could not load message");
         return;
      };
      let options = choices(&reactions);
      if options.is_empty() {
         toast("No reactions to show");
         return;
      }
      let index = if options.len() == 1 {
         0
      } else {
         let choice_labels = options
            .iter()
            .map(|option| {
               Choice {
                  label:  option.label.clone(),
                  icon:   None,
                  danger: false,
               }
            })
            .collect::<Vec<_>>();
         let Some(picked) = choose(Some("Who reacted?".to_owned()), None, choice_labels).await
         else {
            return;
         };
         picked as usize
      };
      let Some(option) = options.into_iter().nth(index) else {
         return;
      };
      if let Err(err) = open_page_for(&channel_id, &message_id, &option).await {
         write(
            Level::Warn,
            &format!("who-reacted: open page failed: {err}"),
         );
      }
   }
}
