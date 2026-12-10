use std::cell::RefCell;

use sunbird::plugin::{
   host,
   ui::{
      Mounted,
      on_voice_join,
      toast,
   },
};

#[derive(sunbird_sdk::Settings)]
struct Options {
   #[setting(
      key = "windowMs",
      title = "Double-click window (ms)",
      description = "Maximum time between two clicks on the same voice channel to join it",
      default = 500.0
   )]
   window_ms: f64,
   #[setting(
      key = "showHint",
      title = "Show hint on single click",
      description = "Show a short toast when a single click on a voice channel is ignored",
      default = false
   )]
   show_hint: bool,
}

thread_local! {
   static HOOK: RefCell<Option<Mounted>> = const { RefCell::new(None) };
   static LAST_CLICK: RefCell<Option<(u64, u64)>> = const { RefCell::new(None) };
}

struct DoubleClickVoiceChannel;

#[sunbird_sdk::plugin(
   platform: "desktop",
   settings: Options,
   grants: [],
   description: "Requires double-clicking a voice channel to join it instead of a single click (Desktop)",
   version: "0.1.0",
   author: "BitokuSH",
)]
impl Plugin for DoubleClickVoiceChannel {
   async fn init() -> Result<(), String> {
      let hook = on_voice_join(0).map_err(|err| {
         format!(
            "voice channels still join on a single click here: {}",
            err.name()
         )
      })?;
      HOOK.set(Some(hook));
      Ok(())
   }

   fn voice_join(_tag: u32, channel: u64) -> bool {
      let options = Options::load();
      let window = if options.window_ms.is_finite() && options.window_ms > 0.0 {
         options.window_ms.round() as u64
      } else {
         500
      };
      let now = host::now();
      let is_double = LAST_CLICK.with_borrow_mut(|last| {
         if let Some((prev_channel, prev_at)) = *last
            && prev_channel == channel
            && now.checked_sub(prev_at).is_some_and(|elapsed| elapsed <= window)
         {
            *last = None;
            return true;
         }
         *last = Some((channel, now));
         false
      });
      if !is_double && options.show_hint {
         toast("Double-click to join voice channel");
      }
      is_double
   }
}
