//! The way firmware asks the machine about itself: QEMU's "fw_cfg" device.
//!
//! It offers numbered items and named files. We use it for the tables that describe the hardware
//! to the guest's operating system, and to learn where the firmware puts the picture.

use crate::{Device, reply, value_of};
use std::sync::{Arc, Mutex, MutexGuard};
use vm_memory::{Bytes, GuestAddress, GuestMemoryMmap};

const DATA: u64 = 0;
const SELECTOR: u64 = 8;
const DMA_ADDRESS: u64 = 16;
/// Size of the register block.
pub const SIZE: u64 = 24;

const SIGNATURE: u16 = 0x00;
const FEATURES: u16 = 0x01;
const CPU_COUNT: u16 = 0x05;
const MAX_CPU_COUNT: u16 = 0x0f;
const DIRECTORY: u16 = 0x19;
const FIRST_FILE: u16 = 0x20;

const DMA_ERROR: u32 = 1;
const DMA_READ: u32 = 1 << 1;
const DMA_SKIP: u32 = 1 << 2;
const DMA_SELECT: u32 = 1 << 3;
const DMA_WRITE: u32 = 1 << 4;

/// Called with the new contents after the guest wrote to a file.
pub type OnWrite = Box<dyn Fn(&[u8]) + Send>;

struct File {
    name: &'static str,
    contents: Vec<u8>,
    on_write: Option<OnWrite>,
}

#[derive(Default)]
struct State {
    selected: u16,
    offset: usize,
    dma_address: u64,
}

pub struct FwCfg {
    memory: Arc<GuestMemoryMmap>,
    cpus: u16,
    files: Mutex<Vec<File>>,
    state: Mutex<State>,
}

impl FwCfg {
    pub fn new(memory: Arc<GuestMemoryMmap>, cpus: u16) -> Self {
        Self {
            memory,
            cpus,
            files: Mutex::default(),
            state: Mutex::default(),
        }
    }

    /// Adds a file that the guest can read. All files must be there before the guest starts.
    pub fn add(&self, name: &'static str, contents: Vec<u8>) {
        self.insert(File {
            name,
            contents,
            on_write: None,
        });
    }

    /// Adds a file of `len` bytes that the guest can also write.
    pub fn add_writable(&self, name: &'static str, len: usize, on_write: OnWrite) {
        self.insert(File {
            name,
            contents: vec![0; len],
            on_write: Some(on_write),
        });
    }

    fn insert(&self, file: File) {
        assert!(file.name.len() < 56, "the name does not fit");
        let mut files = lock(&self.files);
        files.push(file);
        files.sort_by_key(|file| file.name);
    }

    /// Fills `data` from the selected item. Past its end, everything is zero.
    fn read_item(&self, state: &mut State, data: &mut [u8]) {
        let files = lock(&self.files);
        let copy = |item: &[u8], data: &mut [u8]| {
            let item = item.get(state.offset..).unwrap_or_default();
            let len = item.len().min(data.len());
            data[..len].copy_from_slice(&item[..len]);
            data[len..].fill(0);
        };
        match state.selected {
            SIGNATURE => copy(b"QEMU", data),
            // Bit 0 for the registers, bit 1 for access through memory.
            FEATURES => copy(&[0b11, 0, 0, 0], data),
            CPU_COUNT | MAX_CPU_COUNT => copy(&self.cpus.to_le_bytes(), data),
            DIRECTORY => {
                let mut directory = (files.len() as u32).to_be_bytes().to_vec();
                for (number, file) in (FIRST_FILE..).zip(files.iter()) {
                    directory.extend((file.contents.len() as u32).to_be_bytes());
                    directory.extend(number.to_be_bytes());
                    directory.extend([0; 2]);
                    let mut name = file.name.as_bytes().to_vec();
                    name.resize(56, 0);
                    directory.extend(name);
                }
                copy(&directory, data);
            }
            number => {
                let index = usize::from(number).checked_sub(FIRST_FILE.into());
                let file = index.and_then(|index| files.get(index));
                copy(file.map_or(&[], |file| &file.contents), data);
            }
        }
        state.offset = state.offset.saturating_add(data.len());
    }

    /// Returns false if the item cannot be written, or not there.
    fn write_item(&self, state: &mut State, data: &[u8]) -> bool {
        let mut files = lock(&self.files);
        let index = usize::from(state.selected).checked_sub(FIRST_FILE.into());
        let Some(file) = index.and_then(|index| files.get_mut(index)) else {
            return false;
        };
        let Some(on_write) = &file.on_write else {
            return false;
        };
        let end = state.offset.checked_add(data.len());
        let Some(target) = end.and_then(|end| file.contents.get_mut(state.offset..end)) else {
            return false;
        };
        target.copy_from_slice(data);
        state.offset += data.len();
        on_write(&file.contents);
        true
    }

    /// Carries out the transfer that the guest described in its memory.
    fn transfer(&self, state: &mut State) {
        let at = std::mem::take(&mut state.dma_address);
        let mut request = [0; 16];
        if self
            .memory
            .read_slice(&mut request, GuestAddress(at))
            .is_err()
        {
            return;
        }
        let [control, len, high, low] =
            std::array::from_fn(|i| value_of(&request[4 * i..4 * i + 4]) as u32)
                .map(u32::swap_bytes);
        if control & DMA_SELECT != 0 {
            state.selected = (control >> 16) as u16;
            state.offset = 0;
        }
        let address = u64::from(high) << 32 | u64::from(low);
        let done = if control & DMA_READ != 0 {
            self.copy_to_guest(state, address, len as usize)
        } else if control & DMA_WRITE != 0 {
            self.copy_from_guest(state, address, len as usize)
        } else {
            if control & DMA_SKIP != 0 {
                state.offset = state.offset.saturating_add(len as usize);
            }
            true
        };
        // Zero tells the guest that this is finished.
        let result = if done { 0 } else { DMA_ERROR };
        let _ = self
            .memory
            .write_slice(&result.to_be_bytes(), GuestAddress(at));
    }

    fn copy_to_guest(&self, state: &mut State, address: u64, len: usize) -> bool {
        let mut buffer = [0; 4096];
        let mut done = 0;
        while done < len {
            let part = &mut buffer[..(len - done).min(4096)];
            self.read_item(state, part);
            let Some(at) = address.checked_add(done as u64) else {
                return false;
            };
            if self.memory.write_slice(part, GuestAddress(at)).is_err() {
                return false;
            }
            done += part.len();
        }
        true
    }

    fn copy_from_guest(&self, state: &mut State, address: u64, len: usize) -> bool {
        const LARGEST_FILE: usize = 4096;
        if len > LARGEST_FILE {
            return false;
        }
        let mut data = vec![0; len];
        self.memory
            .read_slice(&mut data, GuestAddress(address))
            .is_ok()
            && self.write_item(state, &data)
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl Device for FwCfg {
    fn read(&self, offset: u64, data: &mut [u8]) {
        match offset {
            DATA => self.read_item(&mut lock(&self.state), data),
            // Says "QEMU CFG", which means that access through memory works.
            DMA_ADDRESS => reply(data, u64::from_le_bytes(*b"QEMU CFG")),
            _ => data.fill(0),
        }
    }

    fn write(&self, offset: u64, data: &[u8]) {
        // Everything here is big-endian.
        let value = data
            .iter()
            .fold(0, |value, &byte| value << 8 | u64::from(byte));
        let mut state = lock(&self.state);
        match (offset, data.len()) {
            (SELECTOR, 2) => {
                state.selected = value as u16;
                state.offset = 0;
            }
            (DMA_ADDRESS, 8) => {
                state.dma_address = value;
                self.transfer(&mut state);
            }
            (DMA_ADDRESS, 4) => state.dma_address = value << 32,
            (20, 4) => {
                state.dma_address |= value;
                self.transfer(&mut state);
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const REQUEST: u64 = 0x100;
    const BUFFER: u64 = 0x1000;

    fn transfer(device: &FwCfg, control: u32, len: u32, address: u64) -> u32 {
        let mut request = control.to_be_bytes().to_vec();
        request.extend(len.to_be_bytes());
        request.extend(address.to_be_bytes());
        device
            .memory
            .write_slice(&request, GuestAddress(REQUEST))
            .unwrap();
        device.write(DMA_ADDRESS, &REQUEST.to_be_bytes());
        u32::from_be(device.memory.read_obj(GuestAddress(REQUEST)).unwrap())
    }

    fn setup() -> (FwCfg, Arc<Mutex<Vec<u8>>>) {
        let memory = GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 0x10000)]).unwrap();
        let device = FwCfg::new(Arc::new(memory), 4);
        let written = Arc::new(Mutex::new(vec![]));
        let copy = written.clone();
        let on_write = move |data: &[u8]| *copy.lock().unwrap() = data.to_vec();
        device.add_writable("etc/b", 4, Box::new(on_write));
        device.add("etc/a", b"hello".to_vec());
        (device, written)
    }

    #[test]
    fn lists_and_reads_files() {
        let (device, _) = setup();
        device.write(SELECTOR, &DIRECTORY.to_be_bytes());
        let mut directory = [0; 4 + 2 * 64];
        directory
            .chunks_mut(8)
            .for_each(|part| device.read(DATA, part));
        assert_eq!(
            directory[..16],
            [
                0, 0, 0, 2, 0, 0, 0, 5, 0, 0x20, 0, 0, b'e', b't', b'c', b'/'
            ]
        );
        assert_eq!(
            transfer(&device, 0x20 << 16 | DMA_SELECT | DMA_READ, 8, BUFFER),
            0
        );
        let mut data = [1; 8];
        device
            .memory
            .read_slice(&mut data, GuestAddress(BUFFER))
            .unwrap();
        assert_eq!(&data, b"hello\0\0\0");
    }

    #[test]
    fn only_some_files_can_be_written() {
        let (device, written) = setup();
        device
            .memory
            .write_slice(&[1, 2, 3, 4], GuestAddress(BUFFER))
            .unwrap();
        let write =
            |file: u32, len| transfer(&device, file << 16 | DMA_SELECT | DMA_WRITE, len, BUFFER);
        assert_eq!(write(0x20, 4), DMA_ERROR);
        assert_eq!(write(0x21, 5), DMA_ERROR);
        assert_eq!(write(0x21, u32::MAX), DMA_ERROR);
        assert_eq!(write(0x99, 1), DMA_ERROR);
        assert!(written.lock().unwrap().is_empty());
        assert_eq!(write(0x21, 4), 0);
        assert_eq!(*written.lock().unwrap(), [1, 2, 3, 4]);
    }

    #[test]
    fn survives_bad_addresses() {
        let (device, _) = setup();
        let read = 0x20 << 16 | DMA_SELECT | DMA_READ;
        assert_eq!(transfer(&device, read, 8, 0xffff), DMA_ERROR);
        assert_eq!(
            transfer(&device, read, u32::MAX, u64::MAX - 5000),
            DMA_ERROR
        );
        assert_eq!(transfer(&device, DMA_SKIP, u32::MAX, 0), 0);
        device.write(DMA_ADDRESS, &u64::MAX.to_be_bytes());
        device.write(20, &[0xff; 4]);
        device.write(SELECTOR, &[1]);
        device.read(DATA, &mut [0; 8]);
    }
}
