//! The JSON Discord's RPC libraries send after the handshake, and the replies
//! this server sends back.

use serde::Deserialize;
use serde_json::Value;

use crate::{
   activity::Activity,
   server::ReadyUser,
};

/// The only RPC version Discord's documentation lists as current.
pub const RPC_VERSION: u32 = 1;

/// A snowflake application id at its longest.
pub const MAX_CLIENT_ID_LEN: usize = 20;

/// Error codes Discord's RPC uses. The 4000s are command and payload errors;
/// 1000 to 1006 are socket closes.
pub mod code {
   pub const INVALID_PAYLOAD: u16 = 4000;
   pub const INVALID_COMMAND: u16 = 4002;
   pub const INVALID_CLIENT_ID: u16 = 4004;
   pub const INVALID_USER: u16 = 4005;
}

/// A reason to tell the client and to close its connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Close {
   pub code:    u16,
   pub message: &'static str,
}

impl Close {
   #[must_use]
   pub const fn new(code: u16, message: &'static str) -> Self {
      Self { code, message }
   }

   #[must_use]
   pub const fn invalid_payload(message: &'static str) -> Self {
      Self::new(code::INVALID_PAYLOAD, message)
   }

   #[must_use]
   pub const fn invalid_client_id() -> Self {
      Self::new(code::INVALID_CLIENT_ID, "invalid client id")
   }

   #[must_use]
   pub const fn unsupported_version() -> Self {
      Self::invalid_payload("unsupported rpc version")
   }

   #[must_use]
   pub const fn not_signed_in() -> Self {
      Self::new(code::INVALID_USER, "phoenix is not signed in")
   }

   #[must_use]
   pub const fn timeout() -> Self {
      Self::invalid_payload("the handshake timed out")
   }

   #[must_use]
   pub const fn too_many_connections() -> Self {
      Self::invalid_payload("too many rpc connections")
   }

   #[must_use]
   pub const fn frame_too_large() -> Self {
      Self::invalid_payload("the frame is too large")
   }

   #[must_use]
   pub const fn already_handshaken() -> Self {
      Self::invalid_payload("this connection already handshook")
   }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct Handshake {
   pub v:         u32,
   pub client_id: String,
}

pub fn parse_handshake(payload: &[u8]) -> Result<Handshake, Close> {
   let handshake: Handshake = serde_json::from_slice(payload)
      .map_err(|_| Close::invalid_payload("the handshake is not JSON"))?;
   if handshake.v != RPC_VERSION {
      return Err(Close::unsupported_version());
   }
   if !is_client_id(&handshake.client_id) {
      return Err(Close::invalid_client_id());
   }
   Ok(handshake)
}

/// Application ids are snowflakes: decimal digits, at most 20 of them.
#[must_use]
pub fn is_client_id(client_id: &str) -> bool {
   !client_id.is_empty()
      && client_id.len() <= MAX_CLIENT_ID_LEN
      && client_id.bytes().all(|byte| byte.is_ascii_digit())
}

#[derive(Clone, Debug, Deserialize)]
pub struct Command {
   pub cmd:   String,
   #[serde(default)]
   pub args:  Option<Value>,
   #[serde(default)]
   pub nonce: Option<Value>,
}

pub fn parse_command(payload: &[u8]) -> Result<Command, Close> {
   serde_json::from_slice(payload).map_err(|_| Close::invalid_payload("the frame is not a command"))
}

#[derive(Clone, Debug, Deserialize)]
pub struct SetActivityArgs {
   pub pid: u32,
   #[serde(default)]
   pub activity: Option<Activity>,
}

/// Discord's `READY` dispatch, the first frame after a successful handshake.
#[must_use]
pub fn ready(user: &ReadyUser) -> String {
   serde_json::json!({
      "cmd": "DISPATCH",
      "evt": "READY",
      "data": {
         "v": RPC_VERSION,
         "config": {
            "cdn_host": "cdn.discordapp.com",
            "api_endpoint": "//discord.com/api",
            "environment": "production",
         },
         "user": {
            "id": user.id,
            "username": user.username,
            "discriminator": user.discriminator,
            "avatar": user.avatar,
         },
      },
   })
   .to_string()
}

/// A successful command reply, carrying the request's nonce so the client can
/// pair it with its call.
#[must_use]
pub fn reply(cmd: &str, nonce: Option<&Value>, data: &Value) -> String {
   serde_json::json!({
      "cmd": cmd,
      "evt": null,
      "nonce": nonce,
      "data": data,
   })
   .to_string()
}

#[must_use]
pub fn error_reply(cmd: &str, nonce: Option<&Value>, code: u16, message: &str) -> String {
   serde_json::json!({
      "cmd": cmd,
      "evt": "ERROR",
      "nonce": nonce,
      "data": {
         "code": code,
         "message": message,
      },
   })
   .to_string()
}

/// The payload of a `CLOSE` frame, sent before the connection goes away.
#[must_use]
pub fn close(close: Close) -> String {
   serde_json::json!({
      "code": close.code,
      "message": close.message,
   })
   .to_string()
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn accepts_a_documented_handshake() {
      let handshake = parse_handshake(br#"{"v":1,"client_id":"123456789012345678"}"#).unwrap();
      assert_eq!(handshake.client_id, "123456789012345678");
   }

   #[test]
   fn refuses_another_rpc_version() {
      assert_eq!(
         parse_handshake(br#"{"v":2,"client_id":"1"}"#),
         Err(Close::unsupported_version())
      );
   }

   #[test]
   fn refuses_a_client_id_that_is_not_a_snowflake() {
      for payload in [
         &br#"{"v":1,"client_id":""}"#[..],
         &br#"{"v":1,"client_id":"abc"}"#[..],
         &br#"{"v":1,"client_id":"123456789012345678901"}"#[..],
      ] {
         assert_eq!(parse_handshake(payload), Err(Close::invalid_client_id()));
      }
   }

   #[test]
   fn refuses_a_handshake_that_is_not_json() {
      assert_eq!(
         parse_handshake(b"hello"),
         Err(Close::invalid_payload("the handshake is not JSON"))
      );
   }

   #[test]
   fn ready_names_the_signed_in_user() {
      let user = ReadyUser {
         id:            "1".to_owned(),
         username:      "owner".to_owned(),
         discriminator: "0".to_owned(),
         avatar:        None,
      };
      let ready: Value = serde_json::from_str(&ready(&user)).unwrap();
      assert_eq!(ready["cmd"], "DISPATCH");
      assert_eq!(ready["evt"], "READY");
      assert_eq!(ready["data"]["user"]["username"], "owner");
   }
}
