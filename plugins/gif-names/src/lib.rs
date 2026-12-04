use std::cell::RefCell;

use exports::sunbird::plugin::{
   commands_handler::Outcome,
   messages_handler::Verdict,
   ui_handler::Event,
};
use sunbird::plugin::{
   commands::{
      Command,
      register,
   },
   entities::Message,
   json::Value,
   messages::{
      SendHook,
      hook_send,
   },
   settings::{
      self,
      Kind,
      Spec,
      SwitchSpec,
   },
   storage,
   types::{
      Icon,
      Place,
   },
   ui::{
      Action,
      Align,
      Button,
      ButtonStyle,
      Choice,
      Completion,
      Completions,
      Component,
      GifAction,
      Image,
      Input,
      InputStyle,
      MessageAction,
      Mounted,
      Node,
      PickedGif,
      Scroll,
      Space,
      Stack,
      Text,
      TextStyle,
      add_completions,
      add_gif_action,
      add_message_action,
      copy,
      insert_composer,
      open_page,
      toast,
   },
};

#[derive(Clone, sunbird_sdk::FromJson, sunbird_sdk::ToJson)]
struct Gif {
   name:    String,
   /// What a message sends, like a Tenor page or a GIF attachment's link.
   url:     String,
   /// A still or animated picture of it on Discord's media proxy, for the
   /// library.
   preview: String,
   /// 0 when unknown.
   #[json(default)]
   width:   u32,
   #[json(default)]
   height:  u32,
}

/// Where the library lives in the plugin's storage.
const STORED: &str = "gifs";
const LONGEST_NAME: usize = 32;

const NAME: u32 = 1;
const SAVE: u32 = 2;
const SEARCH: u32 = 3;
const NAMING: u32 = 4;
const LIBRARY: u32 = 5;
const GIF_COMMAND: u32 = 6;
const LIBRARY_COMMAND: u32 = 7;
const SENDING: u32 = 8;
const SEND_KEY: &str = "replace";
const OPEN_KEY: &str = "library";
/// Library rows, `ROWS + index * 4 + what`.
const ROWS: u32 = 1000;

#[derive(Clone, Copy)]
enum RowAction {
   Insert,
   Copy,
   Rename,
   Delete,
}

impl RowAction {
   const ALL: [Self; 4] = [Self::Insert, Self::Copy, Self::Rename, Self::Delete];

   const fn tag(self, index: u32) -> u32 {
      ROWS + index * 4 + self as u32
   }

   fn of(tag: u32) -> Option<(usize, Self)> {
      let offset = tag.checked_sub(ROWS)?;
      let index = usize::try_from(offset / 4).ok()?;
      Some((index, *Self::ALL.get(usize::try_from(offset % 4).ok()?)?))
   }
}

/// The page naming one GIF.
struct Naming {
   _mounted: Mounted,
   gif:      Gif,
   /// The name it had, when renaming.
   renaming: Option<String>,
   draft:    String,
   hint:     Node,
}

/// The library page, with its list redrawn as the search changes.
struct Library {
   _mounted: Mounted,
   root:     Node,
   list:     Node,
   search:   String,
   /// The GIFs the list shows, in row order.
   shown:    Vec<String>,
}

#[derive(Default)]
struct Held {
   _name:   Option<Action>,
   _picker: Option<GifAction>,
   _send:   Option<SendHook>,
   _gif:    Option<Command>,
   _gifs:   Option<Command>,
   naming:  Option<Naming>,
   library: Option<Library>,
}

thread_local! {
   static HELD: RefCell<Held> = RefCell::new(Held::default());
   static COMPLETIONS: RefCell<Option<Completions>> = const { RefCell::new(None) };
}

fn load() -> Vec<Gif> {
   storage::get(STORED)
      .and_then(|json| Vec::<Gif>::parse(&json))
      .unwrap_or_default()
}

fn store(gifs: &[Gif]) -> bool {
   let stored = storage::set(STORED, &gifs.to_vec().to_json()).is_ok();
   if stored {
      offer(gifs);
   }
   stored
}

/// Offers every name in the message box's `:` autocomplete, on Desktop.
fn offer(gifs: &[Gif]) {
   let rows: Vec<Completion> = gifs
      .iter()
      .map(|gif| {
         Completion {
            name:   gif.name.clone(),
            insert: format!(":{}:", gif.name),
         }
      })
      .collect();
   COMPLETIONS.set(add_completions(&rows).ok());
}

fn find(name: &str) -> Option<Gif> {
   let name = name.to_lowercase();
   load().into_iter().find(|gif| gif.name == name)
}

/// The name as saved, or why it can't be one.
fn clean(name: &str) -> Result<String, String> {
   let name = name.trim().trim_matches(':').to_lowercase();
   if name.is_empty() {
      return Err("Type a name first".to_owned());
   }
   if name.len() > LONGEST_NAME {
      return Err(format!("Names fit in {LONGEST_NAME} characters"));
   }
   if !name
      .chars()
      .all(|char| char.is_ascii_alphanumeric() || matches!(char, '_' | '-'))
   {
      return Err("Use letters, digits, _ and - only".to_owned());
   }
   Ok(name)
}

/// A name from the GIF's link, like `jolly-santa` from a Tenor page.
fn suggest(url: &str) -> String {
   let last = url
      .split(['?', '#'])
      .next()
      .unwrap_or_default()
      .trim_end_matches('/')
      .rsplit('/')
      .next()
      .unwrap_or_default();
   let words: Vec<&str> = last
      .trim_end_matches(".gif")
      .split(['-', '_', '.'])
      .filter(|word| {
         !word.is_empty() && *word != "gif" && !word.chars().all(|char| char.is_ascii_digit())
      })
      .take(2)
      .collect();
   clean(&words.join("-")).unwrap_or_default()
}

fn text(field: Option<Value>) -> Option<String> {
   field?.text().filter(|text| !text.is_empty())
}

/// The first GIF in a message: a GIF embed, else a GIF attachment, else a
/// linked `.gif`.
fn gif_of(message: &Value) -> Option<Gif> {
   let size = |media: &Value| {
      let side = |key: &str| {
         media
            .get(key)
            .and_then(|side| side.unsigned())
            .and_then(|side| u32::try_from(side).ok())
            .unwrap_or(0)
      };
      (side("width"), side("height"))
   };
   let embeds = message
      .get("embeds")
      .map(|list| list.items())
      .unwrap_or_default();
   let embedded = embeds.iter().find_map(|embed| {
      let kind = text(embed.get("type"))?;
      let url = text(embed.get("url"))?;
      let media = embed.get("thumbnail").or_else(|| embed.get("video"));
      let preview = media
         .as_ref()
         .and_then(|media| text(media.get("proxy_url")));
      let (width, height) = media.as_ref().map_or((0, 0), size);
      match kind.as_str() {
         "gifv" => Some((url, preview?, width, height)),
         "image" if url.to_lowercase().contains(".gif") => {
            Some((url.clone(), preview.unwrap_or(url), width, height))
         },
         _ => None,
      }
   });
   let attached = || {
      message
         .get("attachments")?
         .items()
         .into_iter()
         .find_map(|attachment| {
            let gif = text(attachment.get("content_type")).as_deref() == Some("image/gif");
            let (width, height) = size(&attachment);
            gif.then(|| {
               Some((
                  text(attachment.get("url"))?,
                  text(attachment.get("proxy_url"))?,
                  width,
                  height,
               ))
            })?
         })
   };
   let (url, preview, width, height) = embedded.or_else(attached)?;
   Some(Gif {
      name: suggest(&url),
      url,
      preview,
      width,
      height,
   })
}

fn node(tag: u32, component: &Component) -> Option<Node> {
   Node::create(tag, component).ok()
}

const fn stack(gap: Space, align: Align) -> Stack {
   Stack {
      gap,
      align,
      wrap: false,
   }
}

fn label(value: &str, style: TextStyle) -> Option<Node> {
   node(
      0,
      &Component::Text(Text {
         value: value.to_owned(),
         style,
         color: None,
      }),
   )
}

fn button(tag: u32, label: &str, icon: Option<&str>, style: ButtonStyle) -> Option<Node> {
   node(
      tag,
      &Component::Button(Button {
         label: label.to_owned(),
         icon: icon.map(|icon| Icon::Mana(icon.to_owned())),
         style,
         active: false,
         disabled: false,
      }),
   )
}

/// `gif`'s preview fit inside `width` by `height`, keeping its shape when it is
/// known.
fn picture(gif: &Gif, width: u32, height: u32) -> Option<Node> {
   let (width, height) = if gif.width == 0 || gif.height == 0 {
      (width, height)
   } else {
      let scale =
         (f64::from(width) / f64::from(gif.width)).min(f64::from(height) / f64::from(gif.height));
      #[expect(
         clippy::cast_possible_truncation,
         clippy::cast_sign_loss,
         reason = "at most the box it fits in"
      )]
      let fit = |side: u32| (f64::from(side) * scale).round().max(1.0) as u32;
      (fit(gif.width), fit(gif.height))
   };
   node(
      0,
      &Component::Image(Image {
         url: gif.preview.clone(),
         width,
         height,
      }),
   )
}

fn usage(name: &str) -> String {
   if name.is_empty() {
      "Type the name between colons in a message to send this GIF".to_owned()
   } else {
      format!("Type :{name}: in a message to send this GIF")
   }
}

/// Opens the page that names `gif`, or renames it when it has a name.
fn open_naming(gif: Gif, renaming: Option<String>) -> Option<()> {
   let root = node(NAMING, &Component::Column(stack(Space::Md, Align::Stretch)))?;
   if let Some(preview) = picture(&gif, 320, 200) {
      root.insert(&preview, None);
   }
   let draft = gif.name.clone();
   let input = node(
      NAME,
      &Component::Input(Input {
         initial:     draft.clone(),
         placeholder: "Name, like jolly".to_owned(),
         style:       InputStyle::Plain,
         multiline:   false,
      }),
   )?;
   root.insert(&input, None);
   let hint = label(&usage(&draft), TextStyle::Muted)?;
   root.insert(&hint, None);
   let save = button(SAVE, "Save", Some("CheckmarkLarge"), ButtonStyle::Primary)?;
   root.insert(&save, None);
   let title = if renaming.is_some() {
      "Rename GIF"
   } else {
      "Name This GIF"
   };
   let mounted = open_page(title, &root).ok()?;
   HELD.with_borrow_mut(|held| {
      held.naming = Some(Naming {
         _mounted: mounted,
         gif,
         renaming,
         draft,
         hint,
      });
   });
   Some(())
}

fn set_hint(hint: &Node, value: &str, style: TextStyle) {
   let _ = hint.update(&Component::Text(Text {
      value: value.to_owned(),
      style,
      color: None,
   }));
}

fn save_naming() {
   let Some((mut gif, renaming, draft)) = HELD.with_borrow(|held| {
      let naming = held.naming.as_ref()?;
      Some((
         naming.gif.clone(),
         naming.renaming.clone(),
         naming.draft.clone(),
      ))
   }) else {
      return;
   };
   let name = match clean(&draft) {
      Ok(name) => name,
      Err(err) => {
         HELD.with_borrow(|held| {
            if let Some(naming) = &held.naming {
               set_hint(&naming.hint, &err, TextStyle::Body);
            }
         });
         return;
      },
   };
   let mut gifs = load();
   let taken = gifs
      .iter()
      .any(|other| other.name == name && renaming.as_deref() != Some(name.as_str()));
   if taken {
      HELD.with_borrow(|held| {
         if let Some(naming) = &held.naming {
            set_hint(&naming.hint, &format!(":{name}: is taken"), TextStyle::Body);
         }
      });
      return;
   }
   gif.name.clone_from(&name);
   match renaming.and_then(|old| gifs.iter().position(|other| other.name == old)) {
      Some(at) => gifs[at] = gif,
      None => gifs.push(gif),
   }
   if !store(&gifs) {
      toast("Could not save the GIF");
      return;
   }
   HELD.with_borrow_mut(|held| held.naming = None);
   toast(&format!("Saved as :{name}:"));
   redraw_library();
}

fn library_rows(gifs: &[Gif], search: &str) -> Option<(Node, Vec<String>)> {
   let list = node(0, &Component::Column(stack(Space::Sm, Align::Stretch)))?;
   let search = search.trim().to_lowercase();
   let shown: Vec<&Gif> = gifs
      .iter()
      .filter(|gif| search.is_empty() || gif.name.contains(search.trim_matches(':')))
      .collect();
   if shown.is_empty() {
      let empty = if gifs.is_empty() {
         "No GIFs yet. Right-click a message with a GIF and pick Name This GIF"
      } else {
         "No GIF has that name"
      };
      list.insert(&label(empty, TextStyle::Muted)?, None);
   }
   for (index, gif) in (0u32..).zip(&shown) {
      let row = node(0, &Component::Row(stack(Space::Md, Align::Center)))?;
      if let Some(preview) = picture(gif, 96, 64) {
         row.insert(&preview, None);
      }
      let names = node(0, &Component::Column(stack(Space::Xs, Align::Start)))?;
      names.insert(&label(&format!(":{}:", gif.name), TextStyle::Body)?, None);
      row.insert(&names, None);
      for (action, title, icon, style) in [
         (
            RowAction::Insert,
            "Insert",
            "ChatArrowRight",
            ButtonStyle::Icon,
         ),
         (RowAction::Copy, "Copy link", "Copy", ButtonStyle::Icon),
         (RowAction::Rename, "Rename", "Pencil", ButtonStyle::Icon),
         (RowAction::Delete, "Delete", "Trash", ButtonStyle::Icon),
      ] {
         row.insert(&button(action.tag(index), title, Some(icon), style)?, None);
      }
      list.insert(&row, None);
   }
   Some((
      list,
      shown.into_iter().map(|gif| gif.name.clone()).collect(),
   ))
}

fn open_library() -> Option<()> {
   let root = node(
      LIBRARY,
      &Component::Column(stack(Space::Md, Align::Stretch)),
   )?;
   let search = node(
      SEARCH,
      &Component::Input(Input {
         initial:     String::new(),
         placeholder: "Search your GIFs".to_owned(),
         style:       InputStyle::Search,
         multiline:   false,
      }),
   )?;
   root.insert(&search, None);
   let scroll = node(
      0,
      &Component::Scroll(Scroll {
         max_height: None,
         columns:    1,
      }),
   )?;
   let (list, shown) = library_rows(&load(), "")?;
   scroll.insert(&list, None);
   root.insert(&scroll, None);
   let mounted = open_page("GIF Names", &root).ok()?;
   HELD.with_borrow_mut(|held| {
      held.library = Some(Library {
         _mounted: mounted,
         root: scroll,
         list,
         search: String::new(),
         shown,
      });
   });
   Some(())
}

/// Draws the library's list again, if it is open.
fn redraw_library() {
   let gifs = load();
   HELD.with_borrow_mut(|held| {
      let Some(library) = held.library.as_mut() else {
         return;
      };
      let Some((list, shown)) = library_rows(&gifs, &library.search) else {
         return;
      };
      library.root.remove(&library.list);
      library.root.insert(&list, None);
      library.list = list;
      library.shown = shown;
   });
}

fn row_pressed(index: usize, action: RowAction) {
   let Some(name) = HELD.with_borrow(|held| held.library.as_ref()?.shown.get(index).cloned())
   else {
      return;
   };
   let Some(gif) = find(&name) else {
      return;
   };
   match action {
      RowAction::Insert => {
         if insert_composer(&format!(":{name}: ")).is_err() {
            toast("Open a channel first");
         }
      },
      RowAction::Copy => {
         copy(&gif.url);
         toast("Copied the GIF's link");
      },
      RowAction::Rename => {
         let _ = open_naming(gif, Some(name));
      },
      RowAction::Delete => {
         let gifs: Vec<Gif> = load()
            .into_iter()
            .filter(|other| other.name != name)
            .collect();
         if store(&gifs) {
            toast(&format!("Deleted :{name}:"));
            redraw_library();
         }
      },
   }
}

/// `text` with each `:name:` of a saved GIF replaced by its link. Custom emojis
/// like `<:name:id>` stay.
fn replace_names(text: &str, gifs: &[Gif]) -> String {
   let mut out = String::with_capacity(text.len());
   let mut rest = text;
   while let Some(start) = rest.find(':') {
      let after = &rest[start + 1..];
      let end =
         after.find(|char: char| !(char.is_ascii_alphanumeric() || matches!(char, '_' | '-')));
      let emoji = rest[..start].ends_with('<') || rest[..start].ends_with("<a");
      let found = end
         .filter(|&end| end > 0 && after[end..].starts_with(':') && !emoji)
         .and_then(|end| {
            let name = after[..end].to_lowercase();
            gifs
               .iter()
               .find(|gif| gif.name == name)
               .map(|gif| (gif, end))
         });
      match found {
         Some((gif, end)) => {
            out.push_str(&rest[..start]);
            if out
               .chars()
               .next_back()
               .is_some_and(|char| !char.is_whitespace())
            {
               out.push(' ');
            }
            out.push_str(&gif.url);
            rest = &after[end + 1..];
            if rest
               .chars()
               .next()
               .is_some_and(|char| !char.is_whitespace())
            {
               out.push(' ');
            }
         },
         None => {
            out.push_str(&rest[..=start]);
            rest = after;
         },
      }
   }
   out.push_str(rest);
   out
}

fn replacing() -> bool {
   matches!(
      settings::get(SEND_KEY),
      settings::Value::Switch(true) | settings::Value::None
   )
}

/// Opens the naming page for `gif`, or the renaming page when it already has a
/// name.
fn name_or_rename(gif: Gif) {
   let saved = load().into_iter().find(|saved| saved.url == gif.url);
   if open_naming(saved.clone().unwrap_or(gif), saved.map(|saved| saved.name)).is_none() {
      toast("Could not open the naming page");
   }
}

struct GifNames;

#[sunbird_sdk::plugin(
   grants: [messages, http],
   description: "Names your GIFs so :name: in a message sends them, with a library of every name",
   version: "1.0.0",
   author: "vimjoyer",
)]
impl Plugin for GifNames {
   async fn init() -> Result<(), String> {
      offer(&load());
      settings::define(&[
         Spec {
            key:         SEND_KEY.to_owned(),
            title:       "Send GIFs by name".to_owned(),
            description: Some("Turns :name: in a message into the GIF named so".to_owned()),
            kind:        Kind::Switch(SwitchSpec {
               default: true,
               holds:   None,
            }),
         },
         Spec {
            key:         OPEN_KEY.to_owned(),
            title:       "GIF library".to_owned(),
            description: Some("Every name and its GIF, to insert, rename or delete".to_owned()),
            kind:        Kind::Button(Some(Icon::Mana("Gif".to_owned()))),
         },
      ]);
      let row = Choice {
         label:  "Name This GIF".to_owned(),
         icon:   Some(Icon::Mana("Gif".to_owned())),
         danger: false,
      };
      let picker = add_gif_action(NAMING, &row).ok();
      let name = add_message_action(NAMING, &MessageAction {
         row,
         priority: 0,
         conditional: true,
         children: Vec::new(),
      })
      .ok();
      let send = hook_send(SENDING);
      let gif = register(GIF_COMMAND, "gif", "Sends one of your named GIFs", None).ok();
      let gifs = register(LIBRARY_COMMAND, "gifs", "Opens your named GIFs", None).ok();
      HELD.with_borrow_mut(|held| {
         held._name = name;
         held._picker = picker;
         held._send = Some(send);
         held._gif = gif;
         held._gifs = gifs;
      });
      Ok(())
   }

   async fn setting_pressed(key: String) {
      if key == OPEN_KEY && open_library().is_none() {
         toast("Could not open the GIF library");
      }
   }

   fn action_visible(_tag: u32, message: &Message) -> bool {
      gif_of(&message.json()).is_some()
   }

   async fn message_action(_tag: u32, _child: Option<u32>, message: &Message) {
      let Some(gif) = gif_of(&message.json()) else {
         toast("No GIF in this message");
         return;
      };
      name_or_rename(gif);
   }

   async fn gif_action(_tag: u32, gif: PickedGif) {
      name_or_rename(Gif {
         name:    suggest(&gif.url),
         preview: gif.src.unwrap_or_else(|| gif.url.clone()),
         url:     gif.url,
         width:   gif.width,
         height:  gif.height,
      });
   }

   async fn ui_event(tag: u32, event: Event, _place: Place) {
      match (tag, event) {
         (NAME, Event::Input(text)) => {
            HELD.with_borrow_mut(|held| {
               if let Some(naming) = held.naming.as_mut() {
                  let shown = clean(&text).unwrap_or_default();
                  set_hint(&naming.hint, &usage(&shown), TextStyle::Muted);
                  naming.draft = text;
               }
            });
         },
         (NAME, Event::Submit(text)) => {
            HELD.with_borrow_mut(|held| {
               if let Some(naming) = held.naming.as_mut() {
                  naming.draft = text;
               }
            });
            save_naming();
         },
         (SAVE, Event::Press) => save_naming(),
         (NAMING, Event::Dismissed) => HELD.with_borrow_mut(|held| held.naming = None),
         (LIBRARY, Event::Dismissed) => HELD.with_borrow_mut(|held| held.library = None),
         (SEARCH, Event::Input(text)) => {
            HELD.with_borrow_mut(|held| {
               if let Some(library) = held.library.as_mut() {
                  library.search = text;
               }
            });
            redraw_library();
         },
         (tag, Event::Press) => {
            if let Some((index, action)) = RowAction::of(tag) {
               row_pressed(index, action);
            }
         },
         _ => {},
      }
   }

   async fn command(tag: u32, args: String, _place: Place) -> Outcome {
      if tag == LIBRARY_COMMAND {
         if open_library().is_none() {
            return Outcome::Reply("Could not open the GIF library".to_owned());
         }
         return Outcome::None;
      }
      let name = args.trim().trim_matches(':');
      if name.is_empty() {
         return Outcome::Reply("Name a GIF, like /gif jolly. /gifs lists them".to_owned());
      }
      match find(name) {
         Some(gif) => Outcome::Send(gif.url),
         None => Outcome::Reply(format!("No GIF named :{name}:. /gifs lists yours")),
      }
   }

   fn send(_tag: u32, text: String, _place: Place) -> Verdict {
      if !replacing() || !text.contains(':') {
         return Verdict::Keep;
      }
      let replaced = replace_names(&text, &load());
      if replaced == text {
         Verdict::Keep
      } else {
         Verdict::Replace(replaced)
      }
   }
}
