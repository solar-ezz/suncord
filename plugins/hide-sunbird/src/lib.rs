use std::cell::RefCell;

use exports::sunbird::plugin::{
   commands_handler::Outcome,
   ui_handler::Event,
};
use sunbird::plugin::{
   commands::{
      Command,
      register,
   },
   log::{
      Level,
      write,
   },
   storage,
   tweaks::{
      Held,
      take,
   },
   types::Place,
   ui::{
      Mounted,
      Shortcut,
      add_shortcut,
      toast,
   },
};
use sunbird_sdk::Tweak;

const STORED: &str = "hidden";

#[derive(sunbird_sdk::Settings)]
struct Options {
   #[setting(
      key = "shortcut",
      title = "Toggle with Ctrl+Shift+H",
      description = "While Discord is focused, on Desktop. /hidesunbird works everywhere",
      default = true
   )]
   shortcut: bool,
   #[setting(
      key = "remember",
      title = "Stay hidden after a restart",
      description = "Otherwise Sunbird's settings come back each time Discord starts",
      default = false
   )]
   remember: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, sunbird_sdk::Tag)]
enum Hook {
   Shortcut,
   Command,
}

thread_local! {
   static HIDDEN: RefCell<Option<Held>> = const { RefCell::new(None) };
   static SHORTCUT: RefCell<Option<Mounted>> = const { RefCell::new(None) };
   static COMMAND: RefCell<Option<Command>> = const { RefCell::new(None) };
}

fn remember(hidden: bool, remember: bool) {
   let stored = if hidden && remember { "true" } else { "false" };
   if let Err(err) = storage::set(STORED, stored) {
      write(Level::Warn, &format!("saving {STORED}: {}", err.name()));
   }
}

/// Hides Sunbird's entry or brings it back, and says which happened.
fn set_hidden(on: bool) -> Result<bool, String> {
   let hidden = HIDDEN.with_borrow_mut(|held| {
      match (on, held.is_some()) {
         (true, false) => *held = Some(take(Tweak::HideSunbird.name()).map_err(|err| err.name())?),
         (false, true) => *held = None,
         _ => {},
      }
      Ok::<_, &str>(held.is_some())
   })?;
   remember(hidden, Options::load().remember);
   Ok(hidden)
}

fn toggle() -> String {
   let hidden = HIDDEN.with_borrow(Option::is_some);
   match set_hidden(!hidden) {
      Ok(true) => "Sunbird is hidden. /hidesunbird brings it back".to_owned(),
      Ok(false) => "Sunbird is back in Settings".to_owned(),
      Err(err) => format!("Sunbird can't be hidden on this build: {err}"),
   }
}

fn sync_shortcut(on: bool) {
   if !on {
      SHORTCUT.set(None);
      return;
   }
   if SHORTCUT.with_borrow(Option::is_some) {
      return;
   }
   let shortcut = Shortcut {
      key:   "H".to_owned(),
      ctrl:  true,
      shift: true,
      alt:   false,
   };
   // Phones have no shortcuts and use the command alone.
   if let Ok(held) = add_shortcut(Hook::Shortcut.into(), &shortcut) {
      SHORTCUT.set(Some(held));
   }
}

struct HideSunbird;

#[sunbird_sdk::plugin(
   tags: Hook,
   settings: Options,
   grants: [],
   description: "Hides Sunbird's entry in Discord's settings for screenshots, toggled with /hidesunbird or Ctrl+Shift+H",
   version: "0.1.0",
   author: "Prarambha369",
   enabled: false,
)]
impl Plugin for HideSunbird {
   async fn init() -> Result<(), String> {
      let options = Options::load();
      sync_shortcut(options.shortcut);
      match register(
         Hook::Command.into(),
         "hidesunbird",
         "Hide Sunbird's entry in Settings, or bring it back",
         None,
      ) {
         Ok(command) => COMMAND.set(Some(command)),
         Err(err) => {
            write(
               Level::Warn,
               &format!("hide-sunbird: no command: {}", err.name()),
            )
         },
      }
      if options.remember && storage::get(STORED).as_deref() == Some("true") {
         // Hidden with no way to toggle, Sunbird's settings (and this plugin's
         // switch) would be out of reach.
         let control =
            COMMAND.with_borrow(Option::is_some) || SHORTCUT.with_borrow(Option::is_some);
         if !control {
            write(
               Level::Warn,
               "hide-sunbird: no command or shortcut, so Sunbird stays shown",
            );
         } else if let Err(err) = set_hidden(true) {
            write(Level::Warn, &format!("hide-sunbird: {err}"));
         }
      }
      Ok(())
   }

   async fn setting_changed(key: OptionsKey, options: Options) {
      match key {
         OptionsKey::Shortcut => sync_shortcut(options.shortcut),
         OptionsKey::Remember => remember(HIDDEN.with_borrow(Option::is_some), options.remember),
      }
   }

   async fn ui_event(tag: Hook, event: Event, _place: Place) {
      if tag == Hook::Shortcut && matches!(event, Event::Press) {
         toast(&toggle());
      }
   }

   async fn command(_tag: Hook, _args: String, _place: Place) -> Outcome {
      toast(&toggle());
      Outcome::None
   }
}
