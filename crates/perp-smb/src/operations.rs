//! What clients do with files, once they are connected to the shared folder.

use crate::connection::{Chain, Connection, Reason, put_done, put_error};
use crate::files::{Action, Open, Wish};
use crate::info::{self, Info};
use crate::lease::{self, Wanted};
use crate::names::{Location, Pattern};
use crate::pipe::{self, Pipe};
use crate::session::Tree;
use crate::status::Status;
use crate::table::{Range, access};
use crate::wire::{Command, Fields, HEADER, Put, RELATED, Request, Result, set, text};
use std::sync::Arc;

/// The most bytes of names that all listings of a connection hold. Enough for a folder with half
/// a million files.
const MAX_LISTED: usize = 32 << 20;
/// More pipes than any client needs. Files are counted elsewhere.
const MAX_PIPES: usize = 64;

/// Something that a client has open.
pub struct Handle {
    pub session: u64,
    pub tree: u32,
    kind: Kind,
}

enum Kind {
    File(Box<OpenFile>),
    Pipe(Pipe),
}

struct OpenFile {
    open: Open,
    listing: Option<Listing>,
    /// How the folder was when the client last heard about changes.
    seen: Option<(i64, i64)>,
    lease: Option<Arc<lease::Key>>,
}

/// What a client has not seen yet of a folder.
struct Listing {
    names: Vec<String>,
    next: usize,
    size: usize,
}

/// How an operation went.
pub struct Outcome {
    pub status: Status,
    /// Which file has to change before it can be done.
    pub pending: Option<(u64, Reason)>,
}

impl From<Status> for Outcome {
    fn from(status: Status) -> Self {
        Self {
            status,
            pending: None,
        }
    }
}

pub const NO_FILE: u64 = u64::MAX;

impl Connection<'_> {
    pub fn operate(
        &mut self,
        request: &Request<'_>,
        chain: &mut Chain,
        out: &mut Vec<u8>,
    ) -> Result<Outcome> {
        let tree = self.tree(request)?;
        if request.command == Command::Create {
            let status = match tree {
                Tree::Files => self.create(request, chain, out)?,
                Tree::Pipes => self.open_pipe(request, chain, out)?,
            };
            return Ok(status.into());
        }
        let id = file_id(request, chain);
        // Questions about the server are not about a file.
        if request.command == Command::Ioctl {
            return Ok(self.control(request, id, out)?.into());
        }
        if request.command == Command::OplockBreak {
            return Ok(self.acknowledge(request, out)?.into());
        }
        let id = id?;
        let changes = matches!(request.command, Command::Write | Command::SetInfo);
        let lease = changes.then(|| self.lease(id)).flatten();
        if let Some(lease) = &lease {
            // If somebody else has changed the file as well, that must not go unnoticed.
            self.leases.check(lease);
        }
        let result = self.operate_on(request, id, out);
        if let Some(lease) = &lease {
            self.leases.refresh(lease);
        }
        result
    }

    /// The operations on a file that is open.
    fn operate_on(&mut self, request: &Request<'_>, id: u64, out: &mut Vec<u8>) -> Result<Outcome> {
        let status = match request.command {
            Command::Close => self.close(request, id, out),
            Command::Flush => {
                self.open_file(request, id)?.open.flush()?;
                put_done(out);
                Ok(Status::SUCCESS)
            }
            Command::Read => self.read(request, id, out),
            Command::Write => self.write(request, id, out),
            Command::Lock => return self.lock(request, id, out),
            Command::QueryDirectory => self.list(request, id, out),
            Command::ChangeNotify => return self.watch(request, id),
            Command::QueryInfo => self.query_info(request, id, out),
            Command::SetInfo => self.set_info(request, id, out),
            _ => Err(Status::NOT_SUPPORTED),
        };
        status.map(Outcome::from)
    }

    fn lease(&self, id: u64) -> Option<Arc<lease::Key>> {
        match &self.handles.get(&id)?.kind {
            Kind::File(file) => file.lease.clone(),
            Kind::Pipe(_) => None,
        }
    }

    fn acknowledge(&mut self, request: &Request<'_>, out: &mut Vec<u8>) -> Result<Status> {
        let message = request.message;
        let (key, state) = (message.array(72)?, message.u32(88)?);
        self.leases.acknowledge(&key, state)?;
        self.is_due = true;
        out.u16(36);
        out.zeros(6);
        out.bytes(&key);
        out.u32(state);
        out.zeros(8);
        Ok(Status::SUCCESS)
    }

    /// Something failed. If a file is in the way that the client only keeps open, has it closed,
    /// and returns whether to try again soon.
    pub fn make_room(&mut self, request: &Request<'_>, status: Status) -> bool {
        let mut except = None;
        let location = match (request.command, status) {
            (Command::Create, Status::SHARING_VIOLATION | Status::DELETE_PENDING) => {
                // The client knows what it has open with the same lease, and does not expect to
                // be told before it has its answer.
                except = wanted_lease(request.message).ok().flatten();
                create_name(request.message)
            }
            (Command::SetInfo, Status::ACCESS_DENIED) => new_name(request.message),
            _ => return false,
        };
        let key = location
            .and_then(Location::parse)
            .ok()
            .and_then(|location| self.server.files.key_at(&location));
        let except = except.as_ref().map(Wanted::key);
        key.is_some_and(|key| self.leases.make_room(key, except))
    }

    fn handle(&mut self, request: &Request<'_>, id: u64) -> Result<&mut Handle> {
        let handle = self.handles.get_mut(&id);
        handle
            .filter(|it| (it.session, it.tree) == (request.session, request.tree))
            .ok_or(Status::FILE_CLOSED)
    }

    fn open_file(&mut self, request: &Request<'_>, id: u64) -> Result<&mut OpenFile> {
        match &mut self.handle(request, id)?.kind {
            Kind::File(file) => Ok(file),
            Kind::Pipe(_) => Err(Status::NOT_SUPPORTED),
        }
    }

    fn add_handle(&mut self, request: &Request<'_>, chain: &mut Chain, kind: Kind) -> u64 {
        let id = self.next_id();
        let handle = Handle {
            session: request.session,
            tree: request.tree,
            kind,
        };
        self.handles.insert(id, handle);
        chain.file = Some(id);
        id
    }

    fn create(
        &mut self,
        request: &Request<'_>,
        chain: &mut Chain,
        out: &mut Vec<u8>,
    ) -> Result<Status> {
        let message = request.message;
        let additions = read_additions(message)?;
        let wish = Wish {
            location: Location::parse(create_name(message)?)?,
            access: message.u32(88)?,
            attributes: message.u32(92)?,
            share: message.u32(96)?,
            disposition: message.u32(100)?,
            options: message.u32(104)?,
        };
        let (open, action) = self.server.files.open(wish)?;
        let mut lease = None;
        for addition in &additions {
            if let Addition::Lease(wanted) = addition {
                let has_changed = action != Action::Opened;
                let files = &self.server.files;
                lease = self.leases.grant(wanted, &open, has_changed, files);
            }
        }
        // Whatever changes from here on, the client hears about.
        let facts = open.facts()?;
        let most = self.server.files.most();
        let (lease, granted) = lease.unzip();
        let file = OpenFile {
            open,
            listing: None,
            seen: None,
            lease,
        };
        let id = self.add_handle(request, chain, Kind::File(Box::new(file)));

        let mut answers = Vec::new();
        for addition in additions {
            let mut data = Vec::new();
            match addition {
                Addition::Lease(_) => continue,
                Addition::MaximalAccess => {
                    data.u32(0);
                    data.u32(most);
                }
                Addition::DiskId => {
                    data.u64(facts.id);
                    data.u64(facts.volume as u64);
                    data.zeros(16);
                }
            }
            answers.push((addition.name(), data));
        }
        let has_lease = granted.is_some();
        // The last one, because its length is not a multiple of 8.
        answers.extend(granted.map(|data| (LEASE_NAME, data)));
        put_opened(out, action, has_lease);
        info::put_summary(out, &facts);
        out.u32(0);
        out.u64(id);
        out.u64(id);
        put_additions(out, &answers);
        Ok(Status::SUCCESS)
    }

    fn open_pipe(
        &mut self,
        request: &Request<'_>,
        chain: &mut Chain,
        out: &mut Vec<u8>,
    ) -> Result<Status> {
        let name = text(create_name(request.message)?).ok_or(Status::OBJECT_NAME_INVALID)?;
        if !name.eq_ignore_ascii_case(pipe::NAME) {
            return Err(Status::OBJECT_NAME_NOT_FOUND);
        }
        let is_pipe = |handle: &&Handle| matches!(handle.kind, Kind::Pipe(_));
        if self.handles.values().filter(is_pipe).count() >= MAX_PIPES {
            return Err(Status::INSUFFICIENT_RESOURCES);
        }
        let id = self.add_handle(request, chain, Kind::Pipe(Pipe::default()));
        put_opened(out, Action::Opened, false);
        // Times and sizes
        out.zeros(48);
        out.u32(crate::files::attributes::NORMAL);
        out.u32(0);
        out.u64(id);
        out.u64(id);
        put_additions(out, &[]);
        Ok(Status::SUCCESS)
    }

    fn close(&mut self, request: &Request<'_>, id: u64, out: &mut Vec<u8>) -> Result<Status> {
        const WANTS_FACTS: u16 = 1;
        self.handle(request, id)?;
        let wants_facts = request.message.u16(66)? & WANTS_FACTS != 0;
        let handle = self.handles.remove(&id);
        self.is_due = true;
        let mut facts = None;
        if let Some(Kind::File(file)) = handle.map(|handle| handle.kind) {
            facts = wants_facts.then(|| file.open.facts().ok()).flatten();
            let going = file.open.is_going().then(|| file.open.key());
            let lease = file.lease.clone();
            drop(file);
            if let Some(lease) = lease {
                let key = *lease;
                drop(lease);
                self.leases.close(&key);
            }
            if let Some(key) = going {
                // It only goes once nobody has it open any more.
                self.leases.make_room(key, None);
            }
        }
        out.u16(60);
        out.u16(facts.is_some().into());
        out.u32(0);
        match facts {
            Some(facts) => info::put_summary(out, &facts),
            None => out.zeros(52),
        }
        Ok(Status::SUCCESS)
    }

    fn read(&mut self, request: &Request<'_>, id: u64, out: &mut Vec<u8>) -> Result<Status> {
        const FIXED: usize = 16;
        let message = request.message;
        let len = message.u32(68)?;
        let least = message.u32(96)? as usize;
        self.check_charge(request, len)?;

        let start = out.len();
        out.u16(17);
        out.u8((HEADER + FIXED) as u8);
        out.zeros(FIXED - 3);
        let mut status = Status::SUCCESS;
        let count = match &mut self.handle(request, id)?.kind {
            Kind::File(file) => {
                let count = file.open.read(message.u64(72)?, len as usize, out)?;
                if count < least || count == 0 && len > 0 {
                    return Err(Status::END_OF_FILE);
                }
                count
            }
            Kind::Pipe(pipe) => {
                let (data, has_more) = pipe.read(len as usize)?;
                if has_more {
                    status = Status::BUFFER_OVERFLOW;
                }
                out.bytes(&data);
                data.len()
            }
        };
        set(out, start + 4, &(count as u32).to_le_bytes());
        Ok(status)
    }

    fn write(&mut self, request: &Request<'_>, id: u64, out: &mut Vec<u8>) -> Result<Status> {
        /// In place of an offset: wherever the file ends.
        const END: u64 = u64::MAX;
        const AND_FLUSH: u32 = 1;
        let message = request.message;
        let len = message.u32(68)?;
        self.check_charge(request, len)?;
        let data = message.part(message.u16(66)?.into(), len)?;
        let offset = message.u64(72)?;
        let server = self.server;
        match &mut self.handle(request, id)?.kind {
            Kind::File(file) => {
                file.open.write((offset != END).then_some(offset), data)?;
                if message.u32(108)? & AND_FLUSH != 0 {
                    file.open.flush()?;
                }
            }
            Kind::Pipe(pipe) => pipe.write(data, &server.share)?,
        }
        out.u16(17);
        out.u16(0);
        out.u32(len);
        out.zeros(8);
        Ok(Status::SUCCESS)
    }

    fn lock(&mut self, request: &Request<'_>, id: u64, out: &mut Vec<u8>) -> Result<Outcome> {
        const SHARED: u32 = 1;
        const EXCLUSIVE: u32 = 2;
        const UNLOCK: u32 = 4;
        const AT_ONCE: u32 = 0x10;
        const ELEMENT: usize = 24;

        let message = request.message;
        let count = usize::from(message.u16(66)?);
        let elements = Fields(message.bytes(88, count * ELEMENT)?);
        let open = &self.open_file(request, id)?.open;
        if count == 0 {
            return Err(Status::INVALID_PARAMETER);
        }
        let mut done: Vec<Range> = Vec::new();
        for at in (0..count).map(|number| number * ELEMENT) {
            let range = Range::new(elements.u64(at)?, elements.u64(at + 8)?);
            let flags = elements.u32(at + 16)?;
            let result = range.and_then(|range| {
                match flags & !AT_ONCE {
                    UNLOCK => return open.unlock(range),
                    SHARED | EXCLUSIVE => open.lock(range, flags & EXCLUSIVE != 0)?,
                    _ => return Err(Status::INVALID_PARAMETER),
                }
                done.push(range);
                Ok(())
            });
            let Err(status) = result else {
                continue;
            };
            // All or nothing.
            for range in done {
                let _ = open.unlock(range);
            }
            if status == Status::LOCK_NOT_GRANTED && flags & AT_ONCE == 0 && count == 1 {
                let reason = Reason::Lock {
                    range: range?,
                    is_exclusive: flags & EXCLUSIVE != 0,
                };
                return Ok(Outcome {
                    status: Status::PENDING,
                    pending: Some((id, reason)),
                });
            }
            return Err(status);
        }
        put_done(out);
        Ok(Status::SUCCESS.into())
    }

    fn control(
        &mut self,
        request: &Request<'_>,
        id: Result<u64>,
        out: &mut Vec<u8>,
    ) -> Result<Status> {
        const DFS_REFERRALS: u32 = 0x0006_0194;
        const DFS_REFERRALS_EX: u32 = 0x0006_01b0;
        const GET_REPARSE_POINT: u32 = 0x0009_00a8;
        const PIPE_TRANSCEIVE: u32 = 0x0011_c017;
        const VALIDATE_TERMS: u32 = 0x0014_0204;
        const IS_CONTROL: u32 = 1;
        const FIXED: usize = HEADER + 48;

        let message = request.message;
        let code = message.u32(68)?;
        let input = message.part(message.u32(88)?, message.u32(92)?)?;
        let max = message.u32(108)?;
        self.check_charge(request, max.max(input.len() as u32))?;
        if message.u32(112)? != IS_CONTROL {
            return Err(Status::NOT_SUPPORTED);
        }
        let mut status = Status::SUCCESS;
        let output = match code {
            VALIDATE_TERMS => self.validate_terms(input)?,
            PIPE_TRANSCEIVE => {
                let server = self.server;
                let Kind::Pipe(pipe) = &mut self.handle(request, id?)?.kind else {
                    return Err(Status::INVALID_DEVICE_REQUEST);
                };
                pipe.write(input, &server.share)?;
                let (output, has_more) = pipe.read(max as usize)?;
                if has_more {
                    status = Status::BUFFER_OVERFLOW;
                }
                output
            }
            DFS_REFERRALS | DFS_REFERRALS_EX => return Err(Status::FS_DRIVER_REQUIRED),
            GET_REPARSE_POINT => return Err(Status::NOT_A_REPARSE_POINT),
            _ => return Err(Status::INVALID_DEVICE_REQUEST),
        };
        if output.len() > max as usize {
            return Err(Status::BUFFER_TOO_SMALL);
        }
        out.u16(49);
        out.u16(0);
        out.u32(code);
        out.bytes(message.bytes(72, 16)?);
        out.u32(FIXED as u32);
        out.u32(0);
        out.u32(FIXED as u32);
        out.u32(output.len() as u32);
        out.u64(0);
        out.bytes(&output);
        Ok(status)
    }

    fn list(&mut self, request: &Request<'_>, id: u64, out: &mut Vec<u8>) -> Result<Status> {
        const RESTART: u8 = 1;
        const ONLY_ONE: u8 = 2;
        const REOPEN: u8 = 0x10;

        let message = request.message;
        let class = message.u8(66)?;
        let flags = message.u8(67)?;
        let pattern = message.part(message.u16(88)?.into(), message.u16(90)?.into())?;
        let max = message.u32(92)?;
        self.check_charge(request, max)?;
        if !info::can_list(class) {
            return Err(Status::INVALID_INFO_CLASS);
        }
        let listed: usize = self.handles.values().map(Handle::listed).sum();
        let file = self.open_file(request, id)?;
        let is_new = file.listing.is_none() || flags & (RESTART | REOPEN) != 0;
        if is_new {
            let listed = listed - file.listing.as_ref().map_or(0, |listing| listing.size);
            file.listing = None;
            let pattern = Pattern::parse(pattern)?;
            let mut names = file
                .open
                .list(&pattern, MAX_LISTED.saturating_sub(listed))?;
            let own = [".", ".."].into_iter().filter(|name| pattern.matches(name));
            names.splice(..0, own.map(String::from));
            file.listing = Some(Listing {
                size: names
                    .iter()
                    .map(|name| name.len() + size_of::<String>())
                    .sum(),
                names,
                next: 0,
            });
        }
        let open = &file.open;
        let Some(listing) = &mut file.listing else {
            return Err(Status::NO_MORE_FILES);
        };

        let fixed = out.len();
        out.zeros(8);
        let start = out.len();
        let mut last = None;
        while let Some(name) = listing.names.get(listing.next) {
            let is_own = matches!(&name[..], "." | "..");
            let facts = if is_own {
                open.facts().ok()
            } else {
                open.child(name)
            };
            let Some(facts) = facts else {
                // It was deleted in the meantime.
                listing.next += 1;
                continue;
            };
            let end = out.len();
            out.align(start, 8);
            let at = out.len();
            if is_own {
                info::put_child(class, out, name, &facts);
            } else {
                info::put_child(class, out, &crate::names::to_guest(name), &facts);
            }
            if out.len() - start > max as usize {
                out.truncate(end);
                if last.is_none() {
                    return Err(Status::INFO_LENGTH_MISMATCH);
                }
                break;
            }
            if let Some(last) = last {
                set(out, last, &((at - last) as u32).to_le_bytes());
            }
            last = Some(at);
            listing.next += 1;
            if flags & ONLY_ONE != 0 {
                break;
            }
        }
        if last.is_none() {
            // Not needed any more, except to know that this was all.
            *listing = Listing {
                names: Vec::new(),
                next: 0,
                size: 0,
            };
            return Err(if is_new {
                Status::NO_SUCH_FILE
            } else {
                Status::NO_MORE_FILES
            });
        }
        finish_buffer(out, fixed);
        Ok(Status::SUCCESS)
    }

    fn watch(&mut self, request: &Request<'_>, id: u64) -> Result<Outcome> {
        self.check_charge(request, request.message.u32(68)?)?;
        let file = self.open_file(request, id)?;
        if !file.open.is_directory() {
            return Err(Status::INVALID_PARAMETER);
        }
        if file.open.access & access::READ_DATA == 0 {
            return Err(Status::ACCESS_DENIED);
        }
        // Changes since the last answer still count.
        file.seen = file.seen.or_else(|| file.open.folder_version());
        Ok(Outcome {
            status: Status::PENDING,
            pending: Some((id, Reason::Change)),
        })
    }

    /// Whether a request that waits for something about a file can be answered now.
    pub fn progress(&mut self, id: u64, reason: &Reason) -> Option<Status> {
        let handle = self.handles.get_mut(&id).map(|handle| &mut handle.kind);
        let Some(Kind::File(file)) = handle else {
            return Some(match reason {
                Reason::Change => Status::NOTIFY_CLEANUP,
                Reason::Lock { .. } => Status::RANGE_NOT_LOCKED,
                Reason::Room { .. } => Status::FILE_CLOSED,
            });
        };
        match reason {
            Reason::Change if file.open.is_doomed() => Some(Status::DELETE_PENDING),
            Reason::Change => {
                let version = file.open.folder_version();
                let is_changed = version != file.seen;
                file.seen = version;
                is_changed.then_some(Status::NOTIFY_ENUM_DIR)
            }
            Reason::Lock {
                range,
                is_exclusive,
            } => match file.open.lock(*range, *is_exclusive) {
                Ok(()) => Some(Status::SUCCESS),
                Err(Status::LOCK_NOT_GRANTED) => None,
                Err(status) => Some(status),
            },
            // Is looked after elsewhere.
            Reason::Room { .. } => None,
        }
    }

    fn query_info(&mut self, request: &Request<'_>, id: u64, out: &mut Vec<u8>) -> Result<Status> {
        const FILE: u8 = 1;
        const VOLUME: u8 = 2;
        const SECURITY: u8 = 3;

        let message = request.message;
        let class = message.u8(67)?;
        let max = message.u32(68)?;
        self.check_charge(request, max.max(message.u32(76)?))?;
        let server = self.server;
        let open = &self.open_file(request, id)?.open;
        let Info { mut bytes, fixed } = match message.u8(66)? {
            FILE => info::file(
                class,
                &open.facts()?,
                open.location(),
                open.access,
                open.is_doomed(),
            )?,
            VOLUME => {
                let access = server.files.access();
                info::volume(class, &open.volume()?, access, &server.share, &server.id)?
            }
            SECURITY => {
                let bytes = info::security(message.u32(80)?, server.files.most());
                if bytes.len() > max as usize {
                    // Clients ask again with as much room as this says.
                    let mut needed = Vec::new();
                    needed.u32(4);
                    needed.u32(0);
                    needed.u32(bytes.len() as u32);
                    let is_new = self.terms.as_ref().is_some_and(|it| it.dialect == 0x311);
                    let data = if is_new { &needed[..] } else { &needed[8..] };
                    put_error(out, data, is_new.into());
                    return Ok(Status::BUFFER_TOO_SMALL);
                }
                Info { bytes, fixed: 0 }
            }
            _ => return Err(Status::NOT_SUPPORTED),
        };
        if fixed > max as usize {
            return Err(Status::INFO_LENGTH_MISMATCH);
        }
        let is_cut = bytes.len() > max as usize;
        bytes.truncate(max as usize);
        let start = out.len();
        out.zeros(8);
        out.bytes(&bytes);
        finish_buffer(out, start);
        Ok(if is_cut {
            Status::BUFFER_OVERFLOW
        } else {
            Status::SUCCESS
        })
    }

    fn set_info(&mut self, request: &Request<'_>, id: u64, out: &mut Vec<u8>) -> Result<Status> {
        const FILE: u8 = 1;
        const SECURITY: u8 = 3;

        let message = request.message;
        let len = message.u32(68)?;
        self.check_charge(request, len)?;
        let data = message.part(message.u16(72)?.into(), len)?;
        let is_read_only = self.server.files.access() == crate::Access::ReadOnly;
        let file = self.open_file(request, id)?;
        let mut moved = None;
        match message.u8(66)? {
            FILE => {
                let class = message.u8(67)?;
                set_file_info(&mut file.open, class, Fields(data))?;
                if class == RENAME {
                    moved = file.lease.clone();
                }
            }
            _ if is_read_only => return Err(Status::ACCESS_DENIED),
            // Windows knows file systems without permissions, and takes this for a success.
            SECURITY => return Err(Status::INVALID_DEVICE_REQUEST),
            _ => return Err(Status::NOT_SUPPORTED),
        }
        if let Some(lease) = moved {
            // The folders around it are others now.
            self.leases.moved(&lease);
        }
        out.u16(2);
        Ok(Status::SUCCESS)
    }
}

impl Handle {
    fn listed(&self) -> usize {
        match &self.kind {
            Kind::File(file) => file.listing.as_ref().map_or(0, |listing| listing.size),
            Kind::Pipe(_) => 0,
        }
    }
}

/// Finds out which file a request is about. In a chain, that can be the one that the request
/// before it opened.
fn file_id(request: &Request<'_>, chain: &mut Chain) -> Result<u64> {
    let at = match request.command {
        Command::Read | Command::Write | Command::SetInfo => 80,
        Command::QueryInfo => 88,
        _ => 72,
    };
    let id = request.message.u64(at + 8)?;
    if request.has(RELATED) && id == NO_FILE {
        if let Some(error) = chain.error {
            return Err(error);
        }
        return chain.file.ok_or(Status::INVALID_PARAMETER);
    }
    chain.file = Some(id);
    Ok(id)
}

fn create_name<'a>(message: Fields<'a>) -> Result<&'a [u8]> {
    message.part(message.u16(108)?.into(), message.u16(110)?.into())
}

/// The new name in what a client sends to rename something.
fn renamed<'a>(data: Fields<'a>) -> Result<&'a [u8]> {
    data.bytes(20, data.u32(16)? as usize)
}

/// As [`create_name`], if this request renames something.
fn new_name<'a>(message: Fields<'a>) -> Result<&'a [u8]> {
    if (message.u8(66)?, message.u8(67)?) != (1, RENAME) {
        return Err(Status::NOT_SUPPORTED);
    }
    renamed(Fields(
        message.part(message.u16(72)?.into(), message.u32(68)?)?,
    ))
}

/// The part of the answer in front of the times.
fn put_opened(out: &mut Vec<u8>, action: Action, has_lease: bool) {
    out.u16(89);
    // There are other ways for clients to keep something to themselves, which are older.
    out.u8(if has_lease { LEASE } else { 0 });
    out.u8(0);
    out.u32(action as u32);
}

/// What clients want to know in addition when they open something. There are more kinds, but none
/// that would need an answer.
enum Addition {
    MaximalAccess,
    DiskId,
    Lease(Wanted),
}

/// Says that an addition is about a lease.
const LEASE: u8 = 0xff;
const LEASE_NAME: &[u8; 4] = b"RqLs";
/// The kind of information that changes the name of a file.
const RENAME: u8 = 10;

impl Addition {
    fn name(&self) -> &'static [u8; 4] {
        match self {
            Self::MaximalAccess => b"MxAc",
            Self::DiskId => b"QFid",
            Self::Lease(_) => LEASE_NAME,
        }
    }
}

fn wanted_lease(message: Fields<'_>) -> Result<Option<Wanted>> {
    let additions = read_additions(message)?.into_iter();
    let mut leases = additions.filter_map(|addition| match addition {
        Addition::Lease(wanted) => Some(wanted),
        _ => None,
    });
    Ok(leases.next())
}

fn read_additions(message: Fields<'_>) -> Result<Vec<Addition>> {
    /// Once each is enough.
    const MAX: usize = 3;
    let list = Fields(message.part(message.u32(112)?, message.u32(116)?)?);
    let wants_lease = message.u8(67)? == LEASE;
    let mut found: Vec<Addition> = Vec::new();
    let mut at = 0;
    while at < list.0.len() {
        let next = list.u32(at)? as usize;
        let name_at = usize::from(list.u16(at + 4)?);
        let name = list.bytes(at + name_at, list.u16(at + 6)?.into())?;
        if found.len() < MAX {
            found.extend(match name {
                b"MxAc" => Some(Addition::MaximalAccess),
                b"QFid" => Some(Addition::DiskId),
                name if wants_lease && name == LEASE_NAME => {
                    let (from, len) = (usize::from(list.u16(at + 10)?), list.u32(at + 12)?);
                    let data = list.bytes(at + from, len as usize)?;
                    Some(Addition::Lease(Wanted::parse(Fields(data))?))
                }
                _ => None,
            });
        }
        if next == 0 {
            break;
        }
        // They would never end if it went backwards or stood still.
        if next < 16 {
            return Err(Status::INVALID_PARAMETER);
        }
        at += next;
    }
    Ok(found)
}

/// The end of the answer to opening something.
fn put_additions(out: &mut Vec<u8>, additions: &[(&[u8; 4], Vec<u8>)]) {
    const FIXED: u32 = HEADER as u32 + 88;
    const DATA: usize = 24;
    let len: usize = additions.iter().map(|(_, data)| DATA + data.len()).sum();
    out.u32(if len == 0 { 0 } else { FIXED });
    out.u32(len as u32);
    for (number, (name, data)) in additions.iter().enumerate() {
        let is_last = number + 1 == additions.len();
        // The data has a length that needs no filling up.
        let next = if is_last { 0 } else { DATA + data.len() };
        out.u32(next as u32);
        out.u16(16);
        out.u16(name.len() as u16);
        out.u16(0);
        out.u16(DATA as u16);
        out.u32(data.len() as u32);
        out.bytes(*name);
        out.u32(0);
        out.bytes(data);
    }
}

/// Fills in the front of an answer that is nothing but a buffer, which begins after 8 bytes.
fn finish_buffer(out: &mut [u8], start: usize) {
    let len = out.len() - start - 8;
    set(out, start, &9u16.to_le_bytes());
    set(out, start + 2, &(HEADER as u16 + 8).to_le_bytes());
    set(out, start + 4, &(len as u32).to_le_bytes());
}

fn set_file_info(open: &mut Open, class: u8, data: Fields<'_>) -> Result<()> {
    match class {
        // Basic: times and attributes
        4 => {
            let read_only = info::wants_read_only(data.u32(32)?);
            open.set_times(data.u64(0)?, data.u64(8)?, data.u64(16)?)?;
            read_only.map_or(Ok(()), |read_only| open.set_read_only(read_only))
        }
        RENAME => {
            let replace = data.u8(0)? != 0;
            if data.u64(8)? != 0 {
                return Err(Status::INVALID_PARAMETER);
            }
            open.rename(Location::parse(renamed(data)?)?, replace)
        }
        // Disposition
        13 => open.set_doomed(data.u8(0)? != 0),
        // Position and Mode, which only matter to the client itself
        14 | 16 => Ok(()),
        // Allocation
        19 => open.set_allocation(data.u64(0)?),
        // EndOfFile
        20 => open.set_len(data.u64(0)?),
        // Link, FullEa
        11 | 15 => Err(Status::NOT_SUPPORTED),
        _ => Err(Status::INVALID_INFO_CLASS),
    }
}
