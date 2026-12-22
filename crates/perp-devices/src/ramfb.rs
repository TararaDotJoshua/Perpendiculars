//! The guest's picture, before it has a graphics driver.
//!
//! The firmware writes to a file of [`FwCfg`](crate::fw_cfg::FwCfg) where in its memory the
//! picture is. Windows and Linux then keep drawing there.

use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use vm_memory::{Bytes, GuestAddress, GuestMemoryBackend, GuestMemoryMmap};

pub const FILE: &str = "etc/ramfb";
pub const FILE_SIZE: usize = 28;
/// Four bytes for each pixel: blue, green, red and one that is not used.
const XRGB8888: u32 = 0x3432_5258;
const LARGEST_SIDE: u32 = 8192;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Place {
    address: u64,
    width: u32,
    height: u32,
    stride: u32,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Picture {
    pub width: u32,
    pub height: u32,
    /// Rows from top to bottom, with blue in the lowest byte.
    pub pixels: Vec<u32>,
}

pub struct RamFb {
    memory: Arc<GuestMemoryMmap>,
    place: Mutex<Option<Place>>,
    leftover: Mutex<Leftover>,
}

/// What the guest drew here before its graphics driver took over.
#[derive(Default)]
enum Leftover {
    #[default]
    None,
    Since(Instant),
    Cleared,
}

impl RamFb {
    pub fn new(memory: Arc<GuestMemoryMmap>) -> Self {
        Self {
            memory,
            place: Mutex::default(),
            leftover: Mutex::default(),
        }
    }

    /// Takes the contents that the guest gave the file.
    pub fn configure(&self, file: &[u8]) {
        let place = self.parse(file);
        *lock(&self.place) = place;
    }

    /// To be called while a graphics driver shows the guest's picture. Clears what was drawn here
    /// before. Otherwise it would come back when the driver ends, for example while the guest turns
    /// off. What the guest draws here from then on, for example that it crashed, can be seen.
    pub fn retire(&self) {
        self.retire_after(Duration::from_secs(2));
    }

    /// The guest may still draw here for a moment after the driver has started.
    fn retire_after(&self, delay: Duration) {
        let mut leftover = lock(&self.leftover);
        match *leftover {
            Leftover::None => *leftover = Leftover::Since(Instant::now()),
            Leftover::Since(start) if start.elapsed() >= delay => {
                self.clear();
                *leftover = Leftover::Cleared;
            }
            Leftover::Since(_) | Leftover::Cleared => {}
        }
    }

    fn clear(&self) {
        let Some(place) = *lock(&self.place) else {
            return;
        };
        let row = vec![0; place.width as usize * 4];
        for y in 0..u64::from(place.height) {
            let address = GuestAddress(place.address + y * u64::from(place.stride));
            // The place was checked.
            let _ = self.memory.write_slice(&row, address);
        }
    }

    fn parse(&self, file: &[u8]) -> Option<Place> {
        let word = |at: usize| Some(u32::from_be_bytes(file.get(at..at + 4)?.try_into().ok()?));
        let place = Place {
            address: u64::from(word(0)?) << 32 | u64::from(word(4)?),
            width: word(16)?,
            height: word(20)?,
            stride: word(24)?,
        };
        let sides = 1..=LARGEST_SIDE;
        let is_sane = word(8)? == XRGB8888
            && sides.contains(&place.width)
            && sides.contains(&place.height)
            && (place.width * 4..=LARGEST_SIDE * 4).contains(&place.stride);
        let size = place.stride as usize * place.height as usize;
        (is_sane && self.memory.check_range(GuestAddress(place.address), size)).then_some(place)
    }

    /// Copies the picture as it is now. Returns false if there is none.
    pub fn copy_to(&self, picture: &mut Picture) -> bool {
        let Some(place) = *lock(&self.place) else {
            return false;
        };
        *lock(&self.leftover) = Leftover::None;
        (picture.width, picture.height) = (place.width, place.height);
        picture.pixels.clear();
        let mut row = vec![0; place.width as usize * 4];
        for y in 0..u64::from(place.height) {
            let address = GuestAddress(place.address + y * u64::from(place.stride));
            if self.memory.read_slice(&mut row, address).is_err() {
                return false;
            }
            let pixels = row.as_chunks().0.iter();
            picture
                .pixels
                .extend(pixels.map(|&pixel| u32::from_le_bytes(pixel) & 0xff_ffff));
        }
        true
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(address: u64, format: u32, width: u32, height: u32, stride: u32) -> Vec<u8> {
        let mut file = address.to_be_bytes().to_vec();
        file.extend(
            [format, 0, width, height, stride]
                .iter()
                .flat_map(|v| v.to_be_bytes()),
        );
        file
    }

    #[test]
    fn copies_the_picture() {
        let memory = GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 0x1000)]).unwrap();
        memory
            .write_slice(&[1, 2, 3, 255], GuestAddress(0x100 + 16 + 4))
            .unwrap();
        let screen = RamFb::new(Arc::new(memory));
        let mut picture = Picture::default();
        assert!(!screen.copy_to(&mut picture));
        screen.configure(&file(0x100, XRGB8888, 2, 2, 16));
        assert!(screen.copy_to(&mut picture));
        assert_eq!((picture.width, picture.height), (2, 2));
        assert_eq!(picture.pixels, [0, 0, 0, 0x03_0201]);
    }

    #[test]
    fn old_pictures_do_not_come_back() {
        let memory = GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 0x1000)]).unwrap();
        let memory = Arc::new(memory);
        let screen = RamFb::new(memory.clone());
        screen.configure(&file(0x100, XRGB8888, 2, 2, 16));
        let draw = || memory.write_slice(&[7; 64], GuestAddress(0xf0)).unwrap();
        let mut picture = Picture::default();

        draw();
        screen.retire();
        screen.retire();
        assert!(screen.copy_to(&mut picture));
        assert_eq!(picture.pixels, [0x07_0707; 4]);

        // Only the picture itself is cleared.
        screen.retire_after(Duration::ZERO);
        screen.retire_after(Duration::ZERO);
        let mut around = [0; 64];
        memory.read_slice(&mut around, GuestAddress(0xf0)).unwrap();
        assert_eq!(around.iter().filter(|&&byte| byte == 0).count(), 16);

        // Later pictures are not lost while the driver has a break.
        draw();
        screen.retire_after(Duration::ZERO);
        assert!(screen.copy_to(&mut picture));
        assert_eq!(picture.pixels, [0x07_0707; 4]);
    }

    #[test]
    fn refuses_what_does_not_fit() {
        let memory = GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 0x1000)]).unwrap();
        let screen = RamFb::new(Arc::new(memory));
        for bad in [
            file(0xff0, XRGB8888, 2, 2, 16),
            file(u64::MAX, XRGB8888, 2, 2, 16),
            file(0, 1, 2, 2, 16),
            file(0, XRGB8888, 0, 2, 16),
            file(0, XRGB8888, 2, 2, 4),
            file(0, XRGB8888, u32::MAX, u32::MAX, u32::MAX),
            vec![0; 5],
        ] {
            screen.configure(&bad);
            assert!(!screen.copy_to(&mut Picture::default()));
        }
    }
}
