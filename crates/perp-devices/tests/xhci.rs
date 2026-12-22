//! Drives the USB controller the way an operating system would, and the way an attacker would.

use perp_devices::Interrupts;
use perp_devices::disk::RawDisk;
use perp_devices::pci::PciDevice;
use perp_devices::usb::{UsbDevice, cdrom::CdRom, hid::Hid};
use perp_devices::xhci::Xhci;
use std::sync::Arc;
use std::time::{Duration, Instant};
use vm_memory::{Bytes, GuestAddress, GuestMemoryMmap};

const MEMORY: usize = 4 << 20;
const CONTEXTS: u64 = 0x1000;
const COMMANDS: u64 = 0x2000;
const EVENTS: u64 = 0x3000;
const EVENT_TABLE: u64 = 0x4000;
const INPUT: u64 = 0x5000;
const OUTPUT: u64 = 0x6000;
const CONTROL: u64 = 0x7000;
const REPORTS: u64 = 0x8000;
const DATA: u64 = 0x10000;
/// A small event ring, so that tests go around it.
const EVENT_COUNT: u64 = 16;

struct NoInterrupts;
impl Interrupts for NoInterrupts {
    fn set_line(&self, _: u32, _: bool) {}
    fn send_message(&self, _: u64, _: u32) {}
}

fn new_controller() -> (Arc<GuestMemoryMmap>, Xhci) {
    let memory = GuestMemoryMmap::from_ranges(&[(GuestAddress(0), MEMORY)]).unwrap();
    let memory = Arc::new(memory);
    let disc = tempfile::tempfile().unwrap();
    disc.set_len(1 << 20).unwrap();
    let devices: Vec<Box<dyn UsbDevice>> = vec![
        Box::new(Hid::keyboard()),
        Box::new(Hid::pointer()),
        Box::new(CdRom::new(Box::new(RawDisk::new(disc).unwrap()))),
    ];
    let xhci = Xhci::new(memory.clone(), devices, Arc::new(NoInterrupts)).unwrap();
    (memory, xhci)
}

fn write(xhci: &Xhci, offset: u64, value: u32) {
    xhci.write(offset, &value.to_le_bytes());
}

fn read(xhci: &Xhci, offset: u64) -> u32 {
    let mut data = [0; 4];
    xhci.read(offset, &mut data);
    u32::from_le_bytes(data)
}

fn start(memory: &GuestMemoryMmap, xhci: &Xhci) {
    write(xhci, 0x40, 2);
    memory.write_obj(EVENTS, GuestAddress(EVENT_TABLE)).unwrap();
    memory
        .write_obj(EVENT_COUNT, GuestAddress(EVENT_TABLE + 8))
        .unwrap();
    memory
        .write_obj(OUTPUT, GuestAddress(CONTEXTS + 8))
        .unwrap();
    memory
        .write_obj(OUTPUT + 0x400, GuestAddress(CONTEXTS + 16))
        .unwrap();
    write(xhci, 0x78, 8);
    xhci.write(0x70, &CONTEXTS.to_le_bytes());
    xhci.write(0x58, &(COMMANDS | 1).to_le_bytes());
    write(xhci, 0x1028, 1);
    xhci.write(0x1038, &EVENTS.to_le_bytes());
    xhci.write(0x1030, &EVENT_TABLE.to_le_bytes());
    write(xhci, 0x40, 0b101);
}

struct Driver {
    memory: Arc<GuestMemoryMmap>,
    xhci: Xhci,
    commands: u64,
    control: u64,
    event: u64,
    cycle: bool,
}

type Trb = (u64, u32, u32);
const IOC: u32 = 1 << 5;

impl Driver {
    fn start() -> Self {
        let (memory, xhci) = new_controller();
        start(&memory, &xhci);
        Self {
            memory,
            xhci,
            commands: COMMANDS,
            control: CONTROL,
            event: 0,
            cycle: true,
        }
    }

    fn put(&self, at: u64, (parameter, status, control): Trb) {
        self.memory.write_obj(parameter, GuestAddress(at)).unwrap();
        self.memory.write_obj(status, GuestAddress(at + 8)).unwrap();
        self.memory
            .write_obj(control | 1, GuestAddress(at + 12))
            .unwrap();
    }

    /// The next event: kind, completion code, length, and the entry it is about.
    fn event(&mut self) -> (u32, u32, u32, u64) {
        let at = EVENTS + self.event * 16;
        let start = Instant::now();
        let control = loop {
            let control: u32 = self.memory.read_obj(GuestAddress(at + 12)).unwrap();
            if (control & 1 == 1) == self.cycle {
                break control;
            }
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "timed out waiting for an event"
            );
            std::thread::yield_now();
        };
        let parameter: u64 = self.memory.read_obj(GuestAddress(at)).unwrap();
        let status: u32 = self.memory.read_obj(GuestAddress(at + 8)).unwrap();
        self.event = (self.event + 1) % EVENT_COUNT;
        self.cycle ^= self.event == 0;
        self.xhci
            .write(0x1038, &((EVENTS + self.event * 16) | 8).to_le_bytes());
        (
            control >> 10 & 0x3f,
            status >> 24,
            status & 0xff_ffff,
            parameter,
        )
    }

    fn command(&mut self, kind: u32, parameter: u64, control: u32) -> u32 {
        let at = self.commands;
        self.put(at, (parameter, 0, kind << 10 | control));
        self.commands += 16;
        write(&self.xhci, 0x2000, 0);
        let (event, code, _, about) = self.event();
        assert_eq!((event, about), (33, at));
        code
    }

    fn words(&self, at: u64, words: &[u32]) {
        for (i, word) in words.iter().enumerate() {
            self.memory
                .write_obj(*word, GuestAddress(at + 4 * i as u64))
                .unwrap();
        }
    }

    /// Resets a port, counted from 1, and gives the device on it the next slot.
    fn address(&mut self, port: u32, slot: u32) {
        let register = 0x430 + u64::from(port) * 16;
        write(&self.xhci, register, 1 << 9 | 1 << 4);
        assert_eq!(self.event(), (34, 1, 0, u64::from(port) << 24));
        assert_eq!(read(&self.xhci, register) & 0b11, 0b11);
        assert_eq!(self.command(9, 0, 0), 1);
        self.words(INPUT, &[0, 0b11]);
        self.words(INPUT + 32, &[1 << 27 | 3 << 20, port << 16]);
        self.words(INPUT + 64, &[0, 64 << 16 | 4 << 3, CONTROL as u32 | 1, 0]);
        assert_eq!(self.command(11, INPUT, slot << 24), 1);
    }

    fn control(&mut self, setup: [u8; 8], data: &[Trb]) {
        self.put(
            self.control,
            (u64::from_le_bytes(setup), 8, 2 << 10 | 1 << 6),
        );
        self.control += 16;
        for trb in data {
            self.put(self.control, *trb);
            self.control += 16;
        }
        self.put(self.control, (0, 0, 4 << 10 | IOC));
        self.control += 16;
        write(&self.xhci, 0x2004, 1);
    }

    fn state(&self, endpoint: u64) -> u32 {
        self.memory
            .read_obj::<u32>(GuestAddress(OUTPUT + endpoint * 32))
            .unwrap()
            & 7
    }
}

#[test]
fn finds_the_keyboard_and_gets_its_keys() {
    let mut driver = Driver::start();
    driver.address(1, 1);
    // The device descriptor, split over two buffers and with more room than needed.
    let chain = 1 << 4;
    let data = [
        (DATA, 8, 3 << 10 | 1 << 16 | chain),
        (DATA + 0x100, 100, 1 << 10 | 1 << 2),
    ];
    driver.control([0x80, 6, 0, 1, 0, 0, 64, 0], &data);
    assert_eq!(
        driver.event(),
        (32, 13, 90, CONTROL + 32),
        "short by 90 bytes"
    );
    assert_eq!(driver.event(), (32, 1, 0, CONTROL + 48));
    let mut start = [0; 8];
    driver
        .memory
        .read_slice(&mut start, GuestAddress(DATA))
        .unwrap();
    assert_eq!(start, [18, 1, 0, 2, 0, 0, 0, 64]);
    assert_eq!(
        driver
            .memory
            .read_obj::<u16>(GuestAddress(DATA + 0x100))
            .unwrap(),
        0x1209
    );

    // Set the configuration, and start the interrupt endpoint.
    driver.control([0, 9, 1, 0, 0, 0, 0, 0], &[]);
    assert_eq!(driver.event().1, 1);
    driver.words(INPUT, &[0, 1 << 3 | 1]);
    driver.words(INPUT + 32, &[3 << 27]);
    driver.words(
        INPUT + 32 * 4,
        &[0, 8 << 16 | 7 << 3, REPORTS as u32 | 1, 0],
    );
    assert_eq!(driver.command(12, INPUT, 1 << 24), 1);
    // Three requests, and the ring starts over with the other cycle bit after the second.
    driver.put(REPORTS, (DATA, 8, 1 << 10 | IOC));
    driver.put(REPORTS + 16, (DATA + 8, 8, 1 << 10 | IOC));
    driver.put(REPORTS + 32, (REPORTS, 0, 6 << 10 | 1 << 1));
    write(&driver.xhci, 0x2004, 3);
    driver.xhci.input(0, &[0, 0, 4, 0, 0, 0, 0, 0]);
    assert_eq!(driver.event(), (32, 1, 0, REPORTS));
    driver.xhci.input(0, &[0; 8]);
    assert_eq!(driver.event(), (32, 1, 0, REPORTS + 16));
    assert_eq!(
        driver
            .memory
            .read_obj::<u8>(GuestAddress(DATA + 2))
            .unwrap(),
        4
    );
    driver.words(REPORTS, &[DATA as u32, 0, 8, 1 << 10 | IOC]);
    write(&driver.xhci, 0x2004, 3);
    driver.xhci.input(0, &[2, 0, 5, 0, 0, 0, 0, 0]);
    assert_eq!(driver.event(), (32, 1, 0, REPORTS));

    // Stopping ends a request that waits for a key.
    driver
        .memory
        .write_obj(1u32 << 10, GuestAddress(REPORTS + 16 + 12))
        .unwrap();
    write(&driver.xhci, 0x2004, 3);
    std::thread::sleep(Duration::from_millis(50));
    driver.put(driver.commands, (0, 0, 15 << 10 | 3 << 16 | 1 << 24));
    driver.commands += 16;
    write(&driver.xhci, 0x2000, 0);
    assert_eq!(driver.event(), (32, 26, 8, REPORTS + 16));
    assert_eq!(driver.event().1, 1);
    assert_eq!(driver.state(3), 3);
}

#[test]
fn recovers_from_a_refused_request() {
    let mut driver = Driver::start();
    driver.address(1, 1);
    let data = [(DATA, 8, 3 << 10 | 1 << 16)];
    driver.control([0x80, 6, 0, 99, 0, 0, 8, 0], &data);
    assert_eq!(driver.event(), (32, 6, 8, CONTROL + 16));
    assert_eq!(driver.state(1), 2);
    let target = 1 << 24 | 1 << 16;
    assert_eq!(
        driver.command(16, driver.control | 1, target),
        19,
        "still halted"
    );
    assert_eq!(driver.command(14, 0, target), 1);
    assert_eq!(driver.command(16, driver.control | 1, target), 1);
    driver.control([0, 9, 1, 0, 0, 0, 0, 0], &[]);
    assert_eq!(driver.event().1, 1);
    // Going around the event ring many times loses nothing.
    for _ in 0..100 {
        assert_eq!(driver.command(23, 0, 0), 1);
    }
}

#[test]
fn refuses_bad_commands() {
    let mut driver = Driver::start();
    assert_eq!(driver.command(11, INPUT, 1 << 24), 11, "slot not enabled");
    assert_eq!(driver.command(9, 0, 0), 1);
    driver.words(INPUT, &[0, 0b11]);
    driver.words(INPUT + 32, &[1 << 27, 1 << 16]);
    assert_eq!(driver.command(11, INPUT, 1 << 24), 5, "port not reset");
    assert_eq!(
        driver.command(11, MEMORY as u64, 1 << 24),
        17,
        "outside memory"
    );
    assert_eq!(driver.command(12, INPUT, 1 << 24), 19, "no address yet");
    assert_eq!(
        driver.command(15, 0, 1 << 24 | 5 << 16),
        12,
        "no such endpoint"
    );
    assert_eq!(driver.command(40, 0, 0), 5);
    for _ in 1..8 {
        assert_eq!(driver.command(9, 0, 0), 1);
    }
    assert_eq!(driver.command(9, 0, 0), 9, "no slots left");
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

#[test]
fn survives_nonsense() {
    std::thread::scope(|scope| {
        for seed in 1..=8 {
            scope.spawn(move || nonsense(seed));
        }
    });
}

/// Starts from a working setup and then changes things at random.
fn nonsense(seed: u64) {
    let mut random = Random(seed);
    for _ in 0..40 {
        let mut driver = Driver::start();
        driver.address(1, 1);
        driver.control([0, 9, 1, 0, 0, 0, 0, 0], &[]);
        assert_eq!(driver.event().1, 1);
        // The DVD drive, with all kinds of endpoints for both devices.
        driver.address(3, 2);
        driver.words(INPUT, &[0, 0b111100]);
        for endpoint in 2..6u32 {
            let kind = [2, 7, 2, 6][endpoint as usize - 2];
            let ring = REPORTS as u32 + (endpoint - 2) * 0x100;
            let at = INPUT + 32 * u64::from(endpoint + 1);
            driver.words(at, &[0, 512 << 16 | kind << 3, ring | 1, 0]);
        }
        for slot in 1..3 {
            assert_eq!(driver.command(12, INPUT, slot << 24), 1);
        }
        // A valid command for the drive: read 4 sectors.
        let mut block = b"USBCtag!".to_vec();
        block.extend([0, 0x20, 0, 0, 0x80, 0, 10, 0x28, 0, 0, 0, 0, 1, 0, 0, 4]);
        block.resize(31, 0);
        driver
            .memory
            .write_slice(&block, GuestAddress(DATA))
            .unwrap();
        for _ in 0..400 {
            let area = [
                CONTEXTS,
                COMMANDS,
                INPUT,
                OUTPUT,
                CONTROL,
                REPORTS,
                EVENT_TABLE,
            ];
            let at = area[random.below(7) as usize] + random.below(64) * 16;
            let value = match random.below(4) {
                0 => random.next(),
                1 => random.below(MEMORY as u64),
                2 => area[random.below(7) as usize] | random.below(2),
                _ => random.below(64),
            };
            let kinds = [
                1, 1, 2, 3, 4, 6, 7, 8, 9, 10, 11, 12, 12, 13, 14, 15, 16, 17, 23,
            ];
            let kind = kinds[random.below(19) as usize];
            let chain = if random.below(8) == 0 { 0x10 } else { 0 };
            let flags = random.below(512) as u32 & !0x10 | chain;
            let target = (random.below(3) << 24 | random.below(6) << 16) as u32;
            let most = if random.below(4) == 0 { 1 << 17 } else { 64 };
            let len = random.below(most) as u32;
            driver.put(at, (value, len, kind << 10 | flags | target));
            if random.below(3) == 0 {
                // The next command block for the drive, or room for its answer.
                let ring = REPORTS + 0x200 + random.below(2) * 0x100;
                let len = if ring == REPORTS + 0x200 {
                    31
                } else {
                    13 << random.below(8)
                };
                driver.put(ring + random.below(16) * 16, (DATA, len, 1 << 10 | IOC));
                write(&driver.xhci, 0x2008, 4 + random.below(2) as u32);
            }
            // Otherwise the worker would only see the last of these changes.
            std::thread::sleep(Duration::from_micros(10));
            if random.below(4) == 0 {
                driver.words(at, &[value as u32, random.next() as u32]);
            }
            match random.below(8) {
                0 => write(&driver.xhci, 0x2000, 0),
                1..=3 => {
                    let slot = random.below(3) * 4;
                    write(&driver.xhci, 0x2000 + slot, 1 + random.below(5) as u32);
                }
                4 => driver
                    .xhci
                    .input(random.below(9) as usize, &random.next().to_le_bytes()),
                // Pretend to have seen events, so that the ring does not stay full.
                5 => {
                    let seen = (EVENTS + random.below(EVENT_COUNT) * 16) | 8;
                    driver.xhci.write(0x1038, &seen.to_le_bytes());
                }
                6 => {
                    let offset = random.below(0x3000);
                    let (mut data, len) = (value.to_le_bytes(), 1 << random.below(4));
                    driver.xhci.read(offset, &mut data[..len]);
                    if random.below(20) == 0 {
                        driver.xhci.write(offset, &value.to_le_bytes()[..len]);
                    }
                }
                _ => {
                    let port = 0x440 + random.below(9) * 16;
                    write(&driver.xhci, port, 1 << 9 | random.below(32) as u32);
                }
            }
        }
        // A reset always brings it back.
        for at in [EVENTS, COMMANDS, CONTROL, INPUT, OUTPUT, REPORTS] {
            driver
                .memory
                .write_slice(&[0; 0x1000], GuestAddress(at))
                .unwrap();
        }
        start(&driver.memory, &driver.xhci);
        (driver.event, driver.cycle) = (0, true);
        (driver.commands, driver.control) = (COMMANDS, CONTROL);
        driver.address(1, 1);
    }
}
