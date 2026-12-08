//! Looping playback hooks for video attachments (`VideoPlayer`) and voice
//! messages (`voice-message`), exposed via `phoenix.ui.loopMedia`.

use crate::{
   Found,
   index::{
      Func,
      Index,
      Isa,
      Native,
      Op,
      Reg,
      Step,
   },
   locate::CodePatch,
};

/// `VideoPlayer::loop_playback` field offset inside `VideoPlayer` (`self + 0x114`).
const VIDEO_LOOP_FLAG: isize = 0x114;
/// Commands sent to the voice-message audio player worker (`0x1444d9f95`).
const VOICE_CMD_PLAY: u64 = 0x8000_0000_0000_0001;
const VOICE_CMD_SEEK: u64 = 0x8000_0000_0000_0002;

/// Call targets needed to loop finished voice messages during render without
/// affecting manual play/pause toggles.
#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
pub struct VoiceLoop {
   /// The `call is_ended` instruction inside the voice-message render frame.
   pub render_call: usize,
   /// `fn(player: *const c_void) -> bool`, reading the player's ended flag.
   pub is_ended:    usize,
   /// `fn(seconds: f64)`, queuing a seek on the active voice-message player.
   pub seek:        usize,
   /// `fn()`, queuing play on the active voice-message player.
   pub play:        usize,
}

/// The `loop == false` branch in `VideoPlayer`'s end-of-playback handler,
/// patched so playback always seeks back to 0.0 and resumes.
///
/// `VideoPlayer`'s event handler loads `"video: VP9 loop has an alpha plane"`.
/// Inside its end-of-playback arm, it checks `byte [player + 0x114] == 0` and
/// branches to stop; patching that `je` to `jo` (`cmp ..., 0` always clears
/// `OF`) makes every video take the native `seek(0.0)` + `play()` loop path.
pub fn video_loop(ix: &Index<'_>) -> Found<CodePatch> {
   let handler = ix
      .literal(b"video: VP9 loop has an alpha plane")
      .one("VideoPlayer event handler")?;
   let steps = handler.steps();
   let mut matches = steps
      .windows(2)
      .filter_map(|pair| {
         match (pair[0].op, pair[1].op) {
            (
               Op::CmpMem {
                  offset: VIDEO_LOOP_FLAG,
                  size: 1,
                  value: 0,
                  ..
               },
               Op::Branch(_),
            ) => Some(pair[1]),
            _ => None,
         }
      })
      .collect::<Vec<_>>();
   matches.dedup_by_key(|step| step.at);
   let branch = crate::one("VideoPlayer loop branch", &matches)?;
   match ix.isa {
      #[cfg(desktop_locators)]
      Isa::X86_64 { .. } => x86_je_to_jo(ix, branch),
      _ => Err("video loop is only supported on x86-64 desktop builds".into()),
   }
}

/// The `is_ended` check inside voice-message render along with `seek` and
/// `play` helpers from the voice-message toggle handler.
///
/// Voice-message render and toggle both call two tiny `[rcx + off]` byte
/// getters with two call sites each: `is_paused` (`[+0x29]`) and `is_ended`
/// (`[+0x28]`). In render, `is_paused` runs first and `is_ended` runs later;
/// in toggle, `is_ended` is checked first and `is_paused` second. Requiring
/// that exact pair selects `is_ended` uniquely.
pub fn voice_loop(ix: &Index<'_>) -> Found<VoiceLoop> {
   struct Candidate {
      found:       VoiceLoop,
      toggle_call: usize,
   }

   let mut candidates = Vec::<Candidate>::new();
   for func in ix.literal(b"voice-message").iter().copied() {
      let steps = func.steps();
      for step in &steps {
         let Op::Call(is_ended) = step.op else {
            continue;
         };
         let Some(ended_fn) = ix.function(is_ended) else {
            continue;
         };
         if !looks_like_ended_getter(ended_fn) {
            continue;
         }
         let sites = ix.call_sites(is_ended);
         if sites.len() != 2 {
            continue;
         }
         let Some(other_site) = sites.iter().copied().find(|&s| s != step.at) else {
            continue;
         };
         let Some(toggle) = ix.function(other_site) else {
            continue;
         };
         if toggle.start == func.start {
            continue;
         }
         if let Some((seek, play)) = find_seek_and_play(ix, toggle) {
            candidates.push(Candidate {
               found:       VoiceLoop {
                  render_call: step.at,
                  is_ended,
                  seek,
                  play,
               },
               toggle_call: other_site,
            });
         }
      }
   }
   candidates.sort_by_key(|c| c.found.render_call);
   candidates.dedup_by_key(|c| c.found.render_call);
   let found = match &candidates[..] {
      [paused, ended] if paused.toggle_call > ended.toggle_call => ended.found,
      [only] => only.found,
      _ => {
         return Err(format!(
            "voice-message loop matched {} ambiguous candidates",
            candidates.len()
         ));
      },
   };
   if !matches!(ix.image.read(found.render_call, 1), Some(&[0xE8])) {
      return Err(format!(
         "voice-message call at {:#x} is not a direct rel32 call",
         found.render_call
      ));
   }
   Ok(found)
}

fn looks_like_ended_getter(func: Func<'_>) -> bool {
   let steps = func.steps();
   if steps.is_empty() || steps.len() > 6 {
      return false;
   }
   let has_byte_load = steps
      .iter()
      .any(|step| matches!(step.op, Op::Load { size: 1, .. }));
   let ends_with_ret = matches!(steps.last().map(|s| s.op), Some(Op::Ret));
   has_byte_load && ends_with_ret
}

fn find_seek_and_play(ix: &Index<'_>, toggle: Func<'_>) -> Option<(usize, usize)> {
   let mut seek = None;
   let mut play = None;
   for callee in toggle.calls() {
      let Some(func) = ix.function(callee) else {
         continue;
      };
      let steps = func.steps();
      if steps.len() > 12 {
         continue;
      }
      if steps
         .iter()
         .any(|step| matches!(step.op, Op::Imm { value: VOICE_CMD_SEEK, .. }))
      {
         seek = Some(callee);
      } else if steps
         .iter()
         .any(|step| matches!(step.op, Op::Imm { value: VOICE_CMD_PLAY, .. }))
      {
         play = Some(callee);
      }
   }
   Some((seek?, play?))
}

/// Rewrites `je` (`0F 84` or `74`) to `jo` (`0F 80` or `70`) so the branch is
/// never taken after `cmp ..., 0` (which always clears `OF`).
#[cfg(desktop_locators)]
fn x86_je_to_jo(ix: &Index<'_>, branch: Step) -> Found<CodePatch> {
   let Native::X86(mnemonic) = branch.native else {
      return Err(format!("{:#x} is not x86", branch.at));
   };
   if mnemonic != iced_x86::Mnemonic::Je {
      return Err(format!("{:#x} is {mnemonic:?}, expected Je", branch.at));
   }
   let _: Reg = 0;
   match ix.image.read(branch.at, 2) {
      Some(&[0x0F, 0x84]) => CodePatch::at(ix, branch.at + 1, &[0x80]),
      Some(&[0x74, _]) => CodePatch::at(ix, branch.at, &[0x70]),
      _ => Err(format!("{:#x} has unexpected Je encoding", branch.at)),
   }
}
