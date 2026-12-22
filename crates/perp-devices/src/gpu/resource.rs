//! Pictures that the driver keeps with the device, and where they are in the guest's memory.

use std::sync::Arc;
use vm_memory::{Bytes, GuestAddress, GuestMemoryMmap};

/// A part of a picture, in pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Area {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl Area {
    /// Whether it is all within a picture of this size.
    pub fn fits(&self, width: u32, height: u32) -> bool {
        let within =
            |start: u32, len: u32, end: u32| start.checked_add(len).is_some_and(|e| e <= end);
        within(self.x, self.width, width) && within(self.y, self.height, height)
    }

    /// The part that both cover.
    pub fn overlap(&self, other: &Self) -> Option<Self> {
        let cross = |a: u32, a_len: u32, b: u32, b_len: u32| {
            let start = a.max(b);
            let end = a.saturating_add(a_len).min(b.saturating_add(b_len));
            (start < end).then(|| (start, end - start))
        };
        let (x, width) = cross(self.x, self.width, other.x, other.width)?;
        let (y, height) = cross(self.y, self.height, other.y, other.height)?;
        Some(Self {
            x,
            y,
            width,
            height,
        })
    }
}

/// Pieces of guest memory that make up one buffer.
#[derive(Debug, Default, Clone)]
pub struct Backing {
    /// Where each piece starts in the buffer, and where it is.
    pieces: Vec<(u64, GuestAddress, u32)>,
}

impl Backing {
    /// Takes the driver's list: an address, a length and four unused bytes for each piece.
    pub fn new(list: &[[u8; 16]]) -> Self {
        let mut start = 0;
        let pieces = list.iter().map(|entry| {
            let (address, rest) = entry.split_at(8);
            let address = u64::from_le_bytes(address.try_into().unwrap_or_default());
            let len = u32::from_le_bytes([rest[0], rest[1], rest[2], rest[3]]);
            let piece = (start, GuestAddress(address), len);
            start += u64::from(len);
            piece
        });
        Self {
            pieces: pieces.collect(),
        }
    }

    /// Where the pieces are, and their lengths. Some may lie outside of the guest's memory.
    pub fn pieces(&self) -> impl ExactSizeIterator<Item = (GuestAddress, u32)> {
        self.pieces.iter().map(|&(_, address, len)| (address, len))
    }

    /// Reads from `offset` on. Returns false if the buffer or the guest's memory ends before.
    pub(super) fn read(
        &self,
        memory: &GuestMemoryMmap,
        mut offset: u64,
        mut data: &mut [u8],
    ) -> bool {
        let mut at = self
            .pieces
            .partition_point(|piece| piece.0 <= offset)
            .wrapping_sub(1);
        while !data.is_empty() {
            let Some(&(start, address, len)) = self.pieces.get(at) else {
                return false;
            };
            let skip = offset - start;
            let count = u64::from(len).saturating_sub(skip).min(data.len() as u64);
            let (now, later) = data.split_at_mut(count as usize);
            let place = address.0.checked_add(skip).map(GuestAddress);
            if place.is_none_or(|place| memory.read_slice(now, place).is_err()) {
                return false;
            }
            data = later;
            offset += count;
            at += 1;
        }
        true
    }
}

/// Which byte of a pixel in memory holds blue, green, red and opacity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Format([u8; 4]);

impl Format {
    pub fn new(number: u32) -> Option<Self> {
        Some(Self(match number {
            1 | 2 => [0, 1, 2, 3],
            3 | 4 => [3, 2, 1, 0],
            67 | 134 => [2, 1, 0, 3],
            68 | 121 => [1, 2, 3, 0],
            _ => return None,
        }))
    }

    /// Whether the lowest byte is red and the third one blue.
    pub fn is_red_first(self) -> Option<bool> {
        match self.0[..3] {
            [0, 1, 2] => Some(false),
            [2, 1, 0] => Some(true),
            _ => None,
        }
    }

    /// Converts to blue, green, red and opacity from the lowest byte on.
    pub fn convert(self, pixel: [u8; 4]) -> u32 {
        u32::from_le_bytes(self.0.map(|at| pixel[usize::from(at)]))
    }
}

pub struct Resource {
    pub width: u32,
    pub height: u32,
    format: Format,
    pub pixels: Vec<u32>,
    pub backing: Option<Backing>,
}

impl Resource {
    pub fn new(width: u32, height: u32, format: Format) -> Self {
        Self {
            width,
            height,
            format,
            pixels: vec![0; width as usize * height as usize],
            backing: None,
        }
    }

    /// Copies an area from guest memory, where its first pixel is at `offset` of the buffer.
    pub fn load(&mut self, memory: &Arc<GuestMemoryMmap>, area: Area, offset: u64) -> bool {
        let Some(backing) = &self.backing else {
            return false;
        };
        if !area.fits(self.width, self.height) {
            return false;
        }
        let across = self.width as usize;
        let mut row = vec![0; area.width as usize * 4];
        for y in 0..area.height as usize {
            let offset = offset.checked_add((y * across * 4) as u64);
            if offset.is_none_or(|offset| !backing.read(memory, offset, &mut row)) {
                return false;
            }
            let start = (area.y as usize + y) * across + area.x as usize;
            let target = &mut self.pixels[start..start + area.width as usize];
            for (to, from) in target.iter_mut().zip(row.as_chunks().0) {
                *to = self.format.convert(*from);
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn piece(address: u64, len: u32) -> [u8; 16] {
        let mut entry = [0; 16];
        entry[..8].copy_from_slice(&address.to_le_bytes());
        entry[8..12].copy_from_slice(&len.to_le_bytes());
        entry
    }

    #[test]
    fn reads_across_pieces() {
        let memory = GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 0x1000)]).unwrap();
        let bytes: Vec<u8> = (0..=255).collect();
        memory.write_slice(&bytes, GuestAddress(0)).unwrap();
        let backing = Backing::new(&[piece(10, 3), piece(0, 0), piece(100, 5), piece(0xfff, 9)]);
        let read = |offset: u64, len: usize| {
            let mut data = vec![0; len];
            backing.read(&memory, offset, &mut data).then_some(data)
        };
        assert_eq!(read(0, 8), Some(vec![10, 11, 12, 100, 101, 102, 103, 104]));
        assert_eq!(read(2, 2), Some(vec![12, 100]));
        assert_eq!(read(3, 1), Some(vec![100]));
        assert_eq!(read(8, 0), Some(vec![]));
        assert_eq!(read(7, 3), None, "outside the guest's memory");
        assert_eq!(read(16, 2), None, "past the end");
        assert_eq!(read(u64::MAX, 1), None);
        assert!(!Backing::default().read(&memory, 0, &mut [0]));
    }

    #[test]
    fn areas_overlap() {
        let area = |x, y, width, height| Area {
            x,
            y,
            width,
            height,
        };
        assert_eq!(
            area(0, 0, 4, 4).overlap(&area(2, 3, 9, 9)),
            Some(area(2, 3, 2, 1))
        );
        assert_eq!(area(0, 0, 4, 4).overlap(&area(4, 0, 1, 1)), None);
        assert!(!area(u32::MAX, 0, 2, 1).fits(u32::MAX, 1));
        let huge = area(1, 1, u32::MAX, u32::MAX);
        assert!(huge.overlap(&huge).is_some());
    }
}
