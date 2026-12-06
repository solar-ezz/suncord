use std::{
   cell::{
      Cell,
      RefCell,
   },
   collections::HashMap,
};

use exports::sunbird::plugin::{
   discord_write_handler,
   ui_handler,
};
use sunbird::plugin::{
   discord::{
      Interceptor,
      Method,
      Request,
      Route,
      get,
   },
   discord_write::{
      Write,
      WriteMethod,
      intercept_requests,
      send,
   },
   entities::Body,
   gateway::{
      Filter,
      Payload,
      Subscription,
      subscribe,
   },
   host::{
      defer,
      running_on,
   },
   json::Value,
   log::{
      Level,
      write,
   },
   storage,
   tweaks::{
      Held,
      take,
   },
   types::{
      Icon,
      Place,
      Platform,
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
   Api,
   Event,
   Slot,
   Tweak,
};

const KEY: &str = "enabled";

#[derive(sunbird_sdk::Settings)]
struct Options {
   #[setting(
      key = "enabled",
      title = "Always super",
      description = "Send every reaction you add as a super reaction",
      default = true
   )]
   enabled:     bool,
   #[setting(
      key = "fallback",
      title = "Fall back to normal",
      description = "Send a normal reaction when Discord refuses a super one",
      default = true
   )]
   fallback:    bool,
   #[setting(
      key = "show_button",
      title = "Chat bar button",
      description = "Show the Always super button in the chat bar",
      default = true
   )]
   show_button: bool,
}

// A filled glyph filling the chat bar's 20px box, or the same struck through
// with a gap cut around the line, as Discord draws its off states.
fn glyph(path: &str, struck: bool) -> String {
   let (open, line) = if struck {
      (
         r##"<defs><mask id="cut"><rect width="24" height="24" fill="#fff"/><path d="M3 3 21 21" stroke="#000" stroke-width="5" stroke-linecap="round"/></mask></defs><g mask="url(#cut)">"##,
         r##"<path d="M3 3 21 21" stroke="#000" stroke-width="2" stroke-linecap="round"/>"##,
      )
   } else {
      ("<g>", "")
   };
   format!(
      r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><g>{open}<path fill="#000" fill-rule="evenodd" d="{path}"/></g>{line}</g></svg>"##
   )
}

// A large four-point sparkle with a small one at its upper right.
const SPARKLE: &str = concat!(
   "M10 3c.6 4.2 2.3 5.9 6.5 6.5-4.2.6-5.9 2.3-6.5 6.5-.6-4.2-2.3-5.9-6.5-6.5C7.7 8.9 9.4 7.2 10 \
    3Z",
   "M18 13c.3 2.2 1.3 3.2 3.5 3.5-2.2.3-3.2 1.3-3.5 3.5-.3-2.2-1.3-3.2-3.5-3.5 2.2-.3 3.2-1.3 ",
   "3.5-3.5Z",
);

fn look(on: bool) -> Component {
   let label = if on {
      "Always super (on)"
   } else {
      "Always super (off)"
   };
   Component::Button(Button {
      label:    label.to_owned(),
      icon:     Some(Icon::Svg(glyph(SPARKLE, !on))),
      style:    ButtonStyle::Icon,
      active:   on,
      disabled: false,
   })
}

fn mount_button(on: bool) -> Result<(), String> {
   if matches!(
      running_on(),
      Platform::Windows | Platform::Linux | Platform::Macos
   ) {
      let node = Node::create(0, &look(on))?;
      match mount(Slot::ComposerActions.name(), &node) {
         Ok(mounted) => {
            BUTTON.set(Some(Toggle {
               node,
               _mounted: mounted,
            }));
         },
         Err(err) => write(Level::Info, &format!("no composer button: {}", err.name())),
      }
   }
   Ok(())
}

/// The composer button and the mount that keeps it drawn.
struct Toggle {
   node:     Node,
   _mounted: Mounted,
}

/// How reactions become super ones on this host.
enum Mode {
   /// Discord sends them itself through the tweak, held while on.
   Native(Option<Held>),
   /// Each add is dropped and sent again as a super one from `deferred`.
   Resend {
      _reactions: Interceptor,
      pending:    HashMap<u64, String>,
      next:       u64,
   },
}

thread_local! {
   static ON: Cell<bool> = const { Cell::new(true) };
   /// Whether the account has Nitro, which Discord requires for super
   /// reactions, once `/users/@me` or READY said.
   static NITRO: Cell<Option<bool>> = const { Cell::new(None) };
   static BUTTON: RefCell<Option<Toggle>> = const { RefCell::new(None) };
   static MODE: RefCell<Option<Mode>> = const { RefCell::new(None) };
   static READY: RefCell<Option<Subscription>> = const { RefCell::new(None) };
}

/// Holds the tweak while on for a Nitro account. Without Nitro, Discord's
/// pane refuses a super reaction and adds nothing.
fn sync() {
   let wanted = ON.get() && NITRO.get() == Some(true);
   MODE.with_borrow_mut(|mode| {
      let Some(Mode::Native(held)) = mode else {
         return;
      };
      if !wanted {
         *held = None;
      } else if held.is_none() {
         match take(Tweak::SuperReactions.name()) {
            Ok(taken) => *held = Some(taken),
            Err(err) => write(Level::Warn, &format!("super reactions: {}", err.name())),
         }
      }
   });
}

fn set(on: bool) {
   ON.set(on);
   sync();
   if let Err(err) = storage::set(KEY, if on { "true" } else { "false" }) {
      write(Level::Warn, &format!("saving {KEY}: {}", err.name()));
   }
   BUTTON.with_borrow(|button| {
      if let Some(button) = button {
         let _ = button.node.update(&look(on));
      }
   });
}

fn learn_nitro(user: &Value) {
   NITRO.set(Some(
      user.get("premium_type").and_then(|kind| kind.unsigned()).unwrap_or(0) > 0,
   ));
   sync();
}

/// `path` with its query's `type` set to 1, which makes the reaction a super
/// one.
fn super_path(path: &str) -> String {
   let (bare, query) = path.split_once('?').unwrap_or((path, ""));
   let pairs = query
      .split('&')
      .filter(|pair| !pair.is_empty() && !pair.starts_with("type="))
      .chain(["type=1"])
      .collect::<Vec<_>>();
   format!("{bare}?{}", pairs.join("&"))
}

async fn put(path: String) -> bool {
   send(Write {
      method: WriteMethod::Put,
      path,
      body: None,
   })
   .await
   .is_ok_and(|response| (200..300).contains(&response.status))
}

async fn react(path: String) {
   if put(super_path(&path)).await {
      return;
   }
   if !Options::load().fallback {
      toast("Discord refused the super reaction");
   } else if put(path).await {
      toast("Discord refused the super reaction, so a normal one was sent");
   } else {
      toast("Could not add the reaction");
   }
}

struct AlwaysSuper;

#[sunbird_sdk::plugin(
   settings: Options,
   grants: [discord_write, gateway],
   description: "Sends every reaction you add as a super reaction",
   version: "1.0.0",
   author: "Vimjoyer",
)]
impl Plugin for AlwaysSuper {
   async fn init() -> Result<(), String> {
      let options = Options::load();
      ON.set(options.enabled);

      if options.show_button {
         mount_button(options.enabled)?;
      }

      let mode = match take(Tweak::SuperReactions.name()) {
         Ok(_) => Mode::Native(None),
         Err(_) => {
            Mode::Resend {
               _reactions: intercept_requests(0, &Route {
                  method:   Some(Method::Put),
                  endpoint: Api::Reaction.into(),
               }),
               pending:    HashMap::new(),
               next:       0,
            }
         },
      };
      MODE.set(Some(mode));

      let all = Filter {
         channel: None,
         guild:   None,
         author:  None,
      };
      READY.set(subscribe(0, Event::Ready.name(), all).ok());
      if let Ok(response) = get("/users/@me".to_owned()).await
         && (200..300).contains(&response.status)
         && let Some(user) = Value::parse(&response.body)
      {
         learn_nitro(&user);
      }
      Ok(())
   }

   async fn gateway_event(_tag: u32, payload: &Payload) {
      if let Some(user) = payload.json().get("user") {
         learn_nitro(&user);
      }
   }

   fn discord_request(
      _tag: u32,
      request: Request,
      _body: &Body,
   ) -> discord_write_handler::RequestVerdict {
      let already = request
         .query
         .iter()
         .any(|(key, value)| key == "type" && value == "1");
      if !ON.get() || already || NITRO.get() == Some(false) {
         return discord_write_handler::RequestVerdict::Keep;
      }
      let id = MODE.with_borrow_mut(|mode| {
         let Some(Mode::Resend { pending, next, .. }) = mode else {
            return None;
         };
         *next += 1;
         pending.insert(*next, request.path);
         Some(*next)
      });
      let Some(id) = id else {
         return discord_write_handler::RequestVerdict::Keep;
      };
      defer(0, id);
      discord_write_handler::RequestVerdict::Drop
   }

   async fn deferred(_tag: u32, id: u64) {
      let path = MODE.with_borrow_mut(|mode| {
         match mode {
            Some(Mode::Resend { pending, .. }) => pending.remove(&id),
            _ => None,
         }
      });
      if let Some(path) = path {
         react(path).await;
      }
   }

   async fn setting_changed(_key: OptionsKey, options: Options) {
      set(options.enabled);

      let shown = BUTTON.with_borrow(|button| button.is_some());
      if options.show_button && !shown {
         let _ = mount_button(ON.get());
      } else if !options.show_button && shown {
         BUTTON.with_borrow_mut(|button| drop(button.take()));
      }
   }

   async fn ui_event(_tag: u32, event: ui_handler::Event, _place: Place) {
      if let ui_handler::Event::Press = event {
         set(!ON.get());
         if ON.get() && NITRO.get() == Some(false) {
            toast("Super reactions need Nitro");
         }
      }
   }
}
