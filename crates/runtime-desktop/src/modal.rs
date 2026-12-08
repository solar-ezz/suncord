//! Native GPUI / Mana modal overlay, syntax-colorized code viewer, and native
//! `TextInput` / `TextArea` editors for Desktop Phoenix.
//!
//! Hooks Discord's window root render (`modal-layer-scrim` ->
//! `WindowRoot::render`) and composes Discord's own
//! `mana_html::hosted::modal::Modal`, `TextInput`, and `TextArea` natively on
//! top of the active window — no Win32 popup windows and no `WebView2`
//! overlays.

use std::{
   collections::{
      HashMap,
      HashSet,
      VecDeque,
   },
   ffi::c_void,
   mem::MaybeUninit,
   ops::{
      Deref,
      DerefMut,
   },
   ptr,
   slice,
   str,
   sync::{
      Arc,
      Condvar,
      LazyLock,
      Mutex,
      MutexGuard,
      OnceLock,
      PoisonError,
      atomic::{
         AtomicBool,
         AtomicU64,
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
use phoenix_runtime::{
   Align,
   ButtonStyle,
   IconSpec,
   PageEvent,
   PageKind,
   PageNode,
   TextStyle,
   highlight::{
      self,
      JsonKind,
      Kind,
   },
   js::At,
};
#[cfg(arm64_desktop)]
use phoenix_sigs::locate::{
   gpui_layout::DivLayout,
   modal,
};
use phoenix_sigs::{
   layout,
   locate::{
      fields::{
         FieldLayout,
         Placeholders,
         ValueArg,
      },
      modal::{
         Dismiss,
         ModalLayout,
      },
      scale_fade::ScaleFadeLayout,
      settings,
   },
};

use crate::{
   gpui::{
      self,
      BtnSize,
      BtnVariant,
      RawAnyElement,
      RawButton,
      RawDiv,
      RcFnVtbl,
      Scratch,
      SharedString,
      Style,
      W_FULL,
      argb_to_hsla,
      gpui_px,
      intern_str,
   },
   located::LazyIndex,
   os::{
      DesktopOs,
      Os,
   },
   sret_wrap,
};

const MAX_HIGHLIGHT_LINES: usize = 600;
const MONO_FONT: &str = "gg sans mono";

// GitHub-Dark and GitHub-Light syntax accent palettes (ARGB -> HSLA).
struct SyntaxColors {
   key:     u32,
   string:  u32,
   number:  u32,
   bool_:   u32,
   null:    u32,
   punct:   u32,
   keyword: u32,
   comment: u32,
}

const SYNTAX_DARK: SyntaxColors = SyntaxColors {
   key:     0xFF79_C0FF,
   string:  0xFF7E_E787,
   number:  0xFFFF_A657,
   bool_:   0xFFD2_A8FF,
   null:    0xFFFF_7B72,
   punct:   0xFF8B_949E,
   keyword: 0xFFFF_7B72,
   comment: 0xFF8B_949E,
};

const SYNTAX_LIGHT: SyntaxColors = SyntaxColors {
   key:     0xFF05_50AE,
   string:  0xFF11_6329,
   number:  0xFF95_3800,
   bool_:   0xFF66_39BA,
   null:    0xFFCF_222E,
   punct:   0xFF57_606A,
   keyword: 0xFFCF_222E,
   comment: 0xFF57_606A,
};

fn col_muted() -> u32 {
   crate::mana_theme::color_to_argb(crate::mana_theme::sunbird_palette().text_muted)
}

fn col_error() -> u32 {
   crate::mana_theme::color_to_argb(crate::mana_theme::sunbird_palette().danger)
}

fn col_ok() -> u32 {
   crate::mana_theme::color_to_argb(crate::mana_theme::sunbird_palette().positive)
}

// ---------------------------------------------------------------------------
// Public Modal Specs
// ---------------------------------------------------------------------------

/// A clickable action button inside a native GPUI page modal
/// (`phoenix.ui.openPage`).
#[derive(Clone)]
pub struct ModalButton {
   pub label:    String,
   pub danger:   bool,
   /// Drawn as the page's main action.
   pub primary:  bool,
   /// Renders the button as inactive and skips attaching a click handler.
   pub disabled: bool,
   pub on_press: Arc<dyn Fn() + Send + Sync>,
}

/// What pressing an element on a page does, run on a worker thread.
pub type OnPress = Arc<dyn Fn() + Send + Sync>;

/// A section inside a native GPUI page modal (`phoenix.ui.openPage`).
#[derive(Clone)]
pub enum ModalSection {
   Buttons {
      title:   Option<String>,
      buttons: Vec<ModalButton>,
   },
   Text {
      title: Option<String>,
      text:  String,
   },
   Notice {
      title:  String,
      text:   String,
      danger: bool,
   },
   /// Buttons in a page's footer, left of its Close.
   Footer(Vec<ModalButton>),
   Code {
      title:     Option<String>,
      text:      String,
      monospace: bool,
      highlight: bool,
   },
   /// A Mana `Switch` row. The page is rebuilt from its spec every frame, so
   /// `on_toggle` replaces the page with `checked` flipped to show the change.
   Switch {
      id:          String,
      label:       String,
      description: Option<String>,
      checked:     bool,
      on_toggle:   Arc<dyn Fn(bool) + Send + Sync>,
   },
   /// A native text box holding `initial` when the page opens, whose text
   /// goes to `on_change` on a worker thread each time it changes (when a
   /// listener is attached). Its `id` keeps the same box across frames.
   Field {
      id:          String,
      label:       String,
      description: Option<String>,
      initial:     String,
      placeholder: Option<String>,
      multiline:   bool,
      on_change:   Option<Arc<dyn Fn(String) + Send + Sync>>,
   },
   /// Wrapped status badges (`(label, optional ARGB accent)`).
   Pills(Vec<(String, Option<u32>)>),
   /// A wasm plugin's node tree, drawn as built, reporting to `on_event`.
   Tree {
      page:     u64,
      root:     PageNode,
      on_event: Arc<dyn Fn(PageEvent) + Send + Sync>,
   },
   /// A dropdown showing `chosen`. `toggle` opens and closes its menu of
   /// `options` (label, whether chosen, what picking it does), drawn under it
   /// while `open`, with checkmarks on chosen options when `checks`. When
   /// `custom_toggle` is set, the custom dropdown path is used so `toggle` and
   /// `open` remain wired instead of delegating to Discord's native select.
   /// `toggle_token` identifies a default-toggle JS control so stale queued
   /// toggles cannot flip a replacement control reusing the same GPUI slot.
   Select {
      id:            String,
      label:         String,
      description:   Option<String>,
      chosen:        String,
      open:          bool,
      checks:        bool,
      custom_toggle: bool,
      toggle_token:  Option<u64>,
      toggle:        OnPress,
      options:       Vec<(String, bool, OnPress)>,
   },
}

/// Specification for a native GPUI plugin page (`phoenix.ui.openPage`).
#[derive(Clone)]
pub struct PageModalSpec {
   pub title:    String,
   pub sections: Vec<ModalSection>,
}

/// A native `phoenix.ui.choose` / `showSheet` dialog whose answer a waiting
/// worker thread reads.
pub struct Choice {
   picked: Mutex<Option<i32>>,
   done:   Condvar,
}

impl Choice {
   const fn new() -> Self {
      Self {
         picked: Mutex::new(None),
         done:   Condvar::new(),
      }
   }

   /// Records `index` unless the dialog already answered.
   pub fn pick(&self, index: i32) {
      let mut picked = self.picked.lock().unwrap_or_else(PoisonError::into_inner);
      if picked.is_none() {
         *picked = Some(index);
      }
      drop(picked);
      self.done.notify_all();
   }

   /// Waits for the picked index, or `None` when `timeout` passes first.
   pub fn wait(&self, timeout: Duration) -> Option<i32> {
      let picked = self.picked.lock().unwrap_or_else(PoisonError::into_inner);
      let (picked, _) = self
         .done
         .wait_timeout_while(picked, timeout, |picked| picked.is_none())
         .unwrap_or_else(PoisonError::into_inner);
      *picked
   }
}

/// One button of a native choose dialog.
pub struct ChoiceOption {
   pub label:  String,
   pub danger: bool,
}

#[derive(Clone)]
struct CodeEditorModal {
   plugin:       String,
   pending_init: Option<String>,
   status:       FieldStatus,
   /// Where the last save stopped, drawn under the status.
   excerpt:      Option<Excerpt>,
   /// The code drawn read-only in color, or `None` while it is edited, shared
   /// since every frame's snapshot holds it.
   preview:      Option<Arc<CodeLines>>,
   /// The page it opened over, which comes back when it closes.
   under:        Option<(u64, PageModalSpec)>,
}

/// The lines around where a plugin's code failed.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Excerpt {
   /// The first line's number, counted from 1.
   first: usize,
   text:  String,
   /// The failing line and column, marked with a caret.
   caret: Option<(usize, usize)>,
}

impl Excerpt {
   /// Lines shown before and after the failing one.
   const AROUND: usize = 2;

   fn of(code: &str, at: At) -> Option<Self> {
      let lines: Vec<&str> = code
         .split('\n')
         .map(|line| line.trim_end_matches('\r'))
         .collect();
      let (first, last, caret) = match at {
         At::Line { line, column } => {
            let first = line.saturating_sub(Self::AROUND).max(1);
            (
               first,
               (line + Self::AROUND).min(lines.len()),
               Some((line, column)),
            )
         },
         // A missing `}` shows at the end, so show the last lines that hold
         // code.
         At::End => {
            let last = lines.iter().rposition(|line| !line.trim().is_empty())? + 1;
            (last.saturating_sub(Self::AROUND).max(1), last, None)
         },
         At::Nowhere => return None,
      };
      Some(Self {
         first,
         text: lines.get(first - 1..last)?.join("\n"),
         caret,
      })
   }
}

#[derive(Clone)]
enum FieldStatus {
   Idle,
   Working(String),
   Failed(String),
}

impl FieldStatus {
   fn line(&self) -> Option<(&str, u32)> {
      match self {
         Self::Idle => None,
         Self::Working(msg) => Some((msg, col_ok())),
         Self::Failed(msg) => Some((msg, col_error())),
      }
   }
}

/// A plugin's secret setting, typed into the one-line field. Other settings
/// are edited in place on the plugin's page, but a secret is never drawn, so
/// the field starts empty.
#[derive(Clone)]
pub struct SettingField {
   pub plugin: String,
   pub key:    String,
   pub title:  String,
   /// Runs on a worker thread once the value is saved.
   pub then:   Option<Arc<dyn Fn() + Send + Sync>>,
}

/// A one-line field a plugin asks for, like `phoenix.ui.addProfileTab`'s
/// input block.
#[derive(Clone)]
pub struct Prompt {
   pub title:     String,
   pub on_submit: Arc<dyn Fn(String) + Send + Sync>,
}

/// What the one-line field modal's text goes to.
#[derive(Clone)]
enum FieldTarget {
   Install,
   Setting(SettingField),
   Prompt(Prompt),
}

/// The one-line field modal: a plugin URL to install, a setting, or a prompt.
#[derive(Clone)]
struct InstallUrlModal {
   target:       FieldTarget,
   pending_init: Option<String>,
   status:       FieldStatus,
   /// The page it opened over, which comes back when it closes.
   under:        Option<(u64, PageModalSpec)>,
}

#[derive(Clone)]
enum ActiveModal {
   Page {
      id:   u64,
      spec: PageModalSpec,
   },
   /// A choose dialog, over the page it returns to when answered.
   Choice {
      spec:   PageModalSpec,
      choice: Arc<Choice>,
      under:  Option<(u64, PageModalSpec)>,
   },
   CodeEditor(CodeEditorModal),
   InstallUrl(InstallUrlModal),
}

/// The active modal copied out of the state lock for one render pass. A choose
/// dialog draws as the page it is.
enum Snapshot {
   Page(PageModalSpec),
   Choice(PageModalSpec),
   CodeEditor(CodeEditorModal),
   InstallUrl(InstallUrlModal),
}

// ---------------------------------------------------------------------------
// ABI Mirrors & Resolved Discord Symbols
// ---------------------------------------------------------------------------

type RawModal = Scratch<{ layout::SCRATCH_CAP }>;
type RawTextInput = Scratch<{ layout::SCRATCH_CAP }>;
type RawTextArea = Scratch<{ layout::SCRATCH_CAP }>;
type RawScaleFade = Scratch<{ layout::SCALE_FADE_CAP }>;

#[repr(C, align(8))]
#[derive(Clone, Copy)]
struct RawEntity {
   id_lo: u32,
   id_hi: u32,
   rest:  [u64; 3],
}
const _: () = assert!(size_of::<RawEntity>() == layout::ENTITY);

#[repr(C)]
struct RawVecAny {
   cap: usize,
   ptr: *mut RawAnyElement,
   len: usize,
}

/// `Workspace::render_overlays(sret, .., window, cx)`, which builds have given
/// four and five arguments. The detour takes and forwards the twelve the
/// locator allows, and a function never reads the extra ones.
type OverlayRenderFn = unsafe extern "C" fn(
   sret: *mut RawVecAny,
   a1: usize,
   a2: usize,
   a3: usize,
   a4: usize,
   a5: usize,
   a6: usize,
   a7: usize,
   a8: usize,
   a9: usize,
   a10: usize,
   a11: usize,
) -> *mut RawVecAny;

/// How many arguments the hooked overlay render takes, the window and its
/// context last.
static OVERLAY_ARGS: AtomicUsize = AtomicUsize::new(5);

type VecPushAnyFn = unsafe extern "C" fn(*mut RawVecAny, *mut RawAnyElement);

type ModalNewFn = unsafe extern "C" fn(*mut RawModal, *const SharedString) -> *mut RawModal;
type ModalIntoAnyFn = unsafe extern "C" fn(*mut RawAnyElement, *mut RawModal) -> *mut RawAnyElement;
type ModalChildDivFn =
   unsafe extern "C" fn(*mut RawModal, *mut RawModal, *mut RawDiv) -> *mut RawModal;
type ModalFooterBtnFn =
   unsafe extern "C" fn(*mut RawModal, *mut RawModal, *mut RawButton) -> *mut RawModal;
type DivIdFn = unsafe extern "C" fn(*mut RawDiv, *mut RawDiv, *const u8, usize) -> *mut RawDiv;

type CxNewFieldFn =
   unsafe extern "C" fn(*mut RawEntity, *mut c_void, *mut c_void) -> *mut RawEntity;
type EntityMapGetFn = unsafe extern "C" fn(*mut c_void, u32, u32) -> *mut c_void;
type TextGetFn =
   unsafe extern "C" fn(*mut SharedString, *const c_void, *const c_void) -> *mut SharedString;
/// `Arc<str>` layout for `Arc::drop_slow`: data pointer then payload length.
#[repr(C)]
struct RawArcStr {
   ptr: *const u8,
   len: usize,
}

type ArcDropSlowFn = unsafe extern "C" fn(*mut RawArcStr);
/// `FieldState::set_value(&mut self, value: &String, window, cx)`.
type SetValueFn = unsafe extern "C" fn(*mut c_void, *const RawString, *mut c_void, *mut RawContext);
/// `FieldState::set_value(&mut self, data, len, window, cx)`, where the build
/// passes the `&String`'s data and length instead.
type SetValuePromotedFn =
   unsafe extern "C" fn(*mut c_void, *const u8, usize, *mut c_void, *mut RawContext);

/// `FieldState::set_value` in the shape this build takes its value.
#[derive(Clone, Copy)]
enum SetValue {
   Borrowed(SetValueFn),
   Promoted(SetValuePromotedFn),
}
/// `App::update_entity` behind `dyn FnMut(&mut dyn Any, &mut App)`: the
/// entity, its type name for lease panics, and the closure.
type UpdateEntityDynFn = unsafe extern "C" fn(
   *mut c_void,
   *const RawEntity,
   *const u8,
   usize,
   *mut c_void,
   *const RcFnVtbl,
);
type EntityDowngradeFn = unsafe extern "C" fn(*mut RawEntity, *const RawEntity) -> *mut RawEntity;
type WeakDropFn = unsafe extern "C" fn(*mut c_void);

/// A `String`, which `set_value` borrows: capacity, data, length.
#[repr(C)]
struct RawString {
   cap: usize,
   ptr: *const u8,
   len: usize,
}

/// `Context<FieldState>`: the app and the field's `WeakEntity`.
#[repr(C, align(8))]
struct RawContext {
   app:  *mut c_void,
   weak: RawEntity,
}
type TextInputNewFn =
   unsafe extern "C" fn(*mut RawTextInput, *const RawEntity) -> *mut RawTextInput;
type TextInputIntoAnyFn =
   unsafe extern "C" fn(*mut RawAnyElement, *mut RawTextInput) -> *mut RawAnyElement;
type TextAreaNewFn = unsafe extern "C" fn(*mut RawTextArea, *const RawEntity) -> *mut RawTextArea;
type TextAreaIntoAnyFn =
   unsafe extern "C" fn(*mut RawAnyElement, *mut RawTextArea) -> *mut RawAnyElement;
type ListenerPushFn = unsafe extern "C" fn(*mut c_void, *mut u8, *const RcFnVtbl);
type IsHoveredFn = unsafe extern "C" fn(*const c_void, *const c_void) -> bool;
type AnimationFrameFn = unsafe extern "C" fn(*mut c_void, *mut c_void);
type ScaleFadeIntoAnyFn = unsafe extern "C" fn(
   *mut RawAnyElement,
   *mut RawScaleFade,
   *const c_void,
) -> *mut RawAnyElement;

struct ScaleFadeSymbols {
   into_any:   ScaleFadeIntoAnyFn,
   caller_loc: *const c_void,
   layout:     ScaleFadeLayout,
}

struct ModalSymbols {
   vec_push_any:        VecPushAnyFn,
   modal_new:           ModalNewFn,
   modal_into_any:      ModalIntoAnyFn,
   modal_child_div:     ModalChildDivFn,
   modal_footer_button: ModalFooterBtnFn,
   div_id:              DivIdFn,
   layout:              ModalLayout,
}

/// Click-outside-to-close, wired the way Discord's own overlay `backdrop` is.
struct DismissSymbols {
   push:                 ListenerPushFn,
   is_hovered:           IsHoveredFn,
   /// `Div` offset of its `Box<Interactivity>`.
   interactivity:        usize,
   mouse_down_listeners: usize,
   propagate_event:      usize,
}

/// `build(out, name, len, kind, closure)` of a dismiss stack entry's config.
type DismissBuildFn = unsafe extern "C" fn(*mut u8, *const u8, usize, u8, *const u8);
/// `register(config, window, cx)`, which takes the config.
type DismissRegisterFn = unsafe extern "C" fn(*mut u8, *mut c_void, *mut c_void);

/// What [`register_dismiss`] calls, from
/// [`phoenix_sigs::locate::dismiss_stack::dismiss_stack`].
struct DismissStack {
   build:    DismissBuildFn,
   register: DismissRegisterFn,
   kind:     u8,
   /// The on-dismiss vtable `build` stores, which ours replaces.
   theirs:   usize,
   /// Ours: the same closure size and align, so Discord frees the `Rc` with
   /// the layout it allocated, and [`dismiss_modal`] as its `call`.
   ours:     &'static RcFnVtbl,
}

struct TextFieldSymbols {
   cx_new_single:       CxNewFieldFn,
   cx_new_multiline:    CxNewFieldFn,
   entity_map_get:      EntityMapGetFn,
   text_get:            TextGetFn,
   arc_drop_slow:       ArcDropSlowFn,
   set_value:           SetValue,
   update_entity_dyn:   UpdateEntityDynFn,
   entity_downgrade:    EntityDowngradeFn,
   weak_drop:           WeakDropFn,
   text_input_new:      TextInputNewFn,
   text_input_into_any: TextInputIntoAnyFn,
   text_area_new:       TextAreaNewFn,
   text_area_into_any:  TextAreaIntoAnyFn,
   layout:              FieldLayout,
}

// SAFETY: resolved static function pointers in `Discord.exe`.
unsafe impl Send for ModalSymbols {}
unsafe impl Sync for ModalSymbols {}
unsafe impl Send for TextFieldSymbols {}
unsafe impl Sync for TextFieldSymbols {}
unsafe impl Send for DismissSymbols {}
unsafe impl Sync for DismissSymbols {}
unsafe impl Send for ScaleFadeSymbols {}
unsafe impl Sync for ScaleFadeSymbols {}

static ORIG_OVERLAY_RENDER: OnceLock<OverlayRenderFn> = OnceLock::new();

/// The Settings layer's render, `fn(sret, layer, window, cx) -> sret`.
type SettingsLayerFn = unsafe extern "C" fn(
   *mut RawAnyElement,
   *mut c_void,
   *mut c_void,
   *mut c_void,
) -> *mut RawAnyElement;
static ORIG_SETTINGS_LAYER: OnceLock<SettingsLayerFn> = OnceLock::new();
/// Whether the open modal is drawn inside the Settings layer, from Settings'
/// first render while it is open until it closes. GPUI renders `Workspace` and
/// Settings independently (each re-renders only when notified, and replays its
/// last frame otherwise), so deciding this per frame made the modal flash
/// between the two.
static IN_SETTINGS: AtomicBool = AtomicBool::new(false);
/// When Settings last rendered, in ms since [`gpui::now_ms`]'s start.
static SETTINGS_AT: AtomicU64 = AtomicU64::new(0);
/// Settings this recently rendered may still be open: the press that opens a
/// modal from it re-renders it first.
const SETTINGS_RECENT_MS: u64 = 500;
/// Whether a redraw is due once [`SETTINGS_RECENT_MS`] has passed.
static RECHECK: AtomicBool = AtomicBool::new(false);

static MODAL_SYM: OnceLock<ModalSymbols> = OnceLock::new();
static FIELD_SYM: OnceLock<TextFieldSymbols> = OnceLock::new();
static DISMISS_SYM: OnceLock<DismissSymbols> = OnceLock::new();
static DISMISS_STACK: OnceLock<DismissStack> = OnceLock::new();
static ANIMATION_FRAME: OnceLock<AnimationFrameFn> = OnceLock::new();
static SCALE_FADE: OnceLock<ScaleFadeSymbols> = OnceLock::new();
static PUMP_RUNNING: AtomicBool = AtomicBool::new(false);
/// Set while one mouse press is dispatched if it landed on the modal card.
static PRESS_IN_CARD: AtomicBool = AtomicBool::new(false);
static WINDOW_VAL_OFFSET: AtomicUsize = AtomicUsize::new(0);

// Discord's `modal-layer-card` spring parameters (open underdamped, close overdamped).
const MODAL_SCALE_FROM: f32 = 0.90;
const OPEN_STIFFNESS: f32 = 1000.0;
const OPEN_DAMPING: f32 = 48.0;
const CLOSE_STIFFNESS: f32 = 1200.0;
const CLOSE_DAMPING: f32 = 80.0;
const SETTLE_POS: f32 = 0.0004;
const SETTLE_VEL: f32 = 0.01;
const MAX_TRANSITION_SECS: f32 = 0.45;
const FALLBACK_TICK: Duration = Duration::from_millis(16);

#[derive(Clone, Copy)]
struct Transition {
   started:   Instant,
   from:      f32,
   vel0:      f32,
   target:    f32,
   stiffness: f32,
   damping:   f32,
}

impl Transition {
   const fn open(now: Instant) -> Self {
      Self::open_from(0.0, 0.0, now)
   }

   const fn open_from(from: f32, vel0: f32, now: Instant) -> Self {
      Self {
         started: now,
         from,
         vel0,
         target: 1.0,
         stiffness: OPEN_STIFFNESS,
         damping: OPEN_DAMPING,
      }
   }

   const fn close_from(from: f32, vel0: f32, now: Instant) -> Self {
      Self {
         started: now,
         from,
         vel0,
         target: 0.0,
         stiffness: CLOSE_STIFFNESS,
         damping: CLOSE_DAMPING,
      }
   }

   fn sample(&self, now: Instant) -> (f32, f32, bool) {
      let t = now.saturating_duration_since(self.started).as_secs_f32();
      if t >= MAX_TRANSITION_SECS {
         return (self.target, 0.0, true);
      }
      let d0 = self.from - self.target;
      let k = self.stiffness;
      let c = self.damping;
      let delta = c.mul_add(c, -4.0 * k);
      let (disp, vel) = if delta < 0.0 {
         let alpha = 0.5 * c;
         let wd = (-delta).sqrt() * 0.5;
         let b = alpha.mul_add(d0, self.vel0) / wd;
         let decay = (-alpha * t).exp();
         let (sin, cos) = (wd * t).sin_cos();
         let disp = decay * d0.mul_add(cos, b * sin);
         let vel = decay
            * b.mul_add(wd, -(alpha * d0))
               .mul_add(cos, (-d0).mul_add(wd, -(alpha * b)) * sin);
         (disp, vel)
      } else if delta > 0.0 {
         let root = delta.sqrt();
         let r1 = f32::midpoint(-c, root);
         let r2 = f32::midpoint(-c, -root);
         let c1 = (-r2).mul_add(d0, self.vel0) / (r1 - r2);
         let c2 = d0 - c1;
         let e1 = (r1 * t).exp();
         let e2 = (r2 * t).exp();
         (c1.mul_add(e1, c2 * e2), (c1 * r1).mul_add(e1, c2 * r2 * e2))
      } else {
         let alpha = 0.5 * c;
         let b = alpha.mul_add(d0, self.vel0);
         let decay = (-alpha * t).exp();
         let disp = decay * b.mul_add(t, d0);
         let vel = decay * (-alpha * b).mul_add(t, alpha.mul_add(-d0, b));
         (disp, vel)
      };
      if disp.abs() <= SETTLE_POS && vel.abs() <= SETTLE_VEL {
         (self.target, 0.0, true)
      } else {
         (self.target + disp, vel, false)
      }
   }
}

struct RenderFrame {
   snapshot:       Snapshot,
   progress:       f32,
   animating:      bool,
   interactive:    bool,
   instance_id:    u64,
   snapshot_epoch: u64,
   page_binding:   Option<(u64, u64)>,
   dismiss_target: Option<DismissTarget>,
   field_gen:      u64,
}

/// Identity of a rendered modal for scoping header X, scrim, footer Close, and
/// Escape dismissals so stale handlers from a replaced modal cannot close its
/// replacement before the replacement renders, while remaining valid across
/// in-place `update()` revisions of the same page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DismissTarget {
   Page(u64),
   Modal(u64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DismissScope {
   /// Internal programmatic dismissal (e.g. after saving a built-in dialog).
   Any,
   /// Dismissal bound to a specific rendered modal (header X, scrim, footer Close).
   Target(DismissTarget),
   /// Dismissal bound to the latest rendered modal in mana's dismiss stack (Escape).
   Rendered,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CloseDispatch {
   /// Run on a dedicated thread so WASM or built-in dismissal cannot stall behind
   /// queued JS page handlers.
   DetachedThread,
   /// Run on the single JS page worker so edits/actions queued before dismissal
   /// finish before JS `onClose`.
   PageWorker,
}

struct ModalState {
   active:                   Option<ActiveModal>,
   closing:                  Option<ActiveModal>,
   transition:               Option<Transition>,
   instance_id:              u64,
   /// Monotonic counter incremented on every [`Self::open`] call so non-page
   /// modals replaced in place without closing still get a distinct identity.
   modal_seq:                u64,
   snapshot_epoch:           u64,
   /// Monotonic revision bumped whenever the active modal opens, closes, or
   /// commits a page update, so pointer actions on superseded frames are
   /// rejected before flushing or running callbacks.
   page_rev:                 u64,
   /// Runs when the user dismisses the page with this id (its Close button or
   /// the scrim), but not when [`close_page`] closes it. Kept under the same
   /// lock as `active` so opening a page publishes its handler atomically.
   on_close:                 Option<(u64, CloseDispatch, OnClose)>,
   /// Primary footer action and scope snapshotted by the latest rendered frame
   /// of an `ActiveModal::Page` (without multiline fields), so Enter follows the
   /// rendered revision and rendered button state just like pointer presses.
   rendered_enter:           Option<(PageActionScope, OnPress)>,
   /// Identity of the modal painted by the latest interactive render frame, so
   /// Escape cannot dismiss an unrendered replacement modal.
   rendered_dismiss:         Option<DismissTarget>,
   /// Page ID whose user dismissal is currently capturing live edits before
   /// committing; concurrent `update()` calls for that page fail so the
   /// dismissal always commits against a consistent revision instead of retrying
   /// out and dropping.
   dismissing_page:          Option<u64>,
   /// Deferred JS callback cleanups that arrived while `dismissing_page` was
   /// capturing edits, drained onto the page worker after `[edits + onClose]`.
   pending_dismiss_cleanups: Vec<PageJob>,
}

impl ModalState {
   const fn empty() -> Self {
      Self {
         active:                   None,
         closing:                  None,
         transition:               None,
         instance_id:              0,
         modal_seq:                0,
         snapshot_epoch:           0,
         page_rev:                 0,
         on_close:                 None,
         rendered_enter:           None,
         rendered_dismiss:         None,
         dismissing_page:          None,
         pending_dismiss_cleanups: Vec::new(),
      }
   }

   const fn active_dismiss_target(&self) -> Option<DismissTarget> {
      match self.active.as_ref() {
         Some(ActiveModal::Page { id, .. }) => Some(DismissTarget::Page(*id)),
         Some(_) => Some(DismissTarget::Modal(self.modal_seq)),
         None => None,
      }
   }

   fn drain_dismiss_cleanups(&mut self) -> Vec<PageJob> {
      std::mem::take(&mut self.pending_dismiss_cleanups)
   }

   fn take_on_close(&mut self, id: u64) -> Option<(CloseDispatch, OnClose)> {
      if self
         .on_close
         .as_ref()
         .is_some_and(|(page, _, _)| *page == id)
      {
         self.on_close.take().map(|(_, dispatch, run)| (dispatch, run))
      } else {
         None
      }
   }

   const fn is_visible(&self) -> bool {
      self.active.is_some() || self.closing.is_some()
   }

   fn sample_current(&self, now: Instant) -> (f32, f32) {
      match self.transition {
         Some(tr) => {
            let (pos, vel, _) = tr.sample(now);
            (pos, vel)
         },
         None if self.active.is_some() => (1.0, 0.0),
         None => (0.0, 0.0),
      }
   }

   fn open(&mut self, modal: ActiveModal, now: Instant) -> Option<u64> {
      let was_inactive = self.active.is_none();
      let displaced = self
         .active
         .as_ref()
         .and_then(modal_page_id)
         .filter(|&prev_id| !modal_has_page_id(&modal, prev_id));
      if let Some((owner, _, _)) = self.on_close.as_ref()
         && !modal_has_page_id(&modal, *owner)
      {
         self.on_close = None;
      }
      self.dismissing_page = None;
      let _ = enqueue_critical_jobs(self.drain_dismiss_cleanups());
      let keep = modal_field_ids(&modal);
      if let Some(prev) = self.closing.take() {
         drop_page_fields_except(&modal_field_ids(&prev), &keep);
      }
      if let Some(prev) = self.active.take() {
         drop_page_fields_except(&modal_field_ids(&prev), &keep);
      }
      if was_inactive {
         if let Some(tr) = self.transition {
            let (pos, vel, _) = tr.sample(now);
            self.transition = Some(Transition::open_from(pos, vel, now));
         } else {
            self.instance_id = self.instance_id.wrapping_add(1).max(1);
            self.transition = Some(Transition::open(now));
         }
      }
      self.modal_seq = self.modal_seq.wrapping_add(1).max(1);
      self.active = Some(modal);
      self.page_rev = self.page_rev.wrapping_add(1);
      self.rendered_enter = None;
      displaced
   }

   fn close(&mut self, now: Instant) -> bool {
      let Some(taken) = self.active.take() else {
         return false;
      };
      self.dismissing_page = None;
      let _ = enqueue_critical_jobs(self.drain_dismiss_cleanups());
      if let Some(restored) = uncover(&taken) {
         let keep = modal_field_ids(&restored);
         drop_page_fields_except(&modal_field_ids(&taken), &keep);
         self.active = Some(restored);
         self.closing = None;
      } else {
         if let Some(prev_closing) = self.closing.take() {
            drop_page_fields(&modal_field_ids(&prev_closing));
         }
         let (pos, vel) = self.sample_current(now);
         self.closing = Some(taken);
         self.transition = Some(Transition::close_from(pos, vel, now));
      }
      self.page_rev = self.page_rev.wrapping_add(1);
      self.rendered_enter = None;
      self.rendered_dismiss = None;
      true
   }

   fn render_frame(&mut self, now: Instant) -> Option<RenderFrame> {
      if self.active.is_some() {
         let dismiss_target = self.active_dismiss_target();
         let (progress, animating) = match self.transition {
            Some(tr) => {
               let (pos, _, settled) = tr.sample(now);
               if settled {
                  self.transition = None;
                  (1.0, false)
               } else {
                  (pos, true)
               }
            },
            None => (1.0, false),
         };
         self.snapshot_epoch = self.snapshot_epoch.wrapping_add(1);
         self.rendered_dismiss = dismiss_target;
         let active = self.active.as_mut()?;
         let page_binding = match active {
            ActiveModal::Page { id, .. } => Some((*id, self.page_rev)),
            _ => None,
         };
         self.rendered_enter = match active {
            ActiveModal::Page { id, spec } if !spec.sections.iter().any(multiline) => {
               spec.sections
                  .iter()
                  .find_map(|section| {
                     match section {
                        ModalSection::Footer(buttons) => {
                           buttons
                              .iter()
                              .find(|button| button.primary && !button.disabled)
                        },
                        _ => None,
                     }
                  })
                  .map(|primary| {
                     (
                        PageActionScope {
                           page:   Some((*id, self.page_rev)),
                           fields: Arc::new(collect_page_fields(spec)),
                        },
                        Arc::clone(&primary.on_press),
                     )
                  })
            },
            _ => None,
         };
         let field_gen = page_fields_gen();
         return Some(RenderFrame {
            snapshot: snapshot_modal(active, true),
            progress,
            animating,
            interactive: true,
            instance_id: self.instance_id,
            snapshot_epoch: self.snapshot_epoch,
            page_binding,
            dismiss_target,
            field_gen,
         });
      }
      self.rendered_enter = None;
      self.rendered_dismiss = None;
      let closing = self.closing.as_mut()?;
      let (progress, settled) = self.transition.map_or((0.0, true), |tr| {
         let (pos, _, settled) = tr.sample(now);
         (pos, settled)
      });
      if settled {
         if let Some(done) = self.closing.take() {
            drop_page_fields(&modal_field_ids(&done));
         }
         self.transition = None;
         return None;
      }
      let field_gen = page_fields_gen();
      Some(RenderFrame {
         snapshot: snapshot_modal(closing, false),
         progress,
         animating: true,
         interactive: false,
         instance_id: self.instance_id,
         snapshot_epoch: self.snapshot_epoch,
         page_binding: None,
         dismiss_target: None,
         field_gen,
      })
   }
}

const fn modal_page_id(modal: &ActiveModal) -> Option<u64> {
   match modal {
      ActiveModal::Page { id, .. }
      | ActiveModal::Choice {
         under: Some((id, _)),
         ..
      }
      | ActiveModal::CodeEditor(CodeEditorModal {
         under: Some((id, _)),
         ..
      })
      | ActiveModal::InstallUrl(InstallUrlModal {
         under: Some((id, _)),
         ..
      }) => Some(*id),
      _ => None,
   }
}

const fn modal_has_page_id(modal: &ActiveModal, target: u64) -> bool {
   matches!(modal_page_id(modal), Some(id) if id == target)
}

fn snapshot_modal(modal: &mut ActiveModal, take_init: bool) -> Snapshot {
   match modal {
      ActiveModal::Page { spec, .. } => Snapshot::Page(spec.clone()),
      ActiveModal::Choice { spec, .. } => Snapshot::Choice(spec.clone()),
      ActiveModal::CodeEditor(ed) => {
         Snapshot::CodeEditor(CodeEditorModal {
            plugin:       ed.plugin.clone(),
            pending_init: if take_init {
               ed.pending_init.take()
            } else {
               None
            },
            status:       ed.status.clone(),
            excerpt:      ed.excerpt.clone(),
            preview:      ed.preview.clone(),
            under:        None,
         })
      },
      ActiveModal::InstallUrl(inst) => {
         Snapshot::InstallUrl(InstallUrlModal {
            target:       inst.target.clone(),
            pending_init: if take_init {
               inst.pending_init.take()
            } else {
               None
            },
            status:       inst.status.clone(),
            under:        None,
         })
      },
   }
}

static MODAL_OPEN: AtomicBool = AtomicBool::new(false);
static NEXT_PAGE_ID: AtomicU64 = AtomicU64::new(1);
static ACTIVE_MODAL: LazyLock<Mutex<ModalState>> = LazyLock::new(|| Mutex::new(ModalState::empty()));

struct ActiveGuard(MutexGuard<'static, ModalState>);

impl Deref for ActiveGuard {
   type Target = ModalState;

   fn deref(&self) -> &Self::Target {
      &self.0
   }
}

impl DerefMut for ActiveGuard {
   fn deref_mut(&mut self) -> &mut Self::Target {
      &mut self.0
   }
}

impl Drop for ActiveGuard {
   /// `MODAL_OPEN` changes only under this lock, so a close racing an open
   /// cannot leave a held or closing modal undrawn.
   fn drop(&mut self) {
      MODAL_OPEN.store(self.0.is_visible(), Ordering::Release);
   }
}

fn active_modal() -> ActiveGuard {
   ActiveGuard(ACTIVE_MODAL.lock().unwrap_or_else(PoisonError::into_inner))
}

/// Has GPUI render the view rendering now again next frame, as its own
/// animations do, and returns whether it asked. Does nothing where
/// `animation_frame` was not located.
///
/// # Safety
///
/// Called on the UI thread inside a render, with that render's live `window`
/// and `app`.
pub unsafe fn request_animation_frame(window: *mut c_void, app: *mut c_void) -> bool {
   if let Some(&anim_frame) = ANIMATION_FRAME.get()
      && !window.is_null()
      && !app.is_null()
   {
      // SAFETY: forwarded from the caller.
      unsafe { anim_frame(window, app) };
      return true;
   }
   false
}

fn schedule_next_frame(window: *mut c_void, app: *mut c_void) {
   // SAFETY: called on the GPUI main thread with live `window` and `app`.
   let requested = unsafe { request_animation_frame(window, app) };
   if requested || PUMP_RUNNING.swap(true, Ordering::AcqRel) {
      return;
   }
   if let Err(err) = std::thread::Builder::new()
      .name("sunbird-anim-pump".to_owned())
      .spawn(|| {
         loop {
            std::thread::sleep(FALLBACK_TICK);
            let keep_going = active_modal().transition.is_some() || has_page_work_backlog();
            force_redraw();
            if keep_going {
               continue;
            }
            PUMP_RUNNING.store(false, Ordering::Release);
            // Re-check after clearing the flag so a transition or deferred job
            // queued in between is not left without a scheduled frame.
            if !(active_modal().transition.is_some() || has_page_work_backlog())
               || PUMP_RUNNING.swap(true, Ordering::AcqRel)
            {
               break;
            }
         }
      })
   {
      PUMP_RUNNING.store(false, Ordering::Release);
      log::warn!("desktop modal: animation pump: {err}");
   }
}

fn wrap_scale_fade(
   child: RawAnyElement,
   progress: f32,
   instance_id: u64,
) -> Result<RawAnyElement, RawAnyElement> {
   let Some(sf) = SCALE_FADE.get() else {
      return Err(child);
   };
   let at = &sf.layout;
   let mut raw = RawScaleFade::zeroed();
   raw.put(at.child, child);
   raw.put(at.opacity_range, [0.0f32, 1.0f32]);
   raw.put(at.label_none, 0xFFu8);
   raw.put(at.element_id + at.element_id_tag_off, at.element_id_tag);
   raw.put(at.element_id + at.element_id_key, instance_id);
   raw.put(
      at.element_id + at.element_id_str,
      SharedString::from_static("sunbird-modal-scale"),
   );
   raw.put(at.progress, progress);
   raw.put(at.scale_from, MODAL_SCALE_FROM);
   raw.put(at.origin, 0u32);
   raw.put(at.fade, 1u8);
   if let Some(size_full) = at.size_full {
      raw.put(size_full, 1u8);
   }
   // SAFETY: `into_any`, `caller_loc`, and every field offset in `at` were
   // decoded from Discord's binary and bounds-checked against `SCALE_FADE_CAP`.
   let out = unsafe {
      let mut out = MaybeUninit::<RawAnyElement>::uninit();
      (sf.into_any)(out.as_mut_ptr(), &raw mut raw, sf.caller_loc);
      out.assume_init()
   };
   Ok(out)
}

/// Main-thread-owned GPUI `Entity<FieldState>` handles, lazily created on first
/// render when `window` and `app` are live.
struct FieldEntities {
   url:    Option<RawEntity>,
   code:   Option<RawEntity>,
   search: Option<RawEntity>,
}

impl FieldEntities {
   const fn slot(&mut self, which: FieldSlot) -> &mut Option<RawEntity> {
      match which {
         FieldSlot::Url => &mut self.url,
         FieldSlot::Code => &mut self.code,
         FieldSlot::Search => &mut self.search,
      }
   }
}

static FIELD_ENTITIES: LazyLock<Mutex<FieldEntities>> = LazyLock::new(|| {
   Mutex::new(FieldEntities {
      url:    None,
      code:   None,
      search: None,
   })
});

/// Whether a page field waits to be filled on its next frame.
enum PendingRefill {
   None,
   /// Fill from the rendering section's `initial` (new entity or legacy
   /// `refill_page_fields`).
   FromSpec,
   /// Fill with the exact `initial` value from an accepted replacement spec so
   /// an older in-flight render snapshot cannot apply its stale `initial`.
   Value(String),
   /// Carry a live draft across a `single` <-> `multiline` entity rebuild
   /// without updating `seen`, so any unreported user edit still fires
   /// `onChange` once while an unchanged draft stays silent.
   CarryDraft(String),
}

/// A page's text box, with the text last seen in it, and whether it waits to
/// be filled from its section's `initial`.
struct PageFieldState {
   entity:        RawEntity,
   /// Whether `entity` was constructed with `cx_new_multiline` (`TextArea`)
   /// rather than `cx_new_single` (`TextInput`).
   multiline:     bool,
   seen:          String,
   refill:        PendingRefill,
   /// The value last set programmatically, kept until the field displays it so
   /// the first read can tell the write from a user edit.
   written:       Option<String>,
   /// A live user draft carried across a `single` <-> `multiline` rebuild
   /// (`CarryDraft`), kept until the new entity displays it so pre-action and
   /// pre-dismissal flushes still deliver an unreported user edit without
   /// treating programmatic refills as edits.
   carried_draft: Option<String>,
   /// Last placeholder written into `Placeholders::Field` slots on `entity`.
   placeholder:   String,
}

/// Entry in [`PAGE_FIELDS`]: either a refill queued before the field's first
/// render created its entity, or the live entity state.
enum FieldEntry {
   PendingRefill(String),
   Live(PageFieldState),
}

/// Page field state, generation counter, and recycled native handles.
///
/// The host `Entity<FieldState>::drop` path is not located; recycling retired
/// handles by `multiline` mode (the same strategy [`FIELD_ENTITIES`] uses) keeps
/// the number of live native field entities bounded by the peak simultaneous
/// fields shown rather than growing across modal opens and updates.
#[derive(Default)]
struct PageFields {
   entries:        HashMap<String, FieldEntry>,
   /// Incremented whenever fields are retired so an in-flight render frame
   /// cannot recreate an entry removed by a concurrent update or close.
   generation:     u64,
   retired_single: Vec<RawEntity>,
   retired_multi:  Vec<RawEntity>,
}

impl PageFields {
   fn retire(&mut self, entity: RawEntity, multiline: bool) {
      if multiline {
         self.retired_multi.push(entity);
      } else {
         self.retired_single.push(entity);
      }
   }

   fn pop_retired(&mut self, multiline: bool) -> Option<RawEntity> {
      if multiline {
         self.retired_multi.pop()
      } else {
         self.retired_single.pop()
      }
   }

   fn drop_ids(&mut self, ids: &[String]) {
      if ids.is_empty() {
         return;
      }
      self.generation = self.generation.wrapping_add(1);
      for id in ids {
         if let Some(FieldEntry::Live(field)) = self.entries.remove(id) {
            self.retire(field.entity, field.multiline);
         }
      }
   }
}

/// Page text boxes by section id, kept while their page stays open.
static PAGE_FIELDS: LazyLock<Mutex<PageFields>> =
   LazyLock::new(|| Mutex::new(PageFields::default()));

fn page_fields_gen() -> u64 {
   PAGE_FIELDS
      .lock()
      .unwrap_or_else(PoisonError::into_inner)
      .generation
}

/// Whether JS page callbacks from superseded frames are waiting for the next
/// painted frame + page-worker drain before pruning.
static HAS_SUPERSEDED_CALLBACKS: AtomicBool = AtomicBool::new(false);

/// Whether a post-frame prune job is already queued or running on the page
/// worker so subsequent interactive frames do not pile up redundant barriers.
static SUPERSEDED_PRUNE_QUEUED: AtomicBool = AtomicBool::new(false);

/// Current modal render snapshot epoch, used to defer pruning of callbacks
/// rendered on the previous frame until a newer frame has painted and drained.
pub fn snapshot_epoch() -> u64 {
   active_modal().snapshot_epoch
}

/// Marks whether superseded JS page callbacks need post-frame pruning.
pub fn set_has_superseded_callbacks(pending: bool) {
   HAS_SUPERSEDED_CALLBACKS.store(pending, Ordering::SeqCst);
}

/// Schedules JS callback cleanup for `modal_id` on the single page worker so
/// every edit, button press, toggle, or user dismissal already accepted for
/// that modal drains before its callbacks are removed.
pub fn defer_page_cleanup(modal_id: u64, job: impl FnOnce() + Send + 'static) {
   let mut guard = active_modal();
   let deferred = if guard.dismissing_page == Some(modal_id) {
      guard.pending_dismiss_cleanups.push(Box::new(job));
      false
   } else {
      page_work_enqueue(job, true).1
   };
   drop(guard);
   if deferred {
      refresh_overlays();
   }
}

type PageJob = Box<dyn FnOnce() + Send>;

struct PageWorkerState {
   tx:      Option<mpsc::Sender<PageJob>>,
   backlog: VecDeque<PageJob>,
}

static PAGE_WORKER: LazyLock<Mutex<PageWorkerState>> = LazyLock::new(|| {
   Mutex::new(PageWorkerState {
      tx:      None,
      backlog: VecDeque::new(),
   })
});

fn spawn_page_worker() -> std::io::Result<mpsc::Sender<PageJob>> {
   let (tx, rx) = mpsc::channel::<PageJob>();
   std::thread::Builder::new()
      .name("sunbird-page-work".to_owned())
      .spawn(move || {
         while let Ok(job) = rx.recv() {
            if std::panic::catch_unwind(std::panic::AssertUnwindSafe(job)).is_err() {
               log::error!("desktop modal: a page job panicked");
            }
         }
      })?;
   Ok(tx)
}

fn has_page_work_backlog() -> bool {
   !PAGE_WORKER
      .lock()
      .unwrap_or_else(PoisonError::into_inner)
      .backlog
      .is_empty()
}

/// Retries draining any backlog retained after a transient worker-spawn error.
/// Returns `true` while jobs still remain queued so callers keep scheduling
/// retry frames until the backlog drains.
fn flush_page_work_backlog() -> bool {
   let mut state = PAGE_WORKER.lock().unwrap_or_else(PoisonError::into_inner);
   if state.backlog.is_empty() {
      return false;
   }
   let tx = if let Some(tx) = state.tx.take() {
      tx
   } else {
      match spawn_page_worker() {
         Ok(tx) => tx,
         Err(_) => return true,
      }
   };
   while let Some(queued) = state.backlog.pop_front() {
      if let Err(mpsc::SendError(unsent)) = tx.send(queued) {
         state.backlog.push_front(unsent);
         return true;
      }
   }
   state.tx = Some(tx);
   false
}

/// Runs page text box edits and presses on one thread in the order the frames
/// saw them, so a page never rebuilds from two threads at once. When thread
/// creation fails temporarily, up to `MAX_BACKLOG` non-critical jobs are
/// retained in FIFO order and replayed on the next render frame or worker
/// submission.
fn page_work(job: impl FnOnce() + Send + 'static) -> bool {
   page_work_inner(job, false)
}

/// Runs a lifecycle-critical job (such as a user-initiated modal dismissal's
/// `onClose`) on the single page worker in strict FIFO order after previously
/// accepted jobs, retaining it in the backlog even if non-critical edits filled
/// the normal cap so dismissals are never dropped.
fn page_work_critical(job: impl FnOnce() + Send + 'static) {
   let _ = page_work_inner(job, true);
}

fn page_work_inner(job: impl FnOnce() + Send + 'static, critical: bool) -> bool {
   let (accepted, deferred) = page_work_enqueue(job, critical);
   if deferred {
      refresh_overlays();
   }
   accepted
}

fn enqueue_critical_jobs(jobs: Vec<PageJob>) -> bool {
   let mut any_deferred = false;
   for job in jobs {
      if page_work_enqueue(job, true).1 {
         any_deferred = true;
      }
   }
   any_deferred
}

/// Enqueues `job` onto the single page worker without calling `refresh_overlays`
/// while caller locks are held, returning `(accepted, needs_refresh)`.
fn page_work_enqueue(job: impl FnOnce() + Send + 'static, critical: bool) -> (bool, bool) {
   const MAX_BACKLOG: usize = 64;
   let mut state = PAGE_WORKER.lock().unwrap_or_else(PoisonError::into_inner);
   let mut boxed: PageJob = Box::new(job);
   if let Some(tx) = state.tx.as_ref() {
      match tx.send(boxed) {
         Ok(()) => return (true, false),
         Err(mpsc::SendError(unsent)) => {
            boxed = unsent;
            state.tx = None;
         },
      }
   }
   match spawn_page_worker() {
      Ok(tx) => {
         let mut drained = true;
         while let Some(queued) = state.backlog.pop_front() {
            if let Err(mpsc::SendError(unsent)) = tx.send(queued) {
               state.backlog.push_front(unsent);
               drained = false;
               break;
            }
         }
         if drained {
            match tx.send(boxed) {
               Ok(()) => {
                  state.tx = Some(tx);
                  (true, false)
               },
               Err(mpsc::SendError(unsent)) => {
                  if critical || state.backlog.len() < MAX_BACKLOG {
                     state.backlog.push_back(unsent);
                     (true, true)
                  } else {
                     (false, !state.backlog.is_empty())
                  }
               },
            }
         } else if critical || state.backlog.len() < MAX_BACKLOG {
            state.backlog.push_back(boxed);
            (true, true)
         } else {
            (false, !state.backlog.is_empty())
         }
      },
      Err(err) => {
         log::warn!("desktop modal: page worker: {err}");
         if critical || state.backlog.len() < MAX_BACKLOG {
            state.backlog.push_back(boxed);
            (true, true)
         } else {
            (false, !state.backlog.is_empty())
         }
      },
   }
}

/// Fills every page text box from its section's value again on its next
/// frame, for a page that opens fresh.
pub fn refill_page_fields() {
   for entry in PAGE_FIELDS
      .lock()
      .unwrap_or_else(PoisonError::into_inner)
      .entries
      .values_mut()
   {
      if let FieldEntry::Live(field) = entry {
         field.refill = PendingRefill::FromSpec;
         field.carried_draft = None;
      }
   }
}

/// Which text fields a [`replace_page_refilling`] call refills from `initial`.
#[derive(Clone, Debug, Default)]
pub enum PageRefill {
   #[default]
   None,
   /// Every `ModalSection::Field` present in the replacement spec.
   All,
   /// Only the listed field IDs that are also present in the replacement spec.
   Fields(Vec<String>),
}

fn collect_tree_field_ids(page: u64, node: &PageNode, out: &mut Vec<String>) {
   if matches!(node.kind, PageKind::Input { .. }) {
      out.push(format!("sunbird-tree-{page}-{}", node.key));
   }
   for child in &node.children {
      collect_tree_field_ids(page, child, out);
   }
}

fn spec_field_ids(spec: &PageModalSpec) -> Vec<String> {
   let mut ids = Vec::new();
   for sec in &spec.sections {
      match sec {
         ModalSection::Field { id, .. } => ids.push(id.clone()),
         ModalSection::Tree { page, root, .. } => collect_tree_field_ids(*page, root, &mut ids),
         _ => {},
      }
   }
   ids
}

fn modal_field_ids(modal: &ActiveModal) -> Vec<String> {
   match modal {
      ActiveModal::Choice { spec, under, .. } => {
         let mut ids = spec_field_ids(spec);
         if let Some((_, under_spec)) = under {
            ids.extend(spec_field_ids(under_spec));
         }
         ids
      },
      ActiveModal::Page { spec, .. }
      | ActiveModal::InstallUrl(InstallUrlModal {
         under: Some((_, spec)),
         ..
      })
      | ActiveModal::CodeEditor(CodeEditorModal {
         under: Some((_, spec)),
         ..
      }) => spec_field_ids(spec),
      ActiveModal::InstallUrl(_) | ActiveModal::CodeEditor(_) => Vec::new(),
   }
}

/// Retires cached page field state for `ids`, recycling their native entities
/// into the mode-matched pool and bumping the field generation.
fn drop_page_fields(ids: &[String]) {
   if ids.is_empty() {
      return;
   }
   PAGE_FIELDS
      .lock()
      .unwrap_or_else(PoisonError::into_inner)
      .drop_ids(ids);
}

fn drop_page_fields_except(old: &[String], keep: &[String]) {
   let keep: HashSet<&str> = keep.iter().map(String::as_str).collect();
   let removed: Vec<String> = old
      .iter()
      .filter(|id| !keep.contains(id.as_str()))
      .cloned()
      .collect();
   drop_page_fields(&removed);
}

fn refill_matching(spec: &PageModalSpec, refill: &PageRefill) {
   if matches!(refill, PageRefill::None) {
      return;
   }
   let mut pf = PAGE_FIELDS.lock().unwrap_or_else(PoisonError::into_inner);
   for section in &spec.sections {
      let ModalSection::Field { id, initial, .. } = section else {
         continue;
      };
      let wanted = match refill {
         PageRefill::None => false,
         PageRefill::All => true,
         PageRefill::Fields(ids) => ids.iter().any(|target| target == id),
      };
      if wanted {
         match pf.entries.get_mut(id) {
            Some(FieldEntry::Live(field)) => {
               field.refill = PendingRefill::Value(initial.clone());
               field.carried_draft = None;
            },
            Some(FieldEntry::PendingRefill(val)) => {
               val.clone_from(initial);
            },
            None => {
               pf.entries
                  .insert(id.clone(), FieldEntry::PendingRefill(initial.clone()));
            },
         }
      }
   }
}

/// Acquires a recycled or freshly allocated `Entity<FieldState>` matching
/// `multiline`, configured with `placeholder`.
unsafe fn acquire_field_entity(
   app: *mut c_void,
   window: *mut c_void,
   multiline: bool,
   placeholder: &str,
) -> Option<RawEntity> {
   let tf = FIELD_SYM.get()?;
   if app.is_null() || window.is_null() {
      return None;
   }
   loop {
      let reused = PAGE_FIELDS
         .lock()
         .unwrap_or_else(PoisonError::into_inner)
         .pop_retired(multiline);
      let Some(ent) = reused else {
         break;
      };
      // SAFETY: called on the GPUI main thread with live `app`; validate that
      // the recycled handle still points to a live `FieldState` before reuse.
      let ptr = unsafe { field_ptr(app, &ent) };
      if !ptr.is_null() && ptr as usize != 1 {
         // SAFETY: `ptr` is a live `FieldState` behind `ent`.
         unsafe { write_field_placeholders(tf, app, &ent, placeholder) };
         return Some(ent);
      }
   }
   // SAFETY: caller guarantees GPUI main thread with live `app` and `window`.
   unsafe { new_field_entity(app, window, multiline, placeholder) }
}

/// Ensures page field `id` has an entity matching `multiline`, returning it.
/// When `expected_gen` is `Some`, refuses to create or replace an entry if a
/// concurrent update or close advanced `PAGE_FIELDS.gen` after this frame's
/// snapshot was taken.
#[expect(
   clippy::too_many_lines,
   reason = "handles same-mode reuse, multiline rebuild with draft carry-over, and fresh creation"
)]
fn ensure_page_field(
   app: *mut c_void,
   window: *mut c_void,
   id: &str,
   multiline: bool,
   placeholder: &str,
   expected_gen: Option<u64>,
) -> Option<RawEntity> {
   enum Action {
      Keep(RawEntity, bool),
      Rebuild {
         old_entity:  RawEntity,
         old_seen:    String,
         old_written: Option<String>,
         old_carried: Option<String>,
         has_refill:  bool,
      },
      Create,
   }
   let action = {
      let mut pf = PAGE_FIELDS.lock().unwrap_or_else(PoisonError::into_inner);
      let current_gen = pf.generation;
      match pf.entries.get_mut(id) {
         Some(FieldEntry::Live(field)) if field.multiline == multiline => {
            let needs_placeholder = field.placeholder != placeholder;
            if needs_placeholder {
               placeholder.clone_into(&mut field.placeholder);
            }
            Action::Keep(field.entity, needs_placeholder)
         },
         Some(FieldEntry::Live(field)) => {
            if expected_gen.is_some_and(|generation| current_gen != generation) {
               return None;
            }
            Action::Rebuild {
               old_entity:  field.entity,
               old_seen:    field.seen.clone(),
               old_written: field.written.clone(),
               old_carried: field.carried_draft.clone(),
               has_refill:  !matches!(field.refill, PendingRefill::None),
            }
         },
         Some(FieldEntry::PendingRefill(_)) | None => {
            if expected_gen.is_some_and(|generation| current_gen != generation) {
               return None;
            }
            Action::Create
         },
      }
   };
   match action {
      Action::Keep(entity, needs_placeholder) => {
         if needs_placeholder && let Some(tf) = FIELD_SYM.get() {
            // SAFETY: called on the GPUI main thread with live `app` and `entity`.
            unsafe { write_field_placeholders(tf, app, &entity, placeholder) };
         }
         Some(entity)
      },
      Action::Rebuild {
         old_entity,
         old_seen,
         old_written,
         old_carried,
         has_refill,
      } => {
         let (carried, baseline_seen) = if has_refill {
            (None, None)
         } else if let Some(tf) = FIELD_SYM.get()
            // SAFETY: called on the GPUI main thread with live `app` and `old_entity`.
            && unsafe { field_has_pending(tf, field_ptr(app, &old_entity)) }
         {
            old_written.map_or_else(
               || {
                  (
                     Some(PendingRefill::CarryDraft(old_carried.unwrap_or(old_seen))),
                     None,
                  )
               },
               |written| (Some(PendingRefill::Value(written)), None),
            )
         } else {
            // SAFETY: called on the GPUI main thread with live `app` and `old_entity`.
            if let Some(text) = unsafe { read_field_text(app, &old_entity) } {
               (Some(PendingRefill::CarryDraft(text)), old_written)
            } else {
               let fallback = old_written.map_or_else(
                  || PendingRefill::CarryDraft(old_carried.unwrap_or(old_seen)),
                  PendingRefill::Value,
               );
               (Some(fallback), None)
            }
         };
         // SAFETY: called on the GPUI main thread with live `app` and `window`.
         let new_entity =
            unsafe { acquire_field_entity(app, window, multiline, placeholder) }?;
         let mut pf = PAGE_FIELDS.lock().unwrap_or_else(PoisonError::into_inner);
         if expected_gen.is_some_and(|generation| pf.generation != generation) {
            pf.retire(new_entity, multiline);
            return None;
         }
         if let Some(FieldEntry::Live(field)) = pf.entries.get_mut(id) {
            if field.multiline == multiline {
               let keep = field.entity;
               pf.retire(new_entity, multiline);
               return Some(keep);
            }
            let prev_entity = std::mem::replace(&mut field.entity, new_entity);
            let prev_multiline = std::mem::replace(&mut field.multiline, multiline);
            placeholder.clone_into(&mut field.placeholder);
            field.written = None;
            field.carried_draft = None;
            if let Some(baseline) = baseline_seen {
               field.seen = baseline;
            }
            if matches!(field.refill, PendingRefill::None)
               && let Some(next_refill) = carried
            {
               field.refill = next_refill;
            }
            pf.retire(prev_entity, prev_multiline);
            return Some(new_entity);
         }
         pf.retire(new_entity, multiline);
         None
      },
      Action::Create => {
         // SAFETY: called from a GPUI callback with live `app` and `window`.
         let entity = unsafe { acquire_field_entity(app, window, multiline, placeholder) }?;
         let mut pf = PAGE_FIELDS.lock().unwrap_or_else(PoisonError::into_inner);
         if expected_gen.is_some_and(|generation| pf.generation != generation) {
            pf.retire(entity, multiline);
            return None;
         }
         let actual = match pf.entries.remove(id) {
            Some(FieldEntry::Live(field)) => {
               let ent = field.entity;
               pf.entries.insert(id.to_owned(), FieldEntry::Live(field));
               pf.retire(entity, multiline);
               ent
            },
            Some(FieldEntry::PendingRefill(val)) => {
               pf.entries.insert(
                  id.to_owned(),
                  FieldEntry::Live(PageFieldState {
                     entity,
                     multiline,
                     seen: String::new(),
                     refill: PendingRefill::Value(val),
                     written: None,
                     carried_draft: None,
                     placeholder: placeholder.to_owned(),
                  }),
               );
               entity
            },
            None => {
               pf.entries.insert(
                  id.to_owned(),
                  FieldEntry::Live(PageFieldState {
                     entity,
                     multiline,
                     seen: String::new(),
                     refill: PendingRefill::FromSpec,
                     written: None,
                     carried_draft: None,
                     placeholder: placeholder.to_owned(),
                  }),
               );
               entity
            },
         };
         drop(pf);
         Some(actual)
      },
   }
}

/// Writes every page field's `initial` value before the page opens.
pub fn prime_page(spec: &PageModalSpec, app: *mut c_void, window: *mut c_void) {
   if app.is_null() || window.is_null() {
      return;
   }
   if FIELD_SYM.get().is_none() {
      log::warn!("desktop modal: field symbols unavailable; plugin page fields stay empty");
      return;
   }
   for section in &spec.sections {
      let ModalSection::Field {
         id,
         initial,
         placeholder,
         multiline,
         ..
      } = section
      else {
         continue;
      };
      let Some(entity) = ensure_page_field(
         app,
         window,
         id,
         *multiline,
         placeholder.as_deref().unwrap_or(""),
         None,
      ) else {
         continue;
      };
      // SAFETY: a GPUI callback on the main thread, outside any render and
      // our locks, with live `app` and `window`.
      unsafe { set_field_text(app, window, &entity, initial) };
      let mut pf = PAGE_FIELDS.lock().unwrap_or_else(PoisonError::into_inner);
      if let Some(FieldEntry::Live(field)) = pf.entries.get_mut(id) {
         field.refill = PendingRefill::None;
         field.written = Some(initial.to_owned());
         field.carried_draft = None;
      }
   }
}

/// Which kept field entity a field draws: the modals' one-line and multiline
/// fields, or the Sunbird page's search box.
#[derive(Clone, Copy, PartialEq, Eq)]
enum FieldSlot {
   Url,
   Code,
   Search,
}

/// A text box drawn on a page, and what it holds.
pub struct PageField {
   pub element: RawAnyElement,
   pub text:    String,
}

/// The Sunbird page's search box, which keeps its text while the page is
/// closed.
pub fn search_field(app: *mut c_void, window: *mut c_void) -> Option<PageField> {
   const PLACEHOLDER: &str = "Search for a plugin...";
   let tf = FIELD_SYM.get()?;
   // SAFETY: called from the settings section's render on the GPUI main
   // thread, with its live `app` and `window`.
   let ent = unsafe { ensure_field_entity(app, window, FieldSlot::Search, PLACEHOLDER) }?;
   // SAFETY: as above, and the field's entity is not leased while the section
   // renders.
   let text = unsafe { read_field_text(app, &ent) }.unwrap_or_default();
   // SAFETY: `ent` is the live search field's entity.
   let element = unsafe { field_element(tf, ent, None, PLACEHOLDER) };
   Some(PageField { element, text })
}

/// Rendered page revision and field bindings attached to a control action so
/// superseded clicks are rejected before flushing and edits always flush against
/// the same rendered spec as the action.
#[derive(Clone)]
struct PageActionScope {
   /// `(modal_id, page_rev)` for a rendered `ActiveModal::Page`, or `None` for
   /// `Choice` dialogs.
   page:   Option<(u64, u64)>,
   fields: Arc<Vec<(String, OnTextChange)>>,
}

impl PageActionScope {
   fn empty(page: Option<(u64, u64)>) -> Self {
      Self {
         page,
         fields: Arc::new(Vec::new()),
      }
   }
}

#[derive(Clone)]
enum ModalAction {
   /// Closes the active modal, scoped to the rendered modal identity so a
   /// superseded frame's Close button, header X, or scrim cannot dismiss a
   /// replacement modal before it renders.
   Close(Option<DismissTarget>),
   PageButton(PageActionScope, Arc<dyn Fn() + Send + Sync>),
   Switch(PageActionScope, Arc<dyn Fn(bool) + Send + Sync>),
   /// A native `Select`'s options, picked by index.
   Select(PageActionScope, Vec<OnPress>),
   SaveCode(String),
   CopyCode,
   TogglePreview,
   SubmitInstallUrl,
}

static MODAL_ACTIONS: LazyLock<Mutex<Vec<ModalAction>>> = LazyLock::new(|| Mutex::new(Vec::new()));

fn register_modal_action(action: ModalAction) -> u64 {
   let mut list = MODAL_ACTIONS.lock().unwrap_or_else(PoisonError::into_inner);
   let id = list.len() as u64;
   list.push(action);
   id
}

fn lookup_modal_action(id: u64) -> Option<ModalAction> {
   let list = MODAL_ACTIONS.lock().unwrap_or_else(PoisonError::into_inner);
   usize::try_from(id)
      .ok()
      .and_then(|idx| list.get(idx).cloned())
}

// ---------------------------------------------------------------------------
// Vtables for Modal on_close (3 args), Modal Buttons (4 args), & update_entity
// ---------------------------------------------------------------------------

static MODAL_CLOSE_VTBL: RcFnVtbl = RcFnVtbl::for_u64(modal_close_callback as *const c_void);
static MODAL_SWITCH_VTBL: RcFnVtbl = RcFnVtbl::for_u64(modal_switch_callback as *const c_void);
static MODAL_SELECT_VTBL: RcFnVtbl = RcFnVtbl::for_u64(modal_select_callback as *const c_void);
static MODAL_BTN_VTBL: RcFnVtbl = RcFnVtbl::for_u64(modal_button_callback as *const c_void);

// `Box<dyn Fn(&MouseDownEvent, DispatchPhase, &Hitbox, &mut Window, &mut App)>`
// vtables for zero-sized listeners, so the box holds no allocation.
static SCRIM_PRESS_VTBL: RcFnVtbl = RcFnVtbl::zst(scrim_press as *const c_void);
static CARD_PRESS_VTBL: RcFnVtbl = RcFnVtbl::zst(card_press as *const c_void);
static SWALLOW_PRESS_VTBL: RcFnVtbl = RcFnVtbl::zst(swallow_press as *const c_void);

/// A press on a plain element on a page, like a dropdown's picker. It is
/// zero-sized, so the [`ModalAction`]'s id plus one rides in its data pointer.
static MODAL_PRESS_VTBL: RcFnVtbl = RcFnVtbl::zst(modal_press as *const c_void);

pub const PHASE_BUBBLE: u8 = 0;
pub const PHASE_CAPTURE: u8 = 1;

/// Closes the open modal when mana's dismiss stack picks it, on Escape.
///
/// Rust ABI like [`scrim_press`]: `call(self, window, cx)`.
unsafe fn dismiss_modal(_data: *const u8, _window: *mut c_void, app: *mut c_void) {
   // A stale entry lives until the next frame, so this may find none open or a
   // replacement modal that has not rendered yet.
   let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
      close_active_with_app_target(app, DismissScope::Rendered);
   }));
}

/// Registers the open modal in mana's dismiss stack for this frame, under
/// `name`, so Escape closes it before what it is drawn over.
///
/// Runs only from a view's render, where `register` finds the view.
fn register_dismiss(name: &'static str, window: *mut c_void, app: *mut c_void) {
   let Some(stack) = DISMISS_STACK.get() else {
      return;
   };
   // The entry's config, 0x88 bytes on 2026-11 builds, which `build` fills and
   // `register` takes.
   let mut config = Scratch::<0x100>::zeroed();
   // The closure `build` moves into the entry, never read: `stack.ours`
   // ignores it and drops nothing.
   let closure = Scratch::<0x400>::zeroed();
   // SAFETY: Discord's builder fills `config`, which is larger than its config,
   // and copies `closure`, larger than the closure it takes, into an `Rc`.
   unsafe {
      (stack.build)(
         config.as_mut_ptr(),
         name.as_ptr(),
         name.len(),
         stack.kind,
         closure.as_ptr(),
      );
   }
   let (words, _) = config.bytes().as_chunks::<{ size_of::<usize>() }>();
   let slot = words.iter().position(|word| *word == stack.theirs.to_ne_bytes());
   let Some(slot) = slot else {
      // ponytail: leaks the entry's `Rc`, on a build `sigs` matched but whose
      // config moved the vtable out of reach; nothing registers then.
      return;
   };
   config.put(slot * size_of::<usize>(), ptr::from_ref(stack.ours));
   // SAFETY: from a view's render, with the live window and `&mut App`;
   // `register` moves the config in.
   unsafe { (stack.register)(config.as_mut_ptr(), window, app) };
}

/// Locates mana's dismiss stack registration for [`register_dismiss`].
pub fn install_dismiss(ix: &crate::located::LazyIndex<'_>) {
   let found = crate::located::DISMISS_STACK.get(ix);
   let found = match found {
      Ok(found) => found,
      Err(err) => {
         log::warn!("desktop modal: {err}, Escape closes what modals are drawn over");
         return;
      },
   };
   let read = |offset: usize| {
      // SAFETY: `sigs` checked the vtable's size and align words are mapped.
      unsafe { ptr::with_exposed_provenance::<usize>(found.on_dismiss + offset).read_unaligned() }
   };
   let ours: &'static RcFnVtbl = Box::leak(Box::new(RcFnVtbl {
      drop_in_place: gpui::noop_drop as *const c_void,
      ..RcFnVtbl::sized(dismiss_modal as *const c_void, read(8), read(16))
   }));
   let Ok(build) = sret_wrap(found.build) else {
      log::warn!(
         "desktop modal: no memory for a dismiss stack thunk, Escape closes what modals are drawn \
          over"
      );
      return;
   };
   // SAFETY: the builder and registrar `sigs` found at User Settings' own
   // modal, with the signatures it calls them with.
   let stack = unsafe {
      DismissStack {
         build: std::mem::transmute::<usize, DismissBuildFn>(build),
         register: std::mem::transmute::<usize, DismissRegisterFn>(found.register),
         kind: found.kind,
         theirs: found.on_dismiss,
         ours,
      }
   };
   let _ = DISMISS_STACK.set(stack);
   log::info!("desktop modal: modals join mana's dismiss stack (kind {:#x})", found.kind);
}

/// GPUI dispatches a press front to back in the capture phase, then back to
/// front in the bubble phase, so the card (painted over the scrim) bubbles
/// first. A press the card saw is kept; any other press on the scrim closes.
///
/// Both press handlers are Rust ABI like the `Fn::call` slot they fill: on
/// Linux `extern "C"` would assume the caller widened `phase`, which Rust
/// callers do not.
unsafe fn scrim_press(
   data: *const u8,
   _event: *const c_void,
   phase: u8,
   hitbox: *const c_void,
   window: *const c_void,
   app: *mut u8,
) {
   let _ = std::panic::catch_unwind(|| {
      if phase == PHASE_CAPTURE {
         PRESS_IN_CARD.store(false, Ordering::Relaxed);
         return;
      }
      let Some(sym) = DISMISS_SYM.get() else {
         return;
      };
      // SAFETY: GPUI passes the live `&Hitbox`, `&Window` and `&mut App`.
      if phase != PHASE_BUBBLE || app.is_null() || !unsafe { (sym.is_hovered)(hitbox, window) } {
         return;
      }
      // Like Discord's backdrop, swallow the press so the chat underneath never
      // sees it (`cx.stop_propagation()`).
      // SAFETY: `propagate_event` is a `bool` in `App`, located by `sigs`.
      unsafe { app.add(sym.propagate_event).write(0) };
      if !PRESS_IN_CARD.swap(false, Ordering::Relaxed)
         && let Some(ModalAction::Close(Some(target))) =
            lookup_modal_action((data as u64).wrapping_sub(1))
      {
         close_active_with_app_target(app.cast(), DismissScope::Target(target));
      }
   });
}

unsafe fn card_press(
   _data: *const u8,
   _event: *const c_void,
   phase: u8,
   hitbox: *const c_void,
   window: *const c_void,
   _app: *mut u8,
) {
   let _ = std::panic::catch_unwind(|| {
      if phase == PHASE_BUBBLE
         && let Some(sym) = DISMISS_SYM.get()
         // SAFETY: GPUI passes the live `&Hitbox` and `&Window`.
         && unsafe { (sym.is_hovered)(hitbox, window) }
      {
         PRESS_IN_CARD.store(true, Ordering::Relaxed);
      }
   });
}

/// Set once the missing listener for selects has been logged, since pages
/// are built every frame.
static SELECT_UNPRESSABLE: AtomicBool = AtomicBool::new(false);

/// Runs the page action in `data` like a button press, see
/// [`MODAL_PRESS_VTBL`].
unsafe fn modal_press(
   data: *const u8,
   _event: *const c_void,
   phase: u8,
   hitbox: *const c_void,
   window: *const c_void,
   app: *mut u8,
) {
   let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
      if phase != PHASE_BUBBLE || !hovered(hitbox, window) || active_modal().active.is_none() {
         return;
      }
      if let Some(ModalAction::PageButton(scope, cb)) =
         lookup_modal_action((data as u64).wrapping_sub(1))
      {
         dispatch_page_action(&scope, app.cast(), move || cb());
      }
   }));
}

/// Ends a press on the element after its own listeners ran, so what lies
/// under it never sees the press.
unsafe fn swallow_press(
   _data: *const u8,
   _event: *const c_void,
   phase: u8,
   hitbox: *const c_void,
   window: *const c_void,
   app: *mut u8,
) {
   let _ = std::panic::catch_unwind(|| {
      if phase != PHASE_BUBBLE || app.is_null() {
         return;
      }
      let Some(sym) = DISMISS_SYM.get() else {
         return;
      };
      // SAFETY: GPUI passes the live `&Hitbox`, `&Window` and `&mut App`, and
      // `propagate_event` is a `bool` in `App`, located by `sigs`.
      unsafe {
         if (sym.is_hovered)(hitbox, window) {
            app.add(sym.propagate_event).write(0);
         }
      }
   });
}

/// Keeps a press on `div` from reaching what is drawn under it. Children
/// bubble first, so their own listeners still run. Settings closes on a press
/// on its backdrop, which lies under anything drawn over it.
pub fn swallow_presses(div: &mut RawDiv) -> bool {
   on_mouse_down(div, &SWALLOW_PRESS_VTBL)
}

/// Pushes a zero-sized listener into `div`'s `Interactivity` mouse-down list,
/// which also makes GPUI give `div` a hitbox.
fn on_mouse_down(div: &mut RawDiv, vtbl: &'static RcFnVtbl) -> bool {
   listen_mouse_down(div, ptr::dangling_mut::<u8>(), vtbl)
}

/// Whether the pointer is over `hitbox`, for a mouse-down listener.
pub fn hovered(hitbox: *const c_void, window: *const c_void) -> bool {
   // SAFETY: GPUI passes listeners the live `&Hitbox` and `&Window`.
   DISMISS_SYM
      .get()
      .is_some_and(|sym| unsafe { (sym.is_hovered)(hitbox, window) })
}

/// Ends the mouse event `app` is dispatching (`cx.stop_propagation()`), so no
/// later listener sees it. False when `propagate_event` was not located.
///
/// # Safety
/// `app` is the live `&mut App` GPUI handed a mouse listener.
pub unsafe fn stop_propagation(app: *mut u8) -> bool {
   let Some(sym) = DISMISS_SYM.get() else {
      return false;
   };
   if app.is_null() {
      return false;
   }
   // SAFETY: `propagate_event` is a `bool` in `App`, located by `sigs`, and
   // `app` is live per this function's contract.
   unsafe { app.add(sym.propagate_event).write(0) };
   true
}

/// `div`'s `Box<Interactivity>`, once the dismiss locators found where it is.
pub fn interactivity(div: &mut RawDiv) -> Option<*mut u8> {
   let sym = DISMISS_SYM.get()?;
   // SAFETY: `RawDiv` holds its `Box<Interactivity>` at `interactivity`
   // (decoded by `sigs`).
   let boxed = unsafe {
      div.as_mut_ptr()
         .add(sym.interactivity)
         .cast::<*mut u8>()
         .read_unaligned()
   };
   (!boxed.is_null()).then_some(boxed)
}

/// [`on_mouse_down`] with `data` as the listener's `self`. A zero-sized
/// `vtbl` keeps GPUI from reading or freeing `data`, so it may be any
/// non-null value.
pub fn listen_mouse_down(div: &mut RawDiv, data: *mut u8, vtbl: &'static RcFnVtbl) -> bool {
   let (Some(sym), Some(interactivity)) = (DISMISS_SYM.get(), interactivity(div)) else {
      return false;
   };
   // SAFETY: `interactivity` is the div's live `Interactivity`, and `push` is
   // Discord's own `Vec<Box<dyn ..>>::push` for its mouse-down listeners.
   unsafe {
      (sym.push)(
         interactivity.add(sym.mouse_down_listeners).cast::<c_void>(),
         data,
         vtbl,
      );
   }
   true
}

/// `Modal::on_close` invokes `Fn::call(&self, window, cx)` — 3 arguments, no
/// click event argument.
unsafe extern "C" fn modal_close_callback(
   self_ptr: *const u64,
   _window: *mut c_void,
   cx: *mut c_void,
) {
   if self_ptr.is_null() {
      return;
   }
   let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
      // SAFETY: `self_ptr` points to `RcInner.action_id`.
      let id = unsafe { *self_ptr };
      if let Some(ModalAction::Close(Some(target))) = lookup_modal_action(id) {
         close_active_with_app_target(cx, DismissScope::Target(target));
      }
   }));
}

/// A modal `Switch`'s `on_change`, with the Rust ABI of the `Fn::call` slot
/// it fills, like `gpui::switch_callback`.
unsafe fn modal_switch_callback(
   self_ptr: *const u64,
   checked: u8,
   _window: *mut c_void,
   app: *mut c_void,
) {
   if self_ptr.is_null() {
      return;
   }
   let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
      // SAFETY: `self_ptr` points to `RcInner.action_id`.
      let id = unsafe { *self_ptr };
      if let Some(ModalAction::Switch(scope, on_toggle)) = lookup_modal_action(id) {
         let on = checked != 0;
         dispatch_page_action(&scope, app, move || on_toggle(on));
      }
   }));
}

/// A native `Select`'s `on_change(&self, &value, window, app)`, its value
/// the picked option's index.
unsafe fn modal_select_callback(
   self_ptr: *const u64,
   value: *const gpui::SharedString,
   _window: *mut c_void,
   app: *mut c_void,
) {
   if self_ptr.is_null() || value.is_null() {
      return;
   }
   let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
      // SAFETY: `self_ptr` points to `RcInner.action_id`, and `value` is the
      // `SharedString` Discord lends for this call.
      let (id, value) = unsafe { (*self_ptr, gpui::shared_str(value)) };
      let Some(ModalAction::Select(scope, options)) = lookup_modal_action(id) else {
         return;
      };
      if let Some(pick) = value.and_then(|at| options.get(at.parse::<usize>().ok()?).cloned()) {
         dispatch_page_action(&scope, app, move || pick());
      }
   }));
}

/// Mana `Button::on_click` invokes `Fn::call(&self, event, window, app)` — 4
/// arguments, giving us a live `*mut App` for reading native `FieldState`s.
unsafe extern "C" fn modal_button_callback(
   self_ptr: *const u64,
   _event: *const c_void,
   _window: *mut c_void,
   app: *mut c_void,
) {
   if self_ptr.is_null() {
      return;
   }
   let _ = std::panic::catch_unwind(|| {
      if active_modal().active.is_none() {
         return;
      }
      // SAFETY: `self_ptr` points to `RcInner.action_id`.
      let id = unsafe { *self_ptr };
      if let Some(action) = lookup_modal_action(id) {
         run_action(action, app);
      }
   });
}

/// Runs the open modal's main action for Enter, as its primary button would:
/// a field modal's submit, or a page's rendered primary footer button. Pages
/// holding a multiline field keep Enter for new lines. Returns whether it ran.
#[cfg_attr(
   not(any(x86_desktop, target_os = "macos")),
   expect(dead_code, reason = "only the GPUI key dispatch hook presses Enter")
)]
pub fn submit_on_enter(app: *mut c_void) -> bool {
   let action = {
      let guard = active_modal();
      match guard.active.as_ref() {
         Some(ActiveModal::InstallUrl(inst)) if !matches!(inst.status, FieldStatus::Working(_)) => {
            ModalAction::SubmitInstallUrl
         },
         Some(ActiveModal::Page { .. }) => {
            let Some((scope, on_press)) = guard.rendered_enter.clone() else {
               return false;
            };
            let current = is_page_binding_current(&guard, scope.page);
            drop(guard);
            if !current {
               return false;
            }
            ModalAction::PageButton(scope, on_press)
         },
         _ => return false,
      }
   };
   match action {
      ModalAction::PageButton(scope, cb) => {
         std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            dispatch_page_action(&scope, app, move || cb())
         }))
         .unwrap_or(false)
      },
      other => {
         let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run_action(other, app)));
         true
      },
   }
}

/// Whether `section` holds a multiline field.
#[cfg_attr(
   not(any(x86_desktop, target_os = "macos")),
   expect(dead_code, reason = "only the GPUI key dispatch hook presses Enter")
)]
fn multiline(section: &ModalSection) -> bool {
   fn holds(node: &PageNode) -> bool {
      matches!(node.kind, PageKind::Input { multiline: true, .. })
         || node.children.iter().any(holds)
   }
   match section {
      ModalSection::Field { multiline: true, .. } => true,
      ModalSection::Tree { root, .. } => holds(root),
      _ => false,
   }
}

/// What a modal button or Enter does, with the live `app` for reading fields.
fn run_action(action: ModalAction, app: *mut c_void) {
   match action {
      ModalAction::Close(Some(target)) => {
         close_active_with_app_target(app, DismissScope::Target(target));
      },
      ModalAction::PageButton(scope, cb) => {
         dispatch_page_action(&scope, app, move || cb());
      },
      ModalAction::Close(None) | ModalAction::Switch(_, _) | ModalAction::Select(_, _) => {},
      ModalAction::CopyCode => {
         if let Some(code) = read_field(app, FieldSlot::Code) {
            match phoenix_ui_desktop::copy(&code) {
               Ok(()) => phoenix_ui_desktop::toast("Copied plugin source"),
               Err(err) => phoenix_ui_desktop::toast(&format!("Copy failed: {err}")),
            }
         }
      },
      ModalAction::SaveCode(plugin) => {
         let Some(code) = read_field(app, FieldSlot::Code) else {
            set_editor_status(FieldStatus::Failed("Could not read text field".to_owned()));
            return;
         };
         save_code(&plugin, &code);
      },
      ModalAction::TogglePreview => toggle_preview(app),
      ModalAction::SubmitInstallUrl => {
         let target = match active_modal().active.as_ref() {
            Some(ActiveModal::InstallUrl(inst)) => inst.target.clone(),
            _ => return,
         };
         match target {
            FieldTarget::Install => {},
            FieldTarget::Setting(field) => {
               save_setting(app, &field);
               return;
            },
            FieldTarget::Prompt(prompt) => {
               let Some(raw) = read_field(app, FieldSlot::Url) else {
                  set_install_status(FieldStatus::Failed(
                     "Could not read the text field".to_owned(),
                  ));
                  return;
               };
               let text = raw.trim().to_owned();
               if text.is_empty() {
                  return;
               }
               close_active();
               std::thread::spawn(move || (prompt.on_submit)(text));
               return;
            },
         }
         let Some(raw) = read_field(app, FieldSlot::Url) else {
            set_install_status(FieldStatus::Failed("Could not read URL field".to_owned()));
            return;
         };
         let url = raw.trim().to_owned();
         if url.is_empty() {
            set_install_status(FieldStatus::Failed(
               "Enter an https:// link to a plugin .js file".to_owned(),
            ));
            return;
         }
         set_install_status(FieldStatus::Working(
            "Downloading and installing plugin...".to_owned(),
         ));
         std::thread::spawn(move || {
            match phoenix_runtime::install(&url) {
               Ok(installed) => {
                  close_active();
                  phoenix_ui_desktop::toast(&installed.to_string());
               },
               Err(err) => {
                  set_install_status(FieldStatus::Failed(err.to_string()));
               },
            }
         });
      },
   }
}

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

/// `Div::id`'s address, for hooks on the ids Discord gives its own divs.
pub static DIV_ID: AtomicUsize = AtomicUsize::new(0);

/// Opens a native GPUI modal for `phoenix.ui.openPage` and triggers a GPUI
/// redraw immediately.
pub fn open_page(spec: PageModalSpec) -> u64 {
   open_page_closing(spec, None)
}

type OnClose = Arc<dyn Fn() + Send + Sync>;

fn notify_displaced(displaced: Option<u64>) {
   if let Some(modal_id) = displaced {
      page_work_critical(move || {
         if let Some(engine) = phoenix_runtime::engine() {
            crate::js::ui::retire_modal_page(&engine, modal_id);
         }
      });
   }
}

fn open_page_with_close(
   spec: PageModalSpec,
   on_close: Option<OnClose>,
   dispatch: CloseDispatch,
) -> u64 {
   let mut guard = active_modal();
   if let Some(ActiveModal::Choice { choice, .. }) = guard.active.as_ref() {
      choice.pick(-1);
   }
   let id = NEXT_PAGE_ID.fetch_add(1, Ordering::Relaxed);
   guard.on_close = on_close.map(|run| (id, dispatch, run));
   let displaced = guard.open(ActiveModal::Page { id, spec }, Instant::now());
   drop(guard);
   notify_displaced(displaced);
   refresh_overlays();
   id
}

/// [`open_page`], running `on_close` on an independent worker thread when the
/// user closes it (preserving independent dismissal progress for WASM and
/// built-in modals). Only the newest page keeps its `on_close`, published
/// atomically with `active` under the modal lock.
pub fn open_page_closing(spec: PageModalSpec, on_close: Option<OnClose>) -> u64 {
   open_page_with_close(spec, on_close, CloseDispatch::DetachedThread)
}

/// [`open_page`], queuing JS `on_close` on the single page worker when the
/// user closes it so edits/actions queued before dismissal run before
/// `onClose`.
pub fn open_js_page_closing(spec: PageModalSpec, on_close: Option<OnClose>) -> u64 {
   open_page_with_close(spec, on_close, CloseDispatch::PageWorker)
}

/// Whether [`install`] hooked `Workspace::render_overlays`, which draws every
/// GPUI modal.
pub fn hooked() -> bool {
   ORIG_OVERLAY_RENDER.get().is_some()
}

/// Set once `Workspace::render_overlays` runs: Discord's window is drawing.
static WINDOW_SEEN: AtomicBool = AtomicBool::new(false);
/// Set once a modal was built into a frame.
static MODAL_RENDERED: AtomicBool = AtomicBool::new(false);

pub fn window_seen() -> bool {
   WINDOW_SEEN.load(Ordering::Acquire)
}

pub fn rendered() -> bool {
   MODAL_RENDERED.load(Ordering::Acquire)
}

fn set_active(modal: ActiveModal) {
   let mut guard = active_modal();
   let displaced = guard.open(modal, Instant::now());
   drop(guard);
   notify_displaced(displaced);
   refresh_overlays();
}

/// Opens a native choose or sheet dialog and returns what it will answer.
/// A `showSheet` body is a [`ModalSection::Code`]; a `choose` message is
/// [`ModalSection::Text`]. Without resolved GPUI modal symbols the dialog
/// cannot be drawn, so it answers -1 immediately.
pub fn open_choice(
   title: String,
   body: Option<ModalSection>,
   options: Vec<ChoiceOption>,
) -> Arc<Choice> {
   let choice = Arc::new(Choice::new());
   if ORIG_OVERLAY_RENDER.get().is_none() {
      choice.pick(-1);
      return choice;
   }

   let mut sections = Vec::with_capacity(2);
   if let Some(body) = body {
      sections.push(body);
   }
   if !options.is_empty() {
      let buttons = options
         .into_iter()
         .enumerate()
         .map(|(index, option)| {
            let picked = Arc::clone(&choice);
            ModalButton {
               label:    option.label,
               danger:   option.danger,
               primary:  false,
               disabled: false,
               on_press: Arc::new(move || {
                  finish_choice(&picked, i32::try_from(index).unwrap_or(-1));
               }),
            }
         })
         .collect();
      sections.push(ModalSection::Buttons {
         title: None,
         buttons,
      });
   }
   let mut guard = active_modal();
   if let Some(ActiveModal::Choice { choice: prev, .. }) = guard.active.as_ref() {
      prev.pick(-1);
   }
   let under = match guard.active.as_ref() {
      Some(ActiveModal::Page { id, spec }) => Some((*id, spec.clone())),
      Some(
         ActiveModal::Choice { under, .. }
         | ActiveModal::InstallUrl(InstallUrlModal { under, .. })
         | ActiveModal::CodeEditor(CodeEditorModal { under, .. }),
      ) => under.clone(),
      _ => None,
   };
   let displaced = guard.open(
      ActiveModal::Choice {
         spec: PageModalSpec { title, sections },
         choice: Arc::clone(&choice),
         under,
      },
      Instant::now(),
   );
   drop(guard);
   notify_displaced(displaced);
   refresh_overlays();
   choice
}

/// Opens a choose dialog and waits up to `timeout` for the picked index, -1
/// when it is dismissed or left open.
pub fn ask(
   title: String,
   body: Option<ModalSection>,
   options: Vec<ChoiceOption>,
   timeout: Duration,
) -> i32 {
   let choice = open_choice(title, body, options);
   choice.wait(timeout).unwrap_or_else(|| {
      dismiss_choice(&choice);
      -1
   })
}

/// Closes `choice`'s dialog if it is still the one on screen.
pub fn dismiss_choice(choice: &Arc<Choice>) {
   finish_choice(choice, -1);
}

/// Answers `choice` with `index` and closes its dialog, leaving any dialog
/// that already replaced it open.
fn finish_choice(choice: &Arc<Choice>, index: i32) {
   let mut guard = active_modal();
   let current = matches!(guard.active.as_ref(), Some(ActiveModal::Choice { choice: active, .. }) if Arc::ptr_eq(active, choice));
   choice.pick(index);
   if current {
      guard.close(Instant::now());
   }
   drop(guard);
   if current {
      refresh_overlays();
   }
}

/// Answers any open choose dialog with -1 before it is replaced.
fn resolve_pending_choice() {
   let guard = active_modal();
   if let Some(ActiveModal::Choice { choice, .. }) = guard.active.as_ref() {
      choice.pick(-1);
   }
}

/// The page a closing modal leaves on screen.
fn uncover(closing: &ActiveModal) -> Option<ActiveModal> {
   match closing {
      ActiveModal::Choice {
         under: Some((id, spec)),
         ..
      }
      | ActiveModal::InstallUrl(InstallUrlModal {
         under: Some((id, spec)),
         ..
      })
      | ActiveModal::CodeEditor(CodeEditorModal {
         under: Some((id, spec)),
         ..
      }) => {
         Some(ActiveModal::Page {
            id:   *id,
            spec: spec.clone(),
         })
      },
      _ => None,
   }
}

/// Result of attempting to replace an open page modal in place.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReplacePageOutcome {
   /// The replacement committed; carries the render snapshot epoch captured
   /// before the swap so callers can retire superseded callbacks safely.
   Updated(u64),
   /// The target page is still open, but a user dismissal is currently
   /// capturing edits and closing it. Callers should neither retire its state
   /// nor reopen it.
   Dismissing,
   /// The target page is no longer open (neither active nor under a cover).
   NotActive,
}

/// Swaps the sections of page `id`, on screen or under a covering modal.
/// Returns [`ReplacePageOutcome::Dismissing`] while a user dismissal is still
/// capturing edits for `id`, and [`ReplacePageOutcome::NotActive`] when `id` is
/// gone.
pub fn replace_page(id: u64, spec: PageModalSpec) -> ReplacePageOutcome {
   replace_page_refilling(id, spec, &PageRefill::None)
}

/// Replaces the active page modal (or one saved underneath a choice, install-URL,
/// or code-editor modal) if its id still matches `id`, applying `refill` only
/// to fields in `spec` and only when the update commits. Returns
/// [`ReplacePageOutcome::Updated`] with the render snapshot epoch on commit,
/// [`ReplacePageOutcome::Dismissing`] while a dismissal of `id` is in flight,
/// or [`ReplacePageOutcome::NotActive`] when `id` is gone.
pub fn replace_page_refilling(
   id: u64,
   spec: PageModalSpec,
   refill: &PageRefill,
) -> ReplacePageOutcome {
   let mut guard = active_modal();
   let dismissing = guard.dismissing_page == Some(id);
   let epoch = guard.snapshot_epoch;
   let slot = match guard.active.as_mut() {
      Some(
         ActiveModal::Page { id: cur, spec }
         | ActiveModal::Choice {
            under: Some((cur, spec)),
            ..
         }
         | ActiveModal::CodeEditor(CodeEditorModal {
            under: Some((cur, spec)),
            ..
         })
         | ActiveModal::InstallUrl(InstallUrlModal {
            under: Some((cur, spec)),
            ..
         }),
      ) if *cur == id => spec,
      _ => return ReplacePageOutcome::NotActive,
   };
   if dismissing {
      return ReplacePageOutcome::Dismissing;
   }
   let old_ids = spec_field_ids(slot);
   let new_ids = spec_field_ids(&spec);
   drop_page_fields_except(&old_ids, &new_ids);
   refill_matching(&spec, refill);
   *slot = spec;
   guard.page_rev = guard.page_rev.wrapping_add(1);
   drop(guard);
   refresh_overlays();
   ReplacePageOutcome::Updated(epoch)
}

/// Flips the `open` state of the default-toggle select matching `token` inside
/// page modal `id`, ignoring stale toggles for removed or replaced controls.
pub fn toggle_select(id: u64, token: u64) {
   let mut guard = active_modal();
   if guard.dismissing_page == Some(id) {
      return;
   }
   let Some(ActiveModal::Page { id: cur, spec }) = guard.active.as_mut() else {
      return;
   };
   if *cur != id {
      return;
   }
   let mut changed = false;
   for section in &mut spec.sections {
      if let ModalSection::Select {
         toggle_token, open, ..
      } = section
         && *toggle_token == Some(token)
      {
         *open = !*open;
         changed = true;
         break;
      }
   }
   drop(guard);
   if changed {
      refresh_overlays();
   }
}

/// Closes an open page modal if its id still matches `id`, including when it
/// sits underneath a choice, install-URL, or code-editor modal. Returns whether
/// that page was still open and closed by this call.
pub fn close_page(id: u64) -> bool {
   let mut guard = active_modal();
   let _ = guard.take_on_close(id);
   match &mut guard.active {
      Some(ActiveModal::Page { id: cur, .. }) if *cur == id => {
         let changed = guard.close(Instant::now());
         drop(guard);
         if changed {
            refresh_overlays();
         }
         changed
      },
      Some(
         ActiveModal::Choice { under, .. }
         | ActiveModal::InstallUrl(InstallUrlModal { under, .. })
         | ActiveModal::CodeEditor(CodeEditorModal { under, .. }),
      ) if under.as_ref().is_some_and(|(cur, _)| *cur == id) => {
         if let Some((_, spec)) = under.take() {
            drop_page_fields(&spec_field_ids(&spec));
            return true;
         }
         false
      },
      _ => false,
   }
}

/// Opens a native GPUI multiline code editor modal for `plugin`, capturing any
/// covered page atomically under the modal lock.
pub fn open_code_editor(plugin: String, initial_source: String) {
   let mut guard = active_modal();
   if let Some(ActiveModal::Choice { choice, .. }) = guard.active.as_ref() {
      choice.pick(-1);
   }
   let under = page_shown_in(&guard);
   let displaced = guard.open(
      ActiveModal::CodeEditor(CodeEditorModal {
         plugin,
         pending_init: Some(initial_source),
         status: FieldStatus::Idle,
         excerpt: None,
         preview: None,
         under,
      }),
      Instant::now(),
   );
   drop(guard);
   notify_displaced(displaced);
   refresh_overlays();
}

/// Opens a native GPUI single-line URL installer modal.
pub fn open_install_url() {
   resolve_pending_choice();
   set_active(ActiveModal::InstallUrl(InstallUrlModal {
      target:       FieldTarget::Install,
      pending_init: Some(String::new()),
      status:       FieldStatus::Idle,
      under:        None,
   }));
}

/// Opens the one-line field on a plugin's secret setting, capturing any
/// covered page atomically under the modal lock.
pub fn open_setting_editor(field: SettingField) {
   let mut guard = active_modal();
   if let Some(ActiveModal::Choice { choice, .. }) = guard.active.as_ref() {
      choice.pick(-1);
   }
   let under = page_shown_in(&guard);
   let displaced = guard.open(
      ActiveModal::InstallUrl(InstallUrlModal {
         pending_init: Some(String::new()),
         target: FieldTarget::Setting(field),
         status: FieldStatus::Idle,
         under,
      }),
      Instant::now(),
   );
   drop(guard);
   notify_displaced(displaced);
   refresh_overlays();
}

/// The page on screen (or covered underneath a choice/editor modal), which a
/// field opened over it returns to.
fn page_shown_in(state: &ModalState) -> Option<(u64, PageModalSpec)> {
   match state.active.as_ref() {
      Some(ActiveModal::Page { id, spec }) => Some((*id, spec.clone())),
      Some(
         ActiveModal::Choice { under, .. }
         | ActiveModal::InstallUrl(InstallUrlModal { under, .. })
         | ActiveModal::CodeEditor(CodeEditorModal { under, .. }),
      ) => under.clone(),
      _ => None,
   }
}

/// Opens the one-line field for `prompt`, which gets the text when it is
/// submitted.
pub fn open_prompt(prompt: Prompt) {
   resolve_pending_choice();
   set_active(ActiveModal::InstallUrl(InstallUrlModal {
      target:       FieldTarget::Prompt(prompt),
      pending_init: Some(String::new()),
      status:       FieldStatus::Idle,
      under:        None,
   }));
}

/// Stores the field's text as `field`'s value and closes the modal, or says
/// why it can't.
fn save_setting(app: *mut c_void, field: &SettingField) {
   let Some(raw) = read_field(app, FieldSlot::Url) else {
      set_install_status(FieldStatus::Failed(
         "Could not read the text field".to_owned(),
      ));
      return;
   };
   phoenix_runtime::set_setting(
      &field.plugin,
      &field.key,
      phoenix_runtime::Chosen::Text(raw.trim().to_owned()),
   );
   close_active();
   if let Some(then) = field.then.clone() {
      page_work(move || then());
   }
}

type OnTextChange = Arc<dyn Fn(String) + Send + Sync>;

fn collect_page_fields(spec: &PageModalSpec) -> Vec<(String, OnTextChange)> {
   fn collect_tree(
      page: u64,
      node: &PageNode,
      on_event: &Arc<dyn Fn(PageEvent) + Send + Sync>,
      out: &mut Vec<(String, OnTextChange)>,
   ) {
      if matches!(node.kind, PageKind::Input { .. }) {
         let cb = Arc::clone(on_event);
         let key = node.key;
         out.push((
            format!("sunbird-tree-{page}-{key}"),
            Arc::new(move |text| cb(PageEvent::Typed(key, text))),
         ));
      }
      for child in &node.children {
         collect_tree(page, child, on_event, out);
      }
   }

   let mut targets = Vec::new();
   for section in &spec.sections {
      match section {
         ModalSection::Field {
            id,
            on_change: Some(cb),
            ..
         } => targets.push((id.clone(), Arc::clone(cb))),
         ModalSection::Tree {
            page,
            root,
            on_event,
         } => collect_tree(*page, root, on_event, &mut targets),
         _ => {},
      }
   }
   targets
}

/// Whether `page` (`(modal_id, page_rev)` for a rendered `ActiveModal::Page`,
/// or `None` for non-page dialogs) still matches `state`.
const fn is_page_binding_current(state: &ModalState, page: Option<(u64, u64)>) -> bool {
   match page {
      Some((expected_id, expected_rev)) => {
         matches!(state.active.as_ref(), Some(ActiveModal::Page { id, .. }) if *id == expected_id)
            && state.page_rev == expected_rev
            && !matches!(state.dismissing_page, Some(id) if id == expected_id)
      },
      None => state.active.is_some(),
   }
}

/// Whether `scope`'s rendered page revision still matches the committed modal
/// state (preventing superseded-frame clicks from firing disabled or replaced
/// controls).
fn is_action_current(scope: &PageActionScope) -> bool {
   is_page_binding_current(&active_modal(), scope.page)
}

/// Reads unreported user edits for `targets` (including carried drafts still
/// pending across a `single` <-> `multiline` rebuild) without publishing any
/// work yet, keeping programmatic refills silent.
#[expect(
   clippy::too_many_lines,
   reason = "snapshots pending carried drafts and live GPUI text buffers before action or dismissal"
)]
fn capture_live_page_edits(
   app: *mut c_void,
   targets: &[(String, OnTextChange)],
) -> Vec<(String, OnTextChange, String)> {
   let tf = FIELD_SYM.get();
   let mut edits = Vec::new();
   for (id, on_change) in targets {
      enum Probe {
         Immediate(String),
         Live {
            entity:      RawEntity,
            has_written: bool,
            carried:     Option<String>,
         },
      }
      let probe = {
         let pf = PAGE_FIELDS.lock().unwrap_or_else(PoisonError::into_inner);
         match pf.entries.get(id) {
            Some(FieldEntry::Live(field)) => {
               match &field.refill {
                  PendingRefill::FromSpec | PendingRefill::Value(_) => continue,
                  PendingRefill::CarryDraft(draft) => {
                     if *draft == field.seen {
                        continue;
                     }
                     Probe::Immediate(draft.clone())
                  },
                  PendingRefill::None => {
                     Probe::Live {
                        entity:      field.entity,
                        has_written: field.written.is_some(),
                        carried:     field.carried_draft.clone(),
                     }
                  },
               }
            },
            _ => continue,
         }
      };
      let text = match probe {
         Probe::Immediate(draft) => draft,
         Probe::Live {
            entity,
            has_written,
            carried,
         } => {
            let live_ready = !app.is_null()
               && tf.is_some_and(|tf| {
                  // SAFETY: called on the GPUI main thread with live `app` and `entity`.
                  let state = unsafe { field_ptr(app, &entity) };
                  // SAFETY: `state` is the live `FieldState` behind `entity`, if any.
                  !unsafe { field_has_pending(tf, state) }
               });
            if live_ready {
               // SAFETY: called on the GPUI main thread with live `app` and `entity`.
               let Some(text) = (unsafe { read_field_text(app, &entity) }) else {
                  continue;
               };
               let changed = {
                  let mut pf = PAGE_FIELDS.lock().unwrap_or_else(PoisonError::into_inner);
                  let changed = if let Some(FieldEntry::Live(field)) = pf.entries.get_mut(id)
                     && matches!(field.refill, PendingRefill::None)
                  {
                     field.carried_draft = None;
                     if let Some(written) = field.written.as_deref() {
                        if text == written {
                           field.written = None;
                           field.seen.clone_from(&text);
                           false
                        } else {
                           true
                        }
                     } else {
                        text != field.seen
                     }
                  } else {
                     false
                  };
                  drop(pf);
                  changed
               };
               if !changed {
                  continue;
               }
               text
            } else {
               if has_written {
                  continue;
               }
               let Some(draft) = carried else {
                  continue;
               };
               let should_emit = matches!(
                  PAGE_FIELDS
                     .lock()
                     .unwrap_or_else(PoisonError::into_inner)
                     .entries
                     .get(id),
                  Some(FieldEntry::Live(field))
                     if matches!(field.refill, PendingRefill::None)
                        && field.written.is_none()
                        && draft != field.seen
               );
               if !should_emit {
                  continue;
               }
               draft
            }
         },
      };
      edits.push((id.clone(), Arc::clone(on_change), text));
   }
   edits
}

fn commit_captured_edit_locked(pf: &mut PageFields, id: &str, text: String) {
   if let Some(FieldEntry::Live(field)) = pf.entries.get_mut(id) {
      field.written = None;
      field.carried_draft = None;
      field.seen = text;
   }
}

/// Validates that `scope`'s rendered revision is still committed, captures live
/// edits against `scope.fields` (never against a replacement spec), and submits
/// captured edits followed by `run` as one atomic job on the single page worker
/// while verifying `scope` and committing `seen` under the modal lock.
fn dispatch_page_action(
   scope: &PageActionScope,
   app: *mut c_void,
   run: impl FnOnce() + Send + 'static,
) -> bool {
   if !is_action_current(scope) {
      return false;
   }
   let edits = capture_live_page_edits(app, &scope.fields);
   let commits: Vec<(String, String)> = edits
      .iter()
      .map(|(id, _, text)| (id.clone(), text.clone()))
      .collect();
   let (accepted, deferred) = {
      let guard = active_modal();
      if !is_page_binding_current(&guard, scope.page) {
         return false;
      }
      let (accepted, deferred) = page_work_enqueue(
         move || {
            for (_, on_change, text) in edits {
               on_change(text);
            }
            run();
         },
         false,
      );
      if accepted && !commits.is_empty() {
         let mut pf = PAGE_FIELDS.lock().unwrap_or_else(PoisonError::into_inner);
         for (id, text) in commits {
            commit_captured_edit_locked(&mut pf, &id, text);
         }
      }
      drop(guard);
      (accepted, deferred)
   };
   if deferred {
      refresh_overlays();
   }
   accepted
}

/// Accepts and publishes a live field edit from a rendered frame only if its
/// `(page_id, page_rev)` binding is still committed, keeping `field.seen`
/// untouched on stale frames or rejected worker submissions so the current
/// revision's handler still receives unreported text. Returns whether the
/// caller should schedule another frame to retry.
fn dispatch_live_field_change(
   page_binding: Option<(u64, u64)>,
   id: &str,
   text: String,
   on_change: Option<&OnTextChange>,
) -> bool {
   let (retry, deferred) = {
      let guard = active_modal();
      if !is_page_binding_current(&guard, page_binding) {
         return true;
      }
      let mut pf = PAGE_FIELDS.lock().unwrap_or_else(PoisonError::into_inner);
      let Some(FieldEntry::Live(field)) = pf.entries.get_mut(id) else {
         return false;
      };
      field.carried_draft = None;
      let changed = if let Some(written) = field.written.as_deref() {
         if text == written {
            field.written = None;
            field.seen.clone_from(&text);
            false
         } else {
            if on_change.is_none() {
               field.written = None;
               field.seen.clone_from(&text);
            }
            true
         }
      } else if text != field.seen {
         if on_change.is_none() {
            field.seen.clone_from(&text);
         }
         true
      } else {
         false
      };
      if !changed {
         return false;
      }
      let Some(on_change) = on_change else {
         return false;
      };
      let on_change = Arc::clone(on_change);
      let payload = text.clone();
      let (accepted, deferred) = page_work_enqueue(move || on_change(payload), false);
      if accepted {
         field.written = None;
         field.seen = text;
      }
      drop(pf);
      drop(guard);
      (!accepted, deferred)
   };
   if deferred {
      refresh_overlays();
   }
   retry
}

fn close_active() {
   close_active_with_app(ptr::null_mut());
}

fn close_active_with_app(app: *mut c_void) {
   close_active_with_app_target(app, DismissScope::Any);
}

#[expect(
   clippy::too_many_lines,
   reason = "locks page dismissal before edit capture, commits atomically, and sequences JS or WASM delivery"
)]
fn close_active_with_app_target(app: *mut c_void, scope: DismissScope) {
   struct ClearDismissing(Option<u64>);
   impl Drop for ClearDismissing {
      fn drop(&mut self) {
         let Some(page_id) = self.0.take() else {
            return;
         };
         let mut guard = active_modal();
         let deferred = if guard.dismissing_page == Some(page_id) {
            guard.dismissing_page = None;
            enqueue_critical_jobs(guard.drain_dismiss_cleanups())
         } else {
            false
         };
         drop(guard);
         if deferred {
            refresh_overlays();
         }
      }
   }

   // Bind dismissal to the rendered modal identity and mark any active page as
   // dismissing before dropping the modal lock to capture live edits, so
   // concurrent `update()` calls cannot starve dismissal while a replacement
   // modal still takes precedence without being dismissed.
   let (page_id, page_rev, targets) = {
      let mut guard = active_modal();
      let Some(current_target) = guard.active_dismiss_target() else {
         return;
      };
      let allowed = match scope {
         DismissScope::Any => true,
         DismissScope::Target(want) => current_target == want,
         DismissScope::Rendered => guard.rendered_dismiss == Some(current_target),
      };
      if !allowed {
         return;
      }
      match guard.active.as_ref() {
         Some(ActiveModal::Page { id, spec }) => {
            if guard.dismissing_page == Some(*id) {
               return;
            }
            let page_id = *id;
            let page_rev = guard.page_rev;
            let targets = collect_page_fields(spec);
            guard.dismissing_page = Some(page_id);
            (page_id, page_rev, targets)
         },
         Some(_) => {
            if let Some(ActiveModal::Choice { choice, .. }) = guard.active.as_ref() {
               choice.pick(-1);
            }
            let changed = guard.close(Instant::now());
            drop(guard);
            if changed {
               refresh_overlays();
            }
            return;
         },
         None => return,
      }
   };

   let mut clear_dismissing = ClearDismissing(Some(page_id));

   let edits = capture_live_page_edits(app, &targets);
   let commits: Vec<(String, String)> = edits
      .iter()
      .map(|(id, _, text)| (id.clone(), text.clone()))
      .collect();

   let (changed, deferred, detached_close) = {
      let mut guard = active_modal();
      let Some(ActiveModal::Page { id, .. }) = guard.active.as_ref() else {
         return;
      };
      if *id != page_id || guard.page_rev != page_rev {
         // A different modal already replaced `page_id`; leave it open.
         return;
      }
      clear_dismissing.0 = None;
      let on_close = guard.take_on_close(page_id);
      let deferred_cleanups = guard.drain_dismiss_cleanups();
      if !commits.is_empty() {
         let mut pf = PAGE_FIELDS.lock().unwrap_or_else(PoisonError::into_inner);
         for (id, text) in commits {
            commit_captured_edit_locked(&mut pf, &id, text);
         }
      }
      let changed = guard.close(Instant::now());
      let (work_deferred, detached_close) = match on_close {
         Some((CloseDispatch::DetachedThread, on_close)) => (false, Some((edits, on_close))),
         Some((CloseDispatch::PageWorker, on_close)) => {
            // Queue captured edits and `onClose` as one critical job on the
            // single page worker before any deferred retirement cleanup.
            let (_, deferred) = page_work_enqueue(
               move || {
                  for (_, on_change, text) in edits {
                     on_change(text);
                  }
                  on_close();
               },
               true,
            );
            (deferred, None)
         },
         None => {
            if edits.is_empty() {
               (false, None)
            } else {
               let (_, deferred) = page_work_enqueue(
                  move || {
                     for (_, on_change, text) in edits {
                        on_change(text);
                     }
                  },
                  true,
               );
               (deferred, None)
            }
         },
      };
      let cleanup_deferred = enqueue_critical_jobs(deferred_cleanups);
      drop(guard);
      (changed, work_deferred || cleanup_deferred, detached_close)
   };

   if let Some((edits, on_close)) = detached_close {
      // Deliver captured edits on the detached close thread right before
      // `onClose` so WASM `PageEvent::Typed` reaches the plugin before
      // `PageEvent::Dismissed` removes the page, independent of the JS worker.
      let payload = Arc::new(Mutex::new(Some((edits, on_close))));
      let thread_payload = Arc::clone(&payload);
      if let Err(err) = std::thread::Builder::new()
         .name("sunbird-modal-close".to_owned())
         .spawn(move || {
            let taken = thread_payload
               .lock()
               .unwrap_or_else(PoisonError::into_inner)
               .take();
            if let Some((edits, on_close)) = taken {
               for (_, on_change, text) in edits {
                  on_change(text);
               }
               on_close();
            }
         })
      {
         log::warn!("desktop modal: close thread: {err}");
         page_work_critical(move || {
            let taken = payload
               .lock()
               .unwrap_or_else(PoisonError::into_inner)
               .take();
            if let Some((edits, on_close)) = taken {
               for (_, on_change, text) in edits {
                  on_change(text);
               }
               on_close();
            }
         });
      }
   }

   if changed || deferred {
      refresh_overlays();
   }
}

fn set_editor_status(status: FieldStatus) {
   set_editor_failure(status, None);
}

fn set_editor_failure(status: FieldStatus, excerpt: Option<Excerpt>) {
   let mut guard = active_modal();
   if let Some(ActiveModal::CodeEditor(ed)) = guard.active.as_mut() {
      ed.status = status;
      ed.excerpt = excerpt;
   }
   drop(guard);
   refresh_overlays();
}

/// Shows the code being edited read-only in color, or goes back to editing
/// it. The field keeps its text in between.
fn toggle_preview(app: *mut c_void) {
   let previewing = matches!(
      active_modal().active.as_ref(),
      Some(ActiveModal::CodeEditor(ed)) if ed.preview.is_some()
   );
   let preview = if previewing {
      None
   } else {
      let Some(code) = read_field(app, FieldSlot::Code) else {
         set_editor_status(FieldStatus::Failed("Could not read text field".to_owned()));
         return;
      };
      Some(Arc::new(CodeLines::of(&code)))
   };
   let mut guard = active_modal();
   if let Some(ActiveModal::CodeEditor(ed)) = guard.active.as_mut() {
      ed.preview = preview;
   }
   drop(guard);
   refresh_overlays();
}

/// Parses `code` before it replaces `plugin`'s, so a typo shows where it is
/// without reloading anything, then saves and reloads it.
fn save_code(plugin: &str, code: &str) {
   let saved = phoenix_runtime::installer::check(plugin, code)
      .and_then(|()| phoenix_runtime::save_source(plugin, code.to_owned()));
   let err = match saved {
      Ok(()) => {
         close_active();
         phoenix_ui_desktop::toast(&format!("Saved & reloaded {plugin}"));
         return;
      },
      Err(err) => err,
   };
   let (message, excerpt) = match err {
      phoenix_runtime::Error::PluginSyntax { error, .. } => {
         (format!("Not saved: {error}"), Excerpt::of(code, error.at))
      },
      phoenix_runtime::Error::PluginStart { error, .. } => {
         (
            format!("Not saved, it failed to start: {error}"),
            Excerpt::of(code, error.at),
         )
      },
      other => (format!("Save failed: {other}"), None),
   };
   set_editor_failure(FieldStatus::Failed(message), excerpt);
}

fn set_install_status(status: FieldStatus) {
   let mut guard = active_modal();
   if let Some(ActiveModal::InstallUrl(inst)) = guard.active.as_mut() {
      inst.status = status;
   }
   drop(guard);
   refresh_overlays();
}

pub fn refresh_overlays() {
   #[cfg(any(x86_desktop, target_os = "macos"))]
   crate::redraw::invalidate_or_fallback(&[crate::redraw::Target::Overlays]);
   #[cfg(not(any(x86_desktop, target_os = "macos")))]
   force_redraw();
}

/// Forces every visible GPUI window in this process to re-render, from any
/// thread.
pub fn force_redraw() {
   Os::force_redraw(WINDOW_VAL_OFFSET.load(Ordering::Acquire));
}

/// Locates the field GPUI's window procedure checks a forced redraw's
/// `wParam` against, which [`force_redraw`] posts.
#[cfg(windows)]
pub fn install_redraw(ix: &crate::located::LazyIndex<'_>) {
   match crate::located::get("gpui::window_validation", || {
      phoenix_sigs::locate::gpui::window_validation(ix)
   }) {
      Ok(offset) => {
         WINDOW_VAL_OFFSET.store(offset, Ordering::Release);
         log::info!("desktop redraw: window validation +{offset:#x}");
      },
      Err(err) => log::warn!("desktop redraw: {err}, forced redraws do nothing"),
   }
}

// ---------------------------------------------------------------------------
// Installation (`DllMain` / `crate::prepare`)
// ---------------------------------------------------------------------------

fn set_dismiss(found: &Dismiss, interactivity: usize) {
   // SAFETY: resolved and shape-checked against Discord by `sigs`.
   let _ = DISMISS_SYM.set(unsafe {
      DismissSymbols {
         push: std::mem::transmute::<usize, ListenerPushFn>(found.listener_push),
         is_hovered: std::mem::transmute::<usize, IsHoveredFn>(found.hitbox_is_hovered),
         interactivity,
         mouse_down_listeners: found.mouse_down_listeners,
         propagate_event: found.propagate_event,
      }
   });
}

/// Fallback on macOS if native modal resolution fails: still resolve
/// `mouse_down` so `rowDoubleTap` keeps working.
#[cfg(arm64_desktop)]
fn install_mouse_down_fallback(ix: &LazyIndex<'_>, div: &DivLayout) {
   match crate::located::get("modal::dismiss", || modal::dismiss(ix, div)) {
      Ok(found) => {
         set_dismiss(&found, div.interactivity);
         log::info!("desktop mouse_down: resolved {found:x?}");
      },
      Err(err) => log::warn!("desktop mouse_down: {err}, rowDoubleTap disabled"),
   }
}

/// Locates Discord's native `Modal`, `Div::id`, `TextInput`/`TextArea`, and
/// window root render, then hooks `WindowRoot::render`.
#[expect(clippy::too_many_lines, reason = "one symbol table per located group")]
pub fn install(image: &Image<'static>, ix: &LazyIndex<'_>) {
   let (Some(_), Some(gpui_layout)) = (gpui::div_into_any_addr(), gpui::layout()) else {
      log::warn!("desktop modal: GPUI builders unavailable, skipping");
      return;
   };
   if !gpui::supports_push_any() {
      log::warn!("desktop modal: Div::child(AnyElement) unavailable, skipping");
      return;
   }
   let located = crate::located::MODAL.get(ix);
   let found = match located {
      Ok(m) => m,
      Err(err) => {
         log::warn!("desktop modal: {err}, native modals disabled");
         #[cfg(arm64_desktop)]
         install_mouse_down_fallback(ix, &gpui_layout.div);
         return;
      },
   };
   set_dismiss(&found.dismiss, gpui_layout.div.interactivity);

   let modal_sym = match (|| -> Result<ModalSymbols, &'static str> {
      let modal_new = sret_wrap(found.modal_new)?;
      let modal_into_any = sret_wrap(found.modal_into_any)?;
      let modal_child_div = sret_wrap(found.modal_child_div)?;
      let modal_footer_button = sret_wrap(found.modal_footer_button)?;
      DIV_ID.store(found.div_id, Ordering::Release);
      let div_id = sret_wrap(found.div_id)?;
      // SAFETY: resolved and layout-verified against Discord.
      Ok(unsafe {
         ModalSymbols {
            vec_push_any:        std::mem::transmute::<usize, VecPushAnyFn>(found.vec_push_any),
            modal_new:           std::mem::transmute::<usize, ModalNewFn>(modal_new),
            modal_into_any:      std::mem::transmute::<usize, ModalIntoAnyFn>(modal_into_any),
            modal_child_div:     std::mem::transmute::<usize, ModalChildDivFn>(modal_child_div),
            modal_footer_button: std::mem::transmute::<usize, ModalFooterBtnFn>(
               modal_footer_button,
            ),
            div_id:              std::mem::transmute::<usize, DivIdFn>(div_id),
            layout:              found.layout,
         }
      })
   })() {
      Ok(sym) => sym,
      Err(err) => {
         log::warn!("desktop modal: {err}, native modals disabled");
         return;
      },
   };
   let _ = MODAL_SYM.set(modal_sym);

   match crate::located::TEXT_FIELDS.get(ix) {
      Ok(tf) => {
         let wrapped = (|| -> Result<TextFieldSymbols, &'static str> {
            let cx_new_single = sret_wrap(tf.cx_new_single)?;
            let cx_new_multiline = sret_wrap(tf.cx_new_multiline)?;
            let text_get = sret_wrap(tf.text_get)?;
            let entity_downgrade = sret_wrap(tf.entity_downgrade)?;
            let text_input_new = sret_wrap(tf.text_input_new)?;
            let text_input_into_any = sret_wrap(tf.text_input_into_any)?;
            let text_area_new = sret_wrap(tf.text_area_new)?;
            let text_area_into_any = sret_wrap(tf.text_area_into_any)?;
            // SAFETY: resolved and cross-checked against Discord.
            Ok(unsafe {
               TextFieldSymbols {
                  cx_new_single:       std::mem::transmute::<usize, CxNewFieldFn>(cx_new_single),
                  cx_new_multiline:    std::mem::transmute::<usize, CxNewFieldFn>(cx_new_multiline),
                  entity_map_get:      std::mem::transmute::<usize, EntityMapGetFn>(
                     tf.entity_map_get,
                  ),
                  text_get:            std::mem::transmute::<usize, TextGetFn>(text_get),
                  arc_drop_slow:       std::mem::transmute::<usize, ArcDropSlowFn>(
                     tf.arc_drop_slow,
                  ),
                  set_value:           match tf.set_value_arg {
                     ValueArg::Borrowed => {
                        SetValue::Borrowed(std::mem::transmute::<usize, SetValueFn>(tf.set_value))
                     },
                     ValueArg::Promoted => {
                        SetValue::Promoted(std::mem::transmute::<usize, SetValuePromotedFn>(
                           tf.set_value,
                        ))
                     },
                  },
                  update_entity_dyn:   std::mem::transmute::<usize, UpdateEntityDynFn>(
                     tf.update_entity_dyn,
                  ),
                  entity_downgrade:    std::mem::transmute::<usize, EntityDowngradeFn>(
                     entity_downgrade,
                  ),
                  weak_drop:           std::mem::transmute::<usize, WeakDropFn>(tf.weak_drop),
                  text_input_new:      std::mem::transmute::<usize, TextInputNewFn>(text_input_new),
                  text_input_into_any: std::mem::transmute::<usize, TextInputIntoAnyFn>(
                     text_input_into_any,
                  ),
                  text_area_new:       std::mem::transmute::<usize, TextAreaNewFn>(text_area_new),
                  text_area_into_any:  std::mem::transmute::<usize, TextAreaIntoAnyFn>(
                     text_area_into_any,
                  ),
                  layout:              tf.layout,
               }
            })
         })();
         match wrapped {
            Ok(sym) => {
               let _ = FIELD_SYM.set(sym);
               log::info!(
                  "desktop modal: resolved native TextInput/TextArea (single={:#x}, multi={:#x}) \
                   {:x?}",
                  tf.cx_new_single,
                  tf.cx_new_multiline,
                  tf.layout,
               );
            },
            Err(err) => {
               log::warn!("desktop modal: native TextInput/TextArea thunk failed: {err}");
            },
         }
      },
      Err(err) => {
         log::warn!("desktop modal: native TextInput/TextArea unavailable: {err}");
      },
   }

   let args = found.overlay_args;
   // arm64's return slot thunks carry seven arguments after the slot.
   if !crate::X86_CODE && args > 8 {
      log::warn!("desktop modal: Workspace::render_overlays takes {args} arguments, skipping");
      return;
   }
   OVERLAY_ARGS.store(args, Ordering::Release);
   // SAFETY: runs from `prepare` before Discord threads execute;
   // `overlay_render_detour` forwards every argument of
   // `Workspace::render_overlays`'s sret ABI returning `Vec<AnyElement>` (via
   // `sret_callee`/`sret_caller` on arm64).
   let Some(orig) = (unsafe {
      crate::hook_sret::<OverlayRenderFn>(
         image,
         found.overlay_render,
         overlay_render_detour as *const () as usize,
         "desktop modal: overlay render hook failed",
      )
   }) else {
      return;
   };
   let _ = ORIG_OVERLAY_RENDER.set(orig);
   install_settings_layer(image, ix);
   install_transitions(ix);
   crate::notices::enable(ANIMATION_FRAME.get().is_some());
   log::info!(
      "desktop modal: hooked Workspace::render_overlays @ {:#x} (push={:#x}) {:x?}",
      found.overlay_render,
      found.vec_push_any,
      found.layout,
   );
}

/// Hooks the Settings layer's render, so modals opened over Settings draw
/// above it.
fn install_settings_layer(image: &Image<'static>, ix: &LazyIndex<'_>) {
   let located = crate::located::get("settings::settings_layer", || settings::settings_layer(ix));
   let func = match located {
      Ok(func) => func,
      Err(err) => {
         log::warn!("desktop modal: {err}, modals stay under Settings");
         return;
      },
   };
   // SAFETY: from `prepare`, before Discord's threads run; the detour has the
   // Settings layer render's sret signature.
   if let Some(orig) = unsafe {
      crate::hook_sret::<SettingsLayerFn>(
         image,
         func,
         settings_layer_detour as *const () as usize,
         "desktop modal: Settings layer hook failed",
      )
   } {
      let _ = ORIG_SETTINGS_LAYER.set(orig);
      log::info!("desktop modal: hooked Settings layer @ {func:#x}");
   }
}

fn install_transitions(ix: &LazyIndex<'_>) {
   let anim = crate::located::ANIMATION_FRAME.get(ix);
   match anim {
      Ok(addr) => {
         // SAFETY: resolved GPUI `animation_frame(window, app)` with C/Rust ABI.
         let _ = ANIMATION_FRAME.set(unsafe {
            std::mem::transmute::<usize, AnimationFrameFn>(addr)
         });
         log::info!("desktop modal: resolved animation_frame @ {addr:#x}");
      },
      Err(err) => log::info!("desktop modal: animation_frame unavailable ({err}), using timer"),
   }

   if !crate::X86_CODE {
      match crate::located::SCALE_FADE.get(ix) {
         Ok(sf) => {
            match sret_wrap(sf.into_any) {
               Ok(into_any) => {
                  // SAFETY: resolved `ScaleFade::into_any_element` and layout
                  // verified against Discord's binary by `sigs`.
                  let _ = SCALE_FADE.set(unsafe {
                     ScaleFadeSymbols {
                        into_any:   std::mem::transmute::<usize, ScaleFadeIntoAnyFn>(into_any),
                        caller_loc: sf
                           .caller_loc
                           .map_or(std::ptr::null(), |loc| loc as *const c_void),
                        layout:     sf.layout,
                     }
                  });
                  log::info!(
                     "desktop modal: resolved ScaleFade @ {:#x} {:x?}",
                     sf.into_any,
                     sf.layout,
                  );
               },
               Err(err) => log::warn!("desktop modal: ScaleFade thunk failed: {err}"),
            }
         },
         Err(err) => log::info!("desktop modal: ScaleFade unavailable ({err}), fading opacity"),
      }
   }
}

// ---------------------------------------------------------------------------
// Native FieldState Helpers (GPUI Main Thread Only)
// ---------------------------------------------------------------------------

/// Lazily initializes a single-line or multi-line `Entity<FieldState>` on the
/// GPUI main thread and writes its static placeholder.
unsafe fn ensure_field_entity(
   app: *mut c_void,
   window: *mut c_void,
   which: FieldSlot,
   placeholder: &str,
) -> Option<RawEntity> {
   let multiline = which == FieldSlot::Code;
   let mut guard = FIELD_ENTITIES
      .lock()
      .unwrap_or_else(PoisonError::into_inner);
   let slot = guard.slot(which);
   if let Some(ent) = *slot {
      return Some(ent);
   }
   // SAFETY: as this function's.
   let ent = unsafe { new_field_entity(app, window, multiline, placeholder) }?;
   *slot = Some(ent);
   drop(guard);
   Some(ent)
}

/// The live `FieldState` behind `entity`, or null.
unsafe fn field_ptr(app: *mut c_void, entity: &RawEntity) -> *mut c_void {
   let Some(tf) = FIELD_SYM.get() else {
      return ptr::null_mut();
   };
   if app.is_null() {
      return ptr::null_mut();
   }
   // SAFETY: `app` is live and the entity id came from it.
   unsafe {
      (tf.entity_map_get)(
         app.cast::<u8>()
            .add(tf.layout.app_entities)
            .cast::<c_void>(),
         entity.id_lo,
         entity.id_hi,
      )
   }
}

/// Whether the field still has a pending value waiting to be displayed.
unsafe fn field_has_pending(tf: &TextFieldSymbols, field: *mut c_void) -> bool {
   if field.is_null() || field as usize == 1 {
      return false;
   }
   // SAFETY: `field` is a live `FieldState` and `pending_value` is in bounds;
   // its tag byte at offset 0 is initialized, with `0xff` for `None`.
   let tag = unsafe {
      field
         .cast::<u8>()
         .add(tf.layout.pending_value)
         .read_unaligned()
   };
   tag != 0xff
}

/// What [`set_value_trampoline`] sets the leased field to.
#[repr(C)]
struct SetValueEnv {
   entity: *const RawEntity,
   value:  *const RawString,
   window: *mut c_void,
   tf:     *const TextFieldSymbols,
}

static SET_VALUE_VTBL: RcFnVtbl = RcFnVtbl::sized(
   set_value_trampoline as *const c_void,
   size_of::<SetValueEnv>(),
   align_of::<SetValueEnv>(),
);

/// The update closure `update_entity_dyn` calls with the leased `FieldState`
/// (as `&mut dyn Any`) and the app.
unsafe extern "C" fn set_value_trampoline(
   env: *mut SetValueEnv,
   field: *mut c_void,
   _any_vtbl: *const c_void,
   app: *mut c_void,
) {
   if env.is_null() || field.is_null() || app.is_null() {
      return;
   }
   let _ = std::panic::catch_unwind(|| {
      // SAFETY: `update_entity_dyn` calls this synchronously on the GPUI main
      // thread from `set_field_text`, whose frame holds `env` and everything
      // it points to, with `field` leased and `app` live.
      unsafe {
         let env = &*env;
         let tf = &*env.tf;
         let mut ctx = MaybeUninit::<RawContext>::uninit();
         let ctx_ptr = ctx.as_mut_ptr();
         (*ctx_ptr).app = app;
         (tf.entity_downgrade)(&raw mut (*ctx_ptr).weak, env.entity);
         let mut ctx = ctx.assume_init();
         match tf.set_value {
            SetValue::Borrowed(set_value) => {
               set_value(field, env.value, env.window, &raw mut ctx);
            },
            SetValue::Promoted(set_value) => {
               let value = &*env.value;
               set_value(field, value.ptr, value.len, env.window, &raw mut ctx);
            },
         }
         // `weak_drop` takes the `Weak` inside the `WeakEntity`, as Discord
         // drops a context's.
         (tf.weak_drop)(
            (&raw mut ctx.weak)
               .cast::<u8>()
               .add(tf.layout.weak_ptr)
               .cast::<c_void>(),
         );
      }
   });
}

/// Sets the field behind `entity` to `text` through `FieldState::set_value`.
///
/// A field applies its pending value only on the frame after it is created,
/// so a kept field (the modals' and every page's) would otherwise show what
/// was typed into it last.
///
/// # Safety
/// GPUI main thread, with live `app` and `window`, no lease on the field, and
/// none of this module's locks held: setting the value notifies the field.
unsafe fn set_field_text(app: *mut c_void, window: *mut c_void, entity: &RawEntity, text: &str) {
   const NAME: &str = "FieldState";
   let Some(tf) = FIELD_SYM.get() else {
      return;
   };
   if app.is_null() || window.is_null() {
      return;
   }
   let value = RawString {
      cap: text.len(),
      ptr: text.as_ptr(),
      len: text.len(),
   };
   let mut env = SetValueEnv {
      entity: ptr::from_ref(entity),
      value: &raw const value,
      window,
      tf: ptr::from_ref(tf),
   };
   // SAFETY: `update_entity_dyn` leases the field, calls
   // `set_value_trampoline` on this frame with `env`, which outlives the call,
   // and ends the lease before it returns.
   unsafe {
      (tf.update_entity_dyn)(
         app,
         ptr::from_ref(entity),
         NAME.as_ptr(),
         NAME.len(),
         (&raw mut env).cast::<c_void>(),
         &raw const SET_VALUE_VTBL,
      );
   }
}

/// Drops a heap-backed `SharedString` read out of a field slot.
#[expect(
   clippy::needless_pass_by_value,
   reason = "consuming `ss` prevents use after its heap payload is released"
)]
unsafe fn release_shared_string(tf: &TextFieldSymbols, ss: SharedString) {
   if ss.tag != SharedString::ARC || ss.ptr.is_null() {
      return;
   }
   if !(ss.ptr as usize).is_multiple_of(std::mem::align_of::<AtomicUsize>()) {
      log::warn!("desktop modal: misaligned Arc header, skipping release");
      return;
   }
   #[expect(clippy::cast_ptr_alignment, reason = "an `Arc` header is word aligned")]
   // SAFETY: a heap `SharedString`'s `ptr` is its `ArcInner`, whose first word
   // is the strong count, and the alignment check above established it.
   let strong = unsafe { &*ss.ptr.cast::<AtomicUsize>() };
   if strong.fetch_sub(1, Ordering::Release) == 1 {
      std::sync::atomic::fence(Ordering::Acquire);
      // `Arc<str>` is `ArcInner<str>` pointer then payload length; `SharedString`
      // stores the same `ptr`/`len` pair after its tag, but `arc_drop_slow`
      // takes `&mut Arc<str>`, so pass a contiguous `RawArcStr`.
      let mut arc = RawArcStr {
         ptr: ss.ptr,
         len: ss.len,
      };
      // SAFETY: `fetch_sub` dropped the last strong reference and the acquire
      // fence pairs with other releases; `arc_drop_slow` is `Arc<str>::drop_slow`,
      // `arc` holds a live `Arc<str>` layout for this final drop, and
      // `arc_drop_slow` frees the allocation exactly once.
      unsafe { (tf.arc_drop_slow)(&raw mut arc) };
   }
}

/// Builds a `SharedString` for a field placeholder without permanently
/// interning dynamic plugin strings.
fn placeholder_shared(text: &str) -> SharedString {
   if text.is_empty() {
      SharedString::from_static("")
   } else {
      SharedString::from_str(text)
   }
}

/// Writes `placeholder` into `entity`'s `Placeholders::Field` slots, releasing
/// any previous host-owned `SharedString` stored there.
unsafe fn write_field_placeholders(
   tf: &TextFieldSymbols,
   app: *mut c_void,
   entity: &RawEntity,
   placeholder: &str,
) {
   let Placeholders::Field(slots) = tf.layout.placeholders else {
      return;
   };
   // SAFETY: caller guarantees `app` and `entity` are live on the GPUI main
   // thread; null/sentinel field pointers are rejected before writing.
   let field = unsafe { field_ptr(app, entity) };
   if field.is_null() || field as usize == 1 {
      return;
   }
   for slot in slots {
      // SAFETY: `slot` is a decoded `Option<SharedString>` field offset in
      // `FieldState`. Its tag byte is initialized (`0xff` marks `None`); the
      // full `SharedString` payload is read only when the tag is not `0xff`.
      #[expect(
         clippy::cast_ptr_alignment,
         reason = "read_unaligned/write_unaligned handle any alignment"
      )]
      unsafe {
         let target = field.cast::<u8>().add(slot).cast::<SharedString>();
         if target.cast::<u8>().read_unaligned() != 0xff {
            let prev = target.read_unaligned();
            release_shared_string(tf, prev);
         }
         target.write_unaligned(placeholder_shared(placeholder));
      }
   }
}

/// A new single-line or multi-line `Entity<FieldState>` showing
/// `placeholder` while empty.
unsafe fn new_field_entity(
   app: *mut c_void,
   window: *mut c_void,
   multiline: bool,
   placeholder: &str,
) -> Option<RawEntity> {
   let tf = FIELD_SYM.get()?;
   if app.is_null() || window.is_null() {
      return None;
   }
   // SAFETY: invoked on the GPUI main thread inside `WindowRoot::render` with
   // valid `app` and `window` pointers.
   let ent = unsafe {
      let mut out = MaybeUninit::<RawEntity>::uninit();
      if multiline {
         (tf.cx_new_multiline)(out.as_mut_ptr(), app, window);
      } else {
         (tf.cx_new_single)(out.as_mut_ptr(), app, window);
      }
      let ent = out.assume_init();
      write_field_placeholders(tf, app, &ent, placeholder);
      ent
   };
   Some(ent)
}

unsafe fn read_field_text(app: *mut c_void, entity: &RawEntity) -> Option<String> {
   let tf = FIELD_SYM.get()?;
   // SAFETY: called on the GPUI main thread with a live `app`, and `entity`
   // is an `Entity<FieldState>` still mapped in `app`'s entity map; null or
   // sentinel `field` results are rejected before `field` is used.
   let field = unsafe { field_ptr(app, entity) };
   if field.is_null() || field as usize == 1 {
      return None;
   }
   // SAFETY: `field` is from `entity_map_get` on this live app, is used only
   // for this UI-thread call, is a live `FieldState`, and null/sentinel results
   // were rejected; `text_get` writes an initialised `SharedString`.
   let mut ss = MaybeUninit::<SharedString>::uninit();
   unsafe { (tf.text_get)(ss.as_mut_ptr(), field, app) };
   // SAFETY: `text_get` returned normally, so `ss` is initialised.
   let ss = unsafe { ss.assume_init() };

   // SAFETY: `ss` is a live `SharedString`; `decode_shared_string` returns an
   // owned copy, so `result` does not borrow `ss`.
   let result = unsafe { decode_shared_string(&ss) };

   // SAFETY: `read_field_text` owns `ss`, `ss` is not used afterward, and
   // `release_shared_string` is called once and consumes it.
   unsafe { release_shared_string(tf, ss) };

   Some(result)
}

unsafe fn decode_shared_string(ss: &SharedString) -> String {
   let tag = ss.tag;
   if tag < SharedString::STATIC {
      // SAFETY: inline bytes live at offsets `1..=tag` inside `SharedString`.
      let bytes =
         unsafe { slice::from_raw_parts(ptr::from_ref(ss).cast::<u8>().add(1), usize::from(tag)) };
      return String::from_utf8_lossy(bytes).into_owned();
   }
   if tag == SharedString::STATIC {
      if ss.ptr.is_null() || ss.len == 0 {
         return String::new();
      }
      // SAFETY: static slice `ptr..ptr + len`.
      let bytes = unsafe { slice::from_raw_parts(ss.ptr, ss.len) };
      return String::from_utf8_lossy(bytes).into_owned();
   }
   if tag == SharedString::ARC {
      if ss.ptr.is_null() || ss.len == 0 {
         return String::new();
      }
      // SAFETY: `ArcInner` has `strong: usize` (+0), `weak: usize` (+8), UTF-8
      // payload at `+0x10` for `ss.len` bytes.
      let bytes = unsafe { slice::from_raw_parts(ss.ptr.add(0x10), ss.len) };
      return String::from_utf8_lossy(bytes).into_owned();
   }
   String::new()
}

fn read_field(app: *mut c_void, which: FieldSlot) -> Option<String> {
   let ent = FIELD_ENTITIES
      .lock()
      .unwrap_or_else(PoisonError::into_inner)
      .slot(which)
      .as_ref()
      .copied()?;
   // SAFETY: called from GPUI button callback with live `app`.
   unsafe { read_field_text(app, &ent) }
}

// ---------------------------------------------------------------------------
// Workspace::render_overlays Detour & Native Modal Builder
// ---------------------------------------------------------------------------

unsafe extern "C" fn overlay_render_detour(
   sret: *mut RawVecAny,
   a1: usize,
   a2: usize,
   a3: usize,
   a4: usize,
   a5: usize,
   a6: usize,
   a7: usize,
   a8: usize,
   a9: usize,
   a10: usize,
   a11: usize,
) -> *mut RawVecAny {
   let all = [sret as usize, a1, a2, a3, a4, a5, a6, a7, a8, a9, a10, a11];
   let args = OVERLAY_ARGS.load(Ordering::Acquire);
   let window = ptr::with_exposed_provenance_mut::<c_void>(all[args - 2]);
   let cx = ptr::with_exposed_provenance_mut::<c_void>(all[args - 1]);
   let app = if cx.is_null() {
      ptr::null_mut()
   } else {
      // SAFETY: `[cx]` is `*mut gpui::App` inside `Context<Workspace>`.
      let app = unsafe { *(cx.cast::<*mut c_void>()) };
      // SAFETY: `app` is null or a live `&mut gpui::App` on the UI thread.
      unsafe { crate::mana_theme::flush_pending(app) };
      #[cfg(any(x86_desktop, target_os = "macos"))]
      // SAFETY: the context holds the live App for this UI-thread render.
      unsafe { crate::redraw::observe_app(app) };
      app
   };
   #[cfg(any(x86_desktop, target_os = "macos"))]
   // SAFETY: the workspace overlay receives the live Window on GPUI's UI thread.
   unsafe { crate::redraw::capture(crate::redraw::Target::Overlays, window) };
   let Some(orig) = ORIG_OVERLAY_RENDER.get().copied() else {
      return sret;
   };
   // SAFETY: always render Discord's own overlay stack first.
   let out = unsafe { orig(sret, a1, a2, a3, a4, a5, a6, a7, a8, a9, a10, a11) };
   WINDOW_SEEN.store(true, Ordering::Release);
   if !holds_vec(sret) {
      if !NOT_A_VEC.swap(true, Ordering::AcqRel) {
         log::warn!(
            "desktop modal: render_overlays returned no Vec<AnyElement>, skipping modals and \
             banners on such frames"
         );
      }
      return out;
   }
   gpui::with_app(app, || {
      push_modal(sret, window, cx);
      // Banners go here even while Settings is open and draws its own copy over
      // itself: this one lies right under it, and is already there the moment
      // Settings closes instead of after `SETTINGS_RECENT_MS`.
      if !sret.is_null() {
         let _ = std::panic::catch_unwind(|| {
            // SAFETY: Discord's live window and app during the workspace render.
            if let Some(notices) = unsafe { crate::notices::build(window, app) } {
               push_overlay(sret, notices);
            }
         });
      }
   });
   out
}

static NOT_A_VEC: AtomicBool = AtomicBool::new(false);

/// Whether `sret` holds a plausible `Vec<AnyElement>` header, checked before
/// anything is pushed onto it.
const fn holds_vec(sret: *const RawVecAny) -> bool {
   if sret.is_null() {
      return false;
   }
   // SAFETY: `sret` is the return slot the original render just filled, and
   // all three words are plain integers or pointers.
   let vec = unsafe { ptr::read(sret) };
   vec.len <= vec.cap && vec.cap <= 1 << 16 && (vec.cap == 0 || !vec.ptr.is_null())
}

/// Appends `div` to the overlays Discord rendered into `sret`.
fn push_overlay(sret: *mut RawVecAny, div: RawDiv) {
   let Some(msym) = MODAL_SYM.get() else {
      return;
   };
   let mut any = MaybeUninit::<RawAnyElement>::uninit();
   gpui::write_any(div, any.as_mut_ptr());
   // SAFETY: `any` was initialized by `div_into_any` and `vec_push_any` is
   // Discord's own `Vec::<AnyElement>::push`.
   unsafe {
      let mut any = any.assume_init();
      (msym.vec_push_any)(sret, &raw mut any);
   }
}

/// Whether Settings drew within [`SETTINGS_RECENT_MS`], drawing the overlays
/// over itself. Redraws once that passes, in case it closed.
fn settings_drawn_recently() -> bool {
   let at = SETTINGS_AT.load(Ordering::Acquire);
   if at == 0 || gpui::now_ms().saturating_sub(at) >= SETTINGS_RECENT_MS {
      return false;
   }
   if !RECHECK.swap(true, Ordering::AcqRel) {
      std::thread::spawn(|| {
         std::thread::sleep(std::time::Duration::from_millis(SETTINGS_RECENT_MS + 100));
         RECHECK.store(false, Ordering::Release);
         refresh_overlays();
      });
   }
   true
}

fn push_modal(sret: *mut RawVecAny, window: *mut c_void, cx: *mut c_void) {
   if !MODAL_OPEN.load(Ordering::Acquire) {
      IN_SETTINGS.store(false, Ordering::Release);
      if flush_page_work_backlog() && !cx.is_null() {
         let _ = std::panic::catch_unwind(|| {
            // SAFETY: `[cx]` is `*mut App` inside `Context<Workspace>`.
            let app = unsafe { *(cx.cast::<*mut c_void>()) };
            schedule_next_frame(window, app);
         });
      }
      return;
   }
   // ponytail: closing Settings under an open modal hides the modal until
   // Settings opens again or the modal is replaced; nothing tells this render
   // apart from one where Settings only replays its last frame.
   if IN_SETTINGS.load(Ordering::Acquire) || sret.is_null() || cx.is_null() {
      return;
   }
   // Settings rendering after this in the same frame would build the modal a
   // second time, so leave it to Settings while it was just on screen, and look
   // again once that has passed in case it closed.
   // ponytail: Settings left idle past this before a modal opens from a timer
   // still gets one frame with the modal built in both places.
   if settings_drawn_recently() {
      return;
   }

   let _ = std::panic::catch_unwind(|| {
      // SAFETY: `[cx]` is `*mut App` inside `Context<Workspace>`.
      let app = unsafe { *(cx.cast::<*mut c_void>()) };
      if let Some(scrim) = build_overlay(window, app) {
         push_overlay(sret, scrim);
         register_dismiss("sunbird-modal", window, app);
         MODAL_RENDERED.store(true, Ordering::Release);
      }
   });
}

unsafe extern "C" fn settings_layer_detour(
   sret: *mut RawAnyElement,
   layer: *mut c_void,
   window: *mut c_void,
   cx: *mut c_void,
) -> *mut RawAnyElement {
   let app = if cx.is_null() {
      ptr::null_mut()
   } else {
      // SAFETY: `[cx]` is `*mut App` inside the layer's `Context`.
      unsafe { *(cx.cast::<*mut c_void>()) }
   };
   #[cfg(any(x86_desktop, target_os = "macos"))]
   // SAFETY: the Settings layer's Window and Context belong to this UI-thread render.
   unsafe {
      crate::redraw::observe_app(app);
      crate::redraw::capture(crate::redraw::Target::Overlays, window);
   }
   let Some(orig) = ORIG_SETTINGS_LAYER.get().copied() else {
      return sret;
   };
   // SAFETY: Discord's own render first, with its own arguments.
   let out = unsafe { orig(sret, layer, window, cx) };
   SETTINGS_AT.store(gpui::now_ms().max(1), Ordering::Release);
   let modal = MODAL_OPEN.load(Ordering::Acquire);
   if !modal {
      IN_SETTINGS.store(false, Ordering::Release);
   }
   if sret.is_null() || cx.is_null() {
      return out;
   }
   if modal {
      IN_SETTINGS.store(true, Ordering::Release);
   }
   let _ = std::panic::catch_unwind(|| {
      let (scrim, notices) = gpui::with_app(app, || {
         let scrim = if modal {
            build_overlay(window, app)
         } else {
            if flush_page_work_backlog() {
               schedule_next_frame(window, app);
            }
            None
         };
         if scrim.is_some() {
            register_dismiss("sunbird-modal-over-settings", window, app);
         }
         // Settings draws over the workspace's overlays, so banners go on it too.
         // SAFETY: Discord's live window and app during the Settings render.
         let notices = unsafe { crate::notices::build(window, app) };
         (scrim, notices)
      });
      if scrim.is_none() && notices.is_none() {
         return;
      }
      if scrim.is_some() {
         MODAL_RENDERED.store(true, Ordering::Release);
      }
      let Some(mut over) = gpui::raw_div() else {
         return;
      };
      gpui::style_div(&mut over, |s| {
         s.set(s.at.position, POSITION_ABSOLUTE);
         s.lengths(&s.at.inset, gpui_px(0.0));
         s.lengths(&s.at.size, W_FULL);
      });
      // SAFETY: takes the rendered Settings `AnyElement` out of `sret`; a
      // replacement is written back below either way.
      let mut settings = unsafe { ptr::read(sret) };
      if !gpui::push_any(&mut over, &mut settings) {
         // SAFETY: puts the untouched Settings element back.
         unsafe { ptr::write(sret, settings) };
         return;
      }
      for layer in [scrim, notices].into_iter().flatten() {
         over = gpui::push_div(over, layer);
      }
      gpui::write_any(over, sret);
   });
   out
}

const WHITE_SPACE_NOWRAP: u8 = 1;
const FLEX_NOWRAP: u8 = 0;
const FLEX_WRAP: u8 = 1;
const OVERFLOW_SCROLL: u8 = 3;
const POSITION_ABSOLUTE: u8 = 1;
const DISPLAY_FLEX: u8 = 1;
const ALIGN_CENTER: u8 = 4;
const ALIGN_START: u8 = 2;

/// Lines the plugin code editor shows; it scrolls past them.
const EDITOR_ROWS: u8 = 30;
const CODE_PLACEHOLDER: &str = "// Plugin JavaScript source...";
/// Rows of a multiline setting's field.
const SETTING_ROWS: u8 = 8;

fn set_mono_font(s: &Style, font_px: f32, line_px: f32) {
   s.length(s.at.font_size, gpui_px(font_px));
   s.length(s.at.line_height, gpui_px(line_px));
   s.shared_string(s.at.font_family, SharedString::from_static(MONO_FONT));
   s.set(s.at.white_space, WHITE_SPACE_NOWRAP);
}

fn div_with_id(msym: &ModalSymbols, mut div: RawDiv, id: &str) -> RawDiv {
   let id_s = intern_str(id);
   let mut out = RawDiv::zeroed();
   // SAFETY: `Div::id` moves `div` into `out` and enables native mouse-wheel
   // scrolling via `Interactivity.element_id`.
   unsafe { (msym.div_id)(&raw mut out, &raw mut div, id_s.as_ptr(), id_s.len()) };
   out
}

/// Whether [`set_div_id`] can name a `Div`.
#[cfg(x86_desktop)]
pub fn supports_div_id() -> bool {
   MODAL_SYM.get().is_some()
}

/// Assigns a stable GPUI element ID so it can keep interaction state across frames.
#[cfg(x86_desktop)]
pub fn set_div_id(div: &mut RawDiv, id: &str) -> bool {
   let Some(symbols) = MODAL_SYM.get() else {
      return false;
   };
   *div = div_with_id(symbols, std::mem::replace(div, RawDiv::zeroed()), id);
   true
}

fn make_modal_button(
   id: &str,
   label: &str,
   variant: BtnVariant,
   size: BtnSize,
   action: ModalAction,
) -> Option<RawButton> {
   let action_id = register_modal_action(action);
   gpui::build_raw_button(
      id,
      label,
      variant,
      size,
      &raw const MODAL_BTN_VTBL,
      action_id,
   )
}

fn push_disabled_modal_button(
   parent: RawDiv,
   id: &str,
   label: &str,
   size: BtnSize,
) -> RawDiv {
   let Some(btn) = gpui::build_disabled_raw_button(id, label, BtnVariant::Secondary, size) else {
      return parent;
   };
   let Some(mut wrap) = gpui::raw_div() else {
      return gpui::push_raw_button(parent, btn);
   };
   gpui::style_div(&mut wrap, |s| s.float(s.at.opacity, 0.45));
   let wrap = gpui::push_raw_button(wrap, btn);
   gpui::push_div(parent, wrap)
}

fn push_modal_button(
   parent: RawDiv,
   id: &str,
   label: &str,
   variant: BtnVariant,
   size: BtnSize,
   action: ModalAction,
) -> RawDiv {
   let Some(btn) = make_modal_button(id, label, variant, size, action) else {
      return parent;
   };
   gpui::push_raw_button(parent, btn)
}

fn mono_span(text: &str, argb: u32) -> Option<RawDiv> {
   mono_div(gpui::str_to_any(text)?, argb)
}

/// `text` as [`crate::selectable::text`] when page code selects, plain
/// otherwise. `key` counts the texts in one region.
fn code_text(text: &str, key: &mut u64) -> Option<RawAnyElement> {
   if crate::selectable::ready() {
      *key += 1;
      crate::selectable::text(text, *key)
   } else {
      gpui::str_to_any(text)
   }
}

/// `any` in a monospace span colored `argb`.
fn mono_div(mut any: RawAnyElement, argb: u32) -> Option<RawDiv> {
   let mut d = gpui::raw_div()?;
   let hsla = argb_to_hsla(argb);
   gpui::style_div(&mut d, |s| {
      set_mono_font(s, 12.5, 18.0);
      s.hsla(s.at.text_color, hsla);
      // Prevent token spans from shrinking inside flex-row lines.
      s.float(s.at.flex_shrink, 0.0);
   });
   if !gpui::push_any(&mut d, &mut any) {
      return None;
   }
   Some(d)
}

/// A plugin's image from `url`, `width` by `height` pixels.
fn image_div(url: &str, width: u32, height: u32) -> Option<RawDiv> {
   let px = |len: u32| f32::from(u16::try_from(len).unwrap_or(u16::MAX));
   let mut image = gpui::image_any(url, px(width), px(height), 0.0)?;
   let mut wrap = gpui::raw_div()?;
   gpui::push_any(&mut wrap, &mut image).then_some(wrap)
}

/// `text` in `argb`, or without a color of its own when `None`, which takes
/// the modal's, light or dark with Discord's theme.
fn plain_text_div(text: &str, argb: Option<u32>, font_px: f32) -> Option<RawDiv> {
   plain_div(gpui::str_to_any(text)?, argb, font_px)
}

fn plain_div(mut any: RawAnyElement, argb: Option<u32>, font_px: f32) -> Option<RawDiv> {
   let mut d = gpui::raw_div()?;
   gpui::style_div(&mut d, |s| {
      s.length(s.at.font_size, gpui_px(font_px));
      s.length(s.at.line_height, gpui_px(font_px + 5.0));
      if let Some(argb) = argb {
         s.hsla(s.at.text_color, argb_to_hsla(argb));
      }
   });
   if !gpui::push_any(&mut d, &mut any) {
      return None;
   }
   Some(d)
}

/// Joins same-colored neighbors and folds whitespace into a neighbor. Every
/// span is a full GPUI `Div` rebuilt each frame, so a JSON line drops from
/// about six to three or four.
fn coalesce<'a>(tokens: impl Iterator<Item = (u32, &'a str)>) -> Vec<(u32, String)> {
   let mut spans: Vec<(u32, String)> = Vec::new();
   for (color, tok) in tokens {
      let blank = tok.trim().is_empty();
      match spans.last_mut() {
         Some((last, text)) if blank || *last == color || text.trim().is_empty() => {
            if !blank {
               *last = color;
            }
            text.push_str(tok);
         },
         _ => spans.push((color, tok.to_owned())),
      }
   }
   spans
}

/// The plain text color and the syntax palette for code, light or dark with
/// Discord's theme.
fn code_colors() -> (u32, &'static SyntaxColors) {
   let pal = crate::mana_theme::sunbird_palette();
   let syntax = if pal.bg_code.relative_luminance() > 0.35 {
      &SYNTAX_LIGHT
   } else {
      &SYNTAX_DARK
   };
   (crate::mana_theme::color_to_argb(pal.text), syntax)
}

const fn js_color(kind: Kind, syntax: &SyntaxColors, plain: u32) -> u32 {
   match kind {
      Kind::Keyword => syntax.keyword,
      Kind::String => syntax.string,
      Kind::Number => syntax.number,
      Kind::Comment => syntax.comment,
      Kind::Plain => plain,
   }
}

/// The rounded, scrolling box code sections draw in.
fn code_frame(msym: &ModalSymbols, box_id: &str, monospace: bool) -> Option<RawDiv> {
   let pal = crate::mana_theme::sunbird_palette();
   let mut box_div = gpui::v_stack(1.0)?;
   box_div = div_with_id(msym, box_div, box_id);
   gpui::style_div(&mut box_div, |s| {
      s.solid_background(crate::mana_theme::color_to_hsla(pal.bg_code, Some(1.0)));
      s.lengths(&s.at.border_widths, gpui_px(1.0));
      s.lengths(&s.at.corner_radii, gpui_px(8.0));
      s.lengths(&s.at.padding, gpui_px(12.0));
      s.length(s.at.size[0], W_FULL);
      s.hsla(
         s.at.border_color,
         crate::mana_theme::color_to_hsla(pal.border, Some(0.35)),
      );
      s.set(s.at.overflow_x, OVERFLOW_SCROLL);
      // A vertical wheel scrolls the page, not the code sideways.
      if let Some(restrict) = s.at.restrict_scroll {
         s.set(restrict, 1);
      }
      // Lines keep their own width instead of stretching to the box's, so a
      // long one leaves the box something to scroll.
      s.set(s.at.align_items, ALIGN_START);
      if monospace {
         set_mono_font(s, 12.5, 18.0);
      }
   });
   Some(box_div)
}

fn build_code_box(
   msym: &ModalSymbols,
   box_id: &str,
   text: &str,
   monospace: bool,
   do_highlight: bool,
) -> Option<RawDiv> {
   let (plain, syntax) = code_colors();
   let mut box_div = code_frame(msym, box_id, monospace)?;
   let mut key = 0;
   let span = |text: &str, argb: u32, key: &mut u64| mono_div(code_text(text, key)?, argb);

   let is_json = do_highlight && highlight::looks_like_json(text);
   for (idx, line) in text.split('\n').enumerate() {
      let line = line.strip_suffix('\r').unwrap_or(line);
      if line.is_empty() {
         if let Some(sp) = span(" ", plain, &mut key) {
            box_div = gpui::push_div(box_div, sp);
         }
         continue;
      }
      if do_highlight && idx < MAX_HIGHLIGHT_LINES {
         let Some(mut row) = gpui::h_row(0.0, false) else {
            continue;
         };
         gpui::style_div(&mut row, |s| {
            s.set(s.at.white_space, WHITE_SPACE_NOWRAP);
            s.set(s.at.flex_wrap, FLEX_NOWRAP);
         });
         let spans = if is_json {
            coalesce(highlight::json(line).into_iter().map(|(kind, tok)| {
               let color = match kind {
                  JsonKind::Key => syntax.key,
                  JsonKind::String => syntax.string,
                  JsonKind::Number => syntax.number,
                  JsonKind::Bool => syntax.bool_,
                  JsonKind::Null => syntax.null,
                  JsonKind::Punctuation => syntax.punct,
                  JsonKind::Plain => plain,
               };
               (color, tok)
            }))
         } else {
            coalesce(
               highlight::js(line)
                  .into_iter()
                  .map(|(kind, tok)| (js_color(kind, syntax, plain), tok)),
            )
         };
         for (color, text) in &spans {
            if let Some(span) = span(text, *color, &mut key) {
               row = gpui::push_div(row, span);
            }
         }
         box_div = gpui::push_div(box_div, row);
      } else if monospace {
         if let Some(span) = span(line, plain, &mut key) {
            box_div = gpui::push_div(box_div, span);
         }
      } else if let Some(div) =
         code_text(line, &mut key).and_then(|any| plain_div(any, Some(plain), 13.0))
      {
         box_div = gpui::push_div(box_div, div);
      }
   }
   Some(box_div)
}

fn push_code_box(mut parent: RawDiv, code: RawDiv, id: &str, page: u64, key: u64) -> RawDiv {
   if crate::selectable::ready() {
      let mut region = crate::selectable::code_box(code, id, page, key);
      gpui::push_any(&mut parent, &mut region);
      parent
   } else {
      gpui::push_div(parent, code)
   }
}

/// What a tab stands for in drawn code, which has no tab stops.
const TAB: &str = "    ";

/// Code split into lines of JavaScript tokens, once, since a preview draws
/// anew every frame and tokenizing the whole plugin each time slows it.
#[derive(Clone, Debug, PartialEq, Eq)]
struct CodeLines {
   /// Each line as written, for placing the caret.
   text:   Vec<String>,
   /// Each line's tokens, tabs drawn as [`TAB`], neighbors of a kind joined.
   tokens: Vec<Vec<(Kind, String)>>,
}

impl CodeLines {
   /// The whole text is tokenized at once, so a comment or template string
   /// spanning lines keeps its color.
   fn of(code: &str) -> Self {
      let code = code.replace("\r\n", "\n");
      let mut tokens: Vec<Vec<(Kind, String)>> = vec![Vec::new()];
      for (kind, token) in highlight::js(&code) {
         for (idx, piece) in token.split('\n').enumerate() {
            if idx > 0 {
               tokens.push(Vec::new());
            }
            let Some(line) = tokens.last_mut().filter(|_| !piece.is_empty()) else {
               continue;
            };
            let piece = piece.replace('\t', TAB);
            match line.last_mut() {
               Some((last, text)) if *last == kind => text.push_str(&piece),
               _ => line.push((kind, piece)),
            }
         }
      }
      Self {
         text: code.split('\n').map(str::to_owned).collect(),
         tokens,
      }
   }
}

/// Where a caret under `column` of `line` goes, counting tabs as [`TAB`].
fn caret_indent(line: &str, column: usize) -> usize {
   line
      .chars()
      .take(column.saturating_sub(1))
      .map(|c| if c == '\t' { TAB.len() } else { 1 })
      .sum()
}

/// Plugin `code` numbered from line `first` and colored as JavaScript, with a
/// caret under `caret`'s line and column.
fn numbered_code_box(
   msym: &ModalSymbols,
   box_id: &str,
   first: usize,
   code: &CodeLines,
   caret: Option<(usize, usize)>,
) -> Option<RawDiv> {
   let (plain, syntax) = code_colors();
   let mut box_div = code_frame(msym, box_id, true)?;
   let width = (first + code.tokens.len()).saturating_sub(1).to_string().len();
   for (idx, spans) in code.tokens.iter().enumerate() {
      let number = first + idx;
      let failing = caret.filter(|&(line, _)| line == number);
      let Some(mut row) = gpui::h_row(0.0, false) else {
         continue;
      };
      gpui::style_div(&mut row, |s| {
         s.set(s.at.white_space, WHITE_SPACE_NOWRAP);
         s.set(s.at.flex_wrap, FLEX_NOWRAP);
      });
      let gutter_color = if failing.is_some() {
         col_error()
      } else {
         col_muted()
      };
      if let Some(gutter) = mono_span(&format!("{number:>width$}  "), gutter_color) {
         row = gpui::push_div(row, gutter);
      }
      if idx < MAX_HIGHLIGHT_LINES {
         for (kind, text) in spans {
            if let Some(span) = mono_span(text, js_color(*kind, syntax, plain)) {
               row = gpui::push_div(row, span);
            }
         }
      } else {
         let text: String = spans.iter().map(|(_, text)| text.as_str()).collect();
         if let Some(span) = mono_span(&text, plain) {
            row = gpui::push_div(row, span);
         }
      }
      box_div = gpui::push_div(box_div, row);
      if let Some((_, column)) = failing {
         let line = code.text.get(idx).map_or("", String::as_str);
         let pad = width + 2 + caret_indent(line, column);
         if let Some(mark) = mono_span(&format!("{:pad$}^", ""), col_error()) {
            box_div = gpui::push_div(box_div, mark);
         }
      }
   }
   Some(box_div)
}

#[expect(clippy::too_many_lines, reason = "one arm per section kind")]
#[expect(
   clippy::too_many_arguments,
   reason = "page render helper threading frame snapshot state and action scope"
)]
fn build_page_body(
   msym: &ModalSymbols,
   spec: &PageModalSpec,
   page: u64,
   field_gen: u64,
   interactive: bool,
   action_scope: &PageActionScope,
   window: *mut c_void,
   app: *mut c_void,
) -> Option<RawDiv> {
   let mut body = gpui::v_stack(14.0)?;
   gpui::style_div(&mut body, |s| s.length(s.at.size[0], W_FULL));
   for (sec_idx, section) in spec.sections.iter().enumerate() {
      match section {
         ModalSection::Buttons { title, buttons } => {
            let mut block = titled_block(8.0, None, title.as_deref())?;
            let mut row = gpui::h_row(8.0, false)?;
            gpui::style_div(&mut row, |s| s.set(s.at.flex_wrap, FLEX_WRAP));
            for (btn_idx, b) in buttons.iter().enumerate() {
               let btn_id = format!("sunbird-modal-btn-{sec_idx}-{btn_idx}");
               if b.disabled {
                  row = push_disabled_modal_button(row, &btn_id, &b.label, BtnSize::Small);
               } else {
                  row = push_modal_button(
                     row,
                     &btn_id,
                     &b.label,
                     if b.danger {
                        BtnVariant::Critical
                     } else if b.primary {
                        BtnVariant::Primary
                     } else {
                        BtnVariant::Secondary
                     },
                     BtnSize::Small,
                     ModalAction::PageButton(action_scope.clone(), Arc::clone(&b.on_press)),
                  );
               }
            }
            block = gpui::push_div(block, row);
            body = gpui::push_div(body, block);
         },
         ModalSection::Footer(_) => {},
         ModalSection::Text { title, text } => {
            let mut block = titled_block(6.0, None, title.as_deref())?;
            for line in text.lines() {
               if let Some(d) = plain_text_div(line, None, 13.5) {
                  block = gpui::push_div(block, d);
               }
            }
            body = gpui::push_div(body, block);
         },
         ModalSection::Notice {
            title,
            text,
            danger,
         } => {
            let mut block = gpui::v_stack(6.0)?;
            let pal = crate::mana_theme::sunbird_palette();
            gpui::style_div(&mut block, |s| {
               s.length(s.at.size[0], W_FULL);
               s.lengths(&s.at.padding, gpui_px(12.0));
               s.lengths(&s.at.corner_radii, gpui_px(8.0));
               s.lengths(&s.at.border_widths, gpui_px(1.0));
               if *danger {
                  s.solid_background(crate::mana_theme::color_to_hsla(pal.danger, Some(0.10)));
                  s.hsla(
                     s.at.border_color,
                     crate::mana_theme::color_to_hsla(pal.danger, Some(0.42)),
                  );
               } else {
                  s.solid_background(crate::mana_theme::color_to_hsla(pal.text, Some(0.03)));
                  s.hsla(
                     s.at.border_color,
                     crate::mana_theme::color_to_hsla(pal.border, Some(0.24)),
                  );
               }
            });
            let title_color = danger.then_some(crate::mana_theme::color_to_argb(pal.danger));
            if !title.is_empty()
               && let Some(heading) = plain_text_div(title, title_color, 14.0)
            {
               block = gpui::push_div(block, heading);
            }
            for line in text.lines() {
               if let Some(paragraph) = plain_text_div(line, None, 13.5) {
                  block = gpui::push_div(block, paragraph);
               }
            }
            body = gpui::push_div(body, block);
         },
         ModalSection::Code {
            title,
            text,
            monospace,
            highlight,
         } => {
            let mut block = titled_block(6.0, None, title.as_deref())?;
            let id = format!("sunbird-code-{sec_idx}");
            if let Some(code_box) = build_code_box(msym, &id, text, *monospace, *highlight) {
               block = push_code_box(block, code_box, &id, page, sec_idx as u64);
            }
            body = gpui::push_div(body, block);
         },
         ModalSection::Switch {
            id,
            label,
            description,
            checked,
            on_toggle,
         } => {
            let action = register_modal_action(ModalAction::Switch(
               action_scope.clone(),
               Arc::clone(on_toggle),
            ));
            if let Some(row) = gpui::build_raw_switch(
               id,
               label,
               description.as_deref(),
               *checked,
               &raw const MODAL_SWITCH_VTBL,
               action,
            ) {
               body = gpui::push_div(body, row);
            }
         },
         ModalSection::Select {
            id,
            label,
            description,
            chosen,
            open,
            checks,
            custom_toggle,
            toggle_token: _,
            toggle,
            options,
         } => {
            let mut block = titled_block(6.0, Some(label), description.as_deref())?;
            // Discord's own single select, where this build has one and the
            // section does not require custom toggle/open handling.
            if !checks && !custom_toggle && gpui::supports_push_any() {
               let labels: Vec<&str> = options.iter().map(|(label, ..)| label.as_str()).collect();
               let picked = options.iter().position(|(_, chosen, _)| *chosen);
               let presses = options.iter().map(|(.., press)| Arc::clone(press)).collect();
               let action =
                  register_modal_action(ModalAction::Select(action_scope.clone(), presses));
               if let Some(mut select) =
                  gpui::native_select(id, &labels, picked, &raw const MODAL_SELECT_VTBL, action)
                  && gpui::push_any(&mut block, &mut select)
               {
                  body = gpui::push_div(body, block);
                  continue;
               }
            }
            let labels: Vec<(&str, bool)> = options
               .iter()
               .map(|(label, chosen, _)| (label.as_str(), *chosen))
               .collect();
            let pressable = |mut div: RawDiv, at: Option<usize>| {
               let press = at.map_or(toggle, |at| &options[at].2);
               let action = register_modal_action(ModalAction::PageButton(
                  action_scope.clone(),
                  Arc::clone(press),
               ));
               gpui::pointing(&mut div);
               if !listen_mouse_down(&mut div, (action + 1) as *mut u8, &MODAL_PRESS_VTBL)
                  && !SELECT_UNPRESSABLE.swap(true, Ordering::Relaxed)
               {
                  log::warn!("desktop modal: no mouse-down listener, selects can't be pressed");
               }
               div
            };
            if let Some((picker, menu)) = gpui::dropdown(chosen, *open, &labels, *checks, pressable)
            {
               block = gpui::push_div(block, picker);
               if let Some(menu) = menu {
                  block = gpui::push_div(block, menu);
               }
            }
            body = gpui::push_div(body, block);
         },
         ModalSection::Field {
            id,
            label,
            description,
            initial,
            placeholder,
            multiline,
            on_change,
         } => {
            let field = PageFieldSpec {
               id,
               initial,
               placeholder: placeholder.as_deref().unwrap_or(""),
               multiline: *multiline,
               field_gen,
               interactive,
               page_binding: action_scope.page,
               on_change: on_change.as_ref(),
            };
            let block = field_block(window, app, label, description.as_deref(), &field)?;
            body = gpui::push_div(body, block);
         },
         ModalSection::Pills(pills) => {
            if !pills.is_empty() {
               let mut row = gpui::h_row(6.0, false)?;
               gpui::style_div(&mut row, |s| {
                  s.length(s.at.size[0], W_FULL);
                  s.set(s.at.flex_wrap, FLEX_WRAP);
               });
               let pal = crate::mana_theme::sunbird_palette();
               for (label, color) in pills {
                  let Some(mut badge) = gpui::h_row(0.0, false) else {
                     continue;
                  };
                  let (bg, border, fg) = color.map_or_else(
                     || {
                        (
                           crate::mana_theme::color_to_hsla(pal.bg_code, Some(1.0)),
                           crate::mana_theme::color_to_hsla(pal.border, Some(0.45)),
                           None,
                        )
                     },
                     |argb| {
                        let [h, sat, l, _] = argb_to_hsla(argb);
                        ([h, sat, l, 0.16], [h, sat, l, 0.45], Some(argb))
                     },
                  );
                  gpui::style_div(&mut badge, |s| {
                     s.solid_background(bg);
                     s.lengths(&s.at.border_widths, gpui_px(1.0));
                     s.hsla(s.at.border_color, border);
                     s.lengths(&s.at.corner_radii, gpui_px(999.0));
                     let [top, right, bottom, left] = s.at.padding;
                     s.length(top, gpui_px(3.0));
                     s.length(bottom, gpui_px(3.0));
                     s.length(left, gpui_px(9.0));
                     s.length(right, gpui_px(9.0));
                  });
                  if let Some(text_div) = plain_text_div(label, fg, 11.5) {
                     badge = gpui::push_div(badge, text_div);
                     row = gpui::push_div(row, badge);
                  }
               }
               body = gpui::push_div(body, row);
            }
         },
         ModalSection::Tree {
            page,
            root,
            on_event,
         } => {
            let tree = Tree {
               msym,
               page: *page,
               field_gen,
               interactive,
               action_scope,
               on_event,
               window,
               app,
            };
            if let Some(div) = tree.build(root) {
               body = gpui::push_div(body, div);
            }
         },
      }
   }
   Some(body)
}

/// What drawing a wasm page's tree needs at every node.
struct Tree<'a> {
   msym:         &'a ModalSymbols,
   page:         u64,
   field_gen:    u64,
   interactive:  bool,
   action_scope: &'a PageActionScope,
   on_event:     &'a Arc<dyn Fn(PageEvent) + Send + Sync>,
   window:       *mut c_void,
   app:          *mut c_void,
}

impl Tree<'_> {
   fn id(&self, node: &PageNode) -> String {
      format!("sunbird-tree-{}-{}", self.page, node.key)
   }

   fn children(&self, mut div: RawDiv, node: &PageNode) -> RawDiv {
      for child in &node.children {
         if let Some(drawn) = self.build(child) {
            div = gpui::push_div(div, drawn);
         }
      }
      div
   }

   fn build(&self, node: &PageNode) -> Option<RawDiv> {
      match &node.kind {
         PageKind::Row { gap, align, wrap } => {
            let mut row = gpui::h_row(gap.px(), false)?;
            gpui::style_div(&mut row, |s| {
               s.set(s.at.align_items, align_items(*align));
               s.set(s.at.flex_wrap, if *wrap { FLEX_WRAP } else { FLEX_NOWRAP });
            });
            Some(self.children(row, node))
         },
         PageKind::Column { gap, align } => {
            let mut column = gpui::v_stack(gap.px())?;
            gpui::style_div(&mut column, |s| {
               s.length(s.at.size[0], W_FULL);
               s.set(s.at.align_items, align_items(*align));
            });
            Some(self.children(column, node))
         },
         PageKind::Scroll {
            max_height,
            columns,
         } => {
            let mut scroll = gpui::v_stack(8.0)?;
            gpui::style_div(&mut scroll, |s| {
               s.length(s.at.size[0], W_FULL);
               if let Some(height) = max_height {
                  let height = f32::from(u16::try_from(*height).unwrap_or(u16::MAX));
                  s.length(s.at.max_size[1], gpui_px(height));
                  s.set(s.at.overflow_y, OVERFLOW_SCROLL);
               }
            });
            if max_height.is_some() {
               scroll = div_with_id(self.msym, scroll, &self.id(node));
            }
            if *columns <= 1 {
               return Some(self.children(scroll, node));
            }
            for chunk in node.children.chunks(usize::from(*columns)) {
               let mut row = gpui::h_row(8.0, false)?;
               for child in chunk {
                  if let Some(drawn) = self.build(child) {
                     row = gpui::push_div(row, drawn);
                  }
               }
               scroll = gpui::push_div(scroll, row);
            }
            Some(scroll)
         },
         PageKind::Text { text, style, color } => self.text(node, text, *style, *color),
         PageKind::Button {
            label,
            style,
            active,
            disabled,
            ..
         } => self.button(node, label, *style, *active, *disabled),
         PageKind::Input {
            text,
            placeholder,
            multiline,
            ..
         } => self.input(node, text, placeholder, *multiline),
         PageKind::Toggle { label, on } => {
            let on_event = Arc::clone(self.on_event);
            let key = node.key;
            let action = register_modal_action(ModalAction::Switch(
               self.action_scope.clone(),
               Arc::new(move |on| {
                  on_event(PageEvent::Toggled(key, on));
               }),
            ));
            gpui::build_raw_switch(
               &self.id(node),
               label,
               None,
               *on,
               &raw const MODAL_SWITCH_VTBL,
               action,
            )
         },
         PageKind::Icon(icon @ (IconSpec::Svg(_) | IconSpec::Mana(_))) => {
            let path = crate::icons::path(icon)?;
            let mut icon = gpui::svg_any(path, gpui_px(20.0), argb_to_hsla(col_muted()))?;
            let mut wrap = gpui::raw_div()?;
            gpui::push_any(&mut wrap, &mut icon).then_some(wrap)
         },
         PageKind::Divider => {
            let mut line = gpui::raw_div()?;
            let pal = crate::mana_theme::sunbird_palette();
            gpui::style_div(&mut line, |s| {
               s.length(s.at.size[0], W_FULL);
               s.length(s.at.size[1], gpui_px(1.0));
               s.solid_background(crate::mana_theme::color_to_hsla(pal.bg_code, Some(1.0)));
            });
            Some(line)
         },
         PageKind::Icon(IconSpec::Url(url)) => image_div(url, 20, 20),
         PageKind::Image { url, width, height } => image_div(url, *width, *height),
      }
   }

   fn button(
      &self,
      node: &PageNode,
      label: &str,
      style: ButtonStyle,
      active: bool,
      disabled: bool,
   ) -> Option<RawDiv> {
      let variant = match style {
         ButtonStyle::Danger => BtnVariant::Critical,
         ButtonStyle::Primary => BtnVariant::Primary,
         _ if active => BtnVariant::Primary,
         _ => BtnVariant::Secondary,
      };
      let key = node.key;
      let on_event = Arc::clone(self.on_event);
      let action = ModalAction::PageButton(
         self.action_scope.clone(),
         Arc::new(move || {
            if !disabled {
               on_event(PageEvent::Pressed(key));
            }
         }),
      );
      let wrap = gpui::raw_div()?;
      if disabled {
         Some(push_disabled_modal_button(wrap, &self.id(node), label, BtnSize::Small))
      } else {
         Some(push_modal_button(wrap, &self.id(node), label, variant, BtnSize::Small, action))
      }
   }

   fn input(
      &self,
      node: &PageNode,
      text: &str,
      placeholder: &str,
      multiline: bool,
   ) -> Option<RawDiv> {
      let on_event = Arc::clone(self.on_event);
      let key = node.key;
      let on_change: Arc<dyn Fn(String) + Send + Sync> =
         Arc::new(move |text| on_event(PageEvent::Typed(key, text)));
      let id = self.id(node);
      let field = PageFieldSpec {
         id: &id,
         initial: text,
         // A GPUI field keeps its placeholder as a static `SharedString`.
         placeholder: gpui::intern_str(placeholder),
         multiline,
         field_gen: self.field_gen,
         interactive: self.interactive,
         page_binding: self.action_scope.page,
         on_change: Some(&on_change),
      };
      // SAFETY: called while the overlay renders on the GPUI main thread,
      // with that frame's live `window` and `app`.
      let mut element = unsafe { page_field(self.window, self.app, &field) }?;
      let mut wrap = gpui::raw_div()?;
      gpui::style_div(&mut wrap, |s| s.length(s.at.size[0], W_FULL));
      gpui::push_any(&mut wrap, &mut element).then_some(wrap)
   }

   fn text(
      &self,
      node: &PageNode,
      text: &str,
      style: TextStyle,
      color: Option<u32>,
   ) -> Option<RawDiv> {
      let argb = color.map(|rgb| 0xFF00_0000 | rgb);
      let (font_px, argb) = match style {
         TextStyle::Code { highlight } => {
            let id = self.id(node);
            let code = build_code_box(self.msym, &id, text, true, highlight)?;
            let mut outer = gpui::v_stack(0.0)?;
            gpui::style_div(&mut outer, |s| s.length(s.at.size[0], W_FULL));
            return Some(push_code_box(outer, code, &id, self.page, u64::from(node.key)));
         },
         TextStyle::Heading => (17.0, argb),
         TextStyle::Label => (12.0, argb.or_else(|| Some(col_muted()))),
         TextStyle::Muted => (13.5, argb.or_else(|| Some(col_muted()))),
         TextStyle::Body => (13.5, argb),
      };
      let mut block = gpui::v_stack(2.0)?;
      for line in text.lines() {
         block = gpui::push_div(block, plain_text_div(line, argb, font_px)?);
      }
      Some(block)
   }
}

/// GPUI's `AlignItems`, as `StyleRefinement` stores it.
const fn align_items(align: Align) -> u8 {
   match align {
      Align::Start => 2,
      Align::End => 3,
      Align::Center => ALIGN_CENTER,
      Align::Stretch => 6,
   }
}

/// What [`page_field`] draws and reports to.
struct PageFieldSpec<'a> {
   id:           &'a str,
   initial:      &'a str,
   placeholder:  &'a str,
   multiline:    bool,
   field_gen:    u64,
   interactive:  bool,
   page_binding: Option<(u64, u64)>,
   on_change:    Option<&'a Arc<dyn Fn(String) + Send + Sync>>,
}

/// A column `gap` apart headed by `label` and a muted `description`, the
/// description only when not empty.
fn titled_block(gap: f32, label: Option<&str>, description: Option<&str>) -> Option<RawDiv> {
   let mut block = gpui::v_stack(gap)?;
   if let Some(hdr) = label.and_then(|label| plain_text_div(label, None, 14.0)) {
      block = gpui::push_div(block, hdr);
   }
   if let Some(desc) = description.filter(|desc| !desc.is_empty())
      && let Some(line) = plain_text_div(desc, Some(col_muted()), 12.0)
   {
      block = gpui::push_div(block, line);
   }
   Some(block)
}

/// A [`ModalSection::Field`]: its label, description, and text box.
fn field_block(
   window: *mut c_void,
   app: *mut c_void,
   label: &str,
   description: Option<&str>,
   field: &PageFieldSpec<'_>,
) -> Option<RawDiv> {
   let mut block = titled_block(6.0, Some(label), description)?;
   // SAFETY: called while the overlay renders on the GPUI main thread, with
   // that frame's live `window` and `app`.
   if let Some(mut element) = unsafe { page_field(window, app, field) } {
      let mut wrap = gpui::raw_div()?;
      gpui::style_div(&mut wrap, |s| s.length(s.at.size[0], W_FULL));
      if gpui::push_any(&mut wrap, &mut element) {
         block = gpui::push_div(block, wrap);
      }
   }
   Some(block)
}

/// Section `id`'s text box: made and filled with `initial` the first time,
/// filled again after [`refill_page_fields`], and its text handed to
/// `on_change` whenever it differs from the last frame's.
unsafe fn page_field(
   window: *mut c_void,
   app: *mut c_void,
   spec: &PageFieldSpec<'_>,
) -> Option<RawAnyElement> {
   let PageFieldSpec {
      id,
      initial,
      placeholder,
      multiline,
      field_gen,
      interactive,
      page_binding,
      on_change,
   } = *spec;
   let tf = FIELD_SYM.get()?;
   ensure_page_field(app, window, id, multiline, placeholder, Some(field_gen))?;

   let (entity, refill) = {
      let mut pf = PAGE_FIELDS.lock().unwrap_or_else(PoisonError::into_inner);
      let Some(FieldEntry::Live(field)) = pf.entries.get_mut(id) else {
         return None;
      };
      let refill = std::mem::replace(&mut field.refill, PendingRefill::None);
      let entity = field.entity;
      drop(pf);
      (entity, refill)
   };

   // SAFETY: `app` is live and the field's entity is not leased mid-render.
   let state = unsafe { field_ptr(app, &entity) };
   'sync: {
      let (target, suppress_change) = match refill {
         PendingRefill::None => (None, false),
         PendingRefill::FromSpec => (Some(initial.to_owned()), true),
         PendingRefill::Value(value) => (Some(value), true),
         PendingRefill::CarryDraft(value) => (Some(value), false),
      };
      if let Some(target) = target {
         // SAFETY: the render's live `app` and `window`, with `PAGE_FIELDS`
         // released above.
         unsafe { set_field_text(app, window, &entity, &target) };
         let mut pf = PAGE_FIELDS.lock().unwrap_or_else(PoisonError::into_inner);
         if let Some(FieldEntry::Live(field)) = pf.entries.get_mut(id) {
            if suppress_change {
               field.written = Some(target);
               field.carried_draft = None;
            } else {
               field.written = None;
               field.carried_draft = Some(target);
            }
         }
         drop(pf);
         break 'sync;
      }

      if !interactive {
         break 'sync;
      }

      // SAFETY: `state` is the live `FieldState` behind `entity`, if any.
      if unsafe { field_has_pending(tf, state) } {
         break 'sync;
      }

      // SAFETY: as above.
      let Some(text) = (unsafe { read_field_text(app, &entity) }) else {
         log::warn!("page field {id}: native text read failed");
         break 'sync;
      };

      if dispatch_live_field_change(page_binding, id, text, on_change) {
         schedule_next_frame(window, app);
      }
   }

   // SAFETY: `entity` is a live `Entity<FieldState>` mapped in this GPUI app,
   // and `multiline` matches the field's section shape.
   Some(unsafe { field_element(tf, entity, multiline.then_some(SETTING_ROWS), placeholder) })
}

/// A hosted `TextArea` `rows` lines tall, or a `TextInput` without `rows`,
/// for `entity`. Builds from 2383 keep `placeholder` in the element rather
/// than the field.
unsafe fn field_element(
   tf: &TextFieldSymbols,
   entity: RawEntity,
   rows: Option<u8>,
   placeholder: &str,
) -> RawAnyElement {
   let mut any = MaybeUninit::<RawAnyElement>::uninit();
   if let Some(lines) = rows {
      let mut ta = RawTextArea::zeroed();
      // SAFETY: `entity` is a live handle and `ta` is a zeroed local the
      // constructor writes an initialised `RawTextArea` into.
      unsafe { (tf.text_area_new)(&raw mut ta, &raw const entity) };
      if let Some(rows) = tf.layout.text_area_rows {
         ta.put(rows, [1u8, lines]);
         ta.put(rows + 2, [1u8, lines]);
      }
      // The constructor leaves the slot `None`, so nothing is dropped.
      if let Placeholders::Elements { text_area, .. } = tf.layout.placeholders {
         ta.put(text_area, placeholder_shared(placeholder));
      }
      // SAFETY: constructor initialized `ta`; `text_area_into_any` initializes
      // all of `any` before it is read.
      unsafe { (tf.text_area_into_any)(any.as_mut_ptr(), &raw mut ta) };
   } else {
      let mut ti = RawTextInput::zeroed();
      // SAFETY: `entity` is a live handle and `ti` is a zeroed local the
      // constructor writes an initialised `RawTextInput` into.
      unsafe { (tf.text_input_new)(&raw mut ti, &raw const entity) };
      if let Placeholders::Elements { text_input, .. } = tf.layout.placeholders {
         ti.put(text_input, placeholder_shared(placeholder));
      }
      // SAFETY: constructor initialized `ti`; `text_input_into_any` initializes
      // all of `any` before it is read.
      unsafe { (tf.text_input_into_any)(any.as_mut_ptr(), &raw mut ti) };
   }
   // SAFETY: the matching `*_into_any` call initialized all of `any` before it
   // is read; whichever branch ran wrote a `RawAnyElement`.
   unsafe { any.assume_init() }
}

enum FooterItem {
   Button(Box<RawButton>),
   DisabledDiv(Box<RawDiv>),
}

#[expect(
   clippy::too_many_lines,
   reason = "assembles the single active native Mana Modal and scrim overlay"
)]
fn build_overlay(window: *mut c_void, app: *mut c_void) -> Option<RawDiv> {
   let backlog_pending = flush_page_work_backlog();
   let Some(msym) = MODAL_SYM.get() else {
      if backlog_pending {
         schedule_next_frame(window, app);
      }
      return None;
   };

   let Some(RenderFrame {
      snapshot: modal_snapshot,
      progress,
      animating,
      interactive,
      instance_id,
      snapshot_epoch,
      page_binding,
      dismiss_target,
      field_gen,
   }) = active_modal().render_frame(Instant::now())
   else {
      if backlog_pending {
         schedule_next_frame(window, app);
      }
      return None;
   };
   if animating || backlog_pending {
      schedule_next_frame(window, app);
   }

   MODAL_ACTIONS
      .lock()
      .unwrap_or_else(PoisonError::into_inner)
      .clear();
   if interactive
      && HAS_SUPERSEDED_CALLBACKS.load(Ordering::SeqCst)
      && SUPERSEDED_PRUNE_QUEUED
         .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
         .is_ok()
   {
      let queued = page_work(move || {
         struct ClearPruneQueued;
         impl Drop for ClearPruneQueued {
            fn drop(&mut self) {
               SUPERSEDED_PRUNE_QUEUED.store(false, Ordering::SeqCst);
            }
         }
         let guard = ClearPruneQueued;
         let ran = crate::js::ui::prune_superseded_page_callbacks(snapshot_epoch);
         drop(guard);
         if ran && HAS_SUPERSEDED_CALLBACKS.load(Ordering::SeqCst) {
            refresh_overlays();
         }
      });
      if !queued {
         SUPERSEDED_PRUNE_QUEUED.store(false, Ordering::SeqCst);
      }
   }
   let append = |div: &mut RawDiv, child: RawDiv| {
      *div = gpui::push_div(std::mem::replace(div, RawDiv::zeroed()), child);
   };
   let footer_button = |id: &str, label: &str, variant: BtnVariant, action: ModalAction| {
      make_modal_button(id, label, variant, BtnSize::Medium, action)
         .map(|btn| FooterItem::Button(Box::new(btn)))
   };
   let disabled_footer_button = |id: &str, label: &str| {
      let btn = gpui::build_disabled_raw_button(id, label, BtnVariant::Secondary, BtnSize::Medium)?;
      let Some(mut wrap) = gpui::raw_div() else {
         return Some(FooterItem::Button(Box::new(btn)));
      };
      gpui::style_div(&mut wrap, |s| s.float(s.at.opacity, 0.45));
      let wrap = gpui::push_raw_button(wrap, btn);
      Some(FooterItem::DisabledDiv(Box::new(wrap)))
   };

   let (title, subtitle, size_code, body_opt, footer_buttons): (
      String,
      Option<String>,
      u8,
      Option<RawDiv>,
      Vec<FooterItem>,
   ) = match modal_snapshot {
      Snapshot::Page(spec) => {
         let action_scope = PageActionScope {
            page:   page_binding,
            fields: Arc::new(collect_page_fields(&spec)),
         };
         let body = build_page_body(
            msym,
            &spec,
            instance_id,
            field_gen,
            interactive,
            &action_scope,
            window,
            app,
         );
         let buttons = spec.sections.iter().filter_map(|section| {
            match section {
               ModalSection::Footer(buttons) => Some(buttons),
               _ => None,
            }
         });
         let buttons = buttons.flatten().collect::<Vec<_>>();
         // A page with a main action closes on Cancel left of it, as Discord's
         // own dialogs do; others close on Close, rightmost.
         let dialog = buttons.iter().any(|button| button.primary);
         let mut footer = Vec::new();
         if dialog {
            footer.extend(footer_button(
               "sunbird-modal-close",
               "Cancel",
               BtnVariant::Secondary,
               ModalAction::Close(dismiss_target),
            ));
         }
         for (index, button) in buttons.into_iter().enumerate() {
            let btn_id = format!("sunbird-page-footer-{index}");
            if button.disabled {
               footer.extend(disabled_footer_button(&btn_id, &button.label));
            } else {
               let variant = if button.danger {
                  BtnVariant::Critical
               } else if button.primary {
                  BtnVariant::Primary
               } else {
                  BtnVariant::Secondary
               };
               footer.extend(footer_button(
                  &btn_id,
                  &button.label,
                  variant,
                  ModalAction::PageButton(action_scope.clone(), Arc::clone(&button.on_press)),
               ));
            }
         }
         if !dialog {
            footer.extend(footer_button(
               "sunbird-modal-close",
               "Close",
               BtnVariant::Secondary,
               ModalAction::Close(dismiss_target),
            ));
         }
         (spec.title, None, 3, body, footer)
      },
      Snapshot::Choice(spec) => {
         let choice_scope = PageActionScope::empty(None);
         // A dialog's options are its footer buttons, the first one rightmost
         // like Discord's own confirms. A picker keeps its list in the body.
         // Either closes from the header's X.
         let dialog = spec
            .sections
            .iter()
            .any(|section| matches!(section, ModalSection::Text { .. }));
         let mut sections = Vec::with_capacity(spec.sections.len());
         let mut footer = Vec::new();
         for section in spec.sections {
            match section {
               ModalSection::Buttons { buttons, .. } if dialog => {
                  for (index, button) in buttons.into_iter().enumerate().rev() {
                     let variant = if button.danger {
                        BtnVariant::Critical
                     } else if index == 0 {
                        BtnVariant::Primary
                     } else {
                        BtnVariant::Secondary
                     };
                     footer.extend(footer_button(
                        &format!("sunbird-choice-{index}"),
                        &button.label,
                        variant,
                        ModalAction::PageButton(choice_scope.clone(), button.on_press),
                     ));
                  }
               },
               other => sections.push(other),
            }
         }
         let spec = PageModalSpec {
            title: spec.title,
            sections,
         };
         let body = build_page_body(
            msym,
            &spec,
            instance_id,
            field_gen,
            interactive,
            &choice_scope,
            window,
            app,
         );
         (spec.title, None, 2, body, footer)
      },
      Snapshot::CodeEditor(ed) => {
         let mut body = gpui::v_stack(10.0);
         if let Some(ref mut b) = body {
            gpui::style_div(b, |s| s.length(s.at.size[0], W_FULL));
            if let Some((msg, color)) = ed.status.line()
               && let Some(st) = plain_text_div(msg, Some(color), 13.0)
            {
               append(b, st);
            }
            if let Some(excerpt) = &ed.excerpt
               && let Some(lines) = numbered_code_box(
                  msym,
                  "sunbird-edit-excerpt",
                  excerpt.first,
                  &CodeLines::of(&excerpt.text),
                  excerpt.caret,
               )
            {
               append(b, lines);
            }
            if let Some(code) = &ed.preview {
               if let Some(view) = numbered_code_box(msym, "sunbird-edit-preview", 1, code, None) {
                  append(b, view);
               }
            } else if let Some(tf) = FIELD_SYM.get()
               && let Some(ent) =
                  unsafe { ensure_field_entity(app, window, FieldSlot::Code, CODE_PLACEHOLDER) }
            {
               if let Some(init) = &ed.pending_init {
                  // SAFETY: the render's live `app` and `window`, and `ent` is
                  // the editor's field, which nothing leases here.
                  unsafe { set_field_text(app, window, &ent, init) };
               }
               // Unset, Mana shows a few lines; fix it at a page of code.
               // SAFETY: `ent` is the live editor field's entity.
               let mut ta_any =
                  unsafe { field_element(tf, ent, Some(EDITOR_ROWS), CODE_PLACEHOLDER) };
               if let Some(mut wrap) = gpui::v_stack(4.0) {
                  gpui::style_div(&mut wrap, |s| {
                     s.length(s.at.size[0], W_FULL);
                     s.shared_string(s.at.font_family, SharedString::from_static(MONO_FONT));
                     s.length(s.at.font_size, gpui_px(12.5));
                  });
                  if gpui::push_any(&mut wrap, &mut ta_any) {
                     append(b, wrap);
                  }
               }
            } else if let Some(msg) = plain_text_div(
               "Native TextArea could not be resolved on this Discord build.",
               Some(col_error()),
               13.5,
            ) {
               append(b, msg);
            }
         }
         let preview = if ed.preview.is_some() {
            "Edit"
         } else {
            "Preview"
         };
         let footer = [
            footer_button(
               "sunbird-edit-cancel",
               "Cancel",
               BtnVariant::Secondary,
               ModalAction::Close(dismiss_target),
            ),
            footer_button(
               "sunbird-edit-copy",
               "Copy Source",
               BtnVariant::Secondary,
               ModalAction::CopyCode,
            ),
            footer_button(
               "sunbird-edit-preview",
               preview,
               BtnVariant::Secondary,
               ModalAction::TogglePreview,
            ),
            footer_button(
               "sunbird-edit-save",
               "Save & Reload",
               BtnVariant::Primary,
               ModalAction::SaveCode(ed.plugin.clone()),
            ),
         ];
         (
            format!("Edit Plugin · {}", ed.plugin),
            None,
            3,
            body,
            footer.into_iter().flatten().collect(),
         )
      },
      Snapshot::InstallUrl(inst) => {
         let mut body = gpui::v_stack(10.0);
         if let Some(ref mut b) = body {
            gpui::style_div(b, |s| s.length(s.at.size[0], W_FULL));
            let placeholder = match &inst.target {
               FieldTarget::Install => "https://example.com/plugin.js",
               FieldTarget::Setting(_) => "Leave empty to clear",
               FieldTarget::Prompt(_) => "",
            };
            if let Some(tf) = FIELD_SYM.get()
               && let Some(ent) =
                  unsafe { ensure_field_entity(app, window, FieldSlot::Url, placeholder) }
            {
               if let Some(init) = &inst.pending_init {
                  // SAFETY: the render's live `app` and `window`, and `ent` is
                  // the one-line field, which nothing leases here.
                  unsafe { set_field_text(app, window, &ent, init) };
               }
               // SAFETY: `ent` is the live URL field's entity.
               let mut ti_any = unsafe { field_element(tf, ent, None, placeholder) };
               if let Some(mut wrap) = gpui::v_stack(4.0) {
                  gpui::style_div(&mut wrap, |s| s.length(s.at.size[0], W_FULL));
                  if gpui::push_any(&mut wrap, &mut ti_any) {
                     append(b, wrap);
                  }
               }
            } else if let Some(msg) = plain_text_div(
               "Native TextInput could not be resolved on this Discord build.",
               Some(col_error()),
               13.5,
            ) {
               append(b, msg);
            }
            if let Some((msg, color)) = inst.status.line()
               && let Some(st) = plain_text_div(msg, Some(color), 13.0)
            {
               append(b, st);
            }
         }
         let mut footer = Vec::from_iter(footer_button(
            "sunbird-url-cancel",
            "Cancel",
            BtnVariant::Secondary,
            ModalAction::Close(dismiss_target),
         ));
         if !matches!(inst.status, FieldStatus::Working(_)) {
            let submit = match inst.target {
               FieldTarget::Install => "Install Plugin",
               FieldTarget::Setting(_) => "Save",
               FieldTarget::Prompt(_) => "Send",
            };
            footer.extend(footer_button(
               "sunbird-url-install",
               submit,
               BtnVariant::Primary,
               ModalAction::SubmitInstallUrl,
            ));
         }
         let (title, subtitle) = match &inst.target {
            FieldTarget::Setting(field) => (field.title.clone(), Some(field.plugin.clone())),
            FieldTarget::Prompt(prompt) => (prompt.title.clone(), None),
            FieldTarget::Install => {
               (
                  "Install Plugin from URL".to_owned(),
                  Some(
                     "Paste an https:// URL pointing to a Sunbird .js or .wasm plugin.".to_owned(),
                  ),
               )
            },
         };
         (title, subtitle, 2, body, footer)
      },
   };

   let mut body_div = body_opt?;
   let close_action = register_modal_action(ModalAction::Close(dismiss_target));
   let close_rc = gpui::alloc_rc_u64(close_action)?;

   // Build `mana_html::hosted::modal::Modal`.
   let at = &msym.layout;
   let title_ss = SharedString::from_str(&title);
   let mut m = RawModal::zeroed();
   // SAFETY: `Modal::new` builds into a buffer that fits a `Modal`.
   unsafe { (msym.modal_new)(&raw mut m, &raw const title_ss) };
   m.put(at.scale, size_code);
   if let Some(sub) = subtitle {
      m.put(at.subtitle, SharedString::from_str(&sub));
   }
   m.put(at.on_close, close_rc);
   m.put(at.on_close + 8, &raw const MODAL_CLOSE_VTBL);
   // SAFETY: `modal_child_div`, `modal_footer_button` and `modal_into_any`
   // take the `Modal` by value and return it through buffers that fit it.
   let modal_any = unsafe {
      let mut next = RawModal::zeroed();
      (msym.modal_child_div)(&raw mut next, &raw mut m, &raw mut body_div);
      let mut m = next;

      for item in footer_buttons {
         match item {
            FooterItem::Button(mut btn) => {
               let mut next = RawModal::zeroed();
               (msym.modal_footer_button)(&raw mut next, &raw mut m, &raw mut *btn);
               m = next;
            },
            FooterItem::DisabledDiv(wrap) => {
               if at.footer.is_multiple_of(align_of::<RawVecAny>()) {
                  #[expect(
                     clippy::cast_ptr_alignment,
                     reason = "RawModal is 16-byte aligned and at.footer is checked for RawVecAny alignment"
                  )]
                  let footer_vec = m.as_mut_ptr().add(at.footer).cast::<RawVecAny>();
                  if holds_vec(footer_vec) {
                     let mut any = MaybeUninit::<RawAnyElement>::uninit();
                     gpui::write_any(*wrap, any.as_mut_ptr());
                     let mut any = any.assume_init();
                     (msym.vec_push_any)(footer_vec, &raw mut any);
                  }
               }
            },
         }
      }

      let mut any = MaybeUninit::<RawAnyElement>::uninit();
      (msym.modal_into_any)(any.as_mut_ptr(), &raw mut m);
      any.assume_init()
   };

   let alpha = progress.clamp(0.0, 1.0);
   let mut scrim = gpui::raw_div()?;
   gpui::style_div(&mut scrim, |s| {
      s.set(s.at.position, POSITION_ABSOLUTE);
      s.lengths(&s.at.inset, gpui_px(0.0));
      s.lengths(&s.at.size, W_FULL);
      s.set(s.at.display, DISPLAY_FLEX);
      s.set(s.at.align_items, ALIGN_CENTER);
      s.set(s.at.justify_content, ALIGN_CENTER);
      s.solid_background([0.0, 0.0, 0.0, 0.68 * alpha]);
   });
   let mut card = gpui::raw_div()?;
   // Keep ScaleFade mounted at progress 1.0 once settled so layout does not shift.
   let mut wrapped = match wrap_scale_fade(modal_any, progress, instance_id) {
      Ok(scaled) => {
         gpui::style_div(&mut card, |s| s.set(s.at.display, DISPLAY_FLEX));
         scaled
      },
      Err(raw) => {
         gpui::style_div(&mut card, |s| {
            s.set(s.at.display, DISPLAY_FLEX);
            if alpha < 1.0 {
               s.float(s.at.opacity, alpha);
            }
         });
         raw
      },
   };
   if !gpui::push_any(&mut card, &mut wrapped) {
      return None;
   }
   if interactive {
      let scrim_action = register_modal_action(ModalAction::Close(dismiss_target));
      listen_mouse_down(&mut scrim, (scrim_action + 1) as *mut u8, &SCRIM_PRESS_VTBL);
      on_mouse_down(&mut card, &CARD_PRESS_VTBL);
   }

   Some(gpui::push_div(scrim, card))
}

#[cfg(test)]
mod tests {
   #[test]
   fn coalesce_folds_whitespace_and_same_colors() {
      let tokens = [
         (1, "  "),
         (2, "\"k\""),
         (3, ":"),
         (1, " "),
         (4, "1"),
         (4, "2"),
         (3, ","),
      ];
      assert_eq!(super::coalesce(tokens.into_iter()), vec![
         (2, "  \"k\"".to_owned()),
         (3, ": ".to_owned()),
         (4, "12".to_owned()),
         (3, ",".to_owned()),
      ]);
   }

   const CODE: &str = "// @name p\n\"use strict\";\nconst a = 1;\nconst b = ;\nphoenix.log(a);\n\n";

   #[test]
   fn an_excerpt_holds_the_lines_around_the_error() {
      let excerpt = super::Excerpt::of(CODE, super::At::Line {
         line:   4,
         column: 11,
      })
      .unwrap();
      assert_eq!(excerpt.first, 2);
      assert_eq!(
         excerpt.text,
         "\"use strict\";\nconst a = 1;\nconst b = ;\nphoenix.log(a);\n"
      );
      assert_eq!(excerpt.caret, Some((4, 11)));
      let top = super::Excerpt::of(CODE, super::At::Line {
         line:   1,
         column: 1,
      })
      .unwrap();
      assert_eq!((top.first, top.text.lines().count()), (1, 3));
   }

   #[test]
   fn an_excerpt_at_the_end_shows_the_last_code() {
      let excerpt = super::Excerpt::of(CODE, super::At::End).unwrap();
      assert_eq!(excerpt.first, 3);
      assert_eq!(excerpt.text, "const a = 1;\nconst b = ;\nphoenix.log(a);");
      assert_eq!(excerpt.caret, None);
      assert_eq!(super::Excerpt::of(CODE, super::At::Nowhere), None);
   }

   #[test]
   fn code_lines_keep_a_comment_across_lines() {
      use phoenix_runtime::highlight::Kind::{
         Comment,
         Plain,
      };
      let code = super::CodeLines::of("a /* x\ny */ b\r\n\tc");
      assert_eq!(code.tokens, vec![
         vec![(Plain, "a ".to_owned()), (Comment, "/* x".to_owned())],
         vec![(Comment, "y */".to_owned()), (Plain, " b".to_owned())],
         vec![(Plain, "    c".to_owned())],
      ]);
      assert_eq!(code.text, ["a /* x", "y */ b", "\tc"]);
   }

   #[test]
   fn the_caret_counts_tabs_as_drawn() {
      assert_eq!(super::caret_indent("\tconst b = ;", 12), 14);
      assert_eq!(super::caret_indent("x", 1), 0);
   }

   #[test]
   fn page_fields_drop_bumps_generation_and_recycles_by_mode() {
      let mut pf = super::PageFields::default();
      let single = super::RawEntity {
         id_lo: 1,
         id_hi: 10,
         rest:  [0; 3],
      };
      let multi = super::RawEntity {
         id_lo: 2,
         id_hi: 20,
         rest:  [0; 3],
      };
      pf.entries.insert(
         "a".to_owned(),
         super::FieldEntry::Live(super::PageFieldState {
            entity:        single,
            multiline:     false,
            seen:          String::new(),
            refill:        super::PendingRefill::None,
            written:       None,
            carried_draft: None,
            placeholder:   String::new(),
         }),
      );
      pf.entries.insert(
         "b".to_owned(),
         super::FieldEntry::Live(super::PageFieldState {
            entity:        multi,
            multiline:     true,
            seen:          String::new(),
            refill:        super::PendingRefill::None,
            written:       None,
            carried_draft: None,
            placeholder:   String::new(),
         }),
      );
      let gen0 = pf.generation;
      pf.drop_ids(&["a".to_owned(), "missing".to_owned()]);
      assert_eq!(pf.generation, gen0 + 1);
      assert!(!pf.entries.contains_key("a"));
      assert_eq!(pf.pop_retired(false).map(|e| e.id_lo), Some(1));
      assert!(pf.pop_retired(true).is_none());

      pf.drop_ids(&["b".to_owned()]);
      assert_eq!(pf.generation, gen0 + 2);
      assert_eq!(pf.pop_retired(true).map(|e| e.id_lo), Some(2));
   }

   #[test]
   fn modal_state_clears_stale_on_close_on_replacement() {
      use std::sync::{
         Arc,
         atomic::{
            AtomicBool,
            Ordering,
         },
      };

      let mut state = super::ModalState::empty();
      let called = Arc::new(AtomicBool::new(false));
      let hit = Arc::clone(&called);
      let now = std::time::Instant::now();
      let empty = super::PageModalSpec {
         title:    "A".to_owned(),
         sections: Vec::new(),
      };
      state.on_close = Some((
         1,
         super::CloseDispatch::PageWorker,
         Arc::new(move || hit.store(true, Ordering::SeqCst)),
      ));
      state.open(
         super::ActiveModal::Page {
            id:   1,
            spec: empty.clone(),
         },
         now,
      );
      assert!(state.on_close.is_some());

      // Opening a Choice over page 1 keeps page 1's on_close intact.
      state.open(
         super::ActiveModal::Choice {
            spec:   empty.clone(),
            choice: Arc::new(super::Choice::new()),
            under:  Some((1, empty.clone())),
         },
         now,
      );
      assert!(state.on_close.is_some());

      // Opening an unrelated page drops page 1's on_close.
      state.open(super::ActiveModal::Page { id: 2, spec: empty }, now);
      assert!(state.on_close.is_none());
      assert!(!called.load(Ordering::SeqCst));
   }

   #[test]
   #[expect(
      clippy::too_many_lines,
      reason = "covers revision-guarded actions, close ordering, and carried drafts"
   )]
   fn action_revision_guard_close_ordering_and_carried_drafts() {
      use std::sync::{
         Arc,
         Mutex,
         mpsc,
      };

      // Tests share process-wide ACTIVE_MODAL / PAGE_FIELDS / PAGE_WORKER; run
      // the three lifecycle scenarios sequentially in one test to avoid races.
      let dummy_entity = super::RawEntity {
         id_lo: 1,
         id_hi: 1,
         rest:  [0; 3],
      };

      // 1. Committed update bumps `page_rev` and rejects superseded pointer
      // actions before flushing or running callbacks.
      let events = Arc::new(Mutex::new(Vec::<String>::new()));
      let ev_a = Arc::clone(&events);
      let ev_b = Arc::clone(&events);
      let ev_btn = Arc::clone(&events);
      let spec_v1 = super::PageModalSpec {
         title:    "V1".to_owned(),
         sections: vec![super::ModalSection::Field {
            id:          "name-rev-test".to_owned(),
            label:       "Name".to_owned(),
            description: None,
            initial:     "old".to_owned(),
            placeholder: None,
            multiline:   false,
            on_change:   Some(Arc::new(move |text| {
               ev_a.lock().unwrap().push(format!("v1:{text}"));
            })),
         }],
      };
      let id_a = super::open_js_page_closing(spec_v1.clone(), None);
      let rev_v1 = super::active_modal().page_rev;
      let scope_v1 = super::PageActionScope {
         page:   Some((id_a, rev_v1)),
         fields: Arc::new(super::collect_page_fields(&spec_v1)),
      };
      {
         let mut pf = super::PAGE_FIELDS.lock().unwrap();
         pf.entries.insert(
            "name-rev-test".to_owned(),
            super::FieldEntry::Live(super::PageFieldState {
               entity:        dummy_entity,
               multiline:     true,
               seen:          "old".to_owned(),
               refill:        super::PendingRefill::None,
               written:       None,
               carried_draft: Some("typed".to_owned()),
               placeholder:   String::new(),
            }),
         );
      }
      let spec_v2 = super::PageModalSpec {
         title:    "V2".to_owned(),
         sections: vec![super::ModalSection::Field {
            id:          "name-rev-test".to_owned(),
            label:       "Name".to_owned(),
            description: None,
            initial:     "old".to_owned(),
            placeholder: None,
            multiline:   true,
            on_change:   Some(Arc::new(move |text| {
               ev_b.lock().unwrap().push(format!("v2:{text}"));
            })),
         }],
      };
      assert!(matches!(
         super::replace_page(id_a, spec_v2),
         super::ReplacePageOutcome::Updated(_)
      ));
      assert!(!super::dispatch_page_action(
         &scope_v1,
         std::ptr::null_mut(),
         move || {
            ev_btn.lock().unwrap().push("old-btn".to_owned());
         },
      ));

      // 2. Dismissing page A with a carried unreported draft whose `onChange`
      // opens page B commits A's dismissal first, delivers A's edit then A's
      // `onClose`, and leaves page B open.
      let (done_tx, done_rx) = mpsc::channel();
      let opened_b = Arc::new(Mutex::new(None::<u64>));
      let opened_b_cb = Arc::clone(&opened_b);
      let order = Arc::new(Mutex::new(Vec::<String>::new()));
      let ord_edit = Arc::clone(&order);
      let ord_refill = Arc::clone(&order);
      let ord_close_a = Arc::clone(&order);
      let ord_close_b = Arc::clone(&order);
      let spec_close_a = super::PageModalSpec {
         title:    "Page A".to_owned(),
         sections: vec![
            super::ModalSection::Field {
               id:          "carried-field".to_owned(),
               label:       "Notes".to_owned(),
               description: None,
               initial:     "init".to_owned(),
               placeholder: None,
               multiline:   true,
               on_change:   Some(Arc::new(move |text| {
                  ord_edit.lock().unwrap().push(format!("editA:{text}"));
                  let ord_b = Arc::clone(&ord_close_b);
                  let id_b = super::open_js_page_closing(
                     super::PageModalSpec {
                        title:    "Page B".to_owned(),
                        sections: Vec::new(),
                     },
                     Some(Arc::new(move || {
                        ord_b.lock().unwrap().push("closeB".to_owned());
                     })),
                  );
                  *opened_b_cb.lock().unwrap() = Some(id_b);
               })),
            },
            super::ModalSection::Field {
               id:          "refill-field".to_owned(),
               label:       "Refilled".to_owned(),
               description: None,
               initial:     "programmatic".to_owned(),
               placeholder: None,
               multiline:   false,
               on_change:   Some(Arc::new(move |text| {
                  ord_refill
                     .lock()
                     .unwrap()
                     .push(format!("unexpected-refill:{text}"));
               })),
            },
         ],
      };
      let _id_close_a = super::open_js_page_closing(
         spec_close_a,
         Some(Arc::new(move || {
            ord_close_a.lock().unwrap().push("closeA".to_owned());
            let _ = done_tx.send(());
         })),
      );
      {
         let mut pf = super::PAGE_FIELDS.lock().unwrap();
         pf.entries.insert(
            "carried-field".to_owned(),
            super::FieldEntry::Live(super::PageFieldState {
               entity:        dummy_entity,
               multiline:     true,
               seen:          "before".to_owned(),
               refill:        super::PendingRefill::None,
               written:       None,
               carried_draft: Some("draft-edit".to_owned()),
               placeholder:   String::new(),
            }),
         );
         pf.entries.insert(
            "refill-field".to_owned(),
            super::FieldEntry::Live(super::PageFieldState {
               entity:        dummy_entity,
               multiline:     false,
               seen:          "before".to_owned(),
               refill:        super::PendingRefill::None,
               written:       Some("programmatic".to_owned()),
               carried_draft: None,
               placeholder:   String::new(),
            }),
         );
      }
      super::close_active_with_app(std::ptr::null_mut());
      done_rx
         .recv_timeout(std::time::Duration::from_secs(5))
         .expect("page A onClose should run");
      assert_eq!(
         *order.lock().unwrap(),
         vec!["editA:draft-edit".to_owned(), "closeA".to_owned()]
      );
      let id_b = opened_b.lock().unwrap().expect("onChange should open page B");
      assert!(matches!(
         super::active_modal().active.as_ref(),
         Some(super::ActiveModal::Page { id, .. }) if *id == id_b
      ));
      assert!(events.lock().unwrap().is_empty());
      super::close_page(id_b);

      // 3. Stale-frame live field edit after `update()` commits a new handler
      // for the same field ID must neither call the old handler nor advance
      // `seen`, so the new revision's handler receives the unreported edit.
      let field_events = Arc::new(Mutex::new(Vec::<String>::new()));
      let fe_old = Arc::clone(&field_events);
      let fe_new = Arc::clone(&field_events);
      let old_cb: super::OnTextChange = Arc::new(move |t| {
         fe_old.lock().unwrap().push(format!("old:{t}"));
      });
      let (f_done_tx, f_done_rx) = mpsc::channel();
      let new_cb: super::OnTextChange = Arc::new(move |t| {
         fe_new.lock().unwrap().push(format!("new:{t}"));
         let _ = f_done_tx.send(());
      });
      let enter_runs = Arc::new(Mutex::new(Vec::<&'static str>::new()));
      let er_v2 = Arc::clone(&enter_runs);
      let (e_done_tx, e_done_rx) = mpsc::channel();
      let page_c = super::open_js_page_closing(
         super::PageModalSpec {
            title:    "Page C".to_owned(),
            sections: vec![
               super::ModalSection::Field {
                  id:          "shared-field".to_owned(),
                  label:       "Name".to_owned(),
                  description: None,
                  initial:     "a".to_owned(),
                  placeholder: None,
                  multiline:   false,
                  on_change:   Some(Arc::clone(&old_cb)),
               },
               super::ModalSection::Footer(vec![super::ModalButton {
                  label:    "Save".to_owned(),
                  primary:  true,
                  danger:   false,
                  disabled: true,
                  on_press: Arc::new(|| {}),
               }]),
            ],
         },
         None,
      );
      let first_rev = super::active_modal().page_rev;
      // Render v1 (primary button disabled -> `rendered_enter` is None).
      let _ = super::active_modal().render_frame(std::time::Instant::now());
      {
         let mut pf = super::PAGE_FIELDS.lock().unwrap();
         pf.entries.insert(
            "shared-field".to_owned(),
            super::FieldEntry::Live(super::PageFieldState {
               entity:        dummy_entity,
               multiline:     false,
               seen:          "a".to_owned(),
               refill:        super::PendingRefill::None,
               written:       None,
               carried_draft: None,
               placeholder:   String::new(),
            }),
         );
      }
      // Timer updates Page C to v2 with a new `onChange` and enabled Save.
      assert!(matches!(
         super::replace_page(
            page_c,
            super::PageModalSpec {
               title:    "Page C v2".to_owned(),
               sections: vec![
                  super::ModalSection::Field {
                     id:          "shared-field".to_owned(),
                     label:       "Name".to_owned(),
                     description: None,
                     initial:     "a".to_owned(),
                     placeholder: None,
                     multiline:   false,
                     on_change:   Some(Arc::clone(&new_cb)),
                  },
                  super::ModalSection::Footer(vec![super::ModalButton {
                     label:    "Save".to_owned(),
                     primary:  true,
                     danger:   false,
                     disabled: false,
                     on_press: Arc::new(move || {
                        er_v2.lock().unwrap().push("enter-v2");
                        let _ = e_done_tx.send(());
                     }),
                  }]),
               ],
            },
         ),
         super::ReplacePageOutcome::Updated(_)
      ));
      // Before v2 renders, Enter must NOT fire the unrendered newly-enabled button.
      assert!(!super::submit_on_enter(std::ptr::null_mut()));
      // Stale v1 frame resuming after v2 commits must NOT call `old_cb` or mark `"b"` seen.
      assert!(super::dispatch_live_field_change(
         Some((page_c, first_rev)),
         "shared-field",
         "b".to_owned(),
         Some(&old_cb),
      ));
      let updated_rev = super::active_modal().page_rev;
      // Now v2 renders and delivers `"b"` to `new_cb`, and Enter runs v2's primary button.
      let _ = super::active_modal().render_frame(std::time::Instant::now());
      assert!(!super::dispatch_live_field_change(
         Some((page_c, updated_rev)),
         "shared-field",
         "b".to_owned(),
         Some(&new_cb),
      ));
      f_done_rx
         .recv_timeout(std::time::Duration::from_secs(5))
         .expect("new field handler should receive edit");
      assert_eq!(*field_events.lock().unwrap(), vec!["new:b".to_owned()]);
      assert!(super::submit_on_enter(std::ptr::null_mut()));
      e_done_rx
         .recv_timeout(std::time::Duration::from_secs(5))
         .expect("rendered Enter action should run");
      assert_eq!(*enter_runs.lock().unwrap(), vec!["enter-v2"]);
      super::close_page(page_c);

      // 4. Dismissal is bound to the rendered modal identity: if timer opens B
      // before B renders, A's header X / scrim (`Target`) and Escape (`Rendered`)
      // must NOT dismiss B; in-place updates to the same page keep dismissal valid.
      let b_closed = Arc::new(std::sync::atomic::AtomicBool::new(false));
      let b_closed_cb = Arc::clone(&b_closed);
      let page_d1 = super::open_js_page_closing(
         super::PageModalSpec {
            title:    "D1".to_owned(),
            sections: Vec::new(),
         },
         None,
      );
      let frame_d1 = super::active_modal()
         .render_frame(std::time::Instant::now())
         .expect("D1 renders");
      let target_d1 = frame_d1.dismiss_target.expect("D1 dismiss target");
      let page_d2 = super::open_js_page_closing(
         super::PageModalSpec {
            title:    "D2".to_owned(),
            sections: Vec::new(),
         },
         Some(Arc::new(move || {
            b_closed_cb.store(true, std::sync::atomic::Ordering::SeqCst);
         })),
      );
      // Stale target from D1 and Escape (`Rendered`, still D1) must leave D2 open.
      super::close_active_with_app_target(
         std::ptr::null_mut(),
         super::DismissScope::Target(target_d1),
      );
      super::close_active_with_app_target(std::ptr::null_mut(), super::DismissScope::Rendered);
      assert!(matches!(
         super::active_modal().active.as_ref(),
         Some(super::ActiveModal::Page { id, .. }) if *id == page_d2
      ));
      assert!(!b_closed.load(std::sync::atomic::Ordering::SeqCst));
      let _ = page_d1;
      // Render D2, then update D2 in place; both Target(D2) and Rendered still dismiss D2.
      let frame_d2 = super::active_modal()
         .render_frame(std::time::Instant::now())
         .expect("D2 renders");
      let target_d2 = frame_d2.dismiss_target.expect("D2 dismiss target");
      assert!(matches!(
         super::replace_page(
            page_d2,
            super::PageModalSpec {
               title:    "D2 updated".to_owned(),
               sections: Vec::new(),
            },
         ),
         super::ReplacePageOutcome::Updated(_)
      ));
      let (d2_done_tx, d2_done_rx) = mpsc::channel();
      super::close_active_with_app_target(
         std::ptr::null_mut(),
         super::DismissScope::Target(target_d2),
      );
      super::page_work_critical(move || {
         let _ = d2_done_tx.send(());
      });
      d2_done_rx
         .recv_timeout(std::time::Duration::from_secs(5))
         .expect("D2 dismissal drained");
      assert!(super::active_modal().active.is_none());
      assert!(b_closed.load(std::sync::atomic::Ordering::SeqCst));

      // 5. While a page dismissal is in progress, concurrent `replace_page`
      // returns `Dismissing` (distinct from `NotActive`) so callers neither
      // retire callbacks nor reopen onboarding, while a covering modal cancels
      // dismissal and lets updates succeed again once uncovered.
      let page_e = super::open_js_page_closing(
         super::PageModalSpec {
            title:    "E".to_owned(),
            sections: Vec::new(),
         },
         None,
      );
      {
         super::active_modal().dismissing_page = Some(page_e);
      }
      assert_eq!(
         super::replace_page(
            page_e,
            super::PageModalSpec {
               title:    "E v2".to_owned(),
               sections: Vec::new(),
            },
         ),
         super::ReplacePageOutcome::Dismissing
      );
      // Opening a covering choice interrupts dismissal and preserves page_e
      // underneath; closing the choice restores page_e so updates commit again.
      {
         let mut guard = super::active_modal();
         let under = super::page_shown_in(&guard);
         guard.open(
            super::ActiveModal::Choice {
               spec:   super::PageModalSpec {
                  title:    "Cover".to_owned(),
                  sections: Vec::new(),
               },
               choice: Arc::new(super::Choice::new()),
               under,
            },
            std::time::Instant::now(),
         );
         let dismissed_cleared = guard.dismissing_page.is_none();
         let closed = guard.close(std::time::Instant::now());
         drop(guard);
         assert!(dismissed_cleared);
         assert!(closed);
      }
      assert!(matches!(
         super::replace_page(
            page_e,
            super::PageModalSpec {
               title:    "E restored".to_owned(),
               sections: Vec::new(),
            },
         ),
         super::ReplacePageOutcome::Updated(_)
      ));
      {
         super::active_modal().dismissing_page = Some(page_e);
      }
      let cleanup_order = Arc::new(Mutex::new(Vec::<&'static str>::new()));
      let co_work = Arc::clone(&cleanup_order);
      let co_clean = Arc::clone(&cleanup_order);
      let (e_done_tx, e_done_rx) = mpsc::channel();
      super::defer_page_cleanup(page_e, move || {
         co_clean.lock().unwrap().push("cleanup");
         let _ = e_done_tx.send(());
      });
      super::page_work_critical(move || {
         co_work.lock().unwrap().push("accepted-work");
      });
      // Closing releases `pending_dismiss_cleanups` after already-queued work,
      // and subsequent updates see `NotActive`.
      assert!(super::close_page(page_e));
      assert_eq!(
         super::replace_page(
            page_e,
            super::PageModalSpec {
               title:    "E gone".to_owned(),
               sections: Vec::new(),
            },
         ),
         super::ReplacePageOutcome::NotActive
      );
      e_done_rx
         .recv_timeout(std::time::Duration::from_secs(5))
         .expect("deferred cleanup drained");
      assert_eq!(
         *cleanup_order.lock().unwrap(),
         vec!["accepted-work", "cleanup"]
      );

      // 6. Detached-thread (WASM) dismissal delivers captured edits BEFORE
      // `onClose` on its own thread even while `PAGE_WORKER` is blocked.
      let (block_tx, block_rx) = mpsc::channel::<()>();
      let (blocked_tx, blocked_rx) = mpsc::channel::<()>();
      super::page_work_critical(move || {
         let _ = blocked_tx.send(());
         let _ = block_rx.recv();
      });
      blocked_rx
         .recv_timeout(std::time::Duration::from_secs(5))
         .expect("page worker should be blocked");
      let wasm_order = Arc::new(Mutex::new(Vec::<String>::new()));
      let wo_edit = Arc::clone(&wasm_order);
      let wo_close = Arc::clone(&wasm_order);
      let (w_done_tx, w_done_rx) = mpsc::channel();
      let _wasm_page = super::open_page_closing(
         super::PageModalSpec {
            title:    "WASM".to_owned(),
            sections: vec![super::ModalSection::Field {
               id:          "wasm-carried".to_owned(),
               label:       "Input".to_owned(),
               description: None,
               initial:     "init".to_owned(),
               placeholder: None,
               multiline:   false,
               on_change:   Some(Arc::new(move |text| {
                  wo_edit.lock().unwrap().push(format!("typed:{text}"));
               })),
            }],
         },
         Some(Arc::new(move || {
            wo_close.lock().unwrap().push("dismissed".to_owned());
            let _ = w_done_tx.send(());
         })),
      );
      {
         let mut pf = super::PAGE_FIELDS.lock().unwrap();
         pf.entries.insert(
            "wasm-carried".to_owned(),
            super::FieldEntry::Live(super::PageFieldState {
               entity:        dummy_entity,
               multiline:     false,
               seen:          "init".to_owned(),
               refill:        super::PendingRefill::None,
               written:       None,
               carried_draft: Some("final-wasm-edit".to_owned()),
               placeholder:   String::new(),
            }),
         );
      }
      super::close_active_with_app(std::ptr::null_mut());
      w_done_rx
         .recv_timeout(std::time::Duration::from_secs(5))
         .expect("WASM close should complete while JS page worker is blocked");
      assert_eq!(
         *wasm_order.lock().unwrap(),
         vec!["typed:final-wasm-edit".to_owned(), "dismissed".to_owned()]
      );
      let _ = block_tx.send(());
   }
}
