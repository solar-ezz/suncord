//! Installs the Discord build that Sunbird's Updater tab downloaded and
//! unpacked into `%LOCALAPPDATA%\Sunbird\discord\<version>` (or `manual` for
//! an explicit developer manifest install)
//! (`crates/runtime-desktop/src/discord_update.rs`), while Discord is closed.
//! Normal pinned updates never downgrade a newer Discord; an explicit `manual`
//! install swaps in regardless of version or channel.

use std::{
   ffi::c_void,
   fs,
   io,
   os::windows::ffi::OsStrExt as _,
   path::{
      Path,
      PathBuf,
   },
   ptr,
};

/// Phoenix's executable names before `discord-packaging.json` named it.
/// Package 2.0.2 renamed build 2498's `Discord.exe` to
/// `DiscordDevelopment.exe`.
const CLIENTS: [&str; 4] = [
   "Discord.exe",
   "DiscordDevelopment.exe",
   "DiscordCanary.exe",
   "DiscordPTB.exe",
];

/// Directory name for a developer-picked manifest build that bypasses the
/// downgrade guard.
const MANUAL: &str = "manual";
const MANUAL_LABEL: &str = "manual.label";

/// Phoenix's executable in `app`: the one its packaging file names, else the
/// higher version of the known names, and the later name on a tie.
pub fn client(app: &Path) -> Option<PathBuf> {
   packaged(app).or_else(|| {
      CLIENTS
         .iter()
         .map(|name| app.join(name))
         .filter(|exe| exe.is_file())
         .max_by_key(|exe| installed(exe))
   })
}

/// The executable `discord-packaging.json` names, when it is a file in `app`.
fn packaged(app: &Path) -> Option<PathBuf> {
   let json = fs::read_to_string(app.join("discord-packaging.json")).ok()?;
   let (_, rest) = json.split_once("\"runtime_executable\"")?;
   let name = rest
      .trim_start()
      .strip_prefix(':')?
      .trim_start()
      .strip_prefix('"')?;
   let name = &name[..name.find('"')?];
   // A bare file name, so the packaging file can't point outside `app`.
   let exe = app.join(name);
   (Path::new(name).file_name() == Some(name.as_ref()) && exe.is_file()).then_some(exe)
}

/// Moves the newest staged build into `app` when it is newer than the
/// installed Discord, which must be closed. An explicit developer-staged
/// `manual` directory swaps in regardless of version or channel. A failed move
/// puts every file back.
pub fn apply(home: &Path, app: &Path) -> misstep::Result<()> {
   recover(app)?;
   let dir = home.join("discord");
   let manual = dir.join(MANUAL);
   if manual.is_dir() {
      let resumed = transaction(app)?.as_deref() == Some(MANUAL);
      if client(&manual).is_none() && !resumed {
         misstep::bail!(
            "Sunbird's manual Discord build in {} has no Discord executable, so it wasn't \
             installed.",
            manual.display()
         );
      }
      let old = client(app);
      if !resumed {
         mark(app, MANUAL)?;
      }
      swap(&manual, app)?;
      if let Some(old) = old
         && client(app).is_some_and(|new| new != old)
      {
         let _ = fs::remove_file(old);
      }
      let _ = fs::remove_dir_all(&manual);
      let _ = fs::remove_file(dir.join(MANUAL_LABEL));
      cleanup_old(app);
      unmark(app);
      return Ok(());
   }
   let Ok(entries) = fs::read_dir(&dir) else {
      cleanup_old(app);
      unmark(app);
      return Ok(());
   };
   // Unpacking writes `<version>.partial`, which doesn't parse.
   let newest = entries
      .flatten()
      .filter(|entry| entry.path().is_dir())
      .filter_map(|entry| Some((parts(entry.file_name().to_str()?)?, entry.path())))
      .max_by(|a, b| a.0.cmp(&b.0));
   let Some((version, staged)) = newest else {
      cleanup_old(app);
      unmark(app);
      return Ok(());
   };
   let identity = staged
      .file_name()
      .and_then(|name| name.to_str())
      .unwrap_or_default()
      .to_owned();
   let resumed = transaction(app)?.as_deref() == Some(identity.as_str());
   let old = client(app);
   let have = old.as_ref().and_then(|exe| installed(exe));
   // An unreadable or older version could be a newer Discord, so it is never
   // replaced, unless the transaction marker names this staged build.
   if resumed || old.is_none() || have.as_ref().is_some_and(|have| have < &version) {
      if !resumed {
         mark(app, &identity)?;
      }
      swap(&staged, app)?;
      // A renamed executable leaves the old one, which nothing updates.
      if let Some(old) = old
         && client(app).is_some_and(|new| new != old)
      {
         let _ = fs::remove_file(old);
      }
      let _ = fs::remove_dir_all(&staged);
      cleanup_old(app);
      unmark(app);
      return Ok(());
   }
   if have.is_none() {
      misstep::bail!(
         "Sunbird couldn't read the installed Discord version in {}, so the staged build in {} \
          was kept there.",
         app.display(),
         staged.display()
      );
   }
   let _ = fs::remove_dir_all(&staged);
   cleanup_old(app);
   unmark(app);
   Ok(())
}

const TRANSACTION: &str = ".sunbird-transaction";

fn transaction(app: &Path) -> io::Result<Option<String>> {
   match fs::read_to_string(app.join(TRANSACTION)) {
      Ok(text) => Ok(Some(text.trim().to_owned())),
      Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
      Err(err) => Err(err),
   }
}

fn mark(app: &Path, identity: &str) -> misstep::Result<()> {
   fs::create_dir_all(app)?;
   fs::write(app.join(TRANSACTION), identity)?;
   Ok(())
}

fn unmark(app: &Path) {
   let _ = fs::remove_file(app.join(TRANSACTION));
}

fn old_files(app: &Path) -> io::Result<Vec<(PathBuf, PathBuf)>> {
   if !app.is_dir() {
      return Ok(Vec::new());
   }
   let mut files = Vec::new();
   walk(app, Path::new(""), &mut files)?;
   let mut backups = Vec::new();
   for rel in files {
      let stripped = rel
         .file_name()
         .and_then(|name| name.to_str())
         .and_then(|name| name.strip_suffix(".sunbird-old"))
         .map(ToOwned::to_owned);
      if let Some(stripped) = stripped {
         backups.push((app.join(&rel), app.join(rel.with_file_name(stripped))));
      }
   }
   Ok(backups)
}

/// Restores any file a stopped swap moved aside, before the launcher looks
/// for a Discord executable. Backups whose replacement landed stay until
/// [`apply`] succeeds, so a mixed install still has its rollback material.
pub fn recover(app: &Path) -> misstep::Result<()> {
   for (old, dest) in old_files(app)? {
      if !dest.is_file() {
         fs::rename(&old, &dest)?;
      }
   }
   Ok(())
}

fn cleanup_old(app: &Path) {
   if let Ok(backups) = old_files(app) {
      for (old, _) in backups {
         let _ = fs::remove_file(old);
      }
   }
}

fn swap(staged: &Path, app: &Path) -> misstep::Result<()> {
   let mut files = Vec::new();
   walk(staged, Path::new(""), &mut files)?;
   // Each moved file, where it went, and the copy it moved aside.
   let mut moved = Vec::<(PathBuf, PathBuf, Option<PathBuf>)>::new();
   let result = files.iter().try_for_each(|rel| -> io::Result<()> {
      let from = staged.join(rel);
      let dest = app.join(rel);
      if let Some(parent) = dest.parent() {
         fs::create_dir_all(parent)?;
      }
      let old = if dest.is_file() {
         let mut old = dest.clone().into_os_string();
         old.push(".sunbird-old");
         let old = PathBuf::from(old);
         let _ = fs::remove_file(&old);
         fs::rename(&dest, &old)?;
         Some(old)
      } else {
         None
      };
      if let Err(err) = fs::rename(&from, &dest) {
         if let Some(old) = &old {
            let _ = fs::rename(old, &dest);
         }
         return Err(err);
      }
      moved.push((from, dest, old));
      Ok(())
   });
   if let Err(err) = result {
      let mut stuck = Vec::new();
      for (from, dest, old) in moved.into_iter().rev() {
         let restored = fs::rename(&dest, &from)
            .and_then(|()| old.map_or(Ok(()), |old| fs::rename(old, &dest)));
         if restored.is_err() {
            stuck.push(dest.display().to_string());
         }
      }
      if !stuck.is_empty() {
         misstep::bail!(
            "Sunbird couldn't install the Discord update ({err}) or put these files back, so \
             reinstall Discord: {}",
            stuck.join(", ")
         );
      }
      misstep::bail!("Sunbird couldn't install the Discord update: {err}");
   }
   // A helper Discord left running keeps its old copy until it exits.
   for old in moved.into_iter().filter_map(|(_, _, old)| old) {
      let _ = fs::remove_file(old);
   }
   Ok(())
}

/// The files under `dir`, relative to its root.
fn walk(dir: &Path, rel: &Path, files: &mut Vec<PathBuf>) -> io::Result<()> {
   for entry in fs::read_dir(dir.join(rel))? {
      let entry = entry?;
      let path = rel.join(entry.file_name());
      if entry.file_type()?.is_dir() {
         walk(dir, &path, files)?;
      } else {
         files.push(path);
      }
   }
   Ok(())
}

/// A dotted version's numbers, `None` when it is not one.
fn parts(version: &str) -> Option<Vec<u32>> {
   version.split('.').map(|part| part.parse().ok()).collect()
}

type VersionSize = unsafe extern "system" fn(*const u16, *mut u32) -> u32;
type VersionInfo = unsafe extern "system" fn(*const u16, u32, u32, *mut c_void) -> i32;
type VersionQuery = unsafe extern "system" fn(
   *const c_void,
   *const u16,
   *mut *mut c_void,
   *mut u32,
) -> i32;

#[derive(Clone, Copy)]
struct VersionApi {
   size: VersionSize,
   info: VersionInfo,
   query: VersionQuery,
}

/// `exe`'s file version, from its version resource.
fn installed(exe: &Path) -> Option<Vec<u32>> {
   fn version_api() -> Option<VersionApi> {
      unsafe extern "system" {
         fn LoadLibraryW(name: *const u16) -> *mut c_void;
         fn GetProcAddress(module: *mut c_void, name: *const u8) -> *mut c_void;
      }
      fn resolve<T: Copy>(module: *mut c_void, name: &std::ffi::CStr) -> Option<T> {
         // SAFETY: `name` is a C string literal and `module` is the loaded
         // version.dll handle; the pointer is only used when it resolves to
         // the named export with `T`'s function pointer type.
         let raw = unsafe { GetProcAddress(module, name.as_ptr().cast()) };
         (!raw.is_null()).then(|| unsafe { std::mem::transmute_copy(&raw) })
      }
      static API: std::sync::OnceLock<VersionApi> = std::sync::OnceLock::new();
      if let Some(api) = API.get() {
         return Some(*api);
      }
      let dll = b"version.dll\0"
         .iter()
         .map(|byte| u16::from(*byte))
         .collect::<Vec<u16>>();
      // SAFETY: `dll` is NUL-terminated and outlives the call.
      let module = unsafe { LoadLibraryW(dll.as_ptr()) };
      if module.is_null() {
         return None;
      }
      let api = VersionApi {
         size: resolve(module, c"GetFileVersionInfoSizeW")?,
         info: resolve(module, c"GetFileVersionInfoW")?,
         query: resolve(module, c"VerQueryValueW")?,
      };
      let _ = API.set(api);
      API.get().copied()
   }
   let api = version_api()?;

   let name = exe
      .as_os_str()
      .encode_wide()
      .chain([0])
      .collect::<Vec<u16>>();
   let root = [u16::from(b'\\'), 0];
   // SAFETY: `name` is a NUL-terminated path, and a null handle is allowed.
   let size = unsafe { (api.size)(name.as_ptr(), ptr::null_mut()) };
   if size == 0 {
      return None;
   }
   let mut data = vec![0u8; size as usize];
   // SAFETY: `data` holds the `size` bytes the call may write.
   if unsafe { (api.info)(name.as_ptr(), 0, size, data.as_mut_ptr().cast()) } == 0 {
      return None;
   }
   let mut fixed = ptr::null_mut::<c_void>();
   let mut len = 0u32;
   // SAFETY: `data` is the block filled above, `root` a NUL-terminated `\`,
   // and the out pointers are live locals.
   if unsafe {
      (api.query)(
         data.as_ptr().cast(),
         root.as_ptr(),
         &raw mut fixed,
         &raw mut len,
      )
   } == 0
      || fixed.is_null()
      || len < 16
   {
      return None;
   }
   // SAFETY: `VS_FIXEDFILEINFO` starts with signature, struct version, then
   // the file version's high and low words, all inside the `len` bytes that
   // `VerQueryValueW` pointed into `data`.
   let [signature, _, high, low] =
      std::array::from_fn(|at| unsafe { fixed.cast::<u32>().add(at).read_unaligned() });
   (signature == 0xFEEF_04BD).then(|| vec![high >> 16, high & 0xFFFF, low >> 16, low & 0xFFFF])
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn orders_versions() {
      assert!(parts("0.1.0.2383") < parts("0.1.0.2498"));
      assert!(parts("0.1.1.0") > parts("0.1.0.2498"));
      assert_eq!(parts("0.1.0.2498.partial"), None);
   }

   #[test]
   fn swaps_in_a_staged_build() {
      let root = std::env::temp_dir().join(format!("sunbird-swap-{}", std::process::id()));
      let (staged, app) = (root.join("staged"), root.join("app"));
      fs::create_dir_all(staged.join("modules")).unwrap();
      fs::create_dir_all(&app).unwrap();
      fs::write(staged.join("Discord.exe"), "new").unwrap();
      fs::write(staged.join("modules").join("a.dll"), "added").unwrap();
      fs::write(app.join("Discord.exe"), "old").unwrap();
      fs::write(app.join("kept.txt"), "kept").unwrap();
      swap(&staged, &app).unwrap();
      assert_eq!(client(&app), Some(app.join("Discord.exe")));
      assert_eq!(fs::read_to_string(app.join("Discord.exe")).unwrap(), "new");
      assert_eq!(
         fs::read_to_string(app.join("modules").join("a.dll")).unwrap(),
         "added"
      );
      assert_eq!(fs::read_to_string(app.join("kept.txt")).unwrap(), "kept");
      assert!(!app.join("Discord.exe.sunbird-old").exists());
      fs::remove_dir_all(root).unwrap();
   }

   #[test]
   fn replaces_a_renamed_client() {
      let root = std::env::temp_dir().join(format!("sunbird-rename-{}", std::process::id()));
      let (home, app) = (root.join("home"), root.join("app"));
      let staged = home.join("discord").join("99.0.0.0");
      fs::create_dir_all(&staged).unwrap();
      fs::create_dir_all(&app).unwrap();
      // kernel32.dll's version resource sits below the staged build's.
      let stand_in = PathBuf::from(std::env::var_os("SystemRoot").unwrap())
         .join("System32")
         .join("kernel32.dll");
      fs::copy(&stand_in, staged.join("DiscordDevelopment.exe")).unwrap();
      fs::copy(&stand_in, app.join("Discord.exe")).unwrap();
      apply(&home, &app).unwrap();
      assert!(!app.join("Discord.exe").exists());
      assert_eq!(client(&app), Some(app.join("DiscordDevelopment.exe")));
      // A later build names its executable.
      fs::write(app.join("DiscordPTB.exe"), "").unwrap();
      fs::write(
         app.join("discord-packaging.json"),
         r#"{"channel": "ptb", "runtime_executable": "DiscordPTB.exe", "version": 1}"#,
      )
      .unwrap();
      assert_eq!(client(&app), Some(app.join("DiscordPTB.exe")));
      fs::write(
         app.join("discord-packaging.json"),
         r#"{"runtime_executable": "..\x.exe"}"#,
      )
      .unwrap();
      assert_eq!(client(&app), Some(app.join("DiscordDevelopment.exe")));
      fs::remove_dir_all(root).unwrap();
   }

   #[test]
   fn manual_build_bypasses_downgrade_guard() {
      let root = std::env::temp_dir().join(format!("sunbird-manual-{}", std::process::id()));
      let (home, app) = (root.join("home"), root.join("app"));
      let staged = home.join("discord").join(MANUAL);
      fs::create_dir_all(&staged).unwrap();
      fs::create_dir_all(&app).unwrap();
      let stand_in = PathBuf::from(std::env::var_os("SystemRoot").unwrap())
         .join("System32")
         .join("kernel32.dll");
      // Existing exe has a real version resource; staged exe is an empty stub
      // (lower/unreadable version) on another channel, which normal `apply`
      // would refuse.
      fs::copy(&stand_in, app.join("DiscordDevelopment.exe")).unwrap();
      fs::write(staged.join("DiscordCanary.exe"), "canary-build").unwrap();
      fs::write(
         staged.join("discord-packaging.json"),
         r#"{"channel": "canary", "runtime_executable": "DiscordCanary.exe"}"#,
      )
      .unwrap();
      fs::write(home.join("discord").join(MANUAL_LABEL), "canary 2.0.100809").unwrap();

      apply(&home, &app).unwrap();

      assert!(!app.join("DiscordDevelopment.exe").exists());
      assert_eq!(client(&app), Some(app.join("DiscordCanary.exe")));
      assert_eq!(
         fs::read_to_string(app.join("DiscordCanary.exe")).unwrap(),
         "canary-build"
      );
      assert!(!staged.exists());
      assert!(!home.join("discord").join(MANUAL_LABEL).exists());
      fs::remove_dir_all(root).unwrap();
   }

   #[test]
   fn recovers_sunbird_old_leftovers() {
      let root = std::env::temp_dir().join(format!("sunbird-sweep-{}", std::process::id()));
      let (home, app) = (root.join("home"), root.join("app"));
      fs::create_dir_all(&app).unwrap();
      fs::write(app.join("Discord.exe.sunbird-old"), "old").unwrap();
      apply(&home, &app).unwrap();
      assert_eq!(fs::read_to_string(app.join("Discord.exe")).unwrap(), "old");
      assert!(!app.join("Discord.exe.sunbird-old").exists());
      fs::write(app.join("Discord.exe"), "new").unwrap();
      fs::write(app.join("Discord.exe.sunbird-old"), "old").unwrap();
      apply(&home, &app).unwrap();
      assert_eq!(fs::read_to_string(app.join("Discord.exe")).unwrap(), "new");
      assert!(!app.join("Discord.exe.sunbird-old").exists());
      fs::remove_dir_all(root).unwrap();
   }

   #[test]
   fn interrupted_manual_install_resumes_remaining_files() {
      let root = std::env::temp_dir().join(format!("sunbird-manual-resume-{}", std::process::id()));
      let (home, app) = (root.join("home"), root.join("app"));
      let manual = home.join("discord").join(MANUAL);
      fs::create_dir_all(&manual).unwrap();
      fs::create_dir_all(&app).unwrap();
      fs::write(app.join("Discord.exe"), "new").unwrap();
      fs::write(app.join("Discord.exe.sunbird-old"), "old").unwrap();
      fs::write(app.join(TRANSACTION), MANUAL).unwrap();
      fs::write(manual.join("a.dll"), "dll").unwrap();
      apply(&home, &app).unwrap();
      assert_eq!(fs::read_to_string(app.join("Discord.exe")).unwrap(), "new");
      assert_eq!(fs::read_to_string(app.join("a.dll")).unwrap(), "dll");
      assert!(!app.join("Discord.exe.sunbird-old").exists());
      assert!(!manual.exists());
      fs::create_dir_all(&manual).unwrap();
      fs::write(manual.join("b.dll"), "dll").unwrap();
      assert!(apply(&home, &app).is_err());
      assert!(manual.join("b.dll").exists());
      fs::remove_dir_all(root).unwrap();
   }

   #[test]
   fn interrupted_pinned_install_resumes_despite_version_match() {
      let root = std::env::temp_dir().join(format!("sunbird-pinned-resume-{}", std::process::id()));
      let (home, app) = (root.join("home"), root.join("app"));
      let staged = home.join("discord").join("1.0.0.0");
      fs::create_dir_all(&staged).unwrap();
      fs::create_dir_all(&app).unwrap();
      let stand_in = PathBuf::from(std::env::var_os("SystemRoot").unwrap())
         .join("System32")
         .join("kernel32.dll");
      fs::copy(&stand_in, app.join("Discord.exe")).unwrap();
      fs::write(app.join("Discord.exe.sunbird-old"), "old").unwrap();
      fs::write(app.join(TRANSACTION), "1.0.0.0").unwrap();
      fs::copy(&stand_in, staged.join("DiscordDevelopment.exe")).unwrap();
      fs::write(staged.join("a.dll"), "dll").unwrap();
      apply(&home, &app).unwrap();
      assert_eq!(fs::read_to_string(app.join("a.dll")).unwrap(), "dll");
      assert!(!app.join("Discord.exe.sunbird-old").exists());
      assert!(!staged.exists());
      fs::remove_dir_all(root).unwrap();
   }

   #[test]
   fn leftover_backup_does_not_bypass_the_downgrade_guard() {
      let root = std::env::temp_dir().join(format!("sunbird-downgrade-{}", std::process::id()));
      let (home, app) = (root.join("home"), root.join("app"));
      let staged = home.join("discord").join("1.0.0.0");
      fs::create_dir_all(&staged).unwrap();
      fs::create_dir_all(&app).unwrap();
      let stand_in = PathBuf::from(std::env::var_os("SystemRoot").unwrap())
         .join("System32")
         .join("kernel32.dll");
      fs::copy(&stand_in, app.join("Discord.exe")).unwrap();
      fs::write(app.join("Discord.exe.sunbird-old"), "old").unwrap();
      fs::write(app.join(TRANSACTION), "9.9.9.9").unwrap();
      fs::write(staged.join("a.dll"), "dll").unwrap();
      apply(&home, &app).unwrap();
      assert!(!app.join("a.dll").exists());
      assert!(!app.join("Discord.exe.sunbird-old").exists());
      assert!(!app.join(TRANSACTION).exists());
      assert!(!staged.exists());
      fs::remove_dir_all(root).unwrap();
   }
}
