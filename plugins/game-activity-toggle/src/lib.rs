use std::cell::{
   Cell,
   RefCell,
};

use exports::sunbird::plugin::ui_handler;
use sunbird::plugin::{
   discord_write::command,
   gateway::{
      Filter,
      Payload,
      Subscription,
      subscribe,
   },
   json::Value,
   log::{
      Level,
      write,
   },
   types::{
      Icon,
      Place,
   },
   ui::{
      Button,
      ButtonStyle,
      Component,
      Mounted,
      Node,
      mount,
      toast,
   },
};
use sunbird_sdk::{
   Event,
   Slot,
};

const SETTING_KEY: &str = "status.show_current_game";

const GAMEPAD: &str = concat!(
   "M7 6h10a5 5 0 0 1 4.9 4l1 5.2a3 3 0 0 1-5.1 2.6L15.6 16H8.4l-2.2 1.8A3 3 0 0 1 1.1 ",
   "15.2l1-5.2A5 5 0 0 1 7 6Z",
   "M6 8.5h2V10h1.5v2H8v1.5H6V12H4.5v-2H6Z",
   "M16 8.9a1.1 1.1 0 1 1 0 2.2a1.1 1.1 0 1 1 0-2.2Z",
   "M18.5 11.4a1.1 1.1 0 1 1 0 2.2a1.1 1.1 0 1 1 0-2.2Z",
);

#[derive(Clone, Copy, PartialEq, Eq, sunbird_sdk::Tag)]
enum Hook {
   Press,
   Ready,
   SettingsUpdate,
}

fn draw_glyph(shown: bool) -> String {
   let (open, line) = if shown {
      ("<g>", "")
   } else {
      (
         r##"<defs><mask id="cut"><rect width="24" height="24" fill="#fff"/><path d="M3 3 21 21" stroke="#000" stroke-width="5" stroke-linecap="round"/></mask></defs><g mask="url(#cut)">"##,
         r##"<path d="M3 3 21 21" stroke="#000" stroke-width="2" stroke-linecap="round"/>"##,
      )
   };
   format!(
      r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><g>{open}<path fill="#000" fill-rule="evenodd" d="{GAMEPAD}"/></g>{line}</g></svg>"##
   )
}

fn build_button(shown: bool) -> Component {
   let label = if shown {
      "Hide game activity"
   } else {
      "Show game activity"
   };
   Component::Button(Button {
      label:    label.to_owned(),
      icon:     Some(Icon::Svg(draw_glyph(shown))),
      style:    ButtonStyle::Icon,
      active:   false,
      disabled: false,
   })
}

struct Toggle {
   node:     Node,
   _mounted: Mounted,
}

thread_local! {
   static SHOWN: Cell<bool> = const { Cell::new(true) };
   static IS_BUSY: Cell<bool> = const { Cell::new(false) };
   static BUTTON: RefCell<Option<Toggle>> = const { RefCell::new(None) };
   static HOOKS: RefCell<Vec<Subscription>> = const { RefCell::new(Vec::new()) };
}

fn show(shown: bool) {
   SHOWN.set(shown);
   BUTTON.with_borrow(|button| {
      if let Some(button) = button {
         let _ = button.node.update(&build_button(shown));
      }
   });
}

async fn refresh() {
   let settings = match command("get_settings".to_owned(), "{}".to_owned()).await {
      Ok(settings) => settings,
      Err(err) => {
         write(Level::Warn, &format!("reading settings: {err}"));
         return;
      },
   };
   match Value::parse(&settings)
      .and_then(|settings| settings.get("show_current_game"))
      .and_then(|shown| shown.boolean())
   {
      Some(shown) => show(shown),
      None => write(Level::Warn, "reading settings: no show_current_game"),
   }
}

async fn toggle() {
   if IS_BUSY.replace(true) {
      return;
   }
   let wanted = !SHOWN.get();
   show(wanted);
   let args = format!(r#"{{"key":"{SETTING_KEY}","value":{wanted}}}"#);
   match command("set_setting".to_owned(), args).await {
      Ok(_) => refresh().await,
      Err(err) => {
         show(!wanted);
         toast(&format!("Could not change game activity ({err})"));
      },
   }
   IS_BUSY.set(false);
}

struct GameActivityToggle;

#[sunbird_sdk::plugin(
   grants: [discord_write, gateway],
   description: "Adds a game activity button next to Mute button (Desktop)",
   version: "1.0.0",
   author: "yeongaori",
   platform: "desktop",
   tags: Hook,
)]
impl Plugin for GameActivityToggle {
   async fn init() -> Result<(), String> {
      let node = Node::create(Hook::Press.into(), &build_button(SHOWN.get()))?;
      let mounted = mount(Slot::AccountActions.name(), &node)?;
      BUTTON.set(Some(Toggle {
         node,
         _mounted: mounted,
      }));

      let all = Filter {
         channel: None,
         guild:   None,
         author:  None,
      };
      let mut hooks = Vec::new();
      for (hook, event) in [
         (Hook::Ready, Event::Ready.name()),
         (Hook::SettingsUpdate, Event::UserSettingsProtoUpdate.name()),
      ] {
         match subscribe(hook.into(), event, all) {
            Ok(subscription) => hooks.push(subscription),
            Err(err) => write(Level::Warn, &format!("{event} is not tracked: {err:?}")),
         }
      }
      HOOKS.set(hooks);

      refresh().await;
      Ok(())
   }

   async fn gateway_event(tag: Hook, _payload: &Payload) {
      match tag {
         Hook::Ready | Hook::SettingsUpdate => refresh().await,
         Hook::Press => {},
      }
   }

   async fn ui_event(_tag: Hook, event: ui_handler::Event, _place: Place) {
      if matches!(event, ui_handler::Event::Press) {
         toggle().await;
      }
   }
}

