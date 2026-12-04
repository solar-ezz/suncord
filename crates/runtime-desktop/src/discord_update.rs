//! The Updater tab's Discord row: downloads the Discord build that
//! `web/discord.json` pins for this Windows (`distros`), only when asked and
//! with its progress. The package is Discord's own, checked against the
//! pinned size and SHA-256 and unpacked into the launcher's home, and the
//! launcher moves it into Discord's folder on the next start
//! (`crates/inject/src/discord.rs`).

use std::{
   collections::HashMap,
   fmt::Write as _,
   fs::{
      self,
      File,
   },
   io::{
      BufReader,
      BufWriter,
      Write as _,
   },
   path::{
      Component,
      Path,
      PathBuf,
   },
   sync::{
      Mutex,
      MutexGuard,
      PoisonError,
      atomic::{
         AtomicBool,
         Ordering,
      },
   },
   thread,
   time::{
      Duration,
      Instant,
   },
};

use phoenix_runtime::{
   fetch,
   update::DISCORD_BUILDS,
};
use sha2::{
   Digest as _,
   Sha256,
};

/// This Windows' key in `distros`.
const KEY: &str = if cfg!(target_arch = "aarch64") {
   "windows-aarch64"
} else {
   "windows-x86_64"
};
/// Under [`fetch::LIMIT`], which caps one response.
const CHUNK: u64 = 4 << 20;
const RETRIES: u32 = 3;
const RETRY_WAIT: Duration = Duration::from_secs(2);
/// Discord's packages are a few hundred MB, so a wrong `size` can't fill the
/// disk.
const MAX_SIZE: u64 = 1 << 30;

#[derive(serde::Deserialize)]
struct Builds {
   #[serde(default)]
   distros: HashMap<String, Distro>,
}

/// A package from Discord's updater, and the version its executable reports.
#[derive(Clone, serde::Deserialize)]
pub struct Distro {
   pub version: String,
   url:         String,
   sha256:      String,
   pub size:    u64,
}

#[derive(Clone, Default)]
pub enum State {
   #[default]
   Unchecked,
   Checking,
   /// Discord is the pinned build or newer, or nothing is pinned for it.
   Current,
   Available(Distro),
   Downloading {
      distro:  Distro,
      done:    u64,
      started: Instant,
   },
   Unpacking(Distro),
   /// Unpacked and waiting for the launcher.
   Ready(String),
   Failed(String),
}

static STATE: Mutex<State> = Mutex::new(State::Unchecked);
static CANCEL: AtomicBool = AtomicBool::new(false);

fn lock() -> MutexGuard<'static, State> {
   STATE.lock().unwrap_or_else(PoisonError::into_inner)
}

fn set(state: State) {
   *lock() = state;
   phoenix_runtime::refresh_settings();
}

#[must_use]
pub fn state() -> State {
   lock().clone()
}

/// Reads the pinned build, a few hundred bytes, unless a check or download
/// is running.
pub fn check() {
   {
      let mut state = lock();
      if matches!(
         *state,
         State::Checking | State::Downloading { .. } | State::Unpacking(_)
      ) {
         return;
      }
      *state = State::Checking;
   }
   thread::spawn(|| set(pinned().unwrap_or_else(State::Failed)));
}

fn pinned() -> Result<State, String> {
   let body = fetch::get(DISCORD_BUILDS).map_err(|err| err.to_string())?;
   let mut builds =
      serde_json::from_slice::<Builds>(&body).map_err(|err| format!("discord.json: {err}"))?;
   let Some(distro) = builds.distros.remove(KEY) else {
      return Ok(State::Current);
   };
   let pinned = parts(&distro.version).ok_or("discord.json has no valid Discord version")?;
   let installed = crate::discord_version::installed().and_then(|version| parts(&version));
   if installed.is_some_and(|installed| installed >= pinned) {
      return Ok(State::Current);
   }
   if staging()?.join(&distro.version).is_dir() {
      return Ok(State::Ready(distro.version));
   }
   Ok(State::Available(distro))
}

/// Downloads and unpacks the build the last check found.
pub fn download() {
   let distro = {
      let mut state = lock();
      let State::Available(distro) = &*state else {
         return;
      };
      let distro = distro.clone();
      *state = State::Downloading {
         distro:  distro.clone(),
         done:    0,
         started: Instant::now(),
      };
      distro
   };
   CANCEL.store(false, Ordering::Relaxed);
   phoenix_runtime::refresh_settings();
   thread::spawn(move || {
      let result = stage(&distro);
      set(match result {
         Ok(()) => State::Ready(distro.version),
         Err(_) if CANCEL.load(Ordering::Relaxed) => State::Available(distro),
         Err(err) => {
            log::warn!("discord update: {err}");
            State::Failed(err)
         },
      });
   });
}

pub fn cancel() {
   CANCEL.store(true, Ordering::Relaxed);
}

/// Restarts Discord through the launcher, which installs the staged build
/// while Discord is closed.
pub fn restart() {
   // An older launcher would start Discord without installing it.
   crate::recovery::refresh_launcher();
   if let Err(err) = crate::recovery::restart() {
      phoenix_ui_desktop::toast(&format!("Couldn't restart Discord: {err}"));
   }
}

/// Where the launcher looks for staged builds.
fn staging() -> Result<PathBuf, String> {
   std::env::var_os("LOCALAPPDATA")
      .filter(|dir| !dir.is_empty())
      .map(|dir| PathBuf::from(dir).join("Sunbird").join("discord"))
      .ok_or_else(|| "LOCALAPPDATA is unset".to_owned())
}

fn stage(distro: &Distro) -> Result<(), String> {
   if !distro.url.starts_with("https://") || distro.size > MAX_SIZE {
      return Err("discord.json lists an unsafe Discord package".to_owned());
   }
   let dir = staging()?;
   fs::create_dir_all(&dir).map_err(|err| format!("{}: {err}", dir.display()))?;
   let package = dir.join(format!("{}.distro", distro.version));
   let partial = dir.join(format!("{}.partial", distro.version));
   let ready = dir.join(&distro.version);
   // Interrupted runs now, older staged builds only once this one is ready,
   // so a canceled download keeps the build staged before it.
   let clear = |keep: &dyn Fn(&Path) -> bool| {
      for entry in fs::read_dir(&dir).into_iter().flatten().flatten() {
         let path = entry.path();
         if !keep(&path) {
            let _ = fs::remove_dir_all(&path).or_else(|_| fs::remove_file(&path));
         }
      }
   };
   clear(&|path| path.is_dir() && path.extension().is_none_or(|ext| ext != "partial"));
   let staged = (|| {
      fetch_package(distro, &package)?;
      set(State::Unpacking(distro.clone()));
      unpack(&package, &partial)?;
      let _ = fs::remove_dir_all(&ready);
      fs::rename(&partial, &ready).map_err(|err| err.to_string())
   })();
   let _ = fs::remove_file(&package);
   if staged.is_err() {
      let _ = fs::remove_dir_all(&partial);
   } else {
      clear(&|path| path == ready);
   }
   staged
}

/// Downloads the package to `to` in ranges, each within one response's
/// limit, and checks it against the pinned hash.
fn fetch_package(distro: &Distro, to: &Path) -> Result<(), String> {
   let mut file = BufWriter::new(File::create(to).map_err(|err| err.to_string())?);
   let mut hash = Sha256::new();
   let mut done = 0;
   let started = Instant::now();
   while done < distro.size {
      if CANCEL.load(Ordering::Relaxed) {
         return Err("canceled".to_owned());
      }
      let range = format!("bytes={done}-{}", (done + CHUNK).min(distro.size) - 1);
      let mut tries = 1..=RETRIES;
      let chunk = loop {
         match fetch::get_with(&distro.url, vec![("Range".to_owned(), range.clone())]) {
            Err(fetch::FetchError::Platform { message, .. }) if tries.next().is_some() => {
               log::warn!("discord update: at {done}: {message}, retrying");
               thread::sleep(RETRY_WAIT);
            },
            result => break result,
         }
      }
      .map_err(|err| format!("Discord's package didn't download: {err}"))?;
      let len = chunk.len() as u64;
      if len == 0 || done + len > distro.size {
         return Err(format!("Discord's server sent {len} bytes at {done}"));
      }
      hash.update(&chunk);
      file.write_all(&chunk).map_err(|err| err.to_string())?;
      done += len;
      set(State::Downloading {
         distro: distro.clone(),
         done,
         started,
      });
   }
   file.flush().map_err(|err| err.to_string())?;
   if !hex(&hash.finalize()).eq_ignore_ascii_case(&distro.sha256) {
      return Err("Discord's package doesn't match the one discord.json pins".to_owned());
   }
   Ok(())
}

/// Unpacks the `files/` of a package, a brotli-compressed tar, into `to`.
fn unpack(package: &Path, to: &Path) -> Result<(), String> {
   let file = File::open(package).map_err(|err| err.to_string())?;
   let reader = brotli_decompressor::Decompressor::new(BufReader::new(file), 1 << 16);
   let mut archive = tar::Archive::new(reader);
   let unpacked = (|| -> std::io::Result<()> {
      for entry in archive.entries()? {
         let mut entry = entry?;
         if !entry.header().entry_type().is_file() {
            continue;
         }
         let path = entry.path()?.into_owned();
         let Ok(rel) = path.strip_prefix("files") else {
            continue;
         };
         if rel.as_os_str().is_empty()
            || !rel
               .components()
               .all(|part| matches!(part, Component::Normal(_)))
         {
            continue;
         }
         let dest = to.join(rel);
         if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
         }
         entry.unpack(&dest)?;
      }
      Ok(())
   })();
   unpacked.map_err(|err| format!("unpacking Discord's package: {err}"))
}

fn hex(bytes: &[u8]) -> String {
   bytes.iter().fold(String::new(), |mut out, byte| {
      let _ = write!(out, "{byte:02x}");
      out
   })
}

fn parts(version: &str) -> Option<Vec<u32>> {
   version.split('.').map(|part| part.parse().ok()).collect()
}

/// The row's line, and the fraction downloaded while it downloads.
#[must_use]
pub fn describe(state: &State) -> (String, Option<f32>) {
   const MB: f64 = 1_048_576.0;
   let installed = crate::discord_version::installed().unwrap_or_else(|| "?".to_owned());
   #[expect(
      clippy::cast_precision_loss,
      reason = "a few hundred MB, shown rounded"
   )]
   let mb = |bytes: u64| bytes as f64 / MB;
   match state {
      State::Unchecked | State::Checking => {
         (
            "Checking for the Discord build Sunbird supports...".to_owned(),
            None,
         )
      },
      State::Current => (format!("Discord {installed} needs no update."), None),
      State::Available(distro) => {
         (
            format!(
               "Discord {} is the build Sunbird supports (this is {installed}). The download is \
                {:.0} MB.",
               distro.version,
               mb(distro.size)
            ),
            None,
         )
      },
      State::Downloading {
         distro,
         done,
         started,
      } => {
         let secs = started.elapsed().as_secs_f64().max(0.1);
         #[expect(clippy::cast_possible_truncation, reason = "a fraction in 0..=1")]
         let fraction = (mb(*done) / mb(distro.size).max(f64::EPSILON)) as f32;
         (
            format!(
               "Downloading Discord {}: {:.1} of {:.1} MB ({:.1} MB/s)",
               distro.version,
               mb(*done),
               mb(distro.size),
               mb(*done) / secs
            ),
            Some(fraction),
         )
      },
      State::Unpacking(distro) => {
         (
            format!("Checked. Unpacking Discord {}...", distro.version),
            Some(1.0),
         )
      },
      State::Ready(version) => {
         (
            format!("Discord {version} is downloaded. Restart Discord to install it."),
            None,
         )
      },
      State::Failed(err) => (format!("Discord update failed: {err}"), None),
   }
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn orders_versions() {
      assert!(parts("0.1.0.2383") < parts("0.1.0.2498"));
      assert_eq!(parts("0.1.0.2498.partial"), None);
   }
}
