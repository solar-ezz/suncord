//! Routes Phoenix's `AppKit` web links to the chosen macOS browser.

use std::{
   ffi::{
      CStr,
      c_void,
   },
   sync::{
      Mutex,
      OnceLock,
      PoisonError,
   },
};

use block2::RcBlock;

use super::{
   Id,
   Sel,
   class,
   ns_string,
   objc_msgSend,
   on_main,
   sel,
   send,
   send_cstr,
   send_id,
   send_index,
   send_usize,
};

msg_send!(send_id_bool(arg: Id) -> bool);
msg_send!(send_open(urls: Id, application: Id, config: Id, completion: *const c_void) -> ());

type OpenUrl = unsafe extern "C" fn(Id, Sel, Id) -> bool;

unsafe extern "C" {
   fn class_getInstanceMethod(class: Id, selector: Sel) -> Id;
   fn method_getImplementation(method: Id) -> Option<OpenUrl>;
   fn method_setImplementation(method: Id, implementation: OpenUrl) -> Option<OpenUrl>;
}

static INSTALL: Mutex<()> = Mutex::new(());
static ORIGINAL: OnceLock<OpenUrl> = OnceLock::new();
static PREFERRED: Mutex<Option<String>> = Mutex::new(None);

pub struct Browser {
   pub id:   String,
   pub name: String,
}

pub fn install() -> Result<(), &'static str> {
   let _install = INSTALL.lock().unwrap_or_else(PoisonError::into_inner);
   if ORIGINAL.get().is_none() {
      // SAFETY: NSWorkspace's openURL: has the OpenUrl ABI on macOS arm64.
      let original = unsafe {
         let method = class_getInstanceMethod(class(c"NSWorkspace"), sel(c"openURL:"));
         if method.is_null() || method_getImplementation(method).is_none() {
            return Err("NSWorkspace openURL: is unavailable");
         }
         method_setImplementation(method, open_url)
            .ok_or("could not replace NSWorkspace openURL:")?
      };
      let _ = ORIGINAL.set(original);
   }
   Ok(())
}

pub(crate) fn open_preferred(target: &str) -> bool {
   if !web_url(target) {
      return false;
   }
   let Some(browser) = preferred() else {
      return false;
   };
   let target = target.to_owned();
   on_main(move || open_in_browser(&browser, target));
   true
}

pub fn preferred() -> Option<String> {
   PREFERRED
      .lock()
      .unwrap_or_else(PoisonError::into_inner)
      .clone()
}

pub fn set_preferred(id: Option<String>) {
   *PREFERRED.lock().unwrap_or_else(PoisonError::into_inner) = id;
}

/// Lists web handlers that also claim HTML. Call on the `AppKit` main thread.
#[must_use]
pub fn installed() -> Vec<Browser> {
   // SAFETY: the settings click runs on the main thread in its autorelease pool.
   unsafe {
      let workspace = send(class(c"NSWorkspace"), sel(c"sharedWorkspace"));
      let (http, https) = web_handlers(workspace);
      let mut browsers = Vec::<Browser>::new();
      for index in 0..send_usize(https, sel(c"count")) {
         let url = send_index(https, sel(c"objectAtIndex:"), index);
         if !send_id_bool(http, sel(c"containsObject:"), url) {
            continue;
         }
         let bundle = send_id(class(c"NSBundle"), sel(c"bundleWithURL:"), url);
         if !claims_html(bundle) {
            continue;
         }
         let Some(id) = string(send(bundle, sel(c"bundleIdentifier"))) else {
            continue;
         };
         if browsers.iter().any(|browser| browser.id == id) {
            continue;
         }
         let path = send(url, sel(c"path"));
         let manager = send(class(c"NSFileManager"), sel(c"defaultManager"));
         let name = string(send_id(manager, sel(c"displayNameAtPath:"), path))
            .unwrap_or_else(|| id.clone());
         browsers.push(Browser { id, name });
      }
      browsers.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)));
      browsers
   }
}

/// The workspace is live on the main queue inside an autorelease pool.
unsafe fn web_handlers(workspace: Id) -> (Id, Id) {
   // SAFETY: Workspace consumes each probe URL during the lookup.
   unsafe {
      let handlers = sel(c"URLsForApplicationsToOpenURL:");
      (
         send_id(workspace, handlers, ns_url("http://example.com")),
         send_id(workspace, handlers, ns_url("https://example.com")),
      )
   }
}

/// The bundle is a live `NSBundle` or nil and the caller has an autorelease
/// pool.
unsafe fn claims_html(bundle: Id) -> bool {
   // SAFETY: Validate plist containers before sending array or dictionary methods.
   unsafe {
      let documents = send_id(
         bundle,
         sel(c"objectForInfoDictionaryKey:"),
         ns_string("CFBundleDocumentTypes"),
      );
      let array = class(c"NSArray");
      let kind = sel(c"isKindOfClass:");
      if !send_id_bool(documents, kind, array) {
         return false;
      }
      let dictionary = class(c"NSDictionary");
      let key = sel(c"objectForKey:");
      let rank_key = ns_string("LSHandlerRank");
      let type_key = ns_string("LSItemContentTypes");
      let extension_key = ns_string("CFBundleTypeExtensions");
      let contains = sel(c"containsObject:");
      let equal = sel(c"isEqual:");
      let owner = ns_string("Owner");
      let default = ns_string("Default");
      let html_type = ns_string("public.html");
      let html_extension = ns_string("html");
      (0..send_usize(documents, sel(c"count"))).any(|index| {
         let entry = send_index(documents, sel(c"objectAtIndex:"), index);
         if !send_id_bool(entry, kind, dictionary) {
            return false;
         }
         // Alternate HTML viewers include editors and link routers.
         let rank = send_id(entry, key, rank_key);
         if !rank.is_null()
            && !send_id_bool(rank, equal, default)
            && !send_id_bool(rank, equal, owner)
         {
            return false;
         }
         let types = send_id(entry, key, type_key);
         if send_id_bool(types, kind, array) && send_id_bool(types, contains, html_type) {
            return true;
         }
         let extensions = send_id(entry, key, extension_key);
         send_id_bool(extensions, kind, array) && send_id_bool(extensions, contains, html_extension)
      })
   }
}

/// The string must be an `NSString` or nil, alive for the duration of this
/// call.
unsafe fn string(value: Id) -> Option<String> {
   // SAFETY: NSString owns the NUL-terminated UTF-8 bytes until this call returns.
   unsafe {
      let ptr = send_cstr(value, sel(c"UTF8String"));
      if ptr.is_null() {
         return None;
      }
      CStr::from_ptr(ptr).to_str().ok().map(str::to_owned)
   }
}

unsafe extern "C" fn open_url(workspace: Id, selector: Sel, url: Id) -> bool {
   if let Some(browser) = preferred() {
      // SAFETY: AppKit passes an NSURL to openURL:. We copy its string before
      // handing the open off to the worker.
      let target = unsafe { string(send(url, sel(c"absoluteString"))) };
      if let Some(target) = target.filter(|value| web_url(value)) {
         on_main(move || open_in_browser(&browser, target));
         return true;
      }
   }
   // SAFETY: the IMP is AppKit's previous implementation of this method.
   // Waiting also covers calls arriving while install is publishing the IMP.
   unsafe { ORIGINAL.wait()(workspace, selector, url) }
}

fn web_url(url: &str) -> bool {
   url.split_once(':').is_some_and(|(scheme, _)| {
      scheme.eq_ignore_ascii_case("https") || scheme.eq_ignore_ascii_case("http")
   })
}

/// Runs on the main queue, inside `AppKit`'s autorelease pool.
fn open_in_browser(browser: &str, target: String) {
   // SAFETY: The Objective-C objects are local to the main queue. AppKit
   // copies its completion block before returning.
   unsafe {
      let workspace = send(class(c"NSWorkspace"), sel(c"sharedWorkspace"));
      let url = ns_url(&target);
      if url.is_null() {
         return;
      }
      let app = send_id(
         workspace,
         sel(c"URLForApplicationWithBundleIdentifier:"),
         ns_string(browser),
      );
      if app.is_null() {
         open_default(workspace, url);
         return;
      }
      // A saved choice can stop qualifying after an update or reinstall.
      let (http, https) = web_handlers(workspace);
      let contains = sel(c"containsObject:");
      let bundle = send_id(class(c"NSBundle"), sel(c"bundleWithURL:"), app);
      if !send_id_bool(http, contains, app)
         || !send_id_bool(https, contains, app)
         || !claims_html(bundle)
      {
         open_default(workspace, url);
         return;
      }

      let urls = send_id(class(c"NSArray"), sel(c"arrayWithObject:"), url);
      let config = send(
         class(c"NSWorkspaceOpenConfiguration"),
         sel(c"configuration"),
      );
      let completion = RcBlock::new(move |_: Id, error: Id| {
         if !error.is_null() {
            let target = target.clone();
            on_main(move || {
               fallback(&target);
            });
         }
      });
      send_open(
         workspace,
         sel(c"openURLs:withApplicationAtURL:configuration:completionHandler:"),
         urls,
         app,
         config,
         RcBlock::as_ptr(&completion).cast(),
      );
   }
}

fn fallback(target: &str) {
   // SAFETY: The fallback runs on the main queue and creates its own NSURL.
   unsafe {
      let workspace = send(class(c"NSWorkspace"), sel(c"sharedWorkspace"));
      open_default(workspace, ns_url(target));
   }
}

/// Call on the main queue within an autorelease pool.
unsafe fn ns_url(target: &str) -> Id {
   // SAFETY: The string lives for the NSURL constructor call.
   unsafe { send_id(class(c"NSURL"), sel(c"URLWithString:"), ns_string(target)) }
}

/// The workspace and URL must be live `AppKit` objects.
unsafe fn open_default(workspace: Id, url: Id) {
   // SAFETY: Use the saved IMP directly so fallback does not re-enter the hook.
   if !unsafe { ORIGINAL.wait()(workspace, sel(c"openURL:"), url) } {
      log::warn!("external browser: the system handler could not open the link");
   }
}
