//! How messages are read and put together. All numbers are little-endian.

use crate::status::Status;

pub type Result<T> = std::result::Result<T, Status>;

/// Bytes from the guest, which may lie about its lengths and offsets.
#[derive(Clone, Copy)]
pub struct Fields<'a>(pub &'a [u8]);

impl<'a> Fields<'a> {
    pub fn array<const N: usize>(self, at: usize) -> Result<[u8; N]> {
        let bytes = self.bytes(at, N)?;
        bytes.try_into().map_err(|_| Status::INVALID_PARAMETER)
    }

    pub fn u8(self, at: usize) -> Result<u8> {
        Ok(u8::from_le_bytes(self.array(at)?))
    }

    pub fn u16(self, at: usize) -> Result<u16> {
        Ok(u16::from_le_bytes(self.array(at)?))
    }

    pub fn u32(self, at: usize) -> Result<u32> {
        Ok(u32::from_le_bytes(self.array(at)?))
    }

    pub fn u64(self, at: usize) -> Result<u64> {
        Ok(u64::from_le_bytes(self.array(at)?))
    }

    pub fn bytes(self, at: usize, len: usize) -> Result<&'a [u8]> {
        at.checked_add(len)
            .and_then(|end| self.0.get(at..end))
            .ok_or(Status::INVALID_PARAMETER)
    }

    /// Part of a message whose offset does not matter if it is empty.
    pub fn part(self, at: u32, len: u32) -> Result<&'a [u8]> {
        if len == 0 {
            return Ok(&[]);
        }
        self.bytes(at as usize, len as usize)
    }
}

/// Appends fields to a message.
pub trait Put {
    fn u8(&mut self, value: u8);
    fn u16(&mut self, value: u16);
    fn u32(&mut self, value: u32);
    fn u64(&mut self, value: u64);
    fn bytes(&mut self, value: &[u8]);
    fn zeros(&mut self, count: usize);
    fn utf16(&mut self, text: &str);
    /// Fills up with zeros until the length since `start` is a multiple of `step`.
    fn align(&mut self, start: usize, step: usize);
}

impl Put for Vec<u8> {
    fn u8(&mut self, value: u8) {
        self.push(value);
    }

    fn u16(&mut self, value: u16) {
        self.bytes(&value.to_le_bytes());
    }

    fn u32(&mut self, value: u32) {
        self.bytes(&value.to_le_bytes());
    }

    fn u64(&mut self, value: u64) {
        self.bytes(&value.to_le_bytes());
    }

    fn bytes(&mut self, value: &[u8]) {
        self.extend_from_slice(value);
    }

    fn zeros(&mut self, count: usize) {
        self.resize(self.len() + count, 0);
    }

    fn utf16(&mut self, text: &str) {
        self.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
    }

    fn align(&mut self, start: usize, step: usize) {
        self.zeros((self.len() - start).next_multiple_of(step) - (self.len() - start));
    }
}

/// Changes a field of a message that we are putting together.
pub fn set(message: &mut [u8], at: usize, value: &[u8]) {
    message[at..at + value.len()].copy_from_slice(value);
}

pub fn utf16(text: &str) -> Vec<u8> {
    let mut bytes = Vec::new();
    bytes.utf16(text);
    bytes
}

/// Text in UTF-16, unless it has halves of characters in it.
pub fn text(bytes: &[u8]) -> Option<String> {
    let (units, rest) = bytes.as_chunks::<2>();
    if !rest.is_empty() {
        return None;
    }
    char::decode_utf16(units.iter().map(|unit| u16::from_le_bytes(*unit)))
        .collect::<std::result::Result<_, _>>()
        .ok()
}

/// Length of the header in front of every message.
pub const HEADER: usize = 64;

pub const FROM_SERVER: u32 = 1;
pub const ASYNC: u32 = 2;
pub const RELATED: u32 = 4;
pub const SIGNED: u32 = 8;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Command {
    Negotiate,
    SessionSetup,
    Logoff,
    TreeConnect,
    TreeDisconnect,
    Create,
    Close,
    Flush,
    Read,
    Write,
    Lock,
    Ioctl,
    Cancel,
    Echo,
    QueryDirectory,
    ChangeNotify,
    QueryInfo,
    SetInfo,
    OplockBreak,
}

impl Command {
    const ALL: [Self; 19] = [
        Self::Negotiate,
        Self::SessionSetup,
        Self::Logoff,
        Self::TreeConnect,
        Self::TreeDisconnect,
        Self::Create,
        Self::Close,
        Self::Flush,
        Self::Read,
        Self::Write,
        Self::Lock,
        Self::Ioctl,
        Self::Cancel,
        Self::Echo,
        Self::QueryDirectory,
        Self::ChangeNotify,
        Self::QueryInfo,
        Self::SetInfo,
        Self::OplockBreak,
    ];

    /// The fixed size that a request says to have, which includes the first byte of a variable
    /// part.
    fn request_size(self) -> u16 {
        match self {
            Self::Negotiate => 36,
            Self::SessionSetup => 25,
            Self::Logoff | Self::TreeDisconnect | Self::Cancel | Self::Echo => 4,
            Self::TreeConnect => 9,
            Self::Create | Self::Ioctl => 57,
            Self::Close | Self::Flush => 24,
            Self::Read | Self::Write => 49,
            Self::Lock => 48,
            Self::QueryDirectory | Self::SetInfo => 33,
            Self::ChangeNotify => 32,
            Self::QueryInfo => 41,
            // For leases, which are the only kind that we have.
            Self::OplockBreak => 36,
        }
    }
}

/// One request, which is a whole message or a link of a chain.
#[derive(Clone, Copy)]
pub struct Request<'a> {
    /// The header and everything after it. Offsets in requests count from here.
    pub message: Fields<'a>,
    pub command: Command,
    pub flags: u32,
    pub id: u64,
    pub session: u64,
    pub tree: u32,
    /// In place of the tree if this is about a request that waits for its answer.
    pub async_id: u64,
    /// How many credits it costs.
    pub charge: u16,
    /// How many credits the client would like to have.
    pub credits: u16,
}

impl<'a> Request<'a> {
    /// Reads the header at the start of `message`.
    pub fn parse(message: &'a [u8]) -> Result<Self> {
        let message = Fields(message);
        if message.array(0)? != *b"\xfeSMB" || message.u16(4)? as usize != HEADER {
            return Err(Status::INVALID_PARAMETER);
        }
        let number = message.u16(12)? as usize;
        Ok(Self {
            message,
            command: *Command::ALL.get(number).ok_or(Status::INVALID_PARAMETER)?,
            flags: message.u32(16)?,
            id: message.u64(24)?,
            session: message.u64(40)?,
            tree: message.u32(36)?,
            async_id: message.u64(32)?,
            charge: message.u16(6)?,
            credits: message.u16(14)?,
        })
    }

    /// Whether the body begins as its kind of request should.
    pub fn check_size(&self) -> Result<()> {
        if self.message.u16(HEADER)? == self.command.request_size() {
            Ok(())
        } else {
            Err(Status::INVALID_PARAMETER)
        }
    }

    pub fn has(&self, flag: u32) -> bool {
        self.flags & flag != 0
    }
}

/// The rest of the header of an answer.
pub struct Answer {
    pub status: Status,
    pub credits: u16,
    /// Set if the answer comes in two parts.
    pub async_id: Option<u64>,
}

/// Fills in the header at the start of `message`.
pub fn put_header(message: &mut [u8], request: &Request<'_>, answer: &Answer) {
    set(message, 0, b"\xfeSMB");
    set(message, 4, &(HEADER as u16).to_le_bytes());
    set(message, 6, &request.charge.to_le_bytes());
    set(message, 8, &answer.status.0.to_le_bytes());
    set(message, 12, &(request.command as u16).to_le_bytes());
    set(message, 14, &answer.credits.to_le_bytes());
    let mut flags = FROM_SERVER | request.flags & RELATED;
    match answer.async_id {
        Some(id) => {
            flags |= ASYNC;
            set(message, 32, &id.to_le_bytes());
        }
        None => set(message, 36, &request.tree.to_le_bytes()),
    }
    set(message, 16, &flags.to_le_bytes());
    set(message, 24, &request.id.to_le_bytes());
    set(message, 40, &request.session.to_le_bytes());
}
