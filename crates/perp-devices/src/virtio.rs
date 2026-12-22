//! virtio 1.2 over PCI: how a guest's driver sets up a device and exchanges buffers with it.
//!
//! Left out: legacy drivers, interrupts without MSI-X, and the window into the registers through
//! configuration space, which only some old firmware uses.

use crate::msix::Msix;
use crate::pci::{Identity, PciDevice, SharedMemory};
use crate::{Interrupts, value_of};
use std::io::{Read, Write};
use std::sync::atomic::{AtomicU8, AtomicU16, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use virtio_queue::{DescriptorChain, Queue, QueueT};
use vm_memory::GuestMemoryMmap;

pub const VENDOR: u16 = 0x1af4;
/// Added to the type of device for its PCI number.
pub const FIRST_DEVICE: u16 = 0x1040;

const RING_INDIRECT: u64 = 1 << 28;
pub(crate) const RING_EVENT_INDEX: u64 = 1 << 29;
const VERSION_1: u64 = 1 << 32;

const FEATURES_OK: u8 = 8;
const DRIVER_OK: u8 = 4;

/// Where everything is in the region.
const COMMON: u64 = 0;
const COMMON_SIZE: usize = 0x40;
const ISR: u64 = 0x1000;
const CONFIG: u64 = 0x2000;
const CONFIG_SIZE: u64 = 0x1000;
const NOTIFY: u64 = 0x3000;
const NOTIFY_STEP: u32 = 4;
const TABLE: u32 = 0x4000;
const PENDING: u32 = 0x5000;
const REGION: u64 = 0x8000;

const NO_VECTOR: u16 = 0xffff;

/// What a virtio device does beyond the transport.
pub trait VirtioDevice: Send + Sync {
    fn identity(&self) -> Identity;
    /// The features of this type of device, which are bits 0 to 23.
    fn features(&self) -> u64;
    /// The most entries of each queue. All powers of two.
    fn queues(&self) -> &[u16];
    /// Memory of the device that the guest can see, with a number that says what it is for.
    fn shared_memory(&self) -> Option<(u8, &dyn SharedMemory)> {
        None
    }
    /// How much address space its registers should have for themselves.
    fn reserved(&self) -> u64 {
        0
    }
    fn read_config(&self, offset: u64, data: &mut [u8]);
    fn write_config(&self, offset: u64, data: &[u8]);
    /// The driver is ready.
    fn start(&self, session: Session);
    /// The driver is gone. Returns once nothing uses its session any more.
    fn stop(&self);
    /// There may be new buffers in some queue.
    fn notify(&self);
}

/// What a device has while a driver runs it.
pub struct Session {
    pub features: u64,
    pub queues: Vec<Buffers>,
    pub settings: Settings,
}

/// Tells the driver that the device's configuration changed.
#[derive(Clone)]
pub struct Settings(Arc<Signals>);

impl Settings {
    pub fn changed(&self) {
        self.0.generation.fetch_add(1, Ordering::SeqCst);
        self.0.msix.trigger(self.0.vector.load(Ordering::SeqCst));
    }
}

struct Signals {
    msix: Arc<Msix>,
    vector: AtomicU16,
    generation: AtomicU8,
}

/// One queue of buffers from the driver.
pub struct Buffers {
    queue: Queue,
    memory: Arc<GuestMemoryMmap>,
    msix: Arc<Msix>,
    vector: u16,
}

/// A buffer from the driver: a request, and room for the answer.
pub struct Buffer(DescriptorChain<Arc<GuestMemoryMmap>>);

impl Buffers {
    /// The next buffer. If there is none, the driver is going to tell when there is.
    pub fn take(&mut self) -> Option<Buffer> {
        let mut next = self.queue.pop_descriptor_chain(self.memory.clone());
        if next.is_none() && self.queue.enable_notification(&*self.memory).ok()? {
            // It came just before we asked to be told. Only looks once more, because the guest can
            // also claim to have buffers that make no sense.
            next = self.queue.pop_descriptor_chain(self.memory.clone());
        }
        next.map(Buffer)
    }

    /// Returns the buffer with an answer, which is cut off if there is no room for all of it.
    pub fn answer(&mut self, buffer: Buffer, answer: &[u8]) {
        let head = buffer.0.head_index();
        let written = match buffer.0.writer(&self.memory) as Result<virtio_queue::Writer<'_>, _> {
            Ok(mut writer) => {
                let len = answer.len().min(writer.available_bytes());
                writer.write_all(&answer[..len]).map_or(0, |()| len)
            }
            Err(_) => 0,
        };
        // Fails if the guest's queue is not in its memory, which it will notice.
        let _ = self.queue.add_used(&*self.memory, head, written as u32);
        if self.queue.needs_notification(&*self.memory).unwrap_or(true) {
            self.msix.trigger(self.vector);
        }
    }
}

impl Buffer {
    /// The request, if it has at most `max` bytes.
    pub fn request(&self, memory: &GuestMemoryMmap, max: usize) -> Option<Vec<u8>> {
        let mut reader: virtio_queue::Reader<'_> = self.0.clone().reader(memory).ok()?;
        let len = reader.available_bytes();
        if len > max {
            return None;
        }
        let mut request = vec![0; len];
        reader.read_exact(&mut request).ok()?;
        Some(request)
    }
}

#[derive(Clone, Copy)]
struct Setup {
    size: u16,
    vector: u16,
    enabled: bool,
    /// The addresses of the descriptors, the driver's ring and the device's ring.
    addresses: [u64; 3],
}

struct State {
    status: u8,
    offered_half: u32,
    accepted_half: u32,
    accepted: u64,
    selected: u16,
    queues: Vec<Setup>,
}

impl State {
    fn new(queues: &[u16]) -> Self {
        let setup = |&size| Setup {
            size,
            vector: NO_VECTOR,
            enabled: false,
            addresses: [0; 3],
        };
        Self {
            status: 0,
            offered_half: 0,
            accepted_half: 0,
            accepted: 0,
            selected: 0,
            queues: queues.iter().map(setup).collect(),
        }
    }

    fn queue(&mut self) -> Option<&mut Setup> {
        self.queues.get_mut(usize::from(self.selected))
    }
}

/// The PCI function around a virtio device.
pub struct VirtioPci<D> {
    device: Arc<D>,
    memory: Arc<GuestMemoryMmap>,
    msix: Arc<Msix>,
    signals: Arc<Signals>,
    state: Mutex<State>,
}

impl<D: VirtioDevice> VirtioPci<D> {
    pub fn new(
        device: Arc<D>,
        memory: Arc<GuestMemoryMmap>,
        interrupts: Arc<dyn Interrupts>,
    ) -> Self {
        // One for each queue, and one for changes of the configuration.
        let vectors = device.queues().len() as u16 + 1;
        let msix = Arc::new(Msix::new(vectors, interrupts));
        let signals = Arc::new(Signals {
            msix: msix.clone(),
            vector: AtomicU16::new(NO_VECTOR),
            generation: AtomicU8::new(0),
        });
        let state = Mutex::new(State::new(device.queues()));
        Self {
            device,
            memory,
            msix,
            signals,
            state,
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn offered(&self) -> u64 {
        self.device.features() | VERSION_1 | RING_INDIRECT | RING_EVENT_INDEX
    }

    fn vector(&self, vector: u64) -> u16 {
        let vector = vector as u16;
        if vector < self.msix.vectors() {
            vector
        } else {
            NO_VECTOR
        }
    }

    fn common(&self) -> [u8; COMMON_SIZE] {
        let mut state = self.lock();
        let mut bytes = [0; COMMON_SIZE];
        let mut set = |at: usize, value: &[u8]| bytes[at..at + value.len()].copy_from_slice(value);
        let half = |features: u64, half: u32| match half {
            0 => features as u32,
            1 => (features >> 32) as u32,
            _ => 0,
        };
        set(0, &state.offered_half.to_le_bytes());
        set(4, &half(self.offered(), state.offered_half).to_le_bytes());
        set(8, &state.accepted_half.to_le_bytes());
        set(12, &half(state.accepted, state.accepted_half).to_le_bytes());
        let vector = self.signals.vector.load(Ordering::SeqCst);
        set(16, &vector.to_le_bytes());
        set(18, &(state.queues.len() as u16).to_le_bytes());
        set(20, &[state.status]);
        set(21, &[self.signals.generation.load(Ordering::SeqCst)]);
        set(22, &state.selected.to_le_bytes());
        let selected = state.selected;
        // A queue that does not exist has the size 0.
        if let Some(queue) = state.queue() {
            set(24, &queue.size.to_le_bytes());
            set(26, &queue.vector.to_le_bytes());
            set(28, &u16::from(queue.enabled).to_le_bytes());
            set(30, &selected.to_le_bytes());
            for (i, address) in queue.addresses.iter().enumerate() {
                set(32 + 8 * i, &address.to_le_bytes());
            }
        }
        bytes
    }

    fn write_common(&self, offset: u64, data: &[u8]) {
        let value = value_of(data);
        let mut state = self.lock();
        let live = state.status & DRIVER_OK != 0;
        match (offset, data.len()) {
            (0, 4) => state.offered_half = value as u32,
            (8, 4) => state.accepted_half = value as u32,
            (12, 4) if state.status & FEATURES_OK == 0 => {
                let (keep, shift) = match state.accepted_half {
                    0 => (!0 << 32, 0),
                    1 => (!0 >> 32, 32),
                    _ => return,
                };
                state.accepted = state.accepted & keep | value << shift;
            }
            (16, 2) => {
                let vector = self.vector(value);
                self.signals.vector.store(vector, Ordering::SeqCst);
            }
            (20, 1) => self.set_status(&mut state, value as u8),
            (22, 2) => state.selected = value as u16,
            (24..64, _) if !live => {
                let most = self.device.queues().get(usize::from(state.selected));
                let (Some(&most), Some(queue)) = (most, state.queue()) else {
                    return;
                };
                match (offset, data.len()) {
                    (24, 2) if value.is_power_of_two() && value <= most.into() => {
                        queue.size = value as u16;
                    }
                    (26, 2) => queue.vector = self.vector(value),
                    (28, 2) => queue.enabled = value == 1,
                    (32..56, 4 | 8) if offset.is_multiple_of(data.len() as u64) => {
                        let address = &mut queue.addresses[(offset as usize - 32) / 8];
                        *address = match (data.len(), offset % 8) {
                            (4, 0) => *address & !0 << 32 | value,
                            (4, _) => *address & !0 >> 32 | value << 32,
                            _ => value,
                        };
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    fn set_status(&self, state: &mut State, new: u8) {
        if new == 0 {
            self.device.stop();
            self.signals.vector.store(NO_VECTOR, Ordering::SeqCst);
            *state = State::new(self.device.queues());
            return;
        }
        let old = state.status;
        state.status |= new;
        let is_good = state.accepted & !self.offered() == 0 && state.accepted & VERSION_1 != 0;
        if !is_good {
            // The driver sees that the bit is missing, and gives up.
            state.status &= !(FEATURES_OK | DRIVER_OK);
        }
        if state.status & FEATURES_OK == 0 {
            state.status &= !DRIVER_OK;
        }
        if state.status & !old & DRIVER_OK != 0 {
            let queues = state.queues.iter().map(|setup| self.buffers(setup, state));
            self.device.start(Session {
                features: state.accepted,
                queues: queues.collect(),
                settings: Settings(self.signals.clone()),
            });
        }
    }

    fn buffers(&self, setup: &Setup, state: &State) -> Buffers {
        // Queue sizes are checked above, so this cannot fail.
        let mut queue = Queue::new(setup.size).unwrap_or_else(|_| unreachable!());
        let [descriptors, driver, device] = setup
            .addresses
            .map(|a| (Some(a as u32), Some((a >> 32) as u32)));
        queue.set_desc_table_address(descriptors.0, descriptors.1);
        queue.set_avail_ring_address(driver.0, driver.1);
        queue.set_used_ring_address(device.0, device.1);
        queue.set_event_idx(state.accepted & RING_EVENT_INDEX != 0);
        // A queue that is not ready has no buffers.
        queue.set_ready(setup.enabled);
        if !queue.is_valid(&*self.memory) {
            queue.set_ready(false);
        }
        Buffers {
            queue,
            memory: self.memory.clone(),
            msix: self.msix.clone(),
            vector: setup.vector,
        }
    }
}

impl<D: VirtioDevice> PciDevice for VirtioPci<D> {
    fn identity(&self) -> Identity {
        self.device.identity()
    }

    fn region_size(&self) -> u64 {
        REGION
    }

    fn reserved(&self) -> u64 {
        self.device.reserved().max(REGION)
    }

    fn read(&self, offset: u64, data: &mut [u8]) {
        data.fill(0);
        match offset {
            COMMON..0x40 => {
                let common = self.common();
                let common = &common[offset as usize..];
                let len = common.len().min(data.len());
                data[..len].copy_from_slice(&common[..len]);
            }
            CONFIG..NOTIFY => self.device.read_config(offset - CONFIG, data),
            _ => {}
        }
    }

    fn write(&self, offset: u64, data: &[u8]) {
        match offset {
            COMMON..0x40 => self.write_common(offset, data),
            CONFIG..NOTIFY => self.device.write_config(offset - CONFIG, data),
            NOTIFY..0x4000 => self.device.notify(),
            _ => {}
        }
    }

    fn msix(&self) -> Option<(&Arc<Msix>, u32, u32)> {
        Some((&self.msix, TABLE, PENDING))
    }

    fn shared_memory(&self) -> Option<&dyn SharedMemory> {
        self.device.shared_memory().map(|(_, shared)| shared)
    }

    fn vendor_capabilities(&self) -> Vec<Vec<u8>> {
        let place = |kind: u8, start: u64, size: u64, extra: &[u8]| {
            let mut body = vec![16 + extra.len() as u8, kind, 0, 0, 0, 0];
            body.extend((start as u32).to_le_bytes());
            body.extend((size as u32).to_le_bytes());
            body.extend(extra);
            body
        };
        let notify = u64::from(NOTIFY_STEP) * self.device.queues().len() as u64;
        let mut capabilities = vec![
            place(1, COMMON, COMMON_SIZE as u64, &[]),
            place(2, NOTIFY, notify, &NOTIFY_STEP.to_le_bytes()),
            place(3, ISR, 1, &[]),
            place(4, CONFIG, CONFIG_SIZE, &[]),
        ];
        if let Some((id, shared)) = self.device.shared_memory() {
            const SHARED_MEMORY: u8 = 8;
            let (size, start_high) = (shared.size(), [0; 4]);
            let high = [start_high, ((size >> 32) as u32).to_le_bytes()].concat();
            let mut body = place(SHARED_MEMORY, 0, size & 0xffff_ffff, &high);
            // In BAR 2.
            body[2] = 2;
            body[3] = id;
            capabilities.push(body);
        }
        capabilities
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::atomic::fence;
    use vm_memory::{Bytes, GuestAddress};

    /// A small driver.
    pub struct Driver<D> {
        pub pci: VirtioPci<D>,
        pub memory: Arc<GuestMemoryMmap>,
        sent: u16,
        seen: u16,
        answers: HashMap<u16, Vec<u8>>,
        /// Whether to notify the device only when it asked for that.
        has_event_index: bool,
    }

    pub const RAM: usize = 64 << 20;
    const REQUEST: u64 = 0x1_0000;
    const ANSWER: u64 = 0x20_0000;
    const QUEUE_SIZE: u16 = 16;
    /// How many requests can wait at a time.
    const SLOTS: u16 = QUEUE_SIZE / 2;

    #[derive(Default)]
    pub struct Silent;
    impl Interrupts for Silent {
        fn set_line(&self, _: u32, _: bool) {}
        fn send_message(&self, _: u64, _: u32) {}
    }

    impl<D: VirtioDevice> Driver<D> {
        pub fn new(device: D) -> Self {
            let memory = GuestMemoryMmap::from_ranges(&[(GuestAddress(0), RAM)]);
            Self::with_memory(device, Arc::new(memory.unwrap()))
        }

        pub fn with_memory(device: D, memory: Arc<GuestMemoryMmap>) -> Self {
            Self {
                pci: VirtioPci::new(Arc::new(device), memory.clone(), Arc::new(Silent)),
                memory,
                sent: 0,
                seen: 0,
                answers: HashMap::new(),
                has_event_index: false,
            }
        }

        pub fn set<const N: usize>(&self, at: u64, value: [u8; N]) {
            self.pci.write(at, &value);
        }

        pub fn get<const N: usize>(&self, at: u64) -> [u8; N] {
            let mut value = [0; N];
            self.pci.read(at, &mut value);
            value
        }

        pub fn device(&self) -> &D {
            &self.pci.device
        }

        pub fn status(&self) -> u8 {
            self.get::<1>(20)[0]
        }

        /// Where a queue's three parts are.
        fn places(queue: u16) -> [u64; 3] {
            let start = 0x1000 + u64::from(queue) * 0x1000;
            [start, start + 0x400, start + 0x800]
        }

        pub fn start(&mut self, features: u64) {
            self.set(20, [0]);
            self.sent = 0;
            self.seen = 0;
            self.answers.clear();
            self.set(20, [1]);
            self.set(20, [3]);
            self.has_event_index = features & RING_EVENT_INDEX != 0;
            for half in 0..2 {
                self.set(8, u32::to_le_bytes(half));
                let accepted = (features | VERSION_1) >> (32 * half);
                self.set(12, (accepted as u32).to_le_bytes());
            }
            self.set(20, [3 | FEATURES_OK]);
            assert_eq!(self.status(), 3 | FEATURES_OK);
            for queue in 0..self.pci.device.queues().len() as u16 {
                self.memory
                    .write_slice(&[0; 0x1000], GuestAddress(Self::places(queue)[0]))
                    .unwrap();
                self.set(22, queue.to_le_bytes());
                self.set(24, QUEUE_SIZE.to_le_bytes());
                for (i, place) in Self::places(queue).into_iter().enumerate() {
                    self.set(32 + 8 * i as u64, place.to_le_bytes());
                }
                self.set(28, 1u16.to_le_bytes());
            }
            self.set(20, [3 | FEATURES_OK | DRIVER_OK]);
        }

        /// Sends a request in the first queue, and waits for the answer.
        pub fn ask(&mut self, request: &[u8]) -> Vec<u8> {
            let sent = self.send(request);
            for _ in 0..20_000 {
                if let Some(answer) = self.answer(sent) {
                    return answer;
                }
                std::thread::sleep(std::time::Duration::from_micros(100));
            }
            panic!("no answer");
        }

        /// Sends a request in the first queue. Only a few can wait for their answers at a time.
        pub fn send(&mut self, request: &[u8]) -> u16 {
            let [descriptors, driver, device] = Self::places(0);
            let write = |at: u64, bytes: &[u8]| {
                self.memory.write_slice(bytes, GuestAddress(at)).unwrap();
            };
            let slot = self.sent % SLOTS;
            let first = 2 * slot;
            let place = REQUEST + u64::from(slot) * 0x1_0000;
            write(place, request);
            for (i, (address, len, flags)) in [
                (place, request.len(), 1u16),
                (ANSWER + u64::from(slot) * 0x1000, 0x1000, 2),
            ]
            .into_iter()
            .enumerate()
            {
                let mut descriptor = address.to_le_bytes().to_vec();
                descriptor.extend((len as u32).to_le_bytes());
                descriptor.extend(flags.to_le_bytes());
                descriptor.extend((first + 1).to_le_bytes());
                write(
                    descriptors + 16 * (u64::from(first) + i as u64),
                    &descriptor,
                );
            }
            let entry = driver + 4 + 2 * u64::from(self.sent % QUEUE_SIZE);
            write(entry, &first.to_le_bytes());
            self.sent = self.sent.wrapping_add(1);
            write(driver + 2, &self.sent.to_le_bytes());
            fence(Ordering::SeqCst);
            let wanted = device + 4 + 8 * u64::from(QUEUE_SIZE);
            let wanted = self.memory.read_obj::<u16>(GuestAddress(wanted)).unwrap();
            if !self.has_event_index || wanted == self.sent.wrapping_sub(1) {
                self.set(NOTIFY, [0; 4]);
            }
            slot
        }

        /// The answer to a request, if it is there.
        pub fn answer(&mut self, slot: u16) -> Option<Vec<u8>> {
            let device = Self::places(0)[2];
            let read = |at: u64| self.memory.read_obj::<u16>(GuestAddress(at)).unwrap();
            while self.seen != read(device + 2) {
                let used = device + 4 + 8 * u64::from(self.seen % QUEUE_SIZE);
                let slot = read(used) / 2;
                let mut answer = vec![0; read(used + 4).into()];
                let place = ANSWER + u64::from(slot) * 0x1000;
                self.memory
                    .read_slice(&mut answer, GuestAddress(place))
                    .unwrap();
                self.answers.insert(slot, answer);
                self.seen = self.seen.wrapping_add(1);
            }
            self.answers.remove(&slot)
        }
    }

    #[derive(Default)]
    struct Nothing(Mutex<Vec<&'static str>>);
    impl VirtioDevice for Nothing {
        fn identity(&self) -> Identity {
            Identity::new(VENDOR, FIRST_DEVICE, [0xff, 0, 0])
        }
        fn features(&self) -> u64 {
            0b101
        }
        fn queues(&self) -> &[u16] {
            &[64, 16]
        }
        fn read_config(&self, _: u64, data: &mut [u8]) {
            data.fill(7);
        }
        fn write_config(&self, _: u64, _: &[u8]) {}
        fn start(&self, _: Session) {
            self.0.lock().unwrap().push("start");
        }
        fn stop(&self) {
            self.0.lock().unwrap().push("stop");
        }
        fn notify(&self) {
            self.0.lock().unwrap().push("notify");
        }
    }

    #[test]
    fn starts_and_stops() {
        let mut driver = Driver::new(Nothing::default());
        assert_eq!(driver.get(18), 2u16.to_le_bytes());
        assert_eq!(driver.get::<4>(4), (0b101 | 3u32 << 28).to_le_bytes());
        driver.start(0b100);
        driver.set(NOTIFY + 4, [1, 0]);
        assert_eq!(driver.get::<2>(CONFIG + 3), [7, 7]);
        driver.set(20, [0]);
        assert_eq!(driver.status(), 0);
        let events = driver.pci.device.0.lock().unwrap();
        assert_eq!(*events, ["stop", "start", "notify", "stop"]);
    }

    #[test]
    fn refuses_unknown_features() {
        let driver = Driver::new(Nothing::default());
        for features in [0b10 | VERSION_1, 0b100] {
            driver.set(20, [0]);
            for half in 0..2 {
                driver.set(8, u32::to_le_bytes(half));
                driver.set(12, ((features >> (32 * half)) as u32).to_le_bytes());
            }
            driver.set(20, [3 | FEATURES_OK]);
            assert_eq!(driver.status(), 3);
            driver.set(20, [3 | FEATURES_OK | DRIVER_OK]);
            assert_eq!(driver.status(), 3);
        }
        assert!(!driver.pci.device.0.lock().unwrap().contains(&"start"));
    }

    #[test]
    fn survives_odd_accesses() {
        let driver = Driver::new(Nothing::default());
        let mut seed = 5u64;
        for _ in 0..100_000 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            let (at, len) = ((seed >> 8) % 0x48, 1 << (seed % 4));
            driver.pci.write(at, &(seed >> 20).to_le_bytes()[..len]);
            driver.pci.read((seed >> 40) % REGION, &mut [0; 8][..len]);
        }
    }
}
