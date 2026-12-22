//! Sends guest accesses to the device at that address.

use std::collections::BTreeMap;
use std::sync::Arc;

/// A device with memory-mapped registers. Several vCPUs may access it at the same time.
///
/// `offset` is relative to the start of the device, and `data` never reaches past its end.
pub trait Device: Send + Sync {
    fn read(&self, offset: u64, data: &mut [u8]);
    fn write(&self, offset: u64, data: &[u8]);
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error("a device at {base:#x} with {size:#x} bytes does not fit next to the others")]
pub struct Overlap {
    base: u64,
    size: u64,
}

#[derive(Default, Clone)]
pub struct Bus {
    devices: BTreeMap<u64, (u64, Arc<dyn Device>)>,
}

impl Bus {
    pub fn add(&mut self, base: u64, size: u64, device: Arc<dyn Device>) -> Result<(), Overlap> {
        let overlap = Overlap { base, size };
        let Some(end) = base.checked_add(size).filter(|_| size > 0) else {
            return Err(overlap);
        };
        if let Some((start, (size, _))) = self.devices.range(..end).next_back()
            && start + size > base
        {
            return Err(overlap);
        }
        self.devices.insert(base, (size, device));
        Ok(())
    }

    /// Returns false if there is no device at this address.
    #[must_use]
    pub fn read(&self, address: u64, data: &mut [u8]) -> bool {
        self.find(address, data.len())
            .map(|(offset, device)| device.read(offset, data))
            .is_some()
    }

    #[must_use]
    pub fn write(&self, address: u64, data: &[u8]) -> bool {
        self.find(address, data.len())
            .map(|(offset, device)| device.write(offset, data))
            .is_some()
    }

    fn find(&self, address: u64, len: usize) -> Option<(u64, &dyn Device)> {
        let (base, (size, device)) = self.devices.range(..=address).next_back()?;
        let offset = address - base;
        (offset.checked_add(len as u64)? <= *size).then_some((offset, device.as_ref()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Echo;
    impl Device for Echo {
        fn read(&self, offset: u64, data: &mut [u8]) {
            crate::reply(data, offset);
        }
        fn write(&self, _: u64, _: &[u8]) {}
    }

    #[test]
    fn finds_devices_and_refuses_gaps_and_straddles() {
        let mut bus = Bus::default();
        bus.add(0x1000, 0x100, Arc::new(Echo)).unwrap();
        bus.add(0x1100, 0x100, Arc::new(Echo)).unwrap();
        let mut data = [0; 4];
        assert!(bus.read(0x1104, &mut data));
        assert_eq!(data, [4, 0, 0, 0]);
        assert!(!bus.read(0xfff, &mut data));
        assert!(!bus.read(0x11fe, &mut data));
        assert!(!bus.read(u64::MAX, &mut data));
        assert!(!bus.write(0x1200, &data));
    }

    #[test]
    fn rejects_overlaps() {
        let mut bus = Bus::default();
        bus.add(0x1000, 0x100, Arc::new(Echo)).unwrap();
        for (base, size) in [
            (0x10ff, 1),
            (0xfff, 2),
            (0x1000, 0x100),
            (0, 0x2000),
            (5, 0),
        ] {
            assert!(bus.add(base, size, Arc::new(Echo)).is_err(), "{base:#x}");
        }
        assert!(bus.add(u64::MAX, 2, Arc::new(Echo)).is_err());
        bus.add(0xf00, 0x100, Arc::new(Echo)).unwrap();
    }
}
