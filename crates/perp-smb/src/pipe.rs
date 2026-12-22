//! The pipe of the "server service", with which clients ask for the list of shares (MS-SRVS).
//! Everything else that this service can do is refused.

use crate::status::Status;
use crate::wire::{Fields, Put, Result, set};

/// What clients call it.
pub const NAME: &str = "srvsvc";

/// Kinds of packets.
const REQUEST: u8 = 0;
const RESPONSE: u8 = 2;
const FAULT: u8 = 3;
const BIND: u8 = 11;
const BIND_ACCEPTED: u8 = 12;

/// Length of the header in front of all packets.
const HEADER: usize = 16;
const MAX_PACKET: u16 = 4280;

/// The name of the encoding that everybody knows, and its version.
const ENCODING: [u8; 20] = [
    0x04, 0x5d, 0x88, 0x8a, 0xeb, 0x1c, 0xc9, 0x11, 0x9f, 0xe8, 0x08, 0x00, 0x2b, 0x10, 0x48, 0x60,
    0x02, 0x00, 0x00, 0x00,
];

const LIST_SHARES: u16 = 15;
const UNKNOWN_CALL: u32 = 0x1c01_0002;
const UNKNOWN_LEVEL: u32 = 124;

/// Any number but 0 stands for "it follows".
const POINTER: u32 = 0x2_0000;

const DISK: u32 = 0;
const HIDDEN_PIPES: u32 = 0x8000_0003;

/// One client's end of the pipe.
#[derive(Default)]
pub struct Pipe {
    /// What the client has not read yet.
    answer: Vec<u8>,
}

impl Pipe {
    /// Takes a packet and has the answer ready.
    pub fn write(&mut self, packet: &[u8], share: &str) -> Result<()> {
        self.answer = answer(packet, share)?;
        Ok(())
    }

    /// Up to `max` bytes of the answer, and whether there are more.
    pub fn read(&mut self, max: usize) -> Result<(Vec<u8>, bool)> {
        if self.answer.is_empty() {
            return Err(Status::PIPE_EMPTY);
        }
        let rest = self.answer.split_off(max.min(self.answer.len()));
        let part = std::mem::replace(&mut self.answer, rest);
        Ok((part, !self.answer.is_empty()))
    }
}

fn answer(packet: &[u8], share: &str) -> Result<Vec<u8>> {
    let fields = Fields(packet);
    if fields.u8(0)? != 5 {
        return Err(Status::INVALID_PARAMETER);
    }
    let mut out = vec![5, 0, 0, 3, 0x10, 0, 0, 0];
    out.zeros(4);
    out.u32(fields.u32(12)?);
    let kind = match fields.u8(2)? {
        BIND => {
            accept(fields, &mut out)?;
            BIND_ACCEPTED
        }
        REQUEST => call(fields, &mut out, share)?,
        _ => return Err(Status::INVALID_PARAMETER),
    };
    out[2] = kind;
    let len = out.len() as u16;
    set(&mut out, 8, &len.to_le_bytes());
    Ok(out)
}

/// Agrees on an encoding.
fn accept(fields: Fields<'_>, out: &mut Vec<u8>) -> Result<()> {
    out.u16(MAX_PACKET);
    out.u16(MAX_PACKET);
    // Any number will do for the group of connections.
    out.u32(1);
    let name = format!("\\PIPE\\{NAME}\0");
    out.u16(name.len() as u16);
    out.bytes(name.as_bytes());
    out.align(0, 4);

    let count = fields.u8(HEADER + 8)?;
    out.u32(count.into());
    let mut at = HEADER + 12;
    for _ in 0..count {
        let encodings = usize::from(fields.u8(at + 2)?);
        let offered = fields.bytes(at + 24, encodings * ENCODING.len())?;
        if offered.chunks(ENCODING.len()).any(|it| it == ENCODING) {
            out.u32(0);
            out.bytes(&ENCODING);
        } else {
            // Refused, because we do not know the encoding.
            out.u16(2);
            out.u16(2);
            out.zeros(ENCODING.len());
        }
        at += 24 + offered.len();
    }
    Ok(())
}

fn call(fields: Fields<'_>, out: &mut Vec<u8>, share: &str) -> Result<u8> {
    let context = fields.u16(HEADER + 4)?;
    let number = fields.u16(HEADER + 6)?;
    // How long the rest is, which is only a hint.
    out.u32(0);
    out.u16(context);
    out.u16(0);
    if number != LIST_SHARES {
        out.u32(UNKNOWN_CALL);
        out.u32(0);
        return Ok(FAULT);
    }

    let arguments = HEADER + 8;
    let mut at = arguments + 4;
    // The name of the server, which can be missing.
    if fields.u32(arguments)? != 0 {
        let len = fields.u32(at + 8)? as usize;
        let len = len.checked_mul(2).ok_or(Status::INVALID_PARAMETER)?;
        fields.bytes(at + 12, len)?;
        at += 12 + len.next_multiple_of(4);
    }
    let level = fields.u32(at)?;
    // An empty list to put the answer in, which can be missing
    at += 8;
    if fields.u32(at)? != 0 {
        at += 8;
        if fields.u32(at)? != 0 {
            return Err(Status::INVALID_PARAMETER);
        }
    }
    // After the size that the client would like, there is a place to continue from.
    let can_continue = fields.u32(at + 8)? != 0;

    out.u32(level);
    out.u32(level);
    let error = if level == 1 {
        put_shares(out, share);
        0
    } else {
        // An empty list, whose length is 0
        out.zeros(8);
        UNKNOWN_LEVEL
    };
    // There is nothing to continue with, but the place for it has to be there again.
    if can_continue {
        out.u32(POINTER);
    }
    out.u32(0);
    out.u32(error);
    Ok(RESPONSE)
}

/// The list, and how long it is.
fn put_shares(out: &mut Vec<u8>, share: &str) {
    let shares = [
        (share, DISK, "Files of the Mac"),
        ("IPC$", HIDDEN_PIPES, ""),
    ];
    let count = shares.len() as u32;
    out.u32(POINTER);
    out.u32(count);
    out.u32(POINTER);
    out.u32(count);
    for (_, kind, _) in shares {
        out.u32(POINTER);
        out.u32(kind);
        out.u32(POINTER);
    }
    for text in shares.iter().flat_map(|(name, _, note)| [name, note]) {
        let len = text.encode_utf16().count() as u32 + 1;
        out.u32(len);
        out.u32(0);
        out.u32(len);
        out.utf16(text);
        out.u16(0);
        out.align(0, 4);
    }
    out.u32(count);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::{text, utf16};

    fn packet(kind: u8, body: &[u8]) -> Vec<u8> {
        let mut packet = vec![5, 0, kind, 3, 0x10, 0, 0, 0];
        packet.u16((HEADER + body.len()) as u16);
        packet.u16(0);
        packet.u32(77);
        packet.bytes(body);
        packet
    }

    fn list(level: u32, resume: u32) -> Vec<u8> {
        let mut body = vec![0; 4];
        body.u16(0);
        body.u16(LIST_SHARES);
        body.u32(1);
        for number in [5, 0, 5] {
            body.u32(number);
        }
        body.utf16("\\\\me\0");
        body.align(0, 4);
        body.u32(level);
        body.u32(level);
        body.u32(POINTER);
        body.zeros(8);
        body.u32(u32::MAX);
        body.u32(resume);
        body.zeros(4);
        packet(REQUEST, &body)
    }

    #[test]
    fn the_share_is_listed() {
        let mut pipe = Pipe::default();
        assert_eq!(pipe.read(10), Err(Status::PIPE_EMPTY));
        pipe.write(&list(1, 0), "Mac").unwrap();
        let (first, more) = pipe.read(20).unwrap();
        assert!(more && first.len() == 20);
        let (rest, more) = pipe.read(1000).unwrap();
        assert!(!more);
        let answer = [first, rest].concat();
        assert_eq!(answer[2], RESPONSE);
        assert_eq!(Fields(&answer).u16(8), Ok(answer.len() as u16));
        assert_eq!(Fields(&answer).u32(12), Ok(77));
        assert!(answer.windows(8).any(|it| it == utf16("Mac\0")));
        assert!(answer.ends_with(&[2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]));

        pipe.write(&list(1, 5), "Mac").unwrap();
        let (answer, _) = pipe.read(1000).unwrap();
        assert!(answer.ends_with(&[2, 0, 0, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0]));

        pipe.write(&list(502, 0), "Mac").unwrap();
        let (answer, _) = pipe.read(1000).unwrap();
        assert!(answer.ends_with(&[UNKNOWN_LEVEL as u8, 0, 0, 0]));
        assert!(text(&answer[..4]).is_some());
    }

    #[test]
    fn only_the_known_encoding_is_accepted() {
        let mut body = vec![0; 8];
        body.u32(2);
        for encoding in [[7; 20], ENCODING] {
            body.zeros(2);
            body.u16(1);
            body.zeros(20);
            body.bytes(&encoding);
        }
        let answer = answer(&packet(BIND, &body), "Mac").unwrap();
        assert_eq!(answer[2], BIND_ACCEPTED);
        let results = &answer[answer.len() - 48..];
        assert_eq!(results[..4], [2, 0, 2, 0]);
        assert_eq!(results[24..28], [0; 4]);
        assert_eq!(results[28..], ENCODING);
    }

    #[test]
    fn broken_packets_are_refused() {
        for packet in [list(1, 0), packet(BIND, &[255; 40])] {
            for len in 0..packet.len().min(52) {
                assert!(answer(&packet[..len], "Mac").is_err());
            }
        }
        assert_eq!(answer(&packet(REQUEST, &[0; 8]), "Mac").unwrap()[2], FAULT);
    }
}
