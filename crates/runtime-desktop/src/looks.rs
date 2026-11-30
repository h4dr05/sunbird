//! Who set Discord's theme and fonts, from plugins of either engine, so a
//! plugin stopping takes back only what it set itself.

use std::{
   path::PathBuf,
   sync::{
      Mutex,
      PoisonError,
   },
};

use crate::{
   gpui_font,
   gpui_theme,
   mana_theme,
};

#[derive(Clone, PartialEq, Eq)]
pub enum Owner {
   Js(String),
   /// The id of the look a wasm plugin holds.
   Wasm(u64),
}

struct Theme {
   owner: Owner,
   /// The themes folder file, `None` for CSS a plugin passed.
   file:  Option<String>,
}

static THEME: Mutex<Option<Theme>> = Mutex::new(None);
static FONTS: Mutex<Option<Owner>> = Mutex::new(None);

pub fn themes_dir() -> PathBuf {
   phoenix_runtime::state().map_or_else(
      || PathBuf::from("themes"),
      |state| state.plugins_dir().with_file_name("themes"),
   )
}

/// Applies `file` from the themes folder and saves it for the next start.
pub fn apply_file(owner: Owner, file: &str) -> Result<(), String> {
   if !mana_theme::is_supported() {
      return Err("themes are not supported on this build".to_owned());
   }
   mana_theme::apply_file(&themes_dir(), file)?;
   *THEME.lock().unwrap_or_else(PoisonError::into_inner) = Some(Theme {
      owner,
      file: Some(file.to_owned()),
   });
   Ok(())
}

/// Shows `css` until something replaces it. Returns whether it themes anything.
pub fn set_css(owner: Owner, css: &str) -> bool {
   *THEME.lock().unwrap_or_else(PoisonError::into_inner) = Some(Theme { owner, file: None });
   mana_theme::forget_saved();
   gpui_theme::set_css(css)
}

pub fn clear_theme() {
   *THEME.lock().unwrap_or_else(PoisonError::into_inner) = None;
   gpui_theme::clear();
}

/// The file showing, whether a plugin applied it or Discord started with it.
pub fn active_file() -> Option<String> {
   THEME
      .lock()
      .unwrap_or_else(PoisonError::into_inner)
      .as_ref()
      .map_or_else(mana_theme::active_file, |theme| theme.file.clone())
}

pub fn owns_file(owner: &Owner) -> bool {
   THEME
      .lock()
      .unwrap_or_else(PoisonError::into_inner)
      .as_ref()
      .is_some_and(|theme| &theme.owner == owner && theme.file.is_some())
}

pub fn set_fonts(owner: Owner, main: &str, mono: &str) {
   gpui_font::set(main, mono);
   *FONTS.lock().unwrap_or_else(PoisonError::into_inner) = Some(owner);
}

pub fn clear_fonts() {
   *FONTS.lock().unwrap_or_else(PoisonError::into_inner) = None;
   gpui_font::clear();
}

/// Brings back Discord's theme and fonts where `owner` set them last.
pub fn release(owner: &Owner) {
   let theme = THEME
      .lock()
      .unwrap_or_else(PoisonError::into_inner)
      .as_ref()
      .is_some_and(|theme| &theme.owner == owner);
   if theme {
      clear_theme();
   }
   let fonts = FONTS.lock().unwrap_or_else(PoisonError::into_inner).as_ref() == Some(owner);
   if fonts {
      clear_fonts();
   }
}
