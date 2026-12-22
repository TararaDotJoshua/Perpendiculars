//! One stream of sound: a list of buffers in the guest's memory that goes round and round.

use crate::value_of;
use std::time::Duration;
use vm_memory::{Bytes, GuestAddress, GuestMemoryMmap};

pub const RESET: u32 = 1;
pub const RUN: u32 = 1 << 1;
/// The bits of the control register that let the same bits of the status interrupt.
const INTERRUPTS: u8 = 0b1_1100;
const WRITABLE: u32 = 0x00ff_001f;

const BUFFER_DONE: u8 = 1 << 2;
const DESCRIPTOR_ERROR: u8 = 1 << 4;
const READY: u8 = 1 << 5;

/// How much later than the clock says a stream may read. A guest that is told when a buffer
/// is done fills it again until its turn comes, and this gives it that much more time for it.
/// Windows has only 10 ms otherwise, which is not always enough on a busy Mac.
const PATIENCE: Duration = Duration::from_millis(10);

/// How long a guest gets between its answer to an interrupt and the next one. Two that come close
/// together look like one to Windows, and then it fills one buffer too few.
const BREATH: Duration = Duration::from_millis(3);
/// How long to wait for an answer. Real hardware does not wait at all.
const LONGEST_WAIT: Duration = Duration::from_millis(100);
/// After a longer break, a stream goes on where it was, instead of catching up.
const LONGEST_STEP: Duration = Duration::from_millis(100);
/// How many empty buffers may follow each other.
const MOST_EMPTY: usize = 256;

/// One moment of sound, left and right.
pub type Frame = [f32; 2];

/// What the numbers in the buffers mean.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Format {
    /// Frames per second.
    pub rate: u32,
    channels: usize,
    /// Bytes for each number.
    size: usize,
}

impl Format {
    /// From the register of a stream. Nothing if it is something that the codec does not offer.
    pub fn new(register: u16) -> Option<Self> {
        const NOT_PLAIN: u16 = 1 << 15;
        let base = if register >> 14 & 1 != 0 {
            44_100
        } else {
            48_000
        };
        let multiple = u32::from(register >> 11 & 7) + 1;
        let divisor = u32::from(register >> 8 & 7) + 1;
        let size = match register >> 4 & 7 {
            1 => 2,
            // Numbers with fewer bits are at the upper end of 32.
            2..=4 => 4,
            _ => return None,
        };
        (register & NOT_PLAIN == 0 && multiple <= 4).then_some(Self {
            rate: base * multiple / divisor,
            channels: usize::from(register & 0xf) + 1,
            size,
        })
    }

    fn frame_size(self) -> usize {
        self.channels * self.size
    }

    /// Adds what is in `bytes` to `frames`. Only two channels can be heard.
    fn decode(self, bytes: &[u8], frames: &mut Vec<Frame>) {
        let number = |bytes: &[u8]| match *bytes {
            [a, b] => f32::from(i16::from_le_bytes([a, b])) / 32_768.0,
            [a, b, c, d] => i32::from_le_bytes([a, b, c, d]) as f32 / 2_147_483_648.0,
            _ => 0.0,
        };
        frames.extend(bytes.chunks_exact(self.frame_size()).map(|frame| {
            let left = number(&frame[..self.size]);
            let right = frame.get(self.size..2 * self.size).map_or(left, number);
            [left, right]
        }));
    }
}

struct Buffer {
    address: u64,
    len: u32,
    interrupts: bool,
}

#[derive(Default)]
pub struct Stream {
    pub control: u32,
    pub status: u8,
    /// How far it is in the round, in bytes.
    pub position: u32,
    /// The length of a round.
    pub length: u32,
    pub last_buffer: u16,
    pub format: u16,
    pub list: u64,
    /// The buffer that is being read, and how much of it was.
    buffer: u16,
    done: u32,
    /// Until when the clock was heard, and the part of a frame that was left then.
    until: Duration,
    part: f64,
    /// Bytes that should have been read by the clock.
    owed: usize,
    /// What was read, but not played.
    bytes: Vec<u8>,
    /// When the last interrupt came, and when the guest answered it.
    interrupted: Duration,
    answered: Duration,
    /// Whether the guest took too long to answer, so that nobody waits for it any more.
    is_ignored: bool,
    /// Bytes since the last interrupt, and between the two before.
    since: usize,
    period: usize,
}

impl Stream {
    pub fn is_running(&self) -> bool {
        self.control & RUN != 0
    }

    pub fn interrupts(&self) -> bool {
        self.status & self.control as u8 & INTERRUPTS != 0
    }

    /// The number by which the codec knows it.
    pub fn number(&self) -> u8 {
        (self.control >> 20 & 0xf) as u8
    }

    pub fn set_control(&mut self, value: u32, now: Duration) {
        if value & RESET != 0 {
            *self = Self {
                control: RESET,
                ..Self::default()
            };
            return;
        }
        let ran = self.is_running();
        self.control = value & WRITABLE;
        if self.is_running() && !ran {
            self.until = now;
            self.part = 0.0;
            self.owed = 0;
            self.bytes.clear();
            self.is_ignored = false;
            self.since = 0;
            self.period = 0;
            self.status |= READY;
        } else if !self.is_running() {
            self.status &= !READY;
        }
    }

    pub fn clear_status(&mut self, bits: u8, now: Duration) {
        if self.status & bits & BUFFER_DONE != 0 {
            self.answered = now;
            self.is_ignored = false;
        }
        self.status &= !(bits & INTERRUPTS);
    }

    /// Leaves out the time until `now`.
    pub fn skip(&mut self, now: Duration) {
        self.until = now;
    }

    /// Lets time pass until `now`, and adds what is to be heard in it to `frames`.
    pub fn advance(&mut self, memory: &GuestMemoryMmap, now: Duration, frames: &mut Vec<Frame>) {
        if !self.is_running() {
            return;
        }
        let passed = now.saturating_sub(self.until).min(LONGEST_STEP);
        self.until = now;
        let Some(format) = Format::new(self.format) else {
            return;
        };
        let due = self.part + passed.as_secs_f64() * f64::from(format.rate);
        self.part = due.fract();
        self.owed += due as usize * format.frame_size();
        let most = (PATIENCE + LONGEST_WAIT).as_secs_f64() * f64::from(format.rate);
        self.owed = self.owed.min(most as usize * format.frame_size());
        // Without interrupts, the guest goes by the position alone, and that should be smooth.
        let patience = if self.to_interrupt(memory).is_some() {
            (PATIENCE.as_secs_f64() * f64::from(format.rate)) as usize * format.frame_size()
        } else {
            0
        };
        if self.catch_up(memory, patience).is_none() {
            self.control &= !RUN;
            self.status = self.status & !READY | DESCRIPTOR_ERROR;
        }
        // Some was read early, but it is played as evenly as time passes.
        let early = patience.saturating_sub(self.owed);
        let ready = self.bytes.len().saturating_sub(early);
        let ready = ready - ready % format.frame_size();
        format.decode(&self.bytes[..ready], frames);
        self.bytes.drain(..ready);
    }

    /// What was read and not played yet, for the end.
    pub fn rest(&mut self, frames: &mut Vec<Frame>) {
        if let Some(format) = Format::new(self.format) {
            format.decode(&self.bytes, frames);
        }
        self.bytes.clear();
    }

    /// Reads as late as possible: when the guest is about to hear that a buffer is done, or when
    /// more than `patience` is owed.
    fn catch_up(&mut self, memory: &GuestMemoryMmap, patience: usize) -> Option<()> {
        let mut bytes = std::mem::take(&mut self.bytes);
        let mut result = Some(());
        while result.is_some() {
            let count = match self.to_interrupt(memory) {
                Some(count) if count <= self.owed => {
                    if self.wait() > Duration::ZERO {
                        break;
                    }
                    self.is_ignored = self.interrupted_in_vain();
                    count
                }
                _ if self.owed > patience => self.owed - patience,
                _ => break,
            };
            self.owed -= count;
            result = self.read(memory, count, &mut bytes);
        }
        self.bytes = bytes;
        result
    }

    fn interrupted_in_vain(&self) -> bool {
        self.status & self.control as u8 & BUFFER_DONE != 0
    }

    /// How long the next interrupt still has to wait for the guest, at least.
    fn wait(&self) -> Duration {
        if self.control as u8 & BUFFER_DONE == 0 || self.is_ignored || self.period == 0 {
            return Duration::ZERO;
        }
        if self.interrupted_in_vain() {
            return (self.interrupted + LONGEST_WAIT).saturating_sub(self.until);
        }
        let half = Format::new(self.format).map_or(Duration::ZERO, |format| {
            let frames = self.period / format.frame_size() / 2;
            Duration::from_secs_f64(frames as f64 / f64::from(format.rate))
        });
        (self.answered + BREATH.min(half)).saturating_sub(self.until)
    }

    /// How many bytes there are until the end of a buffer that interrupts.
    fn to_interrupt(&self, memory: &GuestMemoryMmap) -> Option<usize> {
        let mut count = 0;
        let (mut place, mut done) = (self.buffer, self.done);
        for _ in 0..=self.last_buffer {
            let buffer = self.buffer_at(memory, place)?;
            count += buffer.len.saturating_sub(done) as usize;
            if buffer.interrupts && count > 0 {
                return Some(count);
            }
            place = self.after(place);
            done = 0;
        }
        None
    }

    /// Returns nothing if the guest's list makes no sense.
    fn read(
        &mut self,
        memory: &GuestMemoryMmap,
        mut due: usize,
        bytes: &mut Vec<u8>,
    ) -> Option<()> {
        let mut empty = 0;
        while due > 0 {
            let buffer = self.buffer_at(memory, self.buffer)?;
            let left = buffer.len.saturating_sub(self.done);
            if left == 0 {
                empty += 1;
                if empty > MOST_EMPTY {
                    return None;
                }
                self.finish(&buffer);
                continue;
            }
            empty = 0;
            let to_end = self.length.checked_sub(self.position).filter(|&n| n > 0)?;
            let count = left.min(to_end).min(u32::try_from(due).unwrap_or(u32::MAX));
            let from = buffer.address.checked_add(self.done.into())?;
            let at = bytes.len();
            bytes.resize(at + count as usize, 0);
            memory
                .read_slice(&mut bytes[at..], GuestAddress(from))
                .ok()?;
            due -= count as usize;
            self.done += count;
            self.since += count as usize;
            self.position += count;
            if self.position == self.length {
                self.position = 0;
            }
            if self.done == buffer.len {
                self.finish(&buffer);
            }
        }
        Some(())
    }

    fn buffer_at(&self, memory: &GuestMemoryMmap, place: u16) -> Option<Buffer> {
        let at = self.list.checked_add(u64::from(place) * 16)?;
        let mut entry = [0; 16];
        memory.read_slice(&mut entry, GuestAddress(at)).ok()?;
        Some(Buffer {
            address: value_of(&entry[..8]),
            len: value_of(&entry[8..12]) as u32,
            interrupts: entry[12] & 1 != 0,
        })
    }

    fn after(&self, place: u16) -> u16 {
        if place >= self.last_buffer {
            0
        } else {
            place + 1
        }
    }

    fn finish(&mut self, buffer: &Buffer) {
        self.done = 0;
        self.buffer = self.after(self.buffer);
        if buffer.interrupts {
            if self.status & BUFFER_DONE == 0 {
                self.interrupted = self.until;
            }
            self.status |= BUFFER_DONE;
            self.period = std::mem::take(&mut self.since);
        }
    }

    /// How long until the guest has to hear that a buffer is done.
    pub fn next_event(&self, memory: &GuestMemoryMmap) -> Option<Duration> {
        if !self.is_running() {
            return None;
        }
        let format = Format::new(self.format)?;
        let left = self.to_interrupt(memory)?.saturating_sub(self.owed);
        let frames = left as f64 / format.frame_size() as f64 - self.part;
        let due = Duration::from_secs_f64(frames.max(0.0) / f64::from(format.rate));
        Some(due.max(self.wait()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn knows_formats() {
        let format = |register| Format::new(register).map(|f| (f.rate, f.channels, f.size));
        assert_eq!(format(0x0011), Some((48_000, 2, 2)));
        assert_eq!(format(0x4011), Some((44_100, 2, 2)));
        assert_eq!(format(0x1831), Some((192_000, 2, 4)));
        assert_eq!(format(0x0847), Some((96_000, 8, 4)));
        for wrong in [0x8011, 0x0001, 0x2011, 0x0051] {
            assert_eq!(format(wrong), None, "{wrong:#x}");
        }
        for register in 0..=u16::MAX {
            if let Some(format) = Format::new(register) {
                assert!(format.rate >= 5_000);
            }
        }
    }

    #[test]
    fn understands_numbers() {
        let decode = |register, bytes: &[u8]| {
            let mut frames = Vec::new();
            Format::new(register).unwrap().decode(bytes, &mut frames);
            frames
        };
        assert_eq!(decode(0x11, &[0, 0x40, 0, 0x80, 1]), [[0.5, -1.0]]);
        let bytes = [0, 0, 0, 0xc0, 0, 0, 0, 0x20];
        assert_eq!(decode(0x41, &bytes), [[-0.5, 0.25]]);
        assert_eq!(decode(0x10, &[0, 0x40]), [[0.5, 0.5]]);
    }

    const LIST: u64 = 0x1000;
    const SOUND: u64 = 0x2000;
    const HALF: u32 = 1920;

    /// A stream with two buffers of 10 ms each, whose frames count up.
    fn two_halves(interrupts: bool) -> (GuestMemoryMmap, Stream) {
        let memory = GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 1 << 16)]).unwrap();
        for half in 0..2_u32 {
            let entry = LIST + 16 * u64::from(half);
            let address = SOUND + u64::from(half * HALF);
            memory.write_obj(address, GuestAddress(entry)).unwrap();
            let rest = u64::from(HALF) | u64::from(interrupts) << 32;
            memory.write_obj(rest, GuestAddress(entry + 8)).unwrap();
            fill(&memory, half);
        }
        let mut stream = Stream {
            length: 2 * HALF,
            last_buffer: 1,
            format: 0x11,
            list: LIST,
            ..Stream::default()
        };
        stream.set_control(RUN | u32::from(BUFFER_DONE), Duration::ZERO);
        (memory, stream)
    }

    /// Writes the 10 ms with this number into the half where they belong.
    fn fill(memory: &GuestMemoryMmap, number: u32) {
        let start = SOUND + u64::from(number % 2 * HALF);
        for i in 0..HALF / 4 {
            let value = (number * HALF / 4 + i) as i16;
            let place = GuestAddress(start + 4 * u64::from(i));
            memory.write_obj([value; 2], place).unwrap();
        }
    }

    #[test]
    fn a_guest_may_be_late() {
        let (memory, mut stream) = two_halves(true);
        let mut late = Vec::new();
        let mut heard: Vec<Frame> = Vec::new();
        let mut next = 2;
        for ms in 1..=1000_u64 {
            late.retain(|&(due, number)| {
                if due == ms {
                    fill(&memory, number);
                }
                due != ms
            });
            let before = heard.len();
            stream.advance(&memory, Duration::from_millis(ms), &mut heard);
            // It comes evenly, only later.
            let expected = if ms <= 10 { 0 } else { 48 };
            assert!(heard.len().abs_diff(before + expected) <= 1, "{ms}");
            assert_eq!(stream.interrupts(), ms % 10 == 0, "{ms}");
            if stream.interrupts() {
                assert_eq!(stream.position, (ms / 10 % 2) as u32 * HALF);
                stream.clear_status(BUFFER_DONE, Duration::from_millis(ms));
                late.push((ms + 19, next));
                next += 1;
            }
        }
        stream.rest(&mut heard);
        assert_eq!(heard.len(), 48_000);
        for (i, frame) in heard.iter().enumerate() {
            assert_eq!(*frame, [f32::from(i as i16) / 32_768.0; 2], "{i}");
        }
    }

    /// Like Windows, whose threads sometimes have to wait for a processor: it answers late, only
    /// then does it fill a buffer, and it takes two interrupts in one go for one.
    #[test]
    fn the_card_waits_for_the_guest() {
        let (memory, mut stream) = two_halves(true);
        let mut heard: Vec<Frame> = Vec::new();
        let (mut answer, mut fills) = (None, Vec::new());
        let (mut next, mut random, mut most_behind) = (2, 1_u32, 0);
        for ms in 1..=20_000_u64 {
            let now = Duration::from_millis(ms);
            fills.retain(|&(due, number)| {
                if due == ms {
                    fill(&memory, number);
                }
                due != ms
            });
            if answer == Some(ms) {
                stream.advance(&memory, now, &mut heard);
                stream.clear_status(BUFFER_DONE, now);
                fills.push((ms + 2, next));
                next += 1;
                answer = None;
            }
            stream.advance(&memory, now, &mut heard);
            if stream.interrupts() && answer.is_none() {
                random = random.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                let late = match random >> 16 & 63 {
                    0 => 30,
                    1..=4 => 13,
                    _ => 1,
                };
                answer = Some(ms + late);
            }
            most_behind = most_behind.max(ms * 48 - heard.len() as u64);
        }
        // Everything comes, once and in order, and never more than two late answers behind.
        for (i, frame) in heard.iter().enumerate() {
            assert_eq!(*frame, [f32::from(i as i16) / 32_768.0; 2], "{i}");
        }
        assert!((40 * 48..=60 * 48).contains(&most_behind), "{most_behind}");
        assert!(heard.len() >= (20_000 - 60) * 48);
    }

    #[test]
    fn a_guest_that_never_answers_still_plays() {
        let (memory, mut stream) = two_halves(true);
        let mut heard = Vec::new();
        for ms in 1..=1000 {
            stream.advance(&memory, Duration::from_millis(ms), &mut heard);
        }
        assert!(heard.len() >= (1000 - 120) * 48, "{}", heard.len());
    }

    #[test]
    fn a_guest_without_interrupts_sees_a_smooth_position() {
        let (memory, mut stream) = two_halves(false);
        let mut heard = Vec::new();
        for ms in 1..=40_u32 {
            stream.advance(&memory, Duration::from_millis(ms.into()), &mut heard);
            assert!((ms * 48).abs_diff(heard.len() as u32) <= 1);
            assert_eq!(stream.position, heard.len() as u32 * 4 % (2 * HALF));
        }
    }
}
