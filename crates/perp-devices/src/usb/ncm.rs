//! A network adapter that follows the USB standard for them, CDC NCM 1.0. Windows 11, Linux and
//! macOS have a driver for it.
//!
//! Frames travel in blocks: a header, a table that says where each frame is, and the frames.

use super::{Refusal, Setup, Standard, UsbDevice};
use std::collections::VecDeque;
use std::sync::Arc;

/// What the adapter is connected to.
pub trait Network: Send + Sync {
    /// Whether it takes more frames now. If not, it says when it does.
    fn has_room(&self) -> bool {
        true
    }
    /// Takes a frame from the guest.
    fn send(&self, frame: &[u8]);
    /// Called after a few frames were sent.
    fn flush(&self);
    /// The next frame for the guest, unless it is longer than `max`.
    fn next_frame(&self, max: usize) -> Option<Vec<u8>>;
}

/// Much more than usual, because each frame costs the same work, whatever its length.
const MAX_FRAME: u16 = 9014;
/// The largest block in either direction. Places in a block have 16 bits.
const MAX_BLOCK: u32 = 63 << 10;
/// The standard sets this limit. Such a small block only has room for frames of the usual size.
const MIN_BLOCK: u32 = 2048;
const HEADER: usize = 12;
const HEADER_SIGNATURE: &[u8] = b"NCMH";
const TABLE_SIGNATURE: &[u8] = b"NCM0";
const MAC_STRING: u8 = 4;
const MAX_TABLES: usize = 64;

const NOTIFICATIONS: u8 = 1;
const DATA: u8 = 2;

pub struct Ncm {
    standard: Standard,
    network: Arc<dyn Network>,
    mac: [u8; 6],
    notifications: VecDeque<Vec<u8>>,
    /// Whether the guest has turned the data endpoints on.
    active: bool,
    largest_block: u32,
    sequence: u16,
}

impl Ncm {
    pub fn new(network: Arc<dyn Network>, mac: [u8; 6]) -> Self {
        const COMMUNICATION: u8 = 0x02;
        const NETWORK_CONTROL: u8 = 0x0d;
        let [low, high] = MAX_FRAME.to_le_bytes();
        #[rustfmt::skip]
        let descriptors = [
            // The control interface, with an endpoint for notifications every 16 ms.
            9, 4, 0, 0, 1, COMMUNICATION, NETWORK_CONTROL, 0, 0,
            5, 0x24, 0x00, 0x10, 0x01,
            5, 0x24, 0x06, 0, 1,
            13, 0x24, 0x0f, MAC_STRING, 0, 0, 0, 0, low, high, 0, 0, 0,
            6, 0x24, 0x1a, 0x00, 0x01, 0x01,
            7, 5, 0x80 | NOTIFICATIONS, 3, 16, 0, 8,
            // The data interface is off in its first setting, and on in its second.
            9, 4, 1, 0, 0, 0x0a, 0, 1, 0,
            9, 4, 1, 1, 2, 0x0a, 0, 1, 0,
            7, 5, 0x80 | DATA, 2, 0x00, 0x02, 0,
            7, 5, DATA, 2, 0x00, 0x02, 0,
        ];
        let mut standard = Standard::new(4, "Virtual Network Adapter", "1", &descriptors);
        standard.device[4..7].copy_from_slice(&[COMMUNICATION, NETWORK_CONTROL, 0]);
        standard.configuration[4] = 2;
        Self {
            standard,
            network,
            mac,
            notifications: VecDeque::new(),
            active: false,
            largest_block: MAX_BLOCK,
            sequence: 0,
        }
    }

    fn set_active(&mut self, active: bool) {
        self.active = active;
        self.notifications.clear();
        if active {
            // As fast as this message can say, and connected.
            const SPEED: u32 = 4_000_000_000;
            let mut speed = vec![0xa1, 0x2a, 0, 0, 0, 0, 8, 0];
            speed.extend(SPEED.to_le_bytes());
            speed.extend(SPEED.to_le_bytes());
            self.notifications.push_back(speed);
            self.notifications
                .push_back(vec![0xa1, 0x00, 1, 0, 0, 0, 0, 0]);
        }
    }

    /// Packs as many waiting frames as fit into one block. Nothing if there are none.
    fn next_block(&mut self, max: usize) -> Option<Vec<u8>> {
        let max = max.min(self.largest_block as usize);
        // Each frame takes an entry of 4 bytes, and the table 8 more and an empty entry.
        const TABLE: usize = 8 + 4;
        let mut frames = Vec::new();
        let mut used = HEADER + TABLE;
        while let Some(room) = max.checked_sub(used + 4 + 3) {
            // One that never fits would hold up all others, so the first one comes in any case.
            let limit = if frames.is_empty() { usize::MAX } else { room };
            let Some(frame) = self.network.next_frame(limit) else {
                break;
            };
            if frame.len() > room {
                continue;
            }
            used += 4 + frame.len().next_multiple_of(4);
            frames.push(frame);
        }
        if frames.is_empty() {
            return None;
        }
        let table = (TABLE + 4 * frames.len()) as u16;
        let mut block = vec![0; HEADER + usize::from(table)];
        block[..4].copy_from_slice(HEADER_SIGNATURE);
        let mut put = |at: usize, value: u16| {
            block[at..at + 2].copy_from_slice(&value.to_le_bytes());
        };
        put(4, HEADER as u16);
        put(6, self.sequence);
        put(10, HEADER as u16);
        put(HEADER + 4, table);
        let mut at = HEADER + usize::from(table);
        for (i, frame) in frames.iter().enumerate() {
            put(HEADER + 8 + 4 * i, at as u16);
            put(HEADER + 10 + 4 * i, frame.len() as u16);
            at += frame.len().next_multiple_of(4);
        }
        put(8, at as u16);
        block[HEADER..HEADER + 4].copy_from_slice(TABLE_SIGNATURE);
        for frame in frames {
            block.extend(frame);
            block.resize(block.len().next_multiple_of(4), 0);
        }
        self.sequence = self.sequence.wrapping_add(1);
        Some(block)
    }

    /// Passes on the frames of a block. Stops at the first thing that makes no sense.
    fn take_block(&self, block: &[u8]) -> Option<()> {
        let word = |at: usize| Some(u16::from_le_bytes(block.get(at..at + 2)?.try_into().ok()?));
        if !block.starts_with(HEADER_SIGNATURE) {
            return None;
        }
        let mut table = usize::from(word(10)?);
        for _ in 0..MAX_TABLES {
            if table == 0 {
                break;
            }
            if block.get(table..table + 4)? != TABLE_SIGNATURE {
                return None;
            }
            let end = table + usize::from(word(table + 4)?);
            for entry in (table + 8..end).step_by(4) {
                let (start, len) = (usize::from(word(entry)?), usize::from(word(entry + 2)?));
                if start == 0 || len == 0 {
                    break;
                }
                self.network.send(block.get(start..start + len)?);
            }
            table = usize::from(word(table + 6)?);
        }
        Some(())
    }
}

impl UsbDevice for Ncm {
    fn reset(&mut self) {
        self.standard.reset();
        self.set_active(false);
        self.largest_block = MAX_BLOCK;
    }

    fn control(&mut self, setup: Setup, data: &[u8]) -> Result<Vec<u8>, Refusal> {
        const STRING: u16 = 3 << 8 | MAC_STRING as u16;
        const DATA_INTERFACE: u16 = 1;
        match (setup.request_type, setup.request) {
            (0x80, 0x06) if setup.value == STRING => {
                let text: String = self.mac.iter().map(|byte| format!("{byte:02X}")).collect();
                let mut string = vec![2 + 2 * text.len() as u8, 3];
                string.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
                Ok(string)
            }
            (0x81, 0x0a) if setup.index == DATA_INTERFACE => Ok(vec![self.active.into()]),
            (0x01, 0x0b) if setup.index == DATA_INTERFACE && setup.value <= 1 => {
                self.set_active(setup.value == 1);
                self.standard.halted = 0;
                Ok(vec![])
            }
            (0x00, 0x09) => {
                self.set_active(false);
                self.standard.control(setup)
            }
            // What blocks have to look like: only the 16-bit kind, with everything aligned to 4.
            (0xa1, 0x80) => {
                let mut parameters = vec![28, 0, 1, 0];
                for largest in [MAX_BLOCK, MAX_BLOCK] {
                    parameters.extend(largest.to_le_bytes());
                    parameters.extend([4, 0, 0, 0, 4, 0, 0, 0]);
                }
                Ok(parameters)
            }
            (0xa1, 0x81) => Ok(self.mac.to_vec()),
            (0xa1, 0x83 | 0x89) => Ok(vec![0, 0]),
            (0xa1, 0x85) => Ok(self.largest_block.to_le_bytes().to_vec()),
            (0xa1, 0x87) => Ok(MAX_FRAME.to_le_bytes().to_vec()),
            (0x21, 0x84 | 0x8a) if setup.value == 0 => Ok(vec![]),
            (0x21, 0x86) => {
                let size = data.first_chunk().ok_or(Refusal::Stall)?;
                self.largest_block = u32::from_le_bytes(*size).clamp(MIN_BLOCK, MAX_BLOCK);
                Ok(vec![])
            }
            // Packet filters. There is nobody else on this network.
            (0x21, 0x40 | 0x43 | 0x88) => Ok(vec![]),
            _ => self.standard.control(setup),
        }
    }

    fn send(&mut self, endpoint: u8, max: usize) -> Result<Vec<u8>, Refusal> {
        if self.standard.is_halted(endpoint, true) {
            return Err(Refusal::Stall);
        }
        match endpoint {
            NOTIFICATIONS => {
                let mut notification = self.notifications.pop_front().ok_or(Refusal::NotReady)?;
                notification.truncate(max);
                Ok(notification)
            }
            DATA if self.active => self.next_block(max).ok_or(Refusal::NotReady),
            _ => Err(Refusal::Stall),
        }
    }

    fn receive(&mut self, endpoint: u8, data: &[u8]) -> Result<(), Refusal> {
        if endpoint != DATA || !self.active || self.standard.is_halted(endpoint, false) {
            return Err(Refusal::Stall);
        }
        if !self.network.has_room() {
            return Err(Refusal::NotReady);
        }
        // A damaged block is lost, like frames on a real network.
        let _ = self.take_block(data);
        self.network.flush();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Default)]
    struct Loop(Mutex<VecDeque<Vec<u8>>>);
    impl Network for Loop {
        fn send(&self, frame: &[u8]) {
            self.0.lock().unwrap().push_back(frame.to_vec());
        }
        fn flush(&self) {}
        fn next_frame(&self, max: usize) -> Option<Vec<u8>> {
            let mut frames = self.0.lock().unwrap();
            if frames.front()?.len() > max {
                None
            } else {
                frames.pop_front()
            }
        }
    }

    fn setup() -> (Ncm, Arc<Loop>) {
        let network = Arc::new(Loop::default());
        let mut adapter = Ncm::new(network.clone(), [2, 0, 0, 0xab, 0, 1]);
        adapter
            .control(Setup::new([0, 9, 1, 0, 0, 0, 0, 0]), &[])
            .unwrap();
        assert_eq!(adapter.send(DATA, 9999), Err(Refusal::Stall), "still off");
        adapter
            .control(Setup::new([1, 0x0b, 1, 0, 1, 0, 0, 0]), &[])
            .unwrap();
        (adapter, network)
    }

    #[test]
    fn blocks_carry_frames_both_ways() {
        let (mut adapter, network) = setup();
        assert_eq!(adapter.send(DATA, 4096), Err(Refusal::NotReady));
        let frames: Vec<Vec<u8>> = (60..100u8).map(|len| vec![len; len.into()]).collect();
        network.0.lock().unwrap().extend(frames.clone());
        let mut received = vec![];
        while let Ok(block) = adapter.send(DATA, 2048) {
            assert!(block.len() <= 2048);
            // Goes back the other way.
            let elsewhere = Arc::new(Loop::default());
            adapter.network = elsewhere.clone();
            adapter.receive(DATA, &block).unwrap();
            received.extend(elsewhere.0.lock().unwrap().drain(..));
            adapter.network = network.clone();
        }
        assert_eq!(received, frames);
    }

    #[test]
    fn small_blocks_hold_usual_frames() {
        const USUAL: usize = 1514;
        let (mut adapter, network) = setup();
        network.send(&[1; USUAL]);
        adapter
            .control(Setup::new([0x21, 0x86, 0, 0, 0, 0, 4, 0]), &[0; 4])
            .unwrap();
        assert!(adapter.send(DATA, 1 << 16).unwrap().len() <= MIN_BLOCK as usize);
        // A larger one is lost, instead of holding up everything after it.
        network.send(&[1; MAX_FRAME as usize]);
        assert_eq!(adapter.send(DATA, 1 << 16), Err(Refusal::NotReady));
        network.send(&[1; USUAL]);
        assert!(adapter.send(DATA, 1 << 16).is_ok());
    }

    #[test]
    fn says_that_it_is_connected() {
        let (mut adapter, _) = setup();
        assert_eq!(adapter.send(NOTIFICATIONS, 16).unwrap()[1], 0x2a);
        assert_eq!(adapter.send(NOTIFICATIONS, 16).unwrap()[..3], [0xa1, 0, 1]);
        assert_eq!(adapter.send(NOTIFICATIONS, 16), Err(Refusal::NotReady));
        let mac = adapter
            .control(Setup::new([0x80, 6, 4, 3, 9, 4, 255, 0]), &[])
            .unwrap();
        assert_eq!((mac[0], mac[2], mac[8 * 2]), (26, b'0', b'B'));
    }

    #[test]
    fn descriptors_add_up() {
        let (adapter, _) = setup();
        let all = &adapter.standard.configuration;
        assert_eq!(usize::from(u16::from_le_bytes([all[2], all[3]])), all.len());
        let mut at = 0;
        while at < all.len() {
            at += usize::from(all[at]);
        }
        assert_eq!(at, all.len());
    }

    #[test]
    fn damaged_blocks_do_no_harm() {
        let (mut adapter, network) = setup();
        network.send(&[7; 60]);
        network.send(&[8; 90]);
        let block = adapter.send(DATA, 4096).unwrap();
        for at in 0..block.len().min(64) {
            for value in [0, 1, 4, 0x0c, 0x7f, 0xff] {
                let mut damaged = block.clone();
                damaged[at] = value;
                adapter.receive(DATA, &damaged).unwrap();
                adapter.receive(DATA, &damaged[..at]).unwrap();
            }
        }
    }
}
