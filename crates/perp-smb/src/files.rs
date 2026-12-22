//! The files of the Mac, below one folder that nothing gets out of.
//!
//! Paths are followed one name at a time, from an open folder to the next one. So it does not
//! matter if somebody moves folders or replaces them with links in the meantime. Symbolic links
//! are followed here, not by the system, and only while they stay in the share.

use crate::Access;
use crate::lease;
use crate::names::{Location, Pattern, decomposed, link_target, to_guest};
use crate::status::Status;
use crate::table::{FileKey, Range, Table, access};
use crate::time;
use crate::wire::Result;
use rustix::fs::{AtFlags, Dir, FileType, Mode, OFlags, RenameFlags, Stat, StatFs};
use rustix::fs::{
    accessat, fchmod, fstat, fstatfs, fsync, ftruncate, getpath, mkdirat, openat, readlinkat,
};
use rustix::fs::{renameat, renameat_with, statat, unlinkat};
use rustix::io::Errno;
use std::ffi::{OsStr, OsString};
use std::fs::{File, FileTimes};
use std::os::darwin::fs::FileTimesExt;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// Opens a folder only to go through it, for which one need not be allowed to list it.
const PASS: OFlags = OFlags::from_bits_retain(0x4000_0000).union(OFlags::DIRECTORY);
/// Links fail to open, and nothing waits for the other end of a pipe.
const CAREFUL: OFlags = OFlags::NOFOLLOW
    .union(OFlags::NONBLOCK)
    .union(OFlags::NOCTTY)
    .union(OFlags::CLOEXEC);

/// Flags of files on the Mac.
const LOCKED: u32 = 0x2 | 0x2_0000;
const HIDDEN: u32 = 0x8000;
/// The content is in iCloud, and reading it would fetch it.
const ELSEWHERE: u32 = 0x4000_0000;

/// The attributes of files in Windows.
pub mod attributes {
    pub const READ_ONLY: u32 = 0x1;
    pub const HIDDEN: u32 = 0x2;
    pub const DIRECTORY: u32 = 0x10;
    pub const NORMAL: u32 = 0x80;
    pub const OFFLINE: u32 = 0x1000;
    pub const RECALL_ON_DATA_ACCESS: u32 = 0x40_0000;
}

/// How often links may lead to other links.
const MAX_LINKS: usize = 40;
const MAX_FOLDERS: usize = 512;
/// How often to try again if something appears or disappears in the meantime.
const ATTEMPTS: usize = 4;

pub struct Files {
    root: Arc<OwnedFd>,
    path: PathBuf,
    volume: i32,
    access: Access,
    table: Table<Entry>,
    last_id: AtomicU64,
}

/// A name in a folder.
#[derive(Clone)]
struct Entry {
    folder: Arc<OwnedFd>,
    name: OsString,
    /// What had this name when we looked.
    key: FileKey,
}

/// What is at a location.
enum Found {
    /// The entry with this name, and the one that has the content. They are different for links.
    Usable(Entry, Entry, Stat),
    /// A link that leads nowhere, or out of the share.
    Stray(Entry, Stat),
    /// Nothing, but it could be made here.
    Nothing(Arc<OwnedFd>, OsString),
}

/// What Windows wants to know about files.
#[derive(Clone, Copy, Debug)]
pub struct Facts {
    pub created: u64,
    pub accessed: u64,
    pub written: u64,
    pub changed: u64,
    pub size: u64,
    pub allocated: u64,
    pub attributes: u32,
    pub id: u64,
    pub volume: i32,
    pub links: u32,
}

impl Facts {
    /// For entries that the Mac says nothing about.
    const UNKNOWN: Self = Self {
        created: 0,
        accessed: 0,
        written: 0,
        changed: 0,
        size: 0,
        allocated: 0,
        attributes: attributes::NORMAL,
        id: 0,
        volume: 0,
        links: 1,
    };

    pub fn is_directory(&self) -> bool {
        self.attributes & attributes::DIRECTORY != 0
    }
}

fn key(stat: &Stat) -> FileKey {
    FileKey {
        volume: stat.st_dev,
        number: stat.st_ino,
    }
}

fn kind(stat: &Stat) -> FileType {
    FileType::from_raw_mode(stat.st_mode)
}

fn is_read_only(stat: &Stat) -> bool {
    kind(stat) == FileType::RegularFile
        && (stat.st_mode & 0o222 == 0 || stat.st_flags & LOCKED != 0)
}

impl Entry {
    fn stat(&self) -> rustix::io::Result<Stat> {
        statat(&self.folder, &self.name, AtFlags::SYMLINK_NOFOLLOW)
    }

    /// Checks that nobody put something else there.
    fn check(&self) -> Result<Stat> {
        let stat = self.stat()?;
        if key(&stat) == self.key {
            Ok(stat)
        } else {
            Err(Status::OBJECT_NAME_NOT_FOUND)
        }
    }

    fn open(&self, mode: OFlags) -> rustix::io::Result<File> {
        openat(&self.folder, &self.name, mode | CAREFUL, Mode::empty()).map(File::from)
    }

    fn delete(&self) -> Result<()> {
        let flags = match kind(&self.check()?) {
            FileType::Directory => AtFlags::REMOVEDIR,
            _ => AtFlags::empty(),
        };
        Ok(unlinkat(&self.folder, &self.name, flags)?)
    }
}

/// Follows a path.
struct Walker<'a> {
    files: &'a Files,
    /// The folders that we are in, without the topmost one.
    folders: Vec<Arc<OwnedFd>>,
    links: usize,
}

impl Walker<'_> {
    fn folder(&self) -> &Arc<OwnedFd> {
        self.folders.last().unwrap_or(&self.files.root)
    }

    fn enter(&mut self, name: &OsStr) -> Result<()> {
        match name.as_bytes() {
            b"" | b"." => return Ok(()),
            b".." => return self.leave(),
            _ => {}
        }
        if self.folders.len() >= MAX_FOLDERS {
            return Err(Status::NAME_TOO_LONG);
        }
        match openat(self.folder(), name, PASS | CAREFUL, Mode::empty()) {
            Ok(folder) => {
                self.folders.push(Arc::new(folder));
                Ok(())
            }
            Err(error) => {
                let target = readlinkat(self.folder(), name, Vec::new()).map_err(|_| error)?;
                let names = self.follow(target.into_bytes())?;
                names.iter().try_for_each(|name| self.enter(name))
            }
        }
    }

    fn leave(&mut self) -> Result<()> {
        // Above the root of the Mac is the root itself.
        if self.folders.pop().is_none() && self.files.path != Path::new("/") {
            return Err(Status::ACCESS_DENIED);
        }
        Ok(())
    }

    /// Goes to where a link starts, and returns the names to follow from there.
    fn follow(&mut self, target: Vec<u8>) -> Result<Vec<OsString>> {
        self.links += 1;
        if self.links > MAX_LINKS {
            return Err(Status::ACCESS_DENIED);
        }
        let is_absolute = target.first() == Some(&b'/');
        if !is_absolute {
            return Ok(link_target(target));
        }
        let target = PathBuf::from(OsStr::from_bytes(&target));
        let inside = target
            .strip_prefix(&self.files.path)
            .map_err(|_| Status::ACCESS_DENIED)?;
        self.folders.clear();
        Ok(link_target(inside.as_os_str().as_bytes().to_vec()))
    }

    /// Finds what has the content of `name` in this folder.
    fn resolve(&mut self, mut name: OsString) -> Result<(Entry, Stat)> {
        loop {
            let entry = |stat: &Stat| Entry {
                folder: self.folder().clone(),
                name: name.clone(),
                key: key(stat),
            };
            let stat = statat(self.folder(), &name, AtFlags::SYMLINK_NOFOLLOW)?;
            if kind(&stat) != FileType::Symlink {
                return Ok((entry(&stat), stat));
            }
            let target = readlinkat(self.folder(), &name, Vec::new())?;
            let mut names = self.follow(target.into_bytes())?;
            name = names.pop().unwrap_or_default();
            names.iter().try_for_each(|name| self.enter(name))?;
            if name == ".." {
                self.leave()?;
            }
            if matches!(name.as_bytes(), b"" | b"..") {
                name = ".".into();
            }
        }
    }

    /// The name as the file system has it, if it cares about how accents are spelled.
    fn spell(&self, name: &str) -> OsString {
        let is_here = |name: &str| {
            let stat = statat(self.folder(), name, AtFlags::SYMLINK_NOFOLLOW);
            !matches!(stat, Err(Errno::NOENT))
        };
        if !name.is_ascii() && !is_here(name) {
            let other = decomposed(name);
            if is_here(&other) {
                return other.into();
            }
        }
        name.into()
    }
}

/// How a client wants to open something.
pub struct Wish {
    pub location: Location,
    pub access: u32,
    pub share: u32,
    pub disposition: u32,
    pub options: u32,
    pub attributes: u32,
}

/// What to do depending on whether it exists. The one that is missing here is number 3, which opens
/// or creates it.
const SUPERSEDE: u32 = 0;
const OPEN: u32 = 1;
const CREATE: u32 = 2;
const OVERWRITE: u32 = 4;
const OVERWRITE_IF: u32 = 5;

const DIRECTORY: u32 = 0x1;
const NOT_DIRECTORY: u32 = 0x40;
const DELETE_ON_CLOSE: u32 = 0x1000;
const BY_ID: u32 = 0x2000;

const SYSTEM_SECURITY: u32 = 1 << 24;
const MAXIMUM: u32 = 1 << 25;
/// Bits that stand for several others.
const GENERIC: [(u32, u32); 4] = [
    (1 << 28, access::ALL),
    (1 << 29, 0x0012_00a0),
    (1 << 30, 0x0012_0116),
    (1 << 31, 0x0012_0089),
];

impl Wish {
    fn wants(&self, option: u32) -> bool {
        self.options & option != 0
    }

    fn overwrites(&self) -> bool {
        matches!(self.disposition, SUPERSEDE | OVERWRITE | OVERWRITE_IF)
    }

    fn wants_maximum(&self) -> bool {
        self.access & MAXIMUM != 0
    }

    fn reads(&self) -> bool {
        self.access & (access::READ_DATA | access::EXECUTE) != 0
    }

    fn writes(&self) -> bool {
        self.access & (access::WRITE_DATA | access::APPEND_DATA) != 0 || self.overwrites()
    }

    fn check(&mut self) -> Result<()> {
        for (generic, meaning) in GENERIC {
            if self.access & generic != 0 {
                self.access = self.access & !generic | meaning;
            }
        }
        let is_contradiction = self.wants(DIRECTORY)
            && (self.wants(NOT_DIRECTORY) || self.overwrites())
            || self.wants(DELETE_ON_CLOSE) && self.access & (access::DELETE | MAXIMUM) == 0;
        if self.disposition > OVERWRITE_IF || is_contradiction {
            return Err(Status::INVALID_PARAMETER);
        }
        if self.wants(BY_ID) {
            return Err(Status::NOT_SUPPORTED);
        }
        if self.access == 0 || self.access & SYSTEM_SECURITY != 0 {
            return Err(Status::ACCESS_DENIED);
        }
        Ok(())
    }

    /// Whether it would change something, however the file is.
    fn always_changes(&self) -> bool {
        self.access & access::CHANGE != 0
            || self.overwrites()
            || self.disposition == CREATE
            || self.wants(DELETE_ON_CLOSE)
    }
}

/// What opening did.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Action {
    Superseded = 0,
    Opened = 1,
    Created = 2,
    Overwritten = 3,
}

/// How we get at a file.
enum Body {
    File(File),
    /// The Mac does not let us open it, but everybody may know that it is there.
    Name(Entry),
}

/// Something that a client has open.
pub struct Open {
    files: Arc<Files>,
    id: u64,
    key: FileKey,
    body: Body,
    /// The name that it was opened with, which can be changed and deleted.
    entry: Entry,
    location: Location,
    /// What the client may do.
    pub access: u32,
    is_directory: bool,
    deletes_on_close: bool,
}

impl Files {
    /// For the files below `path`, of which clients can have `max` open.
    pub fn new(path: &Path, access: Access, max: usize) -> std::io::Result<Self> {
        let path = path.canonicalize()?;
        let root = openat(
            rustix::fs::CWD,
            &path,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        Ok(Self {
            volume: fstat(&root)?.st_dev,
            root: Arc::new(root),
            path,
            access,
            table: Table::new(max),
            last_id: AtomicU64::new(0),
        })
    }

    /// Everything that changes something on the Mac asks here first.
    fn change(&self) -> Result<()> {
        match self.access {
            Access::Full => Ok(()),
            Access::ReadOnly => Err(Status::ACCESS_DENIED),
        }
    }

    pub fn access(&self) -> Access {
        self.access
    }

    /// The most that a client may do with a file.
    pub fn most(&self) -> u32 {
        match self.access {
            Access::Full => access::ALL,
            Access::ReadOnly => access::READ,
        }
    }

    fn find(&self, location: &Location) -> Result<Found> {
        let mut walker = Walker {
            files: self,
            folders: Vec::new(),
            links: 0,
        };
        let Some((folders, name)) = location.split() else {
            let (entry, stat) = walker.resolve(".".into())?;
            return Ok(Found::Usable(entry.clone(), entry, stat));
        };
        for folder in folders {
            let name = walker.spell(folder);
            walker.enter(&name).map_err(|error| match error {
                Status::OBJECT_NAME_NOT_FOUND | Status::NOT_A_DIRECTORY => {
                    Status::OBJECT_PATH_NOT_FOUND
                }
                error => error,
            })?;
        }
        let folder = walker.folder().clone();
        let name = walker.spell(name);
        let stat = match statat(&folder, &name, AtFlags::SYMLINK_NOFOLLOW) {
            Err(Errno::NOENT) => return Ok(Found::Nothing(folder, name)),
            stat => stat?,
        };
        let entry = Entry {
            folder,
            name: name.clone(),
            key: key(&stat),
        };
        if kind(&stat) != FileType::Symlink {
            return Ok(Found::Usable(entry.clone(), entry, stat));
        }
        Ok(match walker.resolve(name) {
            Ok((target, stat)) => Found::Usable(entry, target, stat),
            Err(_) => Found::Stray(entry, stat),
        })
    }

    /// What is at a location.
    pub fn key_at(&self, location: &Location) -> Option<FileKey> {
        match self.find(location) {
            Ok(Found::Usable(_, target, _)) => Some(target.key),
            _ => None,
        }
    }

    /// The folders on the way to a location, if there is no link among them and `key` is there.
    pub fn way(&self, location: &Location, key: FileKey) -> Option<Vec<(FileKey, Arc<OwnedFd>)>> {
        let mut walker = Walker {
            files: self,
            folders: Vec::new(),
            links: 0,
        };
        let (folders, name) = location.split()?;
        for folder in folders {
            let name = walker.spell(folder);
            walker.enter(&name).ok()?;
        }
        let name = walker.spell(name);
        let stat = statat(walker.folder(), &name, AtFlags::SYMLINK_NOFOLLOW).ok()?;
        if walker.links > 0 || self::key(&stat) != key {
            return None;
        }
        let folders = walker.folders.into_iter();
        folders
            .map(|folder| Some((self::key(&fstat(&folder).ok()?), folder)))
            .collect()
    }

    pub fn open(self: &Arc<Self>, mut wish: Wish) -> Result<(Open, Action)> {
        wish.check()?;
        if wish.always_changes() {
            self.change()?;
        }
        for _ in 0..ATTEMPTS {
            let result = match self.find(&wish.location)? {
                Found::Usable(entry, target, stat) => {
                    self.open_existing(&wish, entry, target, &stat)
                }
                Found::Stray(entry, stat) => self.open_link(&wish, entry, &stat),
                Found::Nothing(folder, name) => self.create(&wish, folder, name),
            };
            match result {
                // Somebody else was faster.
                Err(Status::OBJECT_NAME_COLLISION) if wish.disposition != CREATE => {}
                result => return result,
            }
        }
        Err(Status::ACCESS_DENIED)
    }

    fn open_existing(
        self: &Arc<Self>,
        wish: &Wish,
        entry: Entry,
        target: Entry,
        stat: &Stat,
    ) -> Result<(Open, Action)> {
        if wish.disposition == CREATE {
            return Err(Status::OBJECT_NAME_COLLISION);
        }
        let is_directory = match kind(stat) {
            FileType::Directory if wish.wants(NOT_DIRECTORY) || wish.overwrites() => {
                return Err(Status::FILE_IS_A_DIRECTORY);
            }
            FileType::Directory => true,
            FileType::RegularFile if wish.wants(DIRECTORY) => return Err(Status::NOT_A_DIRECTORY),
            FileType::RegularFile => false,
            // Opening a pipe or a device could do something, or wait forever.
            _ => return Err(Status::ACCESS_DENIED),
        };
        if wish.wants(DELETE_ON_CLOSE) {
            self.check_delete(wish.location.split().is_none(), &entry)?;
        }
        let (body, access) = self.open_body(wish, target, is_directory)?;
        if let Body::File(file) = &body
            && key(&fstat(file)?) != key(stat)
        {
            return Err(Status::OBJECT_NAME_COLLISION);
        }
        let open = self.hold(wish, entry, body, key(stat), access, is_directory)?;
        let Body::File(file) = &open.body else {
            return Ok((open, Action::Opened));
        };
        if !wish.overwrites() {
            return Ok((open, Action::Opened));
        }
        self.change()?;
        let whole = Range::new(0, u64::MAX)?;
        self.table.check(open.key, open.id, whole, true)?;
        ftruncate(file, 0)?;
        let action = if wish.disposition == SUPERSEDE {
            Action::Superseded
        } else {
            Action::Overwritten
        };
        Ok((open, action))
    }

    /// Opens the content, and says what the client may do with it.
    fn open_body(&self, wish: &Wish, target: Entry, is_directory: bool) -> Result<(Body, u32)> {
        let mut most = self.most();
        let explicit = wish.access & !MAXIMUM;
        let granted = |most: u32| {
            if !wish.wants_maximum() {
                Ok(explicit)
            } else if explicit & !most == 0 {
                Ok(most)
            } else {
                Err(Status::ACCESS_DENIED)
            }
        };
        if !is_directory {
            if wish.writes() {
                self.change()?;
                let reads = wish.reads() || wish.wants_maximum();
                let mode = if reads { OFlags::RDWR } else { OFlags::WRONLY };
                return Ok((Body::File(target.open(mode)?), granted(most)?));
            }
            if wish.wants_maximum() && self.access == Access::Full {
                if let Ok(file) = target.open(OFlags::RDWR) {
                    return Ok((Body::File(file), granted(most)?));
                }
                most &= !(access::WRITE_DATA | access::APPEND_DATA);
            }
        }
        // The Mac asks its user before some folders are read, so do not claim to do that if it is
        // only about the folder itself.
        let mode = if is_directory && !wish.reads() && !wish.wants_maximum() {
            PASS
        } else {
            OFlags::RDONLY
        };
        match target.open(mode) {
            Ok(file) => Ok((Body::File(file), granted(most)?)),
            Err(Errno::PERM | Errno::ACCESS) if !wish.reads() => {
                most &= !(access::READ_DATA | access::EXECUTE);
                Ok((Body::Name(target), granted(most)?))
            }
            Err(error) => Err(error.into()),
        }
    }

    /// Opens a link that leads nowhere, so that it can be deleted together with its folder.
    fn open_link(
        self: &Arc<Self>,
        wish: &Wish,
        entry: Entry,
        stat: &Stat,
    ) -> Result<(Open, Action)> {
        if wish.disposition == CREATE {
            return Err(Status::OBJECT_NAME_COLLISION);
        }
        if wish.reads() || wish.writes() || wish.wants(DIRECTORY) {
            return Err(Status::ACCESS_DENIED);
        }
        if wish.wants(DELETE_ON_CLOSE) {
            self.check_delete(false, &entry)?;
        }
        let access = if wish.wants_maximum() {
            wish.access & !MAXIMUM | self.most() & (access::LOOK | access::DELETE)
        } else {
            wish.access
        };
        let body = Body::Name(entry.clone());
        let open = self.hold(wish, entry, body, key(stat), access, false)?;
        Ok((open, Action::Opened))
    }

    fn create(
        self: &Arc<Self>,
        wish: &Wish,
        folder: Arc<OwnedFd>,
        name: OsString,
    ) -> Result<(Open, Action)> {
        if matches!(wish.disposition, OPEN | OVERWRITE) {
            return Err(Status::OBJECT_NAME_NOT_FOUND);
        }
        self.change()?;
        if self.table.is_full() {
            return Err(Status::TOO_MANY_OPENED_FILES);
        }
        let is_directory = wish.wants(DIRECTORY);
        let file = if is_directory {
            mkdirat(&folder, &name, Mode::from_raw_mode(0o777))?;
            let mode = OFlags::RDONLY | OFlags::DIRECTORY | CAREFUL;
            openat(&folder, &name, mode, Mode::empty())?
        } else {
            let mode = OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | CAREFUL;
            openat(&folder, &name, mode, Mode::from_raw_mode(0o666))?
        };
        let key = key(&fstat(&file)?);
        let access = if wish.wants_maximum() {
            access::ALL
        } else {
            wish.access
        };
        let entry = Entry { folder, name, key };
        let body = Body::File(File::from(file));
        let open = self.hold(wish, entry, body, key, access, is_directory)?;
        if wish.attributes & attributes::READ_ONLY != 0 {
            open.set_read_only(true)?;
        }
        Ok((open, Action::Created))
    }

    /// Notes that somebody has the file open, unless others are against it.
    fn hold(
        self: &Arc<Self>,
        wish: &Wish,
        entry: Entry,
        body: Body,
        key: FileKey,
        access: u32,
        is_directory: bool,
    ) -> Result<Open> {
        let id = self.last_id.fetch_add(1, Ordering::Relaxed);
        self.table.open(key, id, access, wish.share)?;
        Ok(Open {
            files: self.clone(),
            id,
            key,
            body,
            entry,
            location: wish.location.clone(),
            access,
            is_directory,
            deletes_on_close: wish.wants(DELETE_ON_CLOSE),
        })
    }

    /// Whether something can be deleted. Clients want to know before they close it.
    fn check_delete(&self, is_top: bool, entry: &Entry) -> Result<()> {
        self.change()?;
        if is_top {
            return Err(Status::ACCESS_DENIED);
        }
        let stat = entry.check()?;
        if is_read_only(&stat) || stat.st_flags & LOCKED != 0 {
            return Err(Status::CANNOT_DELETE);
        }
        const MAY_DELETE: rustix::fs::Access = rustix::fs::Access::from_bits_retain(1 << 12);
        // This would ask about what a link leads to.
        if kind(&stat) != FileType::Symlink {
            accessat(&entry.folder, &entry.name, MAY_DELETE, AtFlags::empty())?;
        }
        Ok(())
    }

    fn facts(&self, stat: &Stat, is_hidden: bool) -> Facts {
        let kind = kind(stat);
        let is_file = kind == FileType::RegularFile;
        let mut attributes = 0;
        let mut add = |attribute, applies| {
            if applies {
                attributes |= attribute;
            }
        };
        add(attributes::DIRECTORY, kind == FileType::Directory);
        add(attributes::READ_ONLY, is_read_only(stat));
        add(attributes::HIDDEN, is_hidden || stat.st_flags & HIDDEN != 0);
        add(
            attributes::OFFLINE | attributes::RECALL_ON_DATA_ACCESS,
            is_file && stat.st_flags & ELSEWHERE != 0,
        );
        if attributes == 0 {
            attributes = attributes::NORMAL;
        }
        let time = time::from_unix;
        // The numbers of files are only unique on their volume.
        let volume = i64::from(stat.st_dev) - i64::from(self.volume);
        Facts {
            created: time(stat.st_birthtime, stat.st_birthtime_nsec),
            accessed: time(stat.st_atime, stat.st_atime_nsec),
            written: time(stat.st_mtime, stat.st_mtime_nsec),
            changed: time(stat.st_ctime, stat.st_ctime_nsec),
            size: if is_file { stat.st_size as u64 } else { 0 },
            allocated: if is_file {
                (stat.st_blocks as u64).saturating_mul(512)
            } else {
                0
            },
            attributes,
            id: stat.st_ino ^ (volume as u64) << 48,
            volume: stat.st_dev,
            links: if is_file { stat.st_nlink.into() } else { 1 },
        }
    }
}

impl Open {
    fn file(&self) -> Result<&File> {
        match &self.body {
            Body::File(file) => Ok(file),
            Body::Name(_) => Err(Status::ACCESS_DENIED),
        }
    }

    /// The content of a file that may be used like this.
    fn data(&self, needed: u32) -> Result<&File> {
        if self.is_directory {
            return Err(Status::INVALID_DEVICE_REQUEST);
        }
        self.require(needed)?;
        self.file()
    }

    /// Whether the client may do at least one of `needed`.
    fn require(&self, needed: u32) -> Result<()> {
        if self.access & needed != 0 {
            Ok(())
        } else {
            Err(Status::ACCESS_DENIED)
        }
    }

    pub fn key(&self) -> FileKey {
        self.key
    }

    /// Whether it is deleted once nobody has it open any more.
    pub fn is_going(&self) -> bool {
        self.deletes_on_close || self.is_doomed()
    }

    /// Another way to the open file, to watch it with.
    pub fn duplicate(&self) -> Option<File> {
        match &self.body {
            Body::File(file) => file.try_clone().ok(),
            Body::Name(_) => None,
        }
    }

    /// Which leases are possible.
    pub fn lease_limits(&self) -> u32 {
        const LOCAL: u32 = 0x1000;
        if self.is_directory || self.is_link() {
            return 0;
        }
        let Ok(volume) = self.volume() else {
            return 0;
        };
        if volume.f_flags & LOCAL == 0 {
            // The system does not hear about changes from other computers.
            return 0;
        }
        let place = volume.f_mntonname.map(|byte| byte as u8);
        if place.starts_with(b"/Volumes/") {
            // A disk could not be ejected while files on it are open.
            return lease::READ;
        }
        lease::READ | lease::HANDLES
    }

    pub fn location(&self) -> &Location {
        &self.location
    }

    pub fn is_directory(&self) -> bool {
        self.is_directory
    }

    fn stat(&self) -> Result<Stat> {
        Ok(match &self.body {
            Body::File(file) => fstat(file)?,
            Body::Name(entry) => entry.stat()?,
        })
    }

    pub fn facts(&self) -> Result<Facts> {
        Ok(self.files.facts(&self.stat()?, self.location.is_hidden()))
    }

    /// Whether it was opened through a link. Then it is only the link that can be deleted, which
    /// is of no concern to others who have the file open.
    fn is_link(&self) -> bool {
        self.entry.key != self.key
    }

    pub fn is_doomed(&self) -> bool {
        if self.is_link() {
            self.deletes_on_close
        } else {
            self.files.table.is_doomed(self.key)
        }
    }

    pub fn volume(&self) -> Result<StatFs> {
        Ok(match &self.body {
            Body::File(file) => fstatfs(file)?,
            Body::Name(entry) => fstatfs(&entry.folder)?,
        })
    }

    /// Appends up to `len` bytes to `out`.
    pub fn read(&self, offset: u64, len: usize, out: &mut Vec<u8>) -> Result<usize> {
        let file = self.data(access::READ_DATA | access::EXECUTE)?;
        check_end(offset, len)?;
        let range = Range::new(offset, len as u64)?;
        self.files.table.check(self.key, self.id, range, false)?;
        let start = out.len();
        out.resize(start + len, 0);
        let mut done = 0;
        while done < len {
            match file.read_at(&mut out[start + done..], offset + done as u64) {
                Ok(0) => break,
                Ok(count) => done += count,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error.into()),
            }
        }
        out.truncate(start + done);
        Ok(done)
    }

    /// Writes at `offset`, or at the end if there is none.
    pub fn write(&self, offset: Option<u64>, data: &[u8]) -> Result<()> {
        let file = self.data(access::WRITE_DATA | access::APPEND_DATA)?;
        self.files.change()?;
        let offset = offset.map_or_else(|| Ok(fstat(file)?.st_size as u64), Ok::<_, Status>)?;
        check_end(offset, data.len())?;
        let range = Range::new(offset, data.len() as u64)?;
        self.files.table.check(self.key, self.id, range, true)?;
        Ok(file.write_all_at(data, offset)?)
    }

    /// Has the Mac write everything to its disk. Like on the Mac itself, this does not wait until
    /// the disk has emptied its own memory, which takes long.
    pub fn flush(&self) -> Result<()> {
        if let Body::File(file) = &self.body
            && !self.is_directory
        {
            fsync(file)?;
        }
        Ok(())
    }

    pub fn set_len(&self, len: u64) -> Result<()> {
        let file = self.data(access::WRITE_DATA)?;
        self.files.change()?;
        check_end(len, 0)?;
        let range = Range::new(len, u64::MAX - len)?;
        self.files.table.check(self.key, self.id, range, true)?;
        Ok(ftruncate(file, len)?)
    }

    /// Makes room, which the Mac does by itself, or takes away what does not fit any more.
    pub fn set_allocation(&self, len: u64) -> Result<()> {
        self.data(access::WRITE_DATA)?;
        self.files.change()?;
        if len < self.stat()?.st_size as u64 {
            self.set_len(len)?;
        }
        Ok(())
    }

    /// Changes the times that are given.
    pub fn set_times(&self, created: u64, accessed: u64, written: u64) -> Result<()> {
        self.require(access::WRITE_ATTRIBUTES)?;
        self.files.change()?;
        let mut times = FileTimes::new();
        let mut is_changed = false;
        let mut set = |time, set: fn(FileTimes, std::time::SystemTime) -> FileTimes| {
            if let Some(time) = time::to_system(time) {
                times = set(times, time);
                is_changed = true;
            }
        };
        set(created, FileTimes::set_created);
        set(accessed, FileTimes::set_accessed);
        set(written, FileTimes::set_modified);
        if is_changed {
            self.file()?.set_times(times)?;
        }
        Ok(())
    }

    /// Takes the right to write from everybody, or gives it to the owner.
    pub fn set_read_only(&self, is_read_only: bool) -> Result<()> {
        self.files.change()?;
        let stat = self.stat()?;
        let mode = if is_read_only {
            stat.st_mode & !0o222
        } else {
            stat.st_mode | 0o200
        };
        // Folders have no such attribute. Other rights should survive if nothing changes.
        if self.is_directory || is_read_only == (stat.st_mode & 0o222 == 0) {
            return Ok(());
        }
        Ok(fchmod(self.file()?, Mode::from_raw_mode(mode & 0o7777))?)
    }

    /// Has it deleted once everybody closed it, or not after all.
    pub fn set_doomed(&mut self, is_doomed: bool) -> Result<()> {
        self.require(access::DELETE)?;
        self.files.change()?;
        if is_doomed {
            let is_top = self.location.split().is_none();
            self.files.check_delete(is_top, &self.entry)?;
        }
        if self.is_link() {
            self.deletes_on_close = is_doomed;
            return Ok(());
        }
        if !is_doomed {
            self.files.table.doom(self.key, None);
            return Ok(());
        }
        if self.is_directory && !self.is_empty()? {
            return Err(Status::DIRECTORY_NOT_EMPTY);
        }
        self.files.table.doom(self.key, Some(self.entry.clone()));
        Ok(())
    }

    /// Reads this folder from the beginning.
    fn entries(&self) -> Result<Dir> {
        let mode = OFlags::RDONLY | OFlags::DIRECTORY | CAREFUL;
        Ok(Dir::new(openat(self.file()?, ".", mode, Mode::empty())?)?)
    }

    fn is_empty(&self) -> Result<bool> {
        for entry in self.entries()? {
            if !matches!(entry?.file_name().to_bytes(), b"." | b"..") {
                return Ok(false);
            }
        }
        Ok(true)
    }

    pub fn rename(&mut self, to: Location, replace: bool) -> Result<()> {
        self.require(access::DELETE)?;
        self.files.change()?;
        if self.location.split().is_none() {
            return Err(Status::ACCESS_DENIED);
        }
        self.entry.check()?;
        let (folder, name, old) = match self.files.find(&to)? {
            Found::Nothing(folder, name) => (folder, name, None),
            Found::Usable(entry, _, _) | Found::Stray(entry, _) => {
                let old = (entry.key != self.entry.key)
                    .then(|| entry.stat())
                    .transpose()?;
                // The name that the client wants, which can differ in case from the old one.
                let name = to.split().map_or(entry.name, |(_, name)| name.into());
                (entry.folder, name, old)
            }
        };
        let from = &self.entry;
        if let Some(old) = old {
            if !replace {
                return Err(Status::OBJECT_NAME_COLLISION);
            }
            let is_in_use = self.files.table.is_open(key(&old));
            if kind(&old) == FileType::Directory || is_read_only(&old) || is_in_use {
                return Err(Status::ACCESS_DENIED);
            }
            renameat(&from.folder, &from.name, &folder, &name)?;
        } else {
            let flags = RenameFlags::NOREPLACE;
            match renameat_with(&from.folder, &from.name, &folder, &name, flags) {
                // Not all file systems can make sure that nothing is there.
                Err(Errno::NOTSUP) => renameat(&from.folder, &from.name, &folder, &name)?,
                result => result?,
            }
        }
        self.entry = Entry {
            folder,
            name,
            key: self.entry.key,
        };
        self.location = to;
        Ok(())
    }

    pub fn lock(&self, range: Range, is_exclusive: bool) -> Result<()> {
        self.data(access::READ_DATA | access::WRITE_DATA | access::APPEND_DATA)?;
        self.files
            .table
            .lock(self.key, self.id, range, is_exclusive)
    }

    pub fn unlock(&self, range: Range) -> Result<()> {
        self.files.table.unlock(self.key, self.id, range)
    }

    /// The names in this folder that match, as long as they have at most `max` bytes together.
    pub fn list(&self, pattern: &Pattern, max: usize) -> Result<Vec<String>> {
        if !self.is_directory {
            return Err(Status::INVALID_PARAMETER);
        }
        self.require(access::READ_DATA)?;
        if let Some(name) = pattern.literal()
            && let Some(names) = self.look_up(name)
        {
            return Ok(names);
        }
        let mut names = Vec::new();
        let mut size = 0;
        for entry in self.entries()? {
            let entry = entry?;
            // The guest could not write the others.
            let Ok(name) = entry.file_name().to_str() else {
                continue;
            };
            let is_wanted = !matches!(name, "." | "..") && pattern.matches(&to_guest(name));
            if !is_wanted {
                continue;
            }
            size += name.len() + size_of::<String>();
            if size > max {
                return Err(Status::INSUFFICIENT_RESOURCES);
            }
            names.push(name.into());
        }
        names.sort_by_cached_key(|name: &String| name.to_uppercase());
        Ok(names)
    }

    /// Finds a single name, or that there is none like it, without going through the whole folder.
    /// Clients often ask how a name is really spelled. This only works for what can be opened.
    fn look_up(&self, name: &str) -> Option<Vec<String>> {
        let folder = self.file().ok()?;
        let mode = match statat(folder, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) if kind(&stat) == FileType::RegularFile => OFlags::RDONLY,
            Ok(stat) if kind(&stat) == FileType::Directory => PASS,
            Err(Errno::NOENT) if name.is_ascii() => return Some(Vec::new()),
            _ => return None,
        };
        let file = openat(folder, name, mode | CAREFUL, Mode::empty()).ok()?;
        let path = getpath(&file).ok()?;
        let (_, found) = path.to_str().ok()?.rsplit_once('/')?;
        // Files can have several names.
        let is_it = found.to_lowercase() == name.to_lowercase();
        is_it.then(|| vec![found.into()])
    }

    /// What is known about something in this folder, unless it is gone.
    pub fn child(&self, name: &str) -> Option<Facts> {
        let file = self.file().ok()?;
        let stat = match statat(file.as_fd(), name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => stat,
            Err(Errno::NOENT) => return None,
            Err(_) => return Some(Facts::UNKNOWN),
        };
        let target = if kind(&stat) == FileType::Symlink {
            self.files.find(&self.location.join(name)).ok()
        } else {
            None
        };
        let stat = match target {
            Some(Found::Usable(_, _, stat)) => stat,
            _ => stat,
        };
        Some(self.files.facts(&stat, name.starts_with('.')))
    }

    /// Changes whenever something is added to this folder, renamed or removed.
    pub fn folder_version(&self) -> Option<(i64, i64)> {
        let stat = self.stat().ok()?;
        Some((stat.st_mtime, stat.st_mtime_nsec))
    }
}

/// The system counts with signs.
fn check_end(offset: u64, len: usize) -> Result<()> {
    let end = offset.checked_add(len as u64);
    match end.filter(|end| i64::try_from(*end).is_ok()) {
        Some(_) => Ok(()),
        None => Err(Status::INVALID_PARAMETER),
    }
}

impl Drop for Open {
    fn drop(&mut self) {
        let mut doomed = None;
        if self.is_link() {
            doomed = self.deletes_on_close.then(|| self.entry.clone());
        } else if self.deletes_on_close {
            self.files.table.doom(self.key, Some(self.entry.clone()));
        }
        let last = self.files.table.close(self.key, self.id);
        for entry in doomed.into_iter().chain(last) {
            // Nobody is there any more who would want to know that it failed.
            let _ = entry.delete();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::utf16;

    /// Sharing the whole Mac: everything is inside, and nothing is above. Only looks at a file of
    /// the system, which everybody may read.
    #[test]
    fn the_root_of_the_mac_can_be_shared() {
        let files = Arc::new(Files::new(Path::new("/"), Access::ReadOnly, 10).unwrap());
        let wish = |path: &str, disposition| Wish {
            location: Location::parse(&utf16(path)).unwrap(),
            access: access::READ,
            share: 7,
            disposition,
            options: 0,
            attributes: 0,
        };
        // /etc is a link to a folder.
        let (open, action) = files.open(wish("etc\\hosts", OPEN)).unwrap();
        assert_eq!(action, Action::Opened);
        let mut content = Vec::new();
        open.read(0, 1 << 16, &mut content).unwrap();
        assert_eq!(content, std::fs::read("/etc/hosts").unwrap());
        assert_eq!(open.location().to_guest(), "\\etc\\hosts");
        let denied = files.open(wish("etc\\hosts", OVERWRITE)).map(|_| ());
        assert_eq!(denied, Err(Status::ACCESS_DENIED));

        let mut walker = Walker {
            files: &files,
            folders: Vec::new(),
            links: 0,
        };
        for name in ["..", "etc", "..", "..", "..", "etc"] {
            walker.enter(OsStr::new(name)).unwrap();
        }
        let (entry, _) = walker.resolve("hosts".into()).unwrap();
        assert_eq!(entry.key, open.key);
    }
}
