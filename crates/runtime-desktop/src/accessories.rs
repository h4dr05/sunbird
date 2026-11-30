//! Native GPUI message accessories (`phoenix.ui.addMessageAccessory`) for
//! Desktop Phoenix. A detour on `MessageRow::render` wraps the rendered row in
//! a `Div` with the plugins' lines underneath and an optional tinted accent
//! bar, and a detour on the body builder recolors the body text for a tint.

use std::{
   ffi::c_void,
   ptr,
   sync::{
      LazyLock,
      OnceLock,
      RwLock,
      atomic::{
         AtomicBool,
         AtomicUsize,
         Ordering,
      },
      mpsc,
   },
   time::{
      Duration,
      Instant,
   },
};

use phoenix_hook::image::Image;
use phoenix_runtime::js::Engine;
use phoenix_runtime::{
   Decoration,
   Glyph,
   Piece,
   Rendered,
};
use phoenix_sigs::locate::{
   message,
   settings,
};

use crate::{
   cache::{
      BoundedCache,
      batch,
   },
   double_click,
   gpui::{
      self,
      RawAnyElement,
   },
};

/// Offset of the pending/sending message text color inside `RowColors`
/// (verified at `0x14a741c1f`: `mov edx, [r12 + 0x34]`).
const ROW_COLORS_MUTED_DELTA: usize = 0x34;

type OptimisticDeleteFn =
   unsafe extern "C" fn(store: *mut c_void, args: *const *const u64, meta: *const c_void) -> u8;

type BuildMessageBodyFn = unsafe extern "C" fn(
   msg: *const c_void,
   config: *mut c_void,
   a2: u64,
   a3: u64,
   s0: u64,
   s1: u64,
) -> *mut c_void;

type RenderRowFn = unsafe extern "C" fn(
   sret: *mut RawAnyElement,
   row: *const c_void,
   a2: usize,
   a3: usize,
   s0: u64,
   s1: u64,
   s2: u64,
   s3: u64,
   s4: u64,
   s5: u64,
   s6: u64,
) -> *mut RawAnyElement;

/// One rendered plugin message accessory line for Desktop GPUI.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RenderedAccessory {
   pub priority: i32,
   pub text:     String,
   pub color:    Option<u32>,
   pub tint:     Option<u32>,
   /// Discord's own SVG icons with their colors, drawn in place of `text`
   /// where icons can be drawn.
   pub icons:    Vec<gpui::Icon>,
   /// Drawn at the end of a channel row, from `side: "end"`.
   pub end:      bool,
}

impl RenderedAccessory {
   /// What a wasm decorator drew, with its icons registered for drawing.
   pub fn from_wasm(rendered: &Rendered, end: bool) -> Self {
      Self {
         priority: rendered.priority,
         text: rendered.text(),
         color: rendered.color(),
         tint: rendered.tint,
         icons: rendered.icons().take(8).filter_map(icon_of).collect(),
         end,
      }
   }

   /// One piece of what a wasm decorator drew, with its icons registered.
   pub fn piece_of(piece: &Piece) -> gpui::Piece {
      gpui::Piece {
         text:  piece.text.clone(),
         color: piece.color,
         icons: piece.icons.iter().take(8).filter_map(icon_of).collect(),
      }
   }

   pub fn piece(&self) -> gpui::Piece {
      gpui::Piece {
         text:  self.text.clone(),
         color: self.color,
         icons: self.icons.clone(),
      }
   }
}

/// `glyph`'s frames registered for drawing, or `None` when none is drawable.
fn icon_of(glyph: &Glyph) -> Option<gpui::Icon> {
   /// Frames an animated icon keeps, so one plugin cannot fill the icon store.
   const MAX_FRAMES: usize = 60;
   let frames = glyph
      .frames
      .iter()
      .take(MAX_FRAMES)
      .map(|svg| crate::icons::register(svg))
      .collect::<Option<std::sync::Arc<[_]>>>()
      .filter(|frames| !frames.is_empty())?;
   Some(gpui::Icon {
      frames,
      frame_ms: glyph.frame_ms.clamp(16, 10_000),
      color: glyph.color,
   })
}

#[derive(PartialEq, Eq)]
enum CacheEntry {
   Pending,
   Ready(Vec<RenderedAccessory>),
}

static ORIG_RENDER_ROW: OnceLock<RenderRowFn> = OnceLock::new();
static ORIG_BUILD_BODY: OnceLock<BuildMessageBodyFn> = OnceLock::new();
static ORIG_OPT_DELETE: [OnceLock<OptimisticDeleteFn>; MAX_DELETES] =
   [const { OnceLock::new() }; MAX_DELETES];
static MSG_ID_OFFSET: AtomicUsize = AtomicUsize::new(0);
/// `[row + ROW_RC] + ROW_VALUE` is the row's live `Message`.
static ROW_RC: AtomicUsize = AtomicUsize::new(0);
static ROW_VALUE: AtomicUsize = AtomicUsize::new(0);
static BODY_MSG_ID_OFFSET: AtomicUsize = AtomicUsize::new(0);
static ROW_COLORS_OFFSET: AtomicUsize = AtomicUsize::new(0);
/// JS plugins' `addMessageAccessory` registrations.
static ACTIVE_COUNT: AtomicUsize = AtomicUsize::new(0);

/// Whether any plugin draws message accessories.
pub fn active() -> bool {
   ACTIVE_COUNT.load(Ordering::Relaxed) > 0
      || phoenix_runtime::wasm_decorates(Decoration::MessageContent)
      || phoenix_runtime::wasm_decorates(Decoration::MessageHeader)
}

/// Forgets what was drawn for `message_id`, or for every message, so wasm
/// decorators are asked again.
pub fn redecorate(message_id: Option<u64>) {
   if active() {
      ensure_worker();
   }
   if let Ok(mut map) = CACHE.write() {
      match message_id {
         Some(id) => map.remove(id),
         None => map.clear(),
      }
   }
   invalidate_discord_windows();
}
static CACHE: LazyLock<RwLock<BoundedCache<CacheEntry>>> =
   LazyLock::new(|| RwLock::new(BoundedCache::new(MAX_CACHE_ENTRIES)));
static WORKER_TX: OnceLock<mpsc::Sender<u64>> = OnceLock::new();

const MAX_CACHE_ENTRIES: usize = 8192;

pub fn set_active_count(count: usize) {
   ACTIVE_COUNT.store(count, Ordering::Release);
   if count > 0 {
      ensure_worker();
   }
}

pub fn clear_cache() {
   SLOW.store(false, Ordering::Relaxed);
   if let Ok(mut map) = CACHE.write() {
      map.clear();
   }
}

/// An explicit update supersedes the previous render and its promises.
pub fn begin_render(message_id: u64) -> Option<u64> {
   let mut map = CACHE.write().ok()?;
   map.insert(message_id, CacheEntry::Pending);
   map.revision(message_id)
}

/// Keep the synchronous result only if no promise already completed this
/// render.
fn publish(message_id: u64, mut items: Vec<RenderedAccessory>, revision: u64) -> bool {
   items.sort_by_key(|a| a.priority);
   CACHE.write().is_ok_and(|mut map| {
      if !matches!(map.get(message_id), Some(CacheEntry::Pending)) {
         return false;
      }
      let previous = map.replace_at(message_id, revision, CacheEntry::Ready(items));
      previous.is_some_and(|old| Some(&old) != map.get(message_id))
   })
}

pub fn set_rendered(message_id: u64, items: Vec<RenderedAccessory>, revision: u64) {
   if publish(message_id, items, revision) {
      invalidate_discord_windows();
   }
}

pub fn is_current(message_id: u64, revision: u64) -> bool {
   CACHE
      .read()
      .is_ok_and(|map| map.revision(message_id) == Some(revision))
}

/// Adds what a promise resolved to beside what this render already shows, so
/// each async accessory keeps its result. `sync` runs only while the render's
/// own results are still out, and outside the lock, since it calls plugins.
/// Late promises cannot restore an evicted, cleared or superseded entry.
pub fn add_resolved(
   message_id: u64,
   item: RenderedAccessory,
   revision: u64,
   sync: impl FnOnce() -> Vec<RenderedAccessory>,
) {
   let pending = CACHE
      .read()
      .is_ok_and(|map| matches!(map.get(message_id), Some(CacheEntry::Pending)));
   let sync = if pending { sync() } else { Vec::new() };
   let changed = CACHE.write().is_ok_and(|mut map| {
      let mut items = match map.get(message_id) {
         Some(CacheEntry::Ready(items)) => items.clone(),
         Some(CacheEntry::Pending) => sync,
         None => return false,
      };
      items.push(item);
      items.sort_by_key(|a| a.priority);
      map.replace_at(message_id, revision, CacheEntry::Ready(items))
         .is_some()
   });
   if changed {
      invalidate_discord_windows();
   }
}

fn ensure_worker() -> &'static mpsc::Sender<u64> {
   WORKER_TX.get_or_init(|| {
      let (tx, rx) = mpsc::channel::<u64>();
      let _ = std::thread::Builder::new()
         .name("sunbird-msg-acc".to_owned())
         .spawn(move || {
            while let Ok(id) = rx.recv() {
               let mut any_visible = false;
               for mid in batch(id, &rx) {
                  if !active() {
                     break;
                  }
                  let Some(revision) = CACHE.read().ok().and_then(|map| {
                     if matches!(map.get(mid), Some(CacheEntry::Pending)) {
                        map.revision(mid)
                     } else {
                        None
                     }
                  }) else {
                     continue;
                  };
                  let mut items = phoenix_runtime::engine().map_or_default(|engine| {
                     crate::js::ui::render_accessories(&engine, mid, revision)
                  });
                  // Desktop draws header accessories under the content, like JS ones.
                  for decoration in [Decoration::MessageContent, Decoration::MessageHeader] {
                     items.extend(
                        phoenix_runtime::wasm_decorate(decoration, mid)
                           .into_iter()
                           .map(|rendered| RenderedAccessory::from_wasm(&rendered, false)),
                     );
                  }
                  let non_empty = !items.is_empty();
                  if publish(mid, items, revision) {
                     any_visible |= non_empty;
                  }
               }
               if any_visible {
                  invalidate_discord_windows();
               }
            }
         });
      tx
   })
}

fn lookup_cached(message_id: u64) -> Option<Vec<RenderedAccessory>> {
   let cached = || match CACHE.read().ok()?.get(message_id)? {
      CacheEntry::Ready(items) if !items.is_empty() => Some(items.clone()),
      _ => None,
   };
   if CACHE.read().is_ok_and(|map| map.contains_key(message_id)) {
      return cached();
   }
   let revision = CACHE.write().ok().and_then(|mut map| {
      if map.contains_key(message_id) {
         return None;
      }
      map.insert(message_id, CacheEntry::Pending);
      map.revision(message_id)
   })?;
   let Some(items) = render_now(&SLOW, |engine| {
      crate::js::ui::render_accessories(engine, message_id, revision)
   }) else {
      let _ = ensure_worker().send(message_id);
      return None;
   };
   // The body's tint was read earlier in this render, so a tint needs another.
   let tinted = items.iter().any(|item| item.tint.is_some());
   if publish(message_id, items, revision) && tinted {
      invalidate_discord_windows();
   }
   cached()
}

/// Whether message accessories took too long to render inline.
static SLOW: AtomicBool = AtomicBool::new(false);

/// Runs `render` on the calling render thread when the plugin engine is free,
/// so the first frame shows what it draws without a forced redraw. `None`
/// leaves it to a worker: when another thread holds the engine, or for good
/// once one render takes over [`INLINE_BUDGET`] (until the plugins change).
pub fn render_now<T>(slow: &AtomicBool, render: impl FnOnce(&Engine) -> T) -> Option<T> {
   if slow.load(Ordering::Relaxed) {
      return None;
   }
   let engine = phoenix_runtime::try_engine()?;
   let started = Instant::now();
   let out = render(&engine);
   drop(engine);
   let took = started.elapsed();
   if took > INLINE_BUDGET && !slow.swap(true, Ordering::Relaxed) {
      log::warn!("desktop decorations: a render took {took:?}, rendering off the UI thread");
   }
   Some(out)
}

/// What one inline render may cost Discord's frame before renders move to
/// workers.
const INLINE_BUDGET: Duration = Duration::from_millis(2);

/// Fast read-only tint lookup for `build_body_detour` (called inside
/// `MessageRow::render`). Cache misses are queued right afterward by
/// `render_row_detour`, which triggers a repaint.
fn lookup_cached_tint(message_id: u64) -> Option<u32> {
   match CACHE.read().ok()?.get(message_id)? {
      CacheEntry::Ready(items) => items.iter().rev().find_map(|item| item.tint),
      CacheEntry::Pending => None,
   }
}

/// Converts plugin ARGB (`0xAARRGGBB`, with `0x00RRGGBB` treated as opaque)
/// into Discord GPUI's packed `0xRRGGBBAA` `u32` token format.
pub const fn argb_to_rgba(argb: u32) -> u32 {
   let raw_a = (argb >> 24) & 0xFF;
   let a = if raw_a == 0 && argb != 0 { 0xFF } else { raw_a };
   ((argb & 0x00FF_FFFF) << 8) | a
}

/// Re-renders the Discord windows so changed decorations show. A forced
/// redraw rebuilds every view on Discord's main thread, and decorations land
/// in bursts (87 a second while a member list loads), so requests share one
/// redraw at most every 100 ms, the first drawn right away.
pub fn invalidate_discord_windows() {
   const GAP: Duration = Duration::from_millis(100);
   static PENDING: AtomicBool = AtomicBool::new(false);
   static WORKER: OnceLock<mpsc::Sender<()>> = OnceLock::new();
   if PENDING.swap(true, Ordering::AcqRel) {
      return;
   }
   let worker = WORKER.get_or_init(|| {
      let (tx, rx) = mpsc::channel::<()>();
      let _ = std::thread::Builder::new()
         .name("sunbird-redraw".to_owned())
         .spawn(move || {
            while rx.recv().is_ok() {
               PENDING.store(false, Ordering::Release);
               crate::modal::force_redraw();
               std::thread::sleep(GAP);
            }
         });
      tx
   });
   if worker.send(()).is_err() {
      PENDING.store(false, Ordering::Release);
      crate::modal::force_redraw();
   }
}

/// The message id currently being rendered on this thread on macOS arm64.
#[cfg(arm64_desktop)]
pub fn current_rendering_message_id() -> u64 {
   arm64::current_rendering_message_id()
}

/// Locates and hooks Discord's GPUI `MessageRow::render` from `DllMain`.
pub fn install(image: &Image<'static>, ix: &crate::located::LazyIndex<'_>) {
   if !gpui::supports_accessories() {
      log::warn!("desktop accessories: GPUI text/push primitives unavailable, skipping");
      return;
   }

   if !crate::X86_CODE {
      #[cfg(arm64_desktop)]
      arm64::install(image, ix);
      return;
   }

   let row = match crate::located::get("message::message_row", || message::message_row(ix)) {
      Ok(row) => row,
      Err(err) => {
         log::warn!("desktop accessories: {err}, skipping");
         return;
      },
   };
   let render_row = row.func;
   MSG_ID_OFFSET.store(row.id, Ordering::Release);
   ROW_RC.store(row.rc, Ordering::Release);
   ROW_VALUE.store(row.value, Ordering::Release);

   // SAFETY: runs from `prepare` before Discord threads execute;
   // `render_row_detour` matches `MessageRow::render`'s exact 11-argument sret
   // ABI.
   let Some(orig) = (unsafe {
      crate::hook::<RenderRowFn>(
         image,
         render_row,
         render_row_detour as *const () as usize,
         "desktop accessories: MessageRow hook failed",
      )
   }) else {
      return;
   };
   let _ = ORIG_RENDER_ROW.set(orig);
   log::info!(
      "desktop accessories: hooked MessageRow render @ {render_row:#x} (msg_id +{:#x})",
      row.id
   );

   install_body_tint(image, ix, render_row);
}

/// Hooks Discord's inner message body builder (`build_message_body`, called
/// once per row from `MessageRow::render`) so message tints also recolor the
/// rendered message body text natively via `config.row_colors` (`0xRRGGBBAA`).
fn install_body_tint(
   image: &Image<'static>,
   ix: &crate::located::LazyIndex<'_>,
   render_row: usize,
) {
   let body = match crate::located::get("message::message_body", || {
      message::message_body(ix, render_row)
   }) {
      Ok(body) => body,
      Err(err) => {
         log::warn!("desktop accessories: {err}, skipping body tint");
         return;
      },
   };
   let (body_fn, msg_id_off, colors_off) = (body.func, body.message_id, body.row_colors);
   BODY_MSG_ID_OFFSET.store(msg_id_off, Ordering::Release);
   ROW_COLORS_OFFSET.store(colors_off, Ordering::Release);
   if !crate::X86_CODE {
      #[cfg(arm64_desktop)]
      arm64::install_body_tint(image, body_fn);
      return;
   }

   // SAFETY: runs from `prepare` before Discord threads execute;
   // `build_body_detour` matches `build_message_body`'s verified 6-argument
   // ABI.
   let Some(orig) = (unsafe {
      crate::hook::<BuildMessageBodyFn>(
         image,
         body_fn,
         build_body_detour as *const () as usize,
         "desktop accessories: message body tint hook failed",
      )
   }) else {
      return;
   };
   let _ = ORIG_BUILD_BODY.set(orig);
   log::info!(
      "desktop accessories: hooked message body tint @ {body_fn:#x} (msg_id +{msg_id_off:#x}, \
       row_colors +{colors_off:#x})"
   );
}

unsafe extern "C" fn build_body_detour(
   msg: *const c_void,
   config: *mut c_void,
   a2: u64,
   a3: u64,
   s0: u64,
   s1: u64,
) -> *mut c_void {
   let Some(orig) = ORIG_BUILD_BODY.get().copied() else {
      return ptr::null_mut();
   };
   // SAFETY: these are the body builder's own arguments, forwarded verbatim.
   unsafe { tinting_body(msg, config, || orig(msg, config, a2, a3, s0, s1)) }
}

/// Runs `build` with the body text colors set to the tint of the message
/// `msg` views, if it has one.
///
/// # Safety
///
/// `msg` and `config` are the live arguments `build` passes to the body
/// builder.
unsafe fn tinting_body<R>(msg: *const c_void, config: *mut c_void, build: impl FnOnce() -> R) -> R {
   if !active() || msg.is_null() || config.is_null() {
      return build();
   }

   let msg_off = BODY_MSG_ID_OFFSET.load(Ordering::Relaxed);
   // SAFETY: `msg` is Discord's live `&MessageViewData` and `msg_off` was
   // decoded from `build_message_body`'s own `message_id` read.
   let message_id = unsafe { ptr::read_unaligned(msg.cast::<u8>().add(msg_off).cast::<u64>()) };
   let Some(argb) = (message_id != 0)
      .then(|| lookup_cached_tint(message_id))
      .flatten()
   else {
      return build();
   };

   let rgba = argb_to_rgba(argb);
   let base_off = ROW_COLORS_OFFSET.load(Ordering::Relaxed);
   // SAFETY: `config` lives on `MessageRow::render`'s thread-local stack frame;
   // we temporarily override the two POD `u32` `0xRRGGBBAA` body text color
   // slots (`row_colors + 0x00` default and `+ 0x34` pending/muted) and restore
   // them on return.
   unsafe {
      let default_ptr = config.cast::<u8>().add(base_off);
      let muted_ptr = config.cast::<u8>().add(base_off + ROW_COLORS_MUTED_DELTA);
      let saved_default = default_ptr.cast::<u32>().read_unaligned();
      let saved_muted = muted_ptr.cast::<u32>().read_unaligned();
      default_ptr.cast::<u32>().write_unaligned(rgba);
      muted_ptr.cast::<u32>().write_unaligned(rgba);
      let out = build();
      default_ptr.cast::<u32>().write_unaligned(saved_default);
      muted_ptr.cast::<u32>().write_unaligned(saved_muted);
      out
   }
}

#[allow(clippy::too_many_arguments)]
unsafe extern "C" fn render_row_detour(
   sret: *mut RawAnyElement,
   row: *const c_void,
   a2: usize,
   a3: usize,
   s0: u64,
   s1: u64,
   s2: u64,
   s3: u64,
   s4: u64,
   s5: u64,
   s6: u64,
) -> *mut RawAnyElement {
   let Some(orig) = ORIG_RENDER_ROW.get().copied() else {
      return sret;
   };
   if !row.is_null() {
      let offset = MSG_ID_OFFSET.load(Ordering::Relaxed);
      // SAFETY: `row` is Discord's live `&MessageRow`, see below.
      let message_id = unsafe { row.cast::<u8>().add(offset).cast::<u64>().read_unaligned() };
      double_click::pane::note(message_id, &[a2]);
      // SAFETY: the row holds its message's `Arc` at the decoded `ROW_RC`, the
      // message `ROW_VALUE` into it, alive while the row renders.
      unsafe {
         let rc = row
            .cast::<u8>()
            .add(ROW_RC.load(Ordering::Relaxed))
            .cast::<[u8; 8]>()
            .read_unaligned();
         let rc = std::ptr::with_exposed_provenance::<u8>(usize::from_ne_bytes(rc));
         if !rc.is_null() {
            crate::rows::rendering(rc.add(ROW_VALUE.load(Ordering::Relaxed)), message_id);
         }
      }
   }
   // SAFETY: forwards all arguments verbatim to the original
   // `MessageRow::render`.
   let out = unsafe { orig(sret, row, a2, a3, s0, s1, s2, s3, s4, s5, s6) };

   if row.is_null() || sret.is_null() {
      return out;
   }

   let offset = MSG_ID_OFFSET.load(Ordering::Relaxed);
   // SAFETY: `row` is Discord's live `&MessageRow` and `offset` was decoded
   // from its `message-content-{id}` formatting read.
   let message_id = unsafe { row.cast::<u8>().add(offset).cast::<u64>().read_unaligned() };
   decorate(sret, message_id);
   out
}

/// Wraps the row `sret` rendered for `message_id` with the accessories
/// plugins returned for it.
fn decorate(sret: *mut RawAnyElement, message_id: u64) {
   if message_id == 0 {
      return;
   }
   double_click::wrap_row(sret, message_id);
   if !active() {
      return;
   }

   let Some(items) = lookup_cached(message_id) else {
      return;
   };

   let tint = items.iter().rev().find_map(|item| item.tint);
   let lines = items
      .into_iter()
      .filter(|item| !item.text.is_empty())
      .map(|item| (item.text, item.color))
      .collect::<Vec<_>>();
   if lines.is_empty() && tint.is_none() {
      return;
   }

   let _ = std::panic::catch_unwind(|| {
      gpui::wrap_with_accessories(sret, &lines, tint);
   });
}

/// Locates and hooks Desktop Phoenix's same-client optimistic message delete
/// (`Store::delete_message`), so deleting a message from this client respects
/// `MESSAGE_DELETE` `before` hooks (such as `message-logger`).
pub fn install_optimistic_delete(image: &Image<'static>, ix: &crate::located::LazyIndex<'_>) {
   let Some(del_fn) = phoenix_runtime::gateway::original_handler("MESSAGE_DELETE") else {
      log::warn!(
         "desktop accessories: MESSAGE_DELETE handler not found, skipping optimistic delete hook"
      );
      return;
   };
   let found = crate::located::get("settings::optimistic_delete", || {
      ix.func(del_fn)
         .and_then(|handler| settings::optimistic_delete(ix, handler))
   })
   .map(|found| {
         if crate::X86_CODE {
            vec![found.sibling]
         } else {
            found.deletes
         }
      });
   let funcs = match found {
      Ok(funcs) => funcs,
      Err(err) => {
         log::warn!("desktop accessories: {err}, skipping optimistic delete hook");
         return;
      },
   };
   for (index, &func) in funcs.iter().take(MAX_DELETES).enumerate() {
      // SAFETY: runs from `prepare` before Discord threads execute; each
      // detour matches the store delete's `(store, args, meta) -> bool` ABI.
      let Some(orig) = (unsafe {
         crate::hook::<OptimisticDeleteFn>(
            image,
            func,
            DETOURS[index] as *const () as usize,
            "desktop accessories: optimistic delete hook failed",
         )
      }) else {
         continue;
      };
      let _ = ORIG_OPT_DELETE[index].set(orig);
      log::info!("desktop accessories: hooked same-client optimistic delete @ {func:#x}");
   }
}

/// The client's own message deletes, one detour and original each; arm64
/// Discord has two.
const MAX_DELETES: usize = 2;
const DETOURS: [OptimisticDeleteFn; MAX_DELETES] = [
   optimistic_delete_detour::<0>,
   optimistic_delete_detour::<1>,
];

unsafe extern "C" fn optimistic_delete_detour<const N: usize>(
   store: *mut c_void,
   args: *const *const u64,
   meta: *const c_void,
) -> u8 {
   if !args.is_null() {
      // SAFETY: `args` points to `[&channel_id, &message_id]` in
      // `Command::DeleteMessage`.
      let (ch_ptr, msg_ptr) = unsafe { (ptr::read(args), ptr::read(args.add(1))) };
      if !ch_ptr.is_null() && !msg_ptr.is_null() {
         let (channel_id, message_id) = unsafe { (ptr::read(ch_ptr), ptr::read(msg_ptr)) };
         if channel_id != 0
            && message_id != 0
            && std::panic::catch_unwind(|| {
               phoenix_runtime::gateway::check_optimistic_delete(channel_id, message_id)
            })
            .unwrap_or(false)
         {
            return 0;
         }
      }
   }
   let Some(orig) = ORIG_OPT_DELETE[N].get().copied() else {
      return 0;
   };
   // SAFETY: forwards all arguments verbatim to the original optimistic delete.
   unsafe { orig(store, args, meta) }
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn argb_to_rgba_preserves_channels_and_alpha() {
      assert_eq!(argb_to_rgba(0xFFF2_3F43), 0xF23F_43FF);
      assert_eq!(argb_to_rgba(0x8058_65F2), 0x5865_F280);
      assert_eq!(argb_to_rgba(0x00F2_3F43), 0xF23F_43FF);
      assert_eq!(argb_to_rgba(0), 0);
   }
}

/// `MessageRow::render` on macOS, arm64 ([`message::message_row`]).
///
/// It takes `x0` the row, `x1`..`x7`, `d0` and one stack word, and returns
/// the 0x20-byte `AnyElement` through `x8`, which a Rust `extern "C"` function
/// returning [`RawAnyElement`] does too, so the detour is native. Extra stack
/// words are read from the caller's frame and passed back unchanged.
#[cfg(arm64_desktop)]
mod arm64 {
   use std::{
      ffi::c_void,
      sync::OnceLock,
   };

   use phoenix_hook::image::Image;
   use phoenix_sigs::locate::message::{
      self,
      MessageRow,
   };

   use super::{
      RawAnyElement,
      active,
      decorate,
   };

   type RenderFn = unsafe extern "C" fn(
      row: *const u8,
      a1: usize,
      a2: usize,
      a3: usize,
      a4: usize,
      a5: usize,
      a6: usize,
      a7: usize,
      f0: f64,
      f1: f64,
      f2: f64,
      f3: f64,
      s0: usize,
      s1: usize,
      s2: usize,
      s3: usize,
   ) -> RawAnyElement;

   static ORIG: OnceLock<RenderFn> = OnceLock::new();
   static ROW: OnceLock<MessageRow> = OnceLock::new();

   std::thread_local! {
      /// The message the render on this thread is drawing, read by header hooks.
      static RENDERING: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
   }

   pub fn current_rendering_message_id() -> u64 {
      RENDERING.with(std::cell::Cell::get)
   }

   pub fn install(image: &Image<'static>, ix: &crate::located::LazyIndex<'_>) {
      let row = match crate::located::get("message::message_row", || message::message_row(ix)) {
         Ok(row) => row,
         Err(err) => {
            log::warn!("desktop accessories: {err}, skipping");
            return;
         },
      };
      // SAFETY: runs from `prepare` before Discord's threads; `detour` has the
      // render's arm64 signature.
      let Some(orig) = (unsafe {
         crate::hook::<RenderFn>(
            image,
            row.func,
            detour as *const () as usize,
            "desktop accessories: MessageRow hook failed",
         )
      }) else {
         return;
      };
      let _ = ORIG.set(orig);
      let _ = ROW.set(row);
      log::info!("desktop accessories: hooked MessageRow render {row:x?}");
      super::install_body_tint(image, ix, row.func);
   }

   type BodyFn =
      unsafe extern "C" fn(*const c_void, *mut c_void, usize, usize, usize, usize) -> Returned;

   /// What the builder leaves in `x0` and `x1`, passed back as is.
   #[repr(C)]
   struct Returned(usize, usize);

   static BODY: OnceLock<BodyFn> = OnceLock::new();

   pub fn install_body_tint(image: &Image<'static>, func: usize) {
      // SAFETY: runs from `prepare` before Discord's threads; `body_detour` has
      // the builder's arm64 signature.
      let Some(orig) = (unsafe {
         crate::hook::<BodyFn>(
            image,
            func,
            body_detour as *const () as usize,
            "desktop accessories: message body tint hook failed",
         )
      }) else {
         return;
      };
      let _ = BODY.set(orig);
      log::info!("desktop accessories: hooked message body tint @ {func:#x}");
   }

   unsafe extern "C" fn body_detour(
      view: *const c_void,
      config: *mut c_void,
      a2: usize,
      a3: usize,
      a4: usize,
      a5: usize,
   ) -> Returned {
      let orig = *BODY.get().expect("the detour only runs once BODY is set");
      // SAFETY: these are the body builder's own arguments, forwarded verbatim.
      unsafe { super::tinting_body(view, config, || orig(view, config, a2, a3, a4, a5)) }
   }

   /// The message the row renders, `row.rc -> Rc<Message>`, and its id.
   ///
   /// # Safety
   ///
   /// `row` is the live row the render was called with.
   unsafe fn row_message(row: *const u8) -> Option<(*const u8, u64)> {
      let at = ROW.get()?;
      // SAFETY: the render loads the `Rc` from `row + rc` and hands
      // `rc + value` to the helper that formats `id`.
      unsafe {
         let rc = row.add(at.rc).cast::<*const u8>().read_unaligned();
         if rc.is_null() {
            return None;
         }
         let message = rc.add(at.value);
         Some((message, message.add(at.message_id).cast::<u64>().read_unaligned()))
      }
   }

   unsafe extern "C" fn detour(
      row: *const u8,
      a1: usize,
      a2: usize,
      a3: usize,
      a4: usize,
      a5: usize,
      a6: usize,
      a7: usize,
      f0: f64,
      f1: f64,
      f2: f64,
      f3: f64,
      s0: usize,
      s1: usize,
      s2: usize,
      s3: usize,
   ) -> RawAnyElement {
      let orig = *ORIG.get().expect("the detour only runs once ORIG is set");
      let (message, id) = if row.is_null() {
         (std::ptr::null(), 0)
      } else {
         // SAFETY: `row` is the render's live row.
         unsafe { row_message(row) }.unwrap_or((std::ptr::null(), 0))
      };
      let valid = (1 << 32..1 << 63).contains(&id);
      if valid {
         // SAFETY: the row's message stays alive while it renders.
         unsafe { crate::rows::rendering(message, id) };
         // `x1` is the frame pointer x86 passes third; the next two are tried
         // too since this ABI is untested.
         crate::double_click::pane::note(id, &[a1, a2, a3]);
      }
      let prev = RENDERING.with(|slot| slot.replace(if valid { id } else { 0 }));
      crate::headers::arm64::clear_last_name_node();
      // SAFETY: forwards every register and the stack words to the render.
      let mut out = unsafe {
         orig(
            row, a1, a2, a3, a4, a5, a6, a7, f0, f1, f2, f3, s0, s1, s2, s3,
         )
      };
      crate::headers::arm64::clear_last_name_node();
      RENDERING.with(|slot| slot.set(prev));
      if valid {
         if active() {
            decorate(&raw mut out, id);
         }
         crate::double_click::wrap_row(&raw mut out, id);
      }
      out
   }
}
