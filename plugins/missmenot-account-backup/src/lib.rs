use std::{
   cell::RefCell,
   collections::{
      HashMap,
      HashSet,
   },
};

use exports::sunbird::plugin::ui_handler::Event as UiEvent;
use sunbird::plugin::{
   gateway::{
      Filter,
      Payload,
      Subscription,
      subscribe,
   },
   host::{
      current_user,
      now,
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
      Kind as SettingKind,
      Spec as SettingSpec,
      define as define_settings,
   },
   storage,
   stores::{
      Cell,
      sql,
   },
   types::Icon,
   ui::{
      Align,
      Button,
      ButtonStyle,
      Component,
      Mounted,
      Node,
      Space,
      Stack,
      Text,
      TextStyle,
      copy,
      mount,
      open_page,
      open_url,
      toast,
   },
};
use sunbird_sdk::{
   Event,
   Slot,
};

const PLUGIN_NAME: &str = "MissMeNot";
const PLUGIN_VERSION: &str = "1.1.2";
const DEVELOPER: &str = "@toxin.zero - User ID: 328064462412316676";
const STORAGE_BACKUP: &str = "latestBackup";
const SERVER_LOOKUP_URL: &str = "https://discorder.tools/discord-server-id-lookup/";
const STORE_ROW_LIMIT: usize = 10_000;
const FRECENCY_SETTINGS_TYPE: u64 = 2;

#[derive(Clone, Copy, PartialEq, Eq, sunbird_sdk::Tag)]
enum Hook {
   Header,
   PageRoot,
   Scan,
   CopyJson,
   CopyTxt,
   ServerLookup,
   SettingsUpdate,
}

#[derive(Clone, Debug, sunbird_sdk::FromJson, sunbird_sdk::ToJson)]
struct Account {
   id: String,
   username: Option<String>,
   #[json(rename = "globalName")]
   global_name: Option<String>,
   discriminator: Option<String>,
   #[json(rename = "accountCreatedAt")]
   account_created_at: Option<String>,
}

#[derive(Clone, Debug, sunbird_sdk::FromJson, sunbird_sdk::ToJson)]
struct Server {
   id: String,
   name: String,
}

#[derive(Clone, Debug, sunbird_sdk::FromJson, sunbird_sdk::ToJson)]
struct Friend {
   id: String,
   username: Option<String>,
   #[json(rename = "globalName")]
   global_name: Option<String>,
   discriminator: Option<String>,
   #[json(rename = "displayName")]
   display_name: String,
   #[json(rename = "profileUrl")]
   profile_url: String,
}

#[derive(Clone, Debug, sunbird_sdk::FromJson, sunbird_sdk::ToJson)]
struct FavoriteGif {
   url: String,
}

#[derive(Clone, Debug, sunbird_sdk::FromJson, sunbird_sdk::ToJson)]
struct SectionStatus {
   status: String,
   #[json(rename = "capturedAt")]
   captured_at: Option<String>,
   message: Option<String>,
}

#[derive(Clone, Debug, sunbird_sdk::FromJson, sunbird_sdk::ToJson)]
struct SectionStatuses {
   servers: SectionStatus,
   friends: SectionStatus,
   #[json(rename = "favoriteGifs")]
   favorite_gifs: SectionStatus,
}

#[derive(Clone, Debug, sunbird_sdk::FromJson, sunbird_sdk::ToJson)]
struct Warnings {
   account: Option<String>,
   servers: Option<String>,
   friends: Option<String>,
   #[json(rename = "favoriteGifs")]
   favorite_gifs: Option<String>,
}

#[derive(Clone, Debug, sunbird_sdk::FromJson, sunbird_sdk::ToJson)]
struct Backup {
   format: String,
   #[json(rename = "schemaVersion")]
   schema_version: u32,
   #[json(rename = "pluginVersion")]
   plugin_version: String,
   developer: String,
   #[json(rename = "exportedAt")]
   exported_at: String,
   account: Account,
   servers: Vec<Server>,
   friends: Vec<Friend>,
   #[json(rename = "favoriteGifs")]
   favorite_gifs: Vec<FavoriteGif>,
   #[json(rename = "sectionStatus")]
   section_status: SectionStatuses,
   warnings: Warnings,
   #[json(rename = "recoveryNotes")]
   recovery_notes: Vec<String>,
}

#[derive(Clone)]
struct FavoriteCapture {
   account_id: String,
   captured_at: String,
   gifs: Vec<FavoriteGif>,
}

#[derive(Default)]
struct State {
   backup: Option<Backup>,
   favorite_capture: Option<FavoriteCapture>,
   busy: bool,
   notice: String,
}

struct Header {
   _mounted: Mounted,
   _node: Node,
}

struct Page {
   _mounted: Mounted,
   _root: Node,
}

thread_local! {
   static STATE: RefCell<State> = RefCell::new(State::default());
   static HEADER: RefCell<Option<Header>> = const { RefCell::new(None) };
   static PAGE: RefCell<Option<Page>> = const { RefCell::new(None) };
   static SUBSCRIPTIONS: RefCell<Vec<Subscription>> = const { RefCell::new(Vec::new()) };
}

fn clean_text(value: &str) -> String {
   value
      .chars()
      .map(|character| {
         if character == '\n' || character == '\r' || character == '\t' {
            ' '
         } else {
            character
         }
      })
      .collect::<String>()
      .split_whitespace()
      .collect::<Vec<_>>()
      .join(" ")
}

fn canonical_snowflake(value: &str) -> Option<String> {
   if !value.bytes().all(|byte| byte.is_ascii_digit()) {
      return None;
   }
   let value = value.trim_start_matches('0');
   let value = if value.is_empty() { "0" } else { value };
   ((15..=22).contains(&value.len())).then(|| value.to_owned())
}

fn value_u64(value: &Value) -> Option<u64> {
   value
      .unsigned()
      .or_else(|| value.text().and_then(|text| text.parse::<u64>().ok()))
}

fn value_snowflake(value: &Value) -> Option<String> {
   value_u64(value).and_then(|number| canonical_snowflake(&number.to_string()))
      .or_else(|| value.text().and_then(|text| canonical_snowflake(&text)))
}

fn text_field(value: &Value, key: &str) -> Option<String> {
   value
      .get(key)
      .and_then(|field| field.text())
      .map(|text| clean_text(&text))
      .filter(|text| !text.is_empty())
}

fn iso8601(milliseconds: u64) -> String {
   let seconds = milliseconds / 1000;
   let days = seconds / 86_400;
   let remainder = seconds % 86_400;
   let hour = remainder / 3600;
   let minute = (remainder % 3600) / 60;
   let second = remainder % 60;
   let millis = milliseconds % 1000;
   let (year, month, day) = civil_from_days(days);
   format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}

fn civil_from_days(days: u64) -> (u64, u64, u64) {
   let z = days + 719_468;
   let era = z / 146_097;
   let doe = z % 146_097;
   let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
   let mut year = yoe + era * 400;
   let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
   let mp = (5 * doy + 2) / 153;
   let day = doy - (153 * mp + 2) / 5 + 1;
   let month = if mp < 10 { mp + 3 } else { mp - 9 };
   if month <= 2 {
      year += 1;
   }
   (year, month, day)
}

fn account_created_at(id: &str) -> Option<String> {
   let snowflake = id.parse::<u128>().ok()?;
   let timestamp = 1_420_070_400_000u128.checked_add(snowflake >> 22)?;
   Some(iso8601(u64::try_from(timestamp).ok()?))
}

fn recovery_notes() -> Vec<String> {
   vec![
      "Keep this backup outside Discord and outside the device running Sunbird.".to_owned(),
      "Server IDs identify communities; they do not grant access or membership by themselves.".to_owned(),
      format!(
         "To look up a server using its ID, try {SERVER_LOOKUP_URL}. A lookup cannot bypass private-server access requirements or bans."
      ),
      "Friends and server memberships cannot be restored automatically by this backup. Use the saved IDs and profile links as references.".to_owned(),
      "This backup does not contain passwords, session tokens, email addresses, or MFA recovery codes.".to_owned(),
      "Server and friend records are read from Sunbird's local cache. They may be incomplete if the client has not populated its cache.".to_owned(),
   ]
}

fn normalize_backup(mut backup: Backup) -> Backup {
   backup.format = "MissMeNot account recovery backup".to_owned();
   backup.schema_version = 4;
   backup.plugin_version = PLUGIN_VERSION.to_owned();
   backup.developer = DEVELOPER.to_owned();
   if backup.exported_at.is_empty() {
      backup.exported_at = iso8601(now());
   }
   if backup.account.account_created_at.is_none() {
      backup.account.account_created_at = account_created_at(&backup.account.id);
   }
   backup.servers.retain(|server| canonical_snowflake(&server.id).is_some());
   backup.friends.retain(|friend| canonical_snowflake(&friend.id).is_some());
   backup.favorite_gifs.retain(|gif| valid_http_url(&gif.url));
   for server in &mut backup.servers {
      server.id = canonical_snowflake(&server.id).unwrap_or_default();
      server.name = clean_text(&server.name);
   }
   for friend in &mut backup.friends {
      friend.id = canonical_snowflake(&friend.id).unwrap_or_default();
      friend.profile_url = format!("https://discord.com/users/{}", friend.id);
      friend.display_name = clean_text(&friend.display_name);
   }
   backup.recovery_notes = recovery_notes();
   backup
}

fn validate_backup_array(
   root: &Value,
   key: &str,
   label: &str,
   parse: impl FnOnce(&str) -> Option<usize>,
) -> Result<(), String> {
   let value = root
      .get(key)
      .ok_or_else(|| format!("Stored backup is missing the {label} array"))?;
   if value.kind() != JsonKind::Array {
      return Err(format!("Stored backup has a malformed {label} section; expected an array"));
   }
   let expected = value.items().len();
   let parsed = parse(&value.to_text())
      .ok_or_else(|| format!("Stored backup has an unreadable {label} array"))?;
   if parsed != expected {
      return Err(format!(
         "Stored backup contains invalid {label} rows; the section was not loaded"
      ));
   }
   Ok(())
}

fn parse_backup(text: &str) -> Result<Backup, String> {
   let root = Value::parse(text).ok_or_else(|| "Stored backup is not valid JSON".to_owned())?;
   if root.kind() != JsonKind::Object {
      return Err("Stored backup is not a JSON object".to_owned());
   }
   validate_backup_array(&root, "servers", "servers", |text| {
      let items = Vec::<Server>::parse(text)?;
      items
         .iter()
         .all(|server| canonical_snowflake(&server.id).is_some() && !server.name.trim().is_empty())
         .then_some(items.len())
   })?;
   validate_backup_array(&root, "friends", "friends", |text| {
      let items = Vec::<Friend>::parse(text)?;
      items
         .iter()
         .all(|friend| {
            canonical_snowflake(&friend.id).is_some()
               && !friend.display_name.trim().is_empty()
         })
         .then_some(items.len())
   })?;
   validate_backup_array(&root, "favoriteGifs", "favorite GIF", |text| {
      let items = Vec::<FavoriteGif>::parse(text)?;
      items.iter().all(|gif| valid_http_url(&gif.url)).then_some(items.len())
   })?;
   validate_backup_array(&root, "recoveryNotes", "recovery notes", |text| {
      Vec::<String>::parse(text).map(|items| items.len())
   })?;
   let backup = Backup::parse(text)
      .ok_or_else(|| "Stored backup is missing required fields or contains invalid section data".to_owned())?;
   if canonical_snowflake(&backup.account.id).is_none() {
      return Err("Stored backup contains an invalid account ID".to_owned());
   }
   Ok(normalize_backup(backup))
}

fn valid_http_url(value: &str) -> bool {
   let lower = value.to_ascii_lowercase();
   (lower.starts_with("https://") || lower.starts_with("http://"))
      && !value.chars().any(char::is_control)
}

fn cell_string(cell: &Cell) -> Option<String> {
   match cell {
      Cell::Text(text) => Some(text.clone()),
      Cell::Integer(number) => Some(number.to_string()),
      Cell::Real(number) => Some(number.to_string()),
      Cell::Blob(bytes) => String::from_utf8(bytes.clone()).ok(),
      _ => None,
   }
}

fn row_pair(row: &[Cell], section: &str, index: usize) -> Result<(String, String), String> {
   let [key, value] = row else {
      return Err(format!("The local {section} cache returned malformed row {index}"));
   };
   let key = cell_string(key)
      .ok_or_else(|| format!("The local {section} cache returned an invalid row key at row {index}"))?;
   let value = cell_string(value)
      .ok_or_else(|| format!("The local {section} cache returned an invalid row value at row {index}"))?;
   Ok((key, value))
}

async fn read_account(expected_id: &str) -> (Account, Option<String>) {
   let fallback = Account {
      id: expected_id.to_owned(),
      username: None,
      global_name: None,
      discriminator: None,
      account_created_at: account_created_at(expected_id),
   };
   let rows = match sql(
      "SELECT CAST(v AS TEXT) FROM meta WHERE k = 'me'".to_owned(),
      Vec::new(),
   )
   .await
   {
      Ok(rows) => rows,
      Err(error) => {
         return (
            fallback,
            Some(format!("Account display details were unavailable from the local cache: {error}")),
         );
      },
   };

   if rows.rows.len() != 1 {
      return (
         fallback,
         Some("Account display details were not present in the local cache; the active user ID was retained.".to_owned()),
      );
   }
   let Some(cell) = rows.rows.first().and_then(|row| row.first()) else {
      return (
         fallback,
         Some("Account metadata was malformed; the active user ID was retained.".to_owned()),
      );
   };
   let Some(text) = cell_string(cell) else {
      return (
         fallback,
         Some("Account metadata could not be decoded; the active user ID was retained.".to_owned()),
      );
   };
   let Some(value) = Value::parse(&text) else {
      return (
         fallback,
         Some("Account metadata was not valid JSON; the active user ID was retained.".to_owned()),
      );
   };
   if value.kind() != JsonKind::Object {
      return (
         fallback,
         Some("Account metadata was not a JSON object; the active user ID was retained.".to_owned()),
      );
   }
   let cached_id = value.get("id").and_then(|field| value_snowflake(&field));
   if cached_id.as_deref() != Some(expected_id) {
      return (
         fallback,
         Some("Cached account metadata did not match the active Sunbird account; only the active user ID was retained.".to_owned()),
      );
   }

   (
      Account {
         id: expected_id.to_owned(),
         username: text_field(&value, "username"),
         global_name: text_field(&value, "global_name"),
         discriminator: text_field(&value, "discriminator"),
         account_created_at: account_created_at(expected_id),
      },
      None,
   )
}

async fn read_servers() -> Result<(Vec<Server>, bool), String> {
   let rows = sql(
      "SELECT k, CAST(v AS TEXT) FROM guilds".to_owned(),
      Vec::new(),
   )
   .await
   .map_err(|error| format!("Could not read the local server cache: {error}"))?;

   let mut servers = Vec::with_capacity(rows.rows.len());
   let mut seen = HashSet::new();
   for (index, row) in rows.rows.iter().enumerate() {
      let (key, text) = row_pair(row, "server", index)?;
      let id = canonical_snowflake(&key)
         .ok_or_else(|| format!("The local server cache contained an invalid server ID at row {index}"))?;
      let value = Value::parse(&text)
         .ok_or_else(|| format!("The local server cache contained invalid JSON at row {index}"))?;
      if value.kind() != JsonKind::Object {
         return Err(format!("The local server cache contained a non-object record at row {index}"));
      }
      let name = value
         .get("properties")
         .and_then(|properties| properties.get("name"))
         .and_then(|name| name.text())
         .or_else(|| value.get("name").and_then(|name| name.text()))
         .map(|name| clean_text(&name))
         .filter(|name| !name.is_empty())
         .ok_or_else(|| format!("The local server cache was missing a server name at row {index}"))?;
      if seen.insert(id.clone()) {
         servers.push(Server { id, name });
      }
   }
   servers.sort_by(|left, right| left.name.to_ascii_lowercase().cmp(&right.name.to_ascii_lowercase()));
   Ok((servers, rows.rows.len() >= STORE_ROW_LIMIT))
}

fn read_user_cache_rows(rows: &[Vec<Cell>]) -> (HashMap<String, CachedUser>, usize) {
   let mut users = HashMap::new();
   let mut invalid_rows = 0usize;
   for row in rows {
      let Ok((key, text)) = row_pair(row, "user", users.len()) else {
         invalid_rows += 1;
         continue;
      };
      let Some(id) = canonical_snowflake(&key) else {
         invalid_rows += 1;
         continue;
      };
      let Some(value) = Value::parse(&text).filter(|value| value.kind() == JsonKind::Object) else {
         invalid_rows += 1;
         continue;
      };
      users.insert(id, CachedUser {
         username: text_field(&value, "username"),
         global_name: text_field(&value, "global_name"),
         discriminator: text_field(&value, "discriminator"),
      });
   }
   (users, invalid_rows)
}

struct CachedUser {
   username: Option<String>,
   global_name: Option<String>,
   discriminator: Option<String>,
}

async fn read_friends() -> Result<(Vec<Friend>, bool, Option<String>), String> {
   let user_rows = sql(
      "SELECT k, CAST(v AS TEXT) FROM users".to_owned(),
      Vec::new(),
   )
   .await;
   let (user_cache, mut metadata_warning, user_cache_truncated) = match user_rows {
      Ok(rows) => {
         let (users, invalid) = read_user_cache_rows(&rows.rows);
         let mut warnings = Vec::new();
         if invalid > 0 {
            warnings.push(format!("{invalid} malformed user-cache row(s) were ignored; friend IDs remain available."));
         }
         if rows.rows.len() >= STORE_ROW_LIMIT {
            warnings.push("The local user cache reached its 10,000-row read limit; some friend display names may be unavailable.".to_owned());
         }
         (users, (!warnings.is_empty()).then(|| warnings.join(" ")), rows.rows.len() >= STORE_ROW_LIMIT)
      },
      Err(error) => (
         HashMap::new(),
         Some(format!("Friend display names could not be read from the local user cache: {error}")),
         false,
      ),
   };

   let rows = sql(
      "SELECT CAST(v AS TEXT) FROM relationships".to_owned(),
      Vec::new(),
   )
   .await
   .map_err(|error| format!("Could not read the local relationships cache: {error}"))?;

   let mut friends = Vec::new();
   let mut seen = HashSet::new();
   for (index, row) in rows.rows.iter().enumerate() {
      let [cell] = row.as_slice() else {
         return Err(format!("The local relationships cache returned malformed row {index}"));
      };
      let text = cell_string(cell)
         .ok_or_else(|| format!("The local relationships cache returned an invalid row value at row {index}"))?;
      let value = Value::parse(&text)
         .ok_or_else(|| format!("The local relationships cache contained invalid JSON at row {index}"))?;
      if value.kind() != JsonKind::Object {
         return Err(format!("The local relationships cache contained a non-object record at row {index}"));
      }
      let id = value
         .get("user_id")
         .and_then(|field| value_snowflake(&field))
         .ok_or_else(|| format!("The local relationships cache was missing a valid user ID at row {index}"))?;
      let relationship_type = value
         .get("type")
         .and_then(|field| value_u64(&field))
         .ok_or_else(|| format!("The local relationships cache was missing a valid relationship type at row {index}"))?;
      if relationship_type != 1 || !seen.insert(id.clone()) {
         continue;
      }

      let cached = user_cache.get(&id);
      let username = cached.and_then(|user| user.username.clone());
      let global_name = cached.and_then(|user| user.global_name.clone());
      let discriminator = cached.and_then(|user| user.discriminator.clone());
      let display_name = global_name
         .as_deref()
         .or(username.as_deref())
         .map(str::to_owned)
         .unwrap_or_else(|| format!("User {id} (name not in local cache)"));
      friends.push(Friend {
         id: id.clone(),
         username,
         global_name,
         discriminator,
         display_name,
         profile_url: format!("https://discord.com/users/{id}"),
      });
   }

   friends.sort_by(|left, right| {
      left.display_name
         .to_ascii_lowercase()
         .cmp(&right.display_name.to_ascii_lowercase())
         .then_with(|| left.id.cmp(&right.id))
   });

   let truncated = rows.rows.len() >= STORE_ROW_LIMIT || user_cache_truncated;
   if rows.rows.len() >= STORE_ROW_LIMIT {
      metadata_warning = Some(match metadata_warning {
         Some(warning) => format!("{warning} The local relationships cache reached its 10,000-row read limit."),
         None => "The local relationships cache reached its 10,000-row read limit.".to_owned(),
      });
   }
   Ok((friends, truncated, metadata_warning))
}

fn section_status(status: &str, captured_at: Option<String>, message: Option<String>) -> SectionStatus {
   SectionStatus {
      status: status.to_owned(),
      captured_at,
      message,
   }
}

fn retained_status(
   previous: Option<&Backup>,
   old_status: Option<&SectionStatus>,
   reason: &str,
) -> SectionStatus {
   let Some(previous) = previous else {
      return section_status(
         "unavailable",
         None,
         Some(format!("No previous successful capture was available. {reason}")),
      );
   };
   section_status(
      "retained",
      old_status
         .and_then(|status| status.captured_at.clone())
         .or_else(|| Some(previous.exported_at.clone())),
      Some(format!("The current scan could not validate this section. Previous data was retained. {reason}")),
   )
}

fn capture_favorite_gifs(account_id: String, proto: &str) {
   match parse_favorite_gifs_proto(proto) {
      Ok(Some(gifs)) => {
         STATE.with_borrow_mut(|state| {
            state.favorite_capture = Some(FavoriteCapture {
               account_id,
               captured_at: iso8601(now()),
               gifs,
            });
         });
      },
      // A partial FrecencyUserSettings update can omit favorite_gifs.
      // Omission means "not changed", not "the user's list is empty".
      Ok(None) => {},
      Err(error) => {
         write(Level::Warn, &format!("{PLUGIN_NAME}: favorite GIF settings update was not accepted: {error}"));
      },
   }
}

async fn scan_account() {
   let Some(started_user) = current_user() else {
      show_notice("Sunbird has not identified the signed-in account yet. Try again after Discord finishes loading.");
      return;
   };

   let can_start = STATE.with_borrow_mut(|state| {
      if state.busy {
         false
      } else {
         state.busy = true;
         true
      }
   });
   if !can_start {
      show_notice("A MissMeNot backup is already running. Please wait for it to finish.");
      return;
   }

   show_notice("Scanning Sunbird's local cache. MissMeNot will not make Discord account API requests.");
   let result = scan_account_inner(started_user).await;
   match result {
      Ok(backup) => {
         let servers = backup.servers.len();
         let friends = backup.friends.len();
         let gifs = backup.favorite_gifs.len();
         let warning_count = [
            backup.warnings.account.is_some(),
            backup.warnings.servers.is_some(),
            backup.warnings.friends.is_some(),
            backup.warnings.favorite_gifs.is_some(),
         ]
         .into_iter()
         .filter(|warning| *warning)
         .count();

         STATE.with_borrow_mut(|state| state.backup = Some(backup.clone()));
         match queue_backup_storage(&backup) {
            Ok(()) => show_notice(&format!(
               "Backup prepared for this session: {servers} servers, {friends} friends and {gifs} favorite GIF links. Sunbird accepted the storage update, but durable disk persistence is not confirmed. Copy an export and save it yourself. ({warning_count} warning(s))"
            )),
            Err(error) => {
               write(Level::Warn, &format!("{PLUGIN_NAME}: storage update reported an error: {error}"));
               show_notice(&format!(
                  "Backup is available in this session: {servers} servers, {friends} friends and {gifs} favorite GIF links. Storage reported an error and disk persistence is unconfirmed. Copy an export and save it yourself."
               ));
            },
         }
      },
      Err(error) => {
         write(Level::Warn, &format!("{PLUGIN_NAME} backup: {error}"));
         show_notice(&format!("Backup scan failed: {error}"));
      },
   }

   STATE.with_borrow_mut(|state| state.busy = false);
   if PAGE.with_borrow(|page| page.is_some()) {
      if let Err(error) = render_main_page() {
         write(Level::Warn, &format!("{PLUGIN_NAME}: refreshing backup page: {error}"));
      }
   }
}

async fn scan_account_inner(started_user: u64) -> Result<Backup, String> {
   let account_id = canonical_snowflake(&started_user.to_string())
      .ok_or_else(|| "Sunbird returned an invalid active account ID".to_owned())?;
   let (account, account_warning) = read_account(&account_id).await;

   let previous = STATE.with_borrow(|state| {
      state.backup.clone().filter(|backup| backup.account.id == account_id)
   });
   let captured_at = iso8601(now());

   show_notice("Reading server records from Sunbird's local guild cache...");
   let (servers, servers_status, servers_warning) = match read_servers().await {
      Ok((servers, at_limit)) => {
         let message = if at_limit {
            Some(format!(
               "The local guild cache reached the {}-row SQL read limit. The list may be incomplete; MissMeNot does not query Discord to fill it.",
               STORE_ROW_LIMIT
            ))
         } else {
            Some("This is a snapshot of server records currently present in Sunbird's local cache, not a fresh server-list request.".to_owned())
         };
         let warning = at_limit.then(|| message.clone().unwrap_or_default());
         (
            servers,
            section_status(if at_limit { "partial" } else { "cached" }, Some(captured_at.clone()), message),
            warning,
         )
      },
      Err(error) => {
         let old_servers = previous.as_ref().map_or_else(Vec::new, |backup| backup.servers.clone());
         let status = retained_status(
            previous.as_ref(),
            previous.as_ref().map(|backup| &backup.section_status.servers),
            &error,
         );
         (old_servers, status, Some(error))
      },
   };

   show_notice("Reading friend relationships from Sunbird's local cache...");
   let (friends, friends_status, friends_warning) = match read_friends().await {
      Ok((friends, at_limit, metadata_warning)) => {
         let mut warnings = Vec::new();
         if let Some(warning) = metadata_warning {
            warnings.push(warning);
         }
         if at_limit {
            warnings.push("The local friend or user cache reached the 10,000-row SQL read limit; the capture may be incomplete.".to_owned());
         }
         let warning = (!warnings.is_empty()).then(|| warnings.join(" "));
         let message = Some(if at_limit {
            "This section was read from the local relationship cache and may be incomplete because the SQL row limit was reached.".to_owned()
         } else {
            "Friend relationships are read from Sunbird's local cache. Display names are enriched only when matching user records are cached.".to_owned()
         });
         (
            friends,
            section_status(if at_limit || warning.is_some() { "partial" } else { "cached" }, Some(captured_at.clone()), message),
            warning,
         )
      },
      Err(error) => {
         let old_friends = previous.as_ref().map_or_else(Vec::new, |backup| backup.friends.clone());
         let status = retained_status(
            previous.as_ref(),
            previous.as_ref().map(|backup| &backup.section_status.friends),
            &error,
         );
         (old_friends, status, Some(error))
      },
   };

   show_notice("Checking favorite GIF data exposed by Sunbird's gateway events...");
   let favorite_capture = STATE.with_borrow(|state| {
      state.favorite_capture.clone().filter(|capture| capture.account_id == account_id)
   });
   let (favorite_gifs, gifs_status, gifs_warning) = match favorite_capture {
      Some(capture) => (
         capture.gifs,
         section_status("updated", Some(capture.captured_at), Some("Captured from a user-settings gateway event. MissMeNot does not request account settings itself.".to_owned())),
         None,
      ),
      None => {
         let old_gifs = previous.as_ref().map_or_else(Vec::new, |backup| backup.favorite_gifs.clone());
         let reason = "No usable favorite-GIF settings payload has been exposed to this plugin in the current session. This section is not fetched directly.";
         let status = retained_status(
            previous.as_ref(),
            previous.as_ref().map(|backup| &backup.section_status.favorite_gifs),
            reason,
         );
         let warning = Some(reason.to_owned());
         (old_gifs, status, warning)
      },
   };

   if current_user() != Some(started_user) {
      return Err("The active Sunbird account changed during the scan. Mixed-account results were discarded.".to_owned());
   }

   Ok(normalize_backup(Backup {
      format: "MissMeNot account recovery backup".to_owned(),
      schema_version: 4,
      plugin_version: PLUGIN_VERSION.to_owned(),
      developer: DEVELOPER.to_owned(),
      exported_at: iso8601(now()),
      account,
      servers,
      friends,
      favorite_gifs,
      section_status: SectionStatuses {
         servers: servers_status,
         friends: friends_status,
         favorite_gifs: gifs_status,
      },
      warnings: Warnings {
         account: account_warning,
         servers: servers_warning,
         friends: friends_warning,
         favorite_gifs: gifs_warning,
      },
      recovery_notes: recovery_notes(),
   }))
}

fn queue_backup_storage(backup: &Backup) -> Result<(), String> {
   storage::set(STORAGE_BACKUP, &backup.to_json())
      .map_err(|error| format!("Sunbird storage returned {error:?}"))
}

fn export_json_text(backup: &Backup) -> String {
   let compact = backup.to_json();
   Value::parse(&compact).map_or(compact.clone(), |value| value.to_pretty_text())
}

fn status_description(name: &str, status: &SectionStatus) -> String {
   let captured = status.captured_at.as_deref().unwrap_or("not recorded");
   let mut line = format!(
      "{name}: {} (capture time: {captured})",
      if status.status.is_empty() { "unknown" } else { &status.status }
   );
   if let Some(message) = &status.message {
      line.push_str("\n  Note: ");
      line.push_str(&clean_text(message));
   }
   line
}

fn export_txt_text(backup: &Backup) -> String {
   let mut lines = Vec::new();
   lines.push("MISSMENOT - DISCORD ACCOUNT RECOVERY BACKUP".to_owned());
   lines.push(format!("Plugin version: {PLUGIN_VERSION}"));
   lines.push(format!("Developer: {DEVELOPER}"));
   lines.push(format!("Exported: {}", backup.exported_at));
   lines.push(format!("Schema version: {}", backup.schema_version));
   lines.push(String::new());

   lines.push("=== ACCOUNT IDENTIFIERS ===".to_owned());
   lines.push(format!("Discord user ID: {}", backup.account.id));
   lines.push(format!("Username: {}", backup.account.username.as_deref().unwrap_or("not in local cache")));
   lines.push(format!("Global name: {}", backup.account.global_name.as_deref().unwrap_or("not in local cache")));
   lines.push(format!("Discriminator: {}", backup.account.discriminator.as_deref().unwrap_or("not available")));
   lines.push(format!("Account created (derived from user ID): {}", backup.account.account_created_at.as_deref().unwrap_or("not available")));
   if let Some(warning) = &backup.warnings.account {
      lines.push(format!("Account metadata note: {}", clean_text(warning)));
   }
   lines.push(String::new());

   lines.push("=== SERVERS ===".to_owned());
   lines.push(format!("Total: {}", backup.servers.len()));
   lines.push(status_description("Server list", &backup.section_status.servers));
   for (index, server) in backup.servers.iter().enumerate() {
      lines.push(format!("{}. {}", index + 1, server.name));
      lines.push(format!("   Server ID: {}", server.id));
   }
   if backup.servers.is_empty() {
      lines.push("No server records available in the local cache.".to_owned());
   }
   lines.push(String::new());

   lines.push("=== FRIENDS ===".to_owned());
   lines.push(format!("Total: {}", backup.friends.len()));
   lines.push(status_description("Friends list", &backup.section_status.friends));
   for (index, friend) in backup.friends.iter().enumerate() {
      lines.push(format!("{}. {}", index + 1, friend.display_name));
      lines.push(format!("   Username: {}", friend.username.as_deref().unwrap_or("not in local cache")));
      lines.push(format!("   Global name: {}", friend.global_name.as_deref().unwrap_or("not in local cache")));
      lines.push(format!("   Discriminator: {}", friend.discriminator.as_deref().unwrap_or("not available")));
      lines.push(format!("   User ID: {}", friend.id));
      lines.push(format!("   Profile: {}", friend.profile_url));
   }
   if backup.friends.is_empty() {
      lines.push("No friend records available in the local cache.".to_owned());
   }
   lines.push(String::new());

   lines.push("=== FAVORITE GIF LINKS ===".to_owned());
   lines.push(format!("Total: {}", backup.favorite_gifs.len()));
   lines.push(status_description("Favorite GIF list", &backup.section_status.favorite_gifs));
   for (index, gif) in backup.favorite_gifs.iter().enumerate() {
      lines.push(format!("{}. {}", index + 1, gif.url));
   }
   if backup.favorite_gifs.is_empty() {
      lines.push("No favorite GIF records available from the captured settings payload.".to_owned());
   }
   lines.push(String::new());

   lines.push("=== BACKUP WARNINGS ===".to_owned());
   let warnings = [
      ("account", backup.warnings.account.as_deref()),
      ("servers", backup.warnings.servers.as_deref()),
      ("friends", backup.warnings.friends.as_deref()),
      ("favoriteGifs", backup.warnings.favorite_gifs.as_deref()),
   ];
   let mut warning_count = 0usize;
   for (name, warning) in warnings {
      if let Some(warning) = warning {
         lines.push(format!("{name}: {}", clean_text(warning)));
         warning_count += 1;
      }
   }
   if warning_count == 0 {
      lines.push("No read warnings were recorded during the latest scan.".to_owned());
   }
   lines.push(String::new());

   lines.push("=== SERVER ID LOOKUP ===".to_owned());
   lines.push("To look up a server using only its ID, try:".to_owned());
   lines.push(SERVER_LOOKUP_URL.to_owned());
   lines.push("A lookup result does not guarantee access to a private server or bypass a ban.".to_owned());
   lines.push(String::new());

   lines.push("=== RECOVERY NOTES ===".to_owned());
   for note in &backup.recovery_notes {
      lines.push(format!("- {note}"));
   }
   lines.push(String::new());
   lines.push("PERSISTENCE: This export is copied to your clipboard. Sunbird's storage API does not provide a per-write durable-disk acknowledgement, so save this export outside Sunbird.".to_owned());
   lines.push("SECURITY: Store this export privately. It does not contain passwords, session tokens, email addresses, or MFA recovery codes.".to_owned());
   lines.join("\n")
}

fn copy_json_backup() {
   let backup = STATE.with_borrow(|state| state.backup.clone());
   let Some(backup) = backup else {
      show_notice("Create a backup before exporting JSON.");
      return;
   };
   copy(&export_json_text(&backup));
   show_notice("JSON backup copied to the clipboard. Paste it into a text editor and save it as MissMeNot-backup.json.");
}

fn copy_txt_backup() {
   let backup = STATE.with_borrow(|state| state.backup.clone());
   let Some(backup) = backup else {
      show_notice("Create a backup before exporting TXT.");
      return;
   };
   copy(&export_txt_text(&backup));
   show_notice("TXT backup copied to the clipboard. Paste it into a text editor and save it as MissMeNot-backup.txt.");
}

fn show_notice(message: &str) {
   STATE.with_borrow_mut(|state| state.notice = message.to_owned());
   toast(message);
}

fn lookup_server_by_id() {
   match open_url(SERVER_LOOKUP_URL) {
      Ok(()) => toast("Opened Discorder.tools server ID lookup."),
      Err(_) => {
         copy(SERVER_LOOKUP_URL);
         toast("Could not open the link on this platform. The server ID lookup URL was copied instead.");
      },
   }
}

fn define_plugin_settings() {
   define_settings(&[
      SettingSpec {
         key: "openBackup".to_owned(),
         title: "Open MissMeNot".to_owned(),
         description: Some(
            "Open the backup page, including scan and export actions. Use this entry if the header button is unavailable on your Sunbird build.".to_owned(),
         ),
         kind: SettingKind::Button(Some(Icon::Mana("Collection".to_owned()))),
      },
      SettingSpec {
         key: "serverIdLookup".to_owned(),
         title: "Rejoining a server with its ID".to_owned(),
         description: Some(format!(
            "MissMeNot saves server names and IDs from Sunbird's local cache, not invitations. To look up a server using its ID, try {SERVER_LOOKUP_URL}. A lookup cannot bypass private-server access requirements or bans."
         )),
         kind: SettingKind::Button(Some(Icon::Mana("BrowserLink".to_owned()))),
      },
   ]);
}

fn ui_stack(gap: Space, align: Align, wrap: bool) -> Stack {
   Stack { gap, align, wrap }
}

fn add_text(
   parent: &Node,
   value: &str,
   style: TextStyle,
   next_tag: &mut u32,
) -> Result<(), String> {
   let tag = *next_tag;
   *next_tag = (*next_tag).saturating_add(1);
   let node = Node::create(
      tag,
      &Component::Text(Text {
         value: value.to_owned(),
         style,
         color: None,
      }),
   )
   .map_err(|error| error.name().to_owned())?;
   parent.insert(&node, None);
   Ok(())
}

fn make_button(label: &str, hook: Hook, style: ButtonStyle) -> Result<Node, String> {
   Node::create(
      u32::from(hook),
      &Component::Button(Button {
         label: label.to_owned(),
         icon: None,
         style,
         active: false,
         disabled: false,
      }),
   )
   .map_err(|error| error.name().to_owned())
}

fn preview_servers(servers: &[Server]) -> String {
   let lines = servers
      .iter()
      .take(30)
      .enumerate()
      .map(|(index, server)| format!("{}. {} - ID: {}", index + 1, server.name, server.id))
      .collect::<Vec<_>>();
   let mut lines = lines;
   if servers.len() > 30 {
      lines.push(format!("...and {} more. All available records are included in the exports.", servers.len() - 30));
   }
   if lines.is_empty() { "No server records available.".to_owned() } else { lines.join("\n") }
}

fn preview_friends(friends: &[Friend]) -> String {
   let mut lines = friends
      .iter()
      .take(30)
      .enumerate()
      .map(|(index, friend)| format!("{}. {} - ID: {}", index + 1, friend.display_name, friend.id))
      .collect::<Vec<_>>();
   if friends.len() > 30 {
      lines.push(format!("...and {} more. All available records are included in the exports.", friends.len() - 30));
   }
   if lines.is_empty() { "No friend records available.".to_owned() } else { lines.join("\n") }
}

fn preview_gifs(gifs: &[FavoriteGif]) -> String {
   let mut lines = gifs
      .iter()
      .take(15)
      .enumerate()
      .map(|(index, gif)| format!("{}. {}", index + 1, gif.url))
      .collect::<Vec<_>>();
   if gifs.len() > 15 {
      lines.push(format!("...and {} more. All captured GIF links are included in the exports.", gifs.len() - 15));
   }
   if lines.is_empty() { "No favorite GIF records available from the current settings events.".to_owned() } else { lines.join("\n") }
}

fn render_main_page() -> Result<(), String> {
   PAGE.with_borrow_mut(|page| *page = None);
   let (backup, busy, notice) = STATE.with_borrow(|state| {
      (state.backup.clone(), state.busy, state.notice.clone())
   });
   let root = Node::create(
      u32::from(Hook::PageRoot),
      &Component::Column(ui_stack(Space::Md, Align::Stretch, false)),
   )
   .map_err(|error| error.name().to_owned())?;
   let mut next_tag = 1000u32;

   add_text(
      &root,
      "MissMeNot 1.1.2 by Toxin.Zero\n\nA read-only backup reference for Discord account identifiers, cached server and friend records, and favorite GIF links when Sunbird exposes their settings payload. This plugin does not issue Discord account API requests.",
      TextStyle::Body,
      &mut next_tag,
   )?;
   add_text(&root, &notice, TextStyle::Muted, &mut next_tag)?;

   let actions = Node::create(
      100,
      &Component::Row(ui_stack(Space::Sm, Align::Center, true)),
   )
   .map_err(|error| error.name().to_owned())?;
   actions.insert(
      &make_button(
         if busy { "Backup running..." } else { "Scan local cache & prepare backup" },
         Hook::Scan,
         ButtonStyle::Primary,
      )?,
      None,
   );
   actions.insert(&make_button("Copy JSON backup", Hook::CopyJson, ButtonStyle::Secondary)?, None);
   actions.insert(&make_button("Copy TXT backup", Hook::CopyTxt, ButtonStyle::Secondary)?, None);
   actions.insert(&make_button("Look up server ID", Hook::ServerLookup, ButtonStyle::Ghost)?, None);
   root.insert(&actions, None);

   add_text(
      &root,
      "Important: servers and friends are read from Sunbird's local cache, not refreshed from Discord. Favorite GIF links are captured only when a suitable settings payload arrives through the gateway. If a section has not been exposed, it is marked unavailable or its previous capture is retained.",
      TextStyle::Muted,
      &mut next_tag,
   )?;

   if let Some(backup) = backup {
      add_text(&root, "Account identifiers", TextStyle::Heading, &mut next_tag)?;
      let account_text = format!(
         "User ID: {}\nUsername: {}\nGlobal name: {}\nDiscriminator: {}\nAccount created (derived from ID): {}\nBackup prepared: {}",
         backup.account.id,
         backup.account.username.as_deref().unwrap_or("not in local cache"),
         backup.account.global_name.as_deref().unwrap_or("not in local cache"),
         backup.account.discriminator.as_deref().unwrap_or("not available"),
         backup.account.account_created_at.as_deref().unwrap_or("not available"),
         backup.exported_at,
      );
      add_text(&root, &account_text, TextStyle::Body, &mut next_tag)?;

      add_text(&root, "Backup contents and freshness", TextStyle::Heading, &mut next_tag)?;
      let details = format!(
         "{}\n\n{}\n\n{}",
         status_description("Servers", &backup.section_status.servers),
         status_description("Friends", &backup.section_status.friends),
         status_description("Favorite GIFs", &backup.section_status.favorite_gifs),
      );
      add_text(&root, &details, TextStyle::Body, &mut next_tag)?;

      add_text(&root, "Servers", TextStyle::Heading, &mut next_tag)?;
      add_text(&root, &preview_servers(&backup.servers), TextStyle::Body, &mut next_tag)?;
      add_text(&root, "Friends", TextStyle::Heading, &mut next_tag)?;
      add_text(&root, &preview_friends(&backup.friends), TextStyle::Body, &mut next_tag)?;
      add_text(&root, "Favorite GIF links", TextStyle::Heading, &mut next_tag)?;
      add_text(&root, &preview_gifs(&backup.favorite_gifs), TextStyle::Body, &mut next_tag)?;

      let warnings = [
         backup.warnings.account.as_ref().map(|warning| format!("Account: {}", clean_text(warning))),
         backup.warnings.servers.as_ref().map(|warning| format!("Servers: {}", clean_text(warning))),
         backup.warnings.friends.as_ref().map(|warning| format!("Friends: {}", clean_text(warning))),
         backup.warnings.favorite_gifs.as_ref().map(|warning| format!("Favorite GIFs: {}", clean_text(warning))),
      ]
      .into_iter()
      .flatten()
      .collect::<Vec<_>>();
      if !warnings.is_empty() {
         add_text(&root, "Scan warnings", TextStyle::Heading, &mut next_tag)?;
         add_text(&root, &warnings.join("\n"), TextStyle::Muted, &mut next_tag)?;
      }
   } else {
      add_text(
         &root,
         "No backup prepared yet. Select 'Scan local cache & prepare backup'. After scanning, copy the JSON or TXT export and save it outside Sunbird.",
         TextStyle::Body,
         &mut next_tag,
      )?;
   }

   add_text(
      &root,
      "Persistence and recovery limitations\nA successful storage::set call does not confirm that the backup has reached durable disk storage. MissMeNot therefore describes the backup as prepared, not saved. Copy JSON or TXT and save it manually.\n\nThis is a reference backup, not an account restoration tool. It cannot restore messages, re-add friends, restore server membership, reverse account termination, or bypass private-server restrictions.\n\nThe export contains account-identifying information. Store it privately. It does not include email addresses, passwords, session tokens, or MFA recovery codes.",
      TextStyle::Muted,
      &mut next_tag,
   )?;

   let mounted = open_page("MissMeNot Account Backup", &root)
      .map_err(|error| error.name().to_owned())?;
   PAGE.with_borrow_mut(|page| {
      *page = Some(Page {
         _mounted: mounted,
         _root: root,
      });
   });
   Ok(())
}

fn create_header_button() -> Result<(), String> {
   let node = Node::create(
      u32::from(Hook::Header),
      &Component::Button(Button {
         label: "MissMeNot".to_owned(),
         icon: Some(Icon::Mana("Collection".to_owned())),
         style: ButtonStyle::Icon,
         active: false,
         disabled: false,
      }),
   )
   .map_err(|error| error.name().to_owned())?;
   let mounted = mount(Slot::HeaderActions.name(), &node)
      .map_err(|error| error.name().to_owned())?;
   HEADER.with_borrow_mut(|header| {
      *header = Some(Header {
         _mounted: mounted,
         _node: node,
      });
   });
   Ok(())
}

fn capture_event_settings(payload: &Payload) {
   let json = payload.json();
   let Some(settings) = json.get("settings") else {
      return;
   };

   // Type 1 is PRELOADED_USER_SETTINGS. Favorite GIFs live in type 2, FRECENCY_AND_FAVORITES_SETTINGS.
   let settings_type = settings
      .get("type")
      .and_then(|kind| value_u64(&kind));
   if settings_type != Some(FRECENCY_SETTINGS_TYPE) {
      return;
   }

   let Some(proto) = settings.get("proto").and_then(|value| value.text()) else {
      return;
   };
   let Some(account_id) = current_user()
      .and_then(|id| canonical_snowflake(&id.to_string()))
   else {
      return;
   };

   capture_favorite_gifs(account_id, &proto);
}

struct MissMeNot;

#[sunbird_sdk::plugin(
   tags: Hook,
   grants: [gateway],
   description: "Prepares a read-only backup from Sunbird's local cache and captured settings events, with JSON and TXT exports",
   version: "1.1.2",
   author: "Toxin.Zero",
)]
impl Plugin for MissMeNot {
   async fn init() -> Result<(), String> {
      define_plugin_settings();

      if let Some(text) = storage::get(STORAGE_BACKUP) {
         match parse_backup(&text) {
            Ok(backup) => STATE.with_borrow_mut(|state| state.backup = Some(backup)),
            Err(error) => write(Level::Warn, &format!("{PLUGIN_NAME}: stored backup was not loaded: {error}")),
         }
      }

      let filter = Filter {
         channel: None,
         guild: None,
         author: None,
      };
      let mut subscriptions = Vec::new();
      if let Ok(subscription) = subscribe(
         Hook::SettingsUpdate.into(),
         Event::UserSettingsProtoUpdate.name(),
         filter,
      ) {
         subscriptions.push(subscription);
      }
      SUBSCRIPTIONS.with_borrow_mut(|slot| *slot = subscriptions);

      if let Err(error) = create_header_button() {
         write(Level::Info, &format!("{PLUGIN_NAME}: header button unavailable on this build: {error}"));
      }
      show_notice("Ready. MissMeNot reads the local cache and does not issue Discord account API requests.");
      Ok(())
   }

   async fn gateway_event(tag: Hook, payload: &Payload) {
      if tag == Hook::SettingsUpdate {
         capture_event_settings(payload);
      }
   }

   async fn ui_event(tag: Hook, event: UiEvent, _place: sunbird::plugin::types::Place) {
      if tag == Hook::PageRoot && matches!(event, UiEvent::Dismissed) {
         PAGE.with_borrow_mut(|page| *page = None);
         return;
      }
      if !matches!(event, UiEvent::Press) {
         return;
      }
      match tag {
         Hook::Header => {
            if let Err(error) = render_main_page() {
               toast(&format!("Could not open MissMeNot: {error}"));
               write(Level::Warn, &format!("{PLUGIN_NAME}: opening page: {error}"));
            }
         },
         Hook::Scan => scan_account().await,
         Hook::CopyJson => copy_json_backup(),
         Hook::CopyTxt => copy_txt_backup(),
         Hook::ServerLookup => lookup_server_by_id(),
         Hook::PageRoot | Hook::SettingsUpdate => {},
      }
   }

   async fn setting_pressed(key: String) {
      match key.as_str() {
         "openBackup" => {
            if let Err(error) = render_main_page() {
               toast(&format!("Could not open MissMeNot: {error}"));
               write(Level::Warn, &format!("{PLUGIN_NAME}: opening page from settings: {error}"));
            }
         },
         "serverIdLookup" => {
            copy(SERVER_LOOKUP_URL);
            toast("Discorder.tools server ID lookup URL copied to the clipboard.");
         },
         _ => {},
      }
   }
}

// Only type-2 FRECENCY_AND_FAVORITES_SETTINGS contains the favorite GIF map.
// READY.user_settings_proto is type 1 (PRELOADED_USER_SETTINGS) and must not be passed to this parser. A partial type-2 update may omit favorite_gifs.
enum ProtoValue {
   Varint,
   Bytes(Vec<u8>),
   Fixed,
}

struct ProtoField {
   number: u64,
   value: ProtoValue,
}

fn decode_base64(input: &str) -> Result<Vec<u8>, String> {
   let mut bytes = Vec::with_capacity(input.len() * 3 / 4);
   let mut accumulator = 0u32;
   let mut bit_count = 0u32;
   for byte in input.bytes() {
      let value = match byte {
         b'A'..=b'Z' => Some(byte - b'A'),
         b'a'..=b'z' => Some(byte - b'a' + 26),
         b'0'..=b'9' => Some(byte - b'0' + 52),
         b'+' | b'-' => Some(62),
         b'/' | b'_' => Some(63),
         b'=' => break,
         b' ' | b'\n' | b'\r' | b'\t' => None,
         _ => return Err("Favorite GIF settings contained invalid base64 data".to_owned()),
      };
      if let Some(value) = value {
         accumulator = (accumulator << 6) | u32::from(value);
         bit_count += 6;
         if bit_count >= 8 {
            bit_count -= 8;
            bytes.push(((accumulator >> bit_count) & 0xff) as u8);
            accumulator &= (1u32 << bit_count) - 1;
         }
      }
      if bytes.len() > 10 * 1024 * 1024 {
         return Err("Favorite GIF settings payload is unexpectedly large".to_owned());
      }
   }
   Ok(bytes)
}

fn read_varint(bytes: &[u8], offset: &mut usize) -> Result<u64, String> {
   let mut result = 0u64;
   let mut shift = 0u32;
   loop {
      let byte = *bytes
         .get(*offset)
         .ok_or_else(|| "Unexpected end of favorite GIF protobuf data".to_owned())?;
      *offset += 1;
      if shift == 63 && byte & 0x7e != 0 {
         return Err("Favorite GIF protobuf varint overflow".to_owned());
      }
      result |= u64::from(byte & 0x7f)
         .checked_shl(shift)
         .ok_or_else(|| "Favorite GIF protobuf varint overflow".to_owned())?;
      if byte & 0x80 == 0 {
         return Ok(result);
      }
      shift += 7;
      if shift >= 64 {
         return Err("Favorite GIF protobuf varint is too long".to_owned());
      }
   }
}

fn read_proto_fields(bytes: &[u8]) -> Result<Vec<ProtoField>, String> {
   let mut fields = Vec::new();
   let mut offset = 0usize;
   while offset < bytes.len() {
      let tag = read_varint(bytes, &mut offset)?;
      let number = tag >> 3;
      let wire = (tag & 7) as u8;
      if number == 0 {
         return Err("Favorite GIF protobuf contained an invalid field tag".to_owned());
      }
      let value = match wire {
         0 => {
            let _ = read_varint(bytes, &mut offset)?;
            ProtoValue::Varint
         },
         1 => {
            let end = offset.checked_add(8).ok_or("Invalid protobuf length")?;
            if end > bytes.len() {
               return Err("Truncated favorite GIF protobuf field".to_owned());
            }
            offset = end;
            ProtoValue::Fixed
         },
         2 => {
            let length = usize::try_from(read_varint(bytes, &mut offset)?)
               .map_err(|_| "Favorite GIF protobuf field is too large")?;
            let end = offset.checked_add(length).ok_or("Invalid protobuf length")?;
            if end > bytes.len() {
               return Err("Truncated favorite GIF protobuf field".to_owned());
            }
            let value = bytes[offset..end].to_vec();
            offset = end;
            ProtoValue::Bytes(value)
         },
         5 => {
            let end = offset.checked_add(4).ok_or("Invalid protobuf length")?;
            if end > bytes.len() {
               return Err("Truncated favorite GIF protobuf field".to_owned());
            }
            offset = end;
            ProtoValue::Fixed
         },
         _ => return Err(format!("Unsupported favorite GIF protobuf wire type {wire}")),
      };
      fields.push(ProtoField { number, value });
   }
   Ok(fields)
}

fn parse_favorite_gif_entry(bytes: &[u8]) -> Result<FavoriteGif, String> {
   let fields = read_proto_fields(bytes)?;
   let mut url = None;
   for field in fields {
      if field.number == 1 {
         let ProtoValue::Bytes(value) = field.value else {
            return Err("Favorite GIF map entry had a malformed URL key".to_owned());
         };
         let value = String::from_utf8(value)
            .map_err(|_| "Favorite GIF URL was not valid UTF-8".to_owned())?;
         if !valid_http_url(&value) {
            return Err("Favorite GIF map entry contained an invalid URL".to_owned());
         }
         url = Some(value);
      }
   }
   url.map(|url| FavoriteGif { url })
      .ok_or_else(|| "Favorite GIF map entry was missing its URL key".to_owned())
}

fn parse_favorite_gifs_proto(encoded: &str) -> Result<Option<Vec<FavoriteGif>>, String> {
   let decoded = decode_base64(encoded)?;
   let root = read_proto_fields(&decoded)?;
   // FrecencyUserSettings.favorite_gifs is protobuf field 2. If the field is absent, this update did not touch favorite GIFs. Do not convert omission into an empty snapshot, or a partial settings update can erase good data.
   let mut found_favorite_gifs = false;
   let mut found_gif_map_entry = false;
   let mut gifs = Vec::new();
   let mut seen = HashSet::new();

   for field in root {
      if field.number != 2 {
         continue;
      }
      found_favorite_gifs = true;
      let ProtoValue::Bytes(favorite_block) = field.value else {
         return Err("Favorite GIF settings field had an unexpected wire type".to_owned());
      };

      // Protobuf permits repeated occurrences of a singular embedded message; their fields merge, so collect every favorite map entry we encounter.
      let favorite_fields = read_proto_fields(&favorite_block)?;
      for favorite_field in favorite_fields {
         if favorite_field.number != 1 {
            continue;
         }
         found_gif_map_entry = true;
         let ProtoValue::Bytes(entry) = favorite_field.value else {
            return Err("Favorite GIF collection contained a malformed map entry".to_owned());
         };
         let gif = parse_favorite_gif_entry(&entry)?;
         if seen.insert(gif.url.clone()) {
            gifs.push(gif);
         }
      }
   }

   // An embedded FavoriteGIFs block can carry only `hide_tooltip` (field 2) while leaving its `gifs` map untouched. Since an empty protobuf map is
   // indistinguishable from an omitted map in a partial update, only treat a payload containing at least one map entry as a new snapshot. This favors
   // retaining the last known list over accidentally erasing it.
   if found_favorite_gifs && found_gif_map_entry {
      Ok(Some(gifs))
   } else {
      Ok(None)
   }
}
