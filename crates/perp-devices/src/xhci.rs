//! A USB 3 host controller (xHCI 1.0) with a few devices plugged in.
//!
//! The guest puts work into rings in its memory and rings a doorbell. One worker thread carries it
//! out, one transfer at a time, and reports through the event ring. All devices are high-speed
//! USB 2 devices, which costs nothing as nothing here has a real bus speed.

use crate::msix::Msix;
use crate::pci::{Identity, PciDevice};
use crate::usb::{Refusal, Setup, UsbDevice};
use crate::{Interrupts, reply, value_of};
use std::collections::VecDeque;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::Instant;
use vm_memory::{Bytes, GuestAddress, GuestMemoryMmap};

const REGION_SIZE: u64 = 0x4000;
const OPERATIONAL: u64 = 0x40;
const PORTS: u64 = 0x440;
const EXTENDED: u64 = 0x600;
const RUNTIME: u64 = 0x1000;
const INTERRUPTER: u64 = RUNTIME + 0x20;
const DOORBELLS: u64 = 0x2000;
const MSIX_TABLE: u32 = 0x3000;
const MSIX_PENDING: u32 = 0x3800;

/// Ports 1 to 8 are for USB 2, and 9 to 16 for USB 3, where nothing is ever plugged in.
const PORTS_PER_SPEED: u8 = 8;
const PORT_COUNT: u8 = 2 * PORTS_PER_SPEED;
const SLOTS: u8 = 16;
const MAX_EVENT_SEGMENTS_SHIFT: u32 = 4;

/// Limits on what one transfer may ask for, so that a guest cannot make us use endless memory.
const MAX_TRANSFER_BLOCKS: usize = 4096;
const MAX_TRANSFER: usize = 16 << 20;

const COMMAND_RUN: u32 = 1;
const COMMAND_RESET: u32 = 1 << 1;
const COMMAND_INTERRUPTS: u32 = 1 << 2;
const COMMAND_RESTORE: u32 = 1 << 9;

const STATUS_HALTED: u32 = 1;
const STATUS_ERROR: u32 = 1 << 2;
const STATUS_EVENT: u32 = 1 << 3;
const STATUS_PORT_CHANGE: u32 = 1 << 4;
const STATUS_RESTORE_ERROR: u32 = 1 << 10;

const PORT_CONNECTED: u32 = 1;
const PORT_ENABLED: u32 = 1 << 1;
const PORT_RESET: u32 = 1 << 4;
const PORT_LINK: u32 = 0xf << 5;
const PORT_POWER: u32 = 1 << 9;
const PORT_HIGH_SPEED: u32 = 3 << 10;
const PORT_LINK_WRITE: u32 = 1 << 16;
const PORT_CONNECT_CHANGE: u32 = 1 << 17;
const PORT_RESET_CHANGE: u32 = 1 << 21;
const PORT_LINK_CHANGE: u32 = 1 << 22;
const PORT_CHANGES: u32 = 0x7f << 17;
const PORT_WAKE: u32 = 0x7 << 25;

const LINK_ON: u32 = 0;
const LINK_SUSPENDED: u32 = 3;
const LINK_NOTHING: u32 = 5;
const LINK_POLLING: u32 = 7;
const LINK_RESUME: u32 = 15;

/// How a command or transfer ended.
type Code = u8;
const SUCCESS: Code = 1;
const DATA_BUFFER_ERROR: Code = 2;
const TRB_ERROR: Code = 5;
const STALL: Code = 6;
const NO_SLOTS: Code = 9;
const SLOT_NOT_ENABLED: Code = 11;
const ENDPOINT_NOT_ENABLED: Code = 12;
const SHORT_PACKET: Code = 13;
const PARAMETER_ERROR: Code = 17;
const CONTEXT_STATE_ERROR: Code = 19;
const COMMAND_RING_STOPPED: Code = 24;
const STOPPED: Code = 26;

/// Kinds of ring entries.
mod kind {
    pub const NORMAL: u8 = 1;
    pub const SETUP: u8 = 2;
    pub const DATA: u8 = 3;
    pub const STATUS: u8 = 4;
    pub const LINK: u8 = 6;
    pub const EVENT_DATA: u8 = 7;
    pub const NO_OP: u8 = 8;
    pub const ENABLE_SLOT: u8 = 9;
    pub const DISABLE_SLOT: u8 = 10;
    pub const ADDRESS_DEVICE: u8 = 11;
    pub const CONFIGURE_ENDPOINT: u8 = 12;
    pub const EVALUATE_CONTEXT: u8 = 13;
    pub const RESET_ENDPOINT: u8 = 14;
    pub const STOP_ENDPOINT: u8 = 15;
    pub const SET_DEQUEUE: u8 = 16;
    pub const RESET_DEVICE: u8 = 17;
    pub const NO_OP_COMMAND: u8 = 23;
    pub const TRANSFER_EVENT: u8 = 32;
    pub const COMMAND_EVENT: u8 = 33;
    pub const PORT_EVENT: u8 = 34;
}

/// A transfer request block: one entry of a ring.
#[derive(Debug, Clone, Copy, Default)]
struct Trb {
    parameter: u64,
    status: u32,
    control: u32,
}

impl Trb {
    fn new(bytes: [u8; 16]) -> Self {
        Self {
            parameter: value_of(&bytes[..8]),
            status: value_of(&bytes[8..12]) as u32,
            control: value_of(&bytes[12..]) as u32,
        }
    }
    fn kind(&self) -> u8 {
        (self.control >> 10 & 0x3f) as u8
    }
    fn bit(&self, bit: u32) -> bool {
        self.control >> bit & 1 != 0
    }
    /// For links: the ring's producer changes its cycle bit here.
    fn toggles_cycle(&self) -> bool {
        self.bit(1)
    }
    fn interrupts_when_short(&self) -> bool {
        self.bit(2)
    }
    fn is_chained(&self) -> bool {
        self.bit(4)
    }
    fn interrupts_when_done(&self) -> bool {
        self.bit(5)
    }
    fn holds_data_itself(&self) -> bool {
        self.bit(6)
    }
    fn len(&self) -> usize {
        match self.kind() {
            kind::NORMAL | kind::DATA => (self.status & 0x1_ffff) as usize,
            _ => 0,
        }
    }
    fn slot(&self) -> u8 {
        (self.control >> 24) as u8
    }
    fn endpoint(&self) -> u8 {
        (self.control >> 16 & 0x1f) as u8
    }
}

/// Our place in a ring that the guest fills.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Ring {
    at: u64,
    cycle: bool,
}

impl Ring {
    /// Decodes a pointer with the cycle bit in bit 0.
    fn new(pointer: u64) -> Self {
        Self {
            at: pointer & !0xf,
            cycle: pointer & 1 != 0,
        }
    }

    fn pointer(self) -> u64 {
        self.at | u64::from(self.cycle)
    }

    /// The entry at our place, once the guest has added it. Fails if it is not in memory.
    fn read(&self, memory: &GuestMemoryMmap) -> Option<Option<Trb>> {
        // The guest writes the word with the cycle bit after all others, maybe right now, so we
        // have to read it first. Otherwise we could see that the entry is there, but still have
        // the rest from what was there before.
        let last = GuestAddress(self.at.checked_add(12)?);
        let control = u32::from_le(memory.load(last, Ordering::Acquire).ok()?);
        if (control & 1 != 0) != self.cycle {
            return Some(None);
        }
        let mut bytes = [0; 16];
        memory
            .read_slice(&mut bytes[..12], GuestAddress(self.at))
            .ok()?;
        bytes[12..].copy_from_slice(&control.to_le_bytes());
        Some(Some(Trb::new(bytes)))
    }

    /// The next entry and where it was, following links. `None` if the guest has not added one.
    fn next(&mut self, memory: &GuestMemoryMmap) -> Result<Option<(u64, Trb)>, Code> {
        const MAX_LINKS: usize = 16;
        for _ in 0..MAX_LINKS {
            let Some(trb) = self.read(memory).ok_or(TRB_ERROR)? else {
                return Ok(None);
            };
            if trb.kind() == kind::LINK {
                self.at = trb.parameter & !0xf;
                self.cycle ^= trb.toggles_cycle();
                continue;
            }
            let at = self.at;
            self.at = at.checked_add(16).ok_or(TRB_ERROR)?;
            return Ok(Some((at, trb)));
        }
        Err(TRB_ERROR)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum EndpointState {
    Running = 1,
    Halted = 2,
    Stopped = 3,
}

struct Endpoint {
    ring: Ring,
    state: EndpointState,
    /// The doorbell rang, and the ring did not run dry since.
    pending: bool,
    /// The device was asked for the next transfer, but was not ready.
    waiting: bool,
}

impl Endpoint {
    fn new(ring: Ring) -> Self {
        Self {
            ring,
            state: EndpointState::Running,
            pending: false,
            waiting: false,
        }
    }
}

#[derive(Default)]
struct Slot {
    enabled: bool,
    /// Index of the port that the device is on, once it has an address.
    port: Option<usize>,
    /// By number: 1 for control, then 2n for OUT and 2n+1 for IN.
    endpoints: [Option<Endpoint>; 32],
    setup: Option<Setup>,
    /// What the host sent for the current control request.
    sent: Vec<u8>,
}

struct Port {
    device: Option<Box<dyn UsbDevice>>,
    status: u32,
}

impl Port {
    fn new(device: Option<Box<dyn UsbDevice>>) -> Self {
        let mut port = Self { device, status: 0 };
        port.disconnect_and_connect();
        port
    }

    /// Goes back to how things are at power-on.
    fn disconnect_and_connect(&mut self) {
        self.status = PORT_POWER
            | match &mut self.device {
                Some(device) => {
                    device.reset();
                    PORT_CONNECTED | PORT_CONNECT_CHANGE | PORT_HIGH_SPEED | LINK_POLLING << 5
                }
                None => LINK_NOTHING << 5,
            };
    }

    fn link(&self) -> u32 {
        (self.status & PORT_LINK) >> 5
    }

    fn set_link(&mut self, link: u32) {
        self.status = self.status & !PORT_LINK | link << 5;
    }

    /// Returns whether the guest should hear about a change.
    fn write(&mut self, value: u32) -> bool {
        self.status &= !(value & PORT_CHANGES);
        self.status = self.status & !PORT_WAKE | value & PORT_WAKE;
        if value & PORT_ENABLED != 0 {
            self.status &= !PORT_ENABLED;
        }
        let Some(device) = &mut self.device else {
            return false;
        };
        if value & PORT_RESET != 0 {
            device.reset();
            self.status |= PORT_ENABLED | PORT_RESET_CHANGE;
            self.set_link(LINK_ON);
            return true;
        }
        if value & PORT_LINK_WRITE != 0 && self.status & PORT_ENABLED != 0 {
            let old = self.link();
            match (value & PORT_LINK) >> 5 {
                LINK_ON => {
                    self.set_link(LINK_ON);
                    if matches!(old, LINK_SUSPENDED | LINK_RESUME) {
                        self.status |= PORT_LINK_CHANGE;
                        return true;
                    }
                }
                link @ (LINK_SUSPENDED | LINK_RESUME) => self.set_link(link),
                _ => {}
            }
        }
        false
    }
}

/// Our place in the ring where we report to the guest, which can have several segments.
#[derive(Default)]
struct EventRing {
    segments: u32,
    table: u64,
    dequeue: u64,
    busy: bool,
    segment: u32,
    index: u32,
    cycle: bool,
    /// Events that did not fit. While there are any, nothing else runs.
    waiting: VecDeque<Trb>,
}

impl EventRing {
    fn segment(&self, memory: &GuestMemoryMmap, segment: u32) -> Option<(u64, u32)> {
        let mut entry = [0; 16];
        let at = self.table.checked_add(u64::from(segment) * 16)?;
        memory.read_slice(&mut entry, GuestAddress(at)).ok()?;
        let size = value_of(&entry[8..10]) as u32;
        (size >= 16).then_some((value_of(&entry[..8]) & !0x3f, size))
    }

    /// Adds an event. Returns false if the ring is full, or nothing if it is unusable.
    fn push(&mut self, memory: &GuestMemoryMmap, mut event: Trb) -> Option<bool> {
        let (base, size) = self.segment(memory, self.segment)?;
        if self.index >= size {
            return None;
        }
        let at = base.checked_add(u64::from(self.index) * 16)?;
        let (mut segment, mut index, mut cycle) = (self.segment, self.index + 1, self.cycle);
        if index == size {
            (segment, index) = (segment + 1, 0);
            if segment >= self.segments {
                segment = 0;
                cycle = !cycle;
            }
        }
        let next = self
            .segment(memory, segment)?
            .0
            .checked_add(u64::from(index) * 16)?;
        if next == self.dequeue {
            return Some(false);
        }
        event.control = event.control & !1 | u32::from(self.cycle);
        let mut bytes = [0; 12];
        bytes[..8].copy_from_slice(&event.parameter.to_le_bytes());
        bytes[8..].copy_from_slice(&event.status.to_le_bytes());
        memory.write_slice(&bytes, GuestAddress(at)).ok()?;
        // The guest looks at the cycle bit in the last word to see whether the event is there.
        let control = GuestAddress(at.checked_add(12)?);
        memory
            .store(event.control.to_le(), control, Ordering::Release)
            .ok()?;
        (self.segment, self.index, self.cycle) = (segment, index, cycle);
        Some(true)
    }

    /// Whether the guest has seen all events.
    fn is_empty(&self, memory: &GuestMemoryMmap) -> bool {
        let at = self.segment(memory, self.segment);
        at.is_none_or(|(base, _)| base.wrapping_add(u64::from(self.index) * 16) == self.dequeue)
    }
}

struct State {
    command: u32,
    status: u32,
    notifications: u32,
    config: u32,
    contexts: u64,
    commands: Ring,
    commands_running: bool,
    commands_pending: bool,
    interrupt_enabled: bool,
    interrupt_pending: bool,
    moderation: u32,
    events: EventRing,
    ports: Vec<Port>,
    slots: Vec<Slot>,
    stopping: bool,
}

struct Shared {
    memory: Arc<GuestMemoryMmap>,
    msix: Arc<Msix>,
    state: Mutex<State>,
    work: Condvar,
    started: Instant,
}

pub struct Xhci {
    shared: Arc<Shared>,
    worker: Option<JoinHandle<()>>,
}

impl Xhci {
    /// Plugs `devices` into the first ports, in order. There is room for eight.
    pub fn new(
        memory: Arc<GuestMemoryMmap>,
        devices: Vec<Box<dyn UsbDevice>>,
        interrupts: Arc<dyn Interrupts>,
    ) -> std::io::Result<Self> {
        assert!(
            devices.len() <= PORTS_PER_SPEED.into(),
            "too many USB devices"
        );
        let devices = devices
            .into_iter()
            .map(Some)
            .chain(std::iter::repeat_with(|| None));
        let shared = Arc::new(Shared {
            memory,
            msix: Arc::new(Msix::new(1, interrupts.clone())),
            state: Mutex::new(State::new(
                devices.take(PORT_COUNT.into()).map(Port::new).collect(),
            )),
            work: Condvar::new(),
            started: Instant::now(),
        });
        let worker = std::thread::Builder::new().name("usb".into()).spawn({
            let shared = shared.clone();
            move || {
                interrupts.hurry();
                shared.work();
            }
        })?;
        Ok(Self {
            shared,
            worker: Some(worker),
        })
    }

    /// Hands a report to the device on `port`, counted from 0.
    pub fn input(&self, port: usize, report: &[u8]) {
        let mut state = self.shared.lock();
        let Some(Port {
            device: Some(device),
            ..
        }) = state.ports.get_mut(port)
        else {
            return;
        };
        device.input(report);
        self.wake_port(&mut state, port);
    }

    /// Says that the device on `port` has something new to send, without any input from here.
    pub fn wake(&self, port: usize) {
        let mut state = self.shared.lock();
        if port < state.ports.len() {
            self.wake_port(&mut state, port);
        }
    }

    fn wake_port(&self, state: &mut State, port: usize) {
        let link = &mut state.ports[port];
        if link.link() == LINK_SUSPENDED {
            // Wakes the port up. The guest takes it from there.
            link.set_link(LINK_RESUME);
            link.status |= PORT_LINK_CHANGE;
            self.shared.report_port(state, port);
        }
        for slot in state
            .slots
            .iter_mut()
            .filter(|slot| slot.port == Some(port))
        {
            for endpoint in slot.endpoints.iter_mut().flatten() {
                endpoint.waiting = false;
            }
        }
        self.shared.work.notify_all();
    }
}

impl Drop for Xhci {
    fn drop(&mut self) {
        self.shared.lock().stopping = true;
        self.shared.work.notify_all();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl PciDevice for Xhci {
    fn identity(&self) -> Identity {
        // QEMU's xHCI controller. Drivers go by the class: serial bus, USB, xHCI.
        Identity::new(0x1b36, 0x000d, [0x0c, 0x03, 0x30])
    }

    fn region_size(&self) -> u64 {
        REGION_SIZE
    }

    fn msix(&self) -> Option<(&Arc<Msix>, u32, u32)> {
        Some((&self.shared.msix, MSIX_TABLE, MSIX_PENDING))
    }

    fn read(&self, offset: u64, data: &mut [u8]) {
        let state = self.shared.lock();
        let word = |at| u64::from(self.shared.register(&state, at));
        // Registers are 32 bits wide, but may be read in smaller or larger pieces.
        let aligned = offset & !3;
        let value = word(aligned) | word(aligned + 4) << 32;
        reply(data, value >> (8 * (offset - aligned)));
    }

    fn write(&self, offset: u64, data: &[u8]) {
        if !matches!((data.len(), offset % 8), (4, 0 | 4) | (8, 0)) {
            return;
        }
        let mut state = self.shared.lock();
        for (i, word) in data.as_chunks::<4>().0.iter().enumerate() {
            let value = u32::from_le_bytes(*word);
            self.shared
                .set_register(&mut state, offset + 4 * i as u64, value);
        }
        self.shared.work.notify_all();
    }
}

impl State {
    fn new(ports: Vec<Port>) -> Self {
        Self {
            command: 0,
            status: STATUS_HALTED,
            notifications: 0,
            config: 0,
            contexts: 0,
            commands: Ring::default(),
            commands_running: false,
            commands_pending: false,
            interrupt_enabled: false,
            interrupt_pending: false,
            moderation: 4000,
            events: EventRing::default(),
            ports,
            slots: (0..=SLOTS).map(|_| Slot::default()).collect(),
            stopping: false,
        }
    }

    fn reset(&mut self) {
        let mut ports = std::mem::take(&mut self.ports);
        ports.iter_mut().for_each(Port::disconnect_and_connect);
        *self = Self {
            stopping: self.stopping,
            ..Self::new(ports)
        };
    }

    fn is_running(&self) -> bool {
        self.command & COMMAND_RUN != 0 && self.status & STATUS_ERROR == 0
    }

    fn slot(&mut self, number: u8) -> Result<&mut Slot, Code> {
        let slot = self.slots.get_mut(usize::from(number));
        slot.filter(|slot| slot.enabled).ok_or(SLOT_NOT_ENABLED)
    }
}

fn low(old: u64, value: u32) -> u64 {
    old & !0xffff_ffff | u64::from(value)
}

fn high(old: u64, value: u32) -> u64 {
    old & 0xffff_ffff | u64::from(value) << 32
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn register(&self, state: &State, at: u64) -> u32 {
        const VERSION: u32 = 0x0100;
        match at {
            0x00 => VERSION << 16 | OPERATIONAL as u32,
            // Ports, interrupters and slots.
            0x04 => u32::from(PORT_COUNT) << 24 | 1 << 8 | u32::from(SLOTS),
            0x08 => MAX_EVENT_SEGMENTS_SHIFT << 4,
            // 64-bit addresses, and where the extended capabilities are.
            0x10 => (EXTENDED as u32 / 4) << 16 | 1,
            0x14 => DOORBELLS as u32,
            0x18 => RUNTIME as u32,

            0x40 => state.command,
            0x44 => state.status,
            // 4 KiB pages.
            0x48 => 1,
            0x54 => state.notifications,
            0x58 => u32::from(state.commands_running) << 3,
            0x70 => state.contexts as u32,
            0x74 => (state.contexts >> 32) as u32,
            0x78 => state.config,

            PORTS..EXTENDED if at.is_multiple_of(16) => state
                .ports
                .get(((at - PORTS) / 16) as usize)
                .map_or(0, |port| port.status),

            // Which ports speak which protocol: USB 2.0 first, then 3.0.
            0x600 => 0x0200 << 16 | 4 << 8 | 2,
            0x610 => 0x0300 << 16 | 2,
            0x604 | 0x614 => u32::from_le_bytes(*b"USB "),
            0x608 => u32::from(PORTS_PER_SPEED) << 8 | 1,
            0x618 => u32::from(PORTS_PER_SPEED) << 8 | u32::from(PORTS_PER_SPEED + 1),

            // Time in units of 125 microseconds.
            RUNTIME => (self.started.elapsed().as_micros() / 125) as u32 & 0x3fff,
            INTERRUPTER => {
                u32::from(state.interrupt_enabled) << 1 | u32::from(state.interrupt_pending)
            }
            0x1024 => state.moderation,
            0x1028 => state.events.segments,
            0x1030 => state.events.table as u32,
            0x1034 => (state.events.table >> 32) as u32,
            0x1038 => state.events.dequeue as u32 | u32::from(state.events.busy) << 3,
            0x103c => (state.events.dequeue >> 32) as u32,
            _ => 0,
        }
    }

    fn set_register(&self, state: &mut State, at: u64, value: u32) {
        match at {
            0x40 => self.set_command(state, value),
            0x44 => {
                state.status &=
                    !(value & (STATUS_EVENT | STATUS_PORT_CHANGE | STATUS_RESTORE_ERROR));
            }
            0x54 => state.notifications = value & 0xffff,
            0x58 => {
                const STOP: u32 = 0b110;
                if !state.commands_running {
                    let pointer = low(state.commands.pointer(), value & !0b11_1110);
                    state.commands = Ring::new(pointer);
                } else if value & STOP != 0 {
                    state.commands_running = false;
                    state.commands_pending = false;
                    let at = state.commands.at;
                    self.report_command(state, at, COMMAND_RING_STOPPED, 0);
                }
            }
            0x5c if !state.commands_running => {
                state.commands = Ring::new(high(state.commands.pointer(), value));
            }
            0x70 => state.contexts = low(state.contexts, value & !0x3f),
            0x74 => state.contexts = high(state.contexts, value),
            0x78 => state.config = value & 0xff,
            PORTS..EXTENDED if at.is_multiple_of(16) => {
                let port = ((at - PORTS) / 16) as usize;
                if state
                    .ports
                    .get_mut(port)
                    .is_some_and(|port| port.write(value))
                {
                    self.report_port(state, port);
                }
            }
            INTERRUPTER => {
                state.interrupt_pending &= value & 1 == 0;
                state.interrupt_enabled = value & 2 != 0;
                self.interrupt(state);
            }
            0x1024 => state.moderation = value,
            0x1028 => state.events.segments = (value & 0xffff).min(1 << MAX_EVENT_SEGMENTS_SHIFT),
            0x1030 => state.events.table = low(state.events.table, value & !0x3f),
            0x1034 => {
                // Writing the table's address starts the ring from its beginning.
                state.events.table = high(state.events.table, value);
                (state.events.segment, state.events.index) = (0, 0);
                state.events.cycle = true;
            }
            0x1038 => {
                state.events.dequeue = low(state.events.dequeue, value & !0xf);
                if value & 1 << 3 != 0 {
                    state.events.busy = false;
                }
                self.event_seen(state);
            }
            0x103c => {
                state.events.dequeue = high(state.events.dequeue, value);
                self.event_seen(state);
            }
            DOORBELLS => {
                if state.is_running() {
                    state.commands_running = true;
                    state.commands_pending = true;
                }
            }
            DOORBELLS..0x3000 if state.is_running() => {
                let slot = u8::try_from((at - DOORBELLS) / 4).unwrap_or(0);
                let Ok(slot_state) = state.slot(slot) else {
                    return;
                };
                let number = value as u8 & 0x1f;
                if let Some(endpoint) = &mut slot_state.endpoints[usize::from(number)]
                    && endpoint.state != EndpointState::Halted
                {
                    let was_stopped = endpoint.state == EndpointState::Stopped;
                    endpoint.state = EndpointState::Running;
                    endpoint.pending = true;
                    endpoint.waiting = false;
                    if was_stopped {
                        let _ = self.save_endpoint(state, slot, number);
                    }
                }
            }
            _ => {}
        }
    }

    fn set_command(&self, state: &mut State, value: u32) {
        if value & COMMAND_RESET != 0 {
            return state.reset();
        }
        if value & COMMAND_RESTORE != 0 {
            // We keep nothing while the guest sleeps, and say so. It then starts us afresh.
            state.status |= STATUS_RESTORE_ERROR;
        }
        state.command = value & 0b1111;
        if value & COMMAND_RUN != 0 {
            state.status &= !STATUS_HALTED;
        } else {
            state.status |= STATUS_HALTED;
            state.commands_running = false;
        }
        self.interrupt(state);
    }

    // Events

    /// Something that we need from the guest is not there. The controller stops until a reset.
    fn fail(&self, state: &mut State) {
        state.status |= STATUS_ERROR | STATUS_HALTED;
    }

    fn report(&self, state: &mut State, event: Trb) {
        if state.status & STATUS_ERROR != 0 {
            return;
        }
        state.events.waiting.push_back(event);
        self.deliver_events(state);
    }

    fn deliver_events(&self, state: &mut State) {
        while let Some(event) = state.events.waiting.front().copied() {
            match state.events.push(&self.memory, event) {
                Some(true) => {}
                Some(false) => break,
                None => return self.fail(state),
            }
            state.events.waiting.pop_front();
            state.status |= STATUS_EVENT;
            state.interrupt_pending = true;
        }
        self.interrupt(state);
    }

    /// The guest moved its place in the event ring, so there may be room again.
    fn event_seen(&self, state: &mut State) {
        if !state.events.waiting.is_empty() {
            self.deliver_events(state);
        } else if !state.events.busy
            && state.is_running()
            && state.events.segments > 0
            && !state.events.is_empty(&self.memory)
        {
            state.interrupt_pending = true;
            self.interrupt(state);
        }
    }

    fn interrupt(&self, state: &mut State) {
        if state.interrupt_pending
            && state.interrupt_enabled
            && !state.events.busy
            && state.command & COMMAND_INTERRUPTS != 0
        {
            // The guest says when it is done with the events, which allows the next interrupt.
            state.events.busy = true;
            state.interrupt_pending = false;
            self.msix.trigger(0);
        }
    }

    fn report_command(&self, state: &mut State, at: u64, code: Code, slot: u8) {
        let event = Trb {
            parameter: at,
            status: u32::from(code) << 24,
            control: u32::from(kind::COMMAND_EVENT) << 10 | u32::from(slot) << 24,
        };
        self.report(state, event);
    }

    fn report_port(&self, state: &mut State, port: usize) {
        state.status |= STATUS_PORT_CHANGE;
        if state.is_running() {
            let event = Trb {
                parameter: (port as u64 + 1) << 24,
                status: u32::from(SUCCESS) << 24,
                control: u32::from(kind::PORT_EVENT) << 10,
            };
            self.report(state, event);
        }
    }

    fn report_transfer(
        &self,
        state: &mut State,
        (slot, endpoint): (u8, u8),
        (parameter, is_data): (u64, bool),
        length: u32,
        code: Code,
    ) {
        let event = Trb {
            parameter,
            status: length & 0xff_ffff | u32::from(code) << 24,
            control: u32::from(kind::TRANSFER_EVENT) << 10
                | u32::from(is_data) << 2
                | u32::from(endpoint) << 16
                | u32::from(slot) << 24,
        };
        self.report(state, event);
    }

    // Work

    fn work(&self) {
        let mut state = self.lock();
        while !state.stopping {
            if self.step(&mut state) {
                // Lets vCPUs have a turn with the registers.
                drop(state);
                state = self.lock();
            } else {
                state = self
                    .work
                    .wait(state)
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
            }
        }
    }

    /// Does one piece of work. Returns false if there is nothing to do.
    fn step(&self, state: &mut State) -> bool {
        if !state.is_running() || !state.events.waiting.is_empty() {
            return false;
        }
        if state.commands_pending {
            match state.commands.next(&self.memory) {
                Ok(Some((at, trb))) => {
                    let mut slot = trb.slot();
                    let code = match self.run_command(state, &trb, &mut slot) {
                        Ok(()) => SUCCESS,
                        Err(code) => code,
                    };
                    self.report_command(state, at, code, slot);
                }
                Ok(None) => state.commands_pending = false,
                Err(_) => self.fail(state),
            }
            return true;
        }
        for slot in 1..=SLOTS {
            for number in 1..32 {
                let endpoint = &state.slots[usize::from(slot)].endpoints[usize::from(number)];
                let ready = endpoint.as_ref().is_some_and(|endpoint| {
                    endpoint.pending
                        && !endpoint.waiting
                        && endpoint.state == EndpointState::Running
                });
                if ready {
                    self.run_transfer(state, slot, number);
                    return true;
                }
            }
        }
        false
    }

    // Commands

    fn run_command(&self, state: &mut State, trb: &Trb, slot: &mut u8) -> Result<(), Code> {
        let number = trb.endpoint();
        match trb.kind() {
            kind::NO_OP_COMMAND => Ok(()),
            kind::ENABLE_SLOT => {
                let allowed = (state.config as usize).min(SLOTS.into());
                let free = (1..=allowed).find(|slot| !state.slots[*slot].enabled);
                *slot = free.ok_or(NO_SLOTS)? as u8;
                state.slots[usize::from(*slot)] = Slot {
                    enabled: true,
                    ..Slot::default()
                };
                Ok(())
            }
            kind::DISABLE_SLOT => {
                *state.slot(*slot)? = Slot::default();
                Ok(())
            }
            kind::ADDRESS_DEVICE => self.address_device(state, trb, *slot),
            kind::CONFIGURE_ENDPOINT => self.configure_endpoints(state, trb, *slot),
            kind::EVALUATE_CONTEXT => self.evaluate_context(state, trb, *slot),
            kind::RESET_ENDPOINT => {
                let endpoint = endpoint(state.slot(*slot)?, number)?;
                if endpoint.state != EndpointState::Halted {
                    return Err(CONTEXT_STATE_ERROR);
                }
                endpoint.state = EndpointState::Stopped;
                self.save_endpoint(state, *slot, number)
            }
            kind::STOP_ENDPOINT => self.stop_endpoint(state, *slot, number),
            kind::SET_DEQUEUE => {
                let endpoint = endpoint(state.slot(*slot)?, number)?;
                if endpoint.state != EndpointState::Stopped {
                    return Err(CONTEXT_STATE_ERROR);
                }
                endpoint.ring = Ring::new(trb.parameter);
                self.save_endpoint(state, *slot, number)
            }
            kind::RESET_DEVICE => {
                let slot_state = state.slot(*slot)?;
                let port = slot_state.port.ok_or(CONTEXT_STATE_ERROR)?;
                slot_state.endpoints[2..].fill_with(|| None);
                slot_state.setup = None;
                if let Some(device) = &mut state.ports[port].device {
                    device.reset();
                }
                self.disable_contexts(state, *slot, 2..32)?;
                const DEFAULT: u32 = 1;
                self.set_slot_state(state, *slot, DEFAULT, 0)
            }
            _ => Err(TRB_ERROR),
        }
    }

    /// Where the guest wants us to keep what it may know about a device.
    fn output_context(&self, state: &State, slot: u8) -> Result<u64, Code> {
        let entry = state
            .contexts
            .checked_add(u64::from(slot) * 8)
            .ok_or(PARAMETER_ERROR)?;
        let mut bytes = [0; 8];
        self.memory
            .read_slice(&mut bytes, GuestAddress(entry))
            .map_err(|_| PARAMETER_ERROR)?;
        Ok(u64::from_le_bytes(bytes) & !0x3f)
    }

    /// Reads entry `index` of a context: 32 bytes as 8 words.
    fn context(&self, base: u64, index: u8) -> Result<[u32; 8], Code> {
        let at = base
            .checked_add(u64::from(index) * 32)
            .ok_or(PARAMETER_ERROR)?;
        let mut bytes = [0; 32];
        self.memory
            .read_slice(&mut bytes, GuestAddress(at))
            .map_err(|_| PARAMETER_ERROR)?;
        Ok(std::array::from_fn(|i| {
            value_of(&bytes[4 * i..4 * i + 4]) as u32
        }))
    }

    fn set_context(&self, base: u64, index: u8, words: [u32; 8]) -> Result<(), Code> {
        let at = base
            .checked_add(u64::from(index) * 32)
            .ok_or(PARAMETER_ERROR)?;
        let bytes = words.map(u32::to_le_bytes);
        self.memory
            .write_slice(bytes.as_flattened(), GuestAddress(at))
            .map_err(|_| PARAMETER_ERROR)
    }

    fn set_slot_state(&self, state: &State, slot: u8, to: u32, address: u8) -> Result<(), Code> {
        let output = self.output_context(state, slot)?;
        let mut words = self.context(output, 0)?;
        words[3] = to << 27 | u32::from(address);
        self.set_context(output, 0, words)
    }

    fn disable_contexts(
        &self,
        state: &State,
        slot: u8,
        numbers: std::ops::Range<u8>,
    ) -> Result<(), Code> {
        let output = self.output_context(state, slot)?;
        numbers
            .into_iter()
            .try_for_each(|number| self.set_context(output, number, [0; 8]))
    }

    /// Tells the guest the state and place of an endpoint.
    fn save_endpoint(&self, state: &mut State, slot: u8, number: u8) -> Result<(), Code> {
        let output = self.output_context(state, slot)?;
        let endpoint = endpoint(state.slot(slot)?, number)?;
        let mut words = self.context(output, number)?;
        words[0] = words[0] & !0b111 | endpoint.state as u32;
        let pointer = endpoint.ring.pointer();
        (words[2], words[3]) = (pointer as u32, (pointer >> 32) as u32);
        self.set_context(output, number, words)
    }

    /// Takes over an endpoint's settings from the guest and starts it.
    fn start_endpoint(
        &self,
        state: &mut State,
        slot: u8,
        number: u8,
        output: u64,
        mut words: [u32; 8],
    ) -> Result<(), Code> {
        const MAX_STREAMS: u32 = 0x1f << 10;
        if words[0] & MAX_STREAMS != 0 {
            return Err(PARAMETER_ERROR);
        }
        words[0] = words[0] & !0b111 | EndpointState::Running as u32;
        self.set_context(output, number, words)?;
        let ring = Ring::new(u64::from(words[3]) << 32 | u64::from(words[2]));
        state.slot(slot)?.endpoints[usize::from(number)] = Some(Endpoint::new(ring));
        Ok(())
    }

    fn address_device(&self, state: &mut State, trb: &Trb, slot: u8) -> Result<(), Code> {
        state.slot(slot)?;
        let input = trb.parameter & !0xf;
        let output = self.output_context(state, slot)?;
        // The device and its control endpoint must both be described.
        if self.context(input, 0)?[1] & 0b11 != 0b11 {
            return Err(TRB_ERROR);
        }
        let mut words = self.context(input, 1)?;
        let port = (words[1] >> 16 & 0xff).checked_sub(1).ok_or(TRB_ERROR)? as usize;
        let is_ready = state
            .ports
            .get(port)
            .is_some_and(|port| port.device.is_some() && port.status & PORT_ENABLED != 0);
        let taken = state.slots.iter().enumerate();
        let mut taken = taken.filter(|(other, _)| *other != usize::from(slot));
        if !is_ready || taken.any(|(_, slot)| slot.port == Some(port)) {
            return Err(TRB_ERROR);
        }
        let only_prepare = trb.bit(9);
        // Default, or addressed. The address on the bus is up to us.
        words[3] = if only_prepare {
            1 << 27
        } else {
            2 << 27 | u32::from(slot)
        };
        self.set_context(output, 0, words)?;
        let control = self.context(input, 2)?;
        self.start_endpoint(state, slot, 1, output, control)?;
        state.slot(slot)?.port = Some(port);
        Ok(())
    }

    fn configure_endpoints(&self, state: &mut State, trb: &Trb, slot: u8) -> Result<(), Code> {
        if state.slot(slot)?.port.is_none() {
            return Err(CONTEXT_STATE_ERROR);
        }
        let output = self.output_context(state, slot)?;
        let deconfigure = trb.bit(9);
        if deconfigure {
            state.slot(slot)?.endpoints[2..].fill_with(|| None);
            self.disable_contexts(state, slot, 2..32)?;
            const ADDRESSED: u32 = 2;
            return self.set_slot_state(state, slot, ADDRESSED, slot);
        }
        let input = trb.parameter & !0xf;
        let [drop, add, ..] = self.context(input, 0)?;
        for number in 2..32 {
            if drop >> number & 1 != 0 {
                state.slot(slot)?.endpoints[usize::from(number)] = None;
                self.set_context(output, number, [0; 8])?;
            }
            if add >> number & 1 != 0 {
                let words = self.context(input, number + 1)?;
                self.start_endpoint(state, slot, number, output, words)?;
            }
        }
        let mut words = self.context(output, 0)?;
        if add & 1 != 0 {
            // How many entries of the context are in use.
            const ENTRIES: u32 = 0x1f << 27;
            words[0] = words[0] & !ENTRIES | self.context(input, 1)?[0] & ENTRIES;
        }
        const CONFIGURED: u32 = 3;
        words[3] = CONFIGURED << 27 | u32::from(slot);
        self.set_context(output, 0, words)
    }

    fn evaluate_context(&self, state: &mut State, trb: &Trb, slot: u8) -> Result<(), Code> {
        if state.slot(slot)?.port.is_none() {
            return Err(CONTEXT_STATE_ERROR);
        }
        let (input, output) = (trb.parameter & !0xf, self.output_context(state, slot)?);
        let add = self.context(input, 0)?[1];
        if add & 1 != 0 {
            let (new, mut words) = (self.context(input, 1)?, self.context(output, 0)?);
            words[1] = words[1] & !0xffff | new[1] & 0xffff;
            words[2] = words[2] & !0xffc0_0000 | new[2] & 0xffc0_0000;
            self.set_context(output, 0, words)?;
        }
        if add & 2 != 0 {
            let (new, mut words) = (self.context(input, 2)?, self.context(output, 1)?);
            words[1] = words[1] & 0xffff | new[1] & !0xffff;
            self.set_context(output, 1, words)?;
        }
        Ok(())
    }

    fn stop_endpoint(&self, state: &mut State, slot: u8, number: u8) -> Result<(), Code> {
        let endpoint = endpoint(state.slot(slot)?, number)?;
        if endpoint.state != EndpointState::Running {
            return Err(CONTEXT_STATE_ERROR);
        }
        endpoint.state = EndpointState::Stopped;
        let was_waiting = std::mem::take(&mut endpoint.waiting);
        let mut ring = endpoint.ring;
        // A transfer that the device has not answered yet ends here, with nothing transferred.
        if was_waiting && let Ok(Some((at, trb))) = ring.next(&self.memory) {
            let left = trb.len() as u32;
            self.report_transfer(state, (slot, number), (at, false), left, STOPPED);
        }
        self.save_endpoint(state, slot, number)
    }

    // Transfers

    /// Runs the next transfer of an endpoint, if there is a complete one.
    fn run_transfer(&self, state: &mut State, slot: u8, number: u8) {
        let Ok(endpoint) = endpoint(&mut state.slots[usize::from(slot)], number) else {
            return;
        };
        let mut ring = endpoint.ring;
        let transfer = match Transfer::take(&mut ring, &self.memory) {
            Ok(Some(transfer)) => transfer,
            Ok(None) => {
                endpoint.pending = false;
                return;
            }
            Err(code) => {
                let at = endpoint.ring.at;
                return self.halt(state, slot, number, at, 0, code);
            }
        };
        let result = self.exchange(state, slot, number, &transfer);
        let Ok(endpoint) = self::endpoint(&mut state.slots[usize::from(slot)], number) else {
            return;
        };
        match result {
            Ok(done) => {
                endpoint.ring = ring;
                self.report_blocks(state, (slot, number), &transfer, done);
                // One endpoint's transfer may be what the device's others wait for.
                for endpoint in state.slots[usize::from(slot)]
                    .endpoints
                    .iter_mut()
                    .flatten()
                {
                    endpoint.waiting = false;
                }
            }
            Err(Failure::NotReady) => endpoint.waiting = true,
            Err(Failure::Code(code)) => {
                let (at, trb) = transfer.blocks[0];
                self.halt(state, slot, number, at, trb.len() as u32, code);
            }
        }
    }

    fn halt(&self, state: &mut State, slot: u8, number: u8, at: u64, left: u32, code: Code) {
        if let Ok(endpoint) = endpoint(&mut state.slots[usize::from(slot)], number) {
            endpoint.state = EndpointState::Halted;
            endpoint.pending = false;
        }
        if self.save_endpoint(state, slot, number).is_err() {
            return self.fail(state);
        }
        self.report_transfer(state, (slot, number), (at, false), left, code);
    }

    /// Moves the data of a transfer. Returns how many bytes there were.
    fn exchange(
        &self,
        state: &mut State,
        slot: u8,
        number: u8,
        transfer: &Transfer,
    ) -> Result<usize, Failure> {
        let State { slots, ports, .. } = state;
        let slot = &mut slots[usize::from(slot)];
        let port = slot.port.and_then(|port| ports.get_mut(port));
        const TRANSACTION_ERROR: Code = 4;
        let Some(Port {
            device: Some(device),
            ..
        }) = port
        else {
            return Err(Failure::Code(TRANSACTION_ERROR));
        };
        let first = transfer.blocks[0].1;
        if first.kind() == kind::NO_OP {
            return Ok(0);
        }
        if number > 1 {
            if first.kind() != kind::NORMAL {
                return Err(Failure::Code(TRB_ERROR));
            }
            let endpoint = number / 2;
            return if number % 2 == 1 {
                let data = device.send(endpoint, transfer.len)?;
                transfer.write(&self.memory, &data)
            } else {
                let data = transfer.read(&self.memory)?;
                device.receive(endpoint, &data)?;
                Ok(data.len())
            };
        }
        // Control transfers come in three stages, each with its own entry in the ring.
        match first.kind() {
            kind::SETUP => {
                slot.setup = Some(Setup::new(first.parameter.to_le_bytes()));
                slot.sent.clear();
                Ok(8)
            }
            kind::DATA => {
                let setup = slot.setup.ok_or(Failure::Code(TRB_ERROR))?;
                if setup.is_in() {
                    slot.setup = None;
                    let mut data = device.control(setup, &[])?;
                    data.truncate(setup.length.into());
                    data.truncate(transfer.len);
                    transfer.write(&self.memory, &data)
                } else {
                    slot.sent = transfer.read(&self.memory)?;
                    Ok(slot.sent.len())
                }
            }
            kind::STATUS => {
                // Requests that send nothing back take effect at the end.
                if let Some(setup) = slot.setup.take() {
                    device.control(setup, &std::mem::take(&mut slot.sent))?;
                }
                Ok(0)
            }
            _ => Err(Failure::Code(TRB_ERROR)),
        }
    }

    /// Tells the guest about a finished transfer, at the entries where it asked for that.
    fn report_blocks(&self, state: &mut State, from: (u8, u8), transfer: &Transfer, done: usize) {
        let is_data = |trb: &Trb| matches!(trb.kind(), kind::NORMAL | kind::DATA);
        let (mut left, mut since_report, mut is_short) = (done, 0u32, false);
        for (at, trb) in &transfer.blocks {
            let here = left.min(trb.len());
            if is_data(trb) {
                left -= here;
                since_report += here as u32;
                is_short |= here < trb.len();
            }
            let wanted = trb.interrupts_when_done()
                || is_short && is_data(trb) && trb.interrupts_when_short();
            if !wanted {
                continue;
            }
            let code = if is_short { SHORT_PACKET } else { SUCCESS };
            if trb.kind() == kind::EVENT_DATA {
                self.report_transfer(state, from, (trb.parameter, true), since_report, code);
                since_report = 0;
            } else {
                let missing = (trb.len() - here) as u32;
                self.report_transfer(state, from, (*at, false), missing, code);
            }
            if is_short {
                // The rest of the transfer did not happen.
                return;
            }
        }
    }
}

fn endpoint(slot: &mut Slot, number: u8) -> Result<&mut Endpoint, Code> {
    let endpoint = slot.endpoints.get_mut(usize::from(number));
    endpoint
        .and_then(Option::as_mut)
        .ok_or(ENDPOINT_NOT_ENABLED)
}

enum Failure {
    NotReady,
    Code(Code),
}

impl From<Refusal> for Failure {
    fn from(refusal: Refusal) -> Self {
        match refusal {
            Refusal::NotReady => Self::NotReady,
            Refusal::Stall => Self::Code(STALL),
        }
    }
}

/// The ring entries that belong together, and where they are.
struct Transfer {
    blocks: Vec<(u64, Trb)>,
    len: usize,
}

impl Transfer {
    fn take(ring: &mut Ring, memory: &GuestMemoryMmap) -> Result<Option<Self>, Code> {
        let mut transfer = Self {
            blocks: Vec::new(),
            len: 0,
        };
        loop {
            let Some((at, trb)) = ring.next(memory)? else {
                return Ok(None);
            };
            transfer.blocks.push((at, trb));
            transfer.len += trb.len();
            if transfer.blocks.len() > MAX_TRANSFER_BLOCKS || transfer.len > MAX_TRANSFER {
                return Err(TRB_ERROR);
            }
            if !trb.is_chained() {
                return Ok(Some(transfer));
            }
        }
    }

    /// Collects what the guest wants to send.
    fn read(&self, memory: &GuestMemoryMmap) -> Result<Vec<u8>, Failure> {
        let mut data = vec![0; self.len];
        let mut at = 0;
        for (_, trb) in &self.blocks {
            let part = &mut data[at..at + trb.len()];
            at += part.len();
            if trb.holds_data_itself() {
                let bytes = trb.parameter.to_le_bytes();
                let bytes = bytes.get(..part.len()).ok_or(Failure::Code(TRB_ERROR))?;
                part.copy_from_slice(bytes);
            } else if !part.is_empty() {
                memory
                    .read_slice(part, GuestAddress(trb.parameter))
                    .map_err(|_| Failure::Code(DATA_BUFFER_ERROR))?;
            }
        }
        Ok(data)
    }

    /// Spreads `data` over the guest's buffers.
    fn write(&self, memory: &GuestMemoryMmap, data: &[u8]) -> Result<usize, Failure> {
        let mut left = data;
        for (_, trb) in &self.blocks {
            let (part, rest) = left.split_at(left.len().min(trb.len()));
            left = rest;
            if !part.is_empty() {
                memory
                    .write_slice(part, GuestAddress(trb.parameter))
                    .map_err(|_| Failure::Code(DATA_BUFFER_ERROR))?;
            }
        }
        Ok(data.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;

    /// The guest adds entries at the same moment as we look for them.
    #[test]
    fn sees_entries_as_a_whole() {
        const ENTRIES: u64 = 4;
        const ROUNDS: u64 = 1_000_000;
        let memory = GuestMemoryMmap::<()>::from_ranges(&[(GuestAddress(0), 0x1000)]).unwrap();
        let seen = AtomicU64::new(0);
        let add = |place: u64, parameter: u64, control: u32| {
            let at = |offset| GuestAddress(place * 16 + offset);
            memory.write_obj(parameter, at(0)).unwrap();
            memory.write_obj(parameter as u32, at(8)).unwrap();
            memory.store(control, at(12), Ordering::Release).unwrap();
        };
        let guest = || {
            for number in 0..ROUNDS {
                // Before it overwrites the link, we must have followed it.
                while number - seen.load(Ordering::Acquire) >= ENTRIES - 1 {
                    std::hint::spin_loop();
                }
                let (place, round) = (number % ENTRIES, number / ENTRIES);
                let cycle = u32::from(round.is_multiple_of(2));
                add(place, number, u32::from(kind::NORMAL) << 10 | cycle);
                if place == ENTRIES - 1 {
                    // Back to the beginning.
                    add(ENTRIES, 0, u32::from(kind::LINK) << 10 | 0b10 | cycle);
                }
            }
        };
        let wrong = std::thread::scope(|scope| {
            scope.spawn(guest);
            let mut ring = Ring::new(1);
            let mut wrong = 0;
            for number in 0..ROUNDS {
                let trb = loop {
                    if let Ok(Some((_, trb))) = ring.next(&memory) {
                        break trb;
                    }
                    std::hint::spin_loop();
                };
                wrong += u32::from((trb.parameter, trb.status) != (number, number as u32));
                seen.store(number + 1, Ordering::Release);
            }
            wrong
        });
        assert_eq!(wrong, 0);
    }
}
