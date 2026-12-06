use std::cell::RefCell;

use sunbird::plugin::{
   log::{
      Level,
      write,
   },
   settings::{
      self,
      Choice,
      Kind,
      Select,
      Spec,
      Value,
   },
   tweaks::{
      Held,
      take,
   },
};

/// Kept from the number box, so a volume set there still applies.
const VOLUME: &str = "volume";

thread_local! {
   static HELD: RefCell<Option<Held>> = const { RefCell::new(None) };
}

/// A dropdown, since the plugin page's number box doesn't save what's typed
/// into it.
fn define() {
   let options = (0..=100)
      .step_by(5)
      .map(|percent| {
         let label = match percent {
            0 => "0% (muted)".to_owned(),
            100 => "100% (unchanged)".to_owned(),
            _ => format!("{percent}%"),
         };
         Choice {
            value: percent.to_string(),
            label,
         }
      })
      .collect();
   settings::define(&[Spec {
      key:         VOLUME.to_owned(),
      title:       "Volume".to_owned(),
      description: Some("How loud notification, call and other app sounds play".to_owned()),
      kind:        Kind::Select(Select {
         options,
         default: "50".to_owned(),
      }),
   }]);
}

/// The dropdown saves text, and the number box before it saved a number.
fn volume() -> u8 {
   let volume = match settings::get(VOLUME) {
      Value::Number(number) => number,
      Value::Text(text) => text.trim().parse().unwrap_or(50.0),
      _ => 50.0,
   };
   if volume.is_nan() {
      return 50;
   }
   #[expect(
      clippy::cast_possible_truncation,
      clippy::cast_sign_loss,
      reason = "clamped to 0..=100 first"
   )]
   let percent = volume.round().clamp(0.0, 100.0) as u8;
   percent
}

fn apply() {
   match take(&sunbird_sdk::sound_volume(volume())) {
      Ok(held) => HELD.set(Some(held)),
      Err(err) => write(Level::Warn, &format!("notification volume: {}", err.name())),
   }
}

struct NotificationVolume;

#[sunbird_sdk::plugin(
   platform: "desktop",
   grants: [],
   description: "Plays notification, call and other app sounds quieter",
   version: "0.2.0",
   author: "verstummter",
)]
impl Plugin for NotificationVolume {
   async fn init() -> Result<(), String> {
      define();
      apply();
      Ok(())
   }

   async fn setting_changed(key: String, _value: Value) {
      if key == VOLUME {
         apply();
      }
   }
}
