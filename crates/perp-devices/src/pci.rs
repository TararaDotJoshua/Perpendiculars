//! A PCIe root complex with up to 31 functions on bus 0, and no bridges.

use crate::msix::{ENTRY_SIZE, Msix};
use crate::{Device, Interrupts, value_of};
use std::ops::Range;
use std::sync::{Arc, Mutex, MutexGuard};

/// Configuration space for one bus: 32 devices, 8 functions, 4 KiB each.
pub const ECAM_BUS_SIZE: u64 = 1 << 20;

const COMMAND: usize = 0x04;
const COMMAND_MEMORY: u8 = 1 << 1;
/// In the second byte of the command.
const COMMAND_NO_LINE: u8 = 1 << 2;
const STATUS: usize = 0x06;
const STATUS_LINE: u8 = 1 << 3;
const BARS: usize = 0x10;
/// The second memory region is BAR 2 and 3.
const SHARED_BAR: usize = BARS + 8;
const CAPABILITIES: usize = 0x34;
const INTERRUPT_PIN: usize = 0x3d;

const MSIX_CAP: usize = 0x40;
const POWER_CAP: usize = 0x50;
const EXPRESS_CAP: usize = 0x60;
const EXPRESS_CAP_END: usize = EXPRESS_CAP + 0x3c;

/// What a PCI function is, for the guest's drivers to find.
#[derive(Debug, Clone, Copy)]
pub struct Identity {
    pub vendor: u16,
    pub device: u16,
    /// Class, subclass and programming interface.
    pub class: [u8; 3],
    pub revision: u8,
    /// Which product it is part of. Some drivers insist on it.
    pub subsystem: (u16, u16),
}

impl Identity {
    /// A function that is its own product.
    pub const fn new(vendor: u16, device: u16, class: [u8; 3]) -> Self {
        Self {
            vendor,
            device,
            class,
            revision: 0,
            subsystem: (vendor, device),
        }
    }
}

/// The registers of a PCI function. Everything else is up to [`PciRoot`].
pub trait PciDevice: Send + Sync {
    fn identity(&self) -> Identity;
    /// Size of its one memory region (BAR 0), a power of two and at least 4 KiB.
    fn region_size(&self) -> u64;
    /// How much address space it takes, a power of two. There is nothing after the region.
    fn reserved(&self) -> u64 {
        self.region_size()
    }
    fn read(&self, offset: u64, data: &mut [u8]);
    fn write(&self, offset: u64, data: &[u8]);
    /// Its interrupts, with the offsets of their table and pending bits in the region.
    fn msix(&self) -> Option<(&Arc<Msix>, u32, u32)> {
        None
    }
    /// Its interrupt line, for drivers that do not use messages.
    fn line(&self) -> Option<&Line> {
        None
    }
    /// A second region, which shows memory of the host.
    fn shared_memory(&self) -> Option<&dyn SharedMemory> {
        None
    }
    /// The bodies of its vendor-specific capabilities, from the length on. They only get read.
    fn vendor_capabilities(&self) -> Vec<Vec<u8>> {
        Vec::new()
    }
}

/// The old way to interrupt the guest: a line that stays up until the reason is gone.
pub struct Line {
    interrupt: u32,
    interrupts: Arc<dyn Interrupts>,
    state: Mutex<LineState>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct LineState {
    /// The device has something to say.
    raised: bool,
    /// The guest turned the line off.
    disabled: bool,
}

impl LineState {
    fn level(self) -> bool {
        self.raised && !self.disabled
    }
}

impl Line {
    pub fn new(interrupt: u32, interrupts: Arc<dyn Interrupts>) -> Self {
        Self {
            interrupt,
            interrupts,
            state: Mutex::new(LineState {
                raised: false,
                disabled: false,
            }),
        }
    }

    pub fn set(&self, raised: bool) {
        self.change(|state| state.raised = raised);
    }

    fn is_raised(&self) -> bool {
        self.lock().raised
    }

    fn change(&self, change: impl FnOnce(&mut LineState)) {
        let mut state = self.lock();
        let before = state.level();
        change(&mut state);
        if state.level() != before {
            // Under the lock, so that the last change is also the last one that arrives.
            self.interrupts.set_line(self.interrupt, state.level());
        }
    }

    fn lock(&self) -> MutexGuard<'_, LineState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// A large region of a PCI function (BAR 2) in which the device places memory of its own. The
/// guest reads and writes that directly, so the bus only tells where the region is.
pub trait SharedMemory: Send + Sync {
    /// A power of two.
    fn size(&self) -> u64;
    /// The guest placed the region somewhere, or turned it off.
    fn moved(&self, address: Option<u64>);
}

struct Config {
    bytes: Box<[u8; 4096]>,
    /// The bits that the guest may change.
    writable: Box<[u8; 4096]>,
}

impl Config {
    fn new(identity: Identity) -> Self {
        let mut config = Self {
            bytes: Box::new([0; 4096]),
            writable: Box::new([0; 4096]),
        };
        config.set(0x00, &identity.vendor.to_le_bytes());
        config.set(0x02, &identity.device.to_le_bytes());
        let [class, subclass, interface] = identity.class;
        config.set(0x08, &[identity.revision, interface, subclass, class]);
        config.set(0x2c, &identity.subsystem.0.to_le_bytes());
        config.set(0x2e, &identity.subsystem.1.to_le_bytes());
        // Memory, bus master, parity and error reporting, interrupt disable.
        config.writable[COMMAND] = 0b0100_0110;
        config.writable[COMMAND + 1] = 0b0000_0101;
        config.writable[0x0c] = 0xff;
        config.writable[0x3c] = 0xff;
        config
    }

    fn set(&mut self, at: usize, bytes: &[u8]) {
        self.bytes[at..at + bytes.len()].copy_from_slice(bytes);
    }

    fn u32(&self, at: usize) -> u32 {
        value_of(&self.bytes[at..at + 4]) as u32
    }

    /// Adds a 64-bit memory region.
    fn add_region(&mut self, bar: usize, size: u64, is_prefetchable: bool) {
        assert!(size.is_power_of_two() && size >= 4096);
        const MEMORY_64: u8 = 0b100;
        const PREFETCHABLE: u8 = 0b1000;
        self.bytes[bar] = MEMORY_64 | if is_prefetchable { PREFETCHABLE } else { 0 };
        self.writable[bar..bar + 8].copy_from_slice(&(!(size - 1)).to_le_bytes());
    }

    fn add_capabilities(&mut self, msix: Option<(u16, u32, u32)>, vendor: &[Vec<u8>]) {
        self.bytes[STATUS] |= 1 << 4;
        let mut first = POWER_CAP as u8;
        if let Some((vectors, table, pending)) = msix {
            first = MSIX_CAP as u8;
            self.set(MSIX_CAP, &[0x11, POWER_CAP as u8]);
            self.set(MSIX_CAP + 2, &(vectors - 1).to_le_bytes());
            // The low 3 bits of both would name another BAR.
            self.set(MSIX_CAP + 4, &table.to_le_bytes());
            self.set(MSIX_CAP + 8, &pending.to_le_bytes());
            self.writable[MSIX_CAP + 3] = 0b1100_0000;
        }
        self.bytes[CAPABILITIES] = first;
        // Power management, version 3, only the always-on state.
        self.set(POWER_CAP, &[0x01, EXPRESS_CAP as u8, 0x03, 0x00]);
        // PCI Express, version 2, an endpoint built into the root complex.
        const INTEGRATED_ENDPOINT: u8 = 0x9;
        self.set(EXPRESS_CAP, &[0x10, 0, 0x02 | INTEGRATED_ENDPOINT << 4, 0]);
        // Error reporting by role.
        self.set(EXPRESS_CAP + 4, &(1u32 << 15).to_le_bytes());
        self.writable[EXPRESS_CAP + 8] = 0xff;
        self.writable[EXPRESS_CAP + 9] = 0x7f;
        let (mut last, mut at) = (EXPRESS_CAP, EXPRESS_CAP_END.next_multiple_of(4));
        for body in vendor {
            self.bytes[last + 1] = at as u8;
            self.set(at, &[0x09, 0]);
            self.set(at + 2, body);
            last = at;
            at = (at + 2 + body.len()).next_multiple_of(4);
            assert!(
                at <= 0x100,
                "capabilities have to be in the first 256 bytes"
            );
        }
    }

    /// Where the region is, if the guest turned memory access on.
    fn region(&self, bar: usize, size: u64) -> Option<Range<u64>> {
        if self.bytes[COMMAND] & COMMAND_MEMORY == 0 {
            return None;
        }
        let base = u64::from(self.u32(bar + 4)) << 32 | u64::from(self.u32(bar) & !0xf);
        Some(base..base.checked_add(size)?)
    }

    fn write(&mut self, at: usize, data: &[u8]) {
        for (at, new) in (at..).zip(data) {
            let mask = self.writable[at];
            self.bytes[at] = self.bytes[at] & !mask | new & mask;
        }
    }
}

struct Function {
    config: Mutex<Config>,
    device: Option<Arc<dyn PciDevice>>,
}

impl Function {
    fn lock(&self) -> MutexGuard<'_, Config> {
        self.config
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn msix(&self) -> Option<(&Arc<Msix>, u32, u32)> {
        self.device.as_ref()?.msix()
    }
}

/// All functions, with a host bridge as the first.
pub struct PciRoot {
    functions: Vec<Function>,
}

impl PciRoot {
    pub fn new(devices: Vec<Arc<dyn PciDevice>>) -> Self {
        assert!(devices.len() < 32, "bus 0 has 32 slots");
        // The generic PCI Express host bridge that QEMU's virt machine also shows.
        let bridge = Identity::new(0x1b36, 0x0008, [6, 0, 0]);
        let bridge = Function {
            config: Mutex::new(Config::new(bridge)),
            device: None,
        };
        let functions = devices.into_iter().map(|device| {
            let mut config = Config::new(device.identity());
            config.add_region(BARS, device.reserved(), false);
            if let Some(shared) = device.shared_memory() {
                config.add_region(SHARED_BAR, shared.size(), true);
            }
            if device.line().is_some() {
                const PIN_A: u8 = 1;
                config.set(INTERRUPT_PIN, &[PIN_A]);
            }
            config.add_capabilities(
                device
                    .msix()
                    .map(|(msix, table, pending)| (msix.vectors(), table, pending)),
                &device.vendor_capabilities(),
            );
            Function {
                config: Mutex::new(config),
                device: Some(device),
            }
        });
        Self {
            functions: std::iter::once(bridge).chain(functions).collect(),
        }
    }
}

/// The configuration space of every function, at 4 KiB each.
pub struct Ecam {
    root: Arc<PciRoot>,
    moved: Box<dyn Fn() + Send + Sync>,
}

impl Ecam {
    /// Calls `moved` after the guest has put a device's registers elsewhere, or has turned them on
    /// or off. The guest waits for that.
    pub fn new(root: Arc<PciRoot>, moved: impl Fn() + Send + Sync + 'static) -> Self {
        Self {
            root,
            moved: Box::new(moved),
        }
    }

    fn find(&self, offset: u64, len: usize) -> Option<(&Function, usize)> {
        let at = (offset % 4096) as usize;
        // Device in bits 15 and up, function in bits 12 to 14.
        let slot = (offset % (1 << 15) < 4096).then_some((offset >> 15) as usize)?;
        let function = self.root.functions.get(slot)?;
        (at + len <= 4096).then_some((function, at))
    }
}

impl Device for Ecam {
    fn read(&self, offset: u64, data: &mut [u8]) {
        match self.find(offset, data.len()) {
            Some((function, at)) => {
                let mut config = function.lock();
                if let Some(line) = function.device.as_ref().and_then(|d| d.line()) {
                    let status = config.bytes[STATUS] & !STATUS_LINE;
                    let raised = if line.is_raised() { STATUS_LINE } else { 0 };
                    config.bytes[STATUS] = status | raised;
                }
                data.copy_from_slice(&config.bytes[at..at + data.len()]);
            }
            // All ones means that there is no such function.
            None => data.fill(0xff),
        }
    }

    fn write(&self, offset: u64, data: &[u8]) {
        let Some((function, at)) = self.find(offset, data.len()) else {
            return;
        };
        let mut config = function.lock();
        let shared = function.device.as_ref().and_then(|d| d.shared_memory());
        let place = |config: &Config, shared: &dyn SharedMemory| {
            let region = config.region(SHARED_BAR, shared.size());
            region.map(|region| region.start)
        };
        let before = shared.map(|shared| place(&config, shared));
        let registers = config.region(BARS, 0);
        config.write(at, data);
        if config.region(BARS, 0) != registers {
            (self.moved)();
        }
        if let (Some(shared), Some(before)) = (shared, before) {
            let after = place(&config, shared);
            if after != before {
                shared.moved(after);
            }
        }
        if let Some((msix, ..)) = function.msix() {
            let control = config.bytes[MSIX_CAP + 3];
            msix.configure(control & 0x80 != 0, control & 0x40 != 0);
        }
        if let Some(line) = function.device.as_ref().and_then(|d| d.line()) {
            let disabled = config.bytes[COMMAND + 1] & COMMAND_NO_LINE != 0;
            line.change(|state| state.disabled = disabled);
        }
    }
}

/// The address range in which the guest places the functions' regions.
pub struct Window {
    root: Arc<PciRoot>,
    base: u64,
}

impl Window {
    pub fn new(root: Arc<PciRoot>, base: u64) -> Self {
        Self { root, base }
    }

    /// Whether a device has registers there.
    pub fn is_used(&self, address: u64) -> bool {
        let offset = address.checked_sub(self.base);
        offset.is_some_and(|offset| self.find(offset, 1).is_some())
    }

    fn find(&self, offset: u64, len: usize) -> Option<(&Function, u64)> {
        let address = self.base.checked_add(offset)?;
        let end = address.checked_add(len as u64)?;
        self.root.functions.iter().find_map(|function| {
            let size = function.device.as_ref()?.region_size();
            let region = function.lock().region(BARS, size)?;
            (region.start <= address && end <= region.end)
                .then(|| (function, address - region.start))
        })
    }
}

/// The offset in a structure at `start`, if that is where `offset` points.
fn within(offset: u64, start: u32, size: u64) -> Option<u64> {
    offset
        .checked_sub(start.into())
        .filter(|offset| *offset < size)
}

impl Device for Window {
    fn read(&self, offset: u64, data: &mut [u8]) {
        let Some((function, offset)) = self.find(offset, data.len()) else {
            return data.fill(0xff);
        };
        if let Some((msix, table, pending)) = function.msix() {
            let vectors = u64::from(msix.vectors());
            if let Some(offset) = within(offset, table, vectors * ENTRY_SIZE) {
                return msix.read_table(offset, data);
            }
            if let Some(offset) = within(offset, pending, vectors.div_ceil(64) * 8) {
                return msix.read_pending(offset, data);
            }
        }
        if let Some(device) = &function.device {
            device.read(offset, data);
        }
    }

    fn write(&self, offset: u64, data: &[u8]) {
        let Some((function, offset)) = self.find(offset, data.len()) else {
            return;
        };
        if let Some((msix, table, _)) = function.msix()
            && let Some(offset) = within(offset, table, u64::from(msix.vectors()) * ENTRY_SIZE)
        {
            return msix.write_table(offset, data);
        }
        if let Some(device) = &function.device {
            device.write(offset, data);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Interrupts;
    use std::sync::atomic::{AtomicU32, Ordering};

    #[derive(Default)]
    struct Messages(Mutex<Vec<(u64, u32)>>);
    impl Interrupts for Messages {
        fn set_line(&self, _: u32, _: bool) {}
        fn send_message(&self, address: u64, data: u32) {
            self.0.lock().unwrap().push((address, data));
        }
    }

    struct Echo(Arc<Msix>, Shared);
    #[derive(Default)]
    struct Shared(Mutex<Vec<Option<u64>>>);
    impl SharedMemory for Shared {
        fn size(&self) -> u64 {
            1 << 32
        }
        fn moved(&self, address: Option<u64>) {
            self.0.lock().unwrap().push(address);
        }
    }
    impl PciDevice for Echo {
        fn identity(&self) -> Identity {
            Identity::new(0x1234, 0x5678, [1, 8, 2])
        }
        fn region_size(&self) -> u64 {
            0x4000
        }
        fn read(&self, offset: u64, data: &mut [u8]) {
            crate::reply(data, offset);
        }
        fn write(&self, _: u64, _: &[u8]) {}
        fn msix(&self) -> Option<(&Arc<Msix>, u32, u32)> {
            Some((&self.0, 0x2000, 0x3000))
        }
        fn shared_memory(&self) -> Option<&dyn SharedMemory> {
            Some(&self.1)
        }
    }

    const SLOT: u64 = 1 << 15;
    const BASE: u64 = 0x1000_0000;

    fn setup() -> (Ecam, Window, Arc<Msix>, Arc<Messages>) {
        let messages = Arc::new(Messages::default());
        let msix = Arc::new(Msix::new(3, messages.clone()));
        let echo = Echo(msix.clone(), Shared::default());
        let root = Arc::new(PciRoot::new(vec![Arc::new(echo)]));
        (
            Ecam::new(root.clone(), || {}),
            Window::new(root, BASE),
            msix,
            messages,
        )
    }

    fn read(device: &dyn Device, offset: u64) -> u32 {
        let mut data = [0; 4];
        device.read(offset, &mut data);
        u32::from_le_bytes(data)
    }

    fn write(device: &dyn Device, offset: u64, value: u32) {
        device.write(offset, &value.to_le_bytes());
    }

    #[test]
    fn functions_can_be_found() {
        let (ecam, ..) = setup();
        assert_eq!(read(&ecam, 0), 0x0008_1b36);
        assert_eq!(read(&ecam, SLOT), 0x5678_1234);
        assert_eq!(read(&ecam, SLOT + 8), 0x0108_0200);
        for missing in [2 * SLOT, SLOT + 4096, ECAM_BUS_SIZE, SLOT + 4094] {
            assert_eq!(read(&ecam, missing), u32::MAX, "{missing:#x}");
        }
        // The capability list ends.
        let (mut next, mut found) = (read(&ecam, SLOT + 0x34) as u8, vec![]);
        while next != 0 {
            let header = read(&ecam, SLOT + u64::from(next));
            found.push(header as u8);
            next = (header >> 8) as u8;
        }
        assert_eq!(found, [0x11, 0x01, 0x10]);
    }

    #[test]
    fn regions_can_be_sized_and_moved() {
        let (ecam, window, ..) = setup();
        write(&ecam, SLOT + 0x10, u32::MAX);
        write(&ecam, SLOT + 0x14, u32::MAX);
        assert_eq!(read(&ecam, SLOT + 0x10), !0x3fff | 0b100);
        assert_eq!(read(&ecam, SLOT + 0x14), u32::MAX);
        write(&ecam, SLOT + 0x04, 0b10);
        assert_eq!(
            read(&window, 0x8),
            u32::MAX,
            "at the very top of the address space"
        );

        write(&ecam, SLOT + 0x10, BASE as u32 + 0x8000);
        write(&ecam, SLOT + 0x14, 0);
        assert_eq!(read(&window, 0x8010), 0x10);
        assert_eq!(read(&window, 0x7ffe), u32::MAX, "straddles the start");
        assert_eq!(read(&window, 0xbffe), u32::MAX, "straddles the end");
        write(&ecam, SLOT + 0x04, 0);
        assert_eq!(read(&window, 0x8010), u32::MAX, "memory access is off");
    }

    #[test]
    fn shared_memory_hears_where_it_is() {
        let shared = Arc::new(Echo(
            Arc::new(Msix::new(1, Arc::new(Messages::default()))),
            Shared::default(),
        ));
        let moves = Arc::new(AtomicU32::new(0));
        let count = moves.clone();
        let ecam = Ecam::new(Arc::new(PciRoot::new(vec![shared.clone()])), move || {
            count.fetch_add(1, Ordering::Relaxed);
        });
        write(&ecam, SLOT + 0x18, u32::MAX);
        write(&ecam, SLOT + 0x1c, u32::MAX);
        assert_eq!(read(&ecam, SLOT + 0x18), 0b1100, "4 GiB, prefetchable");
        assert_eq!(read(&ecam, SLOT + 0x1c), u32::MAX);
        write(&ecam, SLOT + 0x1c, 5);
        assert_eq!(*shared.1.0.lock().unwrap(), []);
        write(&ecam, SLOT + 0x04, 0b10);
        write(&ecam, SLOT + 0x10, 0x10_0000);
        write(&ecam, SLOT + 0x1c, 6);
        write(&ecam, SLOT + 0x04, 0);
        let places = [Some(5 << 32), Some(6 << 32), None];
        assert_eq!(*shared.1.0.lock().unwrap(), places);
        // The registers were turned on, moved, and turned off.
        assert_eq!(moves.load(Ordering::Relaxed), 3);
    }

    #[test]
    fn a_line_stays_up_until_its_reason_is_gone() {
        #[derive(Default)]
        struct Levels(Mutex<Vec<(u32, bool)>>);
        impl Interrupts for Levels {
            fn set_line(&self, interrupt: u32, level: bool) {
                self.0.lock().unwrap().push((interrupt, level));
            }
            fn send_message(&self, _: u64, _: u32) {}
        }
        struct Old(Line);
        impl PciDevice for Old {
            fn identity(&self) -> Identity {
                Identity::new(1, 2, [4, 3, 0])
            }
            fn region_size(&self) -> u64 {
                0x1000
            }
            fn read(&self, _: u64, _: &mut [u8]) {}
            fn write(&self, _: u64, _: &[u8]) {}
            fn line(&self) -> Option<&Line> {
                Some(&self.0)
            }
        }
        let levels = Arc::new(Levels::default());
        let old = Arc::new(Old(Line::new(35, levels.clone())));
        let ecam = Ecam::new(Arc::new(PciRoot::new(vec![old.clone()])), || {});
        assert_eq!(read(&ecam, SLOT + 0x3c) >> 8, 1, "pin A");
        let status = || read(&ecam, SLOT + 0x04) >> 19 & 1;
        old.0.set(true);
        old.0.set(true);
        assert_eq!(status(), 1);
        write(&ecam, SLOT + 0x04, 1 << 10);
        assert_eq!(status(), 1, "the reason is still there");
        write(&ecam, SLOT + 0x04, 0);
        old.0.set(false);
        assert_eq!(status(), 0);
        let changes = [(35, true), (35, false), (35, true), (35, false)];
        assert_eq!(*levels.0.lock().unwrap(), changes);
    }

    #[test]
    fn masked_interrupts_wait() {
        let (ecam, window, msix, messages) = setup();
        write(&ecam, SLOT + 0x10, BASE as u32);
        write(&ecam, SLOT + 0x04, 0b10);
        write(&window, 0x2010, 0x0802_0040);
        write(&window, 0x2018, 77);
        msix.trigger(1);
        msix.trigger(1);
        msix.trigger(9);
        assert_eq!(read(&window, 0x3000), 0b10);
        write(&window, 0x201c, 0);
        assert!(messages.0.lock().unwrap().is_empty(), "MSI-X is off");
        write(&ecam, SLOT + 0x40, 0x8000_0000);
        assert_eq!(*messages.0.lock().unwrap(), [(0x0802_0040, 77)]);
        assert_eq!(read(&window, 0x3000), 0);
        // Outside the table, and odd sizes.
        write(&window, 0x2030, 5);
        window.write(0x2011, &[1, 2, 3]);
        window.read(0x2fff, &mut [0; 8]);
    }
}
