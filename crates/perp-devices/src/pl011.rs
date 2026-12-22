//! An Arm PL011 serial port, which firmware and kernels use before they have any other output.

use crate::{Device, Interrupts, reply, value_of};
use std::collections::VecDeque;
use std::io::Write;
use std::sync::{Arc, Mutex};

const DATA: u64 = 0x00;
const FLAGS: u64 = 0x18;
const INTEGER_BAUD: u64 = 0x24;
const FRACTIONAL_BAUD: u64 = 0x28;
const LINE_CONTROL: u64 = 0x2c;
const CONTROL: u64 = 0x30;
const FIFO_LEVELS: u64 = 0x34;
const INTERRUPT_MASK: u64 = 0x38;
const RAW_INTERRUPTS: u64 = 0x3c;
const MASKED_INTERRUPTS: u64 = 0x40;
const CLEAR_INTERRUPTS: u64 = 0x44;

const FLAG_RX_EMPTY: u32 = 1 << 4;
const FLAG_RX_FULL: u32 = 1 << 6;
const FLAG_TX_EMPTY: u32 = 1 << 7;

const INTERRUPT_RX: u32 = 1 << 4;
const INTERRUPT_TX: u32 = 1 << 5;
const INTERRUPT_RX_TIMEOUT: u32 = 1 << 6;

const IDENTITY: [u8; 8] = [0x11, 0x10, 0x14, 0x00, 0x0d, 0xf0, 0x05, 0xb1];
/// Input beyond this is dropped, as on a real port, so that it cannot use up our memory.
const MAX_INPUT: usize = 4096;

struct State {
    output: Box<dyn Write + Send>,
    input: VecDeque<u8>,
    baud: [u32; 2],
    line_control: u32,
    control: u32,
    fifo_levels: u32,
    mask: u32,
    raised: u32,
}

pub struct Pl011 {
    state: Mutex<State>,
    interrupts: Arc<dyn Interrupts>,
    intid: u32,
}

impl Pl011 {
    pub fn new(output: Box<dyn Write + Send>, interrupts: Arc<dyn Interrupts>, intid: u32) -> Self {
        let state = State {
            output,
            input: VecDeque::new(),
            baud: [0; 2],
            line_control: 0,
            control: 0x300,
            fifo_levels: 0x12,
            mask: 0,
            raised: 0,
        };
        Self {
            state: Mutex::new(state),
            interrupts,
            intid,
        }
    }

    /// Types `bytes` into the port.
    pub fn receive(&self, bytes: &[u8]) {
        let mut state = self.lock();
        let room = MAX_INPUT - state.input.len();
        state.input.extend(&bytes[..bytes.len().min(room)]);
        if !state.input.is_empty() {
            state.raised |= INTERRUPT_RX | INTERRUPT_RX_TIMEOUT;
        }
        self.update(&state);
    }

    fn update(&self, state: &State) {
        self.interrupts
            .set_line(self.intid, state.raised & state.mask != 0);
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl Device for Pl011 {
    fn read(&self, offset: u64, data: &mut [u8]) {
        let mut state = self.lock();
        let value = match offset {
            DATA => {
                let byte = state.input.pop_front().unwrap_or(0);
                if state.input.is_empty() {
                    state.raised &= !(INTERRUPT_RX | INTERRUPT_RX_TIMEOUT);
                    self.update(&state);
                }
                byte.into()
            }
            FLAGS => match state.input.len() {
                0 => FLAG_TX_EMPTY | FLAG_RX_EMPTY,
                1..16 => FLAG_TX_EMPTY,
                _ => FLAG_TX_EMPTY | FLAG_RX_FULL,
            },
            INTEGER_BAUD => state.baud[0],
            FRACTIONAL_BAUD => state.baud[1],
            LINE_CONTROL => state.line_control,
            CONTROL => state.control,
            FIFO_LEVELS => state.fifo_levels,
            INTERRUPT_MASK => state.mask,
            RAW_INTERRUPTS => state.raised,
            MASKED_INTERRUPTS => state.raised & state.mask,
            0xfe0..=0xfff => IDENTITY[(offset as usize - 0xfe0) / 4].into(),
            _ => 0,
        };
        reply(data, value.into());
    }

    fn write(&self, offset: u64, data: &[u8]) {
        let value = value_of(data) as u32;
        let mut state = self.lock();
        match offset {
            DATA => {
                // Nobody has to be listening.
                let _ = state.output.write_all(&[value as u8]);
                let _ = state.output.flush();
                state.raised |= INTERRUPT_TX;
            }
            INTEGER_BAUD => state.baud[0] = value & 0xffff,
            FRACTIONAL_BAUD => state.baud[1] = value & 0x3f,
            LINE_CONTROL => state.line_control = value & 0xff,
            CONTROL => state.control = value & 0xffff,
            FIFO_LEVELS => state.fifo_levels = value & 0x3f,
            INTERRUPT_MASK => state.mask = value & 0x7ff,
            CLEAR_INTERRUPTS => state.raised &= !value,
            _ => return,
        }
        self.update(&state);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[derive(Default)]
    struct Line(AtomicBool);
    impl Interrupts for Line {
        fn set_line(&self, intid: u32, level: bool) {
            assert_eq!(intid, 33);
            self.0.store(level, Ordering::Relaxed);
        }
        fn send_message(&self, _: u64, _: u32) {}
    }

    fn get(port: &Pl011, offset: u64) -> u32 {
        let mut data = [0; 4];
        port.read(offset, &mut data);
        u32::from_le_bytes(data)
    }

    #[test]
    fn input_interrupts_until_it_is_read() {
        let line = Arc::new(Line::default());
        let port = Pl011::new(Box::new(std::io::sink()), line.clone(), 33);
        port.receive(b"a");
        assert!(!line.0.load(Ordering::Relaxed), "masked");
        port.write(INTERRUPT_MASK, &INTERRUPT_RX.to_le_bytes());
        assert!(line.0.load(Ordering::Relaxed));
        assert_eq!(get(&port, FLAGS) & FLAG_RX_EMPTY, 0);
        assert_eq!(get(&port, DATA), u32::from(b'a'));
        assert!(!line.0.load(Ordering::Relaxed));
        assert_ne!(get(&port, FLAGS) & FLAG_RX_EMPTY, 0);
    }

    #[test]
    fn endless_input_does_not_use_endless_memory() {
        let port = Pl011::new(Box::new(std::io::sink()), Arc::new(Line::default()), 33);
        for _ in 0..3 {
            port.receive(&[0; MAX_INPUT]);
        }
        assert_eq!(port.lock().input.len(), MAX_INPUT);
    }
}
