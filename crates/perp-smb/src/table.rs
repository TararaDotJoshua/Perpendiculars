//! What all connections have open. Clients rely on the rules of Windows for files that several
//! programs use: who may open them together, locks on parts of them, and that deleted files stay
//! until the last one is done with them.

use crate::status::Status;
use crate::wire::Result;
use std::collections::HashMap;
use std::hash::Hash;
use std::sync::{Mutex, MutexGuard};

/// The bits in what a client may do with a file.
pub mod access {
    pub const READ_DATA: u32 = 1;
    pub const WRITE_DATA: u32 = 1 << 1;
    pub const APPEND_DATA: u32 = 1 << 2;
    pub const WRITE_EXTRAS: u32 = 1 << 4;
    pub const EXECUTE: u32 = 1 << 5;
    pub const DELETE_CHILD: u32 = 1 << 6;
    pub const WRITE_ATTRIBUTES: u32 = 1 << 8;
    pub const DELETE: u32 = 1 << 16;
    pub const WRITE_PERMISSIONS: u32 = 1 << 18;
    pub const WRITE_OWNER: u32 = 1 << 19;

    /// Everything that reads anything but the content.
    pub const LOOK: u32 = 0x0012_0088;
    /// Everything that reads.
    pub const READ: u32 = LOOK | READ_DATA | EXECUTE;
    pub const ALL: u32 = 0x001f_01ff;
    /// Everything that changes something.
    pub const CHANGE: u32 = WRITE_DATA
        | APPEND_DATA
        | WRITE_EXTRAS
        | DELETE_CHILD
        | WRITE_ATTRIBUTES
        | DELETE
        | WRITE_PERMISSIONS
        | WRITE_OWNER;
}

const SHARE_READ: u32 = 1;
const SHARE_WRITE: u32 = 2;
const SHARE_DELETE: u32 = 4;

const MAX_LOCKS: usize = 1024;

/// Identifies a file on the Mac: its volume and its number there.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct FileKey {
    pub volume: i32,
    pub number: u64,
}

/// A client's hold on a file.
struct Holder {
    id: u64,
    access: u32,
    share: u32,
}

/// Part of a file that somebody has for themselves.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Range {
    pub start: u64,
    pub len: u64,
}

impl Range {
    pub fn new(start: u64, len: u64) -> Result<Self> {
        match start.checked_add(len.saturating_sub(1)) {
            Some(_) => Ok(Self { start, len }),
            None => Err(Status::INVALID_LOCK_RANGE),
        }
    }

    fn overlaps(self, other: Self) -> bool {
        let last = |range: Self| range.start.saturating_add(range.len.saturating_sub(1));
        self.len > 0 && other.len > 0 && self.start <= last(other) && other.start <= last(self)
    }
}

struct Lock {
    holder: u64,
    range: Range,
    is_exclusive: bool,
}

struct Shared<E> {
    holders: Vec<Holder>,
    locks: Vec<Lock>,
    /// The file is going to be deleted, under this name.
    doomed: Option<E>,
}

/// Knows the open files by their keys. `E` is what is needed to delete one.
pub struct Table<E> {
    files: Mutex<Files<E>>,
    max: usize,
}

struct Files<E> {
    shared: HashMap<FileKey, Shared<E>>,
    count: usize,
}

impl<E> Table<E> {
    /// For at most `max` open files.
    pub fn new(max: usize) -> Self {
        let files = Mutex::new(Files {
            shared: HashMap::new(),
            count: 0,
        });
        Self { files, max }
    }

    fn files(&self) -> MutexGuard<'_, Files<E>> {
        self.files
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Lets `id` have the file, if that is fine with everybody who has it already.
    pub fn open(&self, key: FileKey, id: u64, access: u32, share: u32) -> Result<()> {
        let mut files = self.files();
        if files.count >= self.max {
            return Err(Status::TOO_MANY_OPENED_FILES);
        }
        let new = Holder { id, access, share };
        if let Some(shared) = files.shared.get(&key) {
            if shared.doomed.is_some() {
                return Err(Status::DELETE_PENDING);
            }
            let fits = |old: &Holder| allows(old, &new) && allows(&new, old);
            if !shared.holders.iter().all(fits) {
                return Err(Status::SHARING_VIOLATION);
            }
        }
        files.count += 1;
        let shared = files.shared.entry(key).or_insert_with(|| Shared {
            holders: Vec::new(),
            locks: Vec::new(),
            doomed: None,
        });
        shared.holders.push(new);
        Ok(())
    }

    pub fn is_full(&self) -> bool {
        self.files().count >= self.max
    }

    /// Ends what [`open`](Self::open) began. Returns what to delete now, if this was the last one.
    pub fn close(&self, key: FileKey, id: u64) -> Option<E> {
        let mut files = self.files();
        let shared = files.shared.get_mut(&key)?;
        let count = shared.holders.len();
        shared.holders.retain(|holder| holder.id != id);
        shared.locks.retain(|lock| lock.holder != id);
        let closed = count - shared.holders.len();
        let is_last = shared.holders.is_empty();
        files.count -= closed;
        if !is_last {
            return None;
        }
        files.shared.remove(&key)?.doomed
    }

    /// Has the file deleted once nobody has it open any more, or not after all.
    pub fn doom(&self, key: FileKey, name: Option<E>) {
        if let Some(shared) = self.files().shared.get_mut(&key) {
            shared.doomed = name;
        }
    }

    pub fn is_doomed(&self, key: FileKey) -> bool {
        let files = self.files();
        files.shared.get(&key).is_some_and(|it| it.doomed.is_some())
    }

    pub fn is_open(&self, key: FileKey) -> bool {
        self.files().shared.contains_key(&key)
    }

    pub fn lock(&self, key: FileKey, id: u64, range: Range, is_exclusive: bool) -> Result<()> {
        let mut files = self.files();
        let shared = files.shared.get_mut(&key).ok_or(Status::FILE_CLOSED)?;
        let conflicts =
            |lock: &Lock| (is_exclusive || lock.is_exclusive) && lock.range.overlaps(range);
        if shared.locks.iter().any(conflicts) {
            return Err(Status::LOCK_NOT_GRANTED);
        }
        if shared.locks.len() >= MAX_LOCKS {
            return Err(Status::INSUFFICIENT_RESOURCES);
        }
        shared.locks.push(Lock {
            holder: id,
            range,
            is_exclusive,
        });
        Ok(())
    }

    pub fn unlock(&self, key: FileKey, id: u64, range: Range) -> Result<()> {
        let mut files = self.files();
        let shared = files.shared.get_mut(&key).ok_or(Status::FILE_CLOSED)?;
        let is_it = |lock: &Lock| lock.holder == id && lock.range == range;
        let at = shared.locks.iter().position(is_it);
        shared.locks.remove(at.ok_or(Status::RANGE_NOT_LOCKED)?);
        Ok(())
    }

    /// Whether locks of others, or its own shared ones if it writes, keep `id` from using a part.
    pub fn check(&self, key: FileKey, id: u64, range: Range, writes: bool) -> Result<()> {
        let files = self.files();
        let forbids = |lock: &Lock| {
            let is_in_the_way = if lock.is_exclusive {
                lock.holder != id
            } else {
                writes
            };
            is_in_the_way && lock.range.overlaps(range)
        };
        match files.shared.get(&key) {
            Some(shared) if shared.locks.iter().any(forbids) => Err(Status::FILE_LOCK_CONFLICT),
            _ => Ok(()),
        }
    }
}

/// Whether `holder` is fine with what `other` does.
fn allows(holder: &Holder, other: &Holder) -> bool {
    let kinds = [
        (access::READ_DATA | access::EXECUTE, SHARE_READ),
        (access::WRITE_DATA | access::APPEND_DATA, SHARE_WRITE),
        (access::DELETE, SHARE_DELETE),
    ];
    // Looking at the attributes is always possible, and forbids nothing.
    let uses_it = |holder: &Holder| kinds.iter().any(|(kind, _)| holder.access & kind != 0);
    !uses_it(holder)
        || kinds
            .iter()
            .all(|(kind, share)| other.access & kind == 0 || holder.share & share != 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: FileKey = FileKey {
        volume: 1,
        number: 2,
    };
    const ALL_SHARED: u32 = SHARE_READ | SHARE_WRITE | SHARE_DELETE;

    #[test]
    fn files_are_shared_if_everybody_agrees() {
        let table = Table::<()>::new(10);
        table.open(KEY, 1, access::READ_DATA, SHARE_READ).unwrap();
        let open = |access, share| table.open(KEY, 2, access, share);
        assert_eq!(
            open(access::WRITE_DATA, ALL_SHARED),
            Err(Status::SHARING_VIOLATION)
        );
        assert_eq!(open(access::READ_DATA, 0), Err(Status::SHARING_VIOLATION));
        assert_eq!(open(access::LOOK, 0), Ok(()));
        assert_eq!(open(access::READ_DATA, SHARE_READ), Ok(()));
    }

    #[test]
    fn deleted_files_go_with_the_last_holder() {
        let table = Table::new(2);
        table.open(KEY, 1, access::ALL, ALL_SHARED).unwrap();
        table.open(KEY, 2, access::ALL, ALL_SHARED).unwrap();
        let too_many = table.open(KEY, 3, access::ALL, ALL_SHARED);
        assert_eq!(too_many, Err(Status::TOO_MANY_OPENED_FILES));
        table.doom(KEY, Some("name"));
        assert_eq!(table.close(KEY, 1), None);
        let again = table.open(KEY, 3, access::ALL, ALL_SHARED);
        assert_eq!(again, Err(Status::DELETE_PENDING));
        assert_eq!(table.close(KEY, 2), Some("name"));
        assert_eq!(table.close(KEY, 2), None);
        assert!(!table.is_open(KEY));
        table.open(KEY, 3, access::ALL, 0).unwrap();
    }

    #[test]
    fn locks_keep_others_out() {
        let table = Table::<()>::new(10);
        for id in [1, 2] {
            table.open(KEY, id, access::ALL, ALL_SHARED).unwrap();
        }
        let range = |start, len| Range::new(start, len).unwrap();
        table.lock(KEY, 1, range(10, 10), true).unwrap();
        table.lock(KEY, 1, range(30, 10), false).unwrap();

        let conflict = Err(Status::FILE_LOCK_CONFLICT);
        assert_eq!(table.check(KEY, 1, range(0, 100), false), Ok(()));
        assert_eq!(table.check(KEY, 2, range(19, 1), false), conflict);
        assert_eq!(table.check(KEY, 2, range(20, 20), false), Ok(()));
        assert_eq!(table.check(KEY, 2, range(20, 20), true), conflict);
        assert_eq!(table.check(KEY, 1, range(30, 1), true), conflict);

        let taken = Err(Status::LOCK_NOT_GRANTED);
        assert_eq!(table.lock(KEY, 2, range(0, u64::MAX), true), taken);
        assert_eq!(table.lock(KEY, 2, range(39, 5), false), Ok(()));
        let not_mine = table.unlock(KEY, 2, range(10, 10));
        assert_eq!(not_mine, Err(Status::RANGE_NOT_LOCKED));
        table.unlock(KEY, 1, range(10, 10)).unwrap();
        assert_eq!(table.lock(KEY, 2, range(10, 10), true), Ok(()));
        table.close(KEY, 2);
        assert_eq!(table.check(KEY, 1, range(0, 30), false), Ok(()));

        assert!(Range::new(u64::MAX, 2).is_err());
        assert!(Range::new(u64::MAX, 1).is_ok());
    }
}
