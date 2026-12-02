use std::cell::RefCell;

use sunbird::plugin::tweaks::{
   Held,
   take,
};
use sunbird_sdk::Tweak;

thread_local! {
   static HELD: RefCell<Option<Held>> = const { RefCell::new(None) };
}

struct FavoriteAnything;

#[sunbird_sdk::plugin(
   grants: [],
   description: "Adds the GIF favorite star to images, image links and videos (Windows, x86-64 Linux, Android media viewer)",
   version: "0.4.1",
   author: "TheUnrealZaka, Nouvborne",
)]
impl Plugin for FavoriteAnything {
   async fn init() -> Result<(), String> {
      let held = take(Tweak::FavoriteMedia.name())
         .map_err(|err| format!("Media favorite buttons are unavailable: {}", err.name()))?;
      HELD.set(Some(held));
      Ok(())
   }
}
