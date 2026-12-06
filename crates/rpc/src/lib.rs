//! Discord RPC's local IPC endpoint for Desktop Phoenix.
//!
//! Applications look for `discord-ipc-{0..9}`, handshake with their id and
//! send `SET_ACTIVITY`. This crate serves the handshake and `READY`, activity
//! set and clear, `PING`/`PONG` and `CLOSE`; other commands get Discord's
//! `4002`. It skips an endpoint another client owns and prebind keeps the
//! lowest free one for Phoenix.

pub mod activity;
pub mod client;
pub mod frame;
pub mod protocol;
pub mod server;
pub mod transport;
