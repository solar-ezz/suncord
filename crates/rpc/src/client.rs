//! A small protocol-level client, the equivalent of an application using
//! Discord's RPC libraries. The integration tests drive the server with it.

use std::{
   io,
   time::Duration,
};

use serde_json::Value;

use crate::{
   frame::{
      self,
      FrameError,
      Opcode,
   },
   protocol,
   transport::{
      self,
      Bounded,
      Stream,
   },
};

pub struct Client {
   stream:  Box<dyn Stream>,
   /// How long a reply may take. `None` waits forever, which is right for a
   /// test and wrong for a worker that must not stall behind its host.
   timeout: Option<Duration>,
}

impl Client {
   pub fn connect(endpoint: &str) -> io::Result<Self> {
      Ok(Self {
         stream:  transport::connect(endpoint)?,
         timeout: None,
      })
   }

   /// Gives up on a reply after `timeout`, so a host that accepts a command and
   /// stops answering cannot hold the caller.
   pub const fn set_reply_timeout(&mut self, timeout: Duration) {
      self.timeout = Some(timeout);
   }

   /// The process on the other end, for a host that must be this process.
   pub fn peer_pid(&self) -> io::Result<u32> {
      self.stream.peer().map(|(_, pid)| pid)
   }

   /// Sends the documented handshake and returns the `READY` dispatch.
   pub fn handshake(&mut self, client_id: &str) -> io::Result<Value> {
      let payload = serde_json::json!({
         "v": protocol::RPC_VERSION,
         "client_id": client_id,
      })
      .to_string();
      self.send(Opcode::Handshake, payload.as_bytes())?;
      self.recv_frame()
   }

   /// Sends a command with a fresh nonce and returns the reply. Discord's own
   /// libraries raise on an `ERROR` frame, so a refusal is an error here too.
   pub fn command(&mut self, cmd: &str, args: &Value) -> io::Result<Value> {
      static NONCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
      let nonce = NONCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
      let payload = serde_json::json!({
         "cmd": cmd,
         "args": args,
         "nonce": nonce.to_string(),
      });
      self.send(
         Opcode::Frame,
         &serde_json::to_vec(&payload).map_err(invalid_data)?,
      )?;
      let reply = self.recv_frame()?;
      if reply.get("evt").and_then(Value::as_str) == Some("ERROR") {
         let data = reply
            .get("data")
            .map_or_else(|| "no error data".to_owned(), Value::to_string);
         return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("the host refused {cmd}: {data}"),
         ));
      }
      Ok(reply)
   }

   pub fn ping(&mut self, payload: &[u8]) -> io::Result<Vec<u8>> {
      self.send(Opcode::Ping, payload)?;
      let (opcode, body) = self.recv()?;
      if opcode != Opcode::Pong {
         return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the server did not answer a ping with a pong",
         ));
      }
      Ok(body)
   }

   pub fn send(&mut self, opcode: Opcode, payload: &[u8]) -> io::Result<()> {
      frame::write(&mut *self.stream, opcode, payload).map_err(invalid_data)
   }

   pub fn recv(&mut self) -> io::Result<(Opcode, Vec<u8>)> {
      let timeout = self.timeout;
      let frame = match timeout {
         Some(timeout) => frame::read(&mut Bounded::new(&mut *self.stream, timeout)),
         None => frame::read(&mut *self.stream),
      };
      match frame {
         Ok(Some(frame)) => Ok((frame.opcode, frame.payload)),
         Ok(None) => Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "the server closed the connection",
         )),
         Err(FrameError::Io(err)) => Err(err),
         Err(err) => Err(invalid_data(err)),
      }
   }

   fn recv_frame(&mut self) -> io::Result<Value> {
      let (opcode, payload) = self.recv()?;
      if opcode != Opcode::Frame {
         return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("expected a frame, got opcode {}", opcode.as_u32()),
         ));
      }
      serde_json::from_slice(&payload).map_err(invalid_data)
   }
}

fn invalid_data(err: impl std::fmt::Display) -> io::Error {
   io::Error::new(io::ErrorKind::InvalidData, err.to_string())
}
