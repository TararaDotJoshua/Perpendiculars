//! What a client may keep to itself about files, as long as nobody else changes them.
//!
//! With a lease for a file, a client remembers its content and facts instead of asking each time,
//! and keeps it open for a while after the last program closed it. Programs on the Mac know nothing
//! about leases. So the system tells us when they change something, and we take the lease back.
//! That takes a moment, as between two computers.
//!
//! What a client writes, it may never keep to itself: programs on the Mac could not see it.

use crate::files::{Files, Open};
use crate::status::Status;
use crate::table::FileKey;
use crate::wire::{Command, Fields, HEADER, Put, Result, set};
use nix::libc::timespec;
use nix::sys::event::{EvFlags, EventFilter, FilterFlag, KEvent, Kqueue};
use rustix::fs::{Stat, fstat};
use std::collections::HashMap;
use std::fs::File;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::sync::{Arc, Weak};

/// The client chooses one for each file, and uses it whenever it opens that file.
pub type Key = [u8; 16];

/// It may remember what it has read.
pub const READ: u32 = 1;
/// It may keep the file open.
pub const HANDLES: u32 = 2;

/// Each lease needs an open file, and so do the folders around it.
const MAX_LEASES: usize = 1024;

/// What a client asks for when it opens a file.
pub struct Wanted {
    key: Key,
    state: u32,
    /// What only the second version of leases has: a flag, the lease of the folder, and a number
    /// that goes up with each change of the lease.
    newer: Option<(u32, Key, u16)>,
}

impl Wanted {
    pub fn key(&self) -> &Key {
        &self.key
    }

    pub fn parse(data: Fields<'_>) -> Result<Self> {
        const PARENT_IS_SET: u32 = 4;
        let newer = match data.0.len() {
            32 => None,
            52 => Some((
                data.u32(20)? & PARENT_IS_SET,
                data.array(32)?,
                data.u16(48)?,
            )),
            _ => return Err(Status::INVALID_PARAMETER),
        };
        Ok(Self {
            key: data.array(0)?,
            state: data.u32(16)?,
            newer,
        })
    }

    fn answer(&self, lease: &Lease) -> Vec<u8> {
        const IS_BREAKING: u32 = 2;
        let mut data = Vec::new();
        data.bytes(&self.key);
        data.u32(lease.state);
        let flags = if lease.is_breaking { IS_BREAKING } else { 0 };
        data.u32(flags | self.newer.map_or(0, |(flags, ..)| flags));
        data.zeros(8);
        if let Some((_, parent, _)) = &self.newer {
            data.bytes(parent);
            data.u16(lease.epoch);
            data.u16(0);
        }
        data
    }
}

/// Changes with everything that somebody does to a file.
type Stamp = (i64, [i64; 4], u32, u32);

fn stamp(file: &File) -> Option<Stamp> {
    let stat: Stat = fstat(file).ok()?;
    let times = [
        stat.st_mtime,
        stat.st_mtime_nsec,
        stat.st_ctime,
        stat.st_ctime_nsec,
    ];
    Some((stat.st_size, times, stat.st_nlink.into(), stat.st_flags))
}

struct Lease {
    file: FileKey,
    /// Gone when the client has closed everything that it opened with this lease.
    user: Weak<Key>,
    state: u32,
    epoch: u16,
    is_newer: bool,
    /// The client was asked to close what it keeps open, and did not answer yet.
    is_breaking: bool,
    /// It was moved, so that we would no longer hear if the folders around it change. Then the
    /// client gets nothing more until it has closed the file.
    is_moved: bool,
    watch: File,
    /// How the file was when the client last did something to it.
    stamp: Option<Stamp>,
    folders: Vec<FileKey>,
}

struct Folder {
    _watch: Arc<OwnedFd>,
    leases: usize,
}

/// Tells the client that it has lost a lease.
pub struct Notice {
    key: Key,
    from: u32,
    epoch: u16,
}

impl Notice {
    /// Appends the message to `out`.
    pub fn put(&self, out: &mut Vec<u8>) {
        const FROM_SERVER: u32 = 1;
        const WANTS_ANSWER: u32 = 1;
        let start = out.len();
        out.zeros(HEADER);
        let header = &mut out[start..];
        set(header, 0, b"\xfeSMB");
        set(header, 4, &(HEADER as u16).to_le_bytes());
        set(header, 12, &(Command::OplockBreak as u16).to_le_bytes());
        set(header, 16, &FROM_SERVER.to_le_bytes());
        // It answers no request.
        set(header, 24, &u64::MAX.to_le_bytes());
        out.u16(44);
        out.u16(self.epoch);
        let has_handles = self.from & HANDLES != 0;
        out.u32(if has_handles { WANTS_ANSWER } else { 0 });
        out.bytes(&self.key);
        out.u32(self.from);
        out.zeros(16);
    }
}

#[derive(Clone, Copy)]
enum Watched {
    File(Key),
    Folder(FileKey),
}

/// The leases of one connection.
pub struct Leases {
    /// Where the system tells us about changes. Without it, there are no leases.
    queue: Option<Kqueue>,
    leases: HashMap<Key, Lease>,
    folders: HashMap<FileKey, Folder>,
    /// By descriptor.
    watched: HashMap<usize, Watched>,
    /// For the client.
    pub notices: Vec<Notice>,
}

impl Leases {
    pub fn new() -> Self {
        Self {
            queue: Kqueue::new().ok(),
            leases: HashMap::new(),
            folders: HashMap::new(),
            watched: HashMap::new(),
            notices: Vec::new(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.leases.is_empty()
    }

    /// Is readable when there are [changes](Self::look).
    pub fn events(&self) -> Option<BorrowedFd<'_>> {
        self.queue.as_ref().map(AsFd::as_fd)
    }

    /// Gives the client as much of what it wants as possible for a file that it has just opened,
    /// and `has_changed` with that. Returns what to keep as long as it is open, and what to answer.
    pub fn grant(
        &mut self,
        wanted: &Wanted,
        open: &Open,
        has_changed: bool,
        files: &Files,
    ) -> Option<(Arc<Key>, Vec<u8>)> {
        if has_changed {
            self.refresh(&wanted.key);
        } else {
            self.check(&wanted.key);
        }
        let mut state = wanted.state & open.lease_limits();
        if state & READ == 0 {
            // That it keeps files open is only of use if it remembers something about them.
            state = 0;
        }
        if let Some(lease) = self.leases.get_mut(&wanted.key) {
            if lease.file != open.key() {
                return None;
            }
            let user = lease.user.upgrade()?;
            if !lease.is_breaking && !lease.is_moved && lease.state | state != lease.state {
                lease.stamp = stamp(&lease.watch);
                lease.state |= state;
                lease.epoch = lease.epoch.wrapping_add(1);
            }
            return Some((user, wanted.answer(lease)));
        }
        if state == 0 || self.leases.len() >= MAX_LEASES {
            return None;
        }
        let way = files.way(open.location(), open.key())?;
        let watch = open.duplicate()?;
        let what = FilterFlag::NOTE_WRITE
            | FilterFlag::NOTE_EXTEND
            | FilterFlag::NOTE_ATTRIB
            | FilterFlag::NOTE_LINK
            | MOVED;
        self.watch(&watch, what, Watched::File(wanted.key))?;
        let mut folders = Vec::new();
        for (key, folder) in way {
            if let Some(known) = self.folders.get_mut(&key) {
                known.leases += 1;
            } else if self.watch(&folder, MOVED, Watched::Folder(key)).is_some() {
                let _watch = folder;
                self.folders.insert(key, Folder { _watch, leases: 1 });
            } else {
                self.let_go(&watch, &folders);
                return None;
            }
            folders.push(key);
        }
        let user = Arc::new(wanted.key);
        let lease = Lease {
            file: open.key(),
            user: Arc::downgrade(&user),
            state,
            epoch: wanted.newer.map_or(0, |(.., epoch)| epoch.wrapping_add(1)),
            is_newer: wanted.newer.is_some(),
            is_breaking: false,
            is_moved: false,
            stamp: stamp(&watch),
            watch,
            folders,
        };
        let answer = wanted.answer(&lease);
        self.leases.insert(wanted.key, lease);
        Some((user, answer))
    }

    fn watch(&mut self, file: &impl AsRawFd, what: FilterFlag, watched: Watched) -> Option<()> {
        let number = file.as_raw_fd() as usize;
        let add = EvFlags::EV_ADD | EvFlags::EV_CLEAR;
        let event = KEvent::new(number, EventFilter::EVFILT_VNODE, add, what, 0, 0);
        self.queue.as_ref()?.kevent(&[event], &mut [], None).ok()?;
        self.watched.insert(number, watched);
        Some(())
    }

    /// The system stops watching when the files are closed.
    fn let_go(&mut self, watch: &File, folders: &[FileKey]) {
        self.watched.remove(&(watch.as_raw_fd() as usize));
        for key in folders {
            let Some(folder) = self.folders.get_mut(key) else {
                continue;
            };
            folder.leases -= 1;
            if folder.leases == 0 {
                self.watched.remove(&(folder._watch.as_raw_fd() as usize));
                self.folders.remove(key);
            }
        }
    }

    /// Forgets the leases that nothing is open with any more.
    pub fn tidy(&mut self) {
        let unused = self
            .leases
            .extract_if(|_, lease| lease.user.strong_count() == 0);
        for (_, lease) in unused.collect::<Vec<_>>() {
            self.let_go(&lease.watch, &lease.folders);
        }
    }

    /// Like [`tidy`](Self::tidy), for one of them.
    pub fn close(&mut self, key: &Key) {
        let lease = self.leases.get(key);
        if lease.is_some_and(|lease| lease.user.strong_count() == 0)
            && let Some(lease) = self.leases.remove(key)
        {
            self.let_go(&lease.watch, &lease.folders);
        }
    }

    /// Finds out what the system has to say, and takes back leases for what others have changed.
    pub fn look(&mut self) {
        const AT_ONCE: timespec = timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        let nothing = KEvent::new(
            0,
            EventFilter::EVFILT_VNODE,
            EvFlags::empty(),
            FilterFlag::empty(),
            0,
            0,
        );
        let mut events = [nothing; 64];
        loop {
            let Some(queue) = &self.queue else {
                return;
            };
            let count = queue
                .kevent(&[], &mut events, Some(AT_ONCE))
                .unwrap_or_default();
            for event in &events[..count] {
                match self.watched.get(&event.ident()).copied() {
                    Some(Watched::File(key)) if event.fflags().intersects(MOVED) => {
                        self.moved(&key);
                    }
                    Some(Watched::File(key)) => self.check(&key),
                    Some(Watched::Folder(folder)) => {
                        // Other files may have these names now.
                        let keys = self.which(|_, lease| lease.folders.contains(&folder));
                        keys.iter().for_each(|key| self.moved(key));
                    }
                    None => {}
                }
            }
            if count < events.len() {
                return;
            }
        }
    }

    /// Looks at all files, for the few ways to change one that the system says nothing about.
    pub fn check_all(&mut self) {
        let keys: Vec<Key> = self.leases.keys().copied().collect();
        keys.iter().for_each(|key| self.check(key));
    }

    /// Takes a lease back if somebody else has changed the file.
    pub fn check(&mut self, key: &Key) {
        let lease = self.leases.get(key).filter(|lease| lease.state != 0);
        if lease.is_some_and(|lease| stamp(&lease.watch) != lease.stamp) {
            self.take_back(key);
        }
    }

    /// The client itself has changed the file, and knows about it.
    pub fn refresh(&mut self, key: &Key) {
        if let Some(lease) = self.leases.get_mut(key) {
            lease.stamp = stamp(&lease.watch);
        }
    }

    /// The file has another name now, or none.
    pub fn moved(&mut self, key: &Key) {
        self.take_back(key);
        if let Some(lease) = self.leases.get_mut(key) {
            lease.is_moved = true;
        }
    }

    fn take_back(&mut self, key: &Key) {
        let Some(lease) = self.leases.get_mut(key).filter(|lease| lease.state != 0) else {
            return;
        };
        let from = std::mem::take(&mut lease.state);
        lease.epoch = lease.epoch.wrapping_add(1);
        lease.is_breaking = from & HANDLES != 0;
        self.notices.push(Notice {
            key: *key,
            from,
            epoch: if lease.is_newer { lease.epoch } else { 0 },
        });
    }

    fn which(&self, is_it: impl Fn(&Key, &Lease) -> bool) -> Vec<Key> {
        let leases = self.leases.iter();
        leases
            .filter(|(key, lease)| is_it(key, lease))
            .map(|(key, _)| *key)
            .collect()
    }

    /// Has the client close the file where it only keeps it open, because that is in the way of
    /// something else. Not for the lease `except`. Returns whether it may do so soon.
    pub fn make_room(&mut self, file: FileKey, except: Option<&Key>) -> bool {
        let keys = self.which(|key, lease| lease.file == file && Some(key) != except);
        keys.iter().for_each(|key| self.take_back(key));
        keys.iter().any(|key| self.leases[key].is_breaking)
    }

    /// The client has closed what it could.
    pub fn acknowledge(&mut self, key: &Key, state: u32) -> Result<()> {
        let lease = self.leases.get_mut(key);
        let lease = lease.ok_or(Status::OBJECT_NAME_NOT_FOUND)?;
        if !lease.is_breaking {
            return Err(Status::UNSUCCESSFUL);
        }
        if state != 0 {
            return Err(Status::REQUEST_NOT_ACCEPTED);
        }
        lease.is_breaking = false;
        Ok(())
    }
}

/// Something else may have the name now.
const MOVED: FilterFlag = FilterFlag::NOTE_DELETE
    .union(FilterFlag::NOTE_RENAME)
    .union(FilterFlag::NOTE_REVOKE);
