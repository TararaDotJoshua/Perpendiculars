//! A sound card that follows the High Definition Audio specification, revision 1.0a. Windows and
//! Linux have a driver for it. It only plays.
//!
//! The guest sets up the codec with commands that travel through two rings, and leaves the sound
//! in buffers. A thread takes it from there at the pace of the clock that all streams share.
//! Whoever plays it on the Mac says how fast that clock should run, because no two clocks agree.

mod codec;
mod stream;

use crate::pci::{Identity, Line, PciDevice};
use crate::{Interrupts, reply, value_of};
use codec::Codec;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
pub use stream::Frame;
use stream::{Format, Stream};
use vm_memory::{Bytes, GuestAddress, GuestMemoryMmap};

/// Where the sound goes.
pub trait Speakers: Send + Sync {
    /// Called once on the thread that is going to call [`play`](Self::play) most of the time.
    fn prepare(&self) {}
    /// Plays `frames` after everything before. Returns how fast more should come: 1 is normal.
    fn play(&self, rate: u32, frames: &[Frame]) -> f64;
    /// There is nothing more to play for now.
    fn stop(&self);
}

const REGION_SIZE: u64 = 0x4000;
const STREAMS: usize = 4;

const CAPABILITIES: u64 = 0x00;
const CONTROL: u64 = 0x08;
const WAKE: u64 = 0x0c;
const INTERRUPT_CONTROL: u64 = 0x20;
const INTERRUPT_STATUS: u64 = 0x24;
const WALL_CLOCK: u64 = 0x30;
const HOLD: u64 = 0x38;
const COMMANDS: u64 = 0x40;
const COMMANDS_HIGH: u64 = 0x44;
const COMMANDS_PLACE: u64 = 0x48;
const COMMANDS_CONTROL: u64 = 0x4c;
const ANSWERS: u64 = 0x50;
const ANSWERS_HIGH: u64 = 0x54;
const ANSWERS_PLACE: u64 = 0x58;
const ANSWERS_CONTROL: u64 = 0x5c;
const SINGLE_COMMAND: u64 = 0x60;
const SINGLE_ANSWER: u64 = 0x64;
const SINGLE_STATUS: u64 = 0x68;
const POSITIONS: u64 = 0x70;
const POSITIONS_HIGH: u64 = 0x74;
const STREAM: u64 = 0x80;
const STREAM_SIZE: u64 = 0x20;
/// Copies of the clock and the positions, for programs that may see nothing else.
const ALIAS: u64 = 0x2000;

const OUT_OF_RESET: u32 = 1;
const ALL_INTERRUPTS: u32 = 1 << 31;
const CONTROLLER_INTERRUPT: u32 = 1 << 30;
const RING_RUNS: u8 = 1 << 1;
const RING_INTERRUPTS: u8 = 1;
/// Both rings have 256 entries, and no other size.
const RING_SIZE: u32 = 0x42;
const POSITIONS_ENABLED: u32 = 1;

const WALL_CLOCK_RATE: f64 = 24_000_000.0;
/// How often the guest hears where a stream is, at least.
const TICK: Duration = Duration::from_millis(2);

/// The clock of the link to the codec, by which everything goes.
struct Clock {
    /// When it was read last, on the Mac's clock, and what it showed.
    read: Instant,
    shown: Duration,
    speed: f64,
    paused: bool,
}

impl Clock {
    fn new() -> Self {
        Self {
            read: Instant::now(),
            shown: Duration::ZERO,
            speed: 1.0,
            paused: false,
        }
    }

    fn now(&mut self) -> Duration {
        let now = Instant::now();
        if !self.paused {
            self.shown += (now - self.read).mul_f64(self.speed);
        }
        self.read = now;
        self.shown
    }

    fn set_speed(&mut self, speed: f64) {
        // More than anybody could need, and nothing that breaks the calculations.
        if (0.9..=1.1).contains(&speed) {
            self.speed = speed;
        }
    }
}

/// What a reset clears.
#[derive(Default)]
struct Registers {
    control: u32,
    interrupts: u32,
    /// Streams that wait for each other, one bit each.
    hold: u32,
    commands: u64,
    /// Up to which entry the guest wrote commands, and which one was read last.
    commands_written: u8,
    commands_read: u8,
    commands_reset: bool,
    commands_control: u8,
    answers: u64,
    answers_written: u8,
    answers_count: u16,
    answers_control: u8,
    answers_status: u8,
    single_command: u32,
    single_answer: u32,
    single_status: u32,
    positions: u64,
    streams: [Stream; STREAMS],
    codec: Codec,
}

struct State {
    registers: Registers,
    /// For which codecs the guest wants to be woken, and which ones are there.
    wake: u16,
    codecs: u16,
    clock: Clock,
    playing: bool,
    stopping: bool,
    frames: Vec<Frame>,
}

struct Shared {
    memory: Arc<GuestMemoryMmap>,
    speakers: Arc<dyn Speakers>,
    line: Line,
    state: Mutex<State>,
    /// Signaled when a stream may have started.
    work: Condvar,
}

pub struct Hda {
    shared: Arc<Shared>,
    player: Option<JoinHandle<()>>,
}

impl Hda {
    pub fn new(
        memory: Arc<GuestMemoryMmap>,
        speakers: Arc<dyn Speakers>,
        interrupt: u32,
        interrupts: Arc<dyn Interrupts>,
    ) -> std::io::Result<Self> {
        let shared = Arc::new(Shared {
            memory,
            speakers,
            line: Line::new(interrupt, interrupts),
            state: Mutex::new(State {
                registers: Registers::default(),
                wake: 0,
                codecs: 0,
                clock: Clock::new(),
                playing: false,
                stopping: false,
                frames: Vec::new(),
            }),
            work: Condvar::new(),
        });
        let player = std::thread::Builder::new().name("sound".into()).spawn({
            let shared = shared.clone();
            move || shared.work()
        })?;
        Ok(Self {
            shared,
            player: Some(player),
        })
    }

    /// While the guest does not run, nobody fills the buffers.
    pub fn pause(&self) {
        let mut state = self.shared.lock();
        self.shared.advance(&mut state);
        state.clock.paused = true;
        self.shared.fall_silent(&mut state);
    }

    pub fn resume(&self) {
        let mut state = self.shared.lock();
        // The time until now does not count.
        state.clock.now();
        state.clock.paused = false;
        self.shared.work.notify_all();
    }

    /// What the guest's driver has done with it, for people who look for errors.
    pub fn report(&self) -> String {
        let state = self.shared.lock();
        let registers = &state.registers;
        let mut report = format!(
            "sound card: control {:#x}, interrupts {:#x} of {:#x}, {} commands, the codec hears {:?}",
            registers.control,
            state.interrupt_status(),
            registers.interrupts,
            registers.commands_read,
            registers.codec.stream(),
        );
        for stream in registers.streams.iter().filter(|stream| stream.list != 0) {
            report += &format!(
                "; stream {}: control {:#x}, status {:#x}, format {:#x}, {} buffers, at {} of {}",
                stream.number(),
                stream.control,
                stream.status,
                stream.format,
                stream.last_buffer + 1,
                stream.position,
                stream.length,
            );
        }
        report
    }
}

impl Drop for Hda {
    fn drop(&mut self) {
        self.shared.lock().stopping = true;
        self.shared.work.notify_all();
        if let Some(player) = self.player.take() {
            let _ = player.join();
        }
    }
}

impl PciDevice for Hda {
    fn identity(&self) -> Identity {
        // The one that QEMU has too, from Intel's ICH6. Linux only knows certain numbers, but
        // Windows goes by the class: multimedia, HD Audio.
        Identity::new(0x8086, 0x2668, [4, 3, 0])
    }

    fn region_size(&self) -> u64 {
        REGION_SIZE
    }

    fn line(&self) -> Option<&Line> {
        Some(&self.shared.line)
    }

    fn read(&self, offset: u64, data: &mut [u8]) {
        let mut state = self.shared.lock();
        let word = |state: &mut State, at: u64| u64::from(self.shared.read(state, at));
        let start = offset & !3;
        let mut value = word(&mut state, start);
        if offset - start + data.len() as u64 > 4 {
            value |= word(&mut state, start + 4) << 32;
        }
        reply(data, value >> (8 * (offset - start)));
    }

    fn write(&self, offset: u64, data: &[u8]) {
        let start = offset & !3;
        let end = offset - start + data.len() as u64;
        if data.is_empty() || end > 8 {
            return;
        }
        let shift = 8 * (offset - start);
        let value = value_of(data) << shift;
        let mask = u64::MAX >> (64 - 8 * data.len()) << shift;
        let mut state = self.shared.lock();
        for (at, shift) in [(start, 0), (start + 4, 32)] {
            let mask = (mask >> shift) as u32;
            if mask != 0 {
                let value = (value >> shift) as u32;
                self.shared.write(&mut state, at, value, mask);
            }
        }
        self.shared.update_line(&state);
    }
}

/// The stream whose registers are there, and the place among them.
fn stream_at(at: u64) -> Option<(usize, u64)> {
    let offset = at.checked_sub(STREAM)?;
    let index = usize::try_from(offset / STREAM_SIZE).ok()?;
    (index < STREAMS).then_some((index, offset % STREAM_SIZE))
}

fn low(value: u64) -> u32 {
    value as u32
}

fn high(value: u64) -> u32 {
    (value >> 32) as u32
}

/// Replaces half of an address. The lowest 7 bits are not part of any.
fn set_half(address: &mut u64, at: u64, value: u32) {
    *address = if at & 4 == 0 {
        *address & !0xffff_ffff | u64::from(value & !0x7f)
    } else {
        *address & 0xffff_ffff | u64::from(value) << 32
    };
}

impl State {
    fn interrupt_status(&self) -> u32 {
        let registers = &self.registers;
        let answers = registers.answers_status & registers.answers_control & RING_INTERRUPTS != 0;
        let mut status = 0;
        if answers || self.wake & self.codecs != 0 {
            status |= CONTROLLER_INTERRUPT;
        }
        for (i, stream) in registers.streams.iter().enumerate() {
            status |= u32::from(stream.interrupts()) << i;
        }
        if status & registers.interrupts != 0 {
            status |= ALL_INTERRUPTS;
        }
        status
    }

    fn is_busy(&self) -> bool {
        !self.clock.paused && self.registers.streams.iter().any(Stream::is_running)
    }
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn update_line(&self, state: &State) {
        let status = state.interrupt_status();
        let wanted = state.registers.interrupts & ALL_INTERRUPTS != 0;
        self.line.set(wanted && status & ALL_INTERRUPTS != 0);
    }

    fn read(&self, state: &mut State, at: u64) -> u32 {
        const VERSION: u32 = 0x0100;
        const SIXTY_FOUR_BIT: u32 = 1;
        let is_place = |at| stream_at(at).is_some_and(|(_, register)| register == 4);
        let at = match at.checked_sub(ALIAS) {
            Some(alias) if alias == WALL_CLOCK || is_place(alias) => alias,
            _ => at,
        };
        if is_place(at) || at == INTERRUPT_STATUS {
            self.advance(state);
        }
        let registers = &state.registers;
        if let Some((index, register)) = stream_at(at) {
            /// Less one, as it is in the register.
            const FIFO_SIZE: u32 = 191;
            let stream = &registers.streams[index];
            return match register {
                0x00 => stream.control | u32::from(stream.status) << 24,
                0x04 => stream.position,
                0x08 => stream.length,
                0x0c => stream.last_buffer.into(),
                0x10 => FIFO_SIZE | u32::from(stream.format) << 16,
                0x18 => low(stream.list),
                0x1c => high(stream.list),
                _ => 0,
            };
        }
        match at {
            CAPABILITIES => (STREAMS as u32) << 12 | SIXTY_FOUR_BIT | VERSION << 16,
            // What fits on the link in each frame.
            0x04 => 0x001d_003c,
            CONTROL => registers.control,
            WAKE => u32::from(state.wake) | u32::from(state.codecs) << 16,
            INTERRUPT_CONTROL => registers.interrupts,
            INTERRUPT_STATUS => state.interrupt_status(),
            // `as` keeps the low bits of an integer, which is how the clock wraps.
            WALL_CLOCK => (state.clock.now().as_secs_f64() * WALL_CLOCK_RATE) as u64 as u32,
            HOLD => registers.hold,
            COMMANDS => low(registers.commands),
            COMMANDS_HIGH => high(registers.commands),
            COMMANDS_PLACE => {
                u32::from(registers.commands_written)
                    | u32::from(registers.commands_read) << 16
                    | u32::from(registers.commands_reset) << 31
            }
            COMMANDS_CONTROL => u32::from(registers.commands_control) | RING_SIZE << 16,
            ANSWERS => low(registers.answers),
            ANSWERS_HIGH => high(registers.answers),
            ANSWERS_PLACE => {
                u32::from(registers.answers_written) | u32::from(registers.answers_count) << 16
            }
            ANSWERS_CONTROL => {
                u32::from(registers.answers_control)
                    | u32::from(registers.answers_status) << 8
                    | RING_SIZE << 16
            }
            SINGLE_COMMAND => registers.single_command,
            SINGLE_ANSWER => registers.single_answer,
            SINGLE_STATUS => registers.single_status,
            POSITIONS => low(registers.positions),
            POSITIONS_HIGH => high(registers.positions),
            _ => 0,
        }
    }

    /// Writes those bytes of a register that `mask` covers.
    fn write(&self, state: &mut State, at: u64, value: u32, mask: u32) {
        let value = value & mask;
        if at == CONTROL {
            return self.control(state, value, mask);
        }
        if at == WAKE {
            state.wake = state.wake & !(mask as u16) | value as u16 & 1;
            state.codecs &= !((value >> 16) as u16);
            return;
        }
        if state.registers.control & OUT_OF_RESET == 0 {
            return;
        }
        if let Some((index, register)) = stream_at(at) {
            return self.write_stream(state, index, register, value, mask);
        }
        let registers = &mut state.registers;
        let merged = |old: u32| old & !mask | value;
        match at {
            INTERRUPT_CONTROL => {
                let streams = (1 << STREAMS) - 1;
                let known = ALL_INTERRUPTS | CONTROLLER_INTERRUPT | streams;
                registers.interrupts = merged(registers.interrupts) & known;
            }
            HOLD => {
                // Up to now, the old streams were held.
                let hold = merged(registers.hold);
                self.advance(state);
                state.registers.hold = hold;
            }
            COMMANDS | COMMANDS_HIGH => {
                let old = registers.commands >> (8 * (at & 4));
                set_half(&mut registers.commands, at, merged(low(old)));
            }
            COMMANDS_PLACE => {
                const RESET: u32 = 1 << 31;
                if mask & RESET != 0 {
                    registers.commands_reset = value & RESET != 0;
                    if registers.commands_reset {
                        registers.commands_read = 0;
                    }
                }
                if mask & 0xff != 0 {
                    registers.commands_written = value as u8;
                }
                self.carry_out(registers);
            }
            COMMANDS_CONTROL if mask & 0xff != 0 => {
                registers.commands_control = value as u8 & (RING_RUNS | RING_INTERRUPTS);
                self.carry_out(registers);
            }
            ANSWERS | ANSWERS_HIGH => {
                let old = registers.answers >> (8 * (at & 4));
                set_half(&mut registers.answers, at, merged(low(old)));
            }
            ANSWERS_PLACE => {
                const RESET: u32 = 1 << 15;
                if value & RESET != 0 {
                    registers.answers_written = 0;
                }
                if mask >> 16 != 0 {
                    registers.answers_count = (value >> 16) as u16;
                }
            }
            ANSWERS_CONTROL => {
                if mask & 0xff != 0 {
                    registers.answers_control = value as u8 & 0b111;
                }
                registers.answers_status &= !((value >> 8) as u8);
                self.carry_out(registers);
            }
            SINGLE_COMMAND => registers.single_command = merged(registers.single_command),
            SINGLE_STATUS => {
                const BUSY: u32 = 1;
                const ANSWERED: u32 = 1 << 1;
                registers.single_status &= !(value & ANSWERED);
                if value & BUSY != 0
                    && let Some(answer) = registers.codec.command(registers.single_command)
                {
                    registers.single_answer = answer;
                    registers.single_status |= ANSWERED;
                }
            }
            POSITIONS => {
                let enabled = u64::from(merged(low(registers.positions)) & POSITIONS_ENABLED);
                let merged = merged(low(registers.positions));
                set_half(&mut registers.positions, at, merged);
                registers.positions |= enabled;
            }
            POSITIONS_HIGH => {
                let merged = merged(high(registers.positions));
                set_half(&mut registers.positions, at, merged);
            }
            _ => {}
        }
    }

    fn write_stream(&self, state: &mut State, index: usize, at: u64, value: u32, mask: u32) {
        if at == 0 {
            // Up to now, the old settings were in force.
            self.advance(state);
        }
        let now = state.clock.now();
        let stream = &mut state.registers.streams[index];
        let merged = |old: u32| old & !mask | value;
        match at {
            0x00 => {
                stream.clear_status((value >> 24) as u8, now);
                if mask & 0xff_ffff != 0 {
                    let was_running = stream.is_running();
                    let format = Format::new(stream.format);
                    state.frames.clear();
                    if was_running && merged(stream.control) & stream::RUN == 0 {
                        stream.rest(&mut state.frames);
                    }
                    let number = Some(stream.number());
                    stream.set_control(merged(stream.control) & 0xff_ffff, now);
                    if let Some(format) = format
                        && !state.frames.is_empty()
                        && state.registers.codec.stream() == number
                    {
                        self.speakers.play(format.rate, &state.frames);
                    }
                    self.work.notify_all();
                }
            }
            0x08 => stream.length = merged(stream.length),
            0x0c => stream.last_buffer = merged(stream.last_buffer.into()) as u16 & 0xff,
            0x10 if mask >> 16 != 0 => stream.format = (value >> 16) as u16,
            0x18 | 0x1c => {
                let old = low(stream.list >> (8 * (at & 4)));
                set_half(&mut stream.list, at, merged(old));
            }
            _ => {}
        }
    }

    fn control(&self, state: &mut State, value: u32, mask: u32) {
        /// Whether to accept messages that the codec sends by itself. Ours never does.
        const UNSOLICITED: u32 = 1 << 8;
        let old = state.registers.control;
        let new = (old & !mask | value) & (OUT_OF_RESET | UNSOLICITED);
        if new & OUT_OF_RESET == 0 {
            state.registers = Registers::default();
            return;
        }
        state.registers.control = new;
        if old & OUT_OF_RESET == 0 {
            // Our one codec says that it is there.
            state.codecs |= 1;
        }
    }

    /// Passes waiting commands to the codec.
    fn carry_out(&self, registers: &mut Registers) {
        while registers.commands_control & RING_RUNS != 0
            && registers.answers_control & RING_RUNS != 0
            && !registers.commands_reset
            && registers.commands_read != registers.commands_written
        {
            registers.commands_read = registers.commands_read.wrapping_add(1);
            let mut command = [0; 4];
            let at = u64::from(registers.commands_read) * 4;
            let at = GuestAddress(registers.commands.saturating_add(at));
            if self.memory.read_slice(&mut command, at).is_err() {
                registers.commands_control &= !RING_RUNS;
                return;
            }
            let command = value_of(&command) as u32;
            let Some(answer) = registers.codec.command(command) else {
                continue;
            };
            registers.answers_written = registers.answers_written.wrapping_add(1);
            // The second half says which codec it was, which is always the first.
            let at = u64::from(registers.answers_written) * 8;
            let at = GuestAddress(registers.answers.saturating_add(at));
            let answer = u64::from(answer).to_le_bytes();
            if self.memory.write_slice(&answer, at).is_err() {
                registers.answers_control &= !RING_RUNS;
                return;
            }
            registers.answers_status |= RING_INTERRUPTS;
        }
    }

    /// Brings all streams up to date, and plays the one that the codec listens to.
    fn advance(&self, state: &mut State) {
        if !state.is_busy() {
            return;
        }
        let now = state.clock.now();
        let registers = &mut state.registers;
        let heard = registers.codec.stream();
        let mut rate = None;
        state.frames.clear();
        for (i, stream) in registers.streams.iter_mut().enumerate() {
            if registers.hold >> i & 1 != 0 {
                stream.skip(now);
                continue;
            }
            let start = state.frames.len();
            let was_running = stream.is_running();
            stream.advance(&self.memory, now, &mut state.frames);
            if was_running && rate.is_none() && heard == Some(stream.number()) {
                rate = Format::new(stream.format).map(|format| format.rate);
            } else {
                state.frames.truncate(start);
            }
            if was_running && registers.positions as u32 & POSITIONS_ENABLED != 0 {
                let positions = registers.positions & !0x7f;
                let at = GuestAddress(positions.saturating_add(8 * i as u64));
                // The guest's own fault if that is nowhere.
                let _ = self.memory.write_slice(&stream.position.to_le_bytes(), at);
            }
        }
        if let Some(rate) = rate {
            state.playing = true;
            let speed = self.speakers.play(rate, &state.frames);
            state.clock.set_speed(speed);
        } else {
            self.fall_silent(state);
        }
        self.update_line(state);
    }

    fn fall_silent(&self, state: &mut State) {
        if std::mem::take(&mut state.playing) {
            self.speakers.stop();
        }
    }

    fn work(&self) {
        self.speakers.prepare();
        let mut state = self.lock();
        while !state.stopping {
            if !state.is_busy() {
                self.fall_silent(&mut state);
                state = self
                    .work
                    .wait(state)
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                continue;
            }
            self.advance(&mut state);
            let streams = state.registers.streams.iter();
            let next = streams.filter_map(|stream| stream.next_event(&self.memory));
            // Never without a break, even if the guest wants to be interrupted all the time.
            const SHORTEST: Duration = Duration::from_micros(250);
            let wait = next.min().unwrap_or(TICK).clamp(SHORTEST, TICK);
            state = match self.work.wait_timeout(state, wait) {
                Ok((state, _)) => state,
                Err(poisoned) => poisoned.into_inner().0,
            };
        }
        self.fall_silent(&mut state);
    }
}
