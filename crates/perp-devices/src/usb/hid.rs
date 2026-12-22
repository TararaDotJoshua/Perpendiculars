//! A keyboard, and a pointer that says where it is instead of how far it moved.

use super::{Refusal, Setup, Standard, UsbDevice};
use std::collections::VecDeque;

/// Keyboard reports: modifier keys, a reserved byte, and up to six pressed keys.
pub const KEYBOARD_REPORT: usize = 8;
/// Pointer reports: buttons, X and Y from 0 to [`POINTER_MAX`], and wheel steps.
pub const POINTER_REPORT: usize = 6;
pub const POINTER_MAX: u16 = 0x7fff;

/// Reports beyond this are dropped if the guest does not fetch them.
const MAX_WAITING: usize = 64;

/// The standard boot keyboard with 5 lights.
const KEYBOARD_DESCRIPTOR: &[u8] = &[
    0x05, 0x01, 0x09, 0x06, 0xa1, 0x01, // Generic desktop, keyboard, application
    0x05, 0x07, 0x19, 0xe0, 0x29, 0xe7, 0x15, 0x00, 0x25, 0x01, // 8 modifier keys
    0x75, 0x01, 0x95, 0x08, 0x81, 0x02, //
    0x95, 0x01, 0x75, 0x08, 0x81, 0x01, // Reserved byte
    0x05, 0x08, 0x19, 0x01, 0x29, 0x05, 0x95, 0x05, 0x75, 0x01, 0x91, 0x02, // Lights
    0x95, 0x01, 0x75, 0x03, 0x91, 0x01, //
    0x05, 0x07, 0x19, 0x00, 0x2a, 0xff, 0x00, 0x15, 0x00, 0x26, 0xff, 0x00, // 6 keys
    0x95, 0x06, 0x75, 0x08, 0x81, 0x00, //
    0xc0,
];

const POINTER_DESCRIPTOR: &[u8] = &[
    0x05, 0x01, 0x09, 0x02, 0xa1, 0x01, 0x09, 0x01, 0xa1, 0x00, // Mouse, pointer
    0x05, 0x09, 0x19, 0x01, 0x29, 0x05, 0x15, 0x00, 0x25, 0x01, // 5 buttons
    0x95, 0x05, 0x75, 0x01, 0x81, 0x02, //
    0x95, 0x01, 0x75, 0x03, 0x81, 0x01, //
    0x05, 0x01, 0x09, 0x30, 0x09, 0x31, 0x15, 0x00, 0x26, 0xff, 0x7f, // X and Y
    0x35, 0x00, 0x46, 0xff, 0x7f, 0x75, 0x10, 0x95, 0x02, 0x81, 0x02, //
    0x09, 0x38, 0x15, 0x81, 0x25, 0x7f, 0x35, 0x00, 0x45, 0x00, // Wheel, relative
    0x75, 0x08, 0x95, 0x01, 0x81, 0x06, //
    0xc0, 0xc0,
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Keyboard,
    Pointer,
}

pub struct Hid {
    kind: Kind,
    standard: Standard,
    descriptor: &'static [u8],
    waiting: VecDeque<Vec<u8>>,
    last: Vec<u8>,
    idle: u8,
    protocol: u8,
}

impl Hid {
    pub fn keyboard() -> Self {
        Self::new(
            Kind::Keyboard,
            1,
            "Virtual Keyboard",
            KEYBOARD_DESCRIPTOR,
            KEYBOARD_REPORT,
            [1, 1],
        )
    }

    pub fn pointer() -> Self {
        Self::new(
            Kind::Pointer,
            2,
            "Virtual Pointer",
            POINTER_DESCRIPTOR,
            POINTER_REPORT,
            [0, 0],
        )
    }

    fn new(
        kind: Kind,
        product: u16,
        name: &'static str,
        descriptor: &'static [u8],
        report: usize,
        [subclass, protocol]: [u8; 2],
    ) -> Self {
        let [low, high] = (descriptor.len() as u16).to_le_bytes();
        let mut interface = vec![9, 4, 0, 0, 1, 3, subclass, protocol, 0];
        interface.extend([9, 0x21, 0x11, 0x01, 0, 1, 0x22, low, high]);
        // Interrupt endpoint 1 IN, asked every 2^(4-1) microframes, which is 1 ms.
        interface.extend([7, 5, 0x81, 3, report as u8, 0, 4]);
        Self {
            kind,
            standard: Standard::new(product, name, "1", &interface),
            descriptor,
            waiting: VecDeque::new(),
            last: vec![0; report],
            idle: 0,
            protocol: 1,
        }
    }
}

impl UsbDevice for Hid {
    fn reset(&mut self) {
        self.standard.reset();
        self.waiting.clear();
        self.protocol = 1;
        self.idle = 0;
    }

    fn control(&mut self, setup: Setup, _data: &[u8]) -> Result<Vec<u8>, Refusal> {
        match (setup.request_type, setup.request) {
            (0x81, 0x06) => match setup.value >> 8 {
                0x21 => Ok(self.standard.configuration[18..27].to_vec()),
                0x22 => Ok(self.descriptor.to_vec()),
                _ => Err(Refusal::Stall),
            },
            // Class requests: report, idle rate, protocol. The lights have nowhere to shine.
            (0xa1, 0x01) => Ok(self.last.clone()),
            (0xa1, 0x02) => Ok(vec![self.idle]),
            (0xa1, 0x03) => Ok(vec![self.protocol]),
            (0x21, 0x09) => Ok(vec![]),
            (0x21, 0x0a) => {
                self.idle = (setup.value >> 8) as u8;
                Ok(vec![])
            }
            (0x21, 0x0b) => {
                self.protocol = setup.value as u8 & 1;
                Ok(vec![])
            }
            _ => self.standard.control(setup),
        }
    }

    fn send(&mut self, endpoint: u8, max: usize) -> Result<Vec<u8>, Refusal> {
        if endpoint != 1 || self.standard.is_halted(1, true) {
            return Err(Refusal::Stall);
        }
        let mut report = self.waiting.pop_front().ok_or(Refusal::NotReady)?;
        self.last.clone_from(&report);
        report.truncate(max);
        Ok(report)
    }

    fn receive(&mut self, _: u8, _: &[u8]) -> Result<(), Refusal> {
        Err(Refusal::Stall)
    }

    fn input(&mut self, report: &[u8]) {
        if report.len() != self.last.len() || self.standard.configured == 0 {
            return;
        }
        // Only the latest position matters while the buttons and the wheel stay the same.
        if self.kind == Kind::Pointer
            && let Some(last) = self.waiting.back_mut()
            && last[0] == report[0]
            && last[5] == 0
        {
            last.copy_from_slice(report);
        } else if self.waiting.len() < MAX_WAITING {
            self.waiting.push_back(report.to_vec());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn moves_are_merged_but_clicks_are_not() {
        let mut pointer = Hid::pointer();
        pointer.input(&[0, 1, 0, 1, 0, 0]);
        assert_eq!(
            pointer.send(1, 64),
            Err(Refusal::NotReady),
            "not set up yet"
        );
        pointer
            .control(Setup::new([0, 9, 1, 0, 0, 0, 0, 0]), &[])
            .unwrap();
        for report in [
            [0, 1, 0, 1, 0, 0],
            [0, 2, 0, 2, 0, 0],
            [1, 2, 0, 2, 0, 0],
            [0; 6],
        ] {
            pointer.input(&report);
        }
        assert_eq!(pointer.send(1, 64).unwrap(), [0, 2, 0, 2, 0, 0]);
        assert_eq!(pointer.send(1, 64).unwrap(), [1, 2, 0, 2, 0, 0]);
        assert_eq!(pointer.send(1, 2).unwrap(), [0, 0]);
        assert_eq!(pointer.send(1, 64), Err(Refusal::NotReady));
    }

    #[test]
    fn descriptors_agree_with_each_other() {
        for hid in [Hid::keyboard(), Hid::pointer()] {
            let configuration = &hid.standard.configuration;
            assert_eq!(usize::from(configuration[2]), configuration.len());
            assert_eq!(configuration[25], hid.descriptor.len() as u8);
            // Opened collections are closed again.
            assert_eq!(hid.descriptor.last(), Some(&0xc0));
        }
    }
}
