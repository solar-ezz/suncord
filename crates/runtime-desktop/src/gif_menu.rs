//! Plugin rows in the menu a GIF in the GIF picker opens on a right click,
//! mana-html's hosted `ContextMenu` behind Discord's "Copy Link".
//!
//! The builder only gets the GIF's url, so the picker's clones of each GIF it
//! draws fill a small cache the press reads the picture and its size from.

use std::{
   ffi::c_void,
   hash::{
      DefaultHasher,
      Hash,
      Hasher,
   },
   ptr,
   sync::{
      LazyLock,
      Mutex,
      OnceLock,
      PoisonError,
      RwLock,
      atomic::{
         AtomicBool,
         Ordering,
      },
      mpsc,
   },
};

use phoenix_hook::image::Image;
use phoenix_runtime::{
   IconSpec,
   PickedGif,
   WasmGifAction,
};
use phoenix_sigs::locate::gif_menu::{
   ENTRY_CAP,
   GifItem,
   GifMenu,
   ICON_CAP,
   ITEM_CAP,
   MENU_CAP,
};

use crate::{
   cache::BoundedCache,
   context_menu,
   gpui::{
      self,
      RcFnVtbl,
      RcInner,
      Scratch,
      SharedString,
   },
};

type BuildFn = unsafe extern "C" fn(*mut u8, *const u8) -> *mut u8;
type CloneFn = unsafe extern "C" fn(*mut u8, *const u8) -> *mut u8;
type ItemNewFn = unsafe extern "C" fn(*mut u8, *const u8, usize, *const SharedString) -> *mut u8;
type WithIconFn = unsafe extern "C" fn(*mut u8, *mut u8, *const u8) -> *mut u8;
type OnClickFn = unsafe extern "C" fn(*mut u8, *mut u8, *mut RcInner, *const RcFnVtbl) -> *mut u8;
type PushFn = unsafe extern "C" fn(*mut u8, *mut u8, *mut u8) -> *mut u8;

/// The hosted item constructors, at what [`GifMenu`] decoded.
struct Menu {
   found:     GifMenu,
   item_new:  ItemNewFn,
   with_icon: WithIconFn,
   on_click:  OnClickFn,
   push:      PushFn,
}

/// A plugin's row.
#[derive(Clone)]
struct Row {
   action: u64,
   label:  String,
   icon:   Option<String>,
}

/// A GIF the picker drew.
#[derive(Clone)]
struct Seen {
   url:    String,
   src:    Option<String>,
   width:  u32,
   height: u32,
}

static MENU: OnceLock<Menu> = OnceLock::new();
static BUILD: OnceLock<BuildFn> = OnceLock::new();
static CLONE: OnceLock<CloneFn> = OnceLock::new();
static ITEM: OnceLock<GifItem> = OnceLock::new();
static ROWS: RwLock<Vec<Row>> = RwLock::new(Vec::new());
static ACTIVE: AtomicBool = AtomicBool::new(false);
/// What each row's token presses: the action and the GIF's url. A token is
/// the pair's hash, since the builder also runs for each check whether the
/// menu has rows, and a counter would push the open menu's rows out.
static CLICKS: LazyLock<Mutex<BoundedCache<(u64, String)>>> =
   LazyLock::new(|| Mutex::new(BoundedCache::new(512)));
static SEEN: LazyLock<Mutex<BoundedCache<Seen>>> =
   LazyLock::new(|| Mutex::new(BoundedCache::new(256)));
static WORKER: OnceLock<mpsc::Sender<(u64, String)>> = OnceLock::new();

static CLICK_VTBL: RcFnVtbl = RcFnVtbl {
   drop_in_place: ptr::null(),
   size:          size_of::<u64>(),
   align:         align_of::<u64>(),
   call_once:     pressed as *const c_void,
   call_mut:      pressed as *const c_void,
   call:          pressed as *const c_void,
   extra:         ptr::null(),
};

/// The longest url or picture address read off a GIF.
const MAX_TEXT: usize = 8 * 1024;

/// Locates and hooks the GIF picker's menu builder, and the GIF clone that
/// fills [`SEEN`].
pub fn install(image: &Image<'static>, ix: &crate::located::LazyIndex<'_>) {
   // arm64 returns the menu through `x8`, which these detours don't take.
   if !crate::X86_CODE {
      return;
   }
   let found = match crate::located::GIF_MENU.get(ix) {
      Ok(found) => found,
      Err(err) => {
         log::warn!("gif menu: {err}");
         return;
      },
   };
   // SAFETY: `gif_menu::gif_menu` decoded each constructor from the builder's
   // own calls, with these argument orders.
   let menu = unsafe {
      Menu {
         found,
         item_new: std::mem::transmute::<usize, ItemNewFn>(found.item_new),
         with_icon: std::mem::transmute::<usize, WithIconFn>(found.with_icon),
         on_click: std::mem::transmute::<usize, OnClickFn>(found.on_click),
         push: std::mem::transmute::<usize, PushFn>(found.push),
      }
   };
   let _ = MENU.set(menu);
   // SAFETY: runs from `prepare` before Discord's threads; `build` takes the
   // builder's `(out, &String)` and waits for `BUILD`.
   let Some(orig) = (unsafe {
      crate::hook::<BuildFn>(
         image,
         found.build,
         build as *const () as usize,
         "gif menu: hook failed",
      )
   }) else {
      return;
   };
   let _ = BUILD.set(orig);
   log::info!("gif menu: hooked {found:x?}");
   install_item(image, ix);
}

/// Without the clone, presses carry only the url.
fn install_item(image: &Image<'static>, ix: &crate::located::LazyIndex<'_>) {
   let item = match crate::located::GIF_ITEM.get(ix) {
      Ok(item) => item,
      Err(err) => {
         log::info!("gif menu: {err}, presses carry only the url");
         return;
      },
   };
   let _ = ITEM.set(item);
   // SAFETY: runs from `prepare` before Discord's threads; `clone_item` takes
   // the clone's `(out, &GifItem)` and waits for `CLONE`.
   if let Some(orig) = unsafe {
      crate::hook::<CloneFn>(
         image,
         item.clone,
         clone_item as *const () as usize,
         "gif menu: clone hook failed",
      )
   } {
      let _ = CLONE.set(orig);
   }
}

/// Adds `action`'s row, or false when this build's menu isn't hooked.
pub fn added(action: &WasmGifAction) -> bool {
   if BUILD.get().is_none() {
      return false;
   }
   let icon = match &action.row.icon {
      Some(IconSpec::Mana(name)) => Some(name.clone()),
      Some(IconSpec::Svg(_) | IconSpec::Url(_)) | None => None,
   };
   ROWS
      .write()
      .unwrap_or_else(PoisonError::into_inner)
      .push(Row {
         action: action.id,
         label: action.row.label.clone(),
         icon,
      });
   ACTIVE.store(true, Ordering::Release);
   true
}

pub fn removed(action: u64) {
   let mut rows = ROWS.write().unwrap_or_else(PoisonError::into_inner);
   rows.retain(|row| row.action != action);
   ACTIVE.store(!rows.is_empty(), Ordering::Release);
}

unsafe extern "C" fn build(out: *mut u8, url: *const u8) -> *mut u8 {
   let wanted = ACTIVE.load(Ordering::Acquire) && !url.is_null() && !out.is_null();
   // SAFETY: Discord passes the `&String` the menu is for, live for this call.
   let url_text = wanted.then(|| unsafe { text_at(url) }).flatten();
   // SAFETY: forwards Discord's arguments to the original builder.
   let ret = unsafe { BUILD.wait()(out, url) };
   if let (Some(url), Some(menu)) = (url_text, MENU.get()) {
      let _ = std::panic::catch_unwind(|| append(menu, out, &url));
   }
   ret
}

/// Pushes a row per plugin action into the menu at `out`.
fn append(menu: &Menu, out: *mut u8, url: &str) {
   let rows = ROWS.read().map_or_else(|_| Vec::new(), |rows| rows.clone());
   let found = &menu.found;
   for row in rows {
      let token = token(row.action, url);
      let Some(rc) = gpui::alloc_rc_u64(token) else {
         return;
      };
      CLICKS
         .lock()
         .unwrap_or_else(PoisonError::into_inner)
         .insert(token, (row.action, url.to_owned()));
      let label = SharedString::from_str(&row.label);
      let id = gpui::intern_str(&format!("sunbird-gif-action-{}", row.action));
      let mut item = Scratch::<ITEM_CAP>::zeroed();
      // SAFETY: each constructor builds one item, `item_size` bytes that
      // `ITEM_CAP` holds, taking the previous one, the label and the `Rc` by
      // value; the entry is `entry_size` bytes at `entry` inside the item, and
      // `push` moves the `menu_size` bytes at `out` and the item into `moved`.
      unsafe {
         (menu.item_new)(item.as_mut_ptr(), id.as_ptr(), id.len(), &raw const label);
         if let Some(icon) = context_menu::map_icon(row.icon.as_deref()) {
            let mut spec = Scratch::<ICON_CAP>::zeroed();
            spec.put(0, found.icon_tag);
            spec.put(found.icon, icon);
            let mut next = Scratch::<ITEM_CAP>::zeroed();
            (menu.with_icon)(next.as_mut_ptr(), item.as_mut_ptr(), spec.as_ptr());
            item = next;
         }
         let mut entry = Scratch::<ENTRY_CAP>::zeroed();
         (menu.on_click)(
            entry.as_mut_ptr(),
            item.as_mut_ptr().add(found.entry),
            rc,
            &raw const CLICK_VTBL,
         );
         ptr::copy_nonoverlapping(
            entry.as_ptr(),
            item.as_mut_ptr().add(found.entry),
            found.entry_size,
         );
         let mut moved = Scratch::<MENU_CAP>::zeroed();
         (menu.push)(moved.as_mut_ptr(), out, item.as_mut_ptr());
         ptr::copy_nonoverlapping(moved.as_ptr(), out, found.menu_size);
      }
   }
}

fn token(action: u64, url: &str) -> u64 {
   let mut hasher = DefaultHasher::new();
   (action, url).hash(&mut hasher);
   hasher.finish()
}

fn url_key(url: &[u8]) -> u64 {
   let mut hasher = DefaultHasher::new();
   url.hash(&mut hasher);
   hasher.finish()
}

unsafe extern "C" fn pressed(
   data: *const u64,
   _event: *const c_void,
   _window: *mut c_void,
   _app: *mut c_void,
) {
   if data.is_null() {
      return;
   }
   // SAFETY: `data` is the token in the `Rc` `alloc_rc_u64` made.
   let token = unsafe { ptr::read_unaligned(data) };
   let click = CLICKS
      .lock()
      .unwrap_or_else(PoisonError::into_inner)
      .get(token)
      .cloned();
   if let Some(click) = click {
      let _ = worker().send(click);
   }
}

/// Runs presses off Discord's UI thread.
fn worker() -> &'static mpsc::Sender<(u64, String)> {
   WORKER.get_or_init(|| {
      let (tx, rx) = mpsc::channel::<(u64, String)>();
      let _ = std::thread::Builder::new()
         .name("sunbird-gif-act".to_owned())
         .spawn(move || {
            while let Ok((action, url)) = rx.recv() {
               phoenix_runtime::wasm_gif_press(action, picked(url));
            }
         });
      tx
   })
}

/// `url` with the picture and size the picker drew it with, when it was seen.
fn picked(url: String) -> PickedGif {
   let seen = SEEN
      .lock()
      .unwrap_or_else(PoisonError::into_inner)
      .get(url_key(url.as_bytes()))
      .filter(|seen| seen.url == url)
      .cloned();
   match seen {
      Some(seen) => {
         PickedGif {
            url,
            src: seen.src,
            width: seen.width,
            height: seen.height,
         }
      },
      None => {
         PickedGif {
            url,
            src: None,
            width: 0,
            height: 0,
         }
      },
   }
}

unsafe extern "C" fn clone_item(out: *mut u8, item: *const u8) -> *mut u8 {
   // SAFETY: forwards Discord's arguments to the original clone.
   let ret = unsafe { CLONE.wait()(out, item) };
   if ACTIVE.load(Ordering::Relaxed)
      && !item.is_null()
      && let Some(layout) = ITEM.get()
   {
      // SAFETY: `item` is the live `GifItem` Discord just cloned.
      let _ = std::panic::catch_unwind(|| unsafe { remember(layout, item) });
   }
   ret
}

/// Keeps what the picker draws `item` with, once per url.
///
/// # Safety
///
/// `item` is a live `GifItem` laid out as `layout`.
unsafe fn remember(layout: &GifItem, item: *const u8) {
   // SAFETY: the caller's `GifItem`, whose fields `layout` decoded.
   let Some(url) = (unsafe { bytes_at(item.add(layout.url)) }) else {
      return;
   };
   let key = url_key(url);
   let mut seen = SEEN.lock().unwrap_or_else(PoisonError::into_inner);
   if seen.get(key).is_some_and(|seen| seen.url.as_bytes() == url) {
      return;
   }
   // SAFETY: as above; `gif_src` is an animated GIF where `src` may be a video.
   let (src, width, height) = unsafe {
      (
         text_at(item.add(layout.gif_src)).or_else(|| text_at(item.add(layout.src))),
         item.add(layout.width).cast::<u32>().read_unaligned(),
         item.add(layout.height).cast::<u32>().read_unaligned(),
      )
   };
   seen.insert(key, Seen {
      url: String::from_utf8_lossy(url).into_owned(),
      src,
      width,
      height,
   });
}

/// The bytes of the `String` at `field`, `(capacity, pointer, length)`, or
/// `None` when it is empty.
///
/// # Safety
///
/// `field` is a live `String`.
const unsafe fn bytes_at<'a>(field: *const u8) -> Option<&'a [u8]> {
   // SAFETY: the caller's `String`, three words.
   let (capacity, data, len) = unsafe {
      (
         field.cast::<usize>().read_unaligned(),
         field.add(8).cast::<*const u8>().read_unaligned(),
         field.add(16).cast::<usize>().read_unaligned(),
      )
   };
   if data.is_null() || len > capacity || len > MAX_TEXT || len == 0 {
      return None;
   }
   // SAFETY: a `String`'s first `len` bytes are initialized and live with it.
   Some(unsafe { std::slice::from_raw_parts(data, len) })
}

/// [`bytes_at`] as text.
///
/// # Safety
///
/// `field` is a live `String`.
unsafe fn text_at(field: *const u8) -> Option<String> {
   // SAFETY: forwarded from the caller.
   unsafe { bytes_at(field) }.map(|bytes| String::from_utf8_lossy(bytes).into_owned())
}
