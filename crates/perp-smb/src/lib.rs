//! Lets a guest use a folder of the Mac as a network drive, with the protocol that every system
//! has a client for: SMB 2 and 3.
//!
//! The guest's connections come from the app's own network, so nothing listens on the Mac's real
//! one. Each is served by one thread, which does one request after the other.
//!
//! The guest is not trusted: it has to know the password and to sign everything, it cannot get
//! out of the folder, it cannot change anything if the folder is shared for reading, and it can
//! only make us hold a limited amount of memory and open files.
//!
//! Clients may keep what they have read until the Mac's file changes, but not what they write, because
//! programs on the Mac would not know about it.
//!
//! Left out: encryption, because the connection never leaves the Mac; and streams, extended attributes
//! and permissions of Windows, for which the Mac's files have no place.

#![deny(unsafe_code)]

mod connection;
mod files;
mod info;
mod lease;
mod names;
mod ntlm;
mod operations;
mod pipe;
mod session;
mod signing;
mod spnego;
mod status;
mod table;
#[cfg(test)]
mod tests;
mod time;
mod wire;

use connection::Connection;
use files::Files;
use ntlm::Account;
use rustix::process::{Resource, getrlimit};
use std::collections::HashMap;
use std::io;
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

/// How many connections there can be. Clients need one each, or a few.
const MAX_CONNECTIONS: usize = 32;
/// How many files can be open, if the process may have that many.
const MAX_OPEN: u64 = 4096;

/// What a guest calls a file, as in `\folder\file`. `path` starts at the top of the share, without a
/// slash. There is none if it leads out of there, or if its names are not text.
pub fn guest_path(path: &std::path::Path) -> Option<String> {
    names::Location::from_mac(path).map(|path| path.to_guest())
}

/// What a guest may do with the files.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Access {
    ReadOnly,
    /// Everything that the user of the Mac may do.
    Full,
}

pub struct Settings {
    /// What the guest calls the folder, as in `\\server\share`.
    pub share: String,
    /// The folder. Nothing outside can be reached, also not through symbolic links.
    pub root: PathBuf,
    pub access: Access,
    /// Who has to log in. The names of Windows users do not matter for it.
    pub user: String,
    pub password: String,
}

/// A shared folder.
pub struct Server {
    share: String,
    files: Arc<Files>,
    account: Account,
    /// Tells clients whether they talk to the same server as before.
    id: [u8; 16],
    /// For sessions, which have different numbers on all connections.
    last_session: AtomicU64,
    /// How many logins failed since the last good one.
    failures: AtomicU32,
    is_closed: AtomicBool,
    connections: Mutex<Connections>,
}

#[derive(Default)]
struct Connections {
    last: u64,
    streams: HashMap<u64, UnixStream>,
    /// On which connection a session is.
    sessions: HashMap<u64, u64>,
}

impl Server {
    /// Prepares to share a folder. Two files are needed for each one that the guest has open, and
    /// at most half of those that the process may have are used. So apps, which may only have few
    /// at first, should raise that limit before.
    pub fn new(settings: Settings) -> io::Result<Self> {
        let invalid = |text| Err(io::Error::new(io::ErrorKind::InvalidInput, text));
        let is_good_name = (1..=80).contains(&settings.share.chars().count())
            && !settings.share.contains(['\\', '/', '\0'])
            && !settings.share.eq_ignore_ascii_case(session::PIPES);
        if !is_good_name {
            return invalid("this name cannot be used for a shared folder");
        }
        if settings.user.is_empty() || settings.password.is_empty() {
            return invalid("a shared folder needs a user name and a password");
        }
        let limit = getrlimit(Resource::Nofile).current.unwrap_or(u64::MAX);
        let max = (limit / 4).min(MAX_OPEN);
        Ok(Self {
            files: Arc::new(Files::new(&settings.root, settings.access, max as usize)?),
            account: Account::new(&settings.user, &settings.password),
            share: settings.share,
            id: ntlm::random()?,
            last_session: AtomicU64::new(0),
            failures: AtomicU32::new(0),
            is_closed: AtomicBool::new(false),
            connections: Mutex::default(),
        })
    }

    /// Serves one connection of the guest until either side ends it.
    pub fn serve(&self, stream: UnixStream) -> io::Result<()> {
        let id = self.admit(&stream)?;
        let result = Connection::new(self, &stream, id).run();
        let mut connections = self.connections();
        connections.streams.remove(&id);
        connections
            .sessions
            .retain(|_, connection| *connection != id);
        match result {
            // It was us who ended it.
            Err(_) if self.is_closed() => Ok(()),
            result => result,
        }
    }

    fn admit(&self, stream: &UnixStream) -> io::Result<u64> {
        let mut connections = self.connections();
        if self.is_closed() {
            return Err(io::ErrorKind::ConnectionAborted.into());
        }
        if connections.streams.len() >= MAX_CONNECTIONS {
            return Err(io::ErrorKind::QuotaExceeded.into());
        }
        connections.last += 1;
        let id = connections.last;
        connections.streams.insert(id, stream.try_clone()?);
        Ok(id)
    }

    /// Ends all connections, and lets nobody in any more. What is being read or written at this
    /// moment is still finished. Sharing again, or with other settings, takes a new server.
    pub fn close(&self) {
        let connections = self.connections();
        self.is_closed.store(true, Ordering::SeqCst);
        for stream in connections.streams.values() {
            let _ = stream.shutdown(Shutdown::Both);
        }
    }

    fn is_closed(&self) -> bool {
        self.is_closed.load(Ordering::SeqCst)
    }

    fn connections(&self) -> MutexGuard<'_, Connections> {
        self.connections
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Notes that `session` is on `connection`. The client may have lost an earlier one, whose
    /// files would only be in its way.
    fn replace_session(&self, session: u64, connection: u64, previous: u64) {
        let mut connections = self.connections();
        connections.sessions.insert(session, connection);
        let old = connections.sessions.get(&previous);
        if let Some(old) = old.filter(|old| **old != connection)
            && let Some(stream) = connections.streams.get(old)
        {
            let _ = stream.shutdown(Shutdown::Both);
        }
    }
}
