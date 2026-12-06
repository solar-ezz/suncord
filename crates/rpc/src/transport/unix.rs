//! Unix domain sockets at `discord-ipc-{n}` under the runtime directory.

use std::{
   fs,
   io::{
      self,
      Read,
      Write,
   },
   mem::size_of,
   os::unix::{
      fs::{
         MetadataExt,
         PermissionsExt,
      },
      io::AsRawFd,
      net::{
         UnixListener,
         UnixStream,
      },
   },
   path::{
      Path,
      PathBuf,
   },
   time::{
      Duration,
      Instant,
   },
};

use super::ENDPOINTS;

#[cfg(target_os = "macos")]
const SOL_LOCAL: libc::c_int = 0;
#[cfg(target_os = "macos")]
const LOCAL_PEERPID: libc::c_int = 2;

pub struct Listener {
   socket:   UnixListener,
   path:     PathBuf,
   endpoint: String,
   /// The device and inode of `path`, so teardown can tell our socket from one
   /// that replaced it.
   identity: Option<(u64, u64)>,
}

impl Listener {
   pub fn bind() -> io::Result<Self> {
      Self::bind_in(&ipc_dirs())
   }

   /// Binds in `dirs` in order, skipping an endpoint another client owns.
   /// Tests pass their own directory so they never take a real endpoint.
   fn bind_in(dirs: &[PathBuf]) -> io::Result<Self> {
      let mut last = None;
      for dir in dirs {
         if !dir.is_dir() {
            continue;
         }
         for index in 0..ENDPOINTS {
            let path = dir.join(format!("discord-ipc-{index}"));
            // An occupied socket may still be live when its accept queue is
            // full, so a failed connect is not proof that it is stale. Leave
            // the name alone and try the next endpoint.
            let Some(endpoint) = path.to_str().map(str::to_owned) else {
               last = Some(io::Error::new(
                  io::ErrorKind::InvalidInput,
                  "a runtime directory that is not valid UTF-8",
               ));
               continue;
            };
            match UnixListener::bind(&path) {
               Ok(listener) => {
                  // Other local users must not drive this process's presence.
                  if let Err(err) = fs::set_permissions(&path, fs::Permissions::from_mode(0o600)) {
                     drop(listener);
                     let _ = fs::remove_file(&path);
                     last = Some(err);
                     continue;
                  }
                  let identity = identity(&path);
                  return Ok(Self {
                     socket:   listener,
                     endpoint,
                     path,
                     identity,
                  });
               }
               // Something already owns this name: a live Discord client, or a
               // socket a crash left behind. Nothing here can tell those apart
               // without racing on the pathname, and a client that finds a
               // refused endpoint moves to the next one, so the name stays.
               Err(err) => last = Some(err),
            }
         }
      }
      Err(last.unwrap_or_else(|| {
         io::Error::new(
            io::ErrorKind::AddrNotAvailable,
            "no runtime directory for discord-ipc endpoints",
         )
      }))
   }

   pub fn endpoint(&self) -> &str {
      &self.endpoint
   }

   pub fn accept(&self) -> io::Result<Box<dyn super::Stream>> {
      let (stream, _) = self.socket.accept()?;
      let connection = Connection(stream);
      // The socket is chmodded after bind, so a permissive umask can leave a
      // window where another user connects. Their credentials do not change
      // after the fact, so refuse them here as well.
      let (uid, _) = <Connection as super::Stream>::peer(&connection)?;
      // SAFETY: geteuid has no arguments and no failure mode.
      if uid != unsafe { libc::geteuid() } {
         return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "another local user connected",
         ));
      }
      Ok(Box::new(connection))
   }
}

impl Drop for Listener {
   fn drop(&mut self) {
      // Only remove the socket we bound; another process may own the name now.
      let ours = self
         .identity
         .is_some_and(|bound| identity(&self.path) == Some(bound));
      if ours {
         let _ = fs::remove_file(&self.path);
      }
   }
}

/// The device and inode of `path`, which tell one socket from another reusing
/// its name.
fn identity(path: &Path) -> Option<(u64, u64)> {
   let meta = fs::symlink_metadata(path).ok()?;
   Some((meta.dev(), meta.ino()))
}

/// Discord's order: the user's runtime directory, then the temp directories.
fn ipc_dirs() -> Vec<PathBuf> {
   let mut dirs = Vec::new();
   for name in ["XDG_RUNTIME_DIR", "TMPDIR", "TMP", "TEMP"] {
      if let Some(dir) = std::env::var_os(name).filter(|dir| !dir.is_empty()) {
         dirs.push(PathBuf::from(dir));
      }
   }
   dirs.push(PathBuf::from("/tmp"));
   dirs
}

pub fn connect(endpoint: &str) -> io::Result<Box<dyn super::Stream>> {
   let stream = UnixStream::connect(Path::new(endpoint))?;
   Ok(Box::new(Connection(stream)))
}

struct Connection(UnixStream);

impl Read for Connection {
   fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
      self.0.read(buffer)
   }
}

impl Write for Connection {
   fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
      self.0.write(buffer)
   }

   fn flush(&mut self) -> io::Result<()> {
      self.0.flush()
   }
}

impl super::Stream for Connection {
   fn wait_readable(&mut self, timeout: Duration) -> io::Result<bool> {
      let deadline = Instant::now() + timeout;
      let mut descriptor = libc::pollfd {
         fd:      self.0.as_raw_fd(),
         events:  libc::POLLIN,
         revents: 0,
      };
      loop {
         let remaining = deadline.saturating_duration_since(Instant::now());
         let millis = i32::try_from(remaining.as_millis()).unwrap_or(i32::MAX);
         // SAFETY: poll reads and writes the one initialized descriptor above.
         let ready = unsafe { libc::poll(&raw mut descriptor, 1, millis) };
         if ready < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
               continue;
            }
            return Err(err);
         }
         return Ok(ready > 0);
      }
   }

   #[cfg(any(target_os = "linux", target_os = "android"))]
   fn peer(&self) -> io::Result<(u32, u32)> {
      let mut credentials = libc::ucred {
         pid: 0,
         uid: 0,
         gid: 0,
      };
      let mut len = libc::socklen_t::try_from(size_of::<libc::ucred>())
         .unwrap_or(libc::socklen_t::MAX);
      // SAFETY: the descriptor is live and `credentials` is sized by `len`.
      let result = unsafe {
         libc::getsockopt(
            self.0.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut credentials).cast(),
            &raw mut len,
         )
      };
      if result != 0 {
         return Err(io::Error::last_os_error());
      }
      Ok((
         credentials.uid,
         u32::try_from(credentials.pid).unwrap_or(0),
      ))
   }

   #[cfg(target_os = "macos")]
   fn peer(&self) -> io::Result<(u32, u32)> {
      let mut uid: libc::uid_t = 0;
      let mut gid: libc::gid_t = 0;
      // SAFETY: both out pointers point at initialized integers.
      if unsafe { libc::getpeereid(self.0.as_raw_fd(), &raw mut uid, &raw mut gid) } != 0 {
         return Err(io::Error::last_os_error());
      }
      let mut pid: libc::pid_t = 0;
      let mut len = libc::socklen_t::try_from(size_of::<libc::pid_t>())
         .unwrap_or(libc::socklen_t::MAX);
      // SAFETY: `pid` is a valid out slot of the size passed in `len`.
      let result = unsafe {
         libc::getsockopt(
            self.0.as_raw_fd(),
            SOL_LOCAL,
            LOCAL_PEERPID,
            (&raw mut pid).cast(),
            &raw mut len,
         )
      };
      if result != 0 {
         return Err(io::Error::last_os_error());
      }
      Ok((uid, u32::try_from(pid).unwrap_or(0)))
   }

   #[cfg(not(any(
      target_os = "linux",
      target_os = "android",
      target_os = "macos"
   )))]
   fn peer(&self) -> io::Result<(u32, u32)> {
      Err(io::Error::new(
         io::ErrorKind::Unsupported,
         "peer credentials are not implemented on this platform",
      ))
   }
}

#[cfg(test)]
mod tests {
   #[cfg(any(target_os = "linux", target_os = "android"))]
   use std::{
      ffi::OsString,
      os::unix::ffi::OsStringExt as _,
   };
   use std::{
      fs,
      io::{
         Read,
         Write,
      },
      os::{
         fd::IntoRawFd as _,
         unix::{
            fs::PermissionsExt as _,
            net::UnixListener,
         },
      },
      path::PathBuf,
      sync::mpsc,
      thread,
      time::Duration,
   };

   use super::{
      connect,
      Listener,
   };

   /// A private directory per test, so no real `discord-ipc-{n}` is taken.
   fn temp_dir(tag: &str) -> PathBuf {
      let dir = std::env::temp_dir().join(format!("phoenix-rpc-{tag}-{}", std::process::id()));
      let _ = fs::remove_dir_all(&dir);
      fs::create_dir_all(&dir).expect("create the test directory");
      dir
   }

   #[test]
   fn a_client_round_trips_a_frame() {
      let dir = temp_dir("round-trip");
      let listener = Listener::bind_in(std::slice::from_ref(&dir)).expect("bind");
      assert!(listener.endpoint().ends_with("discord-ipc-0"));

      let endpoint = listener.endpoint().to_owned();
      let (connected_tx, connected_rx) = mpsc::channel();
      let (write_tx, write_rx) = mpsc::channel();
      let client = thread::spawn(move || {
         let mut stream = connect(&endpoint).expect("connect");
         connected_tx.send(()).expect("signal connect");
         write_rx.recv().expect("wait for the test");
         stream.write_all(b"hello").expect("write");
      });

      connected_rx.recv().expect("client connected");
      let mut stream = listener.accept().expect("accept");
      assert!(
         !stream
            .wait_readable(Duration::from_millis(20))
            .expect("poll an idle client")
      );
      write_tx.send(()).expect("let the client write");
      assert!(
         stream
            .wait_readable(Duration::from_secs(5))
            .expect("poll a client with a frame")
      );
      let mut buffer = [0u8; 5];
      stream.read_exact(&mut buffer).expect("read the frame");
      assert_eq!(&buffer, b"hello");
      client.join().expect("client thread");

      drop(listener);
      assert!(!dir.join("discord-ipc-0").exists(), "the socket stayed behind");
   }

   // APFS rejects a filename that is not valid UTF-8, so only Linux can hold
   // the directory this exercises.
   #[cfg(any(target_os = "linux", target_os = "android"))]
   #[test]
   fn a_directory_that_is_not_utf8_is_skipped() {
      let dir = temp_dir("utf8");
      let mut name = format!("phoenix-rpc-invalid-{}-", std::process::id()).into_bytes();
      name.push(0xff);
      let invalid = std::env::temp_dir().join(OsString::from_vec(name));
      let _ = fs::remove_dir_all(&invalid);
      fs::create_dir(&invalid).expect("create the invalid directory");
      let listener =
         Listener::bind_in(&[invalid.clone(), dir]).expect("bind the valid directory");
      assert!(listener.endpoint().ends_with("discord-ipc-0"));
      let _ = fs::remove_dir_all(&invalid);
   }

   #[test]
   fn an_endpoint_another_listener_owns_is_skipped() {
      let dir = temp_dir("skip");
      let first = Listener::bind_in(std::slice::from_ref(&dir)).expect("first bind");
      let second = Listener::bind_in(std::slice::from_ref(&dir)).expect("second bind");
      assert!(first.endpoint().ends_with("discord-ipc-0"));
      assert!(second.endpoint().ends_with("discord-ipc-1"));
   }

   #[test]
   fn the_socket_is_private_to_the_user() {
      let dir = temp_dir("mode");
      let listener = Listener::bind_in(std::slice::from_ref(&dir)).expect("bind");
      let mode = fs::metadata(listener.endpoint())
         .expect("stat the socket")
         .permissions()
         .mode();
      assert_eq!(mode & 0o777, 0o600);
   }

   #[test]
   fn an_unresponsive_socket_is_skipped_without_unlinking_it() {
      let dir = temp_dir("stale");
      let path = dir.join("discord-ipc-0");
      let socket = UnixListener::bind(&path).expect("bind a socket to leave behind");
      // SAFETY: the test owns this descriptor and only closes it, leaving the
      // socket path behind without a listener.
      unsafe { libc::close(socket.into_raw_fd()) };

      let listener =
         Listener::bind_in(std::slice::from_ref(&dir)).expect("skip the occupied socket");
      assert!(listener.endpoint().ends_with("discord-ipc-1"));
      assert!(path.exists(), "the occupied socket path was unlinked");
   }

   #[test]
   fn teardown_leaves_a_file_that_took_the_name() {
      let dir = temp_dir("replaced");
      let listener = Listener::bind_in(std::slice::from_ref(&dir)).expect("bind");
      let path = PathBuf::from(listener.endpoint());
      // Something else took the name, as a restart under another owner would
      // leave it.
      fs::remove_file(&path).expect("remove the socket");
      fs::write(&path, b"not ours").expect("write over the name");

      drop(listener);
      assert_eq!(
         fs::read(&path).expect("the file stayed"),
         b"not ours",
         "teardown removed a file it did not bind"
      );
   }

   #[test]
   fn a_regular_file_at_the_name_is_not_replaced() {
      let dir = temp_dir("occupied");
      let path = dir.join("discord-ipc-0");
      fs::write(&path, b"keep me").expect("write over the name");

      let listener = Listener::bind_in(std::slice::from_ref(&dir)).expect("bind elsewhere");
      assert!(listener.endpoint().ends_with("discord-ipc-1"));
      assert_eq!(
         fs::read(&path).expect("the file stayed"),
         b"keep me",
         "a file that is not a socket was cleared"
      );
   }
}
