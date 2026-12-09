//! Guards unstable AMD Polaris GPUs and non-HAGS Windows sessions against
//! hardware video encode hangs and `D3DKMT` Realtime GPU starvation.
//!
//! On AMD Radeon RX 400/500 (Polaris, e.g. RX 580 `1002:67df`), Discord's
//! `amd-dx11` (AMF) and `wmf-dx11`/`wmf-gpu` encoders share a single VCE instance
//! that can wedge under screen-share + preview/Clips contention, while
//! `D3DKMTSetProcessSchedulingPriorityClass(..., Realtime)` starves DWM on
//! non-HAGS systems and can trigger hard freezes or `Kernel-Power 41` resets.

use std::{
   ffi::c_void,
   ptr::{
      self,
      NonNull,
   },
   sync::{
      OnceLock,
      atomic::{
         AtomicPtr,
         Ordering,
      },
   },
};

use phoenix_hook::{
   Inline,
   image::Image,
};

use crate::{
   located::LazyIndex,
   os::{
      DesktopOs as _,
      Os,
   },
};

const PCI_VENDOR_AMD: u32 = 0x1002;
const POLARIS_DEVICE_IDS: &[u32] = &[0x67DF, 0x67EF, 0x67FF, 0x6FDF, 0x699F, 0x6987];

/// `D3DKMT_SCHEDULINGPRIORITYCLASS` values validated in Discord's `gpu_boost`
/// query path (`0..=5`, with `2 = Normal`, `3 = AboveNormal`, `4 = High`,
/// `5 = Realtime`).
const D3DKMT_PRIORITY_NORMAL: u32 = 2;

const ENV_FORCE_SW_VIDEO: &str = "SUNBIRD_FORCE_SW_VIDEO";
const ENV_ALLOW_HW_VIDEO: &str = "SUNBIRD_ALLOW_HW_VIDEO";
const ENV_ALLOW_GPU_BOOST: &str = "SUNBIRD_ALLOW_GPU_BOOST";

const HKEY_LOCAL_MACHINE: isize = -2_147_483_646;
const RRF_RT_REG_DWORD: u32 = 0x0000_0010;
const D3D_OK: i32 = 0;

type CreateDxgiFactory1Fn =
   unsafe extern "system" fn(riid: *const Guid, factory: *mut *mut c_void) -> i32;
type FactoryEnumAdapters1Fn =
   unsafe extern "system" fn(this: *mut c_void, index: u32, adapter: *mut *mut c_void) -> i32;
type AdapterGetDesc1Fn =
   unsafe extern "system" fn(this: *mut c_void, desc: *mut DxgiAdapterDesc1) -> i32;
type UnknownReleaseFn = unsafe extern "system" fn(this: *mut c_void) -> u32;

type BackendSupportsVendorFn = unsafe extern "C" fn(u8, u32) -> bool;
type SetProcessGpuPrioFn = unsafe extern "system" fn(*mut c_void, u32) -> i32;
/// `CreateProcessW`, ten arguments on Win64.
type CreateProcessWFn = unsafe extern "system" fn(
   app: *const u16,
   command: *mut u16,
   process_attributes: *mut c_void,
   thread_attributes: *mut c_void,
   inherit_handles: i32,
   creation_flags: u32,
   environment: *mut c_void,
   current_directory: *const u16,
   startup_info: *mut c_void,
   process_information: *mut c_void,
) -> i32;

#[repr(C)]
struct Guid {
   data1: u32,
   data2: u16,
   data3: u16,
   data4: [u8; 8],
}

static IID_IDXGIFACTORY1: Guid = Guid {
   data1: 0x770a_ae78,
   data2: 0xf26f,
   data3: 0x4dba,
   data4: [0xa8, 0x29, 0x25, 0x3c, 0x83, 0xd1, 0xb3, 0x87],
};

#[repr(C)]
struct DxgiAdapterDesc1 {
   description:           [u16; 128],
   vendor_id:             u32,
   device_id:             u32,
   sub_sys_id:            u32,
   revision:              u32,
   dedicated_video_mem:   usize,
   dedicated_system_mem:  usize,
   shared_system_mem:     usize,
   adapter_luid:          [u32; 2],
   flags:                 u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct AdapterInfo {
   vendor_id:   u32,
   device_id:   u32,
   description: String,
}

#[derive(Clone, Debug)]
struct Policy {
   force_sw_video: bool,
   clamp_gpu_prio: bool,
   hags_enabled:   bool,
   adapters:       Vec<AdapterInfo>,
}

static POLICY: OnceLock<Policy> = OnceLock::new();
static ORIG_ENCODE_VENDOR: AtomicPtr<c_void> = AtomicPtr::new(ptr::null_mut());
static ORIG_SET_PRIO: AtomicPtr<c_void> = AtomicPtr::new(ptr::null_mut());
static ORIG_CREATE_PROCESS: AtomicPtr<c_void> = AtomicPtr::new(ptr::null_mut());
static LOGGED_ENCODE_SUPPRESS: OnceLock<()> = OnceLock::new();
static LOGGED_PRIO_CLAMP: OnceLock<()> = OnceLock::new();
static LOGGED_PROBE_BLOCK: OnceLock<()> = OnceLock::new();

/// The helper that probes encoders in its own process; its answer brings the
/// AMD hardware encoders back after this process already read the CPU-only
/// cache.
const PROBE_EXE: &str = "video-codec-probe";

#[link(name = "kernel32")]
unsafe extern "system" {
   fn GetModuleHandleW(name: *const u16) -> *mut c_void;
   fn LoadLibraryW(name: *const u16) -> *mut c_void;
   fn FreeLibrary(module: *mut c_void) -> i32;
   fn GetProcAddress(module: *mut c_void, name: *const i8) -> *mut c_void;
   fn SetLastError(code: u32);
   #[cfg(test)]
   fn GetCurrentProcess() -> *mut c_void;
}

#[link(name = "advapi32")]
unsafe extern "system" {
   fn RegGetValueW(
      key: isize,
      sub_key: *const u16,
      value: *const u16,
      flags: u32,
      kind: *mut u32,
      data: *mut c_void,
      data_len: *mut u32,
   ) -> i32;
}

fn wide_z(s: &str) -> Vec<u16> {
   s.encode_utf16().chain(std::iter::once(0)).collect()
}

const fn is_polaris_device(vendor_id: u32, device_id: u32) -> bool {
   if vendor_id != PCI_VENDOR_AMD {
      return false;
   }
   let mut i = 0;
   while i < POLARIS_DEVICE_IDS.len() {
      if POLARIS_DEVICE_IDS[i] == device_id {
         return true;
      }
      i += 1;
   }
   false
}

fn env_truthy(name: &str) -> bool {
   std::env::var(name)
      .is_ok_and(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes" | "YES"))
}

fn should_force_sw_video(
   adapters: &[AdapterInfo],
   force_sw_env: bool,
   allow_hw_env: bool,
) -> bool {
   if force_sw_env {
      return true;
   }
   if allow_hw_env {
      return false;
   }
   adapters
      .iter()
      .any(|a| is_polaris_device(a.vendor_id, a.device_id))
}

const fn should_clamp_gpu_prio(
   hags_enabled: bool,
   force_sw_video: bool,
   allow_boost_env: bool,
) -> bool {
   !allow_boost_env && (!hags_enabled || force_sw_video)
}

fn read_hags_enabled() -> bool {
   let subkey = wide_z("SYSTEM\\CurrentControlSet\\Control\\GraphicsDrivers");
   let value = wide_z("HwSchMode");
   let mut mode: u32 = 0;
   let mut len = u32::try_from(size_of::<u32>()).unwrap_or(4);
   // SAFETY: `subkey` and `value` are NUL-terminated UTF-16 strings; `mode`
   // holds one `u32` matching `len`.
   let status = unsafe {
      RegGetValueW(
         HKEY_LOCAL_MACHINE,
         subkey.as_ptr(),
         value.as_ptr(),
         RRF_RT_REG_DWORD,
         ptr::null_mut(),
         (&raw mut mode).cast(),
         &raw mut len,
      )
   };
   status == 0 && mode == 2
}

/// SAFETY: `obj` is a valid COM interface pointer whose vtable slot `slot` is
/// populated.
unsafe fn vtable_entry<F: Copy>(obj: *mut c_void, slot: usize) -> F {
   // SAFETY: caller guarantees `obj` points to a valid COM object whose first
   // pointer word is its vtable.
   unsafe {
      let vtable = *obj.cast::<*const usize>();
      let entry = *vtable.add(slot);
      std::mem::transmute_copy(&entry)
   }
}

/// SAFETY: `obj` is a valid `IUnknown*` returned from a DXGI call.
unsafe fn release_com(obj: *mut c_void) {
   if obj.is_null() {
      return;
   }
   // SAFETY: slot 2 of `IUnknown` is `Release`.
   let release: UnknownReleaseFn = unsafe { vtable_entry(obj, 2) };
   // SAFETY: `obj` is non-null and live.
   unsafe {
      release(obj);
   }
}

fn probe_adapters() -> Vec<AdapterInfo> {
   let dll = wide_z("dxgi.dll");
   // SAFETY: NUL-terminated UTF-16 DLL name.
   let module = unsafe { LoadLibraryW(dll.as_ptr()) };
   if module.is_null() {
      return Vec::new();
   }
   // SAFETY: static NUL-terminated symbol name.
   let proc = unsafe { GetProcAddress(module, c"CreateDXGIFactory1".as_ptr()) };
   if proc.is_null() {
      // SAFETY: `module` came from `LoadLibraryW`.
      unsafe {
         FreeLibrary(module);
      }
      return Vec::new();
   }
   // SAFETY: `proc` is `CreateDXGIFactory1` exported by `dxgi.dll`.
   let create: CreateDxgiFactory1Fn = unsafe { std::mem::transmute(proc) };

   let mut factory: *mut c_void = ptr::null_mut();
   // SAFETY: standard COM factory creation into local pointer.
   if unsafe { create(&raw const IID_IDXGIFACTORY1, &raw mut factory) } != D3D_OK || factory.is_null()
   {
      // SAFETY: `module` came from `LoadLibraryW`.
      unsafe {
         FreeLibrary(module);
      }
      return Vec::new();
   }

   let mut out = Vec::new();
   // SAFETY: slot 12 on `IDXGIFactory1` is `EnumAdapters1`.
   let enum_adapters1: FactoryEnumAdapters1Fn = unsafe { vtable_entry(factory, 12) };
   for index in 0..16 {
      let mut adapter: *mut c_void = ptr::null_mut();
      // SAFETY: `factory` is valid and `adapter` receives a new ref on `D3D_OK`.
      if unsafe { enum_adapters1(factory, index, &raw mut adapter) } != D3D_OK || adapter.is_null() {
         break;
      }
      // SAFETY: `DxgiAdapterDesc1` is plain zero-initializable POD.
      let mut desc: DxgiAdapterDesc1 = unsafe { std::mem::zeroed() };
      // SAFETY: slot 10 on `IDXGIAdapter1` is `GetDesc1`.
      let get_desc1: AdapterGetDesc1Fn = unsafe { vtable_entry(adapter, 10) };
      // SAFETY: `adapter` and `desc` are valid.
      if unsafe { get_desc1(adapter, &raw mut desc) } == D3D_OK {
         let end = desc
            .description
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(desc.description.len());
         out.push(AdapterInfo {
            vendor_id:   desc.vendor_id,
            device_id:   desc.device_id,
            description: String::from_utf16_lossy(&desc.description[..end]),
         });
      }
      // SAFETY: balanced release for `EnumAdapters1`.
      unsafe {
         release_com(adapter);
      }
   }

   // SAFETY: balanced release for `CreateDXGIFactory1`.
   unsafe {
      release_com(factory);
      FreeLibrary(module);
   }
   out
}

fn policy() -> &'static Policy {
   POLICY.get_or_init(|| {
      let adapters = probe_adapters();
      let hags_enabled = read_hags_enabled();
      let force_sw_video = should_force_sw_video(
         &adapters,
         env_truthy(ENV_FORCE_SW_VIDEO),
         env_truthy(ENV_ALLOW_HW_VIDEO),
      );
      let clamp_gpu_prio =
         should_clamp_gpu_prio(hags_enabled, force_sw_video, env_truthy(ENV_ALLOW_GPU_BOOST));
      let summary = if adapters.is_empty() {
         "none".to_owned()
      } else {
         adapters
            .iter()
            .map(|a| format!("{} ({:04x}:{:04x})", a.description, a.vendor_id, a.device_id))
            .collect::<Vec<_>>()
            .join(", ")
      };
      log::info!(
         "gpu guard: adapters=[{summary}] hags={hags_enabled} force_sw_video={force_sw_video} \
          clamp_gpu_prio={clamp_gpu_prio}"
      );
      Policy {
         force_sw_video,
         clamp_gpu_prio,
         hags_enabled,
         adapters,
      }
   })
}

/// Whether hardware video codecs should fall back to the CPU on this adapter
/// configuration, which the caps guard uses to drop the hardware encoders.
#[must_use]
pub fn force_software_video() -> bool {
   policy().force_sw_video
}

/// Installs the GPU priority clamp and AMD Polaris hardware-encoder guard
/// before Discord's media engine initializes.
pub fn install(image: &Image<'static>, ix: &LazyIndex<'_>) {
   let pol = policy();
   if pol.clamp_gpu_prio {
      install_priority_clamp();
   }
   if pol.force_sw_video && crate::X86_CODE {
      install_encode_vendor_guard(image, ix);
   }
   if pol.force_sw_video {
      install_probe_guard();
   }
   let _ = (pol.hags_enabled, pol.adapters.len());
}

/// Refuses the probe helper's process, so the engine keeps the CPU-only
/// encoder answer it read from the trimmed cache instead of the helper's
/// hardware one.
fn install_probe_guard() {
   let kernel = wide_z("kernel32.dll");
   // SAFETY: NUL-terminated UTF-16 module name, and kernel32 is always mapped.
   let module = unsafe { GetModuleHandleW(kernel.as_ptr()) };
   let Some(module) = NonNull::new(module) else {
      log::warn!("gpu guard: kernel32.dll not mapped");
      return;
   };
   // SAFETY: `module` is kernel32 and the name is NUL-terminated.
   let proc = unsafe { GetProcAddress(module.as_ptr(), c"CreateProcessW".as_ptr()) };
   let Some(addr) = NonNull::new(proc) else {
      log::warn!("gpu guard: CreateProcessW export not found");
      return;
   };
   let detour = NonNull::new(detour_create_process as *mut c_void)
      .expect("probe guard detour pointer is non-null");
   // SAFETY: `addr` is kernel32's `CreateProcessW`, whose win64 ABI matches
   // `CreateProcessWFn`, and `ORIG_CREATE_PROCESS` gets the trampoline before
   // any child process is spawned.
   match unsafe { Inline::attach_into(addr, detour, &ORIG_CREATE_PROCESS) } {
      Ok(_) => log::info!(
         "gpu guard: refusing {PROBE_EXE}.exe at {:#x}",
         addr.addr().get()
      ),
      Err(err) => log::warn!("gpu guard: CreateProcessW hook failed: {err}"),
   }
}

unsafe extern "system" fn detour_create_process(
   app: *const u16,
   command: *mut u16,
   process_attributes: *mut c_void,
   thread_attributes: *mut c_void,
   inherit_handles: i32,
   creation_flags: u32,
   environment: *mut c_void,
   current_directory: *const u16,
   startup_info: *mut c_void,
   process_information: *mut c_void,
) -> i32 {
   if names_probe(app) || names_probe(command) {
      LOGGED_PROBE_BLOCK.get_or_init(|| {
         log::info!(
            "gpu guard: refusing {PROBE_EXE}.exe so the CPU encoders stay in use"
         );
      });
      // SAFETY: plain kernel32 call.
      unsafe { SetLastError(5) };
      return 0;
   }
   let orig_ptr = ORIG_CREATE_PROCESS.load(Ordering::Acquire);
   // SAFETY: `ORIG_CREATE_PROCESS` is populated by `Inline::attach_into` before
   // any caller reaches this detour, and points to `CreateProcessW`.
   let orig: CreateProcessWFn = unsafe { std::mem::transmute(orig_ptr) };
   // SAFETY: forwarded from the caller unchanged.
   unsafe {
      orig(
         app,
         command,
         process_attributes,
         thread_attributes,
         inherit_handles,
         creation_flags,
         environment,
         current_directory,
         startup_info,
         process_information,
      )
   }
}

/// Whether a NUL-terminated UTF-16 path or command line names the probe.
fn names_probe(ptr: *const u16) -> bool {
   if ptr.is_null() {
      return false;
   }
   let mut len = 0_usize;
   // SAFETY: Windows hands this detour a NUL-terminated wide string; the loop
   // stops at the terminator or after 32768 units.
   while len < 32_768 && unsafe { *ptr.add(len) } != 0 {
      len += 1;
   }
   // SAFETY: the units read above are live for `len`.
   let text = unsafe { std::slice::from_raw_parts(ptr, len) };
   const NEEDLE: &[u8] = PROBE_EXE.as_bytes();
   text.windows(NEEDLE.len()).any(|window| {
      window.iter().zip(NEEDLE).all(|(&unit, &byte)| {
         let unit = if (u16::from(b'A')..=u16::from(b'Z')).contains(&unit) {
            unit + 32
         } else {
            unit
         };
         unit == u16::from(byte)
      })
   })
}

fn install_priority_clamp() {
   let gdi32 = wide_z("gdi32.dll");
   // SAFETY: NUL-terminated UTF-16 module name and ASCII export name.
   let target = unsafe {
      let module = GetModuleHandleW(gdi32.as_ptr());
      if module.is_null() {
         LoadLibraryW(gdi32.as_ptr())
      } else {
         module
      }
   };
   let Some(target) = NonNull::new(target) else {
      log::warn!("gpu guard: gdi32.dll not mapped");
      return;
   };
   // SAFETY: `target` is a valid `HMODULE` for `gdi32.dll` and the symbol name
   // is NUL-terminated.
   let proc = unsafe {
      GetProcAddress(
         target.as_ptr(),
         c"D3DKMTSetProcessSchedulingPriorityClass".as_ptr(),
      )
   };
   let Some(addr) = NonNull::new(proc) else {
      log::warn!("gpu guard: D3DKMTSetProcessSchedulingPriorityClass export not found");
      return;
   };
   let detour_ptr = NonNull::new(detour_set_gpu_priority as *mut c_void)
      .expect("gpu priority detour pointer is non-null");
   // SAFETY: `addr` points to `gdi32!D3DKMTSetProcessSchedulingPriorityClass`,
   // whose win64 ABI matches `SetProcessGpuPrioFn`, and `ORIG_SET_PRIO` stores
   // the trampoline before the hook takes effect.
   match unsafe { Inline::attach_into(addr, detour_ptr, &ORIG_SET_PRIO) } {
      Ok(_) => log::info!(
         "gpu guard: clamped D3DKMTSetProcessSchedulingPriorityClass at {:#x}",
         addr.addr().get()
      ),
      Err(err) => log::warn!("gpu guard: D3DKMT hook failed: {err}"),
   }
}

fn install_encode_vendor_guard(image: &Image<'static>, ix: &LazyIndex<'_>) {
   let func = match crate::located::get("video_encode::hw_encode_vendor", || {
      phoenix_sigs::locate::video_encode::hw_encode_vendor(ix)
   }) {
      Ok(addr) => addr,
      Err(err) => {
         log::warn!("gpu guard: {err}");
         return;
      },
   };
   let Some(target) = NonNull::new(ptr::with_exposed_provenance_mut::<c_void>(func)) else {
      return;
   };
   let detour_ptr = NonNull::new(detour_encode_vendor as *mut c_void)
      .expect("encode vendor detour pointer is non-null");
   // SAFETY: `target` is `backend_supports_vendor(u8, u32) -> bool` located inside
   // the loaded PE image and `ORIG_ENCODE_VENDOR` receives the trampoline before
   // hooking.
   match unsafe { Inline::attach_into(target, detour_ptr, &ORIG_ENCODE_VENDOR) } {
      Ok(_) => log::info!(
         "gpu guard: hooked hardware encoder vendor gate at {func:#x} (+{:#x})",
         func.saturating_sub(Os::image_base(image))
      ),
      Err(err) => log::warn!("gpu guard: video encode hook failed: {err}"),
   }
}

unsafe extern "system" fn detour_set_gpu_priority(process: *mut c_void, class: u32) -> i32 {
   let effective = if class > D3DKMT_PRIORITY_NORMAL {
      LOGGED_PRIO_CLAMP.get_or_init(|| {
         log::info!(
            "gpu guard: clamping D3DKMTSetProcessSchedulingPriorityClass({class}) -> \
             {D3DKMT_PRIORITY_NORMAL} (Normal)"
         );
      });
      D3DKMT_PRIORITY_NORMAL
   } else {
      class
   };
   let orig_ptr = ORIG_SET_PRIO.load(Ordering::Acquire);
   // SAFETY: `ORIG_SET_PRIO` is populated by `Inline::attach_into` before any
   // caller reaches this detour, and points to a `SetProcessGpuPrioFn`.
   let orig: SetProcessGpuPrioFn = unsafe { std::mem::transmute(orig_ptr) };
   // SAFETY: forwarded from the caller with clamped `effective` priority class.
   unsafe { orig(process, effective) }
}

unsafe extern "C" fn detour_encode_vendor(backend: u8, vendor_id: u32) -> bool {
   if vendor_id == PCI_VENDOR_AMD {
      LOGGED_ENCODE_SUPPRESS.get_or_init(|| {
         log::info!(
            "gpu guard: suppressing AMD ({PCI_VENDOR_AMD:#x}) hardware encoders; \
             using CPU software encode"
         );
      });
      return false;
   }
   let orig_ptr = ORIG_ENCODE_VENDOR.load(Ordering::Acquire);
   // SAFETY: `ORIG_ENCODE_VENDOR` is populated by `Inline::attach_into` before
   // any caller reaches this detour, and points to a `BackendSupportsVendorFn`.
   let orig: BackendSupportsVendorFn = unsafe { std::mem::transmute(orig_ptr) };
   // SAFETY: forwarded from the caller.
   unsafe { orig(backend, vendor_id) }
}

#[cfg(test)]
mod tests {
   use phoenix_hook::Hook as _;

   use super::*;

   #[test]
   fn polaris_detection_triggers_sw_video_and_prio_clamp() {
      let rx580 = vec![AdapterInfo {
         vendor_id:   PCI_VENDOR_AMD,
         device_id:   0x67DF,
         description: "Radeon RX 580 Series".to_owned(),
      }];
      assert!(should_force_sw_video(&rx580, false, false));
      assert!(!should_force_sw_video(&rx580, false, true));
      assert!(should_clamp_gpu_prio(false, true, false));
      assert!(should_clamp_gpu_prio(true, true, false));
      assert!(!should_clamp_gpu_prio(false, true, true));
   }

   #[test]
   fn modern_gpu_with_hags_leaves_hw_video_and_boost_enabled() {
      let modern = vec![AdapterInfo {
         vendor_id:   0x10DE,
         device_id:   0x2684,
         description: "NVIDIA GeForce RTX 4090".to_owned(),
      }];
      assert!(!should_force_sw_video(&modern, false, false));
      assert!(should_force_sw_video(&modern, true, false));
      assert!(!should_clamp_gpu_prio(true, false, false));
      assert!(should_clamp_gpu_prio(false, false, false));
   }

   #[test]
   fn d3dkmt_hook_clamps_live_syscall_stub() {
      let gdi32 = wide_z("gdi32.dll");
      // SAFETY: standard Win32 lookup on test process.
      let module = unsafe { LoadLibraryW(gdi32.as_ptr()) };
      assert!(!module.is_null());
      // SAFETY: `module` is valid `gdi32.dll` handle.
      let proc = unsafe {
         GetProcAddress(
            module,
            c"D3DKMTSetProcessSchedulingPriorityClass".as_ptr(),
         )
      };
      let target = NonNull::new(proc).expect("D3DKMTSetProcessSchedulingPriorityClass present");
      let detour = NonNull::new(detour_set_gpu_priority as *mut c_void).unwrap();
      // SAFETY: `target` is `D3DKMTSetProcessSchedulingPriorityClass`, tested with
      // idempotent `NORMAL` priority below.
      let hook = unsafe { Inline::attach_into(target, detour, &ORIG_SET_PRIO) }
         .expect("ShadowHook must attach to D3DKMTSetProcessSchedulingPriorityClass");
      let callable: SetProcessGpuPrioFn =
         // SAFETY: `proc` is `D3DKMTSetProcessSchedulingPriorityClass`.
         unsafe { std::mem::transmute(proc) };
      // SAFETY: setting NORMAL priority (`2`) is a safe no-op even if clamped from HIGH (`4`).
      let status = unsafe { callable(GetCurrentProcess(), 4) };
      assert_eq!(status, 0);
      // SAFETY: test owns this hook and detaches before exit.
      unsafe { hook.detach() }.expect("detach D3DKMT hook");
   }
}
