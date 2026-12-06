use std::cell::RefCell;

use exports::sunbird::plugin::ui_handler::Event;
use sunbird::plugin::{
   discord::{
      Interceptor,
      Method,
      Response,
      Route,
   },
   discord_write::intercept_responses,
   entities::Body,
   json::Value as Json,
   settings::{
      Kind,
      Spec,
      SwitchSpec,
      Value,
      define,
      get,
   },
   storage,
   types::Place,
   ui::{
      Align,
      Button,
      ButtonStyle,
      Component,
      Input,
      InputStyle,
      Mounted,
      Node,
      Space,
      Stack,
      Text,
      TextStyle,
      copy,
      open_page,
      toast,
   },
};
use sunbird_sdk::Api;

/// The colors the editor starts with.
const DEFAULT_PRIMARY: u32 = 0x5865_F2;
const DEFAULT_ACCENT: u32 = 0xEB45_9E;
const STORED_PRIMARY: &str = "primary";
const STORED_ACCENT: &str = "accent";

const TAG_PRIMARY: u32 = 1;
const TAG_ACCENT: u32 = 2;
const TAG_COPY: u32 = 3;

thread_local! {
   static INTERCEPTORS: RefCell<Vec<Interceptor>> = const { RefCell::new(Vec::new()) };
   /// The colors page, which closes when dropped.
   static PAGE: RefCell<Option<Mounted>> = const { RefCell::new(None) };
   /// The colors typed into that page.
   static DRAFT: RefCell<Option<(String, String)>> = const { RefCell::new(None) };
}

fn switch(key: &str, default: bool) -> bool {
   match get(key) {
      Value::Switch(on) => on,
      _ => default,
   }
}

fn colour(text: &str) -> Option<u32> {
   let text = text.trim().trim_start_matches('#');
   u32::from_str_radix(text, 16)
      .ok()
      .filter(|colour| *colour <= 0xFF_FFFF)
}

fn stored(key: &str, fallback: u32) -> u32 {
   storage::get(key)
      .and_then(|text| colour(text.trim_matches('"')))
      .unwrap_or(fallback)
}

fn chosen() -> (u32, u32) {
   (
      stored(STORED_PRIMARY, DEFAULT_PRIMARY),
      stored(STORED_ACCENT, DEFAULT_ACCENT),
   )
}

/// `[#primary,#accent]` as invisible text, which a bio can hold.
fn encode(primary: u32, accent: u32) -> String {
   let message = format!("[#{primary:06x},#{accent:06x}]");
   let hidden: String = message
      .chars()
      .filter(|ch| ('\u{20}'..='\u{7f}').contains(ch))
      .filter_map(|ch| char::from_u32(ch as u32 + 0xE0000))
      .collect();
   format!(" {hidden}")
}

/// The colors in the invisible text `bio` holds, if it has any.
fn decode(bio: &str) -> Option<[u32; 2]> {
   let mut ascii = String::new();
   for ch in bio.chars() {
      let code = ch as u32;
      if (0xE0000..=0xE007F).contains(&code) {
         ascii.push(char::from_u32(code - 0xE0000)?);
      }
   }
   let start = ascii.find("[#")? + 2;
   let (primary, rest) = ascii[start..].split_once(',')?;
   let accent = rest.strip_prefix('#')?.split_once(']')?.0;
   Some([colour(primary)?, colour(accent)?])
}

fn define_settings() {
   define(&[
      Spec {
         key:         "set".to_owned(),
         title:       "Set colors".to_owned(),
         description: Some("Choose the primary and accent colors to put in your bio".to_owned()),
         kind:        Kind::Button(None),
      },
      Spec {
         key:         "nitroFirst".to_owned(),
         title:       "Prefer Nitro colors".to_owned(),
         description: Some("Keep a profile's own theme colors when it has them".to_owned()),
         kind:        Kind::Switch(SwitchSpec {
            default: true,
            holds:   None,
         }),
      },
   ]);
}

fn stack(gap: Space, align: Align) -> Stack {
   Stack {
      gap,
      align,
      wrap: false,
   }
}

fn text_node(value: &str, style: TextStyle, tag: u32) -> Result<Node, String> {
   Node::create(
      tag,
      &Component::Text(Text {
         value: value.to_owned(),
         style,
         color: None,
      }),
   )
   .map_err(|err| err.name().to_owned())
}

fn input_node(tag: u32, initial: String, placeholder: &str) -> Result<Node, String> {
   Node::create(
      tag,
      &Component::Input(Input {
         initial,
         placeholder: placeholder.to_owned(),
         style: InputStyle::Plain,
         multiline: false,
      }),
   )
   .map_err(|err| err.name().to_owned())
}

fn button_node(label: &str, style: ButtonStyle, tag: u32) -> Result<Node, String> {
   Node::create(
      tag,
      &Component::Button(Button {
         label: label.to_owned(),
         icon: None,
         style,
         active: false,
         disabled: false,
      }),
   )
   .map_err(|err| err.name().to_owned())
}

/// Opens the page with the two color inputs and the Copy button.
fn open_editor() -> Result<(), String> {
   let (primary, accent) = chosen();
   let (primary, accent) = (format!("{primary:06x}"), format!("{accent:06x}"));
   DRAFT.set(Some((primary.clone(), accent.clone())));
   let root = Node::create(0, &Component::Column(stack(Space::Md, Align::Stretch)))
      .map_err(|err| err.name().to_owned())?;
   root.insert(&text_node("Primary color", TextStyle::Label, 10)?, None);
   root.insert(&input_node(TAG_PRIMARY, primary, "5865f2")?, None);
   root.insert(&text_node("Accent color", TextStyle::Label, 11)?, None);
   root.insert(&input_node(TAG_ACCENT, accent, "eb459e")?, None);
   root.insert(
      &button_node("Copy 3y3", ButtonStyle::Primary, TAG_COPY)?,
      None,
   );
   let page = open_page("FakeProfileThemes colors", &root).map_err(|err| err.name().to_owned())?;
   PAGE.with_borrow_mut(|held| *held = Some(page));
   Ok(())
}

fn draft() -> Option<(String, String)> {
   DRAFT.with_borrow(Clone::clone)
}

fn entered() -> Option<(u32, u32)> {
   let (primary, accent) = draft()?;
   Some((colour(&primary)?, colour(&accent)?))
}

fn bio_from(json: &Json, key: &str) -> Option<String> {
   json
      .get(key)
      .and_then(|profile| profile.get("bio"))
      .and_then(|bio| bio.text())
      .filter(|bio| !bio.is_empty())
}

struct FakeProfileThemes;

#[sunbird_sdk::plugin(
   grants: [discord_write],
   description: "Shows custom profile theme colors encoded in invisible 3y3 text in a bio",
   version: "1.0.0",
   author: "michei69",
)]
impl Plugin for FakeProfileThemes {
   async fn init() -> Result<(), String> {
      define_settings();
      INTERCEPTORS.with_borrow_mut(|held| {
         held.push(intercept_responses(0, &Route {
            method:   Some(Method::Get),
            endpoint: Api::Profile.into(),
         }));
      });
      Ok(())
   }

   async fn discord_rewrite_response(
      _tag: u32,
      _request: sunbird::plugin::discord::Request,
      status: u16,
      body: &Body,
   ) -> Option<Response> {
      if !(200..300).contains(&status) {
         return None;
      }
      let json = body.json()?;
      let existing = ["user_profile", "guild_member_profile"].iter().any(|key| {
         json
            .get(key)
            .and_then(|profile| profile.get("theme_colors"))
            .is_some_and(|colors| !colors.items().is_empty())
      });
      if switch("nitroFirst", true) && existing {
         return None;
      }
      let [primary, accent] = ["guild_member_profile", "user_profile", "user"]
         .iter()
         .find_map(|key| decode(&bio_from(&json, key)?))?;
      let colors = format!("[{primary},{accent}]");
      let mut changed = false;
      for key in ["user_profile", "guild_member_profile"] {
         if let Some(profile) = json.get(key) {
            changed |= profile.set("theme_colors", &colors);
         }
      }
      if json.get("user_profile").is_none() {
         changed |= json.set("user_profile", &format!("{{\"theme_colors\":{colors}}}"));
      }
      // Phoenix only draws theme colors for a Nitro profile, so a profile
      // wearing fake ones is presented as one. The badges and the account's
      // real premium state are untouched.
      if changed
         && json
            .get("premium_type")
            .and_then(|premium| premium.unsigned())
            .unwrap_or(0)
            == 0
      {
         json.set("premium_type", "2");
      }
      None
   }

   async fn setting_pressed(key: String) {
      if key == "set"
         && let Err(err) = open_editor()
      {
         toast(&format!("Could not open the colors page: {err}"));
      }
   }

   async fn ui_event(tag: u32, event: Event, _place: Place) {
      match event {
         Event::Input(text) => {
            DRAFT.with_borrow_mut(|draft| {
               if let Some((primary, accent)) = draft {
                  match tag {
                     TAG_PRIMARY => *primary = text,
                     TAG_ACCENT => *accent = text,
                     _ => {},
                  }
               }
            })
         },
         Event::Press if tag == TAG_COPY => {
            let Some((primary, accent)) = entered() else {
               toast("Colors must be six hex digits");
               return;
            };
            let primary_saved = storage::set(STORED_PRIMARY, &format!("\"{primary:06x}\""));
            let accent_saved = storage::set(STORED_ACCENT, &format!("\"{accent:06x}\""));
            copy(&encode(primary, accent));
            if primary_saved.is_err() || accent_saved.is_err() {
               toast("Copied 3y3 colors, but could not save them");
            } else {
               toast("Copied 3y3 colors");
            }
         },
         _ => {},
      }
   }
}
