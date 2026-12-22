//! USB devices, as the controller in [`crate::xhci`] sees them.

pub mod cdrom;
pub mod hid;
pub mod ncm;

/// The eight bytes that start a control transfer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Setup {
    pub request_type: u8,
    pub request: u8,
    pub value: u16,
    pub index: u16,
    pub length: u16,
}

impl Setup {
    pub fn new(bytes: [u8; 8]) -> Self {
        let word = |at: usize| u16::from_le_bytes([bytes[at], bytes[at + 1]]);
        Self {
            request_type: bytes[0],
            request: bytes[1],
            value: word(2),
            index: word(4),
            length: word(6),
        }
    }

    pub fn is_in(&self) -> bool {
        self.request_type & 0x80 != 0
    }
}

/// Why a transfer did not happen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// Nothing to send yet. The controller asks again later.
    NotReady,
    /// The device does not support this, or needs to be reset first.
    Stall,
}

/// A high-speed USB device.
pub trait UsbDevice: Send {
    fn reset(&mut self);
    /// Handles a control request. `data` is what the host sent, and the result is what the device
    /// sends back. The controller cuts it to the length that the host asked for.
    fn control(&mut self, setup: Setup, data: &[u8]) -> Result<Vec<u8>, Refusal>;
    /// Sends up to `max` bytes to the host.
    fn send(&mut self, endpoint: u8, max: usize) -> Result<Vec<u8>, Refusal>;
    /// Takes data from the host.
    fn receive(&mut self, endpoint: u8, data: &[u8]) -> Result<(), Refusal>;
    /// Takes input from the person at the Mac, in the format of the device's reports.
    fn input(&mut self, _report: &[u8]) {}
}

/// What all our devices have in common: descriptors and the standard requests.
struct Standard {
    device: [u8; 18],
    configuration: Vec<u8>,
    strings: [&'static str; 3],
    configured: u8,
    remote_wakeup: bool,
    /// One bit for each halted endpoint: 0 to 15 for OUT, 16 to 31 for IN.
    halted: u32,
}

fn halt_bit(endpoint: u16) -> u32 {
    1 << ((endpoint & 0xf) + if endpoint & 0x80 != 0 { 16 } else { 0 })
}

impl Standard {
    /// `interface` is the interface descriptor with everything that follows it.
    fn new(product: u16, name: &'static str, serial: &'static str, interface: &[u8]) -> Self {
        // Vendor 0x1209 belongs to pid.codes, which sets product numbers up to 0x10 aside for
        // testing. A release needs numbers of our own.
        let [low, high] = product.to_le_bytes();
        let device = [
            18, 1, 0x00, 0x02, 0, 0, 0, 64, 0x09, 0x12, low, high, 0x00, 0x01, 1, 2, 3, 1,
        ];
        let total = (9 + interface.len()) as u16;
        const BUS_POWERED_WITH_WAKEUP: u8 = 0xa0;
        let mut configuration = vec![9, 2, 0, 0, 1, 1, 0, BUS_POWERED_WITH_WAKEUP, 50];
        configuration[2..4].copy_from_slice(&total.to_le_bytes());
        configuration.extend_from_slice(interface);
        Self {
            device,
            configuration,
            strings: ["Perpendiculars", name, serial],
            configured: 0,
            remote_wakeup: false,
            halted: 0,
        }
    }

    fn reset(&mut self) {
        self.configured = 0;
        self.remote_wakeup = false;
        self.halted = 0;
    }

    fn control(&mut self, setup: Setup) -> Result<Vec<u8>, Refusal> {
        const ENDPOINT_HALT: u16 = 0;
        const REMOTE_WAKEUP: u16 = 1;
        match (setup.request_type, setup.request) {
            (0x80, 0x06) => self.descriptor(setup.value),
            (0x80, 0x08) => Ok(vec![self.configured]),
            (0x00, 0x09) if setup.value <= 1 => {
                self.configured = setup.value as u8;
                self.halted = 0;
                Ok(vec![])
            }
            (0x80, 0x00) => Ok(vec![u8::from(self.remote_wakeup) << 1, 0]),
            (0x81, 0x00) => Ok(vec![0, 0]),
            (0x82, 0x00) => Ok(vec![u8::from(self.halted & halt_bit(setup.index) != 0), 0]),
            (0x00, 0x01 | 0x03) if setup.value == REMOTE_WAKEUP => {
                self.remote_wakeup = setup.request == 0x03;
                Ok(vec![])
            }
            (0x02, 0x01) if setup.value == ENDPOINT_HALT => {
                self.halted &= !halt_bit(setup.index);
                Ok(vec![])
            }
            (0x02, 0x03) if setup.value == ENDPOINT_HALT => {
                self.halted |= halt_bit(setup.index);
                Ok(vec![])
            }
            // The controller hands out addresses itself, and there is only one alternate setting.
            (0x00, 0x05) => Ok(vec![]),
            (0x81, 0x0a) => Ok(vec![0]),
            (0x01, 0x0b) if setup.value == 0 => Ok(vec![]),
            _ => Err(Refusal::Stall),
        }
    }

    fn descriptor(&self, value: u16) -> Result<Vec<u8>, Refusal> {
        let [index, kind] = value.to_le_bytes();
        match (kind, index) {
            (1, 0) => Ok(self.device.to_vec()),
            (2, 0) => Ok(self.configuration.clone()),
            // The languages of the strings: only US English.
            (3, 0) => Ok(vec![4, 3, 0x09, 0x04]),
            (3, 1..=3) => {
                let text = self.strings[usize::from(index) - 1];
                let mut bytes = vec![2 + 2 * text.len() as u8, 3];
                bytes.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
                Ok(bytes)
            }
            _ => Err(Refusal::Stall),
        }
    }

    fn is_halted(&self, endpoint: u8, is_in: bool) -> bool {
        self.halted & halt_bit(u16::from(endpoint) | if is_in { 0x80 } else { 0 }) != 0
    }
}
