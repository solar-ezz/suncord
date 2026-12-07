//! `sunbird.exe`, the Windows launcher, also `phoenix-inject [phoenix.dll] [--
//! discord args]`.
//!
//! `Discord.exe` resolves its imports from System32 only (`DependentLoadFlags`
//! 0x800), so a DLL planted beside it is never loaded. This starts it
//! suspended and queues `LoadLibraryW(phoenix.dll)` as an APC on its main
//! thread, which runs once the OS loader finishes and before Discord's own
//! code. Quit Discord first: a second instance hands off to the running one
//! and exits.
//!
//! Without a DLL argument it installs itself to `%LOCALAPPDATA%\Sunbird` with
//! Start Menu and Desktop shortcuts, and fetches the site's newest
//! `phoenix.dll` there before each launch, replacing itself first when the
//! site ships a newer launcher. Discord's own files stay untouched, so its
//! updates never undo Sunbird. `--uninstall` removes both.
//!
//! `--channel <stable|prerelease>`, or `SUNBIRD_CHANNEL`, saves the update
//! channel in `launcher.conf` before the download, so an install whose
//! prerelease won't start can go back to stable without Sunbird's settings.

#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(windows)] mod discord;
#[cfg(windows)] mod http;
#[cfg(windows)] mod shortcuts;

#[cfg(windows)]
fn main() {
   misstep::install_panic_hook();
   if let Err(err) = windows::run() {
      windows::alert(&windows::describe(&err));
      std::process::exit(1);
   }
}

#[cfg(not(windows))]
fn main() {
   eprintln!("phoenix-inject only runs on Windows");
}

#[cfg(windows)]
mod windows {
   use std::{
      env,
      ffi::{
         OsStr,
         OsString,
         c_void,
      },
      fs,
      io,
      os::windows::ffi::{
         OsStrExt,
         OsStringExt,
      },
      path::{
         Path,
         PathBuf,
      },
      process::Command,
      ptr,
      thread,
      time::Duration,
   };

   use misstep::{
      OptionExt,
      ResultExt,
   };

   type Handle = *mut c_void;

   #[repr(C)]
   struct ProcessInformation {
      process:    Handle,
      thread:     Handle,
      process_id: u32,
      thread_id:  u32,
   }

   const LAUNCHER_ASSET: &str = if cfg!(target_arch = "aarch64") {
      "sunbird-windows-aarch64.exe"
   } else {
      "sunbird-windows-x86_64.exe"
   };
   const SITE: &str = "https://assets.sunbird.tools";
   /// The released launchers. Google Safe Browsing flagged the whole site for
   /// serving them unsigned, so GitHub serves them until they are signed.
   const RELEASES: &str = "https://github.com/sunbird-tools/sunbird/releases/latest/download";
   const LOADER_ASSET: &str = if cfg!(target_arch = "aarch64") {
      "phoenix-windows-aarch64.dll"
   } else {
      "phoenix-windows-x86_64.dll"
   };

   const CREATE_SUSPENDED: u32 = 0x4;
   const MEM_COMMIT_RESERVE: u32 = 0x3000;
   const PAGE_READWRITE: u32 = 0x4;

   #[link(name = "kernel32")]
   unsafe extern "system" {
      fn CreateProcessW(
         application: *const u16,
         command_line: *mut u16,
         process_attributes: *const c_void,
         thread_attributes: *const c_void,
         inherit_handles: i32,
         flags: u32,
         environment: *const c_void,
         directory: *const u16,
         startup: *const c_void,
         info: *mut ProcessInformation,
      ) -> i32;
      fn VirtualAllocEx(
         process: Handle,
         address: *const c_void,
         size: usize,
         kind: u32,
         protect: u32,
      ) -> *mut c_void;
      fn WriteProcessMemory(
         process: Handle,
         address: *mut c_void,
         buffer: *const c_void,
         size: usize,
         written: *mut usize,
      ) -> i32;
      fn GetModuleHandleW(name: *const u16) -> Handle;
      fn GetProcAddress(module: Handle, name: *const u8) -> *mut c_void;
      fn QueueUserAPC(function: *mut c_void, thread: Handle, data: usize) -> u32;
      fn ResumeThread(thread: Handle) -> u32;
      fn CreateMutexW(attributes: *const c_void, initial_owner: i32, name: *const u16) -> Handle;
      fn ReleaseMutex(mutex: Handle) -> i32;
      fn TerminateProcess(process: Handle, code: u32) -> i32;
      fn CloseHandle(handle: Handle) -> i32;
      fn CreateToolhelp32Snapshot(flags: u32, process_id: u32) -> Handle;
      fn Process32FirstW(snapshot: Handle, entry: *mut c_void) -> i32;
      fn Process32NextW(snapshot: Handle, entry: *mut c_void) -> i32;
      fn Module32FirstW(snapshot: Handle, entry: *mut c_void) -> i32;
      fn Module32NextW(snapshot: Handle, entry: *mut c_void) -> i32;
      fn OpenProcess(access: u32, inherit: i32, process_id: u32) -> Handle;
      fn QueryFullProcessImageNameW(
         process: Handle,
         flags: u32,
         name: *mut u16,
         size: *mut u32,
      ) -> i32;
      fn WaitForSingleObject(handle: Handle, milliseconds: u32) -> u32;
   }

   #[link(name = "advapi32")]
   unsafe extern "system" {
      fn RegDeleteKeyValueW(key: isize, sub_key: *const u16, value: *const u16) -> i32;
   }

   #[link(name = "user32")]
   unsafe extern "system" {
      fn MessageBoxW(window: Handle, text: *const u16, caption: *const u16, kind: u32) -> i32;
   }

   /// Where the site serves `version.json` and the loaders. `SUNBIRD_SITE`
   /// points it at a local server for testing; anything else must be https,
   /// since what it serves is loaded into Discord.
   fn site() -> misstep::Result<String> {
      let site = env::var("SUNBIRD_SITE").unwrap_or_else(|_| SITE.to_owned());
      if !site_allowed(&site) {
         misstep::bail!("SUNBIRD_SITE must be https:// or a localhost server, not {site}");
      }
      Ok(site.trim_end_matches('/').to_owned())
   }

   fn site_allowed(site: &str) -> bool {
      site.starts_with("https://")
         || ["http://127.0.0.1", "http://localhost"]
            .iter()
            .any(|local| {
               site
                  .strip_prefix(local)
                  .is_some_and(|rest| rest.is_empty() || rest.starts_with([':', '/']))
            })
   }

   /// Shows `text` in a message box, since the launcher has no console.
   pub fn alert(text: &str) {
      // SAFETY: both strings are NUL-terminated and outlive the call.
      unsafe {
         MessageBoxW(
            ptr::null_mut(),
            wide(text).as_ptr(),
            wide("Sunbird").as_ptr(),
            0x10,
         )
      };
   }

   /// `err` for a person: its outermost context, a sentence saying what
   /// happened and what to do, then the rest as details for a bug report.
   pub fn describe(err: &misstep::Report) -> String {
      let mut contexts = err.contexts().iter().rev();
      let Some(headline) = contexts.next() else {
         return err.to_string();
      };
      let details = contexts
         .map(ToString::to_string)
         .chain(err.chain().map(ToString::to_string))
         .collect::<Vec<_>>()
         .join(": ");
      format!("{headline}\n\nDetails: {details}")
   }

   /// Asks a yes or no question, true for yes.
   fn ask(text: &str) -> bool {
      // `MB_YESNO | MB_ICONQUESTION`, and `IDYES`.
      // SAFETY: both strings are NUL-terminated and outlive the call.
      unsafe {
         MessageBoxW(
            ptr::null_mut(),
            wide(text).as_ptr(),
            wide("Sunbird").as_ptr(),
            0x24,
         ) == 6
      }
   }

   const SNAPSHOT_PROCESSES: u32 = 0x2;
   const SNAPSHOT_MODULES: u32 = 0x8 | 0x10;
   /// `TERMINATE | QUERY_LIMITED_INFORMATION | SYNCHRONIZE`.
   const PROCESS_ACCESS: u32 = 0x0010_1001;

   /// The UTF-16 text in `entry` from byte `at`, up to its NUL.
   fn entry_text(entry: &[u8], at: usize) -> OsString {
      let units: Vec<u16> = entry[at..]
         .as_chunks::<2>()
         .0
         .iter()
         .map(|pair| u16::from_le_bytes(*pair))
         .take_while(|&unit| unit != 0)
         .collect();
      OsString::from_wide(&units)
   }

   /// Every running process of `exe`, opened to end it: Discord's main
   /// process and its helpers.
   fn running(exe: &Path) -> Vec<(Handle, u32)> {
      let name = exe.file_name().unwrap_or_default();
      // SAFETY: a process snapshot of the whole system.
      let snapshot = unsafe { CreateToolhelp32Snapshot(SNAPSHOT_PROCESSES, 0) };
      if snapshot as isize == -1 {
         return Vec::new();
      }
      // `PROCESSENTRY32W`: its size first, the pid at 8, the file name at 44.
      let mut entry = [0u64; 71];
      entry[0] = 568;
      let mut found = Vec::new();
      // SAFETY: `entry` is a 568-byte `PROCESSENTRY32W` with its size set.
      let mut more = unsafe { Process32FirstW(snapshot, entry.as_mut_ptr().cast()) } != 0;
      while more {
         let bytes: &[u8] = as_bytes(&entry);
         let pid = u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
         if entry_text(bytes, 44).eq_ignore_ascii_case(name) {
            // SAFETY: opens by pid, checked for null below.
            let process = unsafe { OpenProcess(PROCESS_ACCESS, 0, pid) };
            if !process.is_null() {
               let mut path = [0u16; 1024];
               let mut len = u32::try_from(path.len()).unwrap_or(1024);
               // SAFETY: `path` holds `len` units.
               let named = unsafe {
                  QueryFullProcessImageNameW(process, 0, path.as_mut_ptr(), &raw mut len)
               } != 0;
               let queried =
                  PathBuf::from(OsString::from_wide(&path[..(len as usize).min(path.len())]));
               if named && same_file(&queried, exe) {
                  found.push((process, pid));
               } else {
                  // SAFETY: opened above, closed once.
                  unsafe { CloseHandle(process) };
               }
            }
         }
         // SAFETY: as above.
         more = unsafe { Process32NextW(snapshot, entry.as_mut_ptr().cast()) } != 0;
      }
      // SAFETY: the snapshot is closed once.
      unsafe { CloseHandle(snapshot) };
      found
   }

   /// Whether process `pid` has a module named `dll` loaded.
   fn has_module(pid: u32, dll: &OsStr) -> bool {
      // SAFETY: a module snapshot of one process.
      let snapshot = unsafe { CreateToolhelp32Snapshot(SNAPSHOT_MODULES, pid) };
      if snapshot as isize == -1 {
         return false;
      }
      // `MODULEENTRY32W`: its size first, the module name at 48.
      let mut entry = [0u64; 135];
      entry[0] = 1080;
      let mut found = false;
      // SAFETY: `entry` is a 1080-byte `MODULEENTRY32W` with its size set.
      let mut more = unsafe { Module32FirstW(snapshot, entry.as_mut_ptr().cast()) } != 0;
      while more && !found {
         found = entry_text(as_bytes(&entry), 48).eq_ignore_ascii_case(dll);
         // SAFETY: as above.
         more = unsafe { Module32NextW(snapshot, entry.as_mut_ptr().cast()) } != 0;
      }
      // SAFETY: the snapshot is closed once.
      unsafe { CloseHandle(snapshot) };
      found
   }

   const fn as_bytes(words: &[u64]) -> &[u8] {
      // SAFETY: any `u64`s are valid bytes, and the length covers them.
      unsafe { std::slice::from_raw_parts(words.as_ptr().cast(), size_of_val(words)) }
   }

   fn wide(text: impl AsRef<OsStr>) -> Vec<u16> {
      text.as_ref().encode_wide().chain([0]).collect()
   }

   fn append_quoted(command: &mut Vec<u16>, arg: &OsStr) {
      const QUOTE: u16 = b'"' as u16;
      const SLASH: u16 = b'\\' as u16;
      command.push(QUOTE);
      let mut slashes = 0;
      for unit in arg.encode_wide() {
         if unit == SLASH {
            slashes += 1;
            continue;
         }
         // Windows treats backslashes before a quote as escapes.
         let count = if unit == QUOTE {
            slashes * 2 + 1
         } else {
            slashes
         };
         command.extend(std::iter::repeat_n(SLASH, count));
         command.push(unit);
         slashes = 0;
      }
      command.extend(std::iter::repeat_n(SLASH, slashes * 2));
      command.push(QUOTE);
   }

   fn check(ok: bool) -> io::Result<()> {
      if ok {
         Ok(())
      } else {
         Err(io::Error::last_os_error())
      }
   }

   struct InstanceGuard(Handle);

   impl Drop for InstanceGuard {
      fn drop(&mut self) {
         // SAFETY: a live mutex handle this guard owns and holds.
         unsafe { ReleaseMutex(self.0) };
         // SAFETY: a live mutex handle this guard owns.
         unsafe { CloseHandle(self.0) };
      }
   }

   fn instance_guard() -> misstep::Result<InstanceGuard> {
      // SAFETY: a null attributes pointer and a NUL-terminated name.
      let mutex =
         unsafe { CreateMutexW(ptr::null(), 0, wide("Local\\SunbirdLauncher").as_ptr()) };
      check(!mutex.is_null())?;
      // SAFETY: a live mutex handle.
      let waited = unsafe { WaitForSingleObject(mutex, 30_000) };
      if waited == u32::MAX || waited == 258 {
         let err = if waited == 258 {
            io::Error::new(
               io::ErrorKind::TimedOut,
               "another Sunbird launch is still running",
            )
         } else {
            io::Error::last_os_error()
         };
         // SAFETY: opened above, closed once.
         unsafe { CloseHandle(mutex) };
         return Err(err.into());
      }
      Ok(InstanceGuard(mutex))
   }

   /// Waits up to `timeout` for process `pid` to exit. One already gone, or
   /// one this can't open, doesn't wait.
   fn wait_for_exit(pid: u32, timeout: Duration) -> misstep::Result<()> {
      const SYNCHRONIZE: u32 = 0x0010_0000;
      // SAFETY: opens by pid, checked for null below.
      let process = unsafe { OpenProcess(SYNCHRONIZE, 0, pid) };
      if process.is_null() {
         return Ok(());
      }
      let millis = u32::try_from(timeout.as_millis()).unwrap_or(u32::MAX);
      // SAFETY: opened with SYNCHRONIZE above.
      let waited = unsafe { WaitForSingleObject(process, millis) };
      let failed = (waited == u32::MAX).then(io::Error::last_os_error);
      // SAFETY: opened above, closed once.
      unsafe { CloseHandle(process) };
      if let Some(err) = failed {
         return Err(err.into());
      }
      if waited != 0 {
         misstep::bail!("process {pid} did not exit within {} s", timeout.as_secs());
      }
      Ok(())
   }

   /// Set for the launcher a self-update starts, so it doesn't update again.
   const SELF_UPDATED: &str = "SUNBIRD_SELF_UPDATED";
   /// Picks the update channel like `--channel`.
   const CHANNEL_VAR: &str = "SUNBIRD_CHANNEL";

   /// Where the launcher takes Sunbird from, as `crates/runtime/src/update.rs`
   /// names them in `launcher.conf`.
   #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
   enum Channel {
      #[default]
      Stable,
      Prerelease,
   }

   impl Channel {
      fn parse(name: &str) -> Option<Self> {
         let name = name.trim();
         if name.eq_ignore_ascii_case("stable") {
            Some(Self::Stable)
         } else if name.eq_ignore_ascii_case("prerelease") {
            Some(Self::Prerelease)
         } else {
            None
         }
      }

      const fn name(self) -> &'static str {
         match self {
            Self::Stable => "stable",
            Self::Prerelease => "prerelease",
         }
      }

      /// Where `site` serves this channel's `version.json` and `plugins/`.
      fn base(self, site: &str) -> String {
         match self {
            Self::Stable => site.to_owned(),
            Self::Prerelease => format!("{site}/prerelease"),
         }
      }

      /// The channel loader `version` was published on: prerelease builds
      /// carry `-pre.<run>`.
      fn of_version(version: &str) -> Option<Self> {
         let version = version.trim();
         let stem = version.split('-').next()?;
         if stem.is_empty()
            || !stem
               .split('.')
               .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
         {
            return None;
         }
         Some(if version.contains("-pre.") {
            Self::Prerelease
         } else {
            Self::Stable
         })
      }

      /// The last `channel=` line of `conf`; a missing or unknown one is
      /// stable.
      fn from_conf(conf: &str) -> Self {
         conf
            .lines()
            .rev()
            .find_map(|line| {
               let (key, value) = line.split_once('=')?;
               (key.trim() == "channel").then_some(value)
            })
            .and_then(Self::parse)
            .unwrap_or_default()
      }
   }

   /// Whether a self-update started this launcher, and the channel
   /// `SUNBIRD_CHANNEL` asks for. Both are removed, so Discord and the
   /// launcher an in-app restart starts don't inherit them: that restart
   /// follows a channel switched in Sunbird's settings since.
   fn take_env() -> (bool, Option<String>) {
      let self_updated = env::var_os(SELF_UPDATED).is_some();
      let channel = env::var(CHANNEL_VAR).ok().filter(|name| !name.is_empty());
      // SAFETY: the launcher is single-threaded.
      unsafe {
         env::remove_var(SELF_UPDATED);
         env::remove_var(CHANNEL_VAR);
      }
      (self_updated, channel)
   }

   fn named_channel(name: &str) -> misstep::Result<Channel> {
      Channel::parse(name).with_context(|| {
         format!("There is no Sunbird channel named {name:?}. Use stable or prerelease.")
      })
   }

   #[derive(Debug)]
   struct LaunchArgs {
      wait_pid:   Option<u32>,
      channel:    Option<Channel>,
      uninstall:  bool,
      no_runtime: bool,
      dll:        Option<PathBuf>,
      discord:    Vec<OsString>,
   }

   fn parse_launch_args(args: impl Iterator<Item = OsString>) -> misstep::Result<LaunchArgs> {
      let mut parsed = LaunchArgs {
         wait_pid:   None,
         channel:    None,
         uninstall:  false,
         no_runtime: false,
         dll:        None,
         discord:    Vec::new(),
      };
      let mut args = args.peekable();
      while let Some(arg) = args.next() {
         if arg == "--" {
            parsed.discord.extend(args);
            break;
         }
         if arg == "--wait-pid" {
            let pid = args
               .next()
               .and_then(|pid| pid.to_str()?.parse::<u32>().ok())
               .context("--wait-pid needs a process id")?;
            parsed.wait_pid = Some(pid);
            continue;
         }
         if arg == "--channel" {
            let name = args.next().context("--channel needs stable or prerelease")?;
            parsed.channel = Some(named_channel(&name.to_string_lossy())?);
            continue;
         }
         if arg == "--uninstall" {
            parsed.uninstall = true;
            continue;
         }
         if arg == "--no-runtime" || arg == "--gate-only" {
            parsed.no_runtime = true;
            continue;
         }
         if parsed.dll.is_none()
            && Path::new(&arg)
               .extension()
               .is_some_and(|ext| ext.eq_ignore_ascii_case("dll"))
         {
            parsed.dll = Some(PathBuf::from(arg));
            continue;
         }
         parsed.discord.push(arg);
         parsed.discord.extend(args);
         break;
      }
      if parsed.uninstall
         && (parsed.wait_pid.is_some()
            || parsed.channel.is_some()
            || parsed.no_runtime
            || parsed.dll.is_some()
            || !parsed.discord.is_empty())
      {
         misstep::bail!("--uninstall cannot be combined with other Sunbird options");
      }
      Ok(parsed)
   }

   /// `launcher.conf` in Sunbird's home, which its settings write
   /// (`crates/runtime-desktop/src/config.rs`).
   fn conf_path(local: &Path) -> PathBuf {
      local
         .join("DiscordPhoenix")
         .join("sunbird")
         .join("launcher.conf")
   }

   /// The channel to update from: the one asked for, saved first so
   /// Sunbird's settings and later starts follow it, or the saved one.
   fn channel(local: &Path, asked: Option<Channel>) -> misstep::Result<Channel> {
      let path = conf_path(local);
      let conf = match fs::read_to_string(&path) {
         Ok(conf) => conf,
         Err(err) if err.kind() == io::ErrorKind::NotFound => String::new(),
         // Saving would drop the file's other settings unseen.
         Err(err) if asked.is_some() => {
            misstep::bail!("Sunbird couldn't read {}: {err}", path.display());
         },
         Err(_) => return Ok(Channel::default()),
      };
      let Some(asked) = asked else {
         return Ok(Channel::from_conf(&conf));
      };
      // Without a line it is stable, so going back needs no file.
      if Channel::from_conf(&conf) != asked {
         fs::create_dir_all(path.parent().unwrap_or(local))
            .and_then(|()| atomic_write(&path, with_channel(&conf, asked).as_bytes()))
            .with_context(|| format!("Sunbird couldn't save its channel in {}.", path.display()))?;
      }
      Ok(asked)
   }

   /// `conf` with its `channel=` lines replaced by one for `channel`.
   fn with_channel(conf: &str, channel: Channel) -> String {
      let mut text = String::new();
      for line in conf.lines() {
         if line
            .split_once('=')
            .is_none_or(|(key, _)| key.trim() != "channel")
         {
            text.push_str(line);
            text.push('\n');
         }
      }
      text.push_str("channel=");
      text.push_str(channel.name());
      text.push('\n');
      text
   }

   pub fn run() -> misstep::Result<()> {
      let _instance = instance_guard()?;
      let local = env::var_os("LOCALAPPDATA")
         .filter(|dir| !dir.is_empty())
         .map(PathBuf::from)
         .context("Windows didn't say where your AppData folder is (LOCALAPPDATA is unset).")?;
      let home = local.join("Sunbird");
      let (self_updated, channel_var) = take_env();
      let parsed = parse_launch_args(env::args_os().skip(1))?;
      if let Some(pid) = parsed.wait_pid {
         wait_for_exit(pid, Duration::from_secs(15))?;
      }
      let cli_channel = parsed.channel;
      let env_channel = channel_var.as_deref().and_then(Channel::parse);
      let asked = cli_channel.or(env_channel);
      let forward_channel = if cli_channel.is_none() { env_channel } else { None };
      if parsed.uninstall {
         uninstall(&local, &home)?;
         return Ok(());
      }
      let no_runtime = parsed.no_runtime;
      let app = local.join("DiscordPhoenix").join("app");
      crate::discord::recover(&app)?;
      let Some(exe) = crate::discord::client(&app) else {
         misstep::bail!(
            "Discord Phoenix is not installed in {}. Install it first, then open Sunbird again.",
            app.display()
         );
      };
      let explicit = parsed.dll;
      let launcher = if explicit.is_some() {
         env::current_exe()?
      } else {
         home.join("sunbird.exe")
      };
      let dll = if let Some(path) = &explicit {
         path.clone()
      } else if let Some(dll) =
         install(&local, &home, self_updated, channel(&local, asked)?, asked.is_some(), forward_channel)?
      {
         dll
      } else {
         return Ok(());
      };
      let dll = dll
         .canonicalize()
         .context("Sunbird couldn't find its phoenix.dll. Open Sunbird again to download it.")?;
      let args = parsed.discord;

      if !close_open_discord(&exe, &app, &dll, &args, no_runtime)? {
         return Ok(());
      }

      if let Err(err) = crate::discord::apply(&home, &app) {
         alert(&format!("{err:#}"));
      }
      // An update may have renamed the executable.
      let exe = crate::discord::client(&app).unwrap_or(exe);
      set_restart_env(&launcher, explicit.as_ref().map(|_| dll.as_path()), no_runtime);
      launch(&exe, &app, &dll, &args).context(
         "Sunbird couldn't start Discord. If an antivirus blocked it, allow Sunbird and open it \
          again.",
      )
   }

   fn close_open_discord(
      exe: &Path,
      app: &Path,
      dll: &Path,
      args: &[OsString],
      no_runtime: bool,
   ) -> misstep::Result<bool> {
      let open = running(exe);
      if open.is_empty() {
         return Ok(true);
      }
      let dll_name = dll.file_name().unwrap_or_default();
      let with_sunbird = open.iter().any(|&(_, pid)| has_module(pid, dll_name));
      let restart = if no_runtime {
         ask(
            "Discord is already running.\n\nRestart it without the Sunbird plugin runtime? A \
             call you are in will end.",
         )
      } else {
         !with_sunbird
            && ask(
               "Discord is already running without Sunbird.\n\nRestart it with Sunbird? A call \
                you are in will end.",
            )
      };
      let mut failure: Option<io::Error> = None;
      if restart {
         for &(process, _) in &open {
            // SAFETY: opened with TERMINATE by `running`.
            if unsafe { TerminateProcess(process, 0) } == 0 {
               let err = io::Error::last_os_error();
               // SAFETY: opened with SYNCHRONIZE by `running`.
               if unsafe { WaitForSingleObject(process, 0) } != 0 {
                  failure.get_or_insert(err);
               }
            }
         }
      }
      for &(process, _) in &open {
         if restart {
            // SAFETY: opened with SYNCHRONIZE by `running`.
            let waited = unsafe { WaitForSingleObject(process, 5000) };
            if waited == u32::MAX {
               failure.get_or_insert_with(io::Error::last_os_error);
            } else if waited != 0 {
               failure.get_or_insert_with(|| {
                  io::Error::new(io::ErrorKind::TimedOut, "Discord did not exit")
               });
            }
         }
         // SAFETY: opened by `running`, closed once.
         unsafe { CloseHandle(process) };
      }
      if let Some(err) = failure {
         misstep::bail!(
            "Sunbird couldn't close Discord, so it wasn't restarted: {err}. Quit Discord, \
             then open Sunbird again."
         );
      }
      if !restart {
         if with_sunbird {
            Command::new(exe).args(args).current_dir(app).spawn()?;
         }
         return Ok(false);
      }
      Ok(true)
   }

   fn set_restart_env(launcher: &Path, explicit_dll: Option<&Path>, no_runtime: bool) {
      let mut restart_args = Vec::new();
      if no_runtime {
         restart_args.extend("--no-runtime ".encode_utf16());
      }
      if let Some(dll) = explicit_dll {
         append_quoted(&mut restart_args, dll.as_os_str());
         restart_args.push(u16::from(b' '));
      }
      restart_args.extend("--".encode_utf16());
      // SAFETY: the launcher is single-threaded. Discord and its restart helper
      // inherit these settings with the rest of the environment.
      unsafe {
         env::set_var("SUNBIRD_RESTART_EXE", launcher);
         env::set_var("SUNBIRD_RESTART_ARGS", OsString::from_wide(&restart_args));
         if no_runtime {
            env::set_var("SUNBIRD_GATE_ONLY", "1");
         } else {
            env::remove_var("SUNBIRD_GATE_ONLY");
         }
      }
   }

   fn launch(
      exe: &Path,
      app: &Path,
      dll: &Path,
      args: &[OsString],
   ) -> misstep::Result<()> {
      let mut command = Vec::new();
      append_quoted(&mut command, exe.as_os_str());
      for arg in args {
         command.push(u16::from(b' '));
         append_quoted(&mut command, arg);
      }
      command.push(0);

      // STARTUPINFOW is 104 bytes on x64 and only `cb` must be set.
      let mut startup = [0u64; 13];
      startup[0] = 104;
      let mut info = ProcessInformation {
         process:    ptr::null_mut(),
         thread:     ptr::null_mut(),
         process_id: 0,
         thread_id:  0,
      };
      // SAFETY: every pointer is valid for the call and the strings are
      // NUL-terminated.
      check(unsafe {
         CreateProcessW(
            wide(exe).as_ptr(),
            command.as_mut_ptr(),
            ptr::null(),
            ptr::null(),
            0,
            CREATE_SUSPENDED,
            ptr::null(),
            wide(app).as_ptr(),
            startup.as_ptr().cast(),
            &raw mut info,
         ) != 0
      })?;

      let mut result = queue_load(&info, &wide(dll));
      if result.is_ok() {
         // SAFETY: `info.thread` is the child's suspended main thread.
         result = check(unsafe { ResumeThread(info.thread) } != u32::MAX);
      }
      if result.is_err() {
         // SAFETY: `info.process` is the suspended child created above.
         let terminated = unsafe { TerminateProcess(info.process, 1) };
         if terminated == 0 {
            result = Err(io::Error::last_os_error());
         }
      }
      // SAFETY: both handles came from CreateProcessW and are closed once.
      unsafe {
         CloseHandle(info.thread);
         CloseHandle(info.process);
      }
      result?;
      println!(
         "started Discord (pid {}) with {}",
         info.process_id,
         dll.display()
      );
      Ok(())
   }

   /// Copies `dll` into the child and queues `LoadLibraryW` on its main
   /// thread. kernel32 sits at the same address in every process of a boot.
   fn queue_load(info: &ProcessInformation, dll: &[u16]) -> io::Result<()> {
      let size = size_of_val(dll);
      // SAFETY: `info.process` is a live process handle with full access.
      let remote = unsafe {
         VirtualAllocEx(
            info.process,
            ptr::null(),
            size,
            MEM_COMMIT_RESERVE,
            PAGE_READWRITE,
         )
      };
      check(!remote.is_null())?;
      // SAFETY: `remote` holds `size` bytes and `dll` is `size` bytes long.
      check(unsafe {
         WriteProcessMemory(
            info.process,
            remote,
            dll.as_ptr().cast(),
            size,
            ptr::null_mut(),
         ) != 0
      })?;
      // SAFETY: kernel32 is always loaded and the names are NUL-terminated.
      let load = unsafe {
         GetProcAddress(
            GetModuleHandleW(wide("kernel32.dll").as_ptr()),
            c"LoadLibraryW".as_ptr().cast(),
         )
      };
      check(!load.is_null())?;
      // SAFETY: LoadLibraryW takes one pointer argument, as an APC does.
      check(unsafe { QueueUserAPC(load, info.thread, remote as usize) } != 0)
   }

   /// Copies this launcher into `home`, adds its shortcuts once, and brings
   /// the launcher and `phoenix.dll` up to the site's versions. A failed
   /// update keeps what is already there, so Sunbird still starts offline.
   /// `None` when a newer launcher took over the start. A loader from another
   /// channel than `channel` is replaced even with updates off.
   fn install(
      local: &Path,
      home: &Path,
      self_updated: bool,
      channel: Channel,
      explicit_channel: bool,
      env_channel: Option<Channel>,
   ) -> misstep::Result<Option<PathBuf>> {
      fs::create_dir_all(home)?;
      let launcher = home.join("sunbird.exe");
      // What the last self-update moved aside, once that launcher exited.
      if launcher.is_file() {
         let _ = fs::remove_file(home.join("sunbird.exe.old"));
      }
      let me = env::current_exe()?;
      let copied = !same_file(&me, &launcher);
      if copied {
         let fresh = home.join(format!("sunbird.exe.{}.new", std::process::id()));
         let outcome = (|| -> io::Result<()> {
            let bytes = fs::copy(&me, &fresh)?;
            let same = bytes == fs::metadata(&me).map_or(0, |meta| meta.len())
               && fs::read(&fresh).is_ok_and(|fresh_bytes| {
                  fs::read(&me).is_ok_and(|me_bytes| {
                     crc32fast::hash(&fresh_bytes) == crc32fast::hash(&me_bytes)
                  })
               });
            if !same {
               return Err(io::Error::new(
                  io::ErrorKind::InvalidData,
                  "the copied launcher does not match",
               ));
            }
            replace(&launcher, &fresh)
         })();
         match outcome {
            Ok(()) => {
               // Missing shortcuts never stop Discord from starting, and a shortcut
               // the user deleted stays deleted until they run the installer again.
               let _ = crate::shortcuts::sync(local, &launcher, false);
            },
            Err(err) => {
               let _ = fs::remove_file(&fresh);
               if launcher.is_file() {
                  alert(&format!(
                     "Sunbird couldn't install its launcher ({err}). Continuing with the \
                      launcher already installed."
                  ));
               } else {
                  misstep::bail!(
                     "Sunbird couldn't install its launcher ({err}), so Discord wasn't \
                      started. Check that {home} is writable, then open Sunbird again.",
                     home = home.display()
                  );
               }
            },
         }
      }
      let dll = home.join("phoenix.dll");
      let auto = auto_update(local);
      let installed = fs::read_to_string(home.join("version.txt")).unwrap_or_default();
      let switching = Channel::of_version(installed.trim())
         .map_or(explicit_channel, |installed_channel| installed_channel != channel);
      // A missing DLL is always downloaded, whatever the setting says.
      if dll.is_file() && !auto && !switching {
         return Ok(Some(dll));
      }
      let updated = site().and_then(|site| {
         let site = channel.base(&site);
         let manifest =
            crate::http::text(&format!("{site}/version.json"), Duration::from_secs(10))?;
         // A failed self-update never stops Discord from starting with this
         // launcher.
         if auto
            && !self_updated
            && let Some(expected) = scoped_crc(&manifest, "launcher_crcs", LAUNCHER_ASSET)
            && self_update(&site, &launcher, expected, env_channel).unwrap_or(false)
         {
            return Ok(false);
         }
         update(&site, &manifest, home, &dll).map(|()| true)
      });
      match updated {
         Ok(false) => Ok(None),
         Err(err) if !dll.is_file() => {
            Err(err.context(
               "Sunbird couldn't download its files, so Discord wasn't started.\n\nCheck your \
                internet connection, then open Sunbird again. A Wi-Fi sign-in page or an \
                antivirus can also block the download.",
            ))
         },
         Err(err) if explicit_channel => {
            alert(&format!(
               "Sunbird couldn't reach the {} channel ({err:#}). Continuing with the loader \
                already installed.",
               channel.name()
            ));
            Ok(Some(dll))
         },
         _ => Ok(Some(dll)),
      }
   }

   /// Replaces `launcher` with the site's when its CRC-32 is not `expected`,
   /// and starts the new one with this one's arguments. True once it runs.
   fn self_update(site: &str, launcher: &Path, expected: u32, env_channel: Option<Channel>) -> misstep::Result<bool> {
      if crc32fast::hash(&fs::read(launcher)?) == expected {
         return Ok(false);
      }
      let fresh = launcher.with_file_name(format!("sunbird.exe.{}.new", std::process::id()));
      // A local test site serves its own launcher.
      let url = if site == SITE {
         format!("{RELEASES}/{LAUNCHER_ASSET}")
      } else {
         format!("{site}/plugins/{LAUNCHER_ASSET}")
      };
      let installed = crate::http::download(&url, &fresh, Duration::from_secs(60)).and_then(|()| {
         if !is_launcher(&fs::read(&fresh)?, expected) {
            misstep::bail!("the downloaded sunbird.exe is not the one version.json lists");
         }
         Ok(replace(launcher, &fresh)?)
      });
      if installed.is_err() {
         let _ = fs::remove_file(&fresh);
      }
      installed?;
      let mut command = Command::new(launcher);
      command.args(env::args_os().skip(1)).env(SELF_UPDATED, "1");
      if let Some(channel) = env_channel {
         command.env(CHANNEL_VAR, channel.name());
      }
      command.spawn()?;
      Ok(true)
   }

   /// Whether `bytes` are a PE image with CRC-32 `expected`.
   fn is_launcher(bytes: &[u8], expected: u32) -> bool {
      bytes.starts_with(b"MZ") && crc32fast::hash(bytes) == expected
   }

   /// The CRC-32 `version.json` lists for `file`, in `launcher_crcs` or
   /// `loader_crcs`.
   fn scoped_crc(manifest: &str, scope: &str, file: &str) -> Option<u32> {
      let scope_key = format!("\"{scope}\"");
      let mut from = manifest;
      let rest = loop {
         let at = from.find(&scope_key)? + scope_key.len();
         let after = from[at..].trim_start();
         if let Some(stripped) = after.strip_prefix(':') {
            break stripped.trim_start();
         }
         from = &from[at..];
      };
      let mut depth = 0u32;
      let mut quoted = false;
      let mut escaped = false;
      let mut end = None;
      for (at, ch) in rest.char_indices() {
         if quoted {
            if escaped {
               escaped = false;
            } else if ch == '\\' {
               escaped = true;
            } else if ch == '"' {
               quoted = false;
            }
            continue;
         }
         match ch {
            '"' => quoted = true,
            '{' => depth += 1,
            '}' => {
               depth = depth.checked_sub(1)?;
               if depth == 0 {
                  end = Some(at);
                  break;
               }
            },
            _ => {},
         }
      }
      let object = &rest[..end?];
      let key = format!("\"{file}\"");
      let rest = object[object.find(&key)? + key.len()..]
         .trim_start()
         .strip_prefix(':')?
         .trim_start();
      let end = rest
         .find(|c: char| !c.is_ascii_digit())
         .unwrap_or(rest.len());
      rest[..end].parse().ok().filter(|&crc| crc != 0)
   }

   /// Puts `fresh` in place of `dest`. Windows lets a running launcher or a
   /// mapped DLL be renamed but not overwritten, so `dest` moves aside to
   /// `.old`, and back when `fresh` can't take its place.
   fn replace(dest: &Path, fresh: &Path) -> io::Result<()> {
      fs::OpenOptions::new().write(true).open(fresh)?.sync_all()?;
      let mut old = dest.as_os_str().to_owned();
      old.push(".old");
      let old = PathBuf::from(old);
      if !dest.is_file() && old.is_file() {
         fs::rename(&old, dest)?;
      }
      let _ = fs::remove_file(&old);
      let moved = dest.is_file();
      if moved {
         fs::rename(dest, &old)?;
      }
      if let Err(err) = fs::rename(fresh, dest) {
         if moved {
            let _ = fs::rename(&old, dest);
         }
         return Err(err);
      }
      // Fails while the old copy still runs; the next start removes it.
      let _ = fs::remove_file(&old);
      Ok(())
   }

   fn atomic_write(dest: &Path, bytes: &[u8]) -> io::Result<()> {
      use std::io::Write as _;
      let mut fresh = dest.as_os_str().to_owned();
      fresh.push(format!(".{}.new", std::process::id()));
      let fresh = PathBuf::from(fresh);
      let written = (|| -> io::Result<()> {
         let mut file = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&fresh)?;
         file.write_all(bytes)?;
         file.sync_all()
      })();
      let renamed = written.and_then(|()| fs::rename(&fresh, dest));
      if renamed.is_err() {
         let _ = fs::remove_file(&fresh);
      }
      renamed
   }

   /// Whether `launcher.conf`, which Sunbird's settings write into its home
   /// (`crates/runtime-desktop/src/config.rs`), leaves updates on.
   fn auto_update(local: &Path) -> bool {
      fs::read_to_string(conf_path(local)).map_or(true, |text| auto_update_in(&text))
   }

   fn auto_update_in(conf: &str) -> bool {
      conf.lines()
         .rev()
         .find_map(|line| {
            let (key, value) = line.split_once('=')?;
            if key.trim() != "auto_update" {
               return None;
            }
            match value.trim() {
               "true" => Some(true),
               "false" => Some(false),
               _ => None,
            }
         })
         .unwrap_or(true)
   }

   fn same_file(a: &Path, b: &Path) -> bool {
      a.canonicalize()
         .ok()
         .zip(b.canonicalize().ok())
         .is_some_and(|(a, b)| a == b)
   }

   /// Downloads `phoenix.dll` when the site's loader version differs from the
   /// one recorded beside it. A running Discord keeps the old DLL mapped,
   /// which Windows lets us rename but not overwrite.
   fn update(site: &str, manifest: &str, home: &Path, dll: &Path) -> misstep::Result<()> {
      let version = loader_version(manifest).context("version.json has no loader")?;
      let stamp = home.join("version.txt");
      if dll.is_file() && fs::read_to_string(&stamp).is_ok_and(|have| have.trim() == version) {
         return Ok(());
      }
      let expected = scoped_crc(manifest, "loader_crcs", LOADER_ASSET)
         .context("version.json lists no CRC-32 for the loader")?;
      // Per process, so a second launch mid-download writes its own file.
      let fresh = home.join(format!("phoenix.dll.{}.new", std::process::id()));
      // Discord waits on this download. With a DLL to fall back on, a slow one
      // gives up sooner; a first install has nothing else, so it keeps trying.
      let attempts = if dll.is_file() { 1 } else { 3 };
      let url = format!("{site}/plugins/{LOADER_ASSET}");
      let mut downloaded = crate::http::download(&url, &fresh, Duration::from_secs(60));
      for _ in 1..attempts {
         if downloaded.is_ok() {
            break;
         }
         thread::sleep(Duration::from_secs(2));
         downloaded = crate::http::download(&url, &fresh, Duration::from_secs(60));
      }
      if let Err(err) = downloaded {
         let _ = fs::remove_file(&fresh);
         return Err(err);
      }
      // A captive portal, a wrong deploy or a cut-off transfer still writes
      // its body here, and Discord then can't load it and shows the access
      // gate with no error.
      if !fs::read(&fresh).is_ok_and(|bytes| is_loader(&bytes, expected)) {
         let _ = fs::remove_file(&fresh);
         misstep::bail!("the downloaded phoenix.dll doesn't match the one version.json lists");
      }
      let original_stamp = fs::read_to_string(&stamp).ok();
      if let Err(err) = atomic_write(&stamp, b"") {
         let _ = fs::remove_file(&fresh);
         return Err(err.into());
      }
      if let Err(install) = replace(dll, &fresh) {
         // A failed swap must not leave Sunbird without a DLL: the one moved
         // aside went back into place, and this launch carries on with it.
         let _ = fs::remove_file(&fresh);
         if dll.is_file() {
            if let Some(original) = &original_stamp {
               let _ = atomic_write(&stamp, original.as_bytes());
            }
            return Ok(());
         }
         misstep::bail!("installing phoenix.dll failed: {install}");
      }
      atomic_write(&stamp, version.as_bytes())?;
      Ok(())
   }

   /// Whether `bytes` are a PE image with CRC-32 `expected`, carrying the
   /// version marker every loader is built with (`crates/runtime/src/update.rs`).
   fn is_loader(bytes: &[u8], expected: u32) -> bool {
      is_launcher(bytes, expected)
         && bytes
            .windows(16)
            .any(|window| window == b"phoenix-version:")
   }

   /// `"loader": "<version>"` from `version.json`.
   fn loader_version(manifest: &str) -> Option<&str> {
      let rest = &manifest[manifest.find("\"loader\"")? + 8..];
      let rest = &rest[rest.find('"')? + 1..];
      rest.get(..rest.find('"')?)
   }

   /// Removes the shortcuts and `home`. Files a running Discord or launcher
   /// still holds stay until they exit, and the user is told so.
   fn uninstall(local: &Path, home: &Path) -> misstep::Result<()> {
      /// `HKEY_CURRENT_USER`, a sign-extended predefined handle.
      const HKEY_CURRENT_USER: isize = 0x8000_0001_u32.cast_signed() as isize;
      let mut failures = Vec::new();
      if let Err(err) = crate::shortcuts::sync(local, &home.join("sunbird.exe"), true) {
         failures.push(format!("removing its shortcuts ({err:#})"));
      }
      // SAFETY: both strings are NUL-terminated and outlive the call. A
      // value that isn't there is not an error worth reporting.
      let deleted = unsafe {
         RegDeleteKeyValueW(
            HKEY_CURRENT_USER,
            wide(r"Software\Microsoft\Windows\CurrentVersion\Run").as_ptr(),
            wide("Sunbird").as_ptr(),
         )
      };
      if deleted != 0 && deleted != 2 {
         failures.push(format!("removing its startup entry (error {deleted})"));
      }
      let running_image = env::current_exe()
         .is_ok_and(|me| same_file(&me, &home.join("sunbird.exe")));
      let mut deferred_image = false;
      if let Err(err) = fs::remove_dir_all(home)
         && err.kind() != io::ErrorKind::NotFound
      {
         if running_image {
            deferred_image = true;
            match fs::read_dir(home) {
               Ok(entries) => {
                  for entry in entries {
                     match entry {
                        Ok(entry) => {
                           if entry.file_name() == "sunbird.exe" {
                              continue;
                           }
                           let path = entry.path();
                           let removed = if path.is_dir() {
                              fs::remove_dir_all(&path)
                           } else {
                              fs::remove_file(&path)
                           };
                           if let Err(err) = removed && err.kind() != io::ErrorKind::NotFound {
                              failures.push(format!("deleting {} ({err})", path.display()));
                           }
                        },
                        Err(err) => {
                           failures.push(format!("listing {} ({err})", home.display()));
                        },
                     }
                  }
               },
               Err(err) if err.kind() != io::ErrorKind::NotFound => {
                  failures.push(format!("listing {} ({err})", home.display()));
               },
               Err(_) => {},
            }
         } else {
            failures.push(format!("deleting {} ({err})", home.display()));
         }
      }
      if failures.is_empty() {
         if deferred_image {
            alert(&format!(
               "Sunbird is uninstalled, except the launcher file currently running, which \
                Windows keeps until it exits. Delete {} after closing Sunbird.",
               home.display()
            ));
         } else {
            alert("Sunbird is uninstalled. Discord itself was not changed.");
         }
         Ok(())
      } else {
         misstep::bail!(
            "Sunbird couldn't finish uninstalling: {}. Quit Discord and open Sunbird again.",
            failures.join("; ")
         );
      }
   }

   #[cfg(test)]
   mod tests {
      #[test]
      fn quotes_windows_arguments_for_restart() {
         for (arg, quoted) in [
            ("", r#""""#),
            ("two words", r#""two words""#),
            (r"C:\a b\", r#""C:\a b\\""#),
            (r#"a\"b"#, r#""a\\\"b""#),
         ] {
            let mut command = Vec::new();
            super::append_quoted(&mut command, arg.as_ref());
            assert_eq!(String::from_utf16(&command).unwrap(), quoted);
         }
      }

      #[test]
      fn reads_the_loader_version() {
         let manifest = "{\n  \"loader\": \"2026.11.23.2353-b51d77c\",\n  \"plugins\": {}\n}";
         assert_eq!(
            super::loader_version(manifest),
            Some("2026.11.23.2353-b51d77c")
         );
         assert_eq!(super::loader_version("{}"), None);
      }

      #[test]
      fn reads_scoped_crcs() {
         const EXE: &str = "sunbird-windows-x86_64.exe";
         const DLL: &str = "phoenix-windows-x86_64.dll";
         let manifest = "{\n  \"loader\": \"1\",\n  \"loader_crcs\": {\n    \
                         \"phoenix-windows-x86_64.dll\": 169525743\n  },\n  \
                         \"launcher_crcs\": {\n    \"sunbird-linux.sh\": 7,\n    \
                         \"sunbird-windows-x86_64.exe\": 3735928559\n  },\n  \"plugins\": {}\n}";
         assert_eq!(super::scoped_crc(manifest, "launcher_crcs", EXE), Some(0xDEAD_BEEF));
         assert_eq!(super::scoped_crc(manifest, "loader_crcs", DLL), Some(169_525_743));
         assert_eq!(super::scoped_crc(manifest, "loader_crcs", EXE), None);
         assert_eq!(super::scoped_crc("{\"loader\": \"1\"}", "loader_crcs", DLL), None);
         assert_eq!(
            super::scoped_crc(
               "{\"loader_crcs\": {\"phoenix-windows-x86_64.dll\": 0}}",
               "loader_crcs",
               DLL
            ),
            None
         );
         assert_eq!(
            super::scoped_crc(
               "{\"phoenix-windows-x86_64.dll\": 5, \"loader_crcs\": {}}",
               "loader_crcs",
               DLL
            ),
            None
         );
      }

      #[test]
      fn describes_errors_for_people() {
         use misstep::ResultExt as _;

         fn download() -> misstep::Result<()> {
            Err(std::io::Error::other("HTTP 404")).context("fetching version.json")?;
            Ok(())
         }
         let err = download().context("Sunbird couldn't download its files.").unwrap_err();
         assert_eq!(
            super::describe(&err),
            "Sunbird couldn't download its files.\n\nDetails: fetching version.json: HTTP 404"
         );
         let bare: misstep::Report = std::io::Error::other("no context").into();
         assert_eq!(super::describe(&bare), "no context");
      }

      #[test]
      fn checks_a_downloaded_launcher() {
         // The standard CRC-32 check value.
         assert_eq!(crc32fast::hash(b"123456789"), 0xCBF4_3926);
         let exe = b"MZ\x90\0rest";
         let crc = crc32fast::hash(exe);
         assert!(super::is_launcher(exe, crc));
         assert!(!super::is_launcher(exe, crc ^ 1));
         assert!(!super::is_launcher(b"<html>", crc32fast::hash(b"<html>")));
      }

      #[test]
      fn replaces_a_file_through_old() {
         let dir = std::env::temp_dir().join(format!("sunbird-replace-{}", std::process::id()));
         let _ = std::fs::remove_dir_all(&dir);
         std::fs::create_dir_all(&dir).unwrap();
         let dest = dir.join("sunbird.exe");
         let fresh = dir.join("sunbird.exe.1.new");
         std::fs::write(&dest, "old").unwrap();
         std::fs::write(&fresh, "new").unwrap();
         super::replace(&dest, &fresh).unwrap();
         assert_eq!(std::fs::read_to_string(&dest).unwrap(), "new");
         assert!(!fresh.exists() && !dir.join("sunbird.exe.old").exists());
         // Without a fresh file it fails, and the current one goes back.
         assert!(super::replace(&dest, &fresh).is_err());
         assert_eq!(std::fs::read_to_string(&dest).unwrap(), "new");
         std::fs::remove_dir_all(&dir).unwrap();
      }

      #[test]
      fn reads_auto_update_from_launcher_conf() {
         assert!(super::auto_update_in(""));
         assert!(super::auto_update_in("onboarded=true\nauto_update=true\n"));
         assert!(!super::auto_update_in(
            "onboarded=true\nauto_start=true\nauto_update=false\n"
         ));
         assert!(!super::auto_update_in("auto_update = false\r\n"));
         assert!(super::auto_update_in("auto_update=false\nauto_update=true\n"));
         assert!(!super::auto_update_in("auto_update=true\nauto_update=false\n"));
         assert!(!super::auto_update_in("auto_update=false\nauto_update=bogus\n"));
      }

      #[test]
      fn reads_and_saves_the_channel() {
         use super::Channel;

         assert_eq!(Channel::from_conf(""), Channel::Stable);
         assert_eq!(
            Channel::from_conf("auto_update=true\r\nchannel = prerelease\r\n"),
            Channel::Prerelease
         );
         assert_eq!(Channel::from_conf("channel=nightly\n"), Channel::Stable);
         assert_eq!(
            super::with_channel("onboarded=true\nchannel=stable\n", Channel::Prerelease),
            "onboarded=true\nchannel=prerelease\n"
         );
         assert_eq!(Channel::Stable.base("https://a.test"), "https://a.test");
         assert_eq!(
            Channel::Prerelease.base("https://a.test"),
            "https://a.test/prerelease"
         );
         assert_eq!(Channel::parse(" PRERELEASE "), Some(Channel::Prerelease));
         assert_eq!(
            Channel::of_version("2026.12.07.1200-abc1234-pre.3"),
            Some(Channel::Prerelease)
         );
         assert_eq!(
            Channel::of_version("2026.12.07.1200-abc1234"),
            Some(Channel::Stable)
         );
         assert_eq!(Channel::of_version(""), None);
         assert_eq!(Channel::of_version("garbage"), None);
      }

      #[test]
      fn parses_launch_flags_in_any_order() {
         let parse = |list: &[&str]| {
            super::parse_launch_args(
               list.iter()
                  .map(std::ffi::OsString::from)
                  .collect::<Vec<_>>()
                  .into_iter(),
            )
         };
         let given = parse(&["--channel", "prerelease", "--wait-pid", "4242", "--no-runtime"])
            .unwrap();
         assert_eq!(given.channel, Some(super::Channel::Prerelease));
         assert_eq!(given.wait_pid, Some(4242));
         assert!(given.no_runtime);
         let given = parse(&["--wait-pid", "4242", "--channel", "stable"]).unwrap();
         assert_eq!(given.channel, Some(super::Channel::Stable));
         assert_eq!(given.wait_pid, Some(4242));
         let given = parse(&["--", "--channel", "x"]).unwrap();
         assert_eq!(given.channel, None);
         assert_eq!(given.discord.len(), 2);
         assert_eq!(given.discord[0], "--channel");
         assert!(parse(&["--channel", "beta"]).is_err());
         assert!(parse(&["--channel"]).is_err());
         assert!(parse(&["--wait-pid", "nope"]).is_err());
         assert!(parse(&["--wait-pid"]).is_err());
         assert!(parse(&["--uninstall", "--wait-pid", "4242"]).is_err());
         assert!(parse(&["--channel", "prerelease", "--uninstall"]).is_err());
         let dll = std::env::temp_dir()
            .join(format!("sunbird-parse-{}.dll", std::process::id()));
         std::fs::write(&dll, "").unwrap();
         let given = parse(&[dll.to_str().unwrap(), "--no-runtime"]).unwrap();
         assert_eq!(given.dll, Some(dll.clone()));
         assert!(given.no_runtime);
         let missing = dll.with_file_name(format!("sunbird-missing-{}.dll", std::process::id()));
         let given = parse(&[missing.to_str().unwrap()]).unwrap();
         assert_eq!(given.dll, Some(missing));
         assert_eq!(given.discord.len(), 0);
         std::fs::remove_file(&dll).unwrap();
      }

      #[test]
      fn waits_for_a_process_to_exit() {
         let started = std::time::Instant::now();
         super::wait_for_exit(u32::MAX, std::time::Duration::from_secs(15)).unwrap();
         assert!(started.elapsed() < std::time::Duration::from_secs(1));
         let mut child = std::process::Command::new("cmd")
            .args(["/c", "ping -n 2 127.0.0.1 >nul"])
            .spawn()
            .unwrap();
         super::wait_for_exit(child.id(), std::time::Duration::from_secs(15)).unwrap();
         assert!(child.try_wait().unwrap().is_some());
      }

      #[test]
      fn allows_https_or_localhost_sites() {
         for ok in [
            "https://assets.sunbird.tools",
            "http://127.0.0.1:8765",
            "http://localhost",
            "http://localhost/x",
         ] {
            assert!(super::site_allowed(ok), "{ok}");
         }
         for bad in [
            "http://assets.sunbird.tools",
            "http://localhost.evil.com",
            "http://127.0.0.1.evil.com",
            "ftp://x",
         ] {
            assert!(!super::site_allowed(bad), "{bad}");
         }
      }
   }
}
