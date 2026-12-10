//! Checks `version.json` against the Sunbird release keys. The site workflow
//! signs it with `ssh-keygen -Y sign -n sunbird-update` (an Ed25519 SSHSIG over
//! its SHA-512), and it lists the SHA-256 of every file the site serves, so a
//! download is trusted only through a signed `version.json`. `crates/inject`
//! builds this file too.

use std::fmt::Write as _;

use base64::{
   Engine,
   prelude::BASE64_STANDARD,
};
use sha2::{
   Digest,
   Sha256,
   Sha512,
};

/// The CI key, then the standby kept offline for rotation (AGENTS.md, "Update
/// signing"). `scripts/sunbird-{linux,macos}.sh` trust the same two, which
/// `scripts/test-launcher.sh` checks.
const KEYS: [&str; 2] = [
   "AAAAC3NzaC1lZDI1NTE5AAAAIAZ08BJBp0Tt0NdeL/GCHX3qlnwLDOSX1HcfIOIkG8js",
   "AAAAC3NzaC1lZDI1NTE5AAAAIL4c1K4MZ2Kqb0JXnTRQkf9+vZgHnCQ7SIy+GP3ZfquZ",
];
const NAMESPACE: &[u8] = b"sunbird-update";
/// How an `ssh-ed25519` public key blob starts, before its 32-byte point.
const ED25519: &[u8] = b"\0\0\0\x0bssh-ed25519\0\0\0\x20";

/// Whether `armored`, the `.sig` that `ssh-keygen -Y sign` writes, is a
/// `sunbird-update` signature over `message` by one of [`KEYS`].
#[must_use]
pub fn signed(message: &[u8], armored: &str) -> bool {
   signed_by(&KEYS, message, armored)
}

fn signed_by(keys: &[&str], message: &[u8], armored: &str) -> bool {
   let body: String = armored
      .lines()
      .filter(|line| !line.starts_with("-----"))
      .map(str::trim)
      .collect();
   let Ok(blob) = BASE64_STANDARD.decode(body) else {
      return false;
   };
   let mut data = b"SSHSIG".to_vec();
   let fields: [&[u8]; 4] = [NAMESPACE, b"", b"sha512", &Sha512::digest(message)];
   for field in fields {
      put(&mut data, field);
   }
   keys.iter().any(|key| {
      let Ok(public) = BASE64_STANDARD.decode(key) else {
         return false;
      };
      let Some(point) = public
         .strip_prefix(ED25519)
         .and_then(|point| <[u8; 32]>::try_from(point).ok())
      else {
         return false;
      };
      // For one key, ssh-keygen writes every field but the signature the same
      // way, so a blob that differs anywhere else is refused unparsed.
      let mut prefix = b"SSHSIG\0\0\0\x01".to_vec();
      let fields: [&[u8]; 4] = [&public, NAMESPACE, b"", b"sha512"];
      for field in fields {
         put(&mut prefix, field);
      }
      // The signature field: its length, then "ssh-ed25519" and the 64 bytes,
      // each with their own length.
      prefix.extend_from_slice(&(4 + 11 + 4 + 64_u32).to_be_bytes());
      put(&mut prefix, b"ssh-ed25519");
      prefix.extend_from_slice(&64_u32.to_be_bytes());
      blob
         .strip_prefix(prefix.as_slice())
         .and_then(|signature| <[u8; 64]>::try_from(signature).ok())
         .is_some_and(|signature| {
            ed25519_compact::PublicKey::new(point)
               .verify(&data, &ed25519_compact::Signature::new(signature))
               .is_ok()
         })
   })
}

/// Appends `field` as an SSH string, its length first.
fn put(out: &mut Vec<u8>, field: &[u8]) {
   out.extend_from_slice(&u32::try_from(field.len()).unwrap_or(u32::MAX).to_be_bytes());
   out.extend_from_slice(field);
}

/// The SHA-256 of `bytes` as lowercase hex, as `version.json` lists it.
#[must_use]
pub fn sha256(bytes: &[u8]) -> String {
   Sha256::digest(bytes)
      .iter()
      .fold(String::with_capacity(64), |mut hex, byte| {
         let _ = write!(hex, "{byte:02x}");
         hex
      })
}

/// Whether `listed` is an older build than `installed`. Versions are
/// `<UTC date>-<hash>` (`crates/runtime/build.rs`), and the date is compared
/// as a number. Anything else is never older.
#[must_use]
pub fn older(listed: &str, installed: &str) -> bool {
   let date = |version: &str| {
      version
         .split('-')
         .next()?
         .replace('.', "")
         .parse::<u64>()
         .ok()
   };
   date(listed)
      .zip(date(installed))
      .is_some_and(|(listed, installed)| listed < installed)
}

#[cfg(test)]
mod tests {
   use super::*;

   /// A throwaway key from `ssh-keygen -t ed25519`, whose private half is gone.
   const KEY: &str = "AAAAC3NzaC1lZDI1NTE5AAAAIC7MsusFch/HsD9L1mDMajzgon4PW3U+F+2t4UNvBL0E";
   const MESSAGE: &[u8] = b"{\n  \"loader\": \"2026.12.05.1200-abc1234\"\n}\n";
   /// `ssh-keygen -Y sign -n sunbird-update` over [`MESSAGE`] with [`KEY`].
   const SIGNATURE: &str = "-----BEGIN SSH SIGNATURE-----
U1NIU0lHAAAAAQAAADMAAAALc3NoLWVkMjU1MTkAAAAgLsyy6wVyH8ewP0vWYMxqPOCifg
9bdT4X7a3hQ28EvQQAAAAOc3VuYmlyZC11cGRhdGUAAAAAAAAABnNoYTUxMgAAAFMAAAAL
c3NoLWVkMjU1MTkAAABArsO1E13mlmQMr2ZS5DKkNnZ5j/1BdeXAHIjRZkIXDYe47eWEF1
1S1UeeFmn6TMluJ7u39LYTrBM80z1xoM1mBg==
-----END SSH SIGNATURE-----
";
   /// The same with `-n other`.
   const OTHER_NAMESPACE: &str = "-----BEGIN SSH SIGNATURE-----
U1NIU0lHAAAAAQAAADMAAAALc3NoLWVkMjU1MTkAAAAgLsyy6wVyH8ewP0vWYMxqPOCifg
9bdT4X7a3hQ28EvQQAAAAFb3RoZXIAAAAAAAAABnNoYTUxMgAAAFMAAAALc3NoLWVkMjU1
MTkAAABAneLnurjROaJpYiM+O4dXIVhIoe0PoANkfEQiBK7cdeLE/vVPIoTCzJ/d9EFMKh
vEjluvLKKE2mDv0izsXqvVCA==
-----END SSH SIGNATURE-----
";

   #[test]
   fn accepts_only_a_listed_key_over_the_same_message() {
      assert!(signed_by(&[KEY], MESSAGE, SIGNATURE));
      // The standby key works the same as the first.
      assert!(signed_by(&[KEYS[0], KEY], MESSAGE, SIGNATURE));
      assert!(signed_by(&[KEY], MESSAGE, &SIGNATURE.replace('\n', "\r\n")));
      assert!(!signed_by(
         &[KEY],
         b"{\n  \"loader\": \"0\"\n}\n",
         SIGNATURE
      ));
      assert!(!signed_by(&[KEY], MESSAGE, OTHER_NAMESPACE));
      assert!(!signed(MESSAGE, SIGNATURE));
      for junk in ["", "-----BEGIN SSH SIGNATURE-----", "AAAA"] {
         assert!(!signed_by(&[KEY], MESSAGE, junk), "{junk}");
      }
   }

   /// `scripts/test-launcher.sh` checks that the launchers list the same keys,
   /// since the Nix source of the Cargo checks holds no scripts.
   #[test]
   fn keys_are_ed25519() {
      for key in KEYS {
         let blob = BASE64_STANDARD.decode(key).unwrap();
         assert!(blob.starts_with(ED25519) && blob.len() == ED25519.len() + 32);
      }
   }

   #[test]
   fn hashes_as_version_json_lists() {
      assert_eq!(
         sha256(b"abc"),
         "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
      );
   }

   #[test]
   fn compares_versions_by_date() {
      assert!(older("2026.12.05.1159-abc", "2026.12.05.1200-def"));
      assert!(!older("2026.12.05.1200-abc", "2026.12.05.1200-def"));
      assert!(!older("2026.12.05.1201-abc", "2026.12.05.1200-def"));
      assert!(older("0", "2026.12.05.1200-def"));
      assert!(!older("junk", "2026.12.05.1200-def"));
      assert!(!older("2026.12.05.1159-abc", ""));
   }
}
