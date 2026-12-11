use std::{
   cell::RefCell,
   collections::HashMap,
};

use suncord::plugin::{
   gateway::{
      Filter,
      Payload,
      Subscription,
      subscribe,
   },
   host::defer,
   stores::{
      Cell,
      sql,
   },
   ui::{
      Decorator,
      Glyph,
      GlyphArt,
      Piece,
      Rendered,
      decorate,
   },
};
use suncord_sdk::Decoration;

const GOLD: u32 = 0xFFF0B232;
const CROWN: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><path d="m2 6 5.5 4L12 3l4.5 7L22 6l-2.5 12h-15L2 6zm3 14h14v2H5z"/></svg>"#;
const OWNER_MESSAGE: &str = "
   WITH message AS (
      SELECT substr(k, 1, 20) AS channel, CAST(v AS TEXT) AS data
      FROM messages WHERE k LIKE ? LIMIT 1
   ), guild AS (
      SELECT CAST(g.v AS TEXT) AS data
      FROM message JOIN channels AS c ON substr(c.k, 22) = message.channel
      JOIN guilds AS g ON g.k = substr(c.k, 1, 20)
      WHERE g.k <> '00000000000000000000'
   )
   SELECT 1 FROM message, guild
   WHERE CASE WHEN json_valid(message.data) AND json_valid(guild.data) THEN
      CAST(json_extract(message.data, '$.author.id') AS TEXT) =
      CAST(coalesce(json_extract(guild.data, '$.properties.owner_id'),
                    json_extract(guild.data, '$.owner_id')) AS TEXT)
   END LIMIT 1";

#[derive(Clone, Copy, suncord_sdk::Tag)]
enum Hook {
   Header,
   GuildUpdate,
}

#[derive(Clone, Copy)]
enum Crown {
   Pending,
   Hidden,
   Visible,
}

#[derive(Default)]
struct State {
   messages:     HashMap<u64, Crown>,
   generation:   u64,
   header:       Option<Decorator>,
   subscription: Option<Subscription>,
}

thread_local! {
   static STATE: RefCell<State> = RefCell::new(State::default());
}

struct ForceOwnerCrown;

#[suncord_sdk::plugin(
   tags: Hook,
   grants: [gateway],
   description: "Shows a crown beside the server owner's name in message headers.",
   version: "0.1.0",
   author: "D3SOX and Nickyux (Vencord), Suncord contributors",
   platform: "windows-x86_64",
   enabled: false,
)]
impl Plugin for ForceOwnerCrown {
   async fn init() -> Result<(), String> {
      let subscription = subscribe(Hook::GuildUpdate.into(), "GUILD_UPDATE", Filter {
         channel: None,
         guild:   None,
         author:  None,
      })?;
      let header = decorate(Hook::Header.into(), Decoration::MessageHeader.name(), 0)
         .map_err(|err| err.name().to_owned())?;
      STATE.with_borrow_mut(|state| {
         state.subscription = Some(subscription);
         state.header = Some(header);
      });
      Ok(())
   }

   async fn gateway_event(_tag: Hook, _payload: &Payload) {
      STATE.with_borrow_mut(|state| {
         state.generation = state.generation.wrapping_add(1);
         state.messages.clear();
         if let Some(header) = &state.header {
            header.invalidate(None);
         }
      });
   }

   fn render(_tag: Hook, id: u64) -> Option<Rendered> {
      let crown = STATE.with_borrow_mut(|state| {
         *state.messages.entry(id).or_insert_with(|| {
            defer(Hook::Header.into(), id);
            Crown::Pending
         })
      });
      if !matches!(crown, Crown::Visible) {
         return None;
      }
      Some(Rendered {
         pieces: vec![Piece {
            text:  "♛".to_owned(),
            color: Some(GOLD),
            icons: vec![Glyph {
               art:   GlyphArt::Svg(CROWN.to_owned()),
               color: Some(GOLD),
               uri:   None,
            }],
         }],
         tint:   None,
      })
   }

   async fn deferred(_tag: Hook, id: u64) {
      let generation = STATE.with_borrow(|state| state.generation);
      let found = sql(OWNER_MESSAGE.to_owned(), vec![format!("%:{id:020}")]).await;
      STATE.with_borrow_mut(|state| {
         if state.generation != generation {
            return;
         }
         let visible = found.is_ok_and(|rows| {
            matches!(
               rows.rows.first().and_then(|row| row.first()),
               Some(Cell::Integer(1))
            )
         });
         state.messages.insert(
            id,
            if visible {
               Crown::Visible
            } else {
               Crown::Hidden
            },
         );
         if visible && let Some(header) = &state.header {
            header.invalidate(Some(id));
         }
      });
   }
}
