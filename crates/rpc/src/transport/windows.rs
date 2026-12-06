//! Named pipes at `\\.\pipe\discord-ipc-{n}`, the endpoint Discord's Windows
//! RPC libraries open.

use std::{
   ffi::c_void,
   fs::File,
   io::{
      self,
      Read,
      Write,
   },
   os::windows::io::{
      AsRawHandle as _,
      FromRawHandle as _,
   },
   ptr,
   time::{
      Duration,
      Instant,
   },
};

use super::ENDPOINTS;

type Handle = *mut c_void;

const INVALID_HANDLE_VALUE: Handle = -1_isize as Handle;
const NULL_HANDLE: Handle = ptr::null_mut();

const PIPE_ACCESS_DUPLEX: u32 = 0x0000_0003;
const FILE_FLAG_FIRST_PIPE_INSTANCE: u32 = 0x0008_0000;
const PIPE_TYPE_BYTE: u32 = 0x0000_0000;
const PIPE_READMODE_BYTE: u32 = 0x0000_0000;
const PIPE_WAIT: u32 = 0x0000_0000;
/// The most instances Windows allows, one per connection.
const PIPE_UNLIMITED_INSTANCES: u32 = 255;
/// Keeps remote SMB clients off the endpoint.
const PIPE_REJECT_REMOTE_CLIENTS: u32 = 0x0000_0008;

const GENERIC_READ: u32 = 0x8000_0000;
const GENERIC_WRITE: u32 = 0x4000_0000;
const OPEN_EXISTING: u32 = 3;

const ERROR_BROKEN_PIPE: i32 = 109;
const ERROR_PIPE_BUSY: i32 = 231;
const ERROR_NO_DATA: i32 = 232;
const ERROR_PIPE_NOT_CONNECTED: i32 = 233;
const ERROR_PIPE_CONNECTED: i32 = 535;

const BUFFER_BYTES: u32 = 64 * 1024;
const CLIENT_ATTEMPTS: usize = 20;
const CLIENT_WAIT_MS: u32 = 1000;
const POLL: Duration = Duration::from_millis(10);

#[link(name = "kernel32")]
unsafe extern "system" {
   fn CreateNamedPipeW(
      name: *const u16,
      open_mode: u32,
      pipe_mode: u32,
      max_instances: u32,
      out_buffer: u32,
      in_buffer: u32,
      default_timeout: u32,
      security: *const c_void,
   ) -> Handle;
   fn ConnectNamedPipe(pipe: Handle, overlapped: *mut c_void) -> i32;
   fn PeekNamedPipe(
      pipe: Handle,
      buffer: *mut c_void,
      buffer_size: u32,
      read: *mut u32,
      available: *mut u32,
      left: *mut u32,
   ) -> i32;
   fn CreateFileW(
      name: *const u16,
      access: u32,
      share: u32,
      security: *const c_void,
      creation: u32,
      flags: u32,
      template: Handle,
   ) -> Handle;
   fn WaitNamedPipeW(name: *const u16, timeout: u32) -> i32;
   fn GetNamedPipeServerProcessId(pipe: Handle, pid: *mut u32) -> i32;
   fn CloseHandle(handle: Handle) -> i32;
   fn GetLastError() -> u32;
}

fn last_error() -> i32 {
   // SAFETY: GetLastError has no arguments and no failure mode.
   i32::try_from(unsafe { GetLastError() }).unwrap_or(-1)
}

fn wide(value: &str) -> Vec<u16> {
   value.encode_utf16().chain(std::iter::once(0)).collect()
}

fn create(name: &[u16], first: bool) -> io::Result<Handle> {
   let open_mode = if first {
      PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE
   } else {
      PIPE_ACCESS_DUPLEX
   };
   // SAFETY: `name` is NUL-terminated and outlives the call. A null security
   // descriptor means the process's default, and remote clients are rejected
   // in the pipe mode.
   let handle = unsafe {
      CreateNamedPipeW(
         name.as_ptr(),
         open_mode,
         PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
         PIPE_UNLIMITED_INSTANCES,
         BUFFER_BYTES,
         BUFFER_BYTES,
         0,
         ptr::null(),
      )
   };
   if handle == INVALID_HANDLE_VALUE {
      return Err(io::Error::last_os_error());
   }
   Ok(handle)
}

pub struct Listener {
   name:     Vec<u16>,
   endpoint: String,
   pending:  Handle,
}

// SAFETY: a pipe handle is used by one thread at a time. `Listener` moves to
// the accept thread and each `Connection` to its own thread, and neither shares
// the handle once it is handed over.
unsafe impl Send for Listener {}

impl Listener {
   pub fn bind() -> io::Result<Self> {
      let mut last = None;
      for index in 0..ENDPOINTS {
         let endpoint = format!(r"\\.\pipe\discord-ipc-{index}");
         let name = wide(&endpoint);
         match create(&name, true) {
            // FILE_FLAG_FIRST_PIPE_INSTANCE makes this fail when another
            // process already serves the name, which is how a running Discord
            // client is left alone.
            Ok(pending) => {
               return Ok(Self {
                  name,
                  endpoint,
                  pending,
               });
            }
            Err(err) => last = Some(err),
         }
      }
      Err(last.unwrap_or_else(|| {
         io::Error::new(io::ErrorKind::AddrNotAvailable, "no free discord-ipc pipe")
      }))
   }

   pub fn endpoint(&self) -> &str {
      &self.endpoint
   }

   pub fn accept(&mut self) -> io::Result<Box<dyn super::Stream>> {
      if self.pending == NULL_HANDLE {
         self.pending = create(&self.name, false)?;
      }
      let handle = self.pending;
      // SAFETY: a fresh unconnected server instance. A null OVERLAPPED makes
      // the call wait for a client instead of returning immediately.
      let connected = unsafe { ConnectNamedPipe(handle, ptr::null_mut()) } != 0;
      let error = if connected { 0 } else { last_error() };
      if connected || error == ERROR_PIPE_CONNECTED {
         self.pending = NULL_HANDLE;
         // SAFETY: the listener hands this connected instance to one
         // connection, which owns and closes the handle.
         return Ok(Box::new(Connection {
            file: unsafe { File::from_raw_handle(handle) },
         }));
      }
      self.pending = NULL_HANDLE;
      // SAFETY: this instance never carried a client, so it only closes.
      unsafe { CloseHandle(handle) };
      if error == ERROR_NO_DATA || error == ERROR_PIPE_NOT_CONNECTED || error == ERROR_BROKEN_PIPE {
         return Err(io::Error::new(
            io::ErrorKind::ConnectionAborted,
            "the client left before connecting",
         ));
      }
      Err(io::Error::from_raw_os_error(error))
   }
}

impl Drop for Listener {
   fn drop(&mut self) {
      if self.pending != NULL_HANDLE {
         // SAFETY: the listener owns this unconnected instance.
         unsafe { CloseHandle(self.pending) };
      }
   }
}

pub fn connect(endpoint: &str) -> io::Result<Box<dyn super::Stream>> {
   let name = wide(endpoint);
   for _ in 0..CLIENT_ATTEMPTS {
      // SAFETY: `name` is NUL-terminated and outlives the call. No security
      // attributes or template are needed for a client end.
      let handle = unsafe {
         CreateFileW(
            name.as_ptr(),
            GENERIC_READ | GENERIC_WRITE,
            0,
            ptr::null(),
            OPEN_EXISTING,
            0,
            NULL_HANDLE,
         )
      };
      if handle != INVALID_HANDLE_VALUE {
         // SAFETY: a successful CreateFileW returns a handle this client owns.
         return Ok(Box::new(Connection {
            file: unsafe { File::from_raw_handle(handle) },
         }));
      }
      let err = io::Error::last_os_error();
      if err.raw_os_error() != Some(ERROR_PIPE_BUSY) {
         return Err(err);
      }
      // SAFETY: `name` is NUL-terminated.
      unsafe { WaitNamedPipeW(name.as_ptr(), CLIENT_WAIT_MS) };
   }
   Err(io::Error::new(
      io::ErrorKind::TimedOut,
      "the discord-ipc pipe stayed busy",
   ))
}

struct Connection {
   file: File,
}

impl Read for Connection {
   fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
      self.file.read(buffer)
   }
}

impl Write for Connection {
   fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
      self.file.write(buffer)
   }

   fn flush(&mut self) -> io::Result<()> {
      // A pipe write is already in the pipe. FlushFileBuffers would wait for
      // the client to read it, which lets a stalled client hold a slot.
      Ok(())
   }
}

impl super::Stream for Connection {
   fn peer(&self) -> io::Result<(u32, u32)> {
      let mut pid = 0;
      // SAFETY: the handle is a connected pipe and `pid` is a valid out slot.
      if unsafe { GetNamedPipeServerProcessId(self.file.as_raw_handle(), &raw mut pid) } == 0 {
         return Err(io::Error::last_os_error());
      }
      Ok((0, pid))
   }

   fn wait_readable(&mut self, timeout: Duration) -> io::Result<bool> {
      let deadline = Instant::now() + timeout;
      loop {
         let mut available = 0;
         // SAFETY: `available` is a valid out slot; a null buffer with a zero
         // size asks only how many bytes are waiting.
         let ok = unsafe {
            PeekNamedPipe(
               self.file.as_raw_handle(),
               ptr::null_mut(),
               0,
               ptr::null_mut(),
               &raw mut available,
               ptr::null_mut(),
            )
         };
         if ok == 0 {
            return Err(io::Error::last_os_error());
         }
         if available > 0 {
            return Ok(true);
         }
         if Instant::now() >= deadline {
            return Ok(false);
         }
         std::thread::sleep(POLL);
      }
   }
}
