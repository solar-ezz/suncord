//! `version.json`'s `discord_loaders` (`web/tools/bundle-plugins.ts`): a
//! Discord build the site's newest loader no longer runs on, mapped to the
//! last release's loader that did, which the site keeps at
//! `loaders/<release>/<file>`. Read without a JSON parser, like the rest of
//! `version.json` here, but only inside that map, whose keys never repeat a
//! loader's file name.

/// The loader the site keeps for one Discord build on one platform.
#[derive(Debug, PartialEq, Eq)]
pub struct Mapped<'a> {
   /// The release it shipped in, which names its folder under `loaders/`.
   pub release: &'a str,
   /// Its `phoenix-version:` marker, which `version.txt` records.
   pub version: &'a str,
}

/// `build`'s entry for `platform` (`windows-x86_64`), or `None` when the
/// site's newest loader is the one for it.
pub fn mapped<'a>(manifest: &'a str, build: &str, platform: &str) -> Option<Mapped<'a>> {
   let map = object_after(manifest, "\"discord_loaders\"")?;
   let entry = object_after(map, &format!("\"{build}\""))?;
   let crcs = object_after(entry, "\"crcs\"")?;
   let release = string_after(entry, "\"release\"")?;
   let version = string_after(entry, "\"version\"")?;
   // Both end up in a URL and a file name.
   let tag = release.strip_prefix('v')?;
   if tag.is_empty()
      || !tag
         .bytes()
         .all(|byte| byte.is_ascii_digit() || byte == b'.')
   {
      return None;
   }
   if version.is_empty()
      || !version
         .bytes()
         .all(|byte| byte.is_ascii_alphanumeric() || byte == b'.' || byte == b'-')
   {
      return None;
   }
   // A release without a loader for `platform` keeps none for it. Its bytes
   // are checked against the `sha256` map instead of this CRC-32.
   value_after(crcs, &format!("\"{platform}\""))?;
   Some(Mapped { release, version })
}

/// What follows `key` and its colon.
fn value_after<'a>(text: &'a str, key: &str) -> Option<&'a str> {
   let rest = &text[text.find(key)? + key.len()..];
   Some(rest.trim_start().strip_prefix(':')?.trim_start())
}

fn string_after<'a>(text: &'a str, key: &str) -> Option<&'a str> {
   let rest = value_after(text, key)?.strip_prefix('"')?;
   rest.get(..rest.find('"')?)
}

/// The inside of the object `key` names, up to its matching brace.
fn object_after<'a>(text: &'a str, key: &str) -> Option<&'a str> {
   let body = value_after(text, key)?.strip_prefix('{')?;
   let mut depth = 0u32;
   let mut quoted = false;
   let mut escaped = false;
   for (at, byte) in body.bytes().enumerate() {
      match byte {
         _ if escaped => escaped = false,
         b'\\' if quoted => escaped = true,
         b'"' => quoted = !quoted,
         b'{' if !quoted => depth += 1,
         b'}' if !quoted => {
            if depth == 0 {
               return body.get(..at);
            }
            depth -= 1;
         },
         _ => {},
      }
   }
   None
}

#[cfg(test)]
mod tests {
   use super::*;

   const MANIFEST: &str = r#"{
  "loader": "2026.12.09.1200-abcdef0",
  "loader_crcs": {
    "phoenix-windows-x86_64.dll": 11
  },
  "plugins": {
    "a{b": 3
  },
  "discord_loaders": {
    "0.1.0.2383": {
      "release": "v0.6.2",
      "version": "2026.12.02.2308-0123456",
      "crcs": {
        "linux-x86_64": 1,
        "windows-x86_64": 22
      }
    },
    "0.1.0.2498": {
      "release": "v0.7.1",
      "version": "2026.12.06.1934-bb475f2",
      "crcs": {
        "windows-aarch64": 33
      }
    }
  }
}"#;

   #[test]
   fn finds_a_mapped_build() {
      assert_eq!(
         mapped(MANIFEST, "0.1.0.2383", "windows-x86_64"),
         Some(Mapped {
            release: "v0.6.2",
            version: "2026.12.02.2308-0123456",
         })
      );
      assert_eq!(
         mapped(MANIFEST, "0.1.0.2498", "windows-aarch64").map(|found| found.release),
         Some("v0.7.1")
      );
   }

   #[test]
   fn leaves_other_builds_to_the_newest_loader() {
      // Not mapped, mapped for another platform, and no map at all.
      assert_eq!(mapped(MANIFEST, "0.1.0.2600", "windows-x86_64"), None);
      assert_eq!(mapped(MANIFEST, "0.1.0.2498", "windows-x86_64"), None);
      assert_eq!(mapped(MANIFEST, "0.1.0", "windows-x86_64"), None);
      assert_eq!(
         mapped(
            r#"{"loader": "1", "loader_crcs": {}}"#,
            "0.1.0.2383",
            "windows-x86_64"
         ),
         None
      );
      assert_eq!(
         mapped(r#"{"discord_loaders": {}}"#, "0.1.0.2383", "windows-x86_64"),
         None
      );
   }

   #[test]
   fn refuses_paths_in_a_release_or_version() {
      let bad_release = MANIFEST.replace("v0.6.2", "v0.6.2/../..");
      assert_eq!(mapped(&bad_release, "0.1.0.2383", "windows-x86_64"), None);
      let bad_version = MANIFEST.replace("2026.12.02.2308-0123456", "a/b");
      assert_eq!(mapped(&bad_version, "0.1.0.2383", "windows-x86_64"), None);
      // Cut off mid-object.
      assert_eq!(
         mapped(
            &MANIFEST[..MANIFEST.len() / 2],
            "0.1.0.2498",
            "windows-aarch64"
         ),
         None
      );
   }
}
