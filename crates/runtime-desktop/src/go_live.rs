//! `phoenix.goLive` on Windows Phoenix: the user's own screenshare profile and send stats, and
//! the video codecs every voice connection offers to encode.
//!
//! Phoenix's engine consumes one 24-byte sender profile per screenshare publication:
//! `[width, height, fps, min_bps, initial_bps, max_bps]` (all `i32`). Its sole caller passes
//! it to the hooked function, which copies it into the engine, forwards a separate copy to the
//! capture/encoder request, and runs the bitrate budget. The budget substitutes any positive
//! configured rate for its defaults and clamps `initial` to `max`. The same request also
//! reaches the preset record the picker builds, the capture thread's cadence (clamped to 60)
//! and the display or window capturer's rate, each hooked separately so a miss in one refuses
//! only the fields it carries.
//!
//! Every hook passes through until a plugin sets a profile, which then reaches the next share.
//! This module substitutes the plugin's values in those copies. It does not touch the network
//! allocator, the receivers' requested maximum or the bandwidth estimate, so congestion control
//! still decides the live encoder target below the publication max.

mod codecs;
mod stats;

use std::sync::{
   Arc,
   Mutex,
   OnceLock,
   PoisonError,
   atomic::{
      AtomicBool,
      Ordering,
   },
};

use phoenix_hook::image::Image;
use phoenix_runtime::js::background::{
   Settlement,
   in_background,
};
use phoenix_sigs::locate::go_live::{
   self,
   Capture,
};
use rquickjs::{
   Ctx,
   Exception,
   Function,
   Object,
   Value,
};
use serde::{
   Deserialize,
   Serialize,
};

use crate::{
   health::{
      Kind,
      record,
   },
   located::LazyIndex,
};

/// Highest FPS in Phoenix's preset table, which the cadence locator checks it clamps to.
#[expect(clippy::cast_possible_truncation, reason = "60 fits")]
const PRESET_MAX_FPS: i32 = go_live::PRESET_MAX_FPS as i32;
const SCREENSHARE: u8 = 1;

pub const NORMAL_MAX_FPS: i32 = 360;
pub const MAX_FPS: i32 = 9999;
pub const MIN_BPS: i32 = 50_000;
pub const MAX_BPS: i32 = 200_000_000;
pub const MAX_WIDTH: i32 = 7680;
pub const MAX_HEIGHT: i32 = 4320;

/// Plugin request (`phoenix.goLive.setProfile`). Zero keeps Phoenix's value for that field.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, default, rename_all = "camelCase")]
pub struct Profile {
   #[serde(deserialize_with = "whole")]
   pub width:            i32,
   #[serde(deserialize_with = "whole")]
   pub height:           i32,
   #[serde(deserialize_with = "whole")]
   pub fps:              i32,
   #[serde(rename = "minBitrate", deserialize_with = "whole")]
   pub min_bps:          i32,
   #[serde(rename = "initialBitrate", deserialize_with = "whole")]
   pub initial_bps:      i32,
   #[serde(rename = "maxBitrate", deserialize_with = "whole")]
   pub max_bps:          i32,
   /// Explicit opt-in for unverified capture rates above the original 360 FPS ceiling.
   pub experimental_fps: bool,
   /// Codecs the next voice connection stops offering to encode (`codecs`).
   pub deny_codecs:      CodecSet,
}

/// A whole JS number, saturated into `i32` so that one out of range fails [`Profile::validate`]
/// as a range error instead of failing to parse.
#[expect(
   clippy::cast_possible_truncation,
   reason = "the cast saturates, and validate rejects both ends"
)]
fn whole<'de, D: serde::Deserializer<'de>>(de: D) -> Result<i32, D::Error> {
   let v = f64::deserialize(de)?;
   if !v.is_finite() || v.fract().abs() > 0.0 {
      return Err(serde::de::Error::custom("expected a whole number"));
   }
   Ok(v as i32)
}

/// A codec a plugin may deny. H.264 and VP8 always stay: Phoenix refuses to start video without
/// an H.264 encoder, and its own overrides never deny VP8.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum Codec {
   Av1,
   H265,
   Vp9,
}

impl Codec {
   const fn bit(self) -> u8 {
      match self {
         Self::Av1 => 1,
         Self::H265 => 2,
         Self::Vp9 => 4,
      }
   }

   /// Phoenix's names for the codec (`AV1X` is its experimental AV1 payload).
   const fn names(self) -> &'static [&'static [u8]] {
      match self {
         Self::Av1 => &[b"AV1", b"AV1X"],
         Self::H265 => &[b"H265", b"HEVC"],
         Self::Vp9 => &[b"VP9"],
      }
   }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(from = "Vec<Codec>")]
pub struct CodecSet(u8);

impl From<Vec<Codec>> for CodecSet {
   fn from(codecs: Vec<Codec>) -> Self {
      Self(codecs.into_iter().fold(0, |set, codec| set | codec.bit()))
   }
}

impl CodecSet {
   pub const fn is_empty(self) -> bool {
      self.0 == 0
   }

   /// Whether an advertised codec `name` is one of the denied codecs, ignoring case.
   pub fn denies(self, name: &[u8]) -> bool {
      [Codec::Av1, Codec::H265, Codec::Vp9].into_iter().any(|codec| {
         self.0 & codec.bit() != 0 && codec.names().iter().any(|n| n.eq_ignore_ascii_case(name))
      })
   }
}

fn request() -> Option<Profile> {
   REQUEST
      .lock()
      .unwrap_or_else(PoisonError::into_inner)
      .as_ref()
      .map(|(_, profile)| *profile)
}

/// The codecs the current profile denies.
pub fn denied_codecs() -> CodecSet {
   request().map_or_else(CodecSet::default, |profile| profile.deny_codecs)
}

impl Profile {
   pub fn validate(self) -> Result<Self, &'static str> {
      let in_range = |v: i32, lo: i32, hi: i32| v == 0 || (lo..=hi).contains(&v);
      if !in_range(self.fps, 1, MAX_FPS) {
         return Err("fps must be 0 (keep) or 1..=9999");
      }
      if self.fps > NORMAL_MAX_FPS && !self.experimental_fps {
         return Err("fps above 360 requires experimentalFps");
      }
      if !in_range(self.width, 2, MAX_WIDTH) || !in_range(self.height, 2, MAX_HEIGHT) {
         return Err("width/height must be 0 (keep) or within 8K");
      }
      if (self.width == 0) != (self.height == 0) {
         return Err("set width and height together");
      }
      for v in [self.min_bps, self.initial_bps, self.max_bps] {
         if !in_range(v, MIN_BPS, MAX_BPS) {
            return Err("bitrates must be 0 (keep) or 50,000..=200,000,000 bps");
         }
      }
      let set: Vec<i32> = [self.min_bps, self.initial_bps, self.max_bps]
         .into_iter()
         .filter(|v| *v != 0)
         .collect();
      if set.windows(2).any(|w| w[0] > w[1]) {
         return Err("bitrates must satisfy min <= initial <= max");
      }
      Ok(self)
   }

   /// Merges the request into Phoenix's profile, or `None` when nothing changes. Size and rate
   /// always apply, so the engine and the preset record agree.
   pub fn apply(self, input: [i32; 6]) -> Option<[i32; 6]> {
      let pick = |want: i32, have: i32| if want != 0 { want } else { have };
      // Phoenix's allocator computes
      //   clamp(network_estimate, min, max(min, min(max, sink_wants_max)))
      // so `min` is a hard floor over both the bandwidth estimate and the receivers'
      // cap. Only lowering it is allowed, which keeps congestion control in charge.
      let min = match self.min_bps {
         0 => input[3],
         v if input[3] > 0 => v.min(input[3]),
         v => v,
      };
      let mut out = [
         pick(self.width, input[0]),
         pick(self.height, input[1]),
         pick(self.fps, input[2]),
         min,
         pick(self.initial_bps, input[4]),
         pick(self.max_bps, input[5]),
      ];
      // A partially specified request is ordered against Phoenix's remaining values: a max
      // below Phoenix's floor or initial lowers them with it.
      if out[3] > 0 && out[5] > 0 {
         out[3] = out[3].min(out[5]);
         if out[4] > 0 {
            out[4] = out[4].clamp(out[3], out[5]);
         }
      }
      (out != input).then_some(out)
   }
}

// The sole direct caller passes the engine, a borrowed 24-byte profile and two native
// timestamp arguments in RCX/RDX/R8/R9D. It ignores the return value. The callee copies
// the six integers synchronously before forwarding its own copies.
type Apply = unsafe extern "system" fn(*mut u8, *const [i32; 6], u64, u32);
type BuildQuality = unsafe extern "system" fn(*mut [i32; 7], i32, i32) -> *mut [i32; 7];
type CadenceFn = unsafe extern "system" fn(*mut [i32; 4], *const u8, u32, u32) -> *mut [i32; 4];
// Rust trait methods follow the Win64 register convention; R9 is forwarded unchanged in case
// the start method reads it.
type CaptureStart = unsafe extern "system" fn(*mut u8, *mut u8, usize, usize) -> *mut u8;
type SetFrameRate = unsafe extern "system" fn(*mut u8, u64);

/// The sender trampoline and the engine's media kind byte, set once the hook is in.
struct SenderHook {
   original: Apply,
   kind:     usize,
}

struct QualityHook {
   original: BuildQuality,
   at:       RecordFields,
}

struct CadenceHook {
   original:    CadenceFn,
   /// Byte offset of the request's `f64` max fps.
   request_fps: usize,
   /// Index of the result's fps word.
   fps:         usize,
}

static SENDER: OnceLock<SenderHook> = OnceLock::new();
static QUALITY: OnceLock<QualityHook> = OnceLock::new();
static CADENCE: OnceLock<CadenceHook> = OnceLock::new();
static REQUEST: Mutex<Option<(String, Profile)>> = Mutex::new(None);
/// The last valid preset record Phoenix built and the one returned.
static LAST_QUALITY: Mutex<Option<([i32; 7], [i32; 7])>> = Mutex::new(None);

/// The capturer a share runs through: display for a whole screen, window for one window. Each
/// keeps its own rate and capture session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Source {
   Display,
   Window,
}

impl Source {
   const fn index(self) -> usize {
      self as usize
   }

   const fn name(self) -> &'static str {
      match self {
         Self::Display => "display",
         Self::Window => "window",
      }
   }
}

/// A hooked capturer: its located layout, its rate setter and the trampoline to its start.
struct Capturer {
   layout:         Capture,
   set_frame_rate: SetFrameRate,
   start:          CaptureStart,
}
static CAPTURERS: [OnceLock<Capturer>; 2] = [const { OnceLock::new() }; 2];
/// A capturer keeps the last rate it was given, so a raised rate is restored to the table's 60
/// once a share no longer qualifies.
static CAPTURE_RAISED: [AtomicBool; 2] = [const { AtomicBool::new(false) }; 2];
/// The last share, for `status()`.
#[derive(Clone, Copy)]
struct LastShare {
   /// The profile Phoenix supplied and the one forwarded.
   supplied:    [i32; 6],
   sent:        [i32; 6],
   /// The rate Windows took for the share's capture session, once its capture starts.
   capture_fps: Option<u64>,
}
/// The sender, which runs as Phoenix plans each share, replaces it before the capture starts, so
/// a reader never pairs one share's profile with another's capture rate.
static LAST: Mutex<Option<LastShare>> = Mutex::new(None);

/// Index of a located `i32` field, or `None` when it falls outside `len` fields.
const fn field(offset: usize, len: usize) -> Option<usize> {
   if offset.is_multiple_of(4) && offset / 4 < len { Some(offset / 4) } else { None }
}

pub fn install(image: &Image<'static>, ix: &LazyIndex<'_>) {
   record("go_live", Kind::Feature, install_sender(image, ix));
   record("go_live_quality", Kind::Feature, install_quality(image, ix));
   record(
      "go_live_display_rate",
      Kind::Feature,
      install_capture_rate(image, ix, Source::Display),
   );
   record(
      "go_live_window_rate",
      Kind::Feature,
      install_capture_rate(image, ix, Source::Window),
   );
   record("go_live_cadence", Kind::Feature, install_cadence(image, ix));
   record("go_live_codecs", Kind::Feature, codecs::install(image, ix));
}

/// One sender profile as `phoenix.goLive.status()` reports it, in pixels, FPS and bits per second.
#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
struct Settings {
   width:           i32,
   height:          i32,
   fps:             i32,
   min_bitrate:     i32,
   initial_bitrate: i32,
   max_bitrate:     i32,
}

impl From<[i32; 6]> for Settings {
   fn from([width, height, fps, min_bitrate, initial_bitrate, max_bitrate]: [i32; 6]) -> Self {
      Self {
         width,
         height,
         fps,
         min_bitrate,
         initial_bitrate,
         max_bitrate,
      }
   }
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
struct Status {
   /// The profile Phoenix built for the last share.
   supplied:    Settings,
   /// The profile the engine got after the override.
   sent:        Settings,
   #[serde(skip_serializing_if = "Option::is_none")]
   capture_fps: Option<u64>,
}

fn status() -> Option<Status> {
   let last = (*LAST.lock().unwrap_or_else(PoisonError::into_inner))?;
   Some(Status {
      supplied:    last.supplied.into(),
      sent:        last.sent.into(),
      capture_fps: last.capture_fps,
   })
}

fn to_js<'js>(ctx: &Ctx<'js>, value: Option<impl Serialize>) -> rquickjs::Result<Value<'js>> {
   let Some(value) = value else {
      return Ok(Value::new_null(ctx.clone()));
   };
   let json = serde_json::to_string(&value)
      .map_err(|err| Exception::throw_internal(ctx, &err.to_string()))?;
   ctx.json_parse(json)
}

/// The hooks that installed. Each installs on its own, so a Discord update can leave some off.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[expect(clippy::struct_excessive_bools, reason = "one flag per hook")]
struct Hooks {
   quality: bool,
   cadence: bool,
   display: bool,
   window:  bool,
   codecs:  bool,
}

impl Hooks {
   fn now() -> Self {
      Self {
         quality: QUALITY.get().is_some(),
         cadence: CADENCE.get().is_some(),
         display: CAPTURERS[Source::Display.index()].get().is_some(),
         window:  CAPTURERS[Source::Window.index()].get().is_some(),
         codecs:  codecs::installed(),
      }
   }

   /// Why this build cannot apply `profile`, naming the first hook it lacks. The sender is
   /// always there, since `phoenix.goLive` is absent without it.
   const fn refuses(self, profile: &Profile) -> Option<&'static str> {
      if (profile.width != 0 || profile.fps != 0) && !self.quality {
         return Some("width, height and fps need the preset record hook, which this build lacks");
      }
      if profile.fps > PRESET_MAX_FPS && !(self.cadence && self.display && self.window) {
         return Some("fps above 60 needs the capture cadence and both capturer hooks");
      }
      if !profile.deny_codecs.is_empty() && !self.codecs {
         return Some("denyCodecs needs the codec list hook, which this build lacks");
      }
      None
   }
}

fn set_profile<'js>(ctx: &Ctx<'js>, owner: &str, options: Value<'js>) -> rquickjs::Result<()> {
   let profile = if options.is_null() || options.is_undefined() {
      None
   } else {
      // Serde would also read an array's items as the fields in order.
      if !options.is_object() || options.is_array() {
         return Err(Exception::throw_type(ctx, "Expected a profile object"));
      }
      let text = ctx
         .json_stringify(options)?
         .and_then(|s| s.to_string().ok())
         .ok_or_else(|| Exception::throw_type(ctx, "Expected a profile object"))?;
      let profile = serde_json::from_str::<Profile>(&text)
         .map_err(|_| {
            Exception::throw_type(
               ctx,
               "Expected integer profile fields and denyCodecs of AV1, H265 or VP9",
            )
         })?
         .validate()
         .map_err(|e| Exception::throw_range(ctx, e))?;
      if let Some(why) = Hooks::now().refuses(&profile) {
         return Err(Exception::throw_message(ctx, why));
      }
      Some(profile)
   };
   let mut current = REQUEST.lock().unwrap_or_else(PoisonError::into_inner);
   if current.as_ref().is_some_and(|(name, _)| name != owner) {
      return Err(Exception::throw_message(ctx, "Another plugin owns the Go Live profile"));
   }
   *current = profile.map(|profile| (owner.to_owned(), profile));
   drop(current);
   Ok(())
}

/// `phoenix.goLive` for a plugin granted `go-live`, left out when this build's sender wasn't
/// hooked, since every profile goes through it.
pub fn api<'js>(ctx: &Ctx<'js>, api: &Object<'js>, plugin: &str) -> rquickjs::Result<()> {
   if SENDER.get().is_none() {
      return Ok(());
   }
   // This load's grant: a reaction queued while the plugin unloads, or a function kept from an
   // earlier load, finds it gone or replaced and changes nothing.
   let load = phoenix_runtime::js::granted(ctx, plugin);
   let go_live = Object::new(ctx.clone())?;
   let owner = plugin.to_owned();
   go_live.set(
      "setProfile",
      Function::new(ctx.clone(), move |ctx: Ctx<'js>, options: Value<'js>| {
         let now = phoenix_runtime::js::granted(&ctx, &owner);
         if !matches!((&load, &now), (Some(load), Some(now)) if Arc::ptr_eq(load, now)) {
            return Err(Exception::throw_message(&ctx, "This plugin is no longer loaded"));
         }
         set_profile(&ctx, &owner, options)
      })?,
   )?;
   go_live.set(
      "status",
      Function::new(ctx.clone(), |ctx: Ctx<'js>| to_js(&ctx, status()))?,
   )?;
   let owner = plugin.to_owned();
   go_live.set(
      "stats",
      // The command waits on the client, so it runs off the plugin thread like
      // `phoenix.discord.command`.
      Function::new(ctx.clone(), move |ctx: Ctx<'js>| {
         // Each read holds a thread until the client answers, so one runs at a time.
         if STATS_READING.swap(true, Ordering::AcqRel) {
            return Err(Exception::throw_message(&ctx, "A Go Live stats read is already running"));
         }
         in_background(&ctx, &owner, || {
            let read = stats::read_json();
            STATS_READING.store(false, Ordering::Release);
            Settlement::Command(read)
         })
         .inspect_err(|_| STATS_READING.store(false, Ordering::Release))
      })?,
   )?;
   api.set("goLive", go_live)
}

static STATS_READING: AtomicBool = AtomicBool::new(false);

pub fn unload(plugin: &str) {
   let mut current = REQUEST.lock().unwrap_or_else(PoisonError::into_inner);
   if current.as_ref().is_some_and(|(name, _)| name == plugin) {
      *current = None;
   }
}

fn install_sender(image: &Image<'static>, ix: &LazyIndex<'_>) -> Result<(), String> {
   let sender = crate::located::get("go_live::sender", || go_live::sender(ix))?;
   if SENDER.get().is_some() {
      return Err("already installed".into());
   }
   // SAFETY: prepare runs before engine threads. The locator matched the function that copies
   // the 24-byte profile from RDX into the engine in RCX and then runs the budget with the
   // R8/R9D timestamp arguments, called only from the capture planner; the image and
   // trampoline live to exit.
   let original: Apply = unsafe {
      crate::hook(image, sender.apply, apply as *const () as usize, "Go Live profile")
   }
   .ok_or("unable to install sender hook")?;
   drop(SENDER.set(SenderHook {
      original,
      kind: sender.kind,
   }));
   Ok(())
}

fn install_quality(image: &Image<'static>, ix: &LazyIndex<'_>) -> Result<(), String> {
   if SENDER.get().is_none() {
      return Err("needs the sender hook".into());
   }
   let quality = crate::located::get("go_live::quality", || go_live::quality(ix))?;
   let at = RecordFields::of(&quality).ok_or("preset record fields overlap or fall outside it")?;
   if QUALITY.get().is_some() {
      return Err("already installed".into());
   }
   // SAFETY: runs from prepare before engine threads; the locator matched the function that
   // takes (out: *mut record, height: i32, fps: i32) in RCX/EDX/R8D, fills the 28-byte record
   // and returns `out` in RAX, and whose every caller passes a record in its own frame.
   let original: BuildQuality = unsafe {
      crate::hook(image, quality.build, build_quality as *const () as usize, "Go Live quality")
   }
   .ok_or("unable to install quality hook")?;
   drop(QUALITY.set(QualityHook { original, at }));
   Ok(())
}

fn install_cadence(image: &Image<'static>, ix: &LazyIndex<'_>) -> Result<(), String> {
   if QUALITY.get().is_none() {
      return Err("needs the quality record hook".into());
   }
   let cadence = crate::located::get("go_live::cadence", || go_live::cadence(ix))?;
   let fps = field(cadence.fps, 4).ok_or("cadence fps is outside the result")?;
   if CADENCE.get().is_some() {
      return Err("already installed".into());
   }
   // SAFETY: runs from prepare before capture threads; the locator matched the function that
   // takes (out: *mut [i32; 4], request: *const SourceRequest, width, height), reads the
   // request's `f64` max fps and returns `out`, called only from the capture threads.
   let original: CadenceFn = unsafe {
      crate::hook(image, cadence.func, capture_cadence as *const () as usize, "Go Live cadence")
   }
   .ok_or("unable to install capture cadence hook")?;
   drop(CADENCE.set(CadenceHook {
      original,
      request_fps: cadence.request_fps,
      fps,
   }));
   Ok(())
}

/// Raises Phoenix's 60 fps capture cadence for a share whose request asks for more, or whose
/// quality record this module raised. A request above 60 still caps the result, and a cadence
/// below 60 (a lower rate) is left alone.
pub fn raise_cadence(fps: i32, requested: f64, cadence: i32, raised_record: bool) -> Option<i32> {
   let asks_more = requested.is_finite() && requested > f64::from(PRESET_MAX_FPS);
   if !(fps > PRESET_MAX_FPS && cadence == PRESET_MAX_FPS && (asks_more || raised_record)) {
      return None;
   }
   #[expect(clippy::cast_possible_truncation, reason = "bounded by the i32 plugin rate")]
   let want = if asks_more { requested.round().min(f64::from(fps)) as i32 } else { fps };
   (want > PRESET_MAX_FPS).then_some(want)
}

unsafe extern "system" fn capture_cadence(
   out: *mut [i32; 4],
   source: *const u8,
   width: u32,
   height: u32,
) -> *mut [i32; 4] {
   let hook = CADENCE.wait();
   // SAFETY: arguments are forwarded unchanged to the located original.
   let ret = unsafe { (hook.original)(out, source, width, height) };
   if out.is_null() || source.is_null() {
      return ret;
   }
   let (Some(plugin), Some(quality)) = (request(), QUALITY.get()) else {
      return ret;
   };
   let raised_record = LAST_QUALITY
      .lock()
      .unwrap_or_else(PoisonError::into_inner)
      .is_some_and(|(input, output)| input != output && output[quality.at.fps] == plugin.fps);
   let fps_word = out.cast::<i32>().wrapping_add(hook.fps);
   // SAFETY: the original just read the same `f64` at the located offset of the caller's live
   // request, and its last store wrote the located fps word of the caller-owned result.
   let (requested, old) = unsafe {
      (
         source.add(hook.request_fps).cast::<f64>().read_unaligned(),
         fps_word.read_unaligned(),
      )
   };
   if let Some(fps) = raise_cadence(plugin.fps, requested, old, raised_record) {
      // SAFETY: same word of the caller-owned result, written before the caller reads it.
      unsafe { fps_word.write_unaligned(fps) };
   }
   ret
}

fn install_capture_rate(
   image: &Image<'static>,
   ix: &LazyIndex<'_>,
   source: Source,
) -> Result<(), String> {
   if QUALITY.get().is_none() {
      return Err("needs the quality record hook".into());
   }
   let (capture, detour) = match source {
      Source::Display => {
         (
            crate::located::get("go_live::capture", || go_live::capture(ix))?,
            display_start as *const () as usize,
         )
      },
      Source::Window => {
         (
            crate::located::get("go_live::window_capture", || go_live::window_capture(ix))?,
            window_start as *const () as usize,
         )
      },
   };
   let slot = &CAPTURERS[source.index()];
   if slot.get().is_some() {
      return Err("already installed".into());
   }
   // SAFETY: the locator took `set_frame_rate(capturer, fps)` from the vtable slot after
   // `start` and matched its session tag check and interval helper. Win64 trait methods take
   // both arguments in RCX/RDX, and the image stays mapped until exit.
   let set_frame_rate =
      unsafe { std::mem::transmute::<usize, SetFrameRate>(capture.set_frame_rate) };
   // SAFETY: runs from prepare before capture threads exist; the start method, found by its own
   // "start failed" log and reached only through its vtable, takes (out, capturer, arg) in
   // RCX/RDX/R8, reads the session from the capturer in RDX and returns `out` in RAX.
   let start: CaptureStart =
      unsafe { crate::hook(image, capture.start, detour, "Go Live capture rate") }
         .ok_or("unable to install capture start hook")?;
   drop(slot.set(Capturer {
      layout: capture,
      set_frame_rate,
      start,
   }));
   Ok(())
}

/// Frame rate to set on a capturer before it starts. Only a share whose quality record
/// this module raised to the plugin fps captures above 60, and the first share after that which
/// does not qualify restores the table's 60.
pub fn capture_rate(
   request: Option<Profile>,
   record: Option<([i32; 7], [i32; 7])>,
   record_fps: usize,
   raised: bool,
) -> Option<u64> {
   let want = request
      .filter(|r| r.fps > PRESET_MAX_FPS)
      .and_then(|r| {
         let (input, output) = record?;
         (input != output && output.get(record_fps) == Some(&r.fps)).then_some(r.fps)
      });
   match want {
      Some(fps) => u64::try_from(fps).ok(),
      None if raised => u64::try_from(PRESET_MAX_FPS).ok(),
      None => None,
   }
}

unsafe extern "system" fn display_start(
   out: *mut u8,
   capturer: *mut u8,
   arg: usize,
   extra: usize,
) -> *mut u8 {
   // SAFETY: the display capturer's own start arguments, forwarded unchanged.
   unsafe { capture_start(Source::Display, out, capturer, arg, extra) }
}

unsafe extern "system" fn window_start(
   out: *mut u8,
   capturer: *mut u8,
   arg: usize,
   extra: usize,
) -> *mut u8 {
   // SAFETY: the window capturer's own start arguments, forwarded unchanged.
   unsafe { capture_start(Source::Window, out, capturer, arg, extra) }
}

/// # Safety
/// The arguments must be the ones Phoenix passed to `source`'s hooked start method.
unsafe fn capture_start(
   source: Source,
   out: *mut u8,
   capturer: *mut u8,
   arg: usize,
   extra: usize,
) -> *mut u8 {
   let hooked = CAPTURERS[source.index()].wait();
   let (Some(quality), false) = (QUALITY.get(), capturer.is_null()) else {
      // SAFETY: forwarded unchanged; the original defines its own behavior.
      return unsafe { (hooked.start)(out, capturer, arg, extra) };
   };
   let record = *LAST_QUALITY.lock().unwrap_or_else(PoisonError::into_inner);
   let raised = &CAPTURE_RAISED[source.index()];
   let rate = capture_rate(request(), record, quality.at.fps, raised.load(Ordering::Relaxed));
   if let Some(fps) = rate {
      // SAFETY: the start method holds the capturer exclusively for this synchronous call, and
      // `set_frame_rate` is Phoenix's own method on that object (it returns early when the
      // stored rate already matches).
      unsafe { (hooked.set_frame_rate)(capturer, fps) };
      raised.store(fps > go_live::PRESET_MAX_FPS, Ordering::Relaxed);
   }
   // SAFETY: every argument is forwarded unchanged to the located original.
   let ret = unsafe { (hooked.start)(out, capturer, arg, extra) };
   let raised = rate.filter(|&fps| fps > go_live::PRESET_MAX_FPS);
   // Phoenix retries a start that leaves no session on every frame while DXGI or GDI captures
   // (as under exclusive fullscreen), so only a start with a session sets the share's rate.
   let interval = match apply_update_interval(source, capturer, &hooked.layout, raised) {
      SessionRate::NoSession => return ret,
      SessionRate::Kept => None,
      SessionRate::Raised => raised,
   };
   if let Some(last) = LAST.lock().unwrap_or_else(PoisonError::into_inner).as_mut() {
      last.capture_fps = interval;
   }
   ret
}

/// What a capture start left its session's `MinUpdateInterval` at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SessionRate {
   /// The start left no session.
   NoSession,
   /// Windows' own interval: nothing was raised, or raising it failed.
   Kept,
   /// The raised interval is in effect.
   Raised,
}

/// `IGraphicsCaptureSession5`, which carries `MinUpdateInterval` (Windows 11 24H2 and later).
static SESSION5_IID: [u8; 16] = [
   0x62, 0xea, 0xc0, 0x67, 0x85, 0x1f, 0x61, 0x50, 0x92, 0x5a, 0x23, 0x9b, 0xe0, 0xac, 0x09, 0xcb,
];
/// The session record's tag when the capturer has no session.
const NO_SESSION: u8 = 2;
type Com = *mut std::ffi::c_void;
type QueryInterface = unsafe extern "system" fn(Com, *const [u8; 16], *mut Com) -> i32;
type Release = unsafe extern "system" fn(Com) -> u32;
type GetInterval = unsafe extern "system" fn(Com, *mut i64) -> i32;
type PutInterval = unsafe extern "system" fn(Com, i64) -> i32;
/// Only remember the interval we changed on the current session, not a COM reference.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct IntervalOverride {
   session:  usize,
   original: i64,
   applied:  i64,
}
static INTERVAL_OVERRIDE: [Mutex<Option<IntervalOverride>>; 2] = [const { Mutex::new(None) }; 2];

/// Phoenix's own `set_frame_rate` would set `MinUpdateInterval = ticks / fps` (`9_900_000` on
/// 0.1.0.2208) but only behind a session flag it never sets, leaving Windows' 160000-tick
/// default (60 fps). Windows delivers a frame on the first refresh after the interval, so `1/fps`
/// on a 360 Hz display waits two refreshes for 180 at 240. Half of it lets every refresh through
/// and leaves the pacing to Phoenix's own cap.
pub fn update_interval(ticks: u32, fps: u64) -> Option<i64> {
   let fps = i64::try_from(fps).ok()?;
   (1..=i64::from(MAX_FPS))
      .contains(&fps)
      .then(|| i64::from(ticks) / fps / 2)
}

/// Preserve the original value across rate changes. If Phoenix or Windows changed it since
/// our last write, respect that change rather than restoring an unrelated stale interval.
fn interval_target(
   previous: Option<IntervalOverride>,
   session: usize,
   observed: i64,
   requested: Option<i64>,
) -> (i64, Option<IntervalOverride>) {
   let original = previous
      .filter(|old| old.session == session && old.applied == observed)
      .map_or(observed, |old| old.original);
   let target = requested.unwrap_or(original);
   let next = requested.map(|applied| {
      IntervalOverride {
         session,
         original,
         applied,
      }
   });
   (target, next)
}

/// Sets the session's `MinUpdateInterval` for a raised `fps`, or restores the one it replaced.
fn apply_update_interval(
   source: Source,
   capturer: *mut u8,
   capture: &Capture,
   fps: Option<u64>,
) -> SessionRate {
   let session = capturer.wrapping_add(capture.session);
   // SAFETY: the start method just returned with the capturer still exclusively borrowed by
   // this call; the session record and its tag byte sit at the offsets `set_frame_rate` reads.
   let tag = unsafe { session.add(capture.session_tag).read() };
   let mut previous = INTERVAL_OVERRIDE[source.index()]
      .lock()
      .unwrap_or_else(PoisonError::into_inner);
   let com = (tag != NO_SESSION)
      .then(|| {
         // SAFETY: with a session present, its interface pointer is at the offset Phoenix's
         // interval helper reads.
         unsafe { session.add(capture.session_com).cast::<Com>().read_unaligned() }
      })
      .filter(|com| !com.is_null());
   let Some(com) = com else {
      *previous = None;
      return SessionRate::NoSession;
   };
   // A COM interface pointer points at its vtable pointer, which points at the methods.
   if !com.cast::<*const usize>().is_aligned() {
      log::warn!("Go Live capture: {} session pointer is misaligned", source.name());
      return SessionRate::Kept;
   }
   // SAFETY: `com` is the live session's aligned, non-null COM interface owned by the capturer.
   let vtbl = unsafe { com.cast::<*const usize>().read() };
   if vtbl.is_null() || !vtbl.is_aligned() {
      log::warn!("Go Live capture: {} session vtable is not a vtable", source.name());
      return SessionRate::Kept;
   }
   let session = com as usize;
   if previous.is_some_and(|old| old.session != session) {
      *previous = None;
   }
   let requested = fps.and_then(|fps| update_interval(capture.interval_ticks, fps));
   if requested.is_none() && previous.is_none() {
      return SessionRate::Kept;
   }
   let mut session5: Com = std::ptr::null_mut();
   // SAFETY: `vtbl` is the session's aligned vtable; QueryInterface is slot 0 of every COM
   // interface and returns an owned reference or an error.
   let hr = unsafe {
      let query = std::mem::transmute::<usize, QueryInterface>(vtbl.read());
      query(com, &raw const SESSION5_IID, &raw mut session5)
   };
   if hr < 0 || session5.is_null() {
      log::warn!(
         "Go Live capture: {} MinUpdateInterval unavailable ({hr:#x}), capture stays at 60 fps",
         source.name()
      );
      return SessionRate::Kept;
   }
   let mut observed = 0_i64;
   // SAFETY: session5 is the owned IGraphicsCaptureSession5 reference. Slot 6 reads a TimeSpan
   // (signed 64-bit ticks) into the live output, and slot 7 writes one.
   let (hr, next) = unsafe {
      let vtbl = session5.cast::<*const usize>().read();
      let get = std::mem::transmute::<usize, GetInterval>(vtbl.add(6).read());
      let put = std::mem::transmute::<usize, PutInterval>(vtbl.add(7).read());
      let hr = get(session5, &raw mut observed);
      let result = if hr < 0 {
         (hr, *previous)
      } else {
         let (target, next) = interval_target(*previous, session, observed, requested);
         let hr = if target == observed { 0 } else { put(session5, target) };
         (hr, next)
      };
      // SAFETY: release exactly the owned reference acquired by QueryInterface.
      std::mem::transmute::<usize, Release>(vtbl.add(2).read())(session5);
      result
   };
   if hr < 0 {
      log::warn!(
         "Go Live capture: {} MinUpdateInterval read/write failed ({hr:#x})",
         source.name()
      );
      return SessionRate::Kept;
   }
   *previous = next;
   drop(previous);
   if requested.is_some() { SessionRate::Raised } else { SessionRate::Kept }
}

/// Indices of the preset record's `width`, `height` and `fps`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecordFields {
   pub width:  usize,
   pub height: usize,
   pub fps:    usize,
}

impl RecordFields {
   /// The located offsets as distinct indices past the record's `kind`.
   fn of(quality: &go_live::Quality) -> Option<Self> {
      let fields = Self {
         width:  field(quality.width, 7)?,
         height: field(quality.height, 7)?,
         fps:    field(quality.fps, 7)?,
      };
      let all = [fields.width, fields.height, fields.fps];
      let distinct = all[0] != all[1] && all[0] != all[2] && all[1] != all[2];
      (distinct && all.iter().all(|&at| at > 0)).then_some(fields)
   }
}

/// Rewrites a valid preset record (kind 1 for a picked preset, 3 for Source) with the plugin's
/// rate and size, either way from the picker's choice. Zero keeps the picker's value. Source
/// records keep their native size: their zero width and height mean "uncapped" to Phoenix.
pub fn rewrite_record(request: Profile, record: [i32; 7], at: RecordFields) -> Option<[i32; 7]> {
   let kind = record[0];
   if !matches!(kind, 1 | 3) {
      return None;
   }
   let mut out = record;
   if request.fps > 0 {
      out[at.fps] = request.fps;
   }
   if kind == 1 && request.width > 0 && request.height > 0 {
      out[at.width] = request.width;
      out[at.height] = request.height;
   }
   (out != record).then_some(out)
}

unsafe extern "system" fn build_quality(
   out: *mut [i32; 7],
   height: i32,
   fps: i32,
) -> *mut [i32; 7] {
   let hook = QUALITY.wait();
   // SAFETY: arguments are forwarded unchanged to the located original.
   let ret = unsafe { (hook.original)(out, height, fps) };
   if out.is_null() {
      return ret;
   }
   // SAFETY: the original wrote `kind` (`-1` when no preset matched) into the caller-owned
   // record, which stays live for the caller's frame.
   let kind = unsafe { out.cast::<i32>().read_unaligned() };
   // Focusing Discord while sharing builds a record for the self preview that matches no
   // preset and restarts the capturer, which must keep the share's raised rate, so the last
   // valid record stays (measured on 0.1.0.2208).
   if !matches!(kind, 1 | 3) {
      return ret;
   }
   // SAFETY: for a valid kind the builder stored every field (the locator checked its stores
   // cover all 28 bytes), so the whole record is initialized.
   let record = unsafe { out.read_unaligned() };
   let changed = request().and_then(|r| rewrite_record(r, record, hook.at));
   if let Some(new) = changed {
      // SAFETY: same caller-owned record, written before the caller reads it.
      unsafe { out.write_unaligned(new) };
   }
   *LAST_QUALITY.lock().unwrap_or_else(PoisonError::into_inner) =
      Some((record, changed.unwrap_or(record)));
   ret
}

unsafe extern "system" fn apply(
   engine: *mut u8,
   profile: *const [i32; 6],
   seconds: u64,
   nanos: u32,
) {
   let hook = SENDER.wait();
   if engine.is_null() || profile.is_null() {
      // SAFETY: forward unchanged; the original defines its own behavior.
      unsafe { (hook.original)(engine, profile, seconds, nanos) };
      return;
   }
   // SAFETY: the caller provides live engine and profile storage for the synchronous call, and
   // the kind byte is the one the budget reads from this engine. Unaligned reads avoid imposing
   // extra alignment requirements.
   let (kind, input) = unsafe { (engine.add(hook.kind).read(), profile.read_unaligned()) };
   if kind != SCREENSHARE {
      // SAFETY: forward unchanged; only screenshares take the plugin's profile.
      unsafe { (hook.original)(engine, profile, seconds, nanos) };
      return;
   }
   let changed = request().and_then(|r| r.apply(input));
   *LAST.lock().unwrap_or_else(PoisonError::into_inner) = Some(LastShare {
      supplied:    input,
      sent:        changed.unwrap_or(input),
      capture_fps: None,
   });
   // `changed` lives on this frame for the whole synchronous call.
   let selected = changed.as_ref().map_or(profile, std::ptr::from_ref);
   // SAFETY: the original reader copies the profile synchronously, including into
   // its separate downstream request. All other arguments are forwarded verbatim.
   unsafe { (hook.original)(engine, selected, seconds, nanos) };
}

#[cfg(test)]
mod tests {
   use super::*;
   const STOCK: [i32; 6] = [2560, 1440, 60, 500_000, 600_000, 9_000_000];
   /// The record's fps index and interval numerator Discord 0.1.0.2208 decodes to.
   const FPS: usize = 3;
   const AT: RecordFields = RecordFields {
      width:  1,
      height: 2,
      fps:    FPS,
   };
   const TICKS: u32 = 9_900_000;

   #[test]
   fn refuses_fields_without_their_hook() {
      let all = Hooks {
         quality: true,
         cadence: true,
         display: true,
         window:  true,
         codecs:  true,
      };
      let deny = CodecSet::from(vec![Codec::Av1]);
      let p = Profile {
         width: 1920,
         height: 1080,
         fps: 144,
         deny_codecs: deny,
         ..Default::default()
      };
      assert_eq!(all.refuses(&p), None);
      let why = |hooks: Hooks, profile: Profile| hooks.refuses(&profile).unwrap_or("");
      assert!(why(Hooks { quality: false, ..all }, p).starts_with("width"));
      assert!(why(Hooks { cadence: false, ..all }, p).contains("above 60"));
      assert!(why(Hooks { window: false, ..all }, p).contains("above 60"));
      assert_eq!(Hooks { display: false, ..all }.refuses(&Profile { fps: 60, ..p }), None);
      assert!(why(Hooks { codecs: false, ..all }, p).starts_with("denyCodecs"));
      // Bitrates need only the sender, which `phoenix.goLive` implies.
      let bitrate = Profile {
         max_bps: 20_000_000,
         ..Default::default()
      };
      assert_eq!(Hooks::default().refuses(&bitrate), None);
   }

   #[test]
   fn profile_reads_the_plugin_field_names() {
      let json = r#"{"fps":144,"minBitrate":1,"initialBitrate":2,"maxBitrate":3,
         "experimentalFps":true,"denyCodecs":["AV1","VP9"]}"#;
      let p = serde_json::from_str::<Profile>(json).unwrap();
      assert_eq!((p.fps, p.min_bps, p.initial_bps, p.max_bps), (144, 1, 2, 3));
      assert!(p.experimental_fps && p.deny_codecs.denies(b"av1") && !p.deny_codecs.denies(b"H265"));
      assert!(serde_json::from_str::<Profile>(r#"{"max_bps":3}"#).is_err());
   }

   #[test]
   fn out_of_range_numbers_fail_validation_not_parsing() {
      let parse = |json: &str| serde_json::from_str::<Profile>(json);
      for json in [r#"{"fps":1e12}"#, r#"{"fps":-3000000000}"#, r#"{"maxBitrate":4294967296}"#] {
         assert!(parse(json).unwrap().validate().is_err(), "{json}");
      }
      assert_eq!(parse(r#"{"fps":240.0}"#).unwrap().fps, 240);
      assert!(parse(r#"{"fps":59.94}"#).is_err());
      assert!(parse(r#"{"fps":"240"}"#).is_err());
   }

   #[test]
   fn raises_fps_and_bitrate() {
      let p = Profile {
         fps: 120,
         min_bps: 2_000_000,
         initial_bps: 8_000_000,
         max_bps: 20_000_000,
         ..Default::default()
      };
      assert_eq!(p.validate(), Ok(p));
      // The floor cannot rise above Phoenix's own 500 kbps.
      assert_eq!(p.apply(STOCK), Some([2560, 1440, 120, 500_000, 8_000_000, 20_000_000]));
      let low = Profile {
         min_bps: 300_000,
         ..Default::default()
      };
      assert_eq!(low.apply(STOCK), Some([2560, 1440, 60, 300_000, 600_000, 9_000_000]));
   }

   #[test]
   fn zero_keeps_upstream() {
      let p = Profile {
         fps: 240,
         ..Default::default()
      };
      assert_eq!(p.apply(STOCK), Some([2560, 1440, 240, 500_000, 600_000, 9_000_000]));
      assert_eq!(Profile::default().apply(STOCK), None);
   }

   #[test]
   fn orders_partial_rates() {
      // A max below Phoenix's 500k floor lowers the floor and initial with it, and the rate
      // still applies, as it does to the preset record.
      let p = Profile {
         fps: 120,
         max_bps: 400_000,
         ..Default::default()
      };
      assert_eq!(p.apply(STOCK), Some([2560, 1440, 120, 400_000, 400_000, 400_000]));
      let p = Profile {
         min_bps: 10_000_000,
         max_bps: 20_000_000,
         ..Default::default()
      };
      assert_eq!(p.apply(STOCK), Some([2560, 1440, 60, 500_000, 600_000, 20_000_000]));
   }

   #[test]
   fn record_rate_follows_the_plugin_from_any_preset() {
      let fps = |fps| Profile { fps, ..Default::default() };
      let r60 = [1, 2560, 1440, 60, 500_000, 600_000, 9_000_000];
      let r30 = [1, 1280, 720, 30, 500_000, 600_000, 3_500_000];
      assert_eq!(
         rewrite_record(fps(120), r60, AT),
         Some([1, 2560, 1440, 120, 500_000, 600_000, 9_000_000])
      );
      assert_eq!(
         rewrite_record(fps(120), r30, AT),
         Some([1, 1280, 720, 120, 500_000, 600_000, 3_500_000])
      );
      assert_eq!(
         rewrite_record(fps(15), r60, AT),
         Some([1, 2560, 1440, 15, 500_000, 600_000, 9_000_000])
      );
      // Zero or the same rate keeps the record, and an invalid record is never written.
      assert_eq!(rewrite_record(fps(0), r60, AT), None);
      assert_eq!(rewrite_record(fps(60), r60, AT), None);
      assert_eq!(rewrite_record(fps(120), [-1, 0, 0, 0, 0, 0, 0], AT), None);
   }

   #[test]
   fn record_size_follows_the_plugin() {
      let size = |width, height| {
         Profile {
            width,
            height,
            ..Default::default()
         }
      };
      let r1440 = [1, 2560, 1440, 60, 500_000, 600_000, 9_000_000];
      // Either direction keeps the record's rate and bitrates.
      assert_eq!(
         rewrite_record(size(1280, 720), r1440, AT),
         Some([1, 1280, 720, 60, 500_000, 600_000, 9_000_000])
      );
      assert_eq!(
         rewrite_record(size(3840, 2160), r1440, AT),
         Some([1, 3840, 2160, 60, 500_000, 600_000, 9_000_000])
      );
      // Size and rate apply together.
      let both = Profile {
         width: 1280,
         height: 720,
         fps: 300,
         ..Default::default()
      };
      assert_eq!(
         rewrite_record(both, r1440, AT),
         Some([1, 1280, 720, 300, 500_000, 600_000, 9_000_000])
      );
      // Source records stay uncapped, and an unchanged size is no rewrite.
      let source = [3, 0, 0, 60, 500_000, 600_000, 9_000_000];
      assert_eq!(rewrite_record(size(1280, 720), source, AT), None);
      assert_eq!(rewrite_record(size(2560, 1440), r1440, AT), None);
      assert_eq!(rewrite_record(Profile::default(), r1440, AT), None);
   }

   #[test]
   fn located_fields_stay_inside_their_records() {
      assert_eq!(field(12, 7), Some(3));
      assert_eq!(field(12, 4), Some(3));
      assert_eq!(field(16, 4), None);
      assert_eq!(field(13, 7), None);
      assert_eq!(field(usize::MAX, 7), None);
      let quality = |width, height, fps| {
         go_live::Quality {
            build: 0,
            width,
            height,
            fps,
         }
      };
      assert_eq!(RecordFields::of(&quality(4, 8, 12)), Some(AT));
      // On the kind, outside the record, or overlapping: never written.
      assert_eq!(RecordFields::of(&quality(0, 8, 12)), None);
      assert_eq!(RecordFields::of(&quality(4, 8, 28)), None);
      assert_eq!(RecordFields::of(&quality(4, 12, 12)), None);
   }

   #[test]
   fn capture_rate_follows_the_raised_record() {
      let r = Profile {
         fps: 120,
         ..Default::default()
      };
      let r60 = [1, 2560, 1440, 60, 500_000, 600_000, 9_000_000];
      let r120 = [1, 2560, 1440, 120, 500_000, 600_000, 9_000_000];
      assert_eq!(capture_rate(Some(r), Some((r60, r120)), FPS, false), Some(120));
      // A record this module left alone: nothing to do unless an earlier share was raised.
      let r30 = [1, 1280, 720, 30, 500_000, 600_000, 4_000_000];
      assert_eq!(capture_rate(Some(r), Some((r30, r30)), FPS, false), None);
      assert_eq!(capture_rate(Some(r), Some((r30, r30)), FPS, true), Some(60));
      assert_eq!(capture_rate(None, Some((r60, r120)), FPS, true), Some(60));
      // Lowered rates leave the capturer at 60; the cadence follows the record.
      let low = Profile { fps: 15, ..r };
      let r15 = [1, 2560, 1440, 15, 500_000, 600_000, 9_000_000];
      assert_eq!(capture_rate(Some(low), Some((r60, r15)), FPS, false), None);
      assert_eq!(capture_rate(Some(r), None, FPS, false), None);
      assert_eq!(capture_rate(Some(r), Some((r60, r120)), 9, false), None);
   }

   #[test]
   fn update_interval_halves_phoenix_formula() {
      // Phoenix's 41250 ticks for 240 measured about 180 frames/s on a 360 Hz display.
      assert_eq!(update_interval(TICKS, 240), Some(20_625));
      assert_eq!(update_interval(TICKS, 120), Some(41_250));
      assert_eq!(update_interval(TICKS, 0), None);
      assert_eq!(update_interval(TICKS, 9999), Some(495));
      assert_eq!(update_interval(TICKS, 10_000), None);
      assert_eq!(update_interval(TICKS, u64::MAX), None);
   }

   #[test]
   fn cadence_follows_request_up_to_plugin_rate() {
      assert_eq!(raise_cadence(120, 120.0, 60, false), Some(120));
      assert_eq!(raise_cadence(120, 240.0, 60, false), Some(120));
      assert_eq!(raise_cadence(240, 144.0, 60, false), Some(144));
      assert_eq!(raise_cadence(120, 60.0, 60, true), Some(120));
      assert_eq!(raise_cadence(60, 120.0, 60, true), None);
      assert_eq!(raise_cadence(120, 60.0, 60, false), None);
      assert_eq!(raise_cadence(120, 30.0, 30, true), None);
      assert_eq!(raise_cadence(120, f64::NAN, 60, false), None);
   }

   #[test]
   fn interval_changes_and_restore_respect_the_session() {
      let (target, first) = interval_target(None, 1, 160_000, Some(82_500));
      assert_eq!(target, 82_500);
      let (target, second) = interval_target(first, 1, 82_500, Some(41_250));
      assert_eq!(target, 41_250);
      assert_eq!(interval_target(second, 1, 41_250, None), (160_000, None));
      assert_eq!(interval_target(second, 2, 170_000, None), (170_000, None));
      assert_eq!(interval_target(second, 1, 170_000, None), (170_000, None));
   }

   #[test]
   fn experimental_rates_require_explicit_opt_in() {
      let request = Profile {
         fps: 9999,
         experimental_fps: true,
         ..Default::default()
      };
      assert_eq!(request.validate(), Ok(request));
      assert!(
         Profile {
            experimental_fps: false,
            ..request
         }
         .validate()
         .is_err()
      );
      assert!(Profile { fps: 10_000, ..request }.validate().is_err());
      assert!(Profile { fps: 360, ..Default::default() }.validate().is_ok());
   }

   #[test]
   fn rejects_invalid_requests() {
      let invalid = |p: Profile| p.validate().is_err();
      assert!(invalid(Profile { fps: 361, ..Default::default() }));
      assert!(invalid(Profile { fps: -1, ..Default::default() }));
      assert!(invalid(Profile { width: 1920, ..Default::default() }));
      assert!(invalid(Profile {
         max_bps: 300_000_000,
         ..Default::default()
      }));
      assert!(invalid(Profile {
         min_bps: 9_000_000,
         max_bps: 1_000_000,
         ..Default::default()
      }));
      assert!(!invalid(Profile {
         width: 3840,
         height: 2160,
         ..Default::default()
      }));
   }
}
