//! One connection: takes messages apart into requests, and puts the answers together.

use crate::Server;
use crate::lease::Leases;
use crate::operations::{Handle, NO_FILE, Outcome};
use crate::session::{Session, Terms};
use crate::signing::{Preauth, Signer, extend};
use crate::status::Status;
use crate::table::Range;
use crate::wire::{ASYNC, put_header, set};
use crate::wire::{Answer, Command, Fields, HEADER, Put, RELATED, Request, Result, SIGNED};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::net::sockopt::{set_socket_recv_buffer_size, set_socket_send_buffer_size};
use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::os::fd::BorrowedFd;
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The most bytes of a file in one request.
pub const MAX_DATA: u32 = 1 << 20;
/// Room for everything else in a message.
const MAX_EXTRA: usize = 1 << 16;
/// The most bytes of all answers to one message. They can be more than one large answer.
const MAX_ANSWER: usize = 2 * MAX_DATA as usize + MAX_EXTRA;
/// How much a client may ask for before it has to wait for answers, in units of 64 KiB.
const MAX_CREDITS: u32 = 512;
const CREDIT: u32 = 1 << 16;
const MAX_PENDING: usize = 256;
/// The length in front of every message.
const PREFIX: usize = 4;

/// How long a client has until it is logged in.
const LOGIN_TIME: Duration = Duration::from_secs(60);
/// How often to look for changes in watched folders, and for locks that are free again.
const WATCH_INTERVAL: Duration = Duration::from_secs(1);
const LOCK_INTERVAL: Duration = Duration::from_millis(50);
/// How long a client may take to close files that it only keeps open.
const ROOM_TIME: Duration = Duration::from_secs(5);

pub struct Connection<'a> {
    pub server: &'a Server,
    stream: &'a UnixStream,
    pub id: u64,
    /// Since when nobody is logged in, if that is so.
    pub started: Instant,
    /// What was agreed on at the beginning.
    pub terms: Option<Terms>,
    pub preauth: Preauth,
    pub sessions: HashMap<u64, Session>,
    pub handles: HashMap<u64, Handle>,
    pub leases: Leases,
    /// Requests whose answer has to wait.
    pending: Vec<Pending>,
    looked: Instant,
    /// When we last made sure that all leases are still right.
    checked: Instant,
    /// Some of those requests may be done.
    pub is_due: bool,
    credits: u32,
    last_id: u64,
    /// The next answer is the last one.
    pub is_ending: bool,
}

/// What the requests of a chain have in common.
#[derive(Default)]
pub struct Chain {
    pub session: u64,
    pub tree: u32,
    /// The file that the last request was about.
    pub file: Option<u64>,
    /// Why there is no file.
    pub error: Option<Status>,
}

struct Pending {
    id: u64,
    request: Request<'static>,
    signer: Arc<Signer>,
    handle: u64,
    reason: Reason,
}

/// What a request waits for.
pub enum Reason {
    /// Something is added to the folder, or removed.
    Change,
    /// Others release this part of the file.
    Lock { range: Range, is_exclusive: bool },
    /// The client closes a file that it only keeps open. Then we try again.
    Room { message: Vec<u8>, until: Instant },
}

/// An answer that is not signed yet.
struct Draft {
    start: usize,
    signer: Option<Arc<Signer>>,
}

/// What a client sends. Before it is logged in, it cannot keep a connection by being slow.
struct Incoming<'a> {
    stream: &'a UnixStream,
    end: Option<Instant>,
}

impl Read for Incoming<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if let Some(end) = self.end {
            loop {
                let left = end.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Err(io::ErrorKind::TimedOut.into());
                }
                if is_ready(self.stream, Some(left))? {
                    break;
                }
            }
        }
        self.stream.read(buffer)
    }
}

/// Waits until there is something to read, or for as long as `limit`.
fn is_ready(stream: &UnixStream, limit: Option<Duration>) -> io::Result<bool> {
    Ok(are_ready(stream, None, limit)?.0)
}

/// Waits until there is something to read in one of them, or for as long as `limit`.
fn are_ready(
    stream: &UnixStream,
    other: Option<BorrowedFd<'_>>,
    limit: Option<Duration>,
) -> io::Result<(bool, bool)> {
    let limit = limit.map(|limit| Timespec {
        tv_sec: limit.as_secs() as i64,
        tv_nsec: limit.subsec_nanos().into(),
    });
    let mut events = vec![PollFd::new(stream, PollFlags::IN)];
    events.extend(other.map(|other| PollFd::from_borrowed_fd(other, PollFlags::IN)));
    match poll(&mut events, limit.as_ref()) {
        Ok(_) => {
            let is_ready = |event: &PollFd<'_>| !event.revents().is_empty();
            Ok((is_ready(&events[0]), events.get(1).is_some_and(is_ready)))
        }
        // Whoever waits looks at the time and waits again.
        Err(rustix::io::Errno::INTR) => Ok((false, false)),
        Err(error) => Err(error.into()),
    }
}

fn broken(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what)
}

impl<'a> Connection<'a> {
    pub fn new(server: &'a Server, stream: &'a UnixStream, id: u64) -> Self {
        let now = Instant::now();
        Self {
            server,
            stream,
            id,
            started: now,
            terms: None,
            preauth: [0; 64],
            sessions: HashMap::new(),
            handles: HashMap::new(),
            leases: Leases::new(),
            pending: Vec::new(),
            looked: now,
            checked: now,
            is_due: false,
            credits: 1,
            last_id: 0,
            is_ending: false,
        }
    }

    pub fn run(mut self) -> io::Result<()> {
        // The usual size is so small that large files would take many steps. If this fails, it is
        // only slower.
        let _ = set_socket_send_buffer_size(self.stream, MAX_DATA as usize);
        let _ = set_socket_recv_buffer_size(self.stream, MAX_DATA as usize);

        let mut message = Vec::new();
        let mut out = Vec::new();
        while !self.is_ending {
            self.wait()?;
            if !self.receive(&mut message)? || self.server.is_closed() {
                break;
            }
            out.clear();
            out.zeros(PREFIX);
            self.answer(&mut message, &mut out)?;
            // If the answer gives something back, the client has to hear first that it was gone.
            self.send_notices()?;
            self.send(&mut out)?;
            if self.is_due || self.looked.elapsed() > WATCH_INTERVAL {
                self.look_after_pending()?;
            }
        }
        Ok(())
    }

    /// A number for a session, a file or anything else on this connection.
    pub fn next_id(&mut self) -> u64 {
        self.last_id += 1;
        self.last_id
    }

    /// Waits for the next message, and looks after waiting requests until then.
    fn wait(&mut self) -> io::Result<()> {
        loop {
            if self.time_to_log_in().is_some_and(|left| left.is_zero()) {
                return Err(io::ErrorKind::TimedOut.into());
            }
            let is_short = |it: &Pending| !matches!(it.reason, Reason::Change);
            let interval = if self.pending.iter().any(is_short) {
                Some(LOCK_INTERVAL)
            } else if !(self.pending.is_empty() && self.leases.is_empty() && self.is_logged_in()) {
                Some(WATCH_INTERVAL)
            } else {
                None
            };
            let (is_ready, has_changes) = are_ready(self.stream, self.leases.events(), interval)?;
            if has_changes {
                self.leases.look();
                self.send_notices()?;
            }
            if is_ready {
                return Ok(());
            }
            if !has_changes || self.looked.elapsed() > WATCH_INTERVAL {
                self.look_after_pending()?;
            }
        }
    }

    /// How long the client may still take to log in, if it did not yet.
    fn time_to_log_in(&self) -> Option<Duration> {
        (!self.is_logged_in()).then(|| LOGIN_TIME.saturating_sub(self.started.elapsed()))
    }

    fn is_logged_in(&self) -> bool {
        let mut sessions = self.sessions.values();
        sessions.any(|session| session.signer.is_some())
    }

    /// Reads a message. Returns false if there are no more.
    fn receive(&mut self, message: &mut Vec<u8>) -> io::Result<bool> {
        let mut prefix = [0; PREFIX];
        let left = self.time_to_log_in();
        let mut stream = Incoming {
            stream: self.stream,
            end: left.map(|left| Instant::now() + left),
        };
        if let Err(error) = stream.read_exact(&mut prefix) {
            return match error.kind() {
                io::ErrorKind::UnexpectedEof => Ok(false),
                _ => Err(error),
            };
        }
        let len = u32::from_be_bytes(prefix) as usize;
        let max = if self.is_logged_in() {
            MAX_DATA as usize + MAX_EXTRA
        } else {
            MAX_EXTRA
        };
        if len > max {
            return Err(broken("the message is too long"));
        }
        message.clear();
        // Only takes memory for what really comes.
        if stream.take(len as u64).read_to_end(message)? < len {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        Ok(true)
    }

    fn send(&mut self, message: &mut [u8]) -> io::Result<()> {
        let len = message.len() - PREFIX;
        if len == 0 {
            return Ok(());
        }
        set(message, 0, &(len as u32).to_be_bytes());
        let mut stream = self.stream;
        stream.write_all(message)
    }

    fn send_notices(&mut self) -> io::Result<()> {
        for notice in std::mem::take(&mut self.leases.notices) {
            let mut out = vec![0; PREFIX];
            notice.put(&mut out);
            self.send(&mut out)?;
        }
        Ok(())
    }

    fn answer(&mut self, mut message: &mut [u8], out: &mut Vec<u8>) -> io::Result<()> {
        if message.starts_with(b"\xffSMB") {
            return self
                .answer_old_hello(message, out)
                .map_err(|_| broken("the client only knows SMB 1"));
        }
        let mut chain = None;
        let mut drafts = Vec::new();
        while !message.is_empty() {
            let next = Fields(message).u32(20);
            let next = next.map_err(|_| broken("the message is too short"))? as usize;
            let len = if next == 0 { message.len() } else { next };
            let is_possible = len >= HEADER && (next == 0 || len.is_multiple_of(8));
            let parts = message.split_at_mut_checked(len);
            let (part, rest) = parts
                .filter(|_| is_possible)
                .ok_or_else(|| broken("the message has a wrong length"))?;
            let is_alone = chain.is_none() && rest.is_empty();
            message = rest;

            let draft = self
                .answer_request(part, &mut chain, is_alone, out)
                .map_err(|_| broken("this is not SMB"))?;
            let Some(draft) = draft else {
                continue;
            };
            if !message.is_empty() {
                out.align(draft.start, 8);
                let len = (out.len() - draft.start) as u32;
                set(out, draft.start + 20, &len.to_le_bytes());
            }
            drafts.push(draft);
        }
        self.sign(&drafts, out);
        Ok(())
    }

    fn sign(&self, drafts: &[Draft], out: &mut [u8]) {
        let mut end = out.len();
        // A request to cancel something can have been the last one, and has no answer.
        if let Some(last) = drafts.last() {
            set(out, last.start + 20, &[0; 4]);
        }
        for draft in drafts.iter().rev() {
            if let Some(signer) = &draft.signer {
                signer.sign(&mut out[draft.start..end]);
            }
            end = draft.start;
        }
    }

    /// Answers one request of a message. Fails if it is so wrong that there is no answer.
    fn answer_request(
        &mut self,
        part: &mut [u8],
        chain: &mut Option<Chain>,
        is_alone: bool,
        out: &mut Vec<u8>,
    ) -> Result<Option<Draft>> {
        let mut request = Request::parse(part)?;
        let is_related = request.has(RELATED);
        let is_orphan = is_related && chain.is_none();
        if !is_related || is_orphan {
            *chain = Some(Chain {
                session: request.session,
                tree: request.tree,
                ..Chain::default()
            });
        }
        let chain = chain.get_or_insert_default();
        let (command, session, is_signed) = (request.command, chain.session, request.has(SIGNED));
        let signer = self.authorize(part, command, session, is_signed);
        request = Request::parse(part)?;
        request.session = chain.session;
        if !request.has(ASYNC) {
            request.tree = chain.tree;
        }
        if command == Command::Cancel {
            if signer.is_ok() {
                self.cancel(&request);
            }
            return Ok(None);
        }

        let start = out.len();
        out.zeros(HEADER);
        let pending = self.pending.len();
        let result = match &signer {
            Err(status) => Err(*status),
            Ok(_) if is_orphan => Err(Status::INVALID_PARAMETER),
            Ok(_) if out.len() > MAX_ANSWER => Err(Status::INSUFFICIENT_RESOURCES),
            Ok(signer) => self.perform(&request, chain, is_alone, signer.as_ref(), out),
        };
        let status = result.unwrap_or_else(|status| {
            out.truncate(start + HEADER);
            put_error(out, &[], 0);
            status
        });
        if command == Command::Create && status.is_error() {
            chain.error = Some(status);
        }
        // Both can be new.
        request.session = chain.session;
        request.tree = chain.tree;

        let started = self.pending.get(pending).map(|pending| pending.id);
        let answer = Answer {
            status,
            credits: self.grant(&request),
            async_id: started,
        };
        put_header(&mut out[start..], &request, &answer);
        let signer = match command {
            Command::Negotiate => {
                extend(&mut self.preauth, &out[start..]);
                None
            }
            Command::SessionSetup => self.after_setup(&request, status, &out[start..]),
            _ => signer
                .ok()
                .flatten()
                .filter(|signer| started.is_none() || signer.can_sign_twice()),
        };
        Ok(Some(Draft { start, signer }))
    }

    /// Finds out whether a request may be done, and with whose key to sign the answer. Only the
    /// way to a login is open to everybody.
    fn authorize(
        &self,
        part: &mut [u8],
        command: Command,
        session: u64,
        is_signed: bool,
    ) -> Result<Option<Arc<Signer>>> {
        let is_open = match command {
            Command::Negotiate | Command::SessionSetup => true,
            Command::Echo => session == 0,
            _ => false,
        };
        if is_open {
            return Ok(None);
        }
        let session = self.sessions.get(&session);
        let session = session.ok_or(Status::USER_SESSION_DELETED)?;
        let signer = session.signer.clone().ok_or(Status::ACCESS_DENIED)?;
        if !is_signed || !signer.check(part) {
            return Err(Status::ACCESS_DENIED);
        }
        Ok(Some(signer))
    }

    fn perform(
        &mut self,
        request: &Request<'_>,
        chain: &mut Chain,
        is_alone: bool,
        signer: Option<&Arc<Signer>>,
        out: &mut Vec<u8>,
    ) -> Result<Status> {
        request.check_size()?;
        let is_hello = request.command == Command::Negotiate;
        let is_login = request.command == Command::SessionSetup;
        if is_hello == self.terms.is_some() || (is_hello || is_login) && !is_alone {
            // Nothing sensible can follow.
            self.is_ending = true;
            return Err(Status::INVALID_PARAMETER);
        }
        match request.command {
            Command::Negotiate => self.negotiate(request, out),
            Command::SessionSetup => self.set_up_session(request, chain, out),
            Command::Logoff => self.log_off(request, out),
            Command::TreeConnect => self.connect_tree(request, chain, out),
            Command::TreeDisconnect => self.disconnect_tree(request, out),
            Command::Echo | Command::Cancel => {
                put_done(out);
                Ok(Status::SUCCESS)
            }
            _ => {
                let result = match self.operate(request, chain, out) {
                    Err(status) if self.make_room(request, status) && is_alone => Outcome {
                        status: Status::PENDING,
                        pending: Some((
                            NO_FILE,
                            Reason::Room {
                                message: request.message.0.to_vec(),
                                until: Instant::now() + ROOM_TIME,
                            },
                        )),
                    },
                    result => result?,
                };
                let Some((handle, reason)) = result.pending else {
                    return Ok(result.status);
                };
                let signer = signer.ok_or(Status::ACCESS_DENIED)?.clone();
                self.postpone(request, signer, handle, reason)
            }
        }
    }

    /// The length of the data that a request is about has to be paid for.
    pub fn check_charge(&self, request: &Request<'_>, len: u32) -> Result<()> {
        if len > MAX_DATA || len > u32::from(request.charge.max(1)) * CREDIT {
            return Err(Status::INVALID_PARAMETER);
        }
        Ok(())
    }

    fn grant(&mut self, request: &Request<'_>) -> u16 {
        let charge = u32::from(request.charge).max(1);
        self.credits = self.credits.saturating_sub(charge);
        let wanted = u32::from(request.credits).max(1);
        // Without any, a client could never say anything again.
        let least = u32::from(self.credits == 0);
        let granted = wanted.min(MAX_CREDITS - self.credits).max(least);
        self.credits += granted;
        granted as u16
    }

    /// Says that the answer comes later.
    fn postpone(
        &mut self,
        request: &Request<'_>,
        signer: Arc<Signer>,
        handle: u64,
        reason: Reason,
    ) -> Result<Status> {
        if self.pending.len() >= MAX_PENDING {
            return Err(Status::INSUFFICIENT_RESOURCES);
        }
        let id = self.next_id();
        self.pending.push(Pending {
            id,
            request: Request {
                message: Fields(&[]),
                ..*request
            },
            signer,
            handle,
            reason,
        });
        Err(Status::PENDING)
    }

    fn cancel(&mut self, request: &Request<'_>) {
        let is_it = |it: &Pending| {
            it.request.session == request.session
                && if request.has(ASYNC) {
                    it.id == request.async_id
                } else {
                    it.request.id == request.id
                }
        };
        if let Some(at) = self.pending.iter().position(is_it) {
            let pending = self.pending.remove(at);
            // If this fails, so does the next thing that we do with the connection.
            let _ = self.finish(&pending, Status::CANCELLED);
        }
    }

    /// Answers the waiting requests that can be answered now.
    fn look_after_pending(&mut self) -> io::Result<()> {
        if self.checked.elapsed() >= WATCH_INTERVAL {
            self.leases.check_all();
            self.checked = Instant::now();
        }
        self.looked = Instant::now();
        self.is_due = false;
        for pending in std::mem::take(&mut self.pending) {
            if let Reason::Room { message, until } = &pending.reason {
                let mut out = vec![0; PREFIX + HEADER];
                let request = Request {
                    message: Fields(message),
                    ..pending.request
                };
                match self.try_again(&request, *until, &mut out) {
                    Some(status) => {
                        self.send_notices()?;
                        self.finish_with(&pending, status, out)?;
                    }
                    None => self.pending.push(pending),
                }
                continue;
            }
            let status = self.progress(pending.handle, &pending.reason);
            match status {
                Some(status) => self.finish(&pending, status)?,
                None => self.pending.push(pending),
            }
        }
        self.send_notices()
    }

    /// Does what did not work before, now that there may be room. Returns nothing if there is not.
    fn try_again(
        &mut self,
        request: &Request<'_>,
        until: Instant,
        out: &mut Vec<u8>,
    ) -> Option<Status> {
        let start = out.len();
        let mut chain = Chain {
            session: request.session,
            tree: request.tree,
            ..Chain::default()
        };
        match self.operate(request, &mut chain, out) {
            Ok(outcome) => Some(outcome.status),
            Err(status) if self.make_room(request, status) && Instant::now() < until => None,
            Err(status) => {
                out.truncate(start);
                put_error(out, &[], 0);
                Some(status)
            }
        }
    }

    /// Sends the second part of an answer.
    fn finish(&mut self, pending: &Pending, status: Status) -> io::Result<()> {
        let mut out = vec![0; PREFIX + HEADER];
        if status == Status::SUCCESS {
            put_done(&mut out);
        } else {
            put_error(&mut out, &[], 0);
        }
        self.finish_with(pending, status, out)
    }

    /// As [`finish`](Self::finish), with the body of the answer already in `out`.
    fn finish_with(
        &mut self,
        pending: &Pending,
        status: Status,
        mut out: Vec<u8>,
    ) -> io::Result<()> {
        let answer = Answer {
            status,
            // The first part had them already.
            credits: 0,
            async_id: Some(pending.id),
        };
        put_header(&mut out[PREFIX..], &pending.request, &answer);
        pending.signer.sign(&mut out[PREFIX..]);
        self.send(&mut out)
    }
}

/// The body of answers that say no more than that something was done.
pub fn put_done(out: &mut Vec<u8>) {
    out.u16(4);
    out.u16(0);
}

/// The body of answers that say why something was not done. The newest version of the protocol
/// divides `data` into `parts`.
pub fn put_error(out: &mut Vec<u8>, data: &[u8], parts: u8) {
    out.u16(9);
    out.u8(parts);
    out.u8(0);
    out.u32(data.len() as u32);
    out.bytes(data);
    if data.is_empty() {
        out.u8(0);
    }
}
