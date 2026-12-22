//! MSI-X: how a PCI function interrupts the guest by writing messages.

use crate::{Interrupts, reply, value_of};
use std::sync::{Arc, Mutex, MutexGuard};

pub const ENTRY_SIZE: u64 = 16;
const MASKED: u32 = 1;

#[derive(Clone, Copy)]
struct Entry {
    /// Address (low, high), data, control.
    words: [u32; 4],
    pending: bool,
}

struct State {
    entries: Vec<Entry>,
    enabled: bool,
    all_masked: bool,
}

pub struct Msix {
    state: Mutex<State>,
    interrupts: Arc<dyn Interrupts>,
}

impl Msix {
    /// `vectors` must be between 1 and 2048.
    pub fn new(vectors: u16, interrupts: Arc<dyn Interrupts>) -> Self {
        assert!((1..=2048).contains(&vectors));
        let entry = Entry {
            words: [0, 0, 0, MASKED],
            pending: false,
        };
        let state = State {
            entries: vec![entry; vectors.into()],
            enabled: false,
            all_masked: false,
        };
        Self {
            state: Mutex::new(state),
            interrupts,
        }
    }

    pub fn vectors(&self) -> u16 {
        self.lock().entries.len() as u16
    }

    /// Interrupts the guest, or remembers to do so once it unmasks the vector.
    pub fn trigger(&self, vector: u16) {
        let mut state = self.lock();
        if let Some(entry) = state.entries.get_mut(usize::from(vector)) {
            entry.pending = true;
            self.deliver(&mut state);
        }
    }

    /// Follows the enable and mask bits of the capability.
    pub(crate) fn configure(&self, enabled: bool, all_masked: bool) {
        let mut state = self.lock();
        state.enabled = enabled;
        state.all_masked = all_masked;
        self.deliver(&mut state);
    }

    fn deliver(&self, state: &mut State) {
        if !state.enabled || state.all_masked {
            return;
        }
        for entry in &mut state.entries {
            let [low, high, data, control] = entry.words;
            if entry.pending && control & MASKED == 0 {
                entry.pending = false;
                self.interrupts
                    .send_message(u64::from(high) << 32 | u64::from(low), data);
            }
        }
    }

    pub(crate) fn read_table(&self, offset: u64, data: &mut [u8]) {
        let state = self.lock();
        let word = |offset: u64| {
            let entry = state.entries.get((offset / ENTRY_SIZE) as usize)?;
            Some(entry.words[(offset % ENTRY_SIZE / 4) as usize])
        };
        let value = match (data.len(), offset % 8) {
            (4, 0 | 4) => word(offset).unwrap_or(0).into(),
            (8, 0) => {
                let [low, high] = [offset, offset + 4].map(|o| u64::from(word(o).unwrap_or(0)));
                high << 32 | low
            }
            _ => 0,
        };
        reply(data, value);
    }

    pub(crate) fn write_table(&self, offset: u64, data: &[u8]) {
        if !matches!((data.len(), offset % 8), (4, 0 | 4) | (8, 0)) {
            return;
        }
        let mut state = self.lock();
        for (i, word) in data.as_chunks::<4>().0.iter().enumerate() {
            let offset = offset + 4 * i as u64;
            if let Some(entry) = state.entries.get_mut((offset / ENTRY_SIZE) as usize) {
                entry.words[(offset % ENTRY_SIZE / 4) as usize] = value_of(word) as u32;
            }
        }
        self.deliver(&mut state);
    }

    pub(crate) fn read_pending(&self, offset: u64, data: &mut [u8]) {
        let state = self.lock();
        let first = offset as usize * 8;
        let bits = state.entries.iter().skip(first).take(data.len() * 8);
        reply(
            data,
            bits.enumerate()
                .fold(0, |bits, (i, e)| bits | u64::from(e.pending) << i),
        );
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}
