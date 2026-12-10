use std::{
   ffi::{
      CStr,
      c_void,
   },
   ptr::{
      self,
      NonNull,
   },
   sync::{
      OnceLock,
      atomic::AtomicPtr,
   },
};

use sunhook_sys::{
   SHADOWHOOK_MODE_UNIQUE,
   shadowhook_get_errno,
   shadowhook_hook_func_addr,
   shadowhook_init,
   shadowhook_to_errmsg,
   shadowhook_unhook,
};

use crate::{
   Error,
   Hook,
};

pub struct ShadowHook {
   stub:     NonNull<c_void>,
   target:   usize,
   original: NonNull<c_void>,
}

// SAFETY: the stub is an opaque token shadowhook accepts from any thread, the
// rest is code.
unsafe impl Send for ShadowHook {}
// SAFETY: see the Send impl.
unsafe impl Sync for ShadowHook {}

fn errmsg(errno: i32) -> String {
   // SAFETY: `shadowhook_to_errmsg` returns a static NUL-terminated string for
   // every errno.
   unsafe { CStr::from_ptr(shadowhook_to_errmsg(errno)) }
      .to_string_lossy()
      .into_owned()
}

pub fn init() -> Result<(), Error> {
   static INIT: OnceLock<i32> = OnceLock::new();

   // SAFETY: shadowhook serializes init internally.
   let errno = *INIT.get_or_init(|| unsafe { shadowhook_init(SHADOWHOOK_MODE_UNIQUE, false) });

   if errno == 0 {
      Ok(())
   } else {
      Err(Error::Init {
         backend: "shadowhook",
         message: errmsg(errno),
      })
   }
}

impl ShadowHook {
   /// As [`Hook::attach`], but the original's entry also lands in `slot`
   /// before the jump is written, so a stub that reads it can be the detour.
   ///
   /// # Safety
   ///
   /// As for [`Hook::attach`].
   pub unsafe fn attach_into(
      target: NonNull<c_void>,
      detour: NonNull<c_void>,
      slot: &'static AtomicPtr<c_void>,
   ) -> Result<Self, Error> {
      // SAFETY: forwarded from the caller.
      unsafe { Self::hook(target, detour, slot.as_ptr()) }
   }

   /// # Safety
   ///
   /// As for [`Hook::attach`], and `slot` is writable. Unique mode stores
   /// into it only while hooking.
   unsafe fn hook(
      target: NonNull<c_void>,
      detour: NonNull<c_void>,
      slot: *mut *mut c_void,
   ) -> Result<Self, Error> {
      init()?;
      // SAFETY: forwarded from the caller.
      let stub = unsafe { shadowhook_hook_func_addr(target.as_ptr(), detour.as_ptr(), slot) };
      let attach_error = || {
         Error::Attach {
            backend: "shadowhook",
            target:  target.addr().get(),
            // SAFETY: plain FFI call reading a thread-local errno.
            message: errmsg(unsafe { shadowhook_get_errno() }),
         }
      };
      let stub = NonNull::new(stub).ok_or_else(attach_error)?;
      // SAFETY: the caller's `slot` is readable, and shadowhook filled it.
      let original = NonNull::new(unsafe { slot.read() }).ok_or_else(attach_error)?;
      Ok(Self {
         stub,
         target: target.addr().get(),
         original,
      })
   }
}

impl Hook for ShadowHook {
   unsafe fn attach(target: NonNull<c_void>, detour: NonNull<c_void>) -> Result<Self, Error> {
      let mut original = ptr::null_mut();
      // SAFETY: forwarded from the caller.
      unsafe { Self::hook(target, detour, &raw mut original) }
   }

   fn original(&self) -> NonNull<c_void> {
      self.original
   }

   unsafe fn detach(self) -> Result<(), Error> {
      // SAFETY: the stub came from shadowhook_hook_func_addr and is unhooked
      // once.
      if unsafe { shadowhook_unhook(self.stub.as_ptr()) } == 0 {
         return Ok(());
      }
      Err(Error::Detach {
         backend: "shadowhook",
         target:  self.target,
         // SAFETY: plain FFI call reading a thread-local errno.
         message: errmsg(unsafe { shadowhook_get_errno() }),
      })
   }
}

/// shadowhook's recorder calls `strlcpy`, which glibc has only since 2.38, so a
/// loader linked against 2.35 (the AppImage's baseline) failed to load on
/// Ubuntu 22.04 and Debian 12 with `strlcpy` undefined. The alias is hidden, so
/// the reference binds here at link time and Discord's own calls reach glibc.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
mod strlcpy {
   use std::{
      ffi::{
         CStr,
         c_char,
      },
      ptr,
   };

   core::arch::global_asm!(
      ".globl strlcpy",
      ".hidden strlcpy",
      ".set strlcpy, {copy}",
      copy = sym copy,
   );

   /// BSD `strlcpy`: copies at most `size - 1` bytes, terminates `dst` when
   /// `size` is nonzero, and returns `strlen(src)`.
   unsafe extern "C" fn copy(dst: *mut c_char, src: *const c_char, size: usize) -> usize {
      // SAFETY: shadowhook passes a NUL-terminated `src`.
      let len = unsafe { CStr::from_ptr(src) }.count_bytes();
      if let Some(room) = size.checked_sub(1) {
         let n = len.min(room);
         // SAFETY: `dst` holds `size` bytes, so `n + 1 <= size` fit, `src` has
         // `len >= n` readable bytes, and the recorder's buffers never overlap.
         unsafe {
            ptr::copy_nonoverlapping(src, dst, n);
            dst.add(n).write(0);
         }
      }
      len
   }
}
