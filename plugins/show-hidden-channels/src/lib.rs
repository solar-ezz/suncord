//! Groups the obfuscated `No Access` channel rows the client receives under
//! their categories, with call members under masked voice and stage channels.

use std::{
   cell::RefCell,
   collections::{
      BTreeMap,
      BTreeSet,
   },
};

use sunbird::plugin::{
   gateway::{
      Filter,
      Payload,
      Subscription,
      subscribe,
   },
   host::{
      defer,
      sleep,
   },
   json::{
      Kind as JsonKind,
      Value,
   },
   log::{
      Level,
      write,
   },
   settings::{
      self,
      Choice,
      Kind as SettingKind,
      Select,
      Spec,
   },
   stores::{
      Cell,
      Rows,
      sql,
   },
   ui::{
      self,
      SidebarAnchor,
      SidebarKind,
      SidebarPerson,
      SidebarRow,
   },
};
use sunbird_sdk::Event;

/// `CHANNEL_OBFUSCATED` on a channel's flags.
const CHANNEL_OBFUSCATED: i64 = 1 << 17;

/// Ids below this are not snowflakes, matching the runtime's rows.
const MIN_SNOWFLAKE: u64 = 1 << 40;

/// How many call members one masked channel draws under itself.
const MAX_PARTICIPANTS: usize = 64;

/// How many times a user's profile is looked up before its id stands in.
const PROFILE_RETRIES: u8 = 3;

const CACHE_ACCOUNT: &str = "(SELECT json_extract(v, '$.id') FROM meta WHERE k = 'me')";

/// Only guilds with a masked channel, and only the layout kinds the sidebar
/// draws, so a large account still answers in one query.
const QUERY: &str = "
  WITH entries AS MATERIALIZED (
    SELECT json_extract(v, '$.id') AS id,
           json_extract(v, '$.guild_id') AS guild,
           json_extract(v, '$.parent_id') AS parent,
           json_extract(v, '$.type') AS kind,
           json_extract(v, '$.position') AS position,
           (COALESCE(json_extract(v, '$.flags'), 0) & ?) != 0 AS masked
    FROM channels
    WHERE json_type(v, '$.guild_id') = 'text' AND json_type(v, '$.id') = 'text'
  ), relevant AS (
    SELECT DISTINCT guild FROM entries WHERE masked = 1
  ), layout AS (
    SELECT entries.* FROM entries JOIN relevant USING(guild)
    WHERE kind IN (0, 2, 4, 5, 13, 15, 16)
  )
  SELECT owner.account, layout.*
  FROM (SELECT (SELECT json_extract(v, '$.id') FROM meta WHERE k = 'me') AS account) AS owner
  LEFT JOIN layout ON owner.account IS NOT NULL
  ORDER BY layout.guild, layout.id
";

const EN: Texts = Texts {
   language:    "Plugin language",
   description: "Discord hides details for channels your account cannot view. ShowHiddenChannels \
                 adds anonymous No Access rows for the entries Phoenix receives.",
};

const RU: Texts = Texts {
   language:    "Язык плагина",
   description: "Discord скрывает сведения о каналах, к которым у аккаунта нет доступа. \
                 ShowHiddenChannels добавляет в список обезличенные строки No Access для записей, \
                 которые получает Phoenix.",
};

struct Texts {
   language:    &'static str,
   description: &'static str,
}

#[derive(Clone, Copy, sunbird_sdk::Tag)]
enum Hook {
   Ready,
   ReadySupplemental,
   GuildCreate,
   PassiveUpdate,
   VoiceState,
   VoiceStateBatch,
   Channel,
   Refresh,
   WatchAccount,
   CatchUp,
   RetryProfiles,
}

#[derive(sunbird_sdk::FromJson)]
struct VoiceState {
   #[json(rename = "user_id")]
   user:    u64,
   #[json(rename = "channel_id")]
   channel: Option<u64>,
}

#[derive(sunbird_sdk::FromJson)]
struct GuildStates {
   voice_states: Option<Vec<VoiceState>>,
}

#[derive(sunbird_sdk::FromJson)]
struct Ready {
   guilds: Option<Vec<GuildStates>>,
}

#[derive(sunbird_sdk::FromJson)]
struct Passive {
   updated_voice_states: Option<Vec<VoiceState>>,
   removed_voice_states: Option<Vec<u64>>,
}

#[derive(sunbird_sdk::FromJson)]
struct Batch {
   voice_states: Option<Vec<VoiceState>>,
   states:       Option<Vec<VoiceState>>,
   guilds:       Option<Vec<GuildStates>>,
}

#[derive(Clone)]
struct Channel {
   id:       u64,
   guild:    u64,
   parent:   Option<u64>,
   kind:     u16,
   position: Option<i64>,
   masked:   bool,
}

#[derive(Default)]
struct State {
   session:           u64,
   account:           Option<u64>,
   voice_account:     Option<u64>,
   refresh_requested: bool,
   reported:          bool,
   profile_retry:     bool,
   profile_attempts:  BTreeMap<u64, u8>,
   call_channel:      BTreeMap<u64, u64>,
   profiles:          BTreeMap<u64, Profile>,
}

/// The cache rows a call member's name and avatar come from.
#[derive(Clone)]
struct Profile {
   /// The server whose nickname `name` may be, since a member's nickname
   /// differs between servers.
   guild:  u64,
   name:   String,
   avatar: Option<String>,
}

thread_local! {
   static STATE: RefCell<State> = RefCell::new(State::default());
   static SUBSCRIPTIONS: RefCell<Vec<Subscription>> = const { RefCell::new(Vec::new()) };
}

fn language() -> bool {
   matches!(settings::get("language"), settings::Value::Text(text) if text == "ru")
}

/// Defines the page again so its labels follow the selected language, as the
/// TypeScript plugin did.
fn define_settings() {
   let ru = language();
   let text = if ru { &RU } else { &EN };
   settings::define(&[Spec {
      key:         "language".to_owned(),
      title:       text.language.to_owned(),
      description: Some(text.description.to_owned()),
      kind:        SettingKind::Select(Select {
         options: vec![
            Choice {
               value: "en".to_owned(),
               label: "English".to_owned(),
            },
            Choice {
               value: "ru".to_owned(),
               label: "Русский".to_owned(),
            },
         ],
         default: "en".to_owned(),
      }),
   }]);
}

fn subscribe_to(subscriptions: &mut Vec<Subscription>, tag: Hook, event: &str) {
   let all = Filter {
      channel: None,
      guild:   None,
      author:  None,
   };
   match subscribe(tag.into(), event, all) {
      Ok(subscription) => subscriptions.push(subscription),
      // Events the running build does not have simply never fire.
      Err(_) => {
         write(
            Level::Warn,
            &format!("ShowHiddenChannels: no {event} in this build"),
         )
      },
   }
}

fn is_voice(kind: u16) -> bool {
   kind == 2 || kind == 13
}

fn row_kind(kind: u16) -> Option<SidebarKind> {
   Some(match kind {
      0 => SidebarKind::Text,
      2 => SidebarKind::Voice,
      5 => SidebarKind::Announcement,
      13 => SidebarKind::Stage,
      15 => SidebarKind::Forum,
      16 => SidebarKind::Media,
      _ => return None,
   })
}

fn digits(id: u64) -> u32 {
   if id == 0 { 1 } else { id.ilog10() + 1 }
}

fn by_position(left: &Channel, right: &Channel) -> std::cmp::Ordering {
   left
      .position
      .unwrap_or(i64::MAX)
      .cmp(&right.position.unwrap_or(i64::MAX))
      .then_with(|| digits(left.id).cmp(&digits(right.id)))
      .then_with(|| left.id.cmp(&right.id))
}

fn text(cell: &Cell) -> Option<&str> {
   match cell {
      Cell::Text(text) => Some(text),
      _ => None,
   }
}

fn integer(cell: &Cell) -> Option<i64> {
   match cell {
      Cell::Integer(value) => Some(*value),
      Cell::Text(text) => text.parse().ok(),
      _ => None,
   }
}

/// The store returns at most 10,000 rows per query, so read the layout in
/// pages.
const PAGE_ROWS: usize = 5_000;

/// Reads the account and the channels the query joined for it.
fn parse_rows(rows: &Rows) -> (Option<u64>, Vec<Channel>) {
   let at = |name: &str| rows.columns.iter().position(|column| column == name);
   let (
      Some(account_at),
      Some(id_at),
      Some(guild_at),
      Some(parent_at),
      Some(kind_at),
      Some(position_at),
      Some(masked_at),
   ) = (
      at("account"),
      at("id"),
      at("guild"),
      at("parent"),
      at("kind"),
      at("position"),
      at("masked"),
   )
   else {
      return (None, Vec::new());
   };
   let mut account = None;
   let mut channels = Vec::new();
   for row in &rows.rows {
      if account.is_none() {
         account = row
            .get(account_at)
            .and_then(text)
            .and_then(|text| text.parse().ok());
      }
      let Some(id) = row
         .get(id_at)
         .and_then(text)
         .and_then(|text| text.parse::<u64>().ok())
      else {
         continue;
      };
      let Some(kind) = row
         .get(kind_at)
         .and_then(integer)
         .and_then(|kind| u16::try_from(kind).ok())
      else {
         continue;
      };
      let Some(guild) = row
         .get(guild_at)
         .and_then(text)
         .and_then(|text| text.parse().ok())
      else {
         continue;
      };
      channels.push(Channel {
         id,
         guild,
         parent: row
            .get(parent_at)
            .and_then(text)
            .and_then(|text| text.parse().ok()),
         kind,
         position: row.get(position_at).and_then(integer),
         masked: row
            .get(masked_at)
            .and_then(integer)
            .is_some_and(|masked| masked != 0),
      });
   }
   (account, channels)
}

/// Reads every page of the layout query, since the store truncates one query.
async fn query_layout() -> Result<(Option<u64>, Vec<Channel>), ()> {
   let mut account = None;
   let mut channels = Vec::new();
   let mut offset = 0;
   loop {
      let query = format!("{QUERY} LIMIT {PAGE_ROWS} OFFSET {offset}");
      let rows = sql(query, vec![CHANNEL_OBFUSCATED.to_string()])
         .await
         .map_err(|_| ())?;
      let (page_account, page) = parse_rows(&rows);
      if account.is_none() {
         account = page_account;
      }
      channels.extend(page);
      if rows.rows.len() < PAGE_ROWS {
         return Ok((account, channels));
      }
      offset += PAGE_ROWS;
   }
}

fn remember_call(user: u64, channel: Option<u64>) {
   if user < MIN_SNOWFLAKE {
      return;
   }
   STATE.with_borrow_mut(|state| {
      match channel {
         Some(channel) if channel >= MIN_SNOWFLAKE => {
            state.call_channel.insert(user, channel);
            state.profile_attempts.remove(&user);
         },
         _ => {
            state.call_channel.remove(&user);
         },
      }
   });
}

fn remember_states(states: Option<Vec<VoiceState>>) {
   for state in states.unwrap_or_default() {
      remember_call(state.user, state.channel);
   }
}

fn remember_guilds(value: Value) {
   let Some(ready) = Ready::from_json(value) else {
      return;
   };
   for guild in ready.guilds.unwrap_or_default() {
      remember_states(guild.voice_states);
   }
}

/// `VOICE_STATE_UPDATE_BATCH` is not documented, so accept the shapes the
/// client and its variants send.
fn remember_batch(value: Value) {
   if value.kind() == JsonKind::Array {
      for state in value.items() {
         if let Some(state) = VoiceState::from_json(state) {
            remember_call(state.user, state.channel);
         }
      }
      return;
   }
   let Some(batch) = Batch::from_json(value) else {
      return;
   };
   remember_states(batch.voice_states);
   remember_states(batch.states);
   for guild in batch.guilds.unwrap_or_default() {
      remember_states(guild.voice_states);
   }
}

fn members_of(channel: u64) -> Vec<SidebarPerson> {
   STATE.with_borrow(|state| {
      state
         .call_channel
         .iter()
         .filter(|(_, call)| **call == channel)
         .take(MAX_PARTICIPANTS)
         .map(|(&user, _)| {
            let profile = state.profiles.get(&user);
            SidebarPerson {
               user,
               name: profile.map_or_else(
                  || user.to_string(),
                  |profile| profile.name.clone(),
               ),
               avatar: Some(profile.and_then(|profile| profile.avatar.clone()).unwrap_or_else(
                  || avatar_url(user, None, None),
               )),
            }
         })
         .collect()
   })
}

fn group_guild(channels: &[&Channel]) -> Vec<SidebarAnchor> {
   let category_positions = channels
      .iter()
      .filter(|channel| channel.kind == 4)
      .map(|channel| (channel.id, channel.position))
      .collect::<BTreeMap<_, _>>();
   let mut groups: BTreeMap<Option<u64>, Vec<&Channel>> = BTreeMap::new();
   for channel in channels {
      if channel.kind == 4 {
         continue;
      }
      groups.entry(channel.parent).or_default().push(*channel);
   }
   // Categories the account cannot view have no native row to anchor to, so
   // their channels attach to the nearest visible row instead. Keep the native
   // category order: uncategorized channels come first, then by position.
   let mut groups = groups.into_iter().collect::<Vec<_>>();
   groups.sort_by_key(|(parent, _)| {
      parent.map_or((0, i64::MIN), |parent| {
         (
            1,
            category_positions
               .get(&parent)
               .copied()
               .flatten()
               .unwrap_or(i64::MAX),
         )
      })
   });

   let mut anchors: Vec<SidebarAnchor> = Vec::new();
   // Rows of leading hidden categories wait for the first native row to anchor.
   let mut leading = Vec::new();
   for (_, children) in &mut groups {
      children.sort_by(|left, right| {
         is_voice(left.kind)
            .cmp(&is_voice(right.kind))
            .then_with(|| by_position(left, right))
      });
      let candidates = children
         .iter()
         .copied()
         .filter(|channel| !channel.masked)
         .collect::<Vec<_>>();
      if candidates.is_empty() {
         let mut hidden = children
            .iter()
            .copied()
            .filter_map(|channel| {
               let kind = row_kind(channel.kind)?;
               let participants = if is_voice(channel.kind) {
                  members_of(channel.id)
               } else {
                  Vec::new()
               };
               Some(SidebarRow { kind, participants })
            })
            .collect::<Vec<_>>();
         if hidden.is_empty() {
            continue;
         }
         if let Some(anchor) = anchors.last_mut() {
            anchor.after.append(&mut hidden);
         } else {
            leading.append(&mut hidden);
         }
         continue;
      }

      let mut pending = std::mem::take(&mut leading);
      let mut previous = None;
      let mut candidate = 0;
      for channel in children.iter().copied() {
         if channel.masked {
            let Some(kind) = row_kind(channel.kind) else {
               continue;
            };
            let participants = if is_voice(channel.kind) {
               members_of(channel.id)
            } else {
               Vec::new()
            };
            pending.push(SidebarRow { kind, participants });
            continue;
         }
         let before = candidates[..candidate]
            .iter()
            .rev()
            .take(8)
            .map(|channel| channel.id)
            .collect::<Vec<_>>();
         let after = candidates[candidate + 1..]
            .iter()
            .take(8)
            .map(|channel| channel.id)
            .collect::<Vec<_>>();
         anchors.push(SidebarAnchor {
            channel:  channel.id,
            fallback: before.into_iter().chain(after).collect(),
            before:   std::mem::take(&mut pending),
            after:    Vec::new(),
         });
         candidate += 1;
         previous = Some(anchors.len() - 1);
      }
      if let Some(index) = previous {
         anchors[index].after.append(&mut pending);
      }
   }
   // A guild without native rows has nowhere to draw, so any leftover leading
   // rows are dropped with it.
   anchors.retain(|anchor| !anchor.before.is_empty() || !anchor.after.is_empty());
   anchors
}

fn set_rows(anchors: &[SidebarAnchor]) {
   ui::set_channel_sidebar_rows(anchors);
}

fn schedule() {
   STATE.with_borrow_mut(|state| state.refresh_requested = true);
}

/// Changes the saved account, dropping rows and, on a switch between known
/// accounts, the voice state that belonged to the old one.
fn sync_account(next: Option<u64>) -> bool {
   let changed = STATE.with_borrow_mut(|state| {
      if state.account == next {
         return false;
      }
      state.account = next;
      state.session += 1;
      state.reported = false;
      // Voice states arrive before the store names the first account, so only
      // clear them when switching from one known account to another.
      if next.is_some() && state.voice_account.is_some() && next != state.voice_account {
         state.call_channel.clear();
         state.profiles.clear();
         state.profile_attempts.clear();
      }
      if next.is_some() {
         state.voice_account = next;
      }
      true
   });
   if changed {
      set_rows(&[]);
   }
   changed
}

/// `user`'s nickname in `guild`, which Discord's own voice rows show first.
async fn nickname(guild: u64, user: u64) -> Option<String> {
   let rows = sql(
      "SELECT json_extract(CAST(v AS TEXT), '$.nick') AS nick FROM members WHERE k = ? LIMIT 1"
         .to_owned(),
      vec![format!("{guild:020}:{user:020}")],
   )
   .await
   .ok()?;
   let nick = rows.rows.first()?.first().and_then(text)?;
   (!nick.is_empty()).then(|| nick.to_owned())
}

async fn user_profile(guild: u64, user: u64) -> Option<Profile> {
   let rows = sql(
      "SELECT json_extract(CAST(v AS TEXT), '$.username') AS username, json_extract(CAST(v AS \
       TEXT), '$.global_name') AS global_name, json_extract(CAST(v AS TEXT), '$.avatar') AS \
       avatar, json_extract(CAST(v AS TEXT), '$.discriminator') AS discriminator FROM users \
       WHERE k = ? LIMIT 1"
         .to_owned(),
      vec![format!("{user:020}")],
   )
   .await
   .ok()?;
   let row = rows.rows.first()?;
   let at = |name: &str| rows.columns.iter().position(|column| column == name);
   let username = at("username")
      .and_then(|index| row.get(index))
      .and_then(text);
   let global = at("global_name")
      .and_then(|index| row.get(index))
      .and_then(text);
   let nick = nickname(guild, user).await;
   let name = nick
      .as_deref()
      .or(global.filter(|name| !name.is_empty()))
      .or_else(|| username.filter(|name| !name.is_empty()))?
      .to_owned();
   let avatar = at("avatar").and_then(|index| row.get(index)).and_then(text);
   let discriminator = at("discriminator")
      .and_then(|index| row.get(index))
      .and_then(text);
   Some(Profile {
      guild,
      name,
      avatar: Some(avatar_url(user, avatar, discriminator)),
   })
}

/// The URL Discord itself loads for a member's avatar.
fn avatar_url(user: u64, hash: Option<&str>, discriminator: Option<&str>) -> String {
   if let Some(hash) = hash.filter(|hash| !hash.is_empty()) {
      return format!("https://cdn.discordapp.com/avatars/{user}/{hash}.png?size=64");
   }
   let legacy = discriminator
      .filter(|discriminator| !discriminator.is_empty() && *discriminator != "0")
      .and_then(|discriminator| discriminator.parse::<u64>().ok());
   let index = legacy.map_or((user >> 22) % 6, |discriminator| discriminator % 5);
   format!("https://cdn.discordapp.com/embed/avatars/{index}.png")
}

/// Looks up names and avatars for the members of the masked calls in
/// `channels`, returning whether another pass should retry the ones the store
/// does not know yet.
async fn resolve_profiles(channels: &[Channel]) -> bool {
   let users = STATE.with_borrow(|state| {
      channels
         .iter()
         .filter(|channel| channel.masked && is_voice(channel.kind))
         .flat_map(|channel| {
            state
               .call_channel
               .iter()
               .filter(|(_, call)| **call == channel.id)
               .map(|(&user, _)| (user, channel.guild))
         })
         .filter(|(user, guild)| {
            state.profiles.get(user).is_none_or(|profile| profile.guild != *guild)
         })
         .filter(|(user, _)| {
            state.profile_attempts.get(user).copied().unwrap_or(0) < PROFILE_RETRIES
         })
         .collect::<BTreeSet<_>>()
   });
   let mut missing = false;
   for (user, guild) in users {
      match user_profile(guild, user).await {
         Some(profile) => {
            STATE.with_borrow_mut(|state| {
               state.profiles.insert(user, profile);
               state.profile_attempts.remove(&user);
            })
         },
         None => {
            missing = true;
            STATE.with_borrow_mut(|state| {
               *state.profile_attempts.entry(user).or_insert(0) += 1;
            });
         },
      }
   }
   missing
}

async fn refresh() {
   let session = STATE.with_borrow(|state| state.session);
   let found = query_layout().await;
   if STATE.with_borrow(|state| state.session) != session {
      return;
   }
   let Ok((account, channels)) = found else {
      // Keep the last rows; a store that is still starting answers later.
      write(Level::Warn, "ShowHiddenChannels: channel query failed");
      return;
   };
   let account = account.filter(|&account| account >= MIN_SNOWFLAKE);
   sync_account(account);
   if STATE.with_borrow(|state| state.account).is_none() {
      return;
   }

   let retry = resolve_profiles(&channels).await;
   let mut guilds: BTreeMap<u64, Vec<&Channel>> = BTreeMap::new();
   for channel in &channels {
      guilds.entry(channel.guild).or_default().push(channel);
   }
   let anchors = guilds
      .values()
      .flat_map(|channels| group_guild(channels))
      .collect::<Vec<_>>();
   set_rows(&anchors);
   if retry {
      schedule_profiles_retry();
   }

   let people = anchors
      .iter()
      .flat_map(|anchor| anchor.before.iter().chain(&anchor.after))
      .map(|row| row.participants.len())
      .sum::<usize>();
   if !anchors.is_empty() {
      write(
         Level::Info,
         &format!(
            "ShowHiddenChannels: anchors={} participants={people}",
            anchors.len()
         ),
      );
   }
   let first = STATE.with_borrow_mut(|state| {
      if state.reported || anchors.is_empty() {
         return false;
      }
      state.reported = true;
      true
   });
   if first {
      write(
         Level::Info,
         &format!(
            "ShowHiddenChannels: configured {} channel anchors",
            anchors.len()
         ),
      );
   }
}

fn schedule_profiles_retry() {
   let scheduled = STATE.with_borrow_mut(|state| {
      if state.profile_retry {
         return false;
      }
      state.profile_retry = true;
      true
   });
   if scheduled {
      defer(Hook::RetryProfiles.into(), 0);
   }
}

async fn refresh_loop() {
   loop {
      sleep(250).await;
      let go = STATE.with_borrow_mut(|state| std::mem::take(&mut state.refresh_requested));
      if go {
         refresh().await;
      }
   }
}

async fn watch_account_loop() {
   loop {
      sleep(1_000).await;
      let revision = STATE.with_borrow(|state| state.session);
      let rows = sql(format!("SELECT {CACHE_ACCOUNT} AS account"), Vec::new()).await;
      let Ok(rows) = rows else {
         continue;
      };
      let Some(account) = rows
         .rows
         .first()
         .and_then(|row| row.first())
         .and_then(text)
         .and_then(|text| text.parse().ok())
      else {
         continue;
      };
      if STATE.with_borrow(|state| state.session) != revision {
         continue;
      }
      if sync_account(Some(account).filter(|&account| account >= MIN_SNOWFLAKE)) {
         schedule();
      }
   }
}

struct ShowHiddenChannels;

#[sunbird_sdk::plugin(
   tags: Hook,
   grants: [gateway],
   description: "Groups obfuscated text and voice channel placeholders by their parent category",
   version: "0.1.0",
   author: "qu2kess",
)]
impl Plugin for ShowHiddenChannels {
   async fn init() -> Result<(), String> {
      define_settings();
      let mut subscriptions = Vec::new();
      subscribe_to(&mut subscriptions, Hook::Ready, Event::Ready.name());
      subscribe_to(
         &mut subscriptions,
         Hook::ReadySupplemental,
         Event::ReadySupplemental.name(),
      );
      subscribe_to(
         &mut subscriptions,
         Hook::GuildCreate,
         Event::GuildCreate.name(),
      );
      subscribe_to(&mut subscriptions, Hook::PassiveUpdate, "PASSIVE_UPDATE_V2");
      subscribe_to(&mut subscriptions, Hook::VoiceState, "VOICE_STATE_UPDATE");
      subscribe_to(
         &mut subscriptions,
         Hook::VoiceStateBatch,
         "VOICE_STATE_UPDATE_BATCH",
      );
      subscribe_to(
         &mut subscriptions,
         Hook::Channel,
         Event::ChannelCreate.name(),
      );
      subscribe_to(
         &mut subscriptions,
         Hook::Channel,
         Event::ChannelUpdate.name(),
      );
      subscribe_to(
         &mut subscriptions,
         Hook::Channel,
         Event::ChannelDelete.name(),
      );
      SUBSCRIPTIONS.set(subscriptions);

      defer(Hook::Refresh.into(), 0);
      defer(Hook::WatchAccount.into(), 0);
      // The first query can race Phoenix's store startup.
      defer(Hook::CatchUp.into(), 0);
      schedule();
      Ok(())
   }

   async fn deferred(tag: Hook, _id: u64) {
      match tag {
         Hook::Refresh => refresh_loop().await,
         Hook::WatchAccount => watch_account_loop().await,
         Hook::CatchUp => {
            sleep(2_000).await;
            schedule();
         },
         Hook::RetryProfiles => {
            sleep(3_000).await;
            STATE.with_borrow_mut(|state| state.profile_retry = false);
            schedule();
         },
         _ => {},
      }
   }

   async fn gateway_event(tag: Hook, payload: &Payload) {
      match tag {
         Hook::Ready | Hook::ReadySupplemental => {
            remember_guilds(payload.json());
            schedule();
         },
         Hook::GuildCreate => {
            if let Some(guild) = GuildStates::from_json(payload.json()) {
               remember_states(guild.voice_states);
            }
            schedule();
         },
         Hook::PassiveUpdate => {
            if let Some(passive) = Passive::from_json(payload.json()) {
               remember_states(passive.updated_voice_states);
               if let Some(removed) = passive.removed_voice_states {
                  for user in removed {
                     STATE.with_borrow_mut(|state| {
                        state.call_channel.remove(&user);
                     });
                  }
               }
            }
            schedule();
         },
         Hook::VoiceState => {
            if let Some(state) = VoiceState::from_json(payload.json()) {
               remember_call(state.user, state.channel);
            }
            schedule();
         },
         Hook::VoiceStateBatch => {
            remember_batch(payload.json());
            schedule();
         },
         Hook::Channel => schedule(),
         _ => {},
      }
   }

   async fn setting_changed(key: String, _value: settings::Value) {
      if key == "language" {
         define_settings();
      }
   }
}
