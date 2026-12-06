//! Discord's IPC framing: a little-endian `u32` opcode, a little-endian `u32`
//! payload length, then the JSON payload.

use std::io::{
   self,
   Read,
   Write,
};

/// A frame header is two `u32`s.
pub const HEADER_LEN: usize = 8;

/// Discord's own client libraries send and buffer 64 KiB frames, so a longer
/// one is refused before it is read into memory.
pub const MAX_FRAME_LEN: usize = 64 * 1024;

/// The opcodes Discord's local RPC server defines.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum Opcode {
   Handshake = 0,
   Frame = 1,
   Close = 2,
   Ping = 3,
   Pong = 4,
}

impl Opcode {
   #[must_use]
   pub const fn as_u32(self) -> u32 {
      self as u32
   }

   pub const fn from_u32(value: u32) -> Result<Self, FrameError> {
      match value {
         0 => Ok(Self::Handshake),
         1 => Ok(Self::Frame),
         2 => Ok(Self::Close),
         3 => Ok(Self::Ping),
         4 => Ok(Self::Pong),
         other => Err(FrameError::UnknownOpcode(other)),
      }
   }
}

#[derive(Debug, flub::Error)]
pub enum FrameError {
   #[error("ipc: {0}")]
   Io(io::Error),
   #[error("ipc: a {len} byte frame is over the {MAX_FRAME_LEN} byte limit")]
   TooLarge { len: u32 },
   #[error("ipc: unknown opcode {0}")]
   UnknownOpcode(u32),
}

impl From<io::Error> for FrameError {
   fn from(err: io::Error) -> Self {
      Self::Io(err)
   }
}

pub struct Frame {
   pub opcode:  Opcode,
   pub payload: Vec<u8>,
}

/// Reads one frame. `Ok(None)` is a clean end of stream before a header, which
/// is how a client that closed normally looks.
pub fn read<R: Read + ?Sized>(reader: &mut R) -> Result<Option<Frame>, FrameError> {
   let Some(header) = read_header(reader)? else {
      return Ok(None);
   };
   let opcode = Opcode::from_u32(u32::from_le_bytes([header[0], header[1], header[2], header[3]]))?;
   let len = u32::from_le_bytes([header[4], header[5], header[6], header[7]]);
   if usize::try_from(len).unwrap_or(usize::MAX) > MAX_FRAME_LEN {
      return Err(FrameError::TooLarge { len });
   }
   let mut payload = vec![0u8; usize::try_from(len).unwrap_or(0)];
   reader.read_exact(&mut payload)?;
   Ok(Some(Frame { opcode, payload }))
}

fn read_header<R: Read + ?Sized>(reader: &mut R) -> Result<Option<[u8; HEADER_LEN]>, FrameError> {
   let mut header = [0u8; HEADER_LEN];
   loop {
      match reader.read(&mut header[..1]) {
         Ok(0) => return Ok(None),
         Ok(_) => break,
         Err(err) if err.kind() == io::ErrorKind::Interrupted => {},
         Err(err) => return Err(err.into()),
      }
   }
   reader.read_exact(&mut header[1..])?;
   Ok(Some(header))
}

pub fn write<W: Write + ?Sized>(
   writer: &mut W,
   opcode: Opcode,
   payload: &[u8],
) -> Result<(), FrameError> {
   let len = u32::try_from(payload.len()).map_err(|_| FrameError::TooLarge {
      len: u32::MAX,
   })?;
   let mut header = [0u8; HEADER_LEN];
   header[..4].copy_from_slice(&opcode.as_u32().to_le_bytes());
   header[4..].copy_from_slice(&len.to_le_bytes());
   writer.write_all(&header)?;
   writer.write_all(payload)?;
   writer.flush()?;
   Ok(())
}

#[cfg(test)]
mod tests {
   use std::io::Cursor;

   use super::*;

   #[test]
   fn round_trips_every_opcode() {
      for opcode in [
         Opcode::Handshake,
         Opcode::Frame,
         Opcode::Close,
         Opcode::Ping,
         Opcode::Pong,
      ] {
         let mut bytes = Vec::new();
         write(&mut bytes, opcode, br#"{"v":1}"#).unwrap();
         let frame = read(&mut Cursor::new(bytes)).unwrap().unwrap();
         assert_eq!(frame.opcode, opcode);
         assert_eq!(frame.payload, br#"{"v":1}"#);
      }
   }

   #[test]
   fn reads_a_clean_end_of_stream_as_none() {
      assert!(read(&mut Cursor::new(Vec::new())).unwrap().is_none());
   }

   #[test]
   fn reports_a_truncated_header() {
      let mut cursor = Cursor::new(vec![0u8; 3]);
      assert!(matches!(read(&mut cursor), Err(FrameError::Io(_))));
   }

   #[test]
   fn refuses_an_oversized_frame_before_reading_it() {
      let mut bytes = Vec::new();
      bytes.extend_from_slice(&1u32.to_le_bytes());
      bytes.extend_from_slice(&(u32::try_from(MAX_FRAME_LEN + 1).unwrap()).to_le_bytes());
      assert!(matches!(
         read(&mut Cursor::new(bytes)),
         Err(FrameError::TooLarge { .. })
      ));
   }

   #[test]
   fn reports_an_unknown_opcode() {
      let mut bytes = Vec::new();
      bytes.extend_from_slice(&9u32.to_le_bytes());
      bytes.extend_from_slice(&0u32.to_le_bytes());
      assert!(matches!(
         read(&mut Cursor::new(bytes)),
         Err(FrameError::UnknownOpcode(9))
      ));
   }
}
