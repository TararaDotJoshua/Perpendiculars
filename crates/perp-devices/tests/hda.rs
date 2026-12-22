//! Drives the sound card the way an operating system would, and the way an attacker would.

use perp_devices::Interrupts;
use perp_devices::hda::{Frame, Hda, Speakers};
use perp_devices::pci::PciDevice;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use vm_memory::{Bytes, GuestAddress, GuestMemoryMmap};

const MEMORY: usize = 1 << 20;
const COMMANDS: u64 = 0x1000;
const ANSWERS: u64 = 0x2000;
const LIST: u64 = 0x3000;
const POSITIONS: u64 = 0x4000;
const SOUND: u64 = 0x1_0000;

/// The second stream, to have one that is not at the start of anything.
const STREAM: u64 = 0xa0;
const RUN: u32 = 0b110;
const NUMBER: u32 = 5 << 20;

#[derive(Default)]
struct Wire {
    level: AtomicBool,
    rises: AtomicU32,
}

impl Interrupts for Wire {
    fn set_line(&self, interrupt: u32, level: bool) {
        assert_eq!(interrupt, 35);
        assert_ne!(self.level.swap(level, Ordering::SeqCst), level);
        self.rises.fetch_add(level.into(), Ordering::SeqCst);
    }
    fn send_message(&self, _: u64, _: u32) {
        panic!("this card has no messages");
    }
}

#[derive(Default)]
struct Recorder {
    frames: Mutex<Vec<Frame>>,
    rate: AtomicU32,
    stops: AtomicU32,
}

impl Speakers for Recorder {
    fn play(&self, rate: u32, frames: &[Frame]) -> f64 {
        self.rate.store(rate, Ordering::SeqCst);
        self.frames.lock().unwrap().extend(frames);
        1.0
    }
    fn stop(&self) {
        self.stops.fetch_add(1, Ordering::SeqCst);
    }
}

struct Driver {
    memory: Arc<GuestMemoryMmap>,
    card: Hda,
    wire: Arc<Wire>,
    recorder: Arc<Recorder>,
    commands: u8,
}

impl Driver {
    fn new() -> Self {
        let memory = GuestMemoryMmap::from_ranges(&[(GuestAddress(0), MEMORY)]).unwrap();
        let memory = Arc::new(memory);
        let (wire, recorder) = (Arc::new(Wire::default()), Arc::new(Recorder::default()));
        let card = Hda::new(memory.clone(), recorder.clone(), 35, wire.clone()).unwrap();
        Self {
            memory,
            card,
            wire,
            recorder,
            commands: 0,
        }
    }

    fn read(&self, offset: u64) -> u32 {
        let mut data = [0; 4];
        self.card.read(offset, &mut data);
        u32::from_le_bytes(data)
    }

    fn write(&self, offset: u64, value: u32) {
        self.card.write(offset, &value.to_le_bytes());
    }

    fn start(&self) {
        self.write(0x08, 1);
        assert_eq!(self.read(0x08), 1);
        assert_eq!(self.read(0x0c) >> 16, 1, "there is one codec");
        self.card.write(0x0e, &[1]);
        assert_eq!(self.read(0x0c), 0);
        self.write(0x40, COMMANDS as u32);
        self.write(0x50, ANSWERS as u32);
        self.card.write(0x4a, &[0, 0x80]);
        assert_eq!(self.read(0x48) >> 31, 1);
        self.card.write(0x4a, &[0, 0]);
        assert_eq!(self.read(0x48) >> 16, 0);
        self.card.write(0x5a, &[1, 0]);
        self.card.write(0x5c, &[0b11]);
        self.card.write(0x4c, &[0b10]);
        self.write(0x20, 1 << 31 | 1 << 30 | 0b11);
    }

    fn command(&mut self, command: u32) -> u32 {
        self.commands = self.commands.wrapping_add(1);
        let place = u64::from(self.commands);
        let at = GuestAddress(COMMANDS + place * 4);
        self.memory.write_obj(command, at).unwrap();
        self.card.write(0x48, &[self.commands, 0]);
        assert_eq!(self.read(0x58) as u8, self.commands);
        assert!(self.wire.level.load(Ordering::SeqCst));
        assert_eq!(self.read(0x24) >> 30, 0b11);
        self.card.write(0x5d, &[1]);
        assert!(!self.wire.level.load(Ordering::SeqCst));
        self.memory
            .read_obj(GuestAddress(ANSWERS + place * 8))
            .unwrap()
    }

    /// Fills buffers of these lengths with numbers that count up, and plays them.
    fn play(&mut self, format: u16, lengths: &[u32]) {
        self.command(0x0027_0650);
        let mut at = SOUND;
        for (i, &len) in lengths.iter().enumerate() {
            let entry = LIST + 16 * i as u64;
            self.memory.write_obj(at, GuestAddress(entry)).unwrap();
            let rest = u64::from(len) | 1 << 32;
            let place = GuestAddress(entry + 8);
            self.memory.write_obj(rest, place).unwrap();
            at += u64::from(len);
        }
        let total: u32 = lengths.iter().sum();
        for i in 0..total / 4 {
            let frame = i | i << 16;
            let place = GuestAddress(SOUND + 4 * u64::from(i));
            self.memory.write_obj(frame, place).unwrap();
        }
        self.write(STREAM, 1);
        assert_eq!(self.read(STREAM) & 1, 1);
        self.write(STREAM, 0);
        self.write(STREAM + 0x08, total);
        self.card
            .write(STREAM + 0x0c, &[lengths.len() as u8 - 1, 0]);
        self.card.write(STREAM + 0x12, &format.to_le_bytes());
        self.write(STREAM + 0x18, LIST as u32);
        self.write(STREAM + 0x1c, 0);
        self.write(0x70, POSITIONS as u32 | 1);
        self.write(STREAM, NUMBER | RUN);
    }

    fn recorded(&self) -> usize {
        self.recorder.frames.lock().unwrap().len()
    }
}

fn wait(what: &str, mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < Duration::from_secs(5), "{what}");
        std::thread::sleep(Duration::from_micros(200));
    }
}

#[test]
fn finds_the_codec() {
    let mut driver = Driver::new();
    driver.start();
    assert_eq!(driver.command(0x000f_0000), 0x1af4_0012);
    assert_eq!(driver.command(0x000f_0004), 0x1_0001);
    // The same without the rings.
    driver.write(0x60, 0x001f_0005);
    driver.card.write(0x68, &[0b11, 0]);
    assert_eq!(driver.read(0x68), 0b10);
    assert_eq!(driver.read(0x64), 1);
}

#[test]
fn plays_everything_once_and_in_order() {
    let mut driver = Driver::new();
    driver.start();
    let start = Instant::now();
    // 10 ms each, 40 ms for a round.
    driver.play(0x11, &[1920; 4]);
    let before = driver.wire.rises.load(Ordering::SeqCst);
    for i in 0..8 {
        wait("no interrupt", || driver.wire.level.load(Ordering::SeqCst));
        assert_eq!(driver.read(0x24) & 0b10, 0b10);
        let expected = (i + 1) % 4 * 1920;
        let position = driver.read(STREAM + 4);
        assert!(
            (expected..expected + 1900).contains(&position),
            "{position}"
        );
        assert_eq!(driver.read(0x2000 + STREAM + 4) / 1920, position / 1920);
        let place = GuestAddress(POSITIONS + 8);
        let stored: u32 = driver.memory.read_obj(place).unwrap();
        assert_eq!(stored / 1920, position / 1920);
        driver.card.write(STREAM + 3, &[0b100]);
        assert!(!driver.wire.level.load(Ordering::SeqCst));
    }
    let took = start.elapsed();
    assert!(took >= Duration::from_millis(79), "too fast: {took:?}");
    assert_eq!(driver.wire.rises.load(Ordering::SeqCst), before + 8);
    driver.write(STREAM, NUMBER);
    assert_eq!(driver.recorder.rate.load(Ordering::SeqCst), 48_000);
    let frames = driver.recorder.frames.lock().unwrap().clone();
    assert!(frames.len() >= 3840);
    for (i, frame) in frames.iter().enumerate() {
        let expected = (i % 1920) as f32 / 32_768.0;
        assert_eq!(*frame, [expected; 2], "{i}");
    }
    wait("still playing", || {
        driver.recorder.stops.load(Ordering::SeqCst) == 1
    });
}

#[test]
fn is_silent_during_a_pause() {
    let mut driver = Driver::new();
    driver.start();
    driver.play(0x4011, &[1764; 2]);
    wait("no sound", || driver.recorded() > 500);
    driver.card.pause();
    assert_eq!(driver.recorder.stops.load(Ordering::SeqCst), 1);
    let (count, position) = (driver.recorded(), driver.read(STREAM + 4));
    let clock = driver.read(0x30);
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(driver.recorded(), count);
    assert_eq!(driver.read(STREAM + 4), position);
    assert_eq!(driver.read(0x30), clock);
    driver.card.resume();
    wait("no sound", || driver.recorded() > count + 500);
    let frames = driver.recorder.frames.lock().unwrap();
    for (i, frame) in frames.iter().enumerate() {
        let expected = (i % 882) as f32 / 32_768.0;
        assert_eq!(*frame, [expected; 2], "{i}");
    }
}

#[test]
fn only_plays_what_the_codec_listens_to() {
    let mut driver = Driver::new();
    driver.start();
    // Only the answers of the codec interrupt.
    driver.write(0x20, 1 << 31 | 1 << 30);
    driver.play(0x11, &[1920; 2]);
    wait("no sound", || driver.recorded() > 0);
    driver.command(0x0027_0600);
    let count = driver.recorded();
    let position = driver.read(STREAM + 4);
    wait("stopped", || driver.read(STREAM + 4) != position);
    assert!(driver.recorded() <= count + 1);
    // Held streams wait.
    driver.command(0x0027_0650);
    driver.write(0x38, 0b10);
    let position = driver.read(STREAM + 4);
    std::thread::sleep(Duration::from_millis(5));
    assert_eq!(driver.read(STREAM + 4), position);
}

#[test]
fn survives_nonsense() {
    let mut random = 0x1234_5678_9abc_def1_u64;
    let mut next = move || {
        random ^= random << 13;
        random ^= random >> 7;
        random ^= random << 17;
        random
    };
    let mut driver = Driver::new();
    driver.start();
    for address in (0..MEMORY as u64).step_by(8) {
        // Many small numbers, so that some lists nearly make sense.
        let value = next() & next() & 0x000f_ffff_000f_ffff;
        let place = GuestAddress(address);
        driver.memory.write_obj(value, place).unwrap();
    }
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(2) {
        for _ in 0..1000 {
            let offset = match next() % 4 {
                0 => next() % 0x4000,
                1 => 0x80 + next() % 0x80,
                _ => next() % 0x100,
            };
            let len = [1, 2, 4, 8, 3, 7][next() as usize % 6];
            if next() % 3 == 0 {
                driver.card.read(offset, &mut [0; 8][..len]);
            } else if offset != 0x08 || next() % 64 == 0 {
                let value = next() & next();
                driver.card.write(offset, &value.to_le_bytes()[..len]);
            }
        }
        driver.write(0x08, 1);
        driver.write(STREAM, NUMBER | RUN);
    }
    // And it still works.
    driver.write(0x08, 0);
    driver.commands = 0;
    driver.write(0x0c, 0xffff_0000);
    driver.start();
    let count = driver.recorded();
    driver.play(0x11, &[1920; 2]);
    wait("no sound", || driver.recorded() > count);
}
