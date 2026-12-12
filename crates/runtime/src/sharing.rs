use std::{
   collections::BTreeSet,
   fmt::Write as _,
   io::Read,
};

use base64::{
   Engine,
   engine::general_purpose::URL_SAFE_NO_PAD,
};
use flate2::{
   Compression,
   read::DeflateDecoder,
   write::DeflateEncoder,
};
use serde::{
   Deserialize,
   Serialize,
};

use crate::{
   PluginState,
   fetch,
   plugins,
   try_set_enabled,
};

pub const IMPORT: &str = "import shared plugins";
pub const SHARE: &str = "share plugins";
pub const IMPORT_DESCRIPTION: &str = "Enable installed plugins from a PatchCord or Suncord share";
pub const SHARE_DESCRIPTION: &str = "Copy a share link for your enabled plugins";
const CLOUD: &str = "https://patchcord.itssolar.dev/cloud/";
const PREFIX: &str = "patchcord-share-v1:";
const MAX_CODE: usize = 64 * 1024;
const MAX_DATA: usize = 128 * 1024;

pub fn typed(text: &str) -> Option<(&'static str, &str)> {
   let text = text.strip_prefix('/')?;
   for name in [IMPORT, SHARE] {
      if let Some(rest) = text.strip_prefix(name)
         && (rest.is_empty() || rest.starts_with(char::is_whitespace) || rest.starts_with(':'))
      {
         return Some((name, rest.trim_start().trim_start_matches(':').trim_start()));
      }
   }
   None
}

const ALIASES: &[(&str, &str)] = &[
   ("always-expand-roles", "AlwaysExpandRoles"),
   ("anonymise-file-names", "AnonymiseFileNames"),
   ("at-someone", "AtSomeone"),
   ("bigger-stream-preview", "BiggerStreamPreview"),
   ("block-keywords", "BlockKeywords"),
   ("blur-nsfw", "BlurNSFW"),
   ("call-timer", "CallTimer"),
   ("clear-urls", "ClearURLs"),
   ("client-theme", "ClientTheme"),
   ("copy-file-contents", "CopyFileContents"),
   ("copy-profile-colors", "CopyProfileColors"),
   ("copy-sticker-links", "CopyStickerLinks"),
   ("copy-user-mention", "CopyUserMention"),
   ("copy-user-urls", "CopyUserURLs"),
   ("custom-commands", "CustomCommands"),
   ("dearrow", "Dearrow"),
   ("decode-base64", "DecodeBase64"),
   ("disable-call-idle", "DisableCallIdle"),
   ("friend-codes", "FriendCodes"),
   ("friend-invites", "FriendInvites"),
   ("game-activity-toggle", "GameActivityToggle"),
   ("gif-paste", "GifPaste"),
   ("global-badges", "GlobalBadges"),
   ("google-that", "GoogleThat"),
   ("in-role", "InRole"),
   ("ingtoninator", "Ingtoninator"),
   ("member-count", "MemberCount"),
   ("message-latency", "MessageLatency"),
   ("more-quick-reactions", "MoreQuickReactions"),
   ("new-guild-settings", "NewGuildSettings"),
   ("new-plugins-manager", "NewPluginsManager"),
   ("no-blocked-messages", "NoBlockedMessages"),
   ("no-f1", "NoF1"),
   ("no-pending-count", "NoPendingCount"),
   ("no-profile-themes", "NoProfileThemes"),
   ("no-reply-mention", "NoReplyMention"),
   ("notification-volume", "NotificationVolume"),
   ("pin-icon", "PinIcon"),
   ("platform-spoofer", "PlatformSpoofer"),
   ("polish-wording", "PolishWording"),
   ("questify", "Questify"),
   ("read-all", "ReadAllNotificationsButton"),
   ("reverse-image-search", "ReverseImageSearch"),
   ("send-timestamps", "SendTimestamps"),
   ("server-info", "ServerInfo"),
   ("server-list-indicators", "ServerListIndicators"),
   ("show-me-your-name", "ShowMeYourName"),
   ("force-owner-crown", "ForceOwnerCrown"),
   ("show-timeout-duration", "ShowTimeoutDuration"),
   ("silent-message-toggle", "SilentMessageToggle"),
   ("silent-typing", "SilentTyping"),
   ("talk-in-reverse", "TalkInReverse"),
   ("text-replace", "TextReplace"),
   ("translate", "Translate"),
   ("translate-plus", "Translate+"),
   ("typing-indicator", "TypingIndicator"),
   ("unit-converter", "UnitConverter"),
   ("unlocked-avatar-zoom", "UnlockedAvatarZoom"),
   ("unsuppress-embeds", "UnsuppressEmbeds"),
   ("valid-user", "ValidUser"),
   ("view-icons", "ViewIcons"),
   ("view-raw", "ViewRaw"),
   ("voice-download", "VoiceDownload"),
   ("write-upper-case", "WriteUpperCase"),
   ("better-role-context", "BetterRoleContext"),
   ("invite-defaults", "InviteDefaults"),
   ("message-logger", "MessageLogger"),
   ("message-notifier", "MessageNotifier"),
   ("more-commands", "MoreCommands"),
   ("mutual-group-dms", "MutualGroupDMs"),
   ("patchcord-test", "PatchcordTest"),
   ("repeat-messages", "RepeatMessages"),
   ("reply-ping-control", "ReplyPingControl"),
   ("signature", "Signature"),
   ("silence-users", "SilenceUsers"),
   ("song-link", "SongLink"),
   ("split-large-messages", "SplitLargeMessages"),
   ("who-reacted", "WhoReacted"),
   ("export-messages", "ExportMessages"),
   ("message-burst", "MessageBurst"),
   ("normalize-message-links", "NormalizeMessageLinks"),
   ("sed-enhanced", "SedEnhanced"),
   ("status-presets", "StatusPresets"),
   ("unindent", "Unindent"),
   ("keyword-notify", "KeywordNotify"),
];

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
enum Mode {
   All,
   Specific,
}

#[derive(Deserialize, Serialize)]
struct Share {
   v:       u8,
   mode:    Mode,
   plugins: BTreeSet<String>,
}

#[derive(Serialize, Deserialize)]
struct Code {
   code: String,
}

#[derive(Deserialize)]
struct CloudId {
   id: String,
}

fn valid_name(name: &str) -> bool {
   !name.is_empty()
      && name.len() <= 100
      && name
         .bytes()
         .all(|byte| byte.is_ascii_alphanumeric() || b"-_.+".contains(&byte))
}

fn encode(plugins: BTreeSet<String>) -> Result<String, String> {
   let share = Share {
      v: 1,
      mode: Mode::All,
      plugins,
   };
   let mut encoder = DeflateEncoder::new(Vec::new(), Compression::default());
   serde_json::to_writer(&mut encoder, &share).map_err(|err| err.to_string())?;
   let bytes = encoder.finish().map_err(|err| err.to_string())?;
   Ok(format!("{PREFIX}{}", URL_SAFE_NO_PAD.encode(bytes)))
}

fn decode(code: &str) -> Result<Share, String> {
   let invalid = || "Invalid PatchCord share code.".to_owned();
   let code = code.trim();
   let payload = code
      .strip_prefix(PREFIX)
      .unwrap_or(code)
      .trim_end_matches('=');
   if code.len() > MAX_CODE {
      return Err(invalid());
   }
   let bytes = URL_SAFE_NO_PAD.decode(payload).map_err(|_| invalid())?;
   let mut data = Vec::new();
   DeflateDecoder::new(&*bytes)
      .take((MAX_DATA + 1) as u64)
      .read_to_end(&mut data)
      .map_err(|_| invalid())?;
   if data.len() > MAX_DATA {
      return Err(invalid());
   }
   let share: Share = serde_json::from_slice(&data).map_err(|_| invalid())?;
   if share.v != 1
      || share.plugins.len() > 1000
      || !share.plugins.iter().all(|name| valid_name(name))
   {
      return Err(invalid());
   }
   Ok(share)
}

fn valid_id(id: &str) -> bool {
   !id.is_empty()
      && id.len() <= 100
      && id
         .bytes()
         .all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte))
}

fn cloud_id(url: &str) -> Option<&str> {
   let id = url
      .strip_prefix(CLOUD)?
      .split(['?', '#'])
      .next()?
      .trim_end_matches('/');
   valid_id(id).then_some(id)
}

fn cloud<T: for<'de> Deserialize<'de>>(url: String, body: Option<Vec<u8>>) -> Result<T, String> {
   let method = if body.is_some() { "POST" } else { "GET" };
   let response = fetch::send(&fetch::Request {
      url,
      method: method.to_owned(),
      headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
      body,
      follow_redirects: false,
   })
   .map_err(|err| err.to_string())?;
   if !(200..300).contains(&response.status) {
      return Err(format!(
         "PatchCord Cloud returned HTTP {}.",
         response.status
      ));
   }
   serde_json::from_slice(&response.body)
      .map_err(|_| "Invalid PatchCord Cloud response.".to_owned())
}

fn upload(code: &str) -> Result<String, String> {
   let body = serde_json::to_vec(&Code {
      code: code.to_owned(),
   })
   .map_err(|err| err.to_string())?;
   let saved: CloudId = cloud(format!("{CLOUD}index.php"), Some(body))?;
   if !valid_id(&saved.id) {
      return Err("Invalid PatchCord Cloud share ID.".to_owned());
   }
   Ok(format!("{CLOUD}{}", saved.id))
}

fn read_share(input: &str) -> Result<Share, String> {
   let input = input.trim().trim_matches('`').trim();
   let input = input
      .strip_prefix('<')
      .and_then(|url| url.strip_suffix('>'))
      .unwrap_or(input);
   if let Some(id) = cloud_id(input) {
      let result: Code = cloud(format!("{CLOUD}{id}"), None)?;
      return decode(&result.code);
   }
   if input.contains("://") {
      return Err("Use a PatchCord Cloud share link or a share code.".to_owned());
   }
   decode(input)
}

fn import(input: &str) -> Result<String, String> {
   let share = read_share(input)?;
   if share.plugins.is_empty() {
      return Err("This share contains no plugins.".to_owned());
   }
   let installed = plugins();
   let mut seen = BTreeSet::new();
   let mut enabled = 0;
   let mut already = 0;
   let mut unavailable = Vec::new();
   for incoming in share.plugins {
      let name = ALIASES
         .iter()
         .find(|(_, alias)| alias.eq_ignore_ascii_case(&incoming))
         .map_or(incoming.as_str(), |(name, _)| *name);
      let Some(plugin) = installed
         .iter()
         .find(|plugin| plugin.name.eq_ignore_ascii_case(name))
      else {
         unavailable.push(incoming);
         continue;
      };
      if !seen.insert(&plugin.name) {
         continue;
      }
      match plugin.state {
         PluginState::On => already += 1,
         PluginState::Off
            if try_set_enabled(&plugin.name, true).is_ok()
               && plugins().iter().any(|loaded| {
                  loaded.name == plugin.name && matches!(loaded.state, PluginState::On)
               }) =>
         {
            enabled += 1;
         },
         _ => unavailable.push(incoming),
      }
   }
   let mut summary = format!("Enabled {enabled}. Already enabled {already}.");
   if !unavailable.is_empty() {
      let _ = write!(
         summary,
         " Unavailable ({}): {}",
         unavailable.len(),
         unavailable
            .iter()
            .take(8)
            .cloned()
            .collect::<Vec<_>>()
            .join(", ")
      );
      if unavailable.len() > 8 {
         summary.push_str(", …");
      }
   }
   Ok(summary)
}

fn share(format: &str) -> Result<String, String> {
   if !matches!(format, "" | "url" | "code") {
      return Err("Choose url or code as the share format.".to_owned());
   }
   let names = plugins()
      .into_iter()
      .filter(|plugin| matches!(plugin.state, PluginState::On) && valid_name(&plugin.name))
      .map(|plugin| {
         ALIASES
            .iter()
            .find(|(name, _)| *name == plugin.name)
            .map_or_else(|| plugin.name.clone(), |(_, alias)| (*alias).to_owned())
      })
      .collect::<BTreeSet<_>>();
   if names.is_empty() {
      return Err("You have no enabled plugins to share.".to_owned());
   }
   let code = encode(names)?;
   let (text, notice) = if format == "code" {
      (code, "Plugin share code copied.")
   } else {
      upload(&code).map_or(
         (code, "PatchCord Cloud was unavailable. Share code copied."),
         |url| (url, "Plugin share link copied."),
      )
   };
   crate::platform()
      .ok_or("Suncord is still starting.")?
      .copy(&text)
      .map_err(|_| "Could not copy the plugin share to the clipboard.")?;
   Ok(notice.to_owned())
}

pub fn run(name: &str, input: &str) {
   let result = match name {
      IMPORT => import(input),
      SHARE => share(input.trim()),
      _ => return,
   };
   crate::toast(&result.unwrap_or_else(|err| err));
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn patchcord_fixture_and_round_trip() {
      let code = "patchcord-share-v1:q1YqU7Iy1FHKzU9JVbJSKi5ITc5My0xW0lEqyClNz8wrVrKKVnLOL6gMLU4tCg3yKQbKBGfmpOaVhFQWZOalK8XWAgA";
      let expected = BTreeSet::from(["CopyUserURLs".to_owned(), "SilentTyping".to_owned()]);
      assert_eq!(
         read_share(&format!("```\n{code}\n```")).unwrap().plugins,
         expected
      );
      assert_eq!(
         decode(&encode(expected.clone()).unwrap()).unwrap().plugins,
         expected
      );
      assert!(decode("patchcord-share-v1:bad").is_err());
   }

   #[test]
   fn cloud_origin_is_fixed() {
      assert_eq!(
         cloud_id("https://patchcord.itssolar.dev/cloud/abc-12?x=y"),
         Some("abc-12")
      );
      assert_eq!(
         cloud_id("https://patchcord.itssolar.dev/cloud/../index.php"),
         None
      );
      assert_eq!(cloud_id("https://other.example/cloud/abc-12"), None);
   }

   #[test]
   fn typed_import_accepts_the_share_after_a_colon() {
      assert_eq!(typed("/import shared plugins: abc"), Some((IMPORT, "abc")));
      assert_eq!(typed("/share plugins code"), Some((SHARE, "code")));
      assert_eq!(typed("/share pluginstore"), None);
   }
}
