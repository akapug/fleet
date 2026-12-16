//! The fabd flat wire's frame (gen3 fabd/wire.py `read_frame`/`write_frame`): a `u32` big-endian length, then that many
//! bytes of one UTF-8 JSON body, the length 1..=`max_frame_bytes`. fabd's server and client (fleetd-fab wire.rs) and the
//! chat room relay's fabd client (fleetd-chat relay_wire.rs) frame through these two functions.

use serde::{Deserialize, Serialize};
use std::io::{Read, Write};

/// gen3 fabd/wire.py:9 `MAX_FRAME = 16 << 20`, the bound both ends read and write under.
pub const MAX_FRAME_BYTES: usize = 16 << 20;

#[derive(Debug)]
pub enum WireFrameError {
    EmptyFrame,
    FrameTooLarge { len: usize, max: usize },
    UnexpectedEof,
    InvalidUtf8(std::string::FromUtf8Error),
    Io(std::io::Error),
    Json(serde_json::Error),
}

impl std::fmt::Display for WireFrameError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::EmptyFrame => write!(f, "wire frame length must be >= 1 byte"),
            Self::FrameTooLarge { len, max } => {
                write!(f, "wire frame length {len} exceeds max {max}")
            }
            Self::UnexpectedEof => write!(f, "unexpected EOF while reading wire frame"),
            Self::InvalidUtf8(e) => write!(f, "invalid utf-8 in frame: {e}"),
            Self::Io(e) => write!(f, "wire io error: {e}"),
            Self::Json(e) => write!(f, "wire json error: {e}"),
        }
    }
}

impl std::error::Error for WireFrameError {}

impl From<std::io::Error> for WireFrameError {
    fn from(err: std::io::Error) -> Self {
        if err.kind() == std::io::ErrorKind::UnexpectedEof {
            Self::UnexpectedEof
        } else {
            Self::Io(err)
        }
    }
}

impl From<serde_json::Error> for WireFrameError {
    fn from(err: serde_json::Error) -> Self {
        Self::Json(err)
    }
}

// ---------------------------------------------------------------------------
// u32 BE length-prefixed JSON framing (1..=max_frame_bytes)
// ---------------------------------------------------------------------------

pub fn write_frame<W: Write, T: Serialize>(
    writer: &mut W,
    value: &T,
    max_frame_bytes: usize,
) -> Result<(), WireFrameError> {
    let payload = serde_json::to_vec(value)?;
    if payload.is_empty() {
        return Err(WireFrameError::EmptyFrame);
    }
    let limit = max_frame_bytes.min(u32::MAX as usize);
    if payload.len() > limit {
        return Err(WireFrameError::FrameTooLarge { len: payload.len(), max: limit });
    }
    let len_be = (payload.len() as u32).to_be_bytes();
    writer.write_all(&len_be)?;
    writer.write_all(&payload)?;
    writer.flush()?;
    Ok(())
}

pub fn read_frame<R: Read, T: for<'de> Deserialize<'de>>(
    reader: &mut R,
    max_frame_bytes: usize,
) -> Result<T, WireFrameError> {
    let mut len_buf = [0u8; 4];
    reader.read_exact(&mut len_buf)?;
    let len = u32::from_be_bytes(len_buf) as usize;
    if len == 0 {
        return Err(WireFrameError::EmptyFrame);
    }
    if len > max_frame_bytes {
        return Err(WireFrameError::FrameTooLarge { len, max: max_frame_bytes });
    }
    let mut buf = Vec::new();
    reader.take(len as u64).read_to_end(&mut buf)?;
    if buf.len() != len {
        return Err(WireFrameError::UnexpectedEof);
    }
    let text = String::from_utf8(buf).map_err(WireFrameError::InvalidUtf8)?;
    let parsed = serde_json::from_str(&text)?;
    Ok(parsed)
}

#[cfg(test)]
mod hardening_tests {
    use super::*;

    #[test]
    fn read_frame_does_not_preallocate_unbacked_length_on_truncated_stream() {
        let header = (MAX_FRAME_BYTES as u32).to_be_bytes();
        let (res, peak) = crate::teeth::peak(|| {
            let mut slice: &[u8] = &header;
            read_frame::<_, serde_json::Value>(&mut slice, MAX_FRAME_BYTES)
        });
        assert!(matches!(res, Err(WireFrameError::UnexpectedEof)));
        assert!(
            peak < (1 << 20),
            "truncated 16 MiB frame header preallocated {peak} bytes"
        );

        let mut wire = Vec::new();
        write_frame(&mut wire, &serde_json::json!({"a": 1}), MAX_FRAME_BYTES).unwrap();
        write_frame(&mut wire, &serde_json::json!({"b": 2}), MAX_FRAME_BYTES).unwrap();
        let mut cursor: &[u8] = &wire;
        assert_eq!(
            read_frame::<_, serde_json::Value>(&mut cursor, MAX_FRAME_BYTES).unwrap(),
            serde_json::json!({"a": 1})
        );
        assert_eq!(
            read_frame::<_, serde_json::Value>(&mut cursor, MAX_FRAME_BYTES).unwrap(),
            serde_json::json!({"b": 2})
        );
        assert!(cursor.is_empty());
    }
}
