//! Video attachment and voice-message looping for `phoenix.ui.loopMedia`.

use std::{
   collections::BTreeSet,
   ffi::c_void,
   str::FromStr,
   sync::{
      Mutex,
      OnceLock,
      PoisonError,
      atomic::{
         AtomicBool,
         Ordering,
      },
   },
   time::{
      Duration,
      Instant,
   },
};

use phoenix_hook::image::Image;
use phoenix_sigs::locate::{
   CodePatch,
   media_loop,
};

/// A media kind that `phoenix.ui.loopMedia` can loop.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum LoopTarget {
   Video,
   VoiceMessages,
}

impl FromStr for LoopTarget {
   type Err = ();

   fn from_str(name: &str) -> Result<Self, ()> {
      match name {
         "video" => Ok(Self::Video),
         "voiceMessages" => Ok(Self::VoiceMessages),
         _ => Err(()),
      }
   }
}

type IsEndedFn = unsafe extern "C" fn(*const c_void) -> bool;
type SeekFn = unsafe extern "C" fn(f64);
type PlayFn = unsafe extern "C" fn();

static VIDEO_PATCH: OnceLock<CodePatch> = OnceLock::new();
static VIDEO_LOCK: Mutex<bool> = Mutex::new(false);

static ORIG_IS_ENDED: OnceLock<IsEndedFn> = OnceLock::new();
static SEEK_FN: OnceLock<SeekFn> = OnceLock::new();
static PLAY_FN: OnceLock<PlayFn> = OnceLock::new();
static VOICE_ACTIVE: AtomicBool = AtomicBool::new(false);
static LAST_RESTART: Mutex<Option<(usize, Instant)>> = Mutex::new(None);

const RESTART_DEBOUNCE: Duration = Duration::from_millis(200);

/// Locates the video loop patch on Desktop x86-64.
pub fn install_video(ix: &crate::located::LazyIndex<'_>) {
   if !crate::X86_CODE {
      return;
   }
   match crate::located::get("media_loop::video_loop", || {
      media_loop::video_loop(ix)
   }) {
      Ok(patch) => {
         let _ = VIDEO_PATCH.set(patch);
      },
      Err(err) => log::warn!("media loop (video): {err}, videos will not loop"),
   }
}

/// Hooks the voice-message render `is_ended` call so active looping replays it
/// seamlessly without disturbing manual play/pause clicks.
pub fn install_voice(image: &Image<'static>, ix: &crate::located::LazyIndex<'_>) {
   if !crate::X86_CODE {
      return;
   }
   let found = match crate::located::get("media_loop::voice_loop", || {
      media_loop::voice_loop(ix)
   }) {
      Ok(found) => found,
      Err(err) => {
         log::warn!("media loop (voice): {err}, voice messages will not loop");
         return;
      },
   };

   // SAFETY: runs from `prepare` before Discord's threads start; `found.render_call`
   // is a direct rel32 call to `found.is_ended`, and `voice_ended_detour` has the
   // exact `IsEndedFn` signature.
   let target = match unsafe {
      image.hook_call(
         found.render_call,
         &[],
         voice_ended_detour as *const () as usize,
      )
   } {
      Ok(target) => target,
      Err(err) => {
         log::warn!("media loop (voice) hook: {err}");
         return;
      },
   };

   // SAFETY: `target` is the original callee `is_ended` (`IsEndedFn`), while
   // `found.seek` and `found.play` match `SeekFn` and `PlayFn`.
   unsafe {
      let _ = ORIG_IS_ENDED.set(std::mem::transmute::<usize, IsEndedFn>(target));
      let _ = SEEK_FN.set(std::mem::transmute::<usize, SeekFn>(found.seek));
      let _ = PLAY_FN.set(std::mem::transmute::<usize, PlayFn>(found.play));
   }
}

/// Whether `target` was successfully prepared in this session.
pub fn ready(target: LoopTarget) -> bool {
   match target {
      LoopTarget::Video => VIDEO_PATCH.get().is_some(),
      LoopTarget::VoiceMessages => ORIG_IS_ENDED.get().is_some(),
   }
}

/// Applies the exact set of targets currently held by enabled plugins.
pub fn apply(targets: impl IntoIterator<Item = LoopTarget>) {
   let held = targets.into_iter().collect::<BTreeSet<_>>();
   set_video(held.contains(&LoopTarget::Video));
   VOICE_ACTIVE.store(held.contains(&LoopTarget::VoiceMessages), Ordering::Release);
}

fn set_video(enable: bool) {
   let Some(patch) = VIDEO_PATCH.get() else {
      return;
   };
   let mut active = VIDEO_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
   if *active == enable {
      return;
   }
   let bytes = if enable { patch.patched } else { patch.shipped };
   let Some(state) = phoenix_runtime::state() else {
      return;
   };
   // SAFETY: the locator patches one `Je` opcode byte (`0x84 -> 0x80` or
   // `0x74 -> 0x70`) inside an instruction already in `.text`.
   match unsafe { state.image.write_code(patch.site, &bytes[..patch.len]) } {
      Ok(()) => *active = enable,
      Err(err) => log::error!("media loop (video): {err}"),
   }
}

unsafe extern "C" fn voice_ended_detour(player: *const c_void) -> bool {
   let ended = ORIG_IS_ENDED
      .get()
      // SAFETY: `orig` is Discord's `is_ended` getter for `player`.
      .is_some_and(|orig| unsafe { orig(player) });
   if !ended || !VOICE_ACTIVE.load(Ordering::Acquire) {
      return ended;
   }
   let key = player as usize;
   let now = Instant::now();
   let should_restart = {
      let mut last = LAST_RESTART.lock().unwrap_or_else(PoisonError::into_inner);
      match *last {
         Some((prev, at)) if prev == key && now.duration_since(at) < RESTART_DEBOUNCE => false,
         _ => {
            *last = Some((key, now));
            true
         },
      }
   };
   if should_restart
      && let (Some(seek), Some(play)) = (SEEK_FN.get(), PLAY_FN.get())
   {
      // SAFETY: `seek` and `play` enqueue messages onto Discord's voice-message
      // audio player queue.
      unsafe {
         seek(0.0);
         play();
      }
   }
   false
}
