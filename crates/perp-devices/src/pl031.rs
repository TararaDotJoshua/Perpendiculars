//! An Arm PL031 real-time clock. The alarm is not supported, as no guest we run uses it.

use crate::{Device, reply, value_of};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

const DATA: u64 = 0x00;
const LOAD: u64 = 0x08;
const CONTROL: u64 = 0x0c;
const IDENTITY: [u8; 8] = [0x31, 0x10, 0x04, 0x00, 0x0d, 0xf0, 0x05, 0xb1];

/// Follows the Mac's clock, plus whatever offset the guest set.
pub struct Pl031 {
    offset: AtomicU32,
}

impl Pl031 {
    /// `offset` is how many seconds the clock is ahead of UTC at first. Windows expects local time,
    /// and everybody else UTC.
    pub fn new(offset: i32) -> Self {
        Self {
            offset: AtomicU32::new(offset.cast_unsigned()),
        }
    }
}

fn now() -> u32 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |time| time.as_secs() as u32)
}

impl Device for Pl031 {
    fn read(&self, offset: u64, data: &mut [u8]) {
        let value = match offset {
            DATA | LOAD => now().wrapping_add(self.offset.load(Ordering::Relaxed)),
            CONTROL => 1,
            0xfe0..=0xfff => IDENTITY[(offset as usize - 0xfe0) / 4].into(),
            _ => 0,
        };
        reply(data, value.into());
    }

    fn write(&self, offset: u64, data: &[u8]) {
        if offset == LOAD {
            let offset = (value_of(data) as u32).wrapping_sub(now());
            self.offset.store(offset, Ordering::Relaxed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_the_time_the_guest_sets() {
        let clock = Pl031::new(-3600);
        let mut data = [0; 4];
        clock.read(DATA, &mut data);
        assert!(u32::from_le_bytes(data).abs_diff(now() - 3600) <= 1);
        clock.write(LOAD, &1000u32.to_le_bytes());
        clock.read(DATA, &mut data);
        assert!((1000..=1001).contains(&u32::from_le_bytes(data)));
    }
}
