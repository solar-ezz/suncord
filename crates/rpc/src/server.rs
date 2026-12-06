//! One local endpoint, up to ten connections, and one activity per app. Only
//! the connection that set an activity can clear it, so a restarted app cannot
//! lose it to its own old socket.

use std::{
   collections::HashMap,
   io,
   panic::{
      self,
      AssertUnwindSafe,
   },
   sync::{
      Arc,
      Mutex,
      PoisonError,
      atomic::{
         AtomicU64,
         AtomicUsize,
         Ordering,
      },
   },
   time::Duration,
};

use serde_json::Value;

use crate::{
   frame::{
      self,
      FrameError,
      Opcode,
   },
   protocol::{
      self,
      Close,
      SetActivityArgs,
      code,
   },
   transport,
};

/// Discord's client libraries try ten endpoints and hold one connection each,
/// so ten is the natural ceiling.
pub const DEFAULT_MAX_CONNECTIONS: usize = 10;

/// A client that connects and never handshakes must not hold a slot.
pub const DEFAULT_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReadyUser {
   pub id:            String,
   pub username:      String,
   pub discriminator: String,
   pub avatar:        Option<String>,
}

#[derive(Clone, Debug)]
pub struct Config {
   pub max_connections:   usize,
   pub handshake_timeout: Duration,
}

impl Default for Config {
   fn default() -> Self {
      Self {
         max_connections:   DEFAULT_MAX_CONNECTIONS,
         handshake_timeout: DEFAULT_HANDSHAKE_TIMEOUT,
      }
   }
}

/// What the RPC server needs from the client it runs inside.
pub trait Sink: Send + Sync {
   /// The signed-in user. `None` refuses the handshake, as Discord does when
   /// signed out.
   fn ready(&self, client_id: &str) -> Option<ReadyUser>;

   /// The application's name as Discord knows it.
   fn application_name(&self, client_id: &str) -> Option<String>;

   /// Publishes an activity, or clears it with `None`.
   fn set_activity(&self, client_id: &str, activity: Option<Value>) -> Result<(), String>;
}

pub struct Server {
   listener: transport::Listener,
   config:   Config,
}

impl Server {
   /// Serves the endpoint [`transport::prebind`] reserved, or binds the first
   /// free one. Another process's endpoint, such as a running Discord desktop
   /// client's, is never taken over.
   pub fn bind(config: Config) -> io::Result<Self> {
      let listener = match transport::take_prebound() {
         Some(listener) => listener,
         None => transport::Listener::bind()?,
      };
      Ok(Self { listener, config })
   }

   #[must_use]
   pub fn endpoint(&self) -> &str {
      self.listener.endpoint()
   }

   /// Accepts connections until the process ends.
   pub fn serve(mut self, sink: &Arc<dyn Sink>) {
      let connections = Arc::new(Connections::default());
      loop {
         let stream = match self.listener.accept() {
            Ok(stream) => stream,
            Err(err) if err.kind() == io::ErrorKind::ConnectionAborted => continue,
            Err(err) => {
               log::warn!("rpc: accept failed: {err}");
               std::thread::sleep(Duration::from_millis(50));
               continue;
            }
         };
         let Some(permit) = connections.reserve(self.config.max_connections) else {
            let mut stream = stream;
            reject(&mut *stream, Close::too_many_connections());
            log::warn!(
               "rpc: refused a connection over the {} connection limit",
               self.config.max_connections
            );
            continue;
         };
         let sink = Arc::clone(sink);
         let config = self.config.clone();
         let shared = Arc::clone(&connections);
         let spawned = std::thread::Builder::new()
            .name("phoenix-rpc-client".to_owned())
            .spawn(move || {
               let _permit = permit;
               let outcome = panic::catch_unwind(AssertUnwindSafe(|| {
                  serve_connection(stream, &*sink, &config, &shared);
               }));
               if outcome.is_err() {
                  log::error!("rpc: a connection handler panicked");
               }
            });
         if let Err(err) = spawned {
            log::warn!("rpc: could not start a connection thread: {err}");
         }
      }
   }
}

fn serve_connection(
   mut stream: Box<dyn transport::Stream>,
   sink: &dyn Sink,
   config: &Config,
   connections: &Connections,
) {
   let handshake = match read_handshake(&mut *stream, config.handshake_timeout) {
      Ok(handshake) => handshake,
      Err(close) => {
         reject(&mut *stream, close);
         return;
      }
   };
   let client_id = handshake.client_id;
   let Some(user) = sink.ready(&client_id) else {
      log::info!("rpc: {client_id} refused, phoenix is not signed in");
      reject(&mut *stream, Close::not_signed_in());
      return;
   };
   if !send(&mut *stream, Opcode::Frame, protocol::ready(&user).as_bytes()) {
      return;
   }
   log::info!("rpc: {client_id} connected");
   let connection = connections.next.fetch_add(1, Ordering::Relaxed);

   loop {
      let frame = match frame::read(&mut *stream) {
         Ok(Some(frame)) => frame,
         Ok(None) => break,
         Err(FrameError::TooLarge { .. }) => {
            log::warn!("rpc: {client_id} sent an oversized frame");
            reject(&mut *stream, Close::frame_too_large());
            break;
         }
         Err(FrameError::UnknownOpcode(opcode)) => {
            log::warn!("rpc: {client_id} sent unknown opcode {opcode}");
            reject(&mut *stream, Close::invalid_payload("unknown opcode"));
            break;
         }
         Err(FrameError::Io(err)) => {
            log::debug!("rpc: {client_id} read ended: {err}");
            break;
         }
      };
      match frame.opcode {
         Opcode::Frame => {
            match dispatch(&frame.payload, &client_id, sink, connection, connections) {
               Ok(reply) => {
                  if !send(&mut *stream, Opcode::Frame, reply.as_bytes()) {
                     break;
                  }
               }
               Err(close) => {
                  reject(&mut *stream, close);
                  break;
               }
            }
         },
         Opcode::Ping => {
            if !send(&mut *stream, Opcode::Pong, &frame.payload) {
               break;
            }
         }
         Opcode::Pong => {},
         Opcode::Close => break,
         Opcode::Handshake => {
            reject(&mut *stream, Close::already_handshaken());
            break;
         }
      }
   }

   if let Err(message) = connections.release(&client_id, connection, sink) {
      log::warn!("rpc: {client_id} activity was not cleared on disconnect: {message}");
   }
   log::info!("rpc: {client_id} disconnected");
}

fn read_handshake(
   stream: &mut dyn transport::Stream,
   timeout: Duration,
) -> Result<protocol::Handshake, Close> {
   // One deadline for the frame: a client that sends a byte and stops must not
   // hold the slot.
   let mut reader = transport::Bounded::new(stream, timeout);
   let frame = match frame::read(&mut reader) {
      Ok(Some(frame)) => frame,
      Ok(None) => return Err(Close::invalid_payload("the connection ended")),
      Err(FrameError::TooLarge { .. }) => return Err(Close::frame_too_large()),
      Err(FrameError::UnknownOpcode(_)) => return Err(Close::invalid_payload("unknown opcode")),
      Err(FrameError::Io(err)) if err.kind() == io::ErrorKind::TimedOut => {
         return Err(Close::timeout());
      }
      Err(FrameError::Io(err)) => {
         log::debug!("rpc: reading a handshake failed: {err}");
         return Err(Close::invalid_payload("the handshake could not be read"));
      }
   };
   if frame.opcode != Opcode::Handshake {
      return Err(Close::invalid_payload("the first frame was not a handshake"));
   }
   protocol::parse_handshake(&frame.payload)
}

fn dispatch(
   payload: &[u8],
   client_id: &str,
   sink: &dyn Sink,
   connection: u64,
   connections: &Connections,
) -> Result<String, Close> {
   let command = protocol::parse_command(payload)?;
   if command.cmd == "SET_ACTIVITY" {
      return Ok(set_activity(
         &command,
         client_id,
         sink,
         connection,
         connections,
      ));
   }
   if command.cmd.len() > 64 {
      return Err(Close::invalid_payload("the command name is too long"));
   }
   log::debug!("rpc: {client_id} asked for unsupported {}", command.cmd);
   Ok(protocol::error_reply(
      &command.cmd,
      command.nonce.as_ref(),
      code::INVALID_COMMAND,
      "unsupported command",
   ))
}

fn set_activity(
   command: &protocol::Command,
   client_id: &str,
   sink: &dyn Sink,
   connection: u64,
   connections: &Connections,
) -> String {
   let Some(args) = command.args.as_ref() else {
      return invalid_activity(command, "SET_ACTIVITY needs args");
   };
   let Ok(args) = serde_json::from_value::<SetActivityArgs>(args.clone()) else {
      return invalid_activity(command, "the SET_ACTIVITY args are not an object");
   };
   if args.pid == 0 {
      return invalid_activity(command, "pid must not be zero");
   }
   let Some(activity) = args.activity else {
      if let Err(message) = connections.release(client_id, connection, sink) {
         log::warn!("rpc: {client_id} activity was not cleared: {message}");
         return invalid_activity(command, &message);
      }
      return protocol::reply("SET_ACTIVITY", command.nonce.as_ref(), &Value::Null);
   };
   if let Err(invalid) = activity.validate() {
      log::info!("rpc: {client_id} sent an invalid activity: {invalid}");
      return invalid_activity(command, &invalid.to_string());
   }
   let name = sink.application_name(client_id);
   let presence = activity.presence(client_id, name);
   if let Err(message) = connections.claim(client_id, connection, sink, presence.clone()) {
      log::warn!("rpc: {client_id} activity was not shown: {message}");
      return protocol::error_reply(
         "SET_ACTIVITY",
         command.nonce.as_ref(),
         code::INVALID_PAYLOAD,
         &message,
      );
   }
   protocol::reply("SET_ACTIVITY", command.nonce.as_ref(), &presence)
}

fn invalid_activity(command: &protocol::Command, message: &str) -> String {
   protocol::error_reply(
      "SET_ACTIVITY",
      command.nonce.as_ref(),
      code::INVALID_PAYLOAD,
      message,
   )
}

fn send(stream: &mut dyn transport::Stream, opcode: Opcode, payload: &[u8]) -> bool {
   frame::write(stream, opcode, payload).is_ok()
}

fn reject(stream: &mut dyn transport::Stream, close: Close) {
   let _ = frame::write(stream, Opcode::Close, protocol::close(close).as_bytes());
}

#[derive(Default)]
struct Connections {
   open:   AtomicUsize,
   next:   AtomicU64,
   owners: Mutex<HashMap<String, u64>>,
}

impl Connections {
   /// Takes one of `max` slots, or returns `None` when they are all used.
   fn reserve(self: &Arc<Self>, max: usize) -> Option<Permit> {
      self
         .open
         .try_update(Ordering::AcqRel, Ordering::Relaxed, |open| {
            (open < max).then_some(open + 1)
         })
         .ok()?;
      Some(Permit {
         connections: Arc::clone(self),
      })
   }

   /// Sets `connection` as the owner and publishes in one step, so a superseded
   /// connection's clear cannot land after the new activity.
   #[expect(
      clippy::significant_drop_tightening,
      reason = "the ownership change and the sink call have to be one step"
   )]
   fn claim(
      &self,
      client_id: &str,
      connection: u64,
      sink: &dyn Sink,
      activity: Value,
   ) -> Result<(), String> {
      let mut owners = self.owners.lock().unwrap_or_else(PoisonError::into_inner);
      sink.set_activity(client_id, Some(activity))?;
      owners.insert(client_id.to_owned(), connection);
      Ok(())
   }

   /// Clears `client_id` when `connection` still owns it, in one step with the
   /// ownership check. The owner stays recorded if the sink refuses the clear,
   /// so the client can retry instead of the activity being stranded.
   #[expect(
      clippy::significant_drop_tightening,
      reason = "the ownership check and the sink call have to be one step"
   )]
   fn release(&self, client_id: &str, connection: u64, sink: &dyn Sink) -> Result<(), String> {
      let mut owners = self.owners.lock().unwrap_or_else(PoisonError::into_inner);
      if owners.get(client_id) != Some(&connection) {
         return Ok(());
      }
      sink.set_activity(client_id, None)?;
      owners.remove(client_id);
      Ok(())
   }
}

struct Permit {
   connections: Arc<Connections>,
}

impl Drop for Permit {
   fn drop(&mut self) {
      self.connections.open.fetch_sub(1, Ordering::AcqRel);
   }
}

#[cfg(test)]
mod tests {
   use std::sync::{
      Arc,
      Mutex,
      PoisonError,
   };

   use serde_json::json;

   use super::*;

   #[derive(Default)]
   struct Recording {
      user:   Option<ReadyUser>,
      name:   Option<String>,
      calls:  Mutex<Vec<(String, Option<Value>)>>,
      failed: bool,
   }

   impl Sink for Recording {
      fn ready(&self, _client_id: &str) -> Option<ReadyUser> {
         self.user.clone()
      }

      fn application_name(&self, _client_id: &str) -> Option<String> {
         self.name.clone()
      }

      fn set_activity(&self, client_id: &str, activity: Option<Value>) -> Result<(), String> {
         if self.failed {
            return Err("not now".to_owned());
         }
         self
            .calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((client_id.to_owned(), activity));
         Ok(())
      }
   }

   fn command(payload: &Value) -> Vec<u8> {
      serde_json::to_vec(payload).unwrap()
   }

   #[test]
   fn a_zero_pid_is_rejected() {
      let sink = Recording::default();
      let connections = Connections::default();
      let reply = dispatch(
         &command(&json!({
            "cmd": "SET_ACTIVITY",
            "args": { "pid": 0, "activity": null },
         })),
         "123",
         &sink,
         1,
         &connections,
      )
      .unwrap();
      let reply: Value = serde_json::from_str(&reply).unwrap();
      assert_eq!(reply["evt"], "ERROR");
   }

   #[test]
   fn a_sink_failure_is_reported_and_keeps_no_ownership() {
      let sink = Recording {
         failed: true,
         ..Recording::default()
      };
      let connections = Connections::default();
      let reply = dispatch(
         &command(&json!({
            "cmd": "SET_ACTIVITY",
            "args": { "pid": 42, "activity": { "details": "Testing" } },
         })),
         "123",
         &sink,
         1,
         &connections,
      )
      .unwrap();
      let reply: Value = serde_json::from_str(&reply).unwrap();
      assert_eq!(reply["evt"], "ERROR");
      assert!(
         connections
            .owners
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_empty(),
         "a rejected activity left an owner behind"
      );
   }

   #[test]
   fn a_refused_clear_keeps_the_owner() {
      let sink = Recording {
         failed: true,
         ..Recording::default()
      };
      let connections = Connections::default();
      connections
         .owners
         .lock()
         .unwrap_or_else(PoisonError::into_inner)
         .insert("123".to_owned(), 1);
      let reply = dispatch(
         &command(&json!({
            "cmd": "SET_ACTIVITY",
            "args": { "pid": 42, "activity": null },
         })),
         "123",
         &sink,
         1,
         &connections,
      )
      .unwrap();
      let reply: Value = serde_json::from_str(&reply).unwrap();
      assert_eq!(reply["evt"], "ERROR");
      assert_eq!(
         connections
            .owners
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get("123"),
         Some(&1),
         "a refused clear dropped the owner, so nothing retries it"
      );
   }

   #[test]
   fn the_connection_limit_is_enforced() {
      let connections = Arc::new(Connections::default());
      let first = connections.reserve(2).unwrap();
      let second = connections.reserve(2).unwrap();
      assert!(connections.reserve(2).is_none());
      drop(first);
      assert!(connections.reserve(2).is_some());
      drop(second);
   }

   /// One byte of a frame, then silence, which is what a client that stalls its
   /// handshake looks like to the reader.
   struct OneByte {
      sent: bool,
   }

   impl io::Read for OneByte {
      fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
         if self.sent || buffer.is_empty() {
            return Ok(0);
         }
         self.sent = true;
         buffer[0] = 1;
         Ok(1)
      }
   }

   impl io::Write for OneByte {
      fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
         Ok(buffer.len())
      }

      fn flush(&mut self) -> io::Result<()> {
         Ok(())
      }
   }

   impl transport::Stream for OneByte {
      fn wait_readable(&mut self, _timeout: Duration) -> io::Result<bool> {
         Ok(!self.sent)
      }

      fn peer(&self) -> io::Result<(u32, u32)> {
         Ok((0, 0))
      }
   }

   #[test]
   fn a_handshake_that_stalls_mid_frame_times_out() {
      let mut stream = OneByte { sent: false };
      let close = read_handshake(&mut stream, Duration::from_secs(10)).expect_err("a timeout");
      assert_eq!(close, Close::timeout());
   }
}
