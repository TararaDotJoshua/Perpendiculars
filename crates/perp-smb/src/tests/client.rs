//! A small client, which speaks as much of the protocol as the tests need.

use crate::ntlm;
use crate::signing::{Algorithm, Preauth, Signer, extend};
use crate::spnego;
use crate::status::Status;
use crate::wire::{Command, Fields, HEADER, Put, RELATED, SIGNED, set, utf16};
use crate::{Access, Server, Settings};
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

pub const USER: &str = "guest";
pub const PASSWORD: &str = "pässword";

pub const READ: u32 = 0x8000_0000;
pub const WRITE: u32 = 0x4000_0000;
pub const DELETE: u32 = 0x1_0000;
pub const MAXIMUM: u32 = 0x200_0000;

pub const SUPERSEDE: u32 = 0;
pub const OPEN: u32 = 1;
pub const CREATE: u32 = 2;
pub const OPEN_IF: u32 = 3;
pub const OVERWRITE: u32 = 4;
pub const OVERWRITE_IF: u32 = 5;

pub const DIRECTORY: u32 = 1;
pub const NOT_DIRECTORY: u32 = 0x40;
pub const DELETE_ON_CLOSE: u32 = 0x1000;

/// In place of the file of the request before in a chain.
pub const LAST: u64 = u64::MAX;

pub fn server(root: &Path, access: Access) -> Arc<Server> {
    let settings = Settings {
        share: "Mac".into(),
        root: root.into(),
        access,
        user: USER.into(),
        password: PASSWORD.into(),
    };
    Arc::new(Server::new(settings).unwrap())
}

pub struct Client {
    pub stream: UnixStream,
    pub worker: JoinHandle<io::Result<()>>,
    pub next: u64,
    pub session: u64,
    pub tree: u32,
    pub signer: Option<Signer>,
    pub hello: Vec<u8>,
    dialect: u16,
    algorithm: Algorithm,
    preauth: Preauth,
    /// Leases that the server has taken back.
    pub lost: Vec<Lost>,
}

#[derive(Debug, PartialEq)]
pub struct Lost {
    pub key: [u8; 16],
    pub from: u32,
    pub epoch: u16,
    pub wants_answer: bool,
}

#[derive(Debug)]
pub struct Reply {
    pub status: Status,
    /// With the header in front.
    pub message: Vec<u8>,
}

impl Reply {
    pub fn fields(&self) -> Fields<'_> {
        Fields(&self.message)
    }

    /// The content of answers that are nothing but a buffer.
    pub fn buffer(&self) -> &[u8] {
        let fields = self.fields();
        let (at, len) = (fields.u16(66).unwrap(), fields.u32(68).unwrap());
        fields.part(at.into(), len).unwrap()
    }

    pub fn credits(&self) -> u16 {
        self.fields().u16(14).unwrap()
    }
}

/// The body of a first message for these versions, with the ways to sign for the newest one.
pub fn hello(dialects: &[u16], algorithms: &[Algorithm]) -> Vec<u8> {
    let mut body = Vec::new();
    body.u16(36);
    body.u16(dialects.len() as u16);
    body.u16(1);
    body.u16(0);
    body.u32(0x7f);
    body.bytes(&[7; 16]);
    body.zeros(8);
    dialects.iter().for_each(|dialect| body.u16(*dialect));
    if dialects.contains(&0x311) {
        body.align(0, 8);
        let at = (HEADER + body.len()) as u32;
        set(&mut body, 28, &at.to_le_bytes());
        set(
            &mut body,
            32,
            &(1 + !algorithms.is_empty() as u16).to_le_bytes(),
        );
        body.bytes(&[1, 0, 38, 0, 0, 0, 0, 0, 1, 0, 32, 0, 1, 0]);
        body.zeros(32);
        if !algorithms.is_empty() {
            body.align(0, 8);
            body.u16(8);
            body.u16(2 + 2 * algorithms.len() as u16);
            body.u32(0);
            body.u16(algorithms.len() as u16);
            algorithms.iter().for_each(|it| body.u16(*it as u16));
        }
    }
    body
}

impl Client {
    /// Connects without saying anything.
    pub fn connect(server: &Arc<Server>) -> Self {
        let (stream, theirs) = UnixStream::pair().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let server = server.clone();
        Self {
            stream,
            worker: std::thread::spawn(move || server.serve(theirs)),
            next: 0,
            session: 0,
            tree: 0,
            signer: None,
            hello: Vec::new(),
            dialect: 0,
            algorithm: Algorithm::HmacSha256,
            preauth: [0; 64],
            lost: Vec::new(),
        }
    }

    /// Connects, logs in and connects to the files.
    pub fn new(server: &Arc<Server>) -> Self {
        Self::with_algorithm(server, Algorithm::AesCmac)
    }

    pub fn with_algorithm(server: &Arc<Server>, algorithm: Algorithm) -> Self {
        let mut client = Self::connect(server);
        client.agree(&[0x202, 0x210, 0x300, 0x302, 0x311], &[algorithm]);
        assert_eq!(client.log_in(USER, PASSWORD), Status::SUCCESS);
        assert_eq!(client.connect_tree("\\\\server\\mac"), Status::SUCCESS);
        client
    }

    pub fn agree(&mut self, dialects: &[u16], algorithms: &[Algorithm]) -> Reply {
        self.hello = hello(dialects, algorithms);
        let reply = self.request(Command::Negotiate, self.hello.clone());
        if reply.status == Status::SUCCESS {
            self.dialect = reply.fields().u16(68).unwrap();
            self.algorithm = match self.dialect {
                ..0x300 => Algorithm::HmacSha256,
                0x311 if algorithms.contains(&Algorithm::AesGmac) => Algorithm::AesGmac,
                _ => Algorithm::AesCmac,
            };
        }
        reply
    }

    pub fn set_up(&mut self, blob: &[u8]) -> Reply {
        let mut body = Vec::new();
        body.u16(25);
        body.zeros(10);
        body.u16(88);
        body.u16(blob.len() as u16);
        body.zeros(8);
        body.bytes(blob);
        self.request(Command::SessionSetup, body)
    }

    pub fn log_in(&mut self, user: &str, password: &str) -> Status {
        self.log_in_with(user, password, true)
    }

    /// Logs in with or without the wrapping, which Linux does not use.
    pub fn log_in_with(&mut self, user: &str, password: &str, is_wrapped: bool) -> Status {
        self.session = 0;
        self.signer = None;
        // Every session begins with what was said before all of them.
        let preauth = self.preauth;
        let first = ntlm::client::negotiate();
        let reply = if is_wrapped {
            self.set_up(&spnego::client::first(&first))
        } else {
            self.set_up(&first)
        };
        assert_eq!(reply.status, Status::MORE_PROCESSING_REQUIRED);
        self.session = reply.fields().u64(40).unwrap();
        let len = reply.fields().u16(70).unwrap().into();
        let token = spnego::parse(reply.fields().part(72, len).unwrap()).unwrap();
        assert_eq!(token.is_wrapped, is_wrapped);
        let challenge = token.message.unwrap();
        let (message, login) = ntlm::client::authenticate(&first, challenge, user, password);
        let reply = if is_wrapped {
            let signature = login.sign(ntlm::Side::Client, spnego::client::WAYS);
            self.set_up(&spnego::client::later(&message, &signature))
        } else {
            self.set_up(&message)
        };
        if reply.status == Status::SUCCESS {
            let signer = Signer::new(self.dialect, self.algorithm, &login.key, &self.preauth);
            assert!(signer.check(&mut reply.message.clone()));
            self.signer = Some(signer);
        }
        self.preauth = preauth;
        reply.status
    }

    pub fn connect_tree(&mut self, path: &str) -> Status {
        let path = utf16(path);
        let mut body = Vec::new();
        body.u16(9);
        body.u16(0);
        body.u16(72);
        body.u16(path.len() as u16);
        body.bytes(&path);
        let reply = self.request(Command::TreeConnect, body);
        self.tree = reply.fields().u32(36).unwrap();
        reply.status
    }

    /// A message without the length in front of it.
    pub fn message(&mut self, command: Command, body: &[u8], flags: u32) -> Vec<u8> {
        let mut message = b"\xfeSMB\x40\0".to_vec();
        let charge = (body.len() as u32).max(1 << 20).div_ceil(1 << 16) as u16;
        let charge = if self.dialect == 0x202 { 0 } else { charge };
        message.u16(charge);
        message.u32(0);
        message.u16(command as u16);
        message.u16(64);
        message.u32(flags);
        message.u32(0);
        message.u64(self.next);
        message.u32(0);
        message.u32(self.tree);
        message.u64(self.session);
        message.zeros(16);
        message.bytes(body);
        self.next += u64::from(charge.max(1));
        message
    }

    pub fn send_raw(&mut self, message: &[u8]) -> io::Result<()> {
        self.stream
            .write_all(&(message.len() as u32).to_be_bytes())?;
        self.stream.write_all(message)
    }

    pub fn receive_raw(&mut self) -> io::Result<Vec<u8>> {
        let mut len = [0; 4];
        self.stream.read_exact(&mut len)?;
        let mut message = vec![0; u32::from_be_bytes(len) as usize];
        self.stream.read_exact(&mut message)?;
        Ok(message)
    }

    pub fn send(&mut self, command: Command, body: &[u8]) {
        let mut message = self.message(command, body, 0);
        if let Some(signer) = &self.signer {
            signer.sign(&mut message);
        }
        if matches!(command, Command::Negotiate | Command::SessionSetup) {
            extend(&mut self.preauth, &message);
        }
        self.send_raw(&message).unwrap();
    }

    pub fn receive(&mut self) -> Reply {
        let mut replies = self.receive_all();
        assert_eq!(replies.len(), 1);
        replies.remove(0)
    }

    /// Takes a message apart, and checks that everything is signed.
    fn receive_all(&mut self) -> Vec<Reply> {
        let mut message = self.receive_raw().unwrap();
        while let Some(lost) = lost_lease(&message) {
            self.lost.push(lost);
            message = self.receive_raw().unwrap();
        }
        let mut replies = Vec::new();
        let mut rest = &message[..];
        while !rest.is_empty() {
            let next = Fields(rest).u32(20).unwrap() as usize;
            let (part, after) = rest.split_at(if next == 0 { rest.len() } else { next });
            rest = after;
            let fields = Fields(part);
            let status = Status(fields.u32(8).unwrap());
            let command = fields.u16(12).unwrap();
            if command == Command::Negotiate as u16 || status == Status::MORE_PROCESSING_REQUIRED {
                extend(&mut self.preauth, part);
            }
            if let Some(signer) = &self.signer
                && fields.u32(16).unwrap() & SIGNED != 0
            {
                assert!(signer.check(&mut part.to_vec()), "wrong signature");
            } else {
                let is_open = command <= 1 || status.is_error() || status == Status::PENDING;
                assert!(is_open, "missing signature: {status:?}");
            }
            replies.push(Reply {
                status,
                message: part.to_vec(),
            });
        }
        replies
    }

    /// Waits until a lease is taken back, if none was yet, and returns all that were.
    pub fn lost_leases(&mut self) -> Vec<Lost> {
        if self.lost.is_empty() {
            let message = self.receive_raw().unwrap();
            self.lost.push(lost_lease(&message).unwrap());
        }
        std::mem::take(&mut self.lost)
    }

    pub fn request(&mut self, command: Command, body: Vec<u8>) -> Reply {
        self.send(command, &body);
        self.receive()
    }

    /// Sends requests in one message, each about the same file as the one before.
    pub fn chain(&mut self, requests: Vec<(Command, Vec<u8>)>) -> Vec<Reply> {
        let mut message = Vec::new();
        let count = requests.len();
        for (number, (command, body)) in requests.into_iter().enumerate() {
            let flags = if number == 0 { 0 } else { RELATED };
            let mut part = self.message(command, &body, flags);
            if number > 0 {
                set(&mut part, 36, &[0xff; 12]);
            }
            if number + 1 < count {
                part.align(0, 8);
                let len = part.len() as u32;
                set(&mut part, 20, &len.to_le_bytes());
            }
            self.signer.as_ref().unwrap().sign(&mut part);
            message.bytes(&part);
        }
        self.send_raw(&message).unwrap();
        self.receive_all()
    }

    pub fn create(&mut self, path: &str, access: u32, disposition: u32, options: u32) -> Reply {
        self.request(Command::Create, create(path, access, disposition, options))
    }

    pub fn open(
        &mut self,
        path: &str,
        access: u32,
        disposition: u32,
        options: u32,
    ) -> Result<u64, Status> {
        let reply = self.create(path, access, disposition, options);
        match reply.status {
            Status::SUCCESS => Ok(opened(&reply)),
            status => Err(status),
        }
    }

    pub fn close(&mut self, id: u64) -> Status {
        self.request(Command::Close, close(id)).status
    }

    pub fn read(&mut self, id: u64, offset: u64, len: u32) -> Result<Vec<u8>, Status> {
        let reply = self.request(Command::Read, read(id, offset, len));
        if reply.status != Status::SUCCESS {
            return Err(reply.status);
        }
        let len = reply.fields().u32(68).unwrap();
        let at = reply.message[66];
        Ok(reply.fields().part(at.into(), len).unwrap().to_vec())
    }

    pub fn write(&mut self, id: u64, offset: u64, data: &[u8]) -> Status {
        self.request(Command::Write, write(id, offset, data)).status
    }

    pub fn query(&mut self, id: u64, kind: u8, class: u8, len: u32) -> Reply {
        self.request(Command::QueryInfo, query(id, kind, class, len))
    }

    pub fn set(&mut self, id: u64, class: u8, data: &[u8]) -> Status {
        self.request(Command::SetInfo, set_info(id, 1, class, data))
            .status
    }

    pub fn rename(&mut self, id: u64, to: &str, replace: bool) -> Status {
        self.set(id, 10, &rename(to, replace))
    }

    /// Everything in a folder that matches, by name.
    pub fn list(&mut self, path: &str, pattern: &str) -> Result<Vec<String>, Status> {
        let id = self.open(path, READ, OPEN, DIRECTORY)?;
        let mut names = Vec::new();
        let result = loop {
            let reply = self.request(Command::QueryDirectory, list(id, 37, 0, pattern, 1000));
            if reply.status != Status::SUCCESS {
                break reply.status;
            }
            names.extend(self::names(reply.buffer()));
        };
        self.close(id);
        match result {
            Status::NO_MORE_FILES => Ok(names),
            status => Err(status),
        }
    }
}

/// The names in a listing of kind 37.
pub fn names(buffer: &[u8]) -> Vec<String> {
    let mut names = Vec::new();
    let mut at = 0;
    loop {
        let entry = Fields(&buffer[at..]);
        let len = entry.u32(60).unwrap();
        names.push(crate::wire::text(entry.part(104, len).unwrap()).unwrap());
        match entry.u32(0).unwrap() as usize {
            0 => return names,
            next => at += next,
        }
    }
}

fn lost_lease(message: &[u8]) -> Option<Lost> {
    let fields = Fields(message);
    if fields.u16(12).unwrap() != Command::OplockBreak as u16 || fields.u64(24) != Ok(u64::MAX) {
        return None;
    }
    assert_eq!(message.len(), HEADER + 44);
    assert_eq!(fields.u16(64), Ok(44));
    assert_eq!(fields.u32(92), Ok(0), "nothing is left of it");
    Some(Lost {
        key: fields.array(72).unwrap(),
        from: fields.u32(88).unwrap(),
        epoch: fields.u16(66).unwrap(),
        wants_answer: fields.u32(68).unwrap() == 1,
    })
}

pub fn opened(reply: &Reply) -> u64 {
    reply.fields().u64(HEADER + 72).unwrap()
}

pub fn create(path: &str, access: u32, disposition: u32, options: u32) -> Vec<u8> {
    let path = utf16(path);
    let mut body = Vec::new();
    body.u16(57);
    body.u16(0);
    body.u32(2);
    body.zeros(16);
    body.u32(access);
    body.u32(0);
    // Everybody may do everything at the same time.
    body.u32(7);
    body.u32(disposition);
    body.u32(options);
    body.u16(120);
    body.u16(path.len() as u16);
    body.zeros(8);
    body.bytes(&path);
    if path.is_empty() {
        body.u8(0);
    }
    body
}

/// As [`create`], and asks for a lease. `epoch` is for the second version of leases.
pub fn create_with_lease(
    mut body: Vec<u8>,
    key: [u8; 16],
    state: u32,
    epoch: Option<u16>,
) -> Vec<u8> {
    body.align(0, 8);
    let at = body.len();
    set(&mut body, 3, &[0xff]);
    body.u32(0);
    body.u16(16);
    body.u16(4);
    body.u16(0);
    body.u16(24);
    body.u32(if epoch.is_some() { 52 } else { 32 });
    body.bytes(b"RqLs");
    body.u32(0);
    body.bytes(&key);
    body.u32(state);
    body.zeros(12);
    if let Some(epoch) = epoch {
        body.zeros(16);
        body.u16(epoch);
        body.u16(0);
    }
    let len = (body.len() - at) as u32;
    set(&mut body, 48, &((HEADER + at) as u32).to_le_bytes());
    set(&mut body, 52, &len.to_le_bytes());
    body
}

/// What the client has of the lease that it asked for: its state, its flags and its epoch.
pub fn granted(reply: &Reply) -> Option<(u32, u32, Option<u16>)> {
    assert_eq!(reply.status, Status::SUCCESS);
    let fields = reply.fields();
    if fields.u8(66).unwrap() == 0 {
        return None;
    }
    assert_eq!(fields.u8(66), Ok(0xff));
    let at = fields.u32(144).unwrap() as usize;
    let len = fields.u32(148).unwrap() as usize;
    assert_eq!(at + len, reply.message.len());
    let is_newer = match fields.u32(at + 12).unwrap() {
        52 => true,
        32 => false,
        len => panic!("a lease of {len} bytes"),
    };
    let data = Fields(fields.bytes(at + 24, len - 24).unwrap());
    let epoch = is_newer.then(|| data.u16(48).unwrap());
    Some((data.u32(16).unwrap(), data.u32(20).unwrap(), epoch))
}

pub fn acknowledge(key: [u8; 16], state: u32) -> Vec<u8> {
    let mut body = Vec::new();
    body.u16(36);
    body.zeros(6);
    body.bytes(&key);
    body.u32(state);
    body.zeros(8);
    body
}

fn put_id(body: &mut Vec<u8>, id: u64) {
    body.u64(id);
    body.u64(id);
}

pub fn close(id: u64) -> Vec<u8> {
    let mut body = Vec::new();
    body.u16(24);
    body.u16(1);
    body.u32(0);
    put_id(&mut body, id);
    body
}

pub fn flush(id: u64) -> Vec<u8> {
    close(id)
}

pub fn read(id: u64, offset: u64, len: u32) -> Vec<u8> {
    let mut body = Vec::new();
    body.u16(49);
    body.u16(0);
    body.u32(len);
    body.u64(offset);
    put_id(&mut body, id);
    body.zeros(17);
    body
}

pub fn write(id: u64, offset: u64, data: &[u8]) -> Vec<u8> {
    let mut body = Vec::new();
    body.u16(49);
    body.u16(112);
    body.u32(data.len() as u32);
    body.u64(offset);
    put_id(&mut body, id);
    body.zeros(16);
    body.bytes(data);
    body
}

pub fn query(id: u64, kind: u8, class: u8, len: u32) -> Vec<u8> {
    let mut body = Vec::new();
    body.u16(41);
    body.u8(kind);
    body.u8(class);
    body.u32(len);
    body.zeros(8);
    body.u32(7);
    body.u32(0);
    put_id(&mut body, id);
    body
}

pub fn set_info(id: u64, kind: u8, class: u8, data: &[u8]) -> Vec<u8> {
    let mut body = Vec::new();
    body.u16(33);
    body.u8(kind);
    body.u8(class);
    body.u32(data.len() as u32);
    body.u16(96);
    body.zeros(6);
    put_id(&mut body, id);
    body.bytes(data);
    body
}

pub fn rename(to: &str, replace: bool) -> Vec<u8> {
    let to = utf16(to);
    let mut data = vec![replace.into(), 0, 0, 0, 0, 0, 0, 0];
    data.u64(0);
    data.u32(to.len() as u32);
    data.bytes(&to);
    data
}

pub fn list(id: u64, class: u8, flags: u8, pattern: &str, len: u32) -> Vec<u8> {
    let pattern = utf16(pattern);
    let mut body = Vec::new();
    body.u16(33);
    body.u8(class);
    body.u8(flags);
    body.u32(0);
    put_id(&mut body, id);
    body.u16(96);
    body.u16(pattern.len() as u16);
    body.u32(len);
    body.bytes(&pattern);
    body
}

pub fn watch(id: u64) -> Vec<u8> {
    let mut body = Vec::new();
    body.u16(32);
    body.u16(0);
    body.u32(4096);
    put_id(&mut body, id);
    body.u32(0x17);
    body.u32(0);
    body
}

pub fn lock(id: u64, start: u64, len: u64, flags: u32) -> Vec<u8> {
    let mut body = Vec::new();
    body.u16(48);
    body.u16(1);
    body.u32(0);
    put_id(&mut body, id);
    body.u64(start);
    body.u64(len);
    body.u32(flags);
    body.u32(0);
    body
}

pub fn control(id: u64, code: u32, input: &[u8]) -> Vec<u8> {
    let mut body = Vec::new();
    body.u16(57);
    body.u16(0);
    body.u32(code);
    put_id(&mut body, id);
    body.u32(120);
    body.u32(input.len() as u32);
    body.zeros(12);
    body.u32(4096);
    body.u32(1);
    body.u32(0);
    body.bytes(input);
    body
}
