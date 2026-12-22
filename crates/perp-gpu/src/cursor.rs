//! The guest's pointer as one of macOS.

use objc2::rc::Retained;
use objc2::{AnyThread, MainThreadMarker};
use objc2_app_kit::{NSBitmapImageRep, NSCursor, NSDeviceRGBColorSpace, NSImage};
use objc2_foundation::{NSPoint, NSSize};
use perp_devices::gpu::Pointer;
use std::ptr::null_mut;

/// The largest side of a pointer, in pixels. Those of virtio have 64.
const LARGEST_SIDE: u32 = 256;

pub struct Cursor(Retained<NSCursor>);

impl Cursor {
    /// `scale` is how many pixels of the pointer make one point of the Mac's screen.
    pub fn new(pointer: &Pointer, scale: f64) -> Option<Self> {
        let (width, height) = (pointer.width as usize, pointer.height as usize);
        let is_fine = width > 0
            && height > 0
            && pointer.width.max(pointer.height) <= LARGEST_SIDE
            && pointer.pixels.len() == width * height
            && pointer.hot.0 < pointer.width
            && pointer.hot.1 < pointer.height
            && scale.is_finite()
            && scale > 0.0;
        if !is_fine {
            return None;
        }
        // SAFETY: without planes it makes its own, which have the usual form for these numbers.
        let bitmap = unsafe {
            NSBitmapImageRep::initWithBitmapDataPlanes_pixelsWide_pixelsHigh_bitsPerSample_samplesPerPixel_hasAlpha_isPlanar_colorSpaceName_bytesPerRow_bitsPerPixel(
                NSBitmapImageRep::alloc(),
                null_mut(),
                width as isize,
                height as isize,
                8,
                4,
                true,
                false,
                NSDeviceRGBColorSpace,
                width as isize * 4,
                32,
            )
        }?;
        let data = bitmap.bitmapData();
        if data.is_null() {
            return None;
        }
        let bytes: Vec<u8> = pointer.pixels.iter().copied().flat_map(multiply).collect();
        // SAFETY: there is room for four bytes for each pixel, and nobody else has it yet.
        unsafe { data.copy_from_nonoverlapping(bytes.as_ptr(), bytes.len()) };
        let points = |pixels: u32| f64::from(pixels) / scale;
        let size = NSSize::new(points(pointer.width), points(pointer.height));
        bitmap.setSize(size);
        let image = NSImage::initWithSize(NSImage::alloc(), size);
        image.addRepresentation(&bitmap);
        let hot = NSPoint::new(points(pointer.hot.0), points(pointer.hot.1));
        Some(Self(NSCursor::initWithImage_hotSpot(
            NSCursor::alloc(),
            &image,
            hot,
        )))
    }

    /// The one that macOS usually has.
    pub fn arrow() -> Self {
        Self(NSCursor::arrowCursor())
    }

    pub fn invisible() -> Option<Self> {
        let pointer = Pointer {
            width: 1,
            height: 1,
            pixels: vec![0],
            hot: (0, 0),
        };
        Self::new(&pointer, 1.0)
    }

    /// Shows it until something else sets another one.
    pub fn set(&self, _: MainThreadMarker) {
        self.0.set();
    }

    /// Whether it is the one that this program has set last. macOS may show another one.
    pub fn is_set(&self, _: MainThreadMarker) -> bool {
        NSCursor::currentCursor() == self.0
    }
}

/// Red, green, blue and opacity, with the colours multiplied with the opacity.
fn multiply(pixel: u32) -> [u8; 4] {
    let [blue, green, red, opacity] = pixel.to_le_bytes();
    let part = |colour: u8| ((u32::from(colour) * u32::from(opacity) + 127) / 255) as u8;
    [part(red), part(green), part(blue), opacity]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn takes_only_whole_pointers() {
        let pointer = Pointer {
            width: 2,
            height: 1,
            pixels: vec![0xff01_0203, 0x80ff_0000],
            hot: (1, 0),
        };
        assert!(Cursor::new(&pointer, 2.0).is_some());
        assert!(Cursor::new(&pointer, 0.0).is_none());
        assert!(Cursor::new(&pointer, f64::NAN).is_none());
        for bad in [
            Pointer {
                width: 3,
                ..pointer.clone()
            },
            Pointer {
                hot: (2, 0),
                ..pointer.clone()
            },
            Pointer {
                width: 0,
                height: 0,
                ..pointer.clone()
            },
            Pointer::default(),
        ] {
            assert!(Cursor::new(&bad, 1.0).is_none());
        }
        assert_eq!(multiply(0x80ff_0001), [128, 0, 1, 128]);
    }
}
