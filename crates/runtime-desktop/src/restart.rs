use std::{
   ffi::{
      OsStr,
      OsString,
      c_void,
   },
   os::windows::ffi::{
      OsStrExt as _,
      OsStringExt as _,
   },
   path::PathBuf,
   ptr::{
      NonNull,
      null_mut,
   },
   sync::atomic::{
      AtomicPtr,
      Ordering,
   },
};

use phoenix_hook::{
   Inline,
   image::Image,
};
use phoenix_sigs::locate::{
   WINDOWS_RESTART_SCRIPT,
   windows_restart_script,
};

/// GPUI's restart script, relaunching through the launcher that started this
/// Discord so Sunbird loads again. Without one it restarts Discord as GPUI
/// would.
const RESTART_SCRIPT: &str = r#"$p = $env:ZED_RESTART_PID
$e = $env:ZED_RESTART_EXECUTABLE
$a = $env:ZED_RESTART_ARGUMENTS
foreach ($name in 'PID','EXECUTABLE','ARGUMENTS') { Remove-Item "Env:ZED_RESTART_$name" -ErrorAction SilentlyContinue }
$l = $env:SUNBIRD_RESTART_EXE
if ($l -and (Test-Path -LiteralPath $l -PathType Leaf)) { $e = $l; $a = "$env:SUNBIRD_RESTART_ARGS $a" }
$log = Join-Path $env:LOCALAPPDATA 'Sunbird\restart-error.log'
function L($m) { try { Add-Content $log "$(Get-Date -Format o) $m" } catch {} }
$o = $null; try { $o = [Diagnostics.Process]::GetProcessById([int]$p) } catch {}
$x = $true; if ($o) { try { $x = $o.WaitForExit(300000) } catch { $x = $false } finally { $o.Dispose() } }
if (-not $x) { L 'exit timeout'; exit 1 }
$opts = @{}; if ($a) { $opts.ArgumentList = $a }
try { Start-Process -FilePath $e @opts } catch { L $_.Exception.Message; exit 1 }
"#;

/// Build 2498's Ctrl+R starts `Discord.exe --phoenix-relaunch <pid>`, which
/// waits for this process and starts Discord without Sunbird.
const RELAUNCH_FLAG: &[u8] = b"--phoenix-relaunch";
const MAX_COMMAND_UNITS: usize = 32_767;

type CreateProcessW = unsafe extern "system" fn(
   app: *const u16,
   command: *mut u16,
   process_attrs: *mut c_void,
   thread_attrs: *mut c_void,
   inherit: i32,
   flags: u32,
   env: *mut c_void,
   dir: *const u16,
   startup: *mut c_void,
   info: *mut c_void,
) -> i32;

static CREATE_PROCESS: AtomicPtr<c_void> = AtomicPtr::new(null_mut());

#[link(name = "kernel32")]
unsafe extern "system" {
   fn GetModuleHandleW(name: *const u16) -> *mut c_void;
   fn GetProcAddress(module: *mut c_void, name: *const u8) -> *mut c_void;
}

pub fn install(image: &Image<'static>) {
   redirect_script(image);
   hook_relaunch();
}

fn redirect_script(image: &Image<'static>) {
   let addr = match crate::located::get("locate::windows_restart_script", || {
      windows_restart_script(image)
   }) {
      Ok(addr) => addr,
      Err(err) => {
         log::warn!("could not redirect Discord restart: {err}");
         return;
      },
   };
   const {
      assert!(RESTART_SCRIPT.len() <= WINDOWS_RESTART_SCRIPT.len());
   }
   // GPUI passes the script as a Rust string slice, so keep its original
   // length.
   let mut script = [b' '; WINDOWS_RESTART_SCRIPT.len()];
   script[..RESTART_SCRIPT.len()].copy_from_slice(RESTART_SCRIPT.as_bytes());
   // SAFETY: the locator matched the script and Discord has yet to start.
   if let Err(err) = unsafe { image.write_code(addr, &script) } {
      log::warn!("could not redirect Discord restart: {err}");
   }
}

fn hook_relaunch() {
   let kernelbase = wide(OsStr::new("kernelbase.dll"));
   // SAFETY: a NUL-terminated name; kernelbase is loaded in every process.
   let module = unsafe { GetModuleHandleW(kernelbase.as_ptr()) };
   // SAFETY: a live module and a NUL-terminated name.
   let target = NonNull::new(unsafe { GetProcAddress(module, c"CreateProcessW".as_ptr().cast()) });
   let detour = NonNull::new((create_process_detour as *const ()).cast_mut().cast());
   let (Some(target), Some(detour)) = (target, detour) else {
      log::warn!("could not redirect Discord relaunch: no CreateProcessW in kernelbase");
      return;
   };
   // SAFETY: before Discord's threads run; the detour has CreateProcessW's
   // signature and reads the original from the slot sunhook fills first.
   if let Err(err) = unsafe { Inline::attach_into(target, detour, &CREATE_PROCESS) } {
      log::warn!("could not redirect Discord relaunch: {err}");
   }
}

unsafe extern "system" fn create_process_detour(
   app: *const u16,
   command: *mut u16,
   process_attrs: *mut c_void,
   thread_attrs: *mut c_void,
   inherit: i32,
   flags: u32,
   env: *mut c_void,
   dir: *const u16,
   startup: *mut c_void,
   info: *mut c_void,
) -> i32 {
   // SAFETY: sunhook stores the original before the jump goes in.
   let original = unsafe {
      std::mem::transmute::<*mut c_void, CreateProcessW>(CREATE_PROCESS.load(Ordering::Acquire))
   };
   // SAFETY: CreateProcessW takes NUL-terminated strings or nulls.
   let mut relaunch = unsafe { relaunch_suffix(command, app) }.and_then(|trailing| {
      relaunch_command(&trailing)
   });
   let (app, command) = match &mut relaunch {
      Some((launcher, line)) => (launcher.as_ptr(), line.as_mut_ptr()),
      None => (app, command),
   };
   // SAFETY: the caller's arguments, or the NUL-terminated relaunch strings
   // `relaunch` keeps alive across the call.
   unsafe {
      original(
         app,
         command,
         process_attrs,
         thread_attrs,
         inherit,
         flags,
         env,
         dir,
         startup,
         info,
      )
   }
}

/// # Safety
///
/// Both pointers are null or NUL-terminated.
unsafe fn bounded_units(text: *const u16) -> Vec<u16> {
   if text.is_null() {
      return Vec::new();
   }
   let mut len = 0;
   // SAFETY: NUL-terminated per the caller, and the scan stops at the cap.
   while len < MAX_COMMAND_UNITS && unsafe { *text.add(len) } != 0 {
      len += 1;
   }
   // SAFETY: `len` units were just read.
   unsafe { std::slice::from_raw_parts(text, len) }.to_vec()
}

fn tokenize(units: &[u16]) -> Vec<Vec<u16>> {
   const QUOTE: u16 = b'"' as u16;
   const SLASH: u16 = b'\\' as u16;
   let mut tokens = Vec::new();
   let mut token = Vec::new();
   let mut in_quotes = false;
   let mut started = false;
   let mut at = 0;
   while at < units.len() {
      let unit = units[at];
      if unit == SLASH {
         let mut slashes = 0;
         while at < units.len() && units[at] == SLASH {
            slashes += 1;
            at += 1;
         }
         if units.get(at) == Some(&QUOTE) {
            token.extend(std::iter::repeat_n(SLASH, slashes / 2));
            if slashes % 2 == 1 {
               token.push(QUOTE);
            } else {
               in_quotes = !in_quotes;
            }
            at += 1;
         } else {
            token.extend(std::iter::repeat_n(SLASH, slashes));
         }
         started = true;
      } else if unit == QUOTE {
         in_quotes = !in_quotes;
         started = true;
         at += 1;
      } else if !in_quotes && (unit == u16::from(b' ') || unit == u16::from(b'\t')) {
         if started {
            tokens.push(std::mem::take(&mut token));
            started = false;
         }
         at += 1;
      } else {
         token.push(unit);
         started = true;
         at += 1;
      }
   }
   if started {
      tokens.push(token);
   }
   tokens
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

/// # Safety
///
/// Both pointers are null or NUL-terminated.
unsafe fn relaunch_suffix(command: *const u16, app: *const u16) -> Option<Vec<OsString>> {
   // SAFETY: forwarded from the caller.
   let units = unsafe { bounded_units(command) };
   if units.is_empty() && command.is_null() {
      // SAFETY: forwarded from the caller.
      let app_units = unsafe { bounded_units(app) };
      let launcher = b"sunbird.exe";
      let lower = |unit: u16| if (65..=90).contains(&unit) { unit + 32 } else { unit };
      let named = app_units.len() >= launcher.len()
         && app_units[app_units.len() - launcher.len()..]
            .iter()
            .zip(launcher)
            .all(|(&unit, &byte)| lower(unit) == lower(u16::from(byte)));
      return named.then(Vec::new);
   }
   let tokens = tokenize(&units);
   let flag = tokens.iter().position(|token| {
      token.len() == RELAUNCH_FLAG.len()
         && token
            .iter()
            .zip(RELAUNCH_FLAG)
            .all(|(&unit, &byte)| unit == u16::from(byte))
   })?;
   let after = &tokens[flag + 1..];
   let after = match after.first() {
      Some(pid)
         if !pid.is_empty()
            && pid.iter().all(|unit| (48..=57).contains(unit)) =>
      {
         &after[1..]
      },
      _ => after,
   };
   Some(
      after
         .iter()
         .map(|token| OsString::from_wide(token))
         .collect(),
   )
}

/// The launcher and its command line, waiting for this process to exit,
/// both NUL-terminated.
fn relaunch_command(trailing: &[OsString]) -> Option<(Vec<u16>, Vec<u16>)> {
   let started = std::env::var_os("SUNBIRD_RESTART_EXE")
      .map(PathBuf::from)
      .filter(|path| path.is_file());
   let Some(launcher) = started.or_else(phoenix_ui_desktop::launcher) else {
      log::warn!("Discord relaunch: no Sunbird launcher, Discord restarts without it");
      return None;
   };
   let mut line = Vec::new();
   append_quoted(&mut line, launcher.as_os_str());
   for unit in format!(" --wait-pid {} ", std::process::id()).encode_utf16() {
      line.push(unit);
   }
   line.extend(std::env::var_os("SUNBIRD_RESTART_ARGS").unwrap_or_default().encode_wide());
   for arg in trailing {
      line.push(u16::from(b' '));
      append_quoted(&mut line, arg);
   }
   line.push(0);
   log::info!("Discord relaunch goes through {}", launcher.display());
   Some((wide(launcher.as_os_str()), line))
}

fn wide(text: &OsStr) -> Vec<u16> {
   text.encode_wide().chain([0]).collect()
}
