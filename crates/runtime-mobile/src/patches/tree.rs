//! Wasm plugins' pages: their node trees as views on a plugin full-screen
//! page, swapped in place when the tree changes.

use std::{
   collections::BTreeMap,
   sync::{
      Arc,
      LazyLock,
      Mutex,
      MutexGuard,
      PoisonError,
      atomic::{
         AtomicU32,
         Ordering,
      },
   },
};

use phoenix_runtime::{
   Align,
   ButtonStyle,
   IconSpec,
   PageEvent,
   PageKind,
   PageNode,
   PageSpec,
   TextStyle,
};
use phoenix_ui_mobile::{
   Prop,
   ViewKind,
   prop,
   templates,
};
use phoenix_wire::Value;

use crate::patches::{
   ContributionId,
   Draft,
   Handler,
   Outcome,
   Place,
   wasm::uri,
   worker::{
      Job,
      queue,
   },
};

const TEXT: i64 = 0xFFF6_F6F7;
const MUTED: i64 = 0xFF94_9BA4;
const ACCENT: i64 = 0xFF58_65F2;
const DANGER: i64 = 0xFFDA_373C;
const FILL: i64 = 0xFF4E_5058;
const LINE: i64 = 0x33F6_F6F7;

/// Phone page ids for wasm pages, clear of the ones JS pages count up from.
const FIRST_PAGE: u32 = 1 << 31;

/// The wasm host's page behind a phone page id.
struct Shown {
   id:  u64,
   tab: Option<TabPage>,
}

struct TabPage {
   contribution: ContributionId,
   place:        Place,
   root:         Arc<PageNode>,
}

static PAGES: LazyLock<Mutex<BTreeMap<u32, Shown>>> = LazyLock::new(Mutex::default);

fn pages() -> MutexGuard<'static, BTreeMap<u32, Shown>> {
   PAGES.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The most recently opened live page owns the tab until it closes.
pub(super) fn tab_tree(contribution: ContributionId, place: &Place) -> Option<Outcome> {
   pages().iter().rev().find_map(|(&page, shown)| {
      let tab = shown.tab.as_ref()?;
      (tab.contribution == contribution && tab.place == *place).then(|| {
         Outcome::Tree {
            page,
            root: Arc::clone(&tab.root),
         }
      })
   })
}

fn next_page() -> u32 {
   static NEXT: AtomicU32 = AtomicU32::new(FIRST_PAGE);

   NEXT.fetch_add(1, Ordering::Relaxed)
}

pub fn open(id: u64, page: &PageSpec) {
   let phone = next_page();
   pages().insert(phone, Shown { id, tab: None });
   queue(Job::OpenTree {
      id:    phone,
      title: page.title.clone(),
      root:  draft(phone, &page.root),
   });
}

/// Draws wasm page `id` as profile tab `tab`'s page on `user`'s profile.
pub fn show_tab(tab: ContributionId, user: u64, id: u64, page: &PageSpec) {
   let phone = next_page();
   let place = Place::User(Some(user.to_string()));
   pages().insert(phone, Shown {
      id,
      tab: Some(TabPage {
         contribution: tab,
         place:        place.clone(),
         root:         Arc::new(page.root.clone()),
      }),
   });
   queue(Job::TabChanged(place));
}

pub fn update(id: u64, page: &PageSpec) {
   let mut open = pages();
   let Some((&phone, shown)) = open.iter_mut().find(|(_, shown)| shown.id == id) else {
      return;
   };
   if let Some(tab) = &mut shown.tab {
      tab.root = Arc::new(page.root.clone());
      let place = tab.place.clone();
      drop(open);
      queue(Job::TabChanged(place));
   } else {
      drop(open);
      queue(Job::ReplaceTree {
         id:   phone,
         root: draft(phone, &page.root),
      });
   }
}

pub fn close(id: u64) {
   let removed = pages().extract_if(.., |_, shown| shown.id == id).next();
   if let Some((phone, shown)) = removed {
      match shown.tab {
         Some(tab) => queue(Job::TabChanged(tab.place)),
         None => queue(Job::ClosePage(phone)),
      }
   }
}

/// Whether phone page `page` belongs to a wasm plugin, telling it the user
/// closed the page when it does.
pub fn closed(page: u32) -> bool {
   if page < FIRST_PAGE {
      return false;
   }
   let shown = pages().remove(&page);
   if let Some(shown) = shown {
      if let Some(tab) = shown.tab {
         queue(Job::TabChanged(tab.place));
      }
      phoenix_runtime::wasm_page_event(shown.id, PageEvent::Dismissed);
   }
   true
}

/// Sends a press, a toggle or typing on phone page `page` to its plugin.
pub fn event(page: u32, event: PageEvent) {
   let id = pages().get(&page).map(|shown| shown.id);
   if let Some(id) = id {
      phoenix_runtime::wasm_page_event(id, event);
   }
}

fn str(text: &str) -> Value {
   Value::Str(text.to_owned())
}

const fn view(kind: ViewKind, props: Vec<(Prop, Value)>, kids: Vec<Draft>) -> Draft {
   Draft {
      kind,
      props,
      kids,
      press: None,
      src: None,
   }
}

const fn align(align: Align) -> &'static str {
   match align {
      Align::Start => "start",
      Align::Center => "center",
      Align::End => "end",
      Align::Stretch => "stretch",
   }
}

fn label(text: &str, size: f64, weight: i32, color: i64) -> Draft {
   view(
      ViewKind::Text,
      vec![
         (Prop::TEXT, str(text)),
         (Prop::COLOR, Value::I64(color)),
         (Prop::FONT_SIZE, Value::F64(size)),
         (prop!("fontWeight"), Value::I32(weight)),
         (Prop::LINE_HEIGHT, Value::F64(size + 6.0)),
         (Prop::SELECTABLE, Value::Bool(true)),
      ],
      Vec::new(),
   )
}

/// A label inside something pressable, which a selectable text would take
/// the press from.
fn caption(text: &str, size: f64, weight: i32, color: i64) -> Draft {
   let mut caption = label(text, size, weight, color);
   caption.set(Prop::SELECTABLE, None);
   caption
}

fn pressable(mut draft: Draft, label: &str, press: Handler) -> Draft {
   draft.set(Prop::ROLE, Some(str("button")));
   draft.set(Prop::ACCESSIBILITY_LABEL, Some(str(label)));
   draft.set(Prop::ON, Some(Value::Arr(vec![str("press")])));
   draft.press = Some(press);
   draft
}

/// `node` as views on phone page `page`.
pub fn draft(page: u32, node: &PageNode) -> Draft {
   let kids = || node.children.iter().map(|child| draft(page, child)).collect();
   match &node.kind {
      PageKind::Row { gap, align: at, wrap } => {
         let kind = if *wrap {
            ViewKind::Flow
         } else {
            ViewKind::View
         };
         view(
            kind,
            vec![
               (prop!("direction"), str("row")),
               (prop!("gap"), Value::F64(f64::from(gap.px()))),
               (prop!("align"), str(align(*at))),
            ],
            kids(),
         )
      },
      PageKind::Column { gap, align: at } => {
         view(
            ViewKind::View,
            vec![
               (prop!("direction"), str("column")),
               (prop!("width"), str("fill")),
               (prop!("gap"), Value::F64(f64::from(gap.px()))),
               (prop!("align"), str(align(*at))),
            ],
            kids(),
         )
      },
      PageKind::Scroll {
         max_height,
         columns,
      } => scroll(page, node, *max_height, *columns),
      PageKind::Text { text, style, color } => styled(text, *style, *color),
      PageKind::Button {
         label: text,
         icon,
         style,
         active,
         disabled,
      } => button(page, node.key, text, icon.as_ref(), *style, *active, *disabled),
      PageKind::Input {
         text,
         placeholder,
         multiline,
         ..
      } => input(page, node.key, text, placeholder, *multiline),
      PageKind::Image { url, width, height } => {
         view(
            ViewKind::Image,
            vec![
               (prop!("uri"), str(url)),
               (prop!("width"), Value::F64(f64::from(*width))),
               (prop!("height"), Value::F64(f64::from(*height))),
            ],
            Vec::new(),
         )
      },
      PageKind::Icon(icon) => {
         let Some(uri) = uri(Some(icon)) else {
            return view(ViewKind::View, Vec::new(), Vec::new());
         };
         let mut image = view(
            ViewKind::Image,
            vec![
               (prop!("uri"), str(&uri)),
               (prop!("width"), Value::F64(20.0)),
               (prop!("height"), Value::F64(20.0)),
            ],
            Vec::new(),
         );
         if !matches!(icon, IconSpec::Url(_)) {
            image.set(Prop::TINT, Some(Value::I64(MUTED)));
         }
         image
      },
      PageKind::Toggle { label: text, on } => toggle(page, node.key, text, *on),
      PageKind::Divider => {
         view(
            ViewKind::View,
            vec![
               (prop!("width"), str("fill")),
               (prop!("height"), Value::F64(1.0)),
               (prop!("background"), Value::I64(LINE)),
            ],
            Vec::new(),
         )
      },
   }
}

fn styled(text: &str, style: TextStyle, color: Option<u32>) -> Draft {
   let color = color.map(|rgb| 0xFF00_0000 | i64::from(rgb));
   match style {
      TextStyle::Heading => label(text, 18.0, 700, color.unwrap_or(TEXT)),
      TextStyle::Label => label(text, 12.0, 600, color.unwrap_or(MUTED)),
      TextStyle::Muted => label(text, 14.0, 400, color.unwrap_or(MUTED)),
      TextStyle::Body => label(text, 14.0, 400, color.unwrap_or(TEXT)),
      TextStyle::Code => {
         let mut code = label(text, 12.0, 400, color.unwrap_or(TEXT));
         code.set(Prop::FONT_FAMILY, Some(str("monospace")));
         view(
            ViewKind::View,
            vec![
               (prop!("width"), str("fill")),
               (prop!("background"), Value::I64(0xFF14_1518)),
               (Prop::PADDING, Value::Rect([12.0, 10.0, 12.0, 10.0])),
               (prop!("radius"), Value::F64(8.0)),
            ],
            vec![code],
         )
      },
   }
}

fn scroll(page: u32, node: &PageNode, max_height: Option<u32>, columns: u8) -> Draft {
   let rows = if columns <= 1 {
      node.children.iter().map(|child| draft(page, child)).collect()
   } else {
      node
         .children
         .chunks(usize::from(columns))
         .map(|chunk| {
            view(
               ViewKind::View,
               vec![
                  (prop!("direction"), str("row")),
                  (prop!("gap"), Value::F64(8.0)),
               ],
               chunk.iter().map(|child| draft(page, child)).collect(),
            )
         })
         .collect()
   };
   let content = view(
      ViewKind::View,
      vec![
         (prop!("direction"), str("column")),
         (prop!("width"), str("fill")),
         (prop!("gap"), Value::F64(8.0)),
      ],
      rows,
   );
   let mut props = vec![(prop!("width"), str("fill"))];
   if let Some(height) = max_height {
      props.push((prop!("maxHeight"), Value::F64(f64::from(height))));
   }
   view(ViewKind::Scroll, props, vec![content])
}

fn button(
   page: u32,
   key: u32,
   text: &str,
   icon: Option<&IconSpec>,
   style: ButtonStyle,
   active: bool,
   disabled: bool,
) -> Draft {
   let (fill, color) = match style {
      ButtonStyle::Primary => (ACCENT, TEXT),
      ButtonStyle::Danger => (DANGER, TEXT),
      ButtonStyle::Ghost | ButtonStyle::Icon => (0, if active { ACCENT } else { TEXT }),
      ButtonStyle::Secondary | ButtonStyle::Pill => (if active { ACCENT } else { FILL }, TEXT),
   };
   let mut kids = Vec::new();
   if let Some(uri) = uri(icon) {
      let mut image = view(
         ViewKind::Image,
         vec![
            (prop!("uri"), str(&uri)),
            (prop!("width"), Value::F64(18.0)),
            (prop!("height"), Value::F64(18.0)),
         ],
         Vec::new(),
      );
      image.set(Prop::TINT, Some(Value::I64(color)));
      kids.push(image);
   }
   if style != ButtonStyle::Icon || kids.is_empty() {
      kids.push(caption(text, 14.0, 600, color));
   }
   let radius = if style == ButtonStyle::Pill { 18.0 } else { 8.0 };
   let mut props = vec![
      (prop!("direction"), str("row")),
      (prop!("align"), str("center")),
      (prop!("justify"), str("center")),
      (prop!("gap"), Value::F64(6.0)),
      (Prop::PADDING, Value::Rect([14.0, 8.0, 14.0, 8.0])),
      (prop!("radius"), Value::F64(radius)),
   ];
   if fill != 0 {
      props.push((prop!("background"), Value::I64(fill)));
   }
   if disabled {
      props.push((prop!("opacity"), Value::F64(0.5)));
   }
   let button = view(ViewKind::View, props, kids);
   if disabled {
      return button;
   }
   pressable(button, text, Handler::Tree {
      page,
      key,
      toggle: None,
   })
}

fn toggle(page: u32, key: u32, text: &str, on: bool) -> Draft {
   let knob = view(
      ViewKind::View,
      vec![
         (prop!("width"), Value::F64(20.0)),
         (prop!("height"), Value::F64(20.0)),
         (prop!("radius"), Value::F64(10.0)),
         (prop!("background"), Value::I64(TEXT)),
      ],
      Vec::new(),
   );
   let track = view(
      ViewKind::View,
      vec![
         (prop!("direction"), str("row")),
         (prop!("justify"), str(if on { "end" } else { "start" })),
         (Prop::PADDING, Value::Rect([2.0, 2.0, 2.0, 2.0])),
         (prop!("width"), Value::F64(44.0)),
         (prop!("radius"), Value::F64(12.0)),
         (prop!("background"), Value::I64(if on { ACCENT } else { FILL })),
      ],
      vec![knob],
   );
   let mut name = caption(text, 15.0, 500, TEXT);
   name.set(prop!("flex"), Some(Value::F64(1.0)));
   let row = view(
      ViewKind::View,
      vec![
         (prop!("direction"), str("row")),
         (prop!("width"), str("fill")),
         (prop!("align"), str("center")),
         (prop!("gap"), Value::F64(12.0)),
         (Prop::PADDING, Value::Rect([0.0, 6.0, 0.0, 6.0])),
      ],
      vec![name, track],
   );
   let mut row = pressable(row, text, Handler::Tree {
      page,
      key,
      toggle: Some(!on),
   });
   row.set(prop!("accessibilityChecked"), Some(Value::Bool(on)));
   row
}

/// Phoenix's search box without its icon, `root > frame > row > input`.
fn input(page: u32, key: u32, text: &str, placeholder: &str, multiline: bool) -> Draft {
   let mut root = Draft::from_node(&templates().input);
   let Some(row) = root
      .kids
      .first_mut()
      .and_then(|frame| frame.kids.first_mut())
   else {
      return root;
   };
   if row.kids.len() > 1 {
      row.kids.remove(0);
   }
   if let Some(input) = row.kids.first_mut() {
      input.set(Prop::MARGIN, None);
      input.set(Prop::PLACEHOLDER, Some(str(placeholder)));
      input.set(Prop::VALUE, Some(str(text)));
      input.set(Prop::COLOR, Some(Value::I64(TEXT)));
      input.set(prop!("placeholderColor"), Some(Value::I64(MUTED)));
      input.set(Prop::ROLE, None);
      input.set(Prop::ACCESSIBILITY_ID, None);
      input.set(prop!("multiline"), multiline.then_some(Value::Bool(true)));
      input.set(Prop::ON, Some(Value::Arr(vec![str("changeText")])));
      input.press = Some(Handler::TreeInput { page, key });
   }
   root
}

#[cfg(test)]
mod tests {
   use super::*;

   fn spec(key: u32) -> PageSpec {
      PageSpec {
         title: String::new(),
         root:  PageNode {
            key,
            kind: PageKind::Divider,
            children: Vec::new(),
         },
      }
   }

   #[test]
   fn profile_tab_restores_the_surviving_pages_own_tree() {
      let tab = ContributionId::next();
      let place = Place::User(Some("7".to_owned()));
      let current = || {
         match tab_tree(tab, &place) {
            Some(Outcome::Tree { page, root }) => Some((page, root.key)),
            _ => None,
         }
      };

      show_tab(tab, 7, 1, &spec(11));
      let (first, _) = current().unwrap();
      show_tab(tab, 7, 2, &spec(22));
      let (second, _) = current().unwrap();
      assert_ne!(first, second);
      show_tab(tab, 8, 3, &spec(33));
      let other_tab = ContributionId::next();
      show_tab(other_tab, 7, 4, &spec(44));
      update(1, &spec(12));
      assert_eq!(current(), Some((second, 22)));

      assert!(closed(second));
      update(2, &spec(23));
      assert_eq!(current(), Some((first, 12)));
      close(1);
      assert_eq!(current(), None);

      show_tab(tab, 7, 5, &spec(55));
      show_tab(tab, 7, 6, &spec(66));
      close(5);
      assert_eq!(current().unwrap().1, 66);
      close(6);
      update(5, &spec(56));
      assert_eq!(current(), None);
      close(3);
      close(4);
   }
}
