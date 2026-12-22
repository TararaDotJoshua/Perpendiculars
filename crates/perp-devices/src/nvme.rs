//! An NVMe 1.4 controller with one namespace.
//!
//! The guest writes commands into submission queues in its memory and rings a doorbell. Worker
//! threads carry them out and write the results to completion queues. All state is behind one
//! lock, which is not held during disk access.

use crate::msix::Msix;
use crate::pci::{Identity, PciDevice};
use crate::{Disk, Interrupts, reply, value_of};
use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use vm_memory::{Bytes, GuestAddress, GuestMemoryMmap};

const REGION_SIZE: u64 = 0x4000;
const DOORBELLS: u64 = 0x1000;
const MSIX_TABLE: u32 = 0x2000;
const MSIX_PENDING: u32 = 0x3000;

const CAP: u64 = 0x00;
const VS: u64 = 0x08;
const CC: u64 = 0x14;
const CSTS: u64 = 0x1c;
const AQA: u64 = 0x24;
const ASQ: u64 = 0x28;
const ACQ: u64 = 0x30;

const VERSION: u32 = 0x0001_0400;
const MAX_IO_QUEUES: u16 = 32;
const MAX_ENTRIES: u16 = 1024;
const BLOCK: u64 = 512;
/// Largest transfer, as a power of two of 4 KiB pages.
const MAX_TRANSFER_SHIFT: u8 = 8;
const MAX_TRANSFER: usize = 4096 << MAX_TRANSFER_SHIFT;
const MAX_EVENT_REQUESTS: usize = 4;
const WORKERS: usize = 4;

/// The result of a command: status code, and status code type from bit 8.
type Status = u16;
const SUCCESS: Status = 0x000;
const INVALID_OPCODE: Status = 0x001;
const INVALID_FIELD: Status = 0x002;
const DATA_TRANSFER_ERROR: Status = 0x004;
const INVALID_NAMESPACE: Status = 0x00b;
const LBA_OUT_OF_RANGE: Status = 0x080;
const CQ_INVALID: Status = 0x100;
const INVALID_QUEUE_ID: Status = 0x101;
const INVALID_QUEUE_SIZE: Status = 0x102;
const TOO_MANY_EVENT_REQUESTS: Status = 0x105;
const INVALID_VECTOR: Status = 0x108;
const INVALID_LOG_PAGE: Status = 0x109;
const INVALID_QUEUE_DELETION: Status = 0x10c;
const WRITE_FAULT: Status = 0x280;
const READ_ERROR: Status = 0x281;
const DO_NOT_RETRY: Status = 1 << 14;

#[derive(Clone, Copy)]
struct Command([u32; 16]);

impl Command {
    fn opcode(&self) -> u8 {
        self.0[0] as u8
    }
    fn id(&self) -> u16 {
        (self.0[0] >> 16) as u16
    }
    fn namespace(&self) -> u32 {
        self.0[1]
    }
    fn u64(&self, dword: usize) -> u64 {
        u64::from(self.0[dword + 1]) << 32 | u64::from(self.0[dword])
    }
    fn low(&self, dword: usize) -> u16 {
        self.0[dword] as u16
    }
    fn high(&self, dword: usize) -> u16 {
        (self.0[dword] >> 16) as u16
    }
}

struct SubmissionQueue {
    base: u64,
    size: u16,
    head: u16,
    tail: u16,
    completions: u16,
    running: u16,
}

struct CompletionQueue {
    base: u64,
    size: u16,
    head: u16,
    tail: u16,
    phase: bool,
    vector: Option<u16>,
    /// Entries promised to commands that are running.
    reserved: u16,
}

impl CompletionQueue {
    fn has_room(&self) -> bool {
        let used = (self.tail + self.size - self.head) % self.size;
        used + self.reserved < self.size - 1
    }
}

#[derive(Default)]
struct State {
    configuration: u32,
    ready: bool,
    failed: bool,
    shut_down: bool,
    admin_sizes: u32,
    admin_submission: u64,
    admin_completion: u64,
    submission: BTreeMap<u16, SubmissionQueue>,
    completion: BTreeMap<u16, CompletionQueue>,
    /// The queue that was served last, for fairness.
    served: u16,
    running: usize,
    resetting: bool,
    stopping: bool,
    event_requests: Vec<u16>,
    no_write_cache: bool,
}

impl State {
    fn enabled(&self) -> bool {
        self.configuration & 1 != 0
    }

    fn page_size(&self) -> u64 {
        4096 << (self.configuration >> 7 & 0xf)
    }

    /// Starts the controller with the settings that the guest made.
    fn enable(&mut self) {
        self.shut_down = false;
        let submission_size = (self.admin_sizes & 0xfff) as u16 + 1;
        let completion_size = (self.admin_sizes >> 16 & 0xfff) as u16 + 1;
        let page_shift = self.configuration >> 7 & 0xf;
        // 4 KiB to 64 KiB pages, and the NVM command set.
        let supported = page_shift <= 4 && self.configuration >> 4 & 0x7 == 0;
        if !supported || submission_size < 2 || completion_size < 2 {
            self.failed = true;
            return;
        }
        self.submission.insert(
            0,
            SubmissionQueue {
                base: self.admin_submission & !0xfff,
                size: submission_size,
                head: 0,
                tail: 0,
                completions: 0,
                running: 0,
            },
        );
        self.completion.insert(
            0,
            CompletionQueue {
                base: self.admin_completion & !0xfff,
                size: completion_size,
                head: 0,
                tail: 0,
                phase: true,
                vector: Some(0),
                reserved: 0,
            },
        );
        self.ready = true;
    }

    /// The next submission queue with a command that can run now.
    fn next_queue(&self) -> Option<u16> {
        if self.failed || !self.ready || self.resetting {
            return None;
        }
        let after = self.submission.range(self.served + 1..);
        let mut queues = after.chain(self.submission.range(..=self.served));
        queues
            .find(|(_, queue)| {
                queue.head != queue.tail
                    && self
                        .completion
                        .get(&queue.completions)
                        .is_some_and(CompletionQueue::has_room)
            })
            .map(|(id, _)| *id)
    }
}

struct Shared {
    memory: Arc<GuestMemoryMmap>,
    disk: Box<dyn Disk>,
    msix: Arc<Msix>,
    serial: [u8; 20],
    id: [u8; 16],
    state: Mutex<State>,
    /// Signaled when workers may have something to do.
    work: Condvar,
}

pub struct Nvme {
    shared: Arc<Shared>,
    workers: Vec<JoinHandle<()>>,
}

impl Nvme {
    /// `id` tells this disk from others, and should stay the same for the life of the VM.
    pub fn new(
        memory: Arc<GuestMemoryMmap>,
        disk: Box<dyn Disk>,
        id: [u8; 16],
        interrupts: Arc<dyn Interrupts>,
    ) -> std::io::Result<Self> {
        let hex: String = id
            .iter()
            .take(10)
            .map(|byte| format!("{byte:02X}"))
            .collect();
        let shared = Arc::new(Shared {
            memory,
            disk,
            msix: Arc::new(Msix::new(MAX_IO_QUEUES + 1, interrupts.clone())),
            serial: std::array::from_fn(|i| hex.as_bytes()[i]),
            id,
            state: Mutex::default(),
            work: Condvar::new(),
        });
        let mut nvme = Self {
            shared: shared.clone(),
            workers: Vec::new(),
        };
        for i in 0..WORKERS {
            let (shared, interrupts) = (shared.clone(), interrupts.clone());
            let worker = std::thread::Builder::new().name(format!("nvme {i}"));
            nvme.workers.push(worker.spawn(move || {
                interrupts.hurry();
                shared.work();
            })?);
        }
        Ok(nvme)
    }
}

impl Drop for Nvme {
    fn drop(&mut self) {
        self.shared.lock().stopping = true;
        self.shared.work.notify_all();
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
    }
}

impl PciDevice for Nvme {
    fn identity(&self) -> Identity {
        // QEMU's NVMe controller. Drivers go by the class: mass storage, NVM, NVMe.
        Identity::new(0x1b36, 0x0010, [1, 8, 2])
    }

    fn region_size(&self) -> u64 {
        REGION_SIZE
    }

    fn msix(&self) -> Option<(&Arc<Msix>, u32, u32)> {
        Some((&self.shared.msix, MSIX_TABLE, MSIX_PENDING))
    }

    fn read(&self, offset: u64, data: &mut [u8]) {
        let state = self.shared.lock();
        // Contiguous queues only, ready within 20 seconds, NVM command set, 4 to 64 KiB pages.
        let capabilities = u64::from(MAX_ENTRIES - 1) | 1 << 16 | 40 << 24 | 1 << 37 | 4 << 52;
        let status = u32::from(state.ready)
            | u32::from(state.failed) << 1
            | if state.shut_down { 0b10 << 2 } else { 0 };
        let register = |at: u64| -> u64 {
            match at {
                CAP => capabilities,
                VS => VERSION.into(),
                CC => state.configuration.into(),
                CSTS => status.into(),
                AQA => state.admin_sizes.into(),
                ASQ => state.admin_submission,
                ACQ => state.admin_completion,
                _ => 0,
            }
        };
        let value = match offset {
            // The high halves of 64-bit registers.
            0x04 | 0x2c | 0x34 => register(offset - 4) >> 32,
            _ => register(offset),
        };
        reply(data, value);
    }

    fn write(&self, offset: u64, data: &[u8]) {
        let value = value_of(data);
        let mut state = self.shared.lock();
        if offset >= DOORBELLS {
            if data.len() == 4 {
                ring(&mut state, offset - DOORBELLS, value as u32);
                self.shared.work.notify_one();
            }
            return;
        }
        let halves = |old: u64| match (data.len(), offset & 4) {
            (8, 0) => value,
            (4, 0) => old & !0xffff_ffff | value,
            (4, _) => old & 0xffff_ffff | value << 32,
            _ => old,
        };
        match offset {
            CC if data.len() == 4 => configure(&mut state, value as u32),
            AQA if !state.enabled() => state.admin_sizes = value as u32,
            ASQ | 0x2c if !state.enabled() => {
                state.admin_submission = halves(state.admin_submission);
            }
            ACQ | 0x34 if !state.enabled() => {
                state.admin_completion = halves(state.admin_completion);
            }
            _ => return,
        }
        self.shared.work.notify_all();
    }
}

fn configure(state: &mut State, new: u32) {
    let was_enabled = state.enabled();
    state.configuration = new;
    if new >> 14 & 0b11 != 0 {
        // The guest flushes before it asks for this, so there is nothing left to do.
        state.shut_down = true;
    }
    match (was_enabled, state.enabled()) {
        (false, true) if !state.resetting => state.enable(),
        // A worker finishes this once no command is using guest memory.
        (true, false) => state.resetting = true,
        _ => {}
    }
}

/// Handles a write to a doorbell: a new tail for a submission queue or a new head for a
/// completion queue. Invalid ones are ignored.
fn ring(state: &mut State, offset: u64, value: u32) {
    let Ok(id) = u16::try_from(offset / 8) else {
        return;
    };
    match offset % 8 {
        0 => {
            if let Some(queue) = state.submission.get_mut(&id)
                && value < queue.size.into()
            {
                queue.tail = value as u16;
            }
        }
        4 => {
            if let Some(queue) = state.completion.get_mut(&id)
                && value < queue.size.into()
            {
                queue.head = value as u16;
            }
        }
        _ => {}
    }
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn work(&self) {
        let mut buffer = Vec::new();
        let mut state = self.lock();
        while !state.stopping {
            if state.resetting && state.running == 0 {
                // Everything starts afresh except what the guest set up for the next start.
                *state = State {
                    configuration: state.configuration,
                    admin_sizes: state.admin_sizes,
                    admin_submission: state.admin_submission,
                    admin_completion: state.admin_completion,
                    shut_down: state.shut_down,
                    ..State::default()
                };
                if state.enabled() {
                    // The guest did not wait for the reset to end.
                    state.enable();
                }
            }
            let Some((id, command)) = self.take_command(&mut state) else {
                state = self
                    .work
                    .wait(state)
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                continue;
            };
            if id == 0 {
                match self.admin(&mut state, &command) {
                    Some((status, result)) => {
                        self.complete(&mut state, 0, &command, status, result)
                    }
                    None => {
                        if let Some(queue) = state.completion.get_mut(&0) {
                            queue.reserved -= 1;
                        }
                    }
                }
                continue;
            }
            let page_size = state.page_size();
            let write_through = state.no_write_cache;
            state.running += 1;
            if let Some(queue) = state.submission.get_mut(&id) {
                queue.running += 1;
            }
            if state.next_queue().is_some() {
                self.work.notify_one();
            }
            drop(state);
            let status = self.io(&command, page_size, write_through, &mut buffer);
            state = self.lock();
            state.running -= 1;
            if let Some(queue) = state.submission.get_mut(&id) {
                queue.running -= 1;
            }
            // Whatever waited for this command to end is up to us now, in the next round.
            self.complete(&mut state, id, &command, status, 0);
        }
    }

    /// Takes the next command out of its queue and reserves a completion entry for it.
    fn take_command(&self, state: &mut State) -> Option<(u16, Command)> {
        let id = state.next_queue()?;
        let queue = state.submission.get(&id)?;
        let address = queue.base.checked_add(u64::from(queue.head) * 64);
        let mut bytes = [0; 64];
        let read = address.map(|at| self.memory.read_slice(&mut bytes, GuestAddress(at)));
        if !matches!(read, Some(Ok(()))) {
            state.failed = true;
            return None;
        }
        let command = Command(std::array::from_fn(|i| {
            value_of(&bytes[4 * i..4 * i + 4]) as u32
        }));
        // A queue can only go away once its commands are done.
        if id == 0 && command.opcode() == 0x00 {
            let target = state.submission.get(&command.low(10));
            if target.is_some_and(|queue| queue.running > 0) {
                return None;
            }
        }
        let queue = state.submission.get_mut(&id)?;
        queue.head = (queue.head + 1) % queue.size;
        let completions = queue.completions;
        state.completion.get_mut(&completions)?.reserved += 1;
        state.served = id;
        Some((id, command))
    }

    fn complete(&self, state: &mut State, id: u16, command: &Command, status: Status, result: u32) {
        let Some(submission) = state.submission.get(&id) else {
            return;
        };
        let (head, completions) = (submission.head, submission.completions);
        let Some(queue) = state.completion.get_mut(&completions) else {
            return;
        };
        let mut entry = [0; 12];
        entry[..4].copy_from_slice(&result.to_le_bytes());
        entry[8..10].copy_from_slice(&head.to_le_bytes());
        entry[10..].copy_from_slice(&id.to_le_bytes());
        let status = u32::from(status) << 1 | u32::from(queue.phase);
        let last = u32::from(command.id()) | status << 16;
        let written = queue
            .base
            .checked_add(u64::from(queue.tail) * 16)
            .is_some_and(|at| {
                // The guest looks at the last word to see whether the entry is there.
                self.memory.write_slice(&entry, GuestAddress(at)).is_ok()
                    && self
                        .memory
                        .store(last.to_le(), GuestAddress(at + 12), Ordering::Release)
                        .is_ok()
            });
        queue.reserved -= 1;
        queue.tail = (queue.tail + 1) % queue.size;
        if queue.tail == 0 {
            queue.phase = !queue.phase;
        }
        if !written {
            state.failed = true;
        } else if let Some(vector) = queue.vector {
            self.msix.trigger(vector);
        }
    }

    /// Runs an admin command. Returns nothing if it completes at some later time.
    fn admin(&self, state: &mut State, command: &Command) -> Option<(Status, u32)> {
        let done = |result: Result<u32, Status>| match result {
            Ok(result) => Some((SUCCESS, result)),
            Err(status) => Some((status | DO_NOT_RETRY, 0)),
        };
        done(match command.opcode() {
            0x00 => delete_submission_queue(state, command),
            0x01 => create_submission_queue(state, command),
            0x02 => self.log_page(command, state.page_size()),
            0x04 => delete_completion_queue(state, command),
            0x05 => create_completion_queue(state, command),
            0x06 => self.identify(command, state.page_size()),
            // Abort: bit 0 says that the command was not aborted.
            0x08 => Ok(1),
            0x09 => set_feature(state, command),
            0x0a => get_feature(state, command),
            0x0c if state.event_requests.len() < MAX_EVENT_REQUESTS => {
                // We have no events to report, so this never completes.
                state.event_requests.push(command.id());
                return None;
            }
            0x0c => Err(TOO_MANY_EVENT_REQUESTS),
            _ => Err(INVALID_OPCODE),
        })
    }

    fn identify(&self, command: &Command, page_size: u64) -> Result<u32, Status> {
        let mut page = [0; 4096];
        match command.0[10] as u8 {
            0x00 => match command.namespace() {
                1 | u32::MAX => self.describe_namespace(&mut page),
                0 => return Err(INVALID_NAMESPACE),
                // Namespaces that do not exist are all zeros.
                _ => {}
            },
            0x01 => self.describe_controller(&mut page),
            0x02 if command.namespace() == 0 => page[0] = 1,
            0x02 if command.namespace() >= 0xffff_fffe => return Err(INVALID_NAMESPACE),
            0x02 => {}
            0x03 if command.namespace() == 1 => {
                // One descriptor: a 16-byte globally unique identifier.
                page[..2].copy_from_slice(&[3, 16]);
                page[4..20].copy_from_slice(&self.id);
            }
            0x03 => return Err(INVALID_NAMESPACE),
            _ => return Err(INVALID_FIELD),
        }
        self.send(command, page_size, &page)?;
        Ok(0)
    }

    fn describe_namespace(&self, page: &mut [u8; 4096]) {
        let blocks = (self.disk.len() / BLOCK).to_le_bytes();
        for field in page[..24].as_chunks_mut::<8>().0 {
            field.copy_from_slice(&blocks);
        }
        page[104..120].copy_from_slice(&self.id);
        page[130] = BLOCK.trailing_zeros() as u8;
    }

    fn describe_controller(&self, page: &mut [u8; 4096]) {
        let mut set = |at: usize, bytes: &[u8]| page[at..at + bytes.len()].copy_from_slice(bytes);
        let identity = [0x36, 0x1b];
        set(0, &identity);
        set(2, &identity);
        set(4, &self.serial);
        set(
            24,
            format!("{:<40}", "Perpendiculars Virtual Disk").as_bytes(),
        );
        set(64, format!("{:<8}", env!("CARGO_PKG_VERSION")).as_bytes());
        set(77, &[MAX_TRANSFER_SHIFT]);
        set(80, &VERSION.to_le_bytes());
        // An I/O controller.
        set(111, &[1]);
        set(258, &[3, MAX_EVENT_REQUESTS as u8 - 1, 0b11]);
        // Warning and critical temperatures, in kelvin.
        set(266, &343u16.to_le_bytes());
        set(268, &373u16.to_le_bytes());
        // Sizes of queue entries, as powers of two.
        set(512, &[0x66, 0x44]);
        set(516, &1u32.to_le_bytes());
        // Has a write cache that a flush empties.
        set(525, &[1]);
        set(768, b"nqn.2026-12.app.perpendiculars:");
        set(799, &self.serial);
        // The only power state: up to 25 W.
        set(2048, &2500u16.to_le_bytes());
    }

    fn log_page(&self, command: &Command, page_size: u64) -> Result<u32, Status> {
        let dwords = u64::from(command.low(11)) << 16 | u64::from(command.high(10));
        let len = (dwords + 1) * 4;
        let offset = command.u64(12);
        let mut page = vec![0; 4096];
        match command.0[10] as u8 {
            // No errors.
            0x01 => {}
            0x02 => {
                page.truncate(512);
                page[1..3].copy_from_slice(&300u16.to_le_bytes());
                // Spare blocks left, and the level at which to warn.
                page[3..5].copy_from_slice(&[100, 10]);
            }
            0x03 => {
                page.truncate(512);
                page[0] = 1;
                let version = format!("{:<8}", env!("CARGO_PKG_VERSION"));
                page[8..16].copy_from_slice(version.as_bytes());
            }
            _ => return Err(INVALID_LOG_PAGE),
        }
        let start = usize::try_from(offset)
            .ok()
            .filter(|start| *start <= page.len());
        let start = start.ok_or(INVALID_FIELD)?;
        let end = page.len().min(start.saturating_add(len as usize));
        self.send(command, page_size, &page[start..end])?;
        Ok(0)
    }

    fn io(
        &self,
        command: &Command,
        page_size: u64,
        write_through: bool,
        buffer: &mut Vec<u8>,
    ) -> Status {
        let result = match command.opcode() {
            0x00 if matches!(command.namespace(), 1 | u32::MAX) => {
                self.disk.flush().map_err(|_| WRITE_FAULT)
            }
            _ if command.namespace() != 1 => Err(INVALID_NAMESPACE | DO_NOT_RETRY),
            0x01 => self.write_blocks(command, page_size, write_through, buffer),
            0x02 => self.read_blocks(command, page_size, buffer),
            _ => Err(INVALID_OPCODE | DO_NOT_RETRY),
        };
        result.err().unwrap_or(SUCCESS)
    }

    fn write_blocks(
        &self,
        command: &Command,
        page_size: u64,
        write_through: bool,
        buffer: &mut Vec<u8>,
    ) -> Result<(), Status> {
        let (offset, len) = self.range(command)?;
        buffer.resize(len, 0);
        let mut at = 0;
        for (address, len) in self.pages(command, page_size, len)? {
            let part = &mut buffer[at..at + len];
            self.memory
                .read_slice(part, GuestAddress(address))
                .map_err(|_| DATA_TRANSFER_ERROR | DO_NOT_RETRY)?;
            at += len;
        }
        self.disk
            .write_at(offset, buffer)
            .map_err(|_| WRITE_FAULT)?;
        let force_unit_access = command.0[12] >> 30 & 1 != 0;
        if write_through || force_unit_access {
            self.disk.flush().map_err(|_| WRITE_FAULT)?;
        }
        Ok(())
    }

    fn read_blocks(
        &self,
        command: &Command,
        page_size: u64,
        buffer: &mut Vec<u8>,
    ) -> Result<(), Status> {
        let (offset, len) = self.range(command)?;
        buffer.resize(len, 0);
        self.disk.read_at(offset, buffer).map_err(|_| READ_ERROR)?;
        self.send(command, page_size, buffer)
    }

    /// The bytes on disk that a read or write is about.
    fn range(&self, command: &Command) -> Result<(u64, usize), Status> {
        let blocks = u64::from(command.low(12)) + 1;
        let end = command.u64(10).checked_add(blocks);
        if end.is_none_or(|end| end > self.disk.len() / BLOCK) {
            return Err(LBA_OUT_OF_RANGE | DO_NOT_RETRY);
        }
        let len = (blocks * BLOCK) as usize;
        if len > MAX_TRANSFER {
            return Err(INVALID_FIELD | DO_NOT_RETRY);
        }
        Ok((command.u64(10) * BLOCK, len))
    }

    /// Copies `data` to where the command wants it.
    fn send(&self, command: &Command, page_size: u64, data: &[u8]) -> Result<(), Status> {
        let mut at = 0;
        for (address, len) in self.pages(command, page_size, data.len())? {
            self.memory
                .write_slice(&data[at..at + len], GuestAddress(address))
                .map_err(|_| DATA_TRANSFER_ERROR | DO_NOT_RETRY)?;
            at += len;
        }
        Ok(())
    }

    /// The pieces of guest memory that hold a command's data, `len` bytes in total.
    fn pages(
        &self,
        command: &Command,
        page_size: u64,
        len: usize,
    ) -> Result<Vec<(u64, usize)>, Status> {
        if command.0[0] >> 14 & 0b11 != 0 {
            // Scatter-gather lists, which we do not offer.
            return Err(INVALID_FIELD | DO_NOT_RETRY);
        }
        let mut left = len;
        let mut pieces: Vec<(u64, usize)> = Vec::new();
        let mut add = |address: u64, left: &mut usize| {
            let here = (*left).min((page_size - address % page_size) as usize);
            match pieces.last_mut() {
                Some((start, len)) if start.checked_add(*len as u64) == Some(address) => {
                    *len += here;
                }
                _ => pieces.push((address, here)),
            }
            *left -= here;
        };
        let (first, second) = (command.u64(6), command.u64(8));
        add(first, &mut left);
        if left == 0 {
            return Ok(pieces);
        }
        if left as u64 <= page_size {
            if second % page_size != 0 {
                return Err(INVALID_FIELD | DO_NOT_RETRY);
            }
            add(second, &mut left);
            return Ok(pieces);
        }
        let mut list = second & !7;
        while left > 0 {
            // The last entry of a full list points to the next list.
            let entries = (page_size - list % page_size) / 8;
            let needed = (left as u64).div_ceil(page_size);
            let here = if needed <= entries {
                needed
            } else {
                entries - 1
            };
            let count = here + u64::from(needed > entries);
            let mut bytes = vec![0; count as usize * 8];
            self.memory
                .read_slice(&mut bytes, GuestAddress(list))
                .map_err(|_| DATA_TRANSFER_ERROR | DO_NOT_RETRY)?;
            let mut addresses = bytes.as_chunks::<8>().0.iter().map(|entry| value_of(entry));
            for address in addresses.by_ref().take(here as usize) {
                if address % page_size != 0 {
                    return Err(INVALID_FIELD | DO_NOT_RETRY);
                }
                add(address, &mut left);
            }
            if let Some(next) = addresses.next() {
                // Lists after the first fill whole pages, so following them always ends.
                if next % page_size != 0 {
                    return Err(INVALID_FIELD | DO_NOT_RETRY);
                }
                list = next;
            }
        }
        Ok(pieces)
    }
}

fn create_completion_queue(state: &mut State, command: &Command) -> Result<u32, Status> {
    let (id, size) = (command.low(10), command.high(10));
    if id == 0 || id > MAX_IO_QUEUES || state.completion.contains_key(&id) {
        return Err(INVALID_QUEUE_ID);
    }
    if size == 0 || size >= MAX_ENTRIES {
        return Err(INVALID_QUEUE_SIZE);
    }
    let (contiguous, interrupts) = (command.0[11] & 1 != 0, command.0[11] & 2 != 0);
    let vector = command.high(11);
    if vector > MAX_IO_QUEUES {
        return Err(INVALID_VECTOR);
    }
    if !contiguous || !command.u64(6).is_multiple_of(4096) {
        return Err(INVALID_FIELD);
    }
    let queue = CompletionQueue {
        base: command.u64(6),
        size: size + 1,
        head: 0,
        tail: 0,
        phase: true,
        vector: interrupts.then_some(vector),
        reserved: 0,
    };
    state.completion.insert(id, queue);
    Ok(0)
}

fn create_submission_queue(state: &mut State, command: &Command) -> Result<u32, Status> {
    let (id, size) = (command.low(10), command.high(10));
    if id == 0 || id > MAX_IO_QUEUES || state.submission.contains_key(&id) {
        return Err(INVALID_QUEUE_ID);
    }
    if size == 0 || size >= MAX_ENTRIES {
        return Err(INVALID_QUEUE_SIZE);
    }
    let completions = command.high(11);
    if completions == 0 || !state.completion.contains_key(&completions) {
        return Err(CQ_INVALID);
    }
    if command.0[11] & 1 == 0 || !command.u64(6).is_multiple_of(4096) {
        return Err(INVALID_FIELD);
    }
    let queue = SubmissionQueue {
        base: command.u64(6),
        size: size + 1,
        head: 0,
        tail: 0,
        completions,
        running: 0,
    };
    state.submission.insert(id, queue);
    Ok(0)
}

fn delete_submission_queue(state: &mut State, command: &Command) -> Result<u32, Status> {
    let id = command.low(10);
    if id == 0 || state.submission.remove(&id).is_none() {
        return Err(INVALID_QUEUE_ID);
    }
    Ok(0)
}

fn delete_completion_queue(state: &mut State, command: &Command) -> Result<u32, Status> {
    let id = command.low(10);
    if id == 0 || !state.completion.contains_key(&id) {
        return Err(INVALID_QUEUE_ID);
    }
    if state
        .submission
        .values()
        .any(|queue| queue.completions == id)
    {
        return Err(INVALID_QUEUE_DELETION);
    }
    state.completion.remove(&id);
    Ok(0)
}

const QUEUE_COUNT: u32 = (MAX_IO_QUEUES as u32 - 1) << 16 | (MAX_IO_QUEUES as u32 - 1);

fn set_feature(state: &mut State, command: &Command) -> Result<u32, Status> {
    match command.0[10] as u8 {
        // Arbitration, power, error recovery, interrupt coalescing and its exceptions, events:
        // accepted, as they are hints or about things that never happen.
        0x01 | 0x02 | 0x04 | 0x05 | 0x08 | 0x09 | 0x0b => Ok(0),
        0x06 => {
            state.no_write_cache = command.0[11] & 1 == 0;
            Ok(0)
        }
        0x07 => Ok(QUEUE_COUNT),
        _ => Err(INVALID_FIELD),
    }
}

fn get_feature(state: &State, command: &Command) -> Result<u32, Status> {
    match command.0[10] as u8 {
        0x01 | 0x02 | 0x05 | 0x08 | 0x09 | 0x0a | 0x0b => Ok(0),
        // The composite sensor's "over" and "under" thresholds.
        0x04 => Ok(if command.0[11] >> 20 & 0b11 == 0 {
            343
        } else {
            0
        }),
        0x06 => Ok(u32::from(!state.no_write_cache)),
        0x07 => Ok(QUEUE_COUNT),
        _ => Err(INVALID_FIELD),
    }
}
