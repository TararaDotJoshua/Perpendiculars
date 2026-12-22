//! How content of any length travels: in pieces, so that the receiver knows whether it got all of
//! it, even if the sender did not know the length either.

use serde::{Deserialize, Serialize};
use std::io::{self, Read, Write};

/// Marks the end when the sender could not get everything.
const FAILED: u32 = u32::MAX;
const LARGEST_PIECE: usize = 256 << 10;

/// Sends pieces. Without [`finish`](Self::finish), the receiver takes it as a failure.
pub struct Sender<W> {
    to: W,
    piece: Vec<u8>,
}

impl<W: Write> Sender<W> {
    pub fn new(to: W) -> Self {
        Self {
            to,
            piece: Vec::new(),
        }
    }

    fn send(&mut self) -> io::Result<()> {
        if !self.piece.is_empty() {
            self.to
                .write_all(&(self.piece.len() as u32).to_le_bytes())?;
            self.to.write_all(&self.piece)?;
            self.piece.clear();
        }
        Ok(())
    }

    pub fn finish(mut self) -> io::Result<()> {
        self.send()?;
        self.to.write_all(&0_u32.to_le_bytes())?;
        self.to.flush()
    }

    pub fn fail(mut self) -> io::Result<()> {
        self.to.write_all(&FAILED.to_le_bytes())?;
        self.to.flush()
    }
}

impl<W: Write> Write for Sender<W> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let count = data.len().min(LARGEST_PIECE - self.piece.len());
        self.piece.extend_from_slice(&data[..count]);
        if self.piece.len() == LARGEST_PIECE {
            self.send()?;
        }
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.send()?;
        self.to.flush()
    }
}

/// Receives pieces, up to a limit.
pub struct Receiver<R> {
    from: R,
    /// What is left of the current piece.
    left: usize,
    /// How much may still come.
    most: u64,
    is_over: bool,
}

impl<R: Read> Receiver<R> {
    pub fn new(from: R, most: u64) -> Self {
        Self {
            from,
            left: 0,
            most,
            is_over: false,
        }
    }

    /// Everything, if it fits into memory.
    pub fn all(mut self) -> io::Result<Vec<u8>> {
        let mut all = Vec::new();
        self.read_to_end(&mut all)?;
        Ok(all)
    }
}

impl<R: Read> Read for Receiver<R> {
    fn read(&mut self, data: &mut [u8]) -> io::Result<usize> {
        if self.is_over || data.is_empty() {
            return Ok(0);
        }
        if self.left == 0 {
            let mut len = [0; 4];
            self.from.read_exact(&mut len)?;
            match u32::from_le_bytes(len) {
                0 => {
                    self.is_over = true;
                    return Ok(0);
                }
                FAILED => return Err(io::Error::other("the other side could not send all")),
                len if len as usize > LARGEST_PIECE => {
                    return Err(io::Error::other("the other side sends nonsense"));
                }
                len => self.left = len as usize,
            }
            self.most = self
                .most
                .checked_sub(self.left as u64)
                .ok_or_else(|| io::Error::other("the other side sends too much"))?;
        }
        let count = data.len().min(self.left);
        self.from.read_exact(&mut data[..count])?;
        self.left -= count;
        Ok(count)
    }
}

/// One of several files or folders. Folders come before what is in them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    /// The names on the way there, starting at the folder that all of them end up in.
    pub path: Vec<String>,
    /// Nothing for a folder.
    pub size: Option<u64>,
}

impl Entry {
    /// Whether every name is one that stays where it belongs, on the Mac and in Windows.
    pub fn is_harmless(&self) -> bool {
        const LONGEST_NAME: usize = 255;
        const DEEPEST: usize = 64;
        (1..=DEEPEST).contains(&self.path.len())
            && self.path.iter().all(|name| {
                !name.is_empty()
                    && name.len() <= LONGEST_NAME
                    && !matches!(name.as_str(), "." | "..")
                    && !name.contains(|c: char| c.is_control() || r#"/\:*?"<>|"#.contains(c))
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_arrives_whole() {
        for len in [
            0,
            1,
            LARGEST_PIECE - 1,
            LARGEST_PIECE,
            3 * LARGEST_PIECE + 5,
        ] {
            let data: Vec<u8> = (0..len).map(|i| (i * 7 % 251) as u8).collect();
            let mut wire = Vec::new();
            let mut sender = Sender::new(&mut wire);
            sender.write_all(&data).unwrap();
            sender.finish().unwrap();
            wire.extend(b"next");
            let mut wire = wire.as_slice();
            let limit = len as u64;
            assert_eq!(Receiver::new(&mut wire, limit).all().unwrap(), data);
            assert_eq!(wire, b"next");
        }
    }

    #[test]
    fn incomplete_or_too_long_content_is_an_error() {
        let mut wire = Vec::new();
        let mut sender = Sender::new(&mut wire);
        sender.write_all(&[5; 1000]).unwrap();
        sender.flush().unwrap();
        assert!(Receiver::new(wire.as_slice(), 1000).all().is_err());
        assert!(Receiver::new(wire.as_slice(), 999).all().is_err());
        sender = Sender::new(&mut wire);
        sender.fail().unwrap();
        assert!(Receiver::new(wire.as_slice(), 5000).all().is_err());
        assert!(
            Receiver::new([0xff, 0xff, 0xff, 0x7f].as_slice(), u64::MAX)
                .all()
                .is_err()
        );
    }

    #[test]
    fn names_cannot_lead_elsewhere() {
        let is_harmless = |path: &[&str]| {
            let path = path.iter().map(|&name| name.into()).collect();
            Entry { path, size: None }.is_harmless()
        };
        assert!(is_harmless(&["My files", "Übung 1.txt", ".hidden"]));
        for bad in ["", ".", "..", "a/b", "a\\b", "C:", "a\0", "a\nb"] {
            assert!(!is_harmless(&["ok", bad]), "{bad:?}");
        }
        assert!(!is_harmless(&[]));
        assert!(!is_harmless(&["a"; 65]));
        assert!(!is_harmless(&[&"x".repeat(256)]));
    }
}
