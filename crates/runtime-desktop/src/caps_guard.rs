//! Keeps the video capabilities Discord caches on disk in the shape this GPU
//! can actually use.
//!
//! `video-codec-probe.exe` writes `cache/hw-caps-v1.json` from its own process
//! a few seconds into a start, and Discord's media engine builds its pinned
//! decoder and encoder lists from that file, so a patch in Discord's code
//! never reaches it. The file is trimmed here from `prepare` onwards and then
//! held read-only, so the probe's later write fails and the engine reads the
//! trimmed answer. The read-only bit is lifted only to write a new trim, so a
//! probe that manages to replace the file is trimmed again within a tick.

use std::{
   fs,
   path::{
      Path,
      PathBuf,
   },
   thread,
   time::{
      Duration,
      Instant,
   },
};

use serde_json::Value;

/// Interval while the launch's probe is still to come.
const FAST: Duration = Duration::from_millis(200);
/// How long the fast sweep runs.
const FAST_FOR: Duration = Duration::from_secs(60);
/// Interval once the probe has written its answer.
const SLOW: Duration = Duration::from_secs(2);
/// Encoder backend that runs on the CPU.
const SOFTWARE_ENCODER: &str = "wmf-cpu";

/// Starts the trim loop. `home` is Sunbird's, beside Phoenix's `cache`.
pub fn start(home: &Path) {
   let decode = !crate::video_decode::allow_hw_h265();
   let encode = crate::gpu_guard::force_software_video();
   if !decode && !encode {
      return;
   }
   let home = home.to_owned();
   let spawned = thread::Builder::new()
      .name("caps-guard".to_owned())
      .spawn(move || {
         let started = Instant::now();
         let mut logged = false;
         loop {
            if let Some(dropped) = trim(&home, decode, encode)
               && !logged
            {
               log::info!("caps guard: trimmed and locked the video caps ({dropped} entries)");
               logged = true;
            }
            thread::sleep(if started.elapsed() < FAST_FOR {
               FAST
            } else {
               SLOW
            });
         }
      });
   if let Err(err) = spawned {
      log::error!("caps guard: {err}");
   }
}

/// Trims and locks the cached capabilities once, returning how many entries
/// were dropped when the file changed.
fn trim(home: &Path, decode: bool, encode: bool) -> Option<usize> {
   let path = caps_path(home);
   let text = fs::read_to_string(&path).ok()?;
   let mut caps = serde_json::from_str::<Value>(&text).ok()?;
   let dropped = trim_values(&mut caps, decode, encode);
   let locked = fs::metadata(&path).is_ok_and(|meta| meta.permissions().readonly());
   if dropped == 0 && locked {
      return None;
   }
   if dropped > 0 {
      unlock(&path);
      let temporary = path.with_extension("json.sunbird");
      let written = serde_json::to_string(&caps)
         .ok()
         .and_then(|out| fs::write(&temporary, out).ok())
         .is_some();
      if !written || fs::rename(&temporary, &path).is_err() {
         let _ = fs::remove_file(&temporary);
         return None;
      }
   }
   lock(&path);
   Some(dropped)
}

/// Drops the H.265 decoders and, when asked, the hardware encoders from `caps`.
fn trim_values(caps: &mut Value, decode: bool, encode: bool) -> usize {
   let mut dropped = 0_usize;
   if decode
      && let Some(decoders) = caps.pointer_mut("/decoders").and_then(Value::as_array_mut)
   {
      for entry in decoders {
         let Some(inner) = entry
            .pointer_mut("/value/decoders")
            .and_then(Value::as_array_mut)
         else {
            continue;
         };
         for decoder in inner {
            let Some(codecs) = decoder.pointer_mut("/codecs").and_then(Value::as_array_mut) else {
               continue;
            };
            let before = codecs.len();
            codecs.retain(|codec| codec.as_str() != Some("H265"));
            dropped += before - codecs.len();
         }
      }
   }
   if encode
      && let Some(found) = caps.pointer_mut("/encoders/found").and_then(Value::as_array_mut)
   {
      let before = found.len();
      found.retain(|entry| entry.get(0).and_then(Value::as_str) == Some(SOFTWARE_ENCODER));
      dropped += before - found.len();
   }
   dropped
}

/// Clears the read-only bit so the probe can replace the file next start.
fn unlock(path: &Path) {
   if let Ok(meta) = fs::metadata(path) {
      let mut permissions = meta.permissions();
      permissions.set_readonly(false);
      let _ = fs::set_permissions(path, permissions);
   }
}

/// Holds the file against the probe's write.
fn lock(path: &Path) {
   if let Ok(meta) = fs::metadata(path) {
      let mut permissions = meta.permissions();
      permissions.set_readonly(true);
      if let Err(err) = fs::set_permissions(path, permissions) {
         log::warn!("caps guard: {err}");
      }
   }
}

fn caps_path(home: &Path) -> PathBuf {
   home.parent()
      .unwrap_or(home)
      .join("cache")
      .join("hw-caps-v1.json")
}

#[cfg(test)]
mod tests {
   use std::ffi::OsStr;

   use super::*;

   fn caps() -> Value {
      serde_json::json!({
         "decoders": [{ "value": { "decoders": [{ "codecs": ["H265", "H264"] }] } }],
         "encoders": { "found": [["amd-dx11", "H264"], ["wmf-cpu", "H264"]] }
      })
   }

   #[test]
   fn drops_h265_decoders_and_hardware_encoders() {
      let mut value = caps();
      assert_eq!(trim_values(&mut value, true, true), 2);
      assert_eq!(
         value["decoders"][0]["value"]["decoders"][0]["codecs"],
         serde_json::json!(["H264"])
      );
      assert_eq!(
         value["encoders"]["found"],
         serde_json::json!([["wmf-cpu", "H264"]])
      );
   }

   #[test]
   fn leaves_a_trimmed_file_alone() {
      let mut value = caps();
      trim_values(&mut value, true, true);
      assert_eq!(trim_values(&mut value, true, true), 0);
   }

   #[test]
   fn decode_only_keeps_encoders() {
      let mut value = caps();
      assert_eq!(trim_values(&mut value, true, false), 1);
      assert_eq!(value["encoders"]["found"].as_array().unwrap().len(), 2);
   }

   #[test]
   fn locks_and_unlocks_the_file() {
      let dir = std::env::temp_dir().join(format!("caps-guard-{}", std::process::id()));
      let _ = fs::create_dir_all(&dir);
      let path = dir.join(OsStr::new("hw-caps-v1.json"));
      fs::write(&path, b"{}").unwrap();
      lock(&path);
      assert!(fs::metadata(&path).unwrap().permissions().readonly());
      unlock(&path);
      assert!(!fs::metadata(&path).unwrap().permissions().readonly());
      let _ = fs::remove_file(&path);
   }
}
