//! The flash chip in which the firmware keeps its settings, such as what to start.
//!
//! It behaves like two 16-bit Intel StrataFlash chips side by side, which is what the open
//! firmware expects. Reads normally do not come here at all: the guest reads the contents
//! straight from memory, until it sends a command that makes reads mean something else.

use crate::{Device, reply, value_of};
use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;
use std::sync::{Mutex, MutexGuard};

/// What is erased at once.
pub const BLOCK: usize = 256 << 10;
const BUFFER: usize = 128;

/// The memory behind the chip.
pub trait Array: Send + Sync {
    fn read(&self, offset: usize, data: &mut [u8]);
    fn write(&self, offset: usize, data: &[u8]);
    /// Chooses whether the guest reads the memory, or asks this device.
    fn show(&self, visible: bool);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Array,
    Status,
    Identity,
    /// The next write is a word to program.
    Word,
    /// The next write is the number of words, less one.
    Count,
    /// This many words follow.
    Words(usize),
    /// Waiting for the go-ahead to program what is in the buffer.
    Confirm,
    Erase,
    Lock,
}

struct State {
    mode: Mode,
    /// Words to program once the guest confirms, by offset.
    buffer: Vec<(usize, [u8; 4])>,
    failed: bool,
}

pub struct Flash {
    array: Box<dyn Array>,
    file: File,
    size: usize,
    state: Mutex<State>,
}

impl Flash {
    /// Takes the contents from `file`, whose size is a multiple of [`BLOCK`], and writes every
    /// change back to it.
    pub fn new(file: File, array: Box<dyn Array>) -> io::Result<Self> {
        let size = file.metadata()?.len() as usize;
        let mut block = vec![0; BLOCK];
        for offset in (0..size).step_by(BLOCK) {
            file.read_exact_at(&mut block, offset as u64)?;
            array.write(offset, &block);
        }
        array.show(true);
        let state = State {
            mode: Mode::Array,
            buffer: Vec::new(),
            failed: false,
        };
        Ok(Self {
            array,
            file,
            size,
            state: Mutex::new(state),
        })
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn enter(&self, state: &mut State, mode: Mode) {
        if (state.mode == Mode::Array) != (mode == Mode::Array) {
            self.array.show(mode == Mode::Array);
        }
        state.mode = mode;
    }

    fn store(&self, state: &mut State, offset: usize, data: &[u8]) {
        self.array.write(offset, data);
        if let Err(error) = self.file.write_all_at(data, offset as u64) {
            eprintln!("cannot save the firmware's settings: {error}");
            state.failed = true;
        }
    }

    /// Programming can only clear bits. Setting them takes an erase.
    fn program(&self, state: &mut State, offset: usize, word: [u8; 4]) {
        let mut old = [0; 4];
        self.array.read(offset, &mut old);
        let new = std::array::from_fn::<u8, 4, _>(|i| old[i] & word[i]);
        self.store(state, offset, &new);
    }

    fn command(&self, state: &mut State, command: u8) {
        let next = match command {
            0xff => Mode::Array,
            0x70 => Mode::Status,
            0x50 => {
                state.failed = false;
                return;
            }
            0x90 => Mode::Identity,
            0x10 | 0x40 => Mode::Word,
            0x20 => Mode::Erase,
            0x60 => Mode::Lock,
            0xe8 => {
                state.buffer.clear();
                Mode::Count
            }
            _ => Mode::Status,
        };
        self.enter(state, next);
    }
}

impl Device for Flash {
    fn read(&self, offset: u64, data: &mut [u8]) {
        let state = self.lock();
        const READY: u16 = 1 << 7;
        const FAILED: u16 = 1 << 5 | 1 << 4;
        let word = match state.mode {
            Mode::Array => return self.array.read(offset as usize, data),
            Mode::Identity => match offset / 4 % 256 {
                0 => 0x0089,
                1 => 0x0018,
                // No block is locked.
                _ => 0,
            },
            _ => READY | if state.failed { FAILED } else { 0 },
        };
        let both = u64::from(word) << 16 | u64::from(word);
        reply(data, both << 32 | both);
    }

    fn write(&self, offset: u64, data: &[u8]) {
        let offset = offset as usize & !3;
        let word = (value_of(data) as u32).to_le_bytes();
        let command = word[0];
        let mut state = self.lock();
        match state.mode {
            Mode::Word => {
                self.program(&mut state, offset, word);
                self.enter(&mut state, Mode::Status);
            }
            Mode::Count => {
                let words = usize::from(command) + 1;
                let fits = words * 4 <= BUFFER;
                self.enter(
                    &mut state,
                    if fits {
                        Mode::Words(words)
                    } else {
                        Mode::Status
                    },
                );
                state.failed |= !fits;
            }
            Mode::Words(left) => {
                state.buffer.push((offset, word));
                self.enter(
                    &mut state,
                    if left > 1 {
                        Mode::Words(left - 1)
                    } else {
                        Mode::Confirm
                    },
                );
            }
            Mode::Confirm => {
                let buffer = std::mem::take(&mut state.buffer);
                if command == 0xd0 {
                    for (offset, word) in buffer {
                        self.program(&mut state, offset, word);
                    }
                }
                self.enter(&mut state, Mode::Status);
            }
            Mode::Erase => {
                let block = offset / BLOCK * BLOCK;
                if command == 0xd0 && block + BLOCK <= self.size {
                    self.store(&mut state, block, &[0xff; BLOCK]);
                }
                self.enter(&mut state, Mode::Status);
            }
            // Accepted, but nothing is ever locked.
            Mode::Lock => self.enter(&mut state, Mode::Status),
            Mode::Array | Mode::Status | Mode::Identity => {
                self.command(&mut state, command);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[derive(Default)]
    struct Memory(Mutex<(Vec<u8>, bool)>);
    impl Array for Arc<Memory> {
        fn read(&self, offset: usize, data: &mut [u8]) {
            data.copy_from_slice(&self.0.lock().unwrap().0[offset..offset + data.len()]);
        }
        fn write(&self, offset: usize, data: &[u8]) {
            self.0.lock().unwrap().0[offset..offset + data.len()].copy_from_slice(data);
        }
        fn show(&self, visible: bool) {
            self.0.lock().unwrap().1 = visible;
        }
    }

    fn setup() -> (Flash, Arc<Memory>, File) {
        let file = tempfile::tempfile().unwrap();
        file.set_len(2 * BLOCK as u64).unwrap();
        let memory = Arc::new(Memory(Mutex::new((vec![1; 2 * BLOCK], false))));
        let flash = Flash::new(file.try_clone().unwrap(), Box::new(memory.clone())).unwrap();
        (flash, memory, file)
    }

    fn send(flash: &Flash, offset: u64, words: &[u32]) {
        for word in words {
            flash.write(offset, &word.to_le_bytes());
        }
    }

    fn word(flash: &Flash, offset: u64) -> u32 {
        let mut data = [0; 4];
        flash.read(offset, &mut data);
        u32::from_le_bytes(data)
    }

    #[test]
    fn erases_and_programs() {
        let (flash, memory, file) = setup();
        assert!(memory.0.lock().unwrap().1);
        send(&flash, BLOCK as u64 + 8, &[0x20_0020, 0xd0_00d0]);
        assert!(!memory.0.lock().unwrap().1);
        assert_eq!(word(&flash, 0), 0x80_0080);
        send(&flash, 0, &[0xff_00ff]);
        assert!(memory.0.lock().unwrap().1);
        assert_eq!(word(&flash, 0), 0);
        assert_eq!(word(&flash, BLOCK as u64), u32::MAX);

        let at = BLOCK as u64 + 128;
        send(&flash, at, &[0xe8_00e8, 0x01_0001]);
        flash.write(at, &0x1234_5678u32.to_le_bytes());
        flash.write(at + 4, &5u32.to_le_bytes());
        send(&flash, 0, &[0xd0_00d0, 0xff_00ff]);
        assert_eq!((word(&flash, at), word(&flash, at + 4)), (0x1234_5678, 5));
        // Bits only go from one to zero.
        send(&flash, at, &[0x40_0040, 0xffff_0000, 0xff_00ff]);
        assert_eq!(word(&flash, at), 0x1234_0000);
        let mut saved = [0; 4];
        file.read_exact_at(&mut saved, at).unwrap();
        assert_eq!(u32::from_le_bytes(saved), 0x1234_0000);
    }

    #[test]
    fn survives_every_command_everywhere() {
        let (flash, ..) = setup();
        for first in 0..=255u32 {
            for second in [0, 1, 0x1f, 0x20, 0xd0, 0xff] {
                let end = 2 * BLOCK as u64 - 4;
                send(
                    &flash,
                    end,
                    &[first * 0x1_0001, second * 0x1_0001, 0xffff_ffff],
                );
                flash.read(end, &mut [0; 4]);
                flash.write(end + 2, &[0xff]);
            }
        }
    }
}
