use std::cell::RefCell;

use suncord::plugin::tweaks::{Held, take};
use suncord_sdk::Tweak;

#[derive(suncord_sdk::Settings)]
struct Options {
   #[setting(
      key = "colorChatMessages",
      title = "Color chat messages",
      description = "Color message text using the author's highest colored server role",
      default = false
   )]
   color_chat_messages: bool,
   #[setting(
      key = "messageSaturation",
      title = "Message color intensity",
      description = "Amount of role color to mix into message text, from 0 to 100",
      default = 30.0
   )]
   message_saturation: f64,
}

thread_local! {
   static HELD: RefCell<Option<Held>> = const { RefCell::new(None) };
}

fn apply(options: Options) -> Result<(), String> {
   let held = if options.color_chat_messages {
      let percent = options.message_saturation.clamp(0.0, 100.0).round();
      let name = format!("{}-{percent:.0}", Tweak::ColorMessageBodiesByRole.name());
      Some(take(&name).map_err(|err| err.name().to_owned())?)
   } else {
      None
   };
   HELD.set(held);
   Ok(())
}

struct RoleColorEverywhere;

#[suncord_sdk::plugin(
   platform: "windows-x86_64",
   settings: Options,
   grants: [],
   unlisted: true,
   enabled: false,
   description: "Colors chat message text by the author's server role.",
   version: "0.1.0",
   author: "KingFish, lewisakura, AutumnVN, Kyuuhachi, jamesbt365 and Suncord contributors",
)]
impl Plugin for RoleColorEverywhere {
   async fn init() -> Result<(), String> {
      apply(Options::load())
   }

   async fn setting_changed(_key: OptionsKey, options: Options) {
      if let Err(err) = apply(options) {
         suncord::plugin::log::write(suncord::plugin::log::Level::Warn, &err);
      }
   }
}
