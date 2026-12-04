//! Installs the Discord build that Sunbird's Updater tab downloaded and
//! unpacked into `%LOCALAPPDATA%\Sunbird\discord\<version>`
//! (`crates/runtime-desktop/src/discord_update.rs`), while Discord is closed.
//! A newer Discord is never downgraded.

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
const CLIENTS: [&str; 2] = ["Discord.exe", "DiscordDevelopment.exe"];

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
/// installed Discord, which must be closed. A failed move puts every file
/// back.
pub fn apply(home: &Path, app: &Path) -> misstep::Result<()> {
   let Ok(entries) = fs::read_dir(home.join("discord")) else {
      return Ok(());
   };
   // Unpacking writes `<version>.partial`, which doesn't parse.
   let newest = entries
      .flatten()
      .filter(|entry| entry.path().is_dir())
      .filter_map(|entry| Some((parts(entry.file_name().to_str()?)?, entry.path())))
      .max_by(|a, b| a.0.cmp(&b.0));
   let Some((version, staged)) = newest else {
      return Ok(());
   };
   let old = client(app);
   // An unreadable version could be a newer Discord, so it is never replaced.
   if old
      .as_ref()
      .is_none_or(|exe| installed(exe).is_some_and(|installed| installed < version))
   {
      swap(&staged, app)?;
      // A renamed executable leaves the old one, which nothing updates.
      if let Some(old) = old
         && client(app).is_some_and(|new| new != old)
      {
         let _ = fs::remove_file(old);
      }
   }
   let _ = fs::remove_dir_all(&staged);
   Ok(())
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

/// `exe`'s file version, from its version resource.
fn installed(exe: &Path) -> Option<Vec<u32>> {
   #[link(name = "version")]
   unsafe extern "system" {
      fn GetFileVersionInfoSizeW(name: *const u16, handle: *mut u32) -> u32;
      fn GetFileVersionInfoW(name: *const u16, handle: u32, len: u32, data: *mut c_void) -> i32;
      fn VerQueryValueW(
         block: *const c_void,
         sub_block: *const u16,
         buffer: *mut *mut c_void,
         len: *mut u32,
      ) -> i32;
   }

   let name = exe
      .as_os_str()
      .encode_wide()
      .chain([0])
      .collect::<Vec<u16>>();
   let root = [u16::from(b'\\'), 0];
   // SAFETY: `name` is a NUL-terminated path, and a null handle is allowed.
   let size = unsafe { GetFileVersionInfoSizeW(name.as_ptr(), ptr::null_mut()) };
   if size == 0 {
      return None;
   }
   let mut data = vec![0u8; size as usize];
   // SAFETY: `data` holds the `size` bytes the call may write.
   if unsafe { GetFileVersionInfoW(name.as_ptr(), 0, size, data.as_mut_ptr().cast()) } == 0 {
      return None;
   }
   let mut fixed = ptr::null_mut::<c_void>();
   let mut len = 0u32;
   // SAFETY: `data` is the block filled above, `root` a NUL-terminated `\`,
   // and the out pointers are live locals.
   if unsafe {
      VerQueryValueW(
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
}
