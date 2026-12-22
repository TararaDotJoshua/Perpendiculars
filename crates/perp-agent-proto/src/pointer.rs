//! The guest's pointer, for a host that draws it.

use serde::{Deserialize, Serialize};

/// The largest side. The guest makes larger ones smaller.
pub const LARGEST_SIDE: u32 = 256;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Shape {
    pub width: u32,
    pub height: u32,
    /// The pixel of it that points: from the left, and from the top.
    pub hot: [u32; 2],
    /// Row by row, eight hexadecimal digits for each pixel: opacity, red, green and blue.
    pub pixels: String,
}

impl Shape {
    /// Nothing if it is not what it says.
    pub fn pixels(&self) -> Option<Vec<u32>> {
        let sides = 1..=LARGEST_SIDE;
        let is_fine = sides.contains(&self.width)
            && sides.contains(&self.height)
            && self.hot[0] < self.width
            && self.hot[1] < self.height
            && self.pixels.len() == (self.width * self.height * 8) as usize
            && self.pixels.bytes().all(|digit| digit.is_ascii_hexdigit());
        let digits = is_fine.then_some(self.pixels.as_bytes())?;
        let pixels = digits.chunks(8).map(|pixel| {
            let digit = |digit: &u8| char::from(*digit).to_digit(16).unwrap_or_default();
            pixel.iter().fold(0, |all, next| all << 4 | digit(next))
        });
        Some(pixels.collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn takes_only_shapes_that_are_whole() {
        let shape = Shape {
            width: 2,
            height: 1,
            hot: [1, 0],
            pixels: "ff00000180aBcDeF".into(),
        };
        assert_eq!(shape.pixels(), Some(vec![0xff00_0001, 0x80ab_cdef]));
        let with = |change: fn(&mut Shape)| {
            let mut shape = shape.clone();
            change(&mut shape);
            shape.pixels()
        };
        assert_eq!(with(|shape| shape.width = 1), None);
        assert_eq!(with(|shape| shape.hot = [2, 0]), None);
        assert_eq!(with(|shape| shape.pixels = "+f00000180aBcDeF".into()), None);
        assert_eq!(with(|shape| shape.pixels = "ü".repeat(8)), None);
        assert_eq!(with(|shape| (shape.width, shape.height) = (0, 0)), None);
        assert_eq!(with(|shape| shape.width = u32::MAX), None);
    }
}
