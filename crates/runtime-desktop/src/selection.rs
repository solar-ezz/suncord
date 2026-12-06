//! A floating button beside text selected on Desktop Phoenix.
//!
//! Windows has no selection event in GPUI's public surface, so the button is
//! found the way a person finds it: after a drag, ask Discord to copy the
//! selection, read the clipboard, put the old clipboard back, and place a
//! layered window at the pointer. The plugin sees only the text and chooses
//! what the button does.

#![cfg(windows)]

use std::{
   ffi::c_void,
   io::Cursor,
   ptr,
   slice,
   sync::{
      Arc,
      Mutex,
      MutexGuard,
      Once,
      OnceLock,
      PoisonError,
      atomic::{
         AtomicBool,
         AtomicIsize,
         AtomicU64,
         Ordering,
      },
   },
   thread,
   time::{
      Duration,
      Instant,
   },
};

use base64::Engine as _;
use png::Decoder;

const CF_TEXT: u32 = 1;
const CF_OEMTEXT: u32 = 7;
const CF_UNICODETEXT: u32 = 13;
const CF_LOCALE: u32 = 16;
const GMEM_MOVEABLE: u32 = 0x0002;
const KEYEVENTF_KEYUP: u32 = 0x0002;
const VK_SHIFT: u16 = 0x10;
const VK_CONTROL: u16 = 0x11;
const VK_MENU: u16 = 0x12;
const VK_LWIN: u16 = 0x5B;
const VK_RWIN: u16 = 0x5C;
const VK_C: u16 = 0x43;
const WH_MOUSE_LL: i32 = 14;
const WM_LBUTTONDOWN: u32 = 0x0201;
const WM_LBUTTONUP: u32 = 0x0202;
const WM_MOUSEMOVE: u32 = 0x0200;
const WM_MOUSEACTIVATE: u32 = 0x0021;
const WM_TIMER: u32 = 0x0113;
const WM_DESTROY: u32 = 0x0002;
const WM_APP: u32 = 0x8000;
const WM_APP_SHOW: u32 = WM_APP + 1;
const WM_APP_HIDE: u32 = WM_APP + 2;
const WM_APP_REFRESH: u32 = WM_APP + 3;
const TIMER_HIDE: usize = 1;
const MA_NOACTIVATE: isize = 3;
const WS_POPUP: u32 = 0x8000_0000;
const WS_EX_LAYERED: u32 = 0x0008_0000;
const WS_EX_TOOLWINDOW: u32 = 0x0000_0080;
const WS_EX_TOPMOST: u32 = 0x0000_0008;
const WS_EX_NOACTIVATE: u32 = 0x0800_0000;
const SW_HIDE: i32 = 0;
const SW_SHOWNOACTIVATE: i32 = 4;
const HWND_TOPMOST: isize = -1;
const SWP_NOACTIVATE: u32 = 0x0010;
const SWP_SHOWWINDOW: u32 = 0x0040;
const ULW_ALPHA: u32 = 0x0000_0002;
const AC_SRC_OVER: u8 = 0x00;
const AC_SRC_ALPHA: u8 = 0x01;
const DIB_RGB_COLORS: u32 = 0;
const BI_RGB: u32 = 0;
const MONITOR_DEFAULTTONEAREST: u32 = 2;
const IDC_HAND: usize = 32649;
const GAP: i32 = 6;
const MAX_ICON: u32 = 96;
const MAX_ICON_BYTES: usize = 512 * 1024;
const MAX_TEXT: usize = 5000;

static STARTED: Once = Once::new();
static HWND: AtomicIsize = AtomicIsize::new(0);
static NEXT_ID: AtomicU64 = AtomicU64::new(1);
static BUTTONS: Mutex<Vec<Button>> = Mutex::new(Vec::new());
static LAYOUT: Mutex<Vec<Slot>> = Mutex::new(Vec::new());
static CURRENT_TEXT: Mutex<Option<String>> = Mutex::new(None);
static VISIBLE_RECT: Mutex<Option<Rect>> = Mutex::new(None);
static VISIBLE: AtomicBool = AtomicBool::new(false);
static COPYING: AtomicBool = AtomicBool::new(false);
static CALLBACK: OnceLock<Arc<dyn Fn(u64, String) + Send + Sync>> = OnceLock::new();

#[derive(Clone)]
pub struct Icon {
   pub width:  u32,
   pub height: u32,
   pub rgba:   Vec<u8>,
}

#[derive(Clone)]
struct Button {
   id:   u64,
   icon: Icon,
}

#[derive(Clone, Copy)]
struct Slot {
   left:  i32,
   width: i32,
   id:    u64,
}

#[derive(Clone, Copy)]
struct Rect {
   left:   i32,
   top:    i32,
   right:  i32,
   bottom: i32,
}

#[derive(Default)]
struct Drag {
   down:    bool,
   start:   Point,
   last:    Point,
   moved:   i32,
   clicks:  u8,
   last_up: Option<Instant>,
}

#[derive(Clone)]
enum Snapshot {
   Empty,
   Text(String),
   Other,
}

/// Starts the overlay thread. The callback runs on a worker, never on
/// Discord's UI thread.
pub fn start(on_press: Arc<dyn Fn(u64, String) + Send + Sync>) {
   let _ = CALLBACK.set(on_press);
   STARTED.call_once(|| {
      if let Err(err) = thread::Builder::new()
         .name("sunbird-selection".to_owned())
         .spawn(run)
      {
         log::warn!("selection button: no thread: {err}");
      }
   });
}

/// Registers an icon and returns the id `remove` takes.
pub fn add(icon: Icon) -> u64 {
   let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
   if let Ok(mut buttons) = BUTTONS.lock() {
      buttons.push(Button { id, icon });
   }
   wake(WM_APP_REFRESH);
   id
}

/// Removes one button. The overlay disappears when the last one goes.
pub fn remove(id: u64) {
   if let Ok(mut buttons) = BUTTONS.lock() {
      buttons.retain(|button| button.id != id);
   }
   wake(WM_APP_REFRESH);
}

/// Decodes the `data:image/png;base64,...` icon a plugin passes.
pub fn icon_from_data_uri(uri: &str) -> Result<Icon, String> {
   let payload = uri
      .strip_prefix("data:image/png;base64,")
      .ok_or("icon must be a data:image/png;base64 URI")?;
   if payload.len() > MAX_ICON_BYTES {
      return Err("icon is too large".to_owned());
   }
   let bytes = base64::engine::general_purpose::STANDARD
      .decode(payload)
      .map_err(|err| format!("icon base64: {err}"))?;
   let mut decoder = Decoder::new(Cursor::new(bytes));
   decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
   let mut reader = decoder
      .read_info()
      .map_err(|err| format!("icon png: {err}"))?;
   // Check the dimensions before `output_buffer_size` allocates for a hostile
   // header that claims a huge image.
   let (width, height) = {
      let info = reader.info();
      (info.width, info.height)
   };
   if width == 0 || height == 0 {
      return Err("icon is empty".to_owned());
   }
   if width > MAX_ICON || height > MAX_ICON {
      return Err(format!("icon is larger than {MAX_ICON}px"));
   }
   let mut buffer = vec![0; reader.output_buffer_size()];
   let frame = reader
      .next_frame(&mut buffer)
      .map_err(|err| format!("icon png: {err}"))?;
   if frame.color_type != png::ColorType::Rgba || frame.bit_depth != png::BitDepth::Eight {
      return Err("icon must be 8-bit RGBA PNG".to_owned());
   }
   let rgba = buffer[..frame.buffer_size()].to_vec();
   Ok(Icon {
      width,
      height,
      rgba,
   })
}

fn buttons() -> MutexGuard<'static, Vec<Button>> {
   BUTTONS.lock().unwrap_or_else(PoisonError::into_inner)
}

fn layout() -> MutexGuard<'static, Vec<Slot>> {
   LAYOUT.lock().unwrap_or_else(PoisonError::into_inner)
}

fn visible_rect() -> MutexGuard<'static, Option<Rect>> {
   VISIBLE_RECT.lock().unwrap_or_else(PoisonError::into_inner)
}

fn current_text() -> MutexGuard<'static, Option<String>> {
   CURRENT_TEXT.lock().unwrap_or_else(PoisonError::into_inner)
}

fn wake(message: u32) {
   let hwnd = HWND.load(Ordering::Acquire);
   if hwnd != 0 {
      // SAFETY: `hwnd` is the live overlay window this thread created.
      unsafe {
         PostMessageW(hwnd, message, 0, 0);
      }
   }
}

#[expect(clippy::cast_possible_truncation, reason = "WNDCLASSEXW is 80 bytes")]
fn run() {
   // SAFETY: a dedicated thread owns the class and window for its lifetime.
   unsafe {
      let instance = GetModuleHandleW(ptr::null());
      let class = wide("SunbirdSelectionButton");
      let name = wide("");
      let class_ex = WndClassExW {
         cb_size: size_of::<WndClassExW>() as u32,
         style: 0,
         wnd_proc,
         cls_extra: 0,
         wnd_extra: 0,
         instance,
         icon: ptr::null_mut(),
         cursor: LoadCursorW(ptr::null_mut(), IDC_HAND as *const u16),
         background: ptr::null_mut(),
         menu_name: ptr::null(),
         class_name: class.as_ptr(),
         icon_sm: ptr::null_mut(),
      };
      if RegisterClassExW(&raw const class_ex) == 0 {
         log::warn!("selection button: RegisterClassExW failed");
         return;
      }
      let hwnd = CreateWindowExW(
         WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE,
         class.as_ptr(),
         name.as_ptr(),
         WS_POPUP,
         0,
         0,
         0,
         0,
         0,
         0,
         instance,
         ptr::null(),
      );
      if hwnd == 0 {
         log::warn!("selection button: CreateWindowExW failed");
         return;
      }
      HWND.store(hwnd, Ordering::Release);
      let hook = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), instance, 0);
      if hook.is_null() {
         log::warn!("selection button: SetWindowsHookExW failed");
      }
      let mut message = Msg::default();
      loop {
         let result = GetMessageW(&raw mut message, ptr::null_mut(), 0, 0);
         if result <= 0 {
            break;
         }
         TranslateMessage(&raw const message);
         DispatchMessageW(&raw const message);
      }
      if !hook.is_null() {
         UnhookWindowsHookEx(hook);
      }
      DestroyWindow(hwnd as *mut c_void);
      HWND.store(0, Ordering::Release);
   }
}

fn wide(text: &str) -> Vec<u16> {
   text.encode_utf16().chain([0]).collect()
}

unsafe extern "system" fn wnd_proc(
   hwnd: isize,
   message: u32,
   wparam: usize,
   lparam: isize,
) -> isize {
   match message {
      WM_APP_SHOW => {
         show(hwnd);
         0
      },
      WM_APP_HIDE => {
         hide_window(hwnd);
         0
      },
      WM_APP_REFRESH => {
         if VISIBLE.load(Ordering::Acquire) {
            hide_window(hwnd);
         }
         0
      },
      WM_TIMER if wparam == TIMER_HIDE => {
         hide_window(hwnd);
         0
      },
      WM_LBUTTONUP => {
         // The low 16 bits are the client X coordinate Win32 passes.
         let x = i32::try_from(lparam & 0xFFFF).unwrap_or_default();
         click(hwnd, x);
         0
      },
      WM_MOUSEACTIVATE => MA_NOACTIVATE,
      WM_DESTROY => {
         // SAFETY: the message loop belongs to this thread.
         unsafe { PostQuitMessage(0) };
         0
      },
      _ => {
         // SAFETY: forwarded to the default window procedure as Win32 requires.
         unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
      },
   }
}

fn click(hwnd: isize, x: i32) {
   let slot = layout()
      .iter()
      .find(|slot| x >= slot.left && x < slot.left + slot.width)
      .copied();
   let text = current_text().take();
   hide_window(hwnd);
   let (Some(slot), Some(text), Some(callback)) = (slot, text, CALLBACK.get().cloned()) else {
      return;
   };
   let _ = thread::Builder::new()
      .name("sunbird-selection-press".to_owned())
      .spawn(move || callback(slot.id, text));
}

fn hide() {
   wake(WM_APP_HIDE);
}

fn hide_window(hwnd: isize) {
   // SAFETY: `hwnd` is the overlay window owned by this thread.
   unsafe {
      KillTimer(hwnd, TIMER_HIDE);
      ShowWindow(hwnd as *mut c_void, SW_HIDE);
   }
   VISIBLE.store(false, Ordering::Release);
   *visible_rect() = None;
   *current_text() = None;
   layout().clear();
}

fn show(hwnd: isize) {
   let text = current_text().clone();
   let Some(text) = text else {
      hide_window(hwnd);
      return;
   };
   let buttons = buttons().clone();
   if buttons.is_empty() {
      hide_window(hwnd);
      return;
   }
   let (image, slots) = compose(&buttons);
   if image.width == 0 || image.height == 0 {
      hide_window(hwnd);
      return;
   }
   let mut point = Point::default();
   // SAFETY: writes the cursor position to `point`.
   if unsafe { GetCursorPos(&raw mut point) } == 0 {
      return;
   }
   let (x, y) = place(point, image.width, image.height);
   *layout() = slots;
   if !paint(hwnd, &image, x, y) {
      hide_window(hwnd);
      return;
   }
   VISIBLE.store(true, Ordering::Release);
   *visible_rect() = Some(Rect {
      left:   x,
      top:    y,
      right:  x + image.width,
      bottom: y + image.height,
   });
   *current_text() = Some(text);
}

#[expect(
   clippy::cast_possible_truncation,
   reason = "BITMAPINFOHEADER is 40 bytes"
)]
fn paint(hwnd: isize, image: &Image, x: i32, y: i32) -> bool {
   // SAFETY: all handles are created and released in this function.
   unsafe {
      let screen = GetDC(ptr::null_mut());
      if screen.is_null() {
         return false;
      }
      let header = BitmapInfoHeader {
         size:          size_of::<BitmapInfoHeader>() as u32,
         width:         image.width,
         height:        -image.height,
         planes:        1,
         bit_count:     32,
         compression:   BI_RGB,
         size_image:    0,
         x_pels:        0,
         y_pels:        0,
         colors_used:   0,
         colors_needed: 0,
      };
      let mut bits: *mut c_void = ptr::null_mut();
      let dib = CreateDIBSection(
         screen,
         &raw const header,
         DIB_RGB_COLORS,
         &raw mut bits,
         ptr::null_mut(),
         0,
      );
      let memory = CreateCompatibleDC(screen);
      if dib.is_null() || memory.is_null() || bits.is_null() {
         if !dib.is_null() {
            DeleteObject(dib);
         }
         if !memory.is_null() {
            DeleteDC(memory);
         }
         ReleaseDC(ptr::null_mut(), screen);
         return false;
      }
      let old = SelectObject(memory, dib);
      let pixels = slice::from_raw_parts_mut(bits.cast::<u8>(), image.pixels.len());
      pixels.copy_from_slice(&image.pixels);
      let destination = Point { x, y };
      let source = Point { x: 0, y: 0 };
      let size = Size {
         cx: image.width,
         cy: image.height,
      };
      let blend = BlendFunction {
         blend_op:              AC_SRC_OVER,
         blend_flags:           0,
         source_constant_alpha: 255,
         alpha_format:          AC_SRC_ALPHA,
      };
      SetWindowPos(
         hwnd as *mut c_void,
         HWND_TOPMOST,
         x,
         y,
         image.width,
         image.height,
         SWP_NOACTIVATE | SWP_SHOWWINDOW,
      );
      let drawn = UpdateLayeredWindow(
         hwnd as *mut c_void,
         screen,
         &raw const destination,
         &raw const size,
         memory,
         &raw const source,
         0,
         &raw const blend,
         ULW_ALPHA,
      ) != 0;
      if drawn {
         ShowWindow(hwnd as *mut c_void, SW_SHOWNOACTIVATE);
         SetTimer(hwnd, TIMER_HIDE, 10_000, None);
      }
      SelectObject(memory, old);
      DeleteDC(memory);
      DeleteObject(dib);
      ReleaseDC(ptr::null_mut(), screen);
      drawn
   }
}

fn place(point: Point, width: i32, height: i32) -> (i32, i32) {
   let mut x = point.x + 12;
   let mut y = point.y + 12;
   // SAFETY: the monitor info is filled by Win32 for the chosen monitor.
   unsafe {
      let monitor = MonitorFromPoint(point, MONITOR_DEFAULTTONEAREST);
      let mut info = MonitorInfo {
         size: u32::try_from(size_of::<MonitorInfo>()).unwrap_or_default(),
         ..MonitorInfo::default()
      };
      if !monitor.is_null() && GetMonitorInfoW(monitor, &raw mut info) != 0 {
         x = x.clamp(
            info.work.left,
            (info.work.right - width).max(info.work.left),
         );
         y = y.clamp(
            info.work.top,
            (info.work.bottom - height).max(info.work.top),
         );
      }
   }
   (x, y)
}

struct Image {
   width:  i32,
   height: i32,
   pixels: Vec<u8>,
}

#[expect(
   clippy::cast_possible_truncation,
   clippy::cast_possible_wrap,
   clippy::cast_sign_loss,
   reason = "icon dimensions are at most 96px and the strip fits an i32"
)]
fn compose(buttons: &[Button]) -> (Image, Vec<Slot>) {
   let height = buttons
      .iter()
      .map(|button| button.icon.height)
      .max()
      .unwrap_or(0) as i32;
   if height == 0 {
      return (
         Image {
            width:  0,
            height: 0,
            pixels: Vec::new(),
         },
         Vec::new(),
      );
   }
   let widths = buttons
      .iter()
      .map(|button| button.icon.width as i32)
      .collect::<Vec<_>>();
   let width = widths.iter().sum::<i32>() + GAP * (buttons.len() as i32 - 1);
   let mut pixels = vec![0; (width * height * 4) as usize];
   let mut slots = Vec::with_capacity(buttons.len());
   let mut left = 0;
   for (button, slot_width) in buttons.iter().zip(widths) {
      let top = (height - button.icon.height as i32) / 2;
      for row in 0..button.icon.height as i32 {
         for column in 0..button.icon.width as i32 {
            let source = ((row * button.icon.width as i32 + column) * 4) as usize;
            let alpha = u32::from(button.icon.rgba[source + 3]);
            if alpha == 0 {
               continue;
            }
            let target = (((top + row) * width + left + column) * 4) as usize;
            pixels[target] = ((u32::from(button.icon.rgba[source + 2]) * alpha) / 255) as u8;
            pixels[target + 1] = ((u32::from(button.icon.rgba[source + 1]) * alpha) / 255) as u8;
            pixels[target + 2] = ((u32::from(button.icon.rgba[source]) * alpha) / 255) as u8;
            pixels[target + 3] = alpha as u8;
         }
      }
      slots.push(Slot {
         left,
         width: slot_width,
         id: button.id,
      });
      left += slot_width + GAP;
   }
   (
      Image {
         width,
         height,
         pixels,
      },
      slots,
   )
}

unsafe extern "system" fn mouse_proc(code: i32, wparam: usize, lparam: isize) -> isize {
   if code >= 0 {
      // SAFETY: a WH_MOUSE_LL callback always receives MSLLHOOKSTRUCT.
      let info = unsafe { &*(lparam as *const MouseHookStruct) };
      match u32::try_from(wparam).unwrap_or_default() {
         WM_LBUTTONDOWN => down(info.point),
         WM_MOUSEMOVE => moved(info.point),
         WM_LBUTTONUP => up(info.point),
         _ => {},
      }
   }
   // SAFETY: the next hook in the chain owns the event.
   unsafe { CallNextHookEx(ptr::null_mut(), code, wparam, lparam) }
}

fn down(point: Point) {
   let rect = *visible_rect();
   if let Some(rect) = rect
      && point.x >= rect.left
      && point.x < rect.right
      && point.y >= rect.top
      && point.y < rect.bottom
   {
      return;
   }
   hide();
   if !discord_foreground() {
      return;
   }
   if held(VK_CONTROL) || held(VK_MENU) || held(VK_SHIFT) {
      return;
   }
   let mut drag = DRAG.lock().unwrap_or_else(PoisonError::into_inner);
   let now = Instant::now();
   let quick = drag
      .last_up
      .is_some_and(|up| now.duration_since(up) <= Duration::from_millis(450));
   let dx = point.x - drag.last.x;
   let dy = point.y - drag.last.y;
   let near = dx * dx + dy * dy <= 36;
   drag.clicks = if quick && near {
      drag.clicks.saturating_add(1).min(3)
   } else {
      1
   };
   drag.last = point;
   drag.down = true;
   drag.start = point;
   drag.moved = 0;
}

fn moved(point: Point) {
   let mut drag = DRAG.lock().unwrap_or_else(PoisonError::into_inner);
   if !drag.down {
      return;
   }
   let dx = point.x - drag.start.x;
   let dy = point.y - drag.start.y;
   drag.moved = drag.moved.max(dx * dx + dy * dy);
}

fn up(_point: Point) {
   let mut drag = DRAG.lock().unwrap_or_else(PoisonError::into_inner);
   // A drag selects a range; a double or triple click selects a word or line
   // without moving the pointer.
   let selected = drag.down && (drag.moved >= 36 || drag.clicks >= 2);
   drag.down = false;
   drag.moved = 0;
   drag.last_up = Some(Instant::now());
   drop(drag);
   if !selected
      || buttons().is_empty()
      || !discord_foreground()
      || COPYING.swap(true, Ordering::AcqRel)
   {
      return;
   }
   if thread::Builder::new()
      .name("sunbird-selection-copy".to_owned())
      .spawn(|| {
         thread::sleep(Duration::from_millis(120));
         if let Some(text) = capture() {
            *current_text() = Some(text);
            wake(WM_APP_SHOW);
         }
         COPYING.store(false, Ordering::Release);
      })
      .is_err()
   {
      COPYING.store(false, Ordering::Release);
   }
}

fn held(key: u16) -> bool {
   // SAFETY: reads this thread's key state, no pointers involved.
   unsafe { GetAsyncKeyState(i32::from(key)) < 0 }
}

fn discord_foreground() -> bool {
   // SAFETY: the window handle and process id are read, not owned.
   unsafe {
      let foreground = GetForegroundWindow();
      if foreground.is_null() {
         return false;
      }
      let mut process = 0;
      GetWindowThreadProcessId(foreground as isize, &raw mut process);
      process == GetCurrentProcessId()
   }
}

fn capture() -> Option<String> {
   if !discord_foreground() {
      return None;
   }
   let snapshot = clipboard_snapshot();
   if matches!(snapshot, Snapshot::Other) {
      return None;
   }
   let sequence = clipboard_sequence();
   if !copy_selection() {
      return None;
   }
   let mut selected = None;
   let deadline = Instant::now() + Duration::from_millis(800);
   while Instant::now() < deadline {
      thread::sleep(Duration::from_millis(25));
      if clipboard_sequence() != sequence
         && let Some(text) = read_clipboard_text()
      {
         let text = text.trim().to_owned();
         if !text.is_empty() {
            selected = Some(text);
            break;
         }
      }
   }
   restore(snapshot);
   let text = selected?;
   if text.chars().count() < 2 || text.len() > MAX_TEXT {
      return None;
   }
   Some(text)
}

fn clipboard_sequence() -> u32 {
   // SAFETY: no pointers involved.
   unsafe { GetClipboardSequenceNumber() }
}

fn clipboard_snapshot() -> Snapshot {
   // SAFETY: the clipboard is opened and closed in this function.
   unsafe {
      if OpenClipboard(ptr::null_mut()) == 0 {
         return Snapshot::Other;
      }
      let mut any = false;
      let mut other = false;
      let mut text = None;
      let mut format = EnumClipboardFormats(0);
      while format != 0 {
         any = true;
         match format {
            CF_UNICODETEXT => text = read_clipboard_text_locked(),
            CF_TEXT | CF_OEMTEXT | CF_LOCALE => {},
            _ => other = true,
         }
         format = EnumClipboardFormats(format);
      }
      CloseClipboard();
      if other {
         return Snapshot::Other;
      }
      match text {
         Some(text) => Snapshot::Text(text),
         None if any => Snapshot::Other,
         None => Snapshot::Empty,
      }
   }
}

fn read_clipboard_text() -> Option<String> {
   // SAFETY: the clipboard is opened and closed here.
   unsafe {
      if OpenClipboard(ptr::null_mut()) == 0 {
         return None;
      }
      let text = read_clipboard_text_locked();
      CloseClipboard();
      text
   }
}

unsafe fn read_clipboard_text_locked() -> Option<String> {
   // SAFETY: the caller holds the clipboard open.
   let handle = unsafe { GetClipboardData(CF_UNICODETEXT) };
   if handle.is_null() {
      return None;
   }
   // SAFETY: a CF_UNICODETEXT handle is a NUL terminated UTF-16 string.
   unsafe {
      let pointer = GlobalLock(handle);
      if pointer.is_null() {
         return None;
      }
      let start = pointer.cast::<u16>();
      let limit = GlobalSize(handle) / size_of::<u16>();
      let mut length = 0;
      while length < limit && *start.add(length) != 0 {
         length += 1;
      }
      let text = String::from_utf16_lossy(slice::from_raw_parts(start, length));
      GlobalUnlock(handle);
      Some(text)
   }
}

fn copy_selection() -> bool {
   if held(VK_CONTROL) || held(VK_MENU) || held(VK_SHIFT) || held(VK_LWIN) || held(VK_RWIN) {
      return false;
   }
   let inputs = [
      key_input(VK_CONTROL, 0),
      key_input(VK_C, 0),
      key_input(VK_C, KEYEVENTF_KEYUP),
      key_input(VK_CONTROL, KEYEVENTF_KEYUP),
   ];
   let count = u32::try_from(inputs.len()).unwrap_or_default();
   let size = i32::try_from(size_of::<Input>()).unwrap_or_default();
   // SAFETY: `inputs` is a live array of `count` entries, each `size` bytes.
   unsafe { SendInput(count, inputs.as_ptr(), size) == count }
}

const fn key_input(key: u16, flags: u32) -> Input {
   Input {
      kind: 1,
      data: InputData {
         keyboard: KeyboardInput {
            key,
            scan: 0,
            flags,
            time: 0,
            extra: 0,
         },
      },
   }
}

fn restore(snapshot: Snapshot) {
   match snapshot {
      Snapshot::Text(text) => {
         if !set_clipboard_text(&text) {
            log::warn!("selection button: could not restore the clipboard text");
         }
      },
      Snapshot::Empty => clear_clipboard(),
      Snapshot::Other => {},
   }
}

fn set_clipboard_text(text: &str) -> bool {
   let units = text.encode_utf16().chain([0]).collect::<Vec<_>>();
   let bytes = units.len() * size_of::<u16>();
   // SAFETY: the clipboard memory is allocated, filled and handed to Win32.
   unsafe {
      if OpenClipboard(ptr::null_mut()) == 0 {
         return false;
      }
      if EmptyClipboard() == 0 {
         CloseClipboard();
         return false;
      }
      let memory = GlobalAlloc(GMEM_MOVEABLE, bytes);
      if memory.is_null() {
         CloseClipboard();
         return false;
      }
      let pointer = GlobalLock(memory);
      if pointer.is_null() {
         GlobalFree(memory);
         CloseClipboard();
         return false;
      }
      ptr::copy_nonoverlapping(units.as_ptr(), pointer.cast::<u16>(), units.len());
      GlobalUnlock(memory);
      if SetClipboardData(CF_UNICODETEXT, memory).is_null() {
         GlobalFree(memory);
         CloseClipboard();
         return false;
      }
      CloseClipboard();
      true
   }
}

fn clear_clipboard() {
   // SAFETY: the clipboard is opened and closed here.
   unsafe {
      if OpenClipboard(ptr::null_mut()) != 0 {
         EmptyClipboard();
         CloseClipboard();
      }
   }
}

static DRAG: Mutex<Drag> = Mutex::new(Drag {
   down:    false,
   start:   Point { x: 0, y: 0 },
   last:    Point { x: 0, y: 0 },
   moved:   0,
   clicks:  0,
   last_up: None,
});

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Point {
   x: i32,
   y: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct WinRect {
   left:   i32,
   top:    i32,
   right:  i32,
   bottom: i32,
}

#[repr(C)]
struct Msg {
   hwnd:    *mut c_void,
   message: u32,
   wparam:  usize,
   lparam:  isize,
   time:    u32,
   point:   Point,
   private: u32,
}

impl Default for Msg {
   fn default() -> Self {
      Self {
         hwnd:    ptr::null_mut(),
         message: 0,
         wparam:  0,
         lparam:  0,
         time:    0,
         point:   Point::default(),
         private: 0,
      }
   }
}

#[repr(C)]
struct WndClassExW {
   cb_size:    u32,
   style:      u32,
   wnd_proc:   unsafe extern "system" fn(isize, u32, usize, isize) -> isize,
   cls_extra:  i32,
   wnd_extra:  i32,
   instance:   *mut c_void,
   icon:       *mut c_void,
   cursor:     *mut c_void,
   background: *mut c_void,
   menu_name:  *const u16,
   class_name: *const u16,
   icon_sm:    *mut c_void,
}

#[repr(C)]
struct MouseHookStruct {
   point:      Point,
   mouse_data: u32,
   flags:      u32,
   time:       u32,
   extra:      usize,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Size {
   cx: i32,
   cy: i32,
}

#[repr(C)]
struct BitmapInfoHeader {
   size:          u32,
   width:         i32,
   height:        i32,
   planes:        u16,
   bit_count:     u16,
   compression:   u32,
   size_image:    u32,
   x_pels:        i32,
   y_pels:        i32,
   colors_used:   u32,
   colors_needed: u32,
}

#[repr(C)]
struct BlendFunction {
   blend_op:              u8,
   blend_flags:           u8,
   source_constant_alpha: u8,
   alpha_format:          u8,
}

#[repr(C)]
#[derive(Default)]
struct MonitorInfo {
   size:    u32,
   monitor: WinRect,
   work:    WinRect,
   flags:   u32,
}

#[repr(C)]
struct Input {
   kind: u32,
   data: InputData,
}

#[repr(C)]
union InputData {
   mouse:    MouseInput,
   keyboard: KeyboardInput,
   hardware: HardwareInput,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct MouseInput {
   dx:         i32,
   dy:         i32,
   mouse_data: u32,
   flags:      u32,
   time:       u32,
   extra:      usize,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct KeyboardInput {
   key:   u16,
   scan:  u16,
   flags: u32,
   time:  u32,
   extra: usize,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct HardwareInput {
   message: u32,
   param_l: u16,
   param_h: u16,
}

#[link(name = "user32")]
unsafe extern "system" {
   fn OpenClipboard(hwnd: *mut c_void) -> i32;
   fn CloseClipboard() -> i32;
   fn EmptyClipboard() -> i32;
   fn SetClipboardData(format: u32, memory: *mut c_void) -> *mut c_void;
   fn GetClipboardData(format: u32) -> *mut c_void;
   fn EnumClipboardFormats(format: u32) -> u32;
   fn GetClipboardSequenceNumber() -> u32;
   fn RegisterClassExW(class: *const WndClassExW) -> u16;
   fn CreateWindowExW(
      ex_style: u32,
      class_name: *const u16,
      window_name: *const u16,
      style: u32,
      x: i32,
      y: i32,
      width: i32,
      height: i32,
      parent: isize,
      menu: isize,
      instance: *mut c_void,
      param: *const c_void,
   ) -> isize;
   fn DestroyWindow(hwnd: *mut c_void) -> i32;
   fn DefWindowProcW(hwnd: isize, message: u32, wparam: usize, lparam: isize) -> isize;
   fn GetMessageW(message: *mut Msg, hwnd: *mut c_void, min: u32, max: u32) -> i32;
   fn TranslateMessage(message: *const Msg) -> i32;
   fn DispatchMessageW(message: *const Msg) -> isize;
   fn PostMessageW(hwnd: isize, message: u32, wparam: usize, lparam: isize) -> i32;
   fn PostQuitMessage(code: i32);
   fn GetCursorPos(point: *mut Point) -> i32;
   fn GetForegroundWindow() -> *mut c_void;
   fn GetWindowThreadProcessId(hwnd: isize, process: *mut u32) -> u32;
   fn GetAsyncKeyState(key: i32) -> i16;
   fn LoadCursorW(instance: *mut c_void, name: *const u16) -> *mut c_void;
   fn SetWindowsHookExW(
      id: i32,
      procedure: Option<unsafe extern "system" fn(i32, usize, isize) -> isize>,
      module: *mut c_void,
      thread: u32,
   ) -> *mut c_void;
   fn UnhookWindowsHookEx(hook: *mut c_void) -> i32;
   fn CallNextHookEx(hook: *mut c_void, code: i32, wparam: usize, lparam: isize) -> isize;
   fn ShowWindow(hwnd: *mut c_void, command: i32) -> i32;
   fn SetWindowPos(
      hwnd: *mut c_void,
      after: isize,
      x: i32,
      y: i32,
      width: i32,
      height: i32,
      flags: u32,
   ) -> i32;
   fn SetTimer(
      hwnd: isize,
      id: usize,
      millis: u32,
      callback: Option<unsafe extern "system" fn(isize, u32, usize, u32)>,
   ) -> usize;
   fn KillTimer(hwnd: isize, id: usize) -> i32;
   fn UpdateLayeredWindow(
      hwnd: *mut c_void,
      destination: *mut c_void,
      point: *const Point,
      size: *const Size,
      source: *mut c_void,
      source_point: *const Point,
      key: u32,
      blend: *const BlendFunction,
      flags: u32,
   ) -> i32;
   fn GetDC(hwnd: *mut c_void) -> *mut c_void;
   fn ReleaseDC(hwnd: *mut c_void, dc: *mut c_void) -> i32;
   fn MonitorFromPoint(point: Point, flags: u32) -> *mut c_void;
   fn GetMonitorInfoW(monitor: *mut c_void, info: *mut MonitorInfo) -> i32;
   fn SendInput(count: u32, inputs: *const Input, size: i32) -> u32;
}

#[link(name = "gdi32")]
unsafe extern "system" {
   fn CreateDIBSection(
      dc: *mut c_void,
      header: *const BitmapInfoHeader,
      usage: u32,
      bits: *mut *mut c_void,
      section: *mut c_void,
      offset: u32,
   ) -> *mut c_void;
   fn CreateCompatibleDC(dc: *mut c_void) -> *mut c_void;
   fn SelectObject(dc: *mut c_void, object: *mut c_void) -> *mut c_void;
   fn DeleteObject(object: *mut c_void) -> i32;
   fn DeleteDC(dc: *mut c_void) -> i32;
}

#[link(name = "kernel32")]
unsafe extern "system" {
   fn GlobalAlloc(flags: u32, bytes: usize) -> *mut c_void;
   fn GlobalSize(memory: *mut c_void) -> usize;
   fn GlobalLock(memory: *mut c_void) -> *mut c_void;
   fn GlobalUnlock(memory: *mut c_void) -> i32;
   fn GlobalFree(memory: *mut c_void) -> *mut c_void;
   fn GetModuleHandleW(name: *const u16) -> *mut c_void;
   fn GetCurrentProcessId() -> u32;
}

#[cfg(test)]
mod tests {
   use base64::Engine as _;

   use super::icon_from_data_uri;

   fn icon(width: u32, height: u32) -> String {
      let mut bytes = Vec::new();
      {
         let mut encoder = png::Encoder::new(&mut bytes, width, height);
         encoder.set_color(png::ColorType::Rgba);
         encoder.set_depth(png::BitDepth::Eight);
         let mut writer = encoder.write_header().unwrap();
         writer
            .write_image_data(&vec![0x7F; (width * height * 4) as usize])
            .unwrap();
      }
      format!(
         "data:image/png;base64,{}",
         base64::engine::general_purpose::STANDARD.encode(bytes)
      )
   }

   #[test]
   fn decodes_a_png_icon() {
      let icon = icon_from_data_uri(&icon(32, 16)).unwrap();
      assert_eq!((icon.width, icon.height), (32, 16));
      assert_eq!(icon.rgba.len(), 32 * 16 * 4);
   }

   #[test]
   fn refuses_large_or_malformed_icons() {
      assert!(icon_from_data_uri(&icon(97, 1)).is_err());
      assert!(icon_from_data_uri("data:image/png;base64,not-base64").is_err());
      assert!(icon_from_data_uri("https://example.com/icon.png").is_err());
   }
}
