//! Drives the NVMe controller the way an operating system would, and the way an attacker would.

use perp_devices::nvme::Nvme;
use perp_devices::pci::PciDevice;
use perp_devices::{Disk, Interrupts, disk::RawDisk};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use vm_memory::{Bytes, GuestAddress, GuestMemoryMmap};

const MEMORY: usize = 16 << 20;
const DISK: u64 = 8 << 20;
const ADMIN_SQ: u64 = 0x1000;
const ADMIN_CQ: u64 = 0x2000;
const IO_SQ: u64 = 0x3000;
const IO_CQ: u64 = 0x4000;
const LIST: u64 = 0x5000;
const DATA: u64 = 0x10_0000;

struct NoInterrupts;
impl Interrupts for NoInterrupts {
    fn set_line(&self, _: u32, _: bool) {}
    fn send_message(&self, _: u64, _: u32) {}
}

struct Queue {
    id: u16,
    submission: u64,
    completion: u64,
    size: u16,
    tail: u16,
    head: u16,
    phase: bool,
}

struct Driver {
    memory: Arc<GuestMemoryMmap>,
    nvme: Nvme,
    admin: Queue,
    io: Queue,
    next_id: u16,
}

fn new_controller() -> (Arc<GuestMemoryMmap>, Nvme) {
    let memory = GuestMemoryMmap::from_ranges(&[(GuestAddress(0), MEMORY)]).unwrap();
    let memory = Arc::new(memory);
    let file = tempfile::tempfile().unwrap();
    file.set_len(DISK).unwrap();
    let disk = Box::new(RawDisk::new(file).unwrap());
    let nvme = Nvme::new(memory.clone(), disk, [7; 16], Arc::new(NoInterrupts)).unwrap();
    (memory, nvme)
}

fn write(nvme: &Nvme, offset: u64, value: u32) {
    nvme.write(offset, &value.to_le_bytes());
}

fn read(nvme: &Nvme, offset: u64) -> u32 {
    let mut data = [0; 4];
    nvme.read(offset, &mut data);
    u32::from_le_bytes(data)
}

fn wait_for(what: &str, mut condition: impl FnMut() -> bool) {
    let start = Instant::now();
    while !condition() {
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "timed out waiting for {what}"
        );
        std::thread::yield_now();
    }
}

fn enable(nvme: &Nvme) {
    write(nvme, 0x24, 15 << 16 | 15);
    nvme.write(0x28, &ADMIN_SQ.to_le_bytes());
    write(nvme, 0x30, ADMIN_CQ as u32);
    write(nvme, 0x34, 0);
    write(nvme, 0x14, 4 << 20 | 6 << 16 | 1);
    wait_for("ready", || read(nvme, 0x1c) & 1 == 1);
}

impl Driver {
    fn start() -> Self {
        let (memory, nvme) = new_controller();
        enable(&nvme);
        let queue = |id, submission, completion, size| Queue {
            id,
            submission,
            completion,
            size,
            tail: 0,
            head: 0,
            phase: true,
        };
        let admin = queue(0, ADMIN_SQ, ADMIN_CQ, 16);
        let io = queue(1, IO_SQ, IO_CQ, 8);
        let mut driver = Self {
            memory,
            nvme,
            admin,
            io,
            next_id: 0,
        };
        driver.create_io_queue();
        driver
    }

    fn create_io_queue(&mut self) {
        assert_eq!(
            self.admin(0x05, 0, IO_CQ, &[(10, 7 << 16 | 1), (11, 1)]).0,
            0
        );
        assert_eq!(
            self.admin(0x01, 0, IO_SQ, &[(10, 7 << 16 | 1), (11, 1 << 16 | 1)])
                .0,
            0
        );
    }

    fn submit(&mut self, io: bool, dwords: [u32; 16]) -> u16 {
        let queue = if io { &mut self.io } else { &mut self.admin };
        let mut dwords = dwords;
        self.next_id = self.next_id.wrapping_add(1);
        dwords[0] |= u32::from(self.next_id) << 16;
        let bytes: Vec<u8> = dwords
            .iter()
            .flat_map(|dword| dword.to_le_bytes())
            .collect();
        let at = queue.submission + u64::from(queue.tail) * 64;
        self.memory.write_slice(&bytes, GuestAddress(at)).unwrap();
        queue.tail = (queue.tail + 1) % queue.size;
        write(
            &self.nvme,
            0x1000 + u64::from(queue.id) * 8,
            queue.tail.into(),
        );
        self.next_id
    }

    /// Waits for a completion. Returns the command's number, its status and its result.
    fn reap(&mut self, io: bool) -> (u16, u16, u32) {
        let queue = if io { &mut self.io } else { &mut self.admin };
        let at = queue.completion + u64::from(queue.head) * 16;
        let mut last = 0;
        wait_for("a completion", || {
            last = self.memory.read_obj::<u32>(GuestAddress(at + 12)).unwrap();
            (last >> 16 & 1 == 1) == queue.phase
        });
        let result = self.memory.read_obj::<u32>(GuestAddress(at)).unwrap();
        queue.head = (queue.head + 1) % queue.size;
        if queue.head == 0 {
            queue.phase = !queue.phase;
        }
        write(
            &self.nvme,
            0x1004 + u64::from(queue.id) * 8,
            queue.head.into(),
        );
        (last as u16, (last >> 17) as u16 & 0x7ff, result)
    }

    fn command(opcode: u32, namespace: u32, data: u64, rest: &[(usize, u32)]) -> [u32; 16] {
        let mut dwords = [0; 16];
        dwords[0] = opcode;
        dwords[1] = namespace;
        dwords[6] = data as u32;
        dwords[7] = (data >> 32) as u32;
        for (at, value) in rest {
            dwords[*at] = *value;
        }
        dwords
    }

    fn admin(&mut self, op: u32, ns: u32, data: u64, rest: &[(usize, u32)]) -> (u16, u32) {
        let id = self.submit(false, Self::command(op, ns, data, rest));
        let (done, status, result) = self.reap(false);
        assert_eq!(done, id);
        (status, result)
    }

    fn io(&mut self, op: u32, data: u64, second: u64, block: u32, blocks: u32) -> u16 {
        let rest = [
            (8, second as u32),
            (9, (second >> 32) as u32),
            (10, block),
            (12, blocks - 1),
        ];
        let id = self.submit(true, Self::command(op, 1, data, &rest));
        let (done, status, _) = self.reap(true);
        assert_eq!(done, id);
        status
    }

    fn bytes(&self, at: u64, len: usize) -> Vec<u8> {
        let mut bytes = vec![0; len];
        self.memory
            .read_slice(&mut bytes, GuestAddress(at))
            .unwrap();
        bytes
    }
}

fn fill(piece: usize) -> u8 {
    (piece % 250) as u8 + 1
}

const READ: u32 = 2;
const WRITE: u32 = 1;

#[test]
fn says_what_it_is() {
    let mut driver = Driver::start();
    assert_eq!(driver.admin(0x06, 0, DATA, &[(10, 1)]).0, 0);
    let page = driver.bytes(DATA, 4096);
    assert_eq!(&page[4..24], b"07070707070707070707");
    assert!(page[24..].starts_with(b"Perpendiculars Virtual Disk  "));
    assert_eq!(page[516], 1);
    assert_eq!(driver.admin(0x06, 1, DATA, &[(10, 0)]).0, 0);
    assert_eq!(driver.bytes(DATA, 8), (DISK / 512).to_le_bytes());
    assert_eq!(driver.admin(0x06, 0, DATA, &[(10, 2)]).0, 0);
    assert_eq!(driver.bytes(DATA, 8), [1, 0, 0, 0, 0, 0, 0, 0]);
    // SMART log, number of queues, write cache.
    assert_eq!(
        driver.admin(0x02, u32::MAX, DATA, &[(10, 127 << 16 | 2)]).0,
        0
    );
    assert_eq!(driver.bytes(DATA + 3, 1), [100]);
    assert_eq!(
        driver.admin(0x09, 0, 0, &[(10, 7), (11, 0xffff_fffe)]),
        (0, 31 << 16 | 31)
    );
    assert_eq!(driver.admin(0x0a, 0, 0, &[(10, 6)]), (0, 1));
}

#[test]
fn keeps_data_in_every_shape_of_transfer() {
    let mut driver = Driver::start();
    // Scattered pages, listed backwards, starting in the middle of one.
    let pages: Vec<u64> = (0..256).map(|i| DATA + (300 - i) * 0x2000).collect();
    let list: Vec<u8> = pages[1..]
        .iter()
        .flat_map(|page| page.to_le_bytes())
        .collect();
    driver
        .memory
        .write_slice(&list, GuestAddress(LIST))
        .unwrap();
    for (len, offset) in [(512, 0), (4096, 512), (8192, 0), (8192, 3584), (1 << 20, 0)] {
        let first = pages[0] + offset;
        let mut pieces = vec![(first, len.min(4096 - offset))];
        for page in &pages[1..] {
            let done: u64 = pieces.iter().map(|piece| piece.1).sum();
            if done < len {
                pieces.push((*page, (len - done).min(4096)));
            }
        }
        let second = match pieces.len() {
            1 => 0,
            2 => pieces[1].0,
            _ => LIST,
        };
        let blocks = (len / 512) as u32;
        for (i, (at, len)) in pieces.iter().enumerate() {
            driver
                .memory
                .write_slice(&vec![fill(i); *len as usize], GuestAddress(*at))
                .unwrap();
        }
        assert_eq!(
            driver.io(WRITE, first, second, 100, blocks),
            0,
            "{len} at {offset}"
        );
        for (at, len) in &pieces {
            driver
                .memory
                .write_slice(&vec![0; *len as usize], GuestAddress(*at))
                .unwrap();
        }
        assert_eq!(driver.io(READ, first, second, 100, blocks), 0);
        for (i, (at, len)) in pieces.iter().enumerate() {
            assert_eq!(
                driver.bytes(*at, *len as usize),
                vec![fill(i); *len as usize]
            );
        }
    }
    let flush = Driver::command(0, 1, 0, &[]);
    driver.submit(true, flush);
    assert_eq!(driver.reap(true).1, 0);
}

#[test]
fn follows_a_list_into_the_next_page() {
    let mut driver = Driver::start();
    // The first list has room for two entries: one address, and where the list continues.
    let start = LIST + 4096 - 16;
    let mut list = vec![DATA + 0x1000, LIST + 0x1000];
    list.extend((2..5).map(|i| DATA + i * 0x1000));
    let list: Vec<u8> = list
        .iter()
        .flat_map(|address| address.to_le_bytes())
        .collect();
    driver
        .memory
        .write_slice(&list, GuestAddress(start))
        .unwrap();
    let data: Vec<u8> = (0..5 * 4096).map(|i| (i / 256) as u8).collect();
    driver
        .memory
        .write_slice(&data, GuestAddress(DATA))
        .unwrap();
    assert_eq!(driver.io(WRITE, DATA, start, 0, 40), 0);
    assert_eq!(driver.io(READ, DATA + 0x8000, 0, 32, 8), 0);
    assert_eq!(driver.bytes(DATA + 0x8000, 4096), data[4 * 4096..]);
}

#[test]
fn refuses_bad_requests() {
    let mut driver = Driver::start();
    let blocks = (DISK / 512) as u32;
    assert_eq!(driver.io(READ, DATA, 0, blocks - 1, 1), 0);
    assert_eq!(driver.io(READ, DATA, 0, blocks, 1), 0x80);
    assert_eq!(driver.io(WRITE, DATA, 0, blocks - 1, 2), 0x80);
    assert_eq!(driver.io(READ, MEMORY as u64, 0, 0, 1), 0x04);
    assert_eq!(driver.io(READ, u64::MAX - 100, 0, 0, 1), 0x04);
    assert_eq!(
        driver.io(READ, DATA, MEMORY as u64, 0, 64),
        0x04,
        "list outside memory"
    );
    assert_eq!(
        driver.io(READ, DATA, DATA + 8, 0, 16),
        0x02,
        "second page not aligned"
    );
    assert_eq!(driver.io(READ, DATA, 0, 0, 4096), 0x02, "too large");
    assert_eq!(driver.io(0x99, DATA, 0, 0, 1), 0x01);
    // Queues: number, size, vector, missing completion queue, in use.
    assert_eq!(
        driver
            .admin(0x05, 0, IO_CQ, &[(10, 7 << 16 | 99), (11, 1)])
            .0,
        0x101
    );
    assert_eq!(driver.admin(0x05, 0, IO_CQ, &[(10, 2), (11, 1)]).0, 0x102);
    assert_eq!(
        driver
            .admin(0x05, 0, IO_CQ, &[(10, 7 << 16 | 2), (11, 99 << 16 | 3)])
            .0,
        0x108
    );
    assert_eq!(
        driver
            .admin(0x01, 0, IO_SQ, &[(10, 7 << 16 | 2), (11, 9 << 16 | 1)])
            .0,
        0x100
    );
    assert_eq!(driver.admin(0x04, 0, 0, &[(10, 1)]).0, 0x10c);
    assert_eq!(driver.admin(0x00, 0, 0, &[(10, 0)]).0, 0x101);
}

#[test]
fn starts_again_after_a_reset() {
    let mut driver = Driver::start();
    assert_eq!(driver.io(READ, DATA, 0, 0, 1), 0);
    write(&driver.nvme, 0x14, 0);
    wait_for("not ready", || read(&driver.nvme, 0x1c) & 1 == 0);
    driver
        .memory
        .write_slice(&[0; 0x4000], GuestAddress(ADMIN_SQ))
        .unwrap();
    enable(&driver.nvme);
    for queue in [&mut driver.admin, &mut driver.io] {
        (queue.head, queue.tail, queue.phase) = (0, 0, true);
    }
    driver.create_io_queue();
    assert_eq!(driver.io(READ, DATA, 0, 0, 1), 0);
}

#[test]
fn queues_can_be_removed_and_reused() {
    let mut driver = Driver::start();
    for _ in 0..3 {
        assert_eq!(driver.io(READ, DATA, 0, 0, 1), 0);
        assert_eq!(driver.admin(0x00, 0, 0, &[(10, 1)]).0, 0);
        assert_eq!(driver.admin(0x04, 0, 0, &[(10, 1)]).0, 0);
        driver
            .memory
            .write_slice(&[0; 0x2000], GuestAddress(IO_SQ))
            .unwrap();
        (driver.io.head, driver.io.tail, driver.io.phase) = (0, 0, true);
        driver.create_io_queue();
    }
}

/// xorshift64*, so that failures repeat.
struct Random(u64);
impl Random {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    fn below(&mut self, end: u64) -> u64 {
        self.next() % end
    }
}

/// Where random commands put queues, address lists and data: 256 pages each.
const QUEUES: u64 = 0x10_0000;
const LISTS: u64 = 0x20_0000;
const BUFFERS: u64 = 0x30_0000;

impl Random {
    fn page(&mut self, area: u64) -> u32 {
        (area + self.below(256) * 4096) as u32
    }

    /// A command that makes sense, except that one in four has a wrong field.
    fn command(&mut self, admin: bool) -> [u32; 16] {
        let queue = 1 + self.below(4) as u32;
        let size = 1 + self.below(63) as u32;
        let mut command = if admin {
            match self.below(8) {
                0 | 1 => Driver::command(
                    0x05,
                    0,
                    self.page(QUEUES).into(),
                    &[(10, size << 16 | queue), (11, queue << 16 | 3)],
                ),
                2..=4 => Driver::command(
                    0x01,
                    0,
                    self.page(QUEUES).into(),
                    &[(10, size << 16 | queue), (11, queue << 16 | 1)],
                ),
                5 => Driver::command(self.below(2) as u32 * 4, 0, 0, &[(10, queue)]),
                6 => {
                    let what = self.below(4) as u32;
                    Driver::command(0x06, 1, self.page(BUFFERS).into(), &[(10, what)])
                }
                _ => Driver::command(self.below(16) as u32, 1, self.page(BUFFERS).into(), &[]),
            }
        } else {
            let blocks = if self.below(2) == 0 {
                self.below(16)
            } else {
                self.below(2048)
            };
            Driver::command(
                self.below(3) as u32,
                1,
                self.page(BUFFERS).into(),
                &[
                    (8, self.page(LISTS)),
                    (10, self.below(10_000) as u32),
                    (12, blocks as u32),
                ],
            )
        };
        if self.below(4) == 0 {
            let value = if self.below(2) == 0 {
                self.next()
            } else {
                self.below(5000)
            };
            command[self.below(16) as usize] = value as u32;
        }
        command
    }
}

#[test]
fn survives_nonsense() {
    std::thread::scope(|scope| {
        for seed in 1..=8 {
            scope.spawn(move || nonsense(seed));
        }
    });
}

/// Accepts everything and counts how often it was used.
struct CountingDisk(Arc<AtomicU64>);
impl Disk for CountingDisk {
    fn len(&self) -> u64 {
        DISK
    }
    fn read_at(&self, offset: u64, data: &mut [u8]) -> std::io::Result<()> {
        self.write_at(offset, data)
    }
    fn write_at(&self, offset: u64, data: &[u8]) -> std::io::Result<()> {
        assert!(offset + data.len() as u64 <= DISK);
        self.0.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
    fn flush(&self) -> std::io::Result<()> {
        Ok(())
    }
}

fn nonsense(seed: u64) {
    let mut random = Random(seed);
    let accesses = Arc::new(AtomicU64::new(0));
    let memory = GuestMemoryMmap::from_ranges(&[(GuestAddress(0), MEMORY)]).unwrap();
    let memory = Arc::new(memory);
    let disk = Box::new(CountingDisk(accesses.clone()));
    let nvme = Nvme::new(memory.clone(), disk, [7; 16], Arc::new(NoInterrupts)).unwrap();
    for round in 0..50 {
        let fill = |at: u64, words: &mut dyn Iterator<Item = u32>| {
            let bytes: Vec<u8> = words.flat_map(u32::to_le_bytes).collect();
            memory.write_slice(&bytes, GuestAddress(at)).unwrap();
        };
        let mut commands =
            |count, admin| -> Vec<u32> { (0..count).flat_map(|_| random.command(admin)).collect() };
        fill(ADMIN_SQ, &mut commands(16, true).into_iter());
        fill(QUEUES, &mut commands(256 * 64, false).into_iter());
        let mut entries = (0..256 * 512).flat_map(|_| match random.below(5000) {
            0 => [random.next() as u32, random.next() as u32],
            _ => [random.page(BUFFERS), 0],
        });
        if round % 10 == 0 {
            fill(LISTS, &mut entries);
        }
        fill(ADMIN_CQ, &mut std::iter::repeat_n(0, 1024));
        enable(&nvme);
        for tail in 1..16 {
            write(&nvme, 0x1000, tail);
            // Otherwise the reset would come before most of this happens.
            std::thread::sleep(Duration::from_micros(50));
            for _ in 0..4 {
                let doorbell = 0x1008 + random.below(8) * 4;
                write(&nvme, doorbell, random.below(64) as u32);
            }
            if random.below(20) == 0 {
                let offset = if random.below(2) == 0 { 0x40 } else { 0x2000 };
                let offset = random.below(offset);
                let (mut data, len) = (random.next().to_le_bytes(), 1 << random.below(4));
                nvme.write(offset, &data[..len]);
                nvme.read(offset, &mut data[..len]);
            }
        }
        write(&nvme, 0x14, 0);
        wait_for("a reset", || read(&nvme, 0x1c) & 1 == 0);
    }
    // A reset always brings it back, and the test did reach the disk.
    enable(&nvme);
    let accesses = accesses.load(Ordering::Relaxed);
    assert!(accesses > 100, "only {accesses} disk accesses");
}

#[test]
fn disks_do_not_grow() {
    let file = tempfile::tempfile().unwrap();
    file.set_len(1024).unwrap();
    let disk = RawDisk::new(file).unwrap();
    assert!(disk.write_at(512, &[1; 512]).is_ok());
    assert!(disk.write_at(513, &[1; 512]).is_err());
    assert!(disk.write_at(u64::MAX, &[1; 512]).is_err());
    assert!(disk.read_at(1024, &mut [0; 1]).is_err());
}
