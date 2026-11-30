//! `ui.open-page`: a plugin's node tree drawn as a page of its own, redrawn
//! whenever a node in it changes.

use std::{
   collections::BTreeMap,
   sync::{
      Arc,
      Mutex,
      Weak,
      atomic::{
         AtomicU32,
         Ordering,
      },
   },
};

use wasmtime::component::Resource;

use crate::{
   Align,
   ButtonStyle,
   IconSpec,
   PageEvent,
   PageKind,
   PageNode,
   PageSpec,
   Space,
   TextStyle,
   WasmTab,
   wasm::{
      Guest,
      bindings::{
         exports::sunbird::plugin::ui_handler::Event as UiEvent,
         sunbird::plugin::ui,
      },
      host,
      imports::{
         Mounted,
         Node,
         next_id,
         place_here,
         refusal,
      },
      lock,
   },
};

/// A node as the host keeps it: a page holds its root, and each node holds
/// its children, so nodes outlive the handles the plugin drops.
pub struct NodeData {
   /// Names the node in drawings and [`PageEvent`]s, kept for its lifetime
   /// so a text box keeps its state while nodes around it change.
   key:                  u32,
   pub(crate) tag:       u32,
   pub(crate) component: ui::Component,
   pub(crate) children:  Vec<Arc<Mutex<Self>>>,
   pub(crate) parent:    Weak<Mutex<Self>>,
   /// The platform id while the node is mounted as a button slot's root.
   pub(crate) mounted:   Option<u64>,
   /// The page id while the node is an open page's root.
   pub(crate) page:      Option<u64>,
   /// What the user typed into an input, which replaces its `initial`.
   pub(crate) typed:     Option<String>,
}

impl NodeData {
   pub(crate) fn new(tag: u32, component: ui::Component) -> Arc<Mutex<Self>> {
      static NEXT: AtomicU32 = AtomicU32::new(0);

      Arc::new(Mutex::new(Self {
         key: NEXT.fetch_add(1, Ordering::Relaxed),
         tag,
         component,
         children: Vec::new(),
         parent: Weak::new(),
         mounted: None,
         page: None,
         typed: None,
      }))
   }
}

struct Page {
   plugin: String,
   title:  String,
   root:   Arc<Mutex<NodeData>>,
   /// The node behind each key of the last drawing.
   keys:   BTreeMap<u32, Weak<Mutex<NodeData>>>,
}

static PAGES: Mutex<BTreeMap<u64, Page>> = Mutex::new(BTreeMap::new());

/// `node`'s subtree as the platforms draw it, numbering nodes into `keys`.
fn draw(node: &Arc<Mutex<NodeData>>, keys: &mut BTreeMap<u32, Weak<Mutex<NodeData>>>) -> PageNode {
   let data = lock(node);
   let key = data.key;
   keys.insert(key, Arc::downgrade(node));
   let kind = kind(&data);
   let children = data.children.clone();
   drop(data);
   PageNode {
      key,
      kind,
      children: children.iter().map(|child| draw(child, keys)).collect(),
   }
}

fn kind(data: &NodeData) -> PageKind {
   match &data.component {
      ui::Component::Row(stack) => {
         PageKind::Row {
            gap:   stack.gap.into(),
            align: stack.align.into(),
            wrap:  stack.wrap,
         }
      },
      ui::Component::Column(stack) => {
         PageKind::Column {
            gap:   stack.gap.into(),
            align: stack.align.into(),
         }
      },
      ui::Component::Text(text) => {
         PageKind::Text {
            text:  text.value.clone(),
            style: text.style.into(),
            color: text.color,
         }
      },
      ui::Component::Button(button) => {
         PageKind::Button {
            label:    button.label.clone(),
            icon:     button.icon.clone().map(IconSpec::from),
            style:    button.style.into(),
            active:   button.active,
            disabled: button.disabled,
         }
      },
      ui::Component::Input(input) => {
         PageKind::Input {
            text:        data.typed.clone().unwrap_or_else(|| input.initial.clone()),
            placeholder: input.placeholder.clone(),
            search:      input.style == ui::InputStyle::Search,
            multiline:   input.multiline,
         }
      },
      ui::Component::Scroll(scroll) => {
         PageKind::Scroll {
            max_height: scroll.max_height,
            columns:    scroll.columns,
         }
      },
      ui::Component::Image(image) => {
         PageKind::Image {
            url:    image.url.clone(),
            width:  image.width,
            height: image.height,
         }
      },
      ui::Component::Icon(icon) => PageKind::Icon(icon.clone().into()),
      ui::Component::Toggle(toggle) => {
         PageKind::Toggle {
            label: toggle.label.clone(),
            on:    toggle.on,
         }
      },
      ui::Component::Divider => PageKind::Divider,
   }
}

impl From<ui::Space> for Space {
   fn from(space: ui::Space) -> Self {
      match space {
         ui::Space::None => Self::None,
         ui::Space::Xs => Self::Xs,
         ui::Space::Sm => Self::Sm,
         ui::Space::Md => Self::Md,
         ui::Space::Lg => Self::Lg,
         ui::Space::Xl => Self::Xl,
      }
   }
}

impl From<ui::Align> for Align {
   fn from(align: ui::Align) -> Self {
      match align {
         ui::Align::Start => Self::Start,
         ui::Align::Center => Self::Center,
         ui::Align::End => Self::End,
         ui::Align::Stretch => Self::Stretch,
      }
   }
}

impl From<ui::TextStyle> for TextStyle {
   fn from(style: ui::TextStyle) -> Self {
      match style {
         ui::TextStyle::Body => Self::Body,
         ui::TextStyle::Muted => Self::Muted,
         ui::TextStyle::Heading => Self::Heading,
         ui::TextStyle::Label => Self::Label,
         ui::TextStyle::Code => Self::Code,
      }
   }
}

impl From<ui::ButtonStyle> for ButtonStyle {
   fn from(style: ui::ButtonStyle) -> Self {
      match style {
         ui::ButtonStyle::Primary => Self::Primary,
         ui::ButtonStyle::Secondary => Self::Secondary,
         ui::ButtonStyle::Ghost => Self::Ghost,
         ui::ButtonStyle::Pill => Self::Pill,
         ui::ButtonStyle::Icon => Self::Icon,
         ui::ButtonStyle::Danger => Self::Danger,
      }
   }
}

/// The tree's root, following parents up from `node`.
fn root_of(node: &Arc<Mutex<NodeData>>) -> Arc<Mutex<NodeData>> {
   let mut at = Arc::clone(node);
   loop {
      let parent = lock(&at).parent.upgrade();
      match parent {
         Some(parent) => at = parent,
         None => return at,
      }
   }
}

/// Redraws the page `node` is on, if it is on one.
pub(crate) fn redraw(node: &Arc<Mutex<NodeData>>) {
   let root = root_of(node);
   let Some(id) = lock(&root).page else {
      return;
   };
   let mut keys = BTreeMap::new();
   let drawn = draw(&root, &mut keys);
   let mut pages = lock(&PAGES);
   let Some(page) = pages.get_mut(&id) else {
      return;
   };
   page.keys = keys;
   let spec = PageSpec {
      title: page.title.clone(),
      root:  drawn,
   };
   drop(pages);
   if let Some(platform) = crate::platform() {
      platform.update_page(id, &spec);
   }
}

impl Guest {
   /// Shows `root`'s tree as a page of its own, or with `tab` as that tab's
   /// page on the user's profile.
   pub(crate) fn show_page(
      &mut self,
      title: String,
      root: &Resource<Node>,
      tab: Option<(&WasmTab, u64)>,
   ) -> Result<Resource<Mounted>, ui::UiError> {
      let platform = crate::platform().ok_or(ui::UiError::NotOnThisPlatform)?;
      let tree = Arc::clone(
         &self
            .table
            .get(root)
            .map_err(|_| ui::UiError::NotOnThisPlatform)?
            .0,
      );
      if lock(&tree).page.is_some() || lock(&tree).parent.upgrade().is_some() {
         return Err(ui::UiError::WrongKind);
      }
      let id = next_id();
      let mut keys = BTreeMap::new();
      let spec = PageSpec {
         title: title.clone(),
         root:  draw(&tree, &mut keys),
      };
      lock(&PAGES).insert(id, Page {
         plugin: self.plugin.name.clone(),
         title,
         root: Arc::clone(&tree),
         keys,
      });
      let shown = match tab {
         Some((tab, user)) => platform.show_tab(tab, user, id, &spec),
         None => platform.open_page(id, &spec),
      };
      if let Err(refused) = shown {
         lock(&PAGES).remove(&id);
         return Err(refusal(refused));
      }
      lock(&tree).page = Some(id);
      self
         .table
         .push(Mounted::page(id))
         .map_err(|_| ui::UiError::NotOnThisPlatform)
   }
}

/// Forgets page `id`, closing it on screen when the plugin asked.
pub(crate) fn close(id: u64) {
   let Some(page) = lock(&PAGES).remove(&id) else {
      return;
   };
   lock(&page.root).page = None;
   if let Some(platform) = crate::platform() {
      platform.close_page(id);
   }
}

/// Sends what the user did on page `id` to the plugin that opened it.
pub fn event(id: u64, event: PageEvent) {
   let found = {
      let mut pages = lock(&PAGES);
      let Some(page) = pages.get(&id) else {
         return;
      };
      let node = match &event {
         PageEvent::Pressed(key) | PageEvent::Toggled(key, _) | PageEvent::Typed(key, _) => {
            page.keys.get(key).and_then(Weak::upgrade)
         },
         PageEvent::Dismissed => Some(Arc::clone(&page.root)),
      };
      let plugin = page.plugin.clone();
      let closed = matches!(event, PageEvent::Dismissed)
         .then(|| pages.remove(&id))
         .flatten();
      drop(pages);
      if let Some(page) = closed {
         lock(&page.root).page = None;
      }
      node.map(|node| (plugin, node))
   };
   let Some((plugin_name, node)) = found else {
      return;
   };
   let mut data = lock(&node);
   let tag = data.tag;
   let ui_event = match event {
      PageEvent::Pressed(_) => UiEvent::Press,
      PageEvent::Toggled(_, on) => UiEvent::Toggled(on),
      PageEvent::Typed(_, text) => {
         data.typed = Some(text.clone());
         UiEvent::Input(text)
      },
      PageEvent::Dismissed => UiEvent::Dismissed,
   };
   drop(data);
   let Some(plugin) = host().and_then(|host| host.plugin(&plugin_name)) else {
      return;
   };
   let place = place_here();
   plugin.run(Box::new(move |accessor, exports| {
      Box::pin(async move {
         match exports.ui.as_ref() {
            Some(handler) => handler.call_on_event(accessor, tag, ui_event, place).await,
            None => Ok(()),
         }
      })
   }));
}
