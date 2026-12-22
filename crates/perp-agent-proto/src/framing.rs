//! Newline-delimited JSON with a size limit.

use serde::Serialize;
use serde::de::DeserializeOwned;
use std::io::{self, BufRead, Read, Write};

/// Far above any real message; stops a broken peer from exhausting memory.
pub const MAX_MESSAGE_BYTES: usize = 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum FrameError {
    #[error("the connection failed: {0}")]
    Io(#[from] io::Error),
    #[error("received a malformed message: {0}")]
    Json(#[from] serde_json::Error),
    #[error("received a message over {MAX_MESSAGE_BYTES} bytes")]
    TooLong,
    #[error("the connection closed in the middle of a message")]
    Truncated,
}

pub fn encode(message: &impl Serialize) -> Vec<u8> {
    // Our message types have string keys and no fallible `Serialize` impls.
    let mut line = serde_json::to_vec(message).expect("protocol messages always serialize");
    line.push(b'\n');
    line
}

pub fn write(writer: &mut impl Write, message: &impl Serialize) -> io::Result<()> {
    writer.write_all(&encode(message))?;
    writer.flush()
}

/// Reads one message, or `None` if the peer closed the connection cleanly.
pub fn read<T: DeserializeOwned>(reader: &mut impl BufRead) -> Result<Option<T>, FrameError> {
    let mut line = Vec::new();
    reader
        .take(MAX_MESSAGE_BYTES as u64 + 1)
        .read_until(b'\n', &mut line)?;
    match decode_line(&line)? {
        Some(message) => Ok(Some(serde_json::from_slice(message)?)),
        None => Ok(None),
    }
}

/// Checks a line read with a limit of [`MAX_MESSAGE_BYTES`]` + 1` and strips its newline.
pub fn decode_line(line: &[u8]) -> Result<Option<&[u8]>, FrameError> {
    match line.split_last() {
        None => Ok(None),
        Some((b'\n', message)) => Ok(Some(message)),
        Some(_) if line.len() > MAX_MESSAGE_BYTES => Err(FrameError::TooLong),
        Some(_) => Err(FrameError::Truncated),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_several_messages() {
        let mut bytes = encode(&"one\nline");
        bytes.extend(encode(&"two"));
        let mut reader = bytes.as_slice();
        assert_eq!(read(&mut reader).unwrap(), Some("one\nline".to_owned()));
        assert_eq!(read(&mut reader).unwrap(), Some("two".to_owned()));
        assert_eq!(read::<String>(&mut reader).unwrap(), None);
    }

    #[test]
    fn rejects_truncated_and_oversized_messages() {
        assert!(matches!(
            read::<String>(&mut b"\"half".as_slice()),
            Err(FrameError::Truncated)
        ));
        let huge = vec![b'x'; MAX_MESSAGE_BYTES * 2];
        assert!(matches!(
            read::<String>(&mut huge.as_slice()),
            Err(FrameError::TooLong)
        ));
        assert!(matches!(
            read::<String>(&mut b"nope\n".as_slice()),
            Err(FrameError::Json(_))
        ));
    }
}
