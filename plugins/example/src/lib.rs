use std::cell::RefCell;

use exports::sunbird::plugin::{
   commands_handler::Outcome,
   messages_handler::Verdict as SendVerdict,
   rewrite_handler::Verdict,
   ui_handler::Event,
};
use sunbird::plugin::{
   commands::{
      Command,
      register,
   },
   entities::Message,
   gateway::{
      Event as GatewayEvent,
      Filter,
      Payload,
      Subscription,
   },
   messages::{
      SendHook,
      hook_send,
   },
   regex::{
      Pattern,
      PatternFlags,
   },
   rewrite::intercept,
   storage,
   types::{
      Icon,
      Place,
   },
   ui::{
      Action,
      Button,
      ButtonStyle,
      Choice,
      Component,
      Decoration,
      Decorator,
      MessageAction,
      Mounted,
      Node,
      Piece,
      Rendered,
      Slot,
      add_message_action,
      add_profile_section,
      decorate,
      insert_composer,
      mount,
      toast,
   },
};

#[derive(sunbird_sdk::Settings)]
struct Options {
   #[setting(
      key = "shout",
      title = "Shout",
      description = "Upper-case incoming messages",
      default = true
   )]
   shout:  bool,
   #[setting(
      key = "suffix",
      title = "Suffix",
      description = "Appended to each message",
      default = "[phoenix]"
   )]
   suffix: String,
   #[setting(
      key = "every",
      title = "Every nth message",
      description = "Change 1 in this many",
      default = 1.0
   )]
   every:  f64,
}

#[derive(Clone, Copy, sunbird_sdk::Tag)]
enum Hook {
   Incoming,
   Header,
   Shrug,
   MessageId,
   CopyId,
   Profile,
   Echo,
   Send,
}

/// What the plugin holds. Dropping any of it takes it back down.
struct Held {
   _incoming: Subscription,
   _header:   (Node, Mounted),
   _shrug:    (Node, Mounted),
   _id:       Decorator,
   _copy:     Action,
   _profile:  Decorator,
   _echo:     Command,
   _send:     SendHook,
   typo:      Pattern,
}

thread_local! {
   static HELD: RefCell<Option<Held>> = const { RefCell::new(None) };
}

fn button(tag: Hook, label: &str, icon: &str) -> Result<(Node, Mounted), String> {
   let node = Node::create(tag.into(), &Component::Button(Button {
      label:    label.to_owned(),
      icon:     Some(Icon::Mana(icon.to_owned())),
      style:    ButtonStyle::Icon,
      active:   false,
      disabled: false,
   }))
   .map_err(|err| err.name().to_owned())?;
   let slot = match tag {
      Hook::Header => Slot::HeaderActions,
      _ => Slot::ComposerActions,
   };
   let mounted = mount(slot, &node).map_err(|err| err.name().to_owned())?;
   Ok((node, mounted))
}

fn text(text: String) -> Rendered {
   Rendered {
      pieces: vec![Piece {
         text,
         color: None,
         icons: Vec::new(),
      }],
      tint:   None,
   }
}

struct Example;

#[sunbird_sdk::plugin(
   tags: Hook,
   settings: Options,
   grants: [rewrite, messages],
   description: "Demo plugin covering settings, UI, gateway rewrites and slash commands",
   version: "0.2.0",
   author: "amaanq",
   enabled: false,
   unlisted: true,
)]
impl Plugin for Example {
   async fn init() -> Result<(), String> {
      let all = Filter {
         channel: None,
         guild:   None,
         author:  None,
      };
      let ui = |err: sunbird::plugin::ui::UiError| err.name().to_owned();
      let held = Held {
         _incoming: intercept(Hook::Incoming.into(), GatewayEvent::MessageCreate, all)
            .map_err(|err| err.name().to_owned())?,
         _header:   button(Hook::Header, "Example", "PuzzlePiecePlus")?,
         _shrug:    button(Hook::Shrug, "Shrug", "AngleBrackets")?,
         _id:       decorate(Hook::MessageId.into(), Decoration::MessageHeader, 0).map_err(ui)?,
         _copy:     add_message_action(Hook::CopyId.into(), &MessageAction {
            row:         Choice {
               label:  "Copy id to chat".to_owned(),
               icon:   Some(Icon::Mana("Id".to_owned())),
               danger: false,
            },
            priority:    0,
            conditional: false,
            children:    Vec::new(),
         })
         .map_err(ui)?,
         _profile:  add_profile_section(Hook::Profile.into(), "Phoenix", 0).map_err(ui)?,
         _echo:     register(
            Hook::Echo.into(),
            "echo",
            "Sends its arguments back to you only",
            None,
         )
         .map_err(|err| err.name().to_owned())?,
         _send:     hook_send(Hook::Send.into()),
         typo:      Pattern::parse(r"\bteh\b", PatternFlags::GLOBAL)?,
      };
      HELD.set(Some(held));
      Ok(())
   }

   fn rewrite(_tag: Hook, payload: &Payload) -> Verdict {
      let Some(content) = payload.content() else {
         return Verdict::Keep;
      };
      let options = Options::load();
      let seen = storage::get("seen")
         .and_then(|json| json.parse::<u64>().ok())
         .unwrap_or(0)
         + 1;
      let _ = storage::set("seen", &seen.to_string());
      #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "a small count")]
      let every = options.every.round().max(1.0) as u64;
      if !seen.is_multiple_of(every) {
         return Verdict::Keep;
      }
      let content = if options.shout { content.to_uppercase() } else { content };
      let _ = sunbird::plugin::rewrite::set_content(
         payload,
         &format!("{content} {} #{seen}", options.suffix),
      );
      Verdict::Keep
   }

   async fn ui_event(tag: Hook, event: Event, place: Place) {
      if !matches!(event, Event::Press) {
         return;
      }
      match tag {
         Hook::Header => {
            let channel = place.channel.map_or_else(String::new, |id| id.to_string());
            toast(&format!("header button pressed in {channel}"));
         },
         Hook::Shrug => {
            let _ = insert_composer(r"¯\_(ツ)_/¯");
         },
         _ => {},
      }
   }

   fn render(tag: Hook, id: u64) -> Option<Rendered> {
      match tag {
         Hook::MessageId => Some(text(format!("#{:04}", id % 10_000))),
         Hook::Profile => Some(text(format!("user {id}"))),
         _ => None,
      }
   }

   async fn message_action(_tag: Hook, _child: Option<u32>, message: &Message) {
      let author = message
         .author()
         .and_then(|author| author.username())
         .unwrap_or_else(|| "someone".to_owned());
      let id = message.id().unwrap_or(0);
      let _ = insert_composer(&format!("message {id} by {author}"));
   }

   async fn command(_tag: Hook, args: String, _place: Place) -> Outcome {
      Outcome::Reply(if args.is_empty() { "(nothing)".to_owned() } else { args })
   }

   fn send(_tag: Hook, text: String, _place: Place) -> SendVerdict {
      let fixed = HELD.with_borrow(|held| {
         held.as_ref().map(|held| held.typo.replace(&text, "the"))
      });
      match fixed {
         Some(fixed) if fixed != text => SendVerdict::Replace(fixed),
         _ => SendVerdict::Keep,
      }
   }
}
