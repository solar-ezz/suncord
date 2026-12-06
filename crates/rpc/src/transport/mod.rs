//! The local endpoint Discord's RPC libraries look for: a named pipe on
//! Windows, a Unix domain socket everywhere else.

use std::{
   io,
   sync::{
      Mutex,
      PoisonError,
   },
   time::{
      Duration,
      Instant,
   },
};

#[cfg(unix)]
mod unix;
#[cfg(unix)]
use unix as platform;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows as platform;

/// Discord's libraries try `discord-ipc-0` through `discord-ipc-9` in order.
pub const ENDPOINTS: u8 = 10;

/// A connected client. Reads and writes are the raw frame stream.
pub trait Stream: io::Read + io::Write + Send {
   /// Waits up to `timeout` for at least one readable byte, so a client that
   /// connects and says nothing cannot hold a slot forever.
   fn wait_readable(&mut self, timeout: Duration) -> io::Result<bool>;

   /// The peer's `(uid, pid)`. The server refuses another user and the mirror
   /// checks that the host endpoint belongs to this process.
   fn peer(&self) -> io::Result<(u32, u32)>;
}

/// Reads that stop at one deadline, so a peer that stalls mid-frame cannot
/// hold the caller. Both the handshake and a command reply go through it.
pub struct Bounded<'a> {
   stream:  &'a mut dyn Stream,
   started: Instant,
   timeout: Duration,
}

impl<'a> Bounded<'a> {
   #[must_use]
   pub fn new(stream: &'a mut dyn Stream, timeout: Duration) -> Self {
      Self {
         stream,
         started: Instant::now(),
         timeout,
      }
   }
}

impl io::Read for Bounded<'_> {
   fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
      let remaining = self.timeout.saturating_sub(self.started.elapsed());
      // `poll` says nothing ready at the deadline as well as an error, so both
      // read as a timeout here.
      if remaining.is_zero() || !self.stream.wait_readable(remaining)? {
         return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "the peer did not answer in time",
         ));
      }
      self.stream.read(buffer)
   }
}

/// The endpoint reserved before the host starts its own RPC server.
static PREBOUND: Mutex<Option<Listener>> = Mutex::new(None);

/// The first free `discord-ipc-{n}` endpoint this process could own.
pub struct Listener {
   inner: platform::Listener,
}

impl Listener {
   /// Binds the first free endpoint. An endpoint another Discord client owns
   /// is skipped, so the two never share a pipe or socket.
   pub fn bind() -> io::Result<Self> {
      platform::Listener::bind().map(|inner| Self { inner })
   }

   /// The endpoint's name, for the log and for a protocol-level client.
   #[must_use]
   pub fn endpoint(&self) -> &str {
      self.inner.endpoint()
   }

   pub fn accept(&mut self) -> io::Result<Box<dyn Stream>> {
      self.inner.accept()
   }
}

/// Binds and keeps the first free endpoint, so the host's own RPC server,
/// which starts later in this process, cannot take `discord-ipc-0` first.
/// Applications only ever look at the lowest endpoint.
pub fn prebind() -> io::Result<String> {
   let mut slot = PREBOUND.lock().unwrap_or_else(PoisonError::into_inner);
   if slot.is_none() {
      *slot = Some(Listener::bind()?);
   }
   Ok(slot
      .as_ref()
      .map_or_else(String::new, |listener| listener.endpoint().to_owned()))
}

/// The endpoint [`prebind`] reserved, if this process is the one that took it.
pub(crate) fn take_prebound() -> Option<Listener> {
   PREBOUND
      .lock()
      .unwrap_or_else(PoisonError::into_inner)
      .take()
}

/// Drops the endpoint [`prebind`] reserved, for a start that will not serve it:
/// an app that connects to a listener with no reader waits for `READY` forever.
pub fn release_prebound() {
   let _ = take_prebound();
}

/// Connects to `endpoint`, the way an application using Discord's RPC
/// libraries does after finding it.
pub fn connect(endpoint: &str) -> io::Result<Box<dyn Stream>> {
   platform::connect(endpoint)
}

/// The endpoint the host's own RPC server binds next, in the same form
/// [`Listener::endpoint`] returns (a full pipe path on Windows).
#[must_use]
pub fn next_endpoint(endpoint: &str) -> Option<String> {
   let (prefix, index) = endpoint.rsplit_once("discord-ipc-")?;
   let next = index.parse::<u8>().ok()?.checked_add(1)?;
   (next < ENDPOINTS).then(|| format!("{prefix}discord-ipc-{next}"))
}
