//! Pictures on their way back into the guest's memory.
//!
//! Windows asks for this with every picture of a program that shows them the old way, without
//! flipping. virglrenderer can do it too, but changes the order of the colours one pixel at a time.
//! Here the graphics card does that.

use crate::egl::Display;
use crate::ffi::{Context, ContextParameters, Gles, TextureInfo};
use perp_devices::gpu::Transfer;

use std::ptr::{null, null_mut};

/// For smaller pictures, changing the context takes longer than what it saves.
const FEWEST_PIXELS: u32 = 1 << 19;
/// The largest side of a texture.
const MOST_ACROSS: u32 = 16384;

/// Has a context of its own, so that the renderer finds its own as it left it.
pub struct Readback {
    gles: &'static Gles,
    context: Context,
    frame: u32,
    buffer: u32,
    /// The size of the buffer.
    len: usize,
}

impl Readback {
    /// The renderer's context has to be the current one, because this shares its textures.
    pub fn new(display: &Display) -> Option<Self> {
        let gles = Gles::get().ok()?;
        let before = display.current();
        if before.is_null() {
            return None;
        }
        let context = display.create_context(&ContextParameters {
            version: 0,
            shared: true,
            major: 3,
            minor: 0,
            is_compatible: 0,
        });
        if context.is_null() {
            return None;
        }
        let mut new = Self {
            gles,
            context,
            frame: 0,
            buffer: 0,
            len: 0,
        };
        new.with_context(display, |new| {
            // SAFETY: the context is current, and each writes one number.
            unsafe {
                (gles.new_frames)(1, &mut new.frame);
                (gles.new_buffers)(1, &mut new.buffer);
            }
            Some(())
        })?;
        Some(new)
    }

    /// Fails if this is nothing for us. Then nothing has happened, and the renderer has to do it.
    pub fn store(
        &mut self,
        display: &Display,
        texture: &TextureInfo,
        transfer: &Transfer,
        places: &[libc::iovec],
    ) -> Option<()> {
        const UPSIDE_DOWN: u32 = 1;
        let [x, y, z] = transfer.start;
        let [width, height, depth] = transfer.size;
        let is_inside = |start: u32, size: u32, all: u32| {
            size > 0 && all <= MOST_ACROSS && start.checked_add(size).is_some_and(|end| end <= all)
        };
        let is_fine = texture.texture != 0
            && texture.flags & UPSIDE_DOWN == 0
            && (texture.depth, transfer.level, z, depth) == (1, 0, 0, 1)
            && is_inside(x, width, texture.width)
            && is_inside(y, height, texture.height)
            && width * height >= FEWEST_PIXELS;
        if !is_fine {
            return None;
        }
        let order = order(texture.format)?;
        let row = width as usize * 4;
        let stride = match transfer.stride {
            0 => texture.width as usize * 4,
            stride => stride as usize,
        };
        let layout = Layout {
            offset: usize::try_from(transfer.offset).ok()?,
            stride,
            row,
            rows: height as usize,
        };
        if !layout.fits(places) {
            return None;
        }
        let area = [x, y, width, height].map(|number| number as i32);
        self.with_context(display, |this| {
            // SAFETY: the context is current, and the area inside of the texture.
            unsafe {
                this.read(texture.texture, area, order, row * layout.rows, |data| {
                    // They are large enough, as checked above, and in the guest's memory.
                    layout.scatter(data, places);
                })
            }
        })
    }

    /// Runs `work` with our context, and then goes back to the one from before.
    fn with_context<T>(
        &mut self,
        display: &Display,
        work: impl FnOnce(&mut Self) -> Option<T>,
    ) -> Option<T> {
        let before = display.current();
        // SAFETY: ours exists until `close`. The other one is the current one, or null.
        unsafe {
            let result = display.make_current(self.context).then(|| work(self));
            display.make_current(before);
            result?
        }
    }

    /// Gives the picture to `take`, one row right after the other.
    ///
    /// # Safety
    ///
    /// The context is current. `area` is inside of the texture and needs `len` bytes.
    unsafe fn read(
        &mut self,
        texture: u32,
        [x, y, width, height]: [i32; 4],
        order: u32,
        len: usize,
        take: impl FnOnce(&[u8]),
    ) -> Option<()> {
        const FRAME: u32 = 0x8ca8;
        const COLOUR: u32 = 0x8ce0;
        const COMPLETE: u32 = 0x8cd5;
        const FLAT: u32 = 0x0de1;
        const BUFFER: u32 = 0x88eb;
        const READ_OFTEN: u32 = 0x88e1;
        const BYTES: u32 = 0x1401;
        const TO_READ: u32 = 1;
        let gles = self.gles;
        // SAFETY: all names are ours, except for that of the texture. A wrong one is an error of
        // OpenGL, after which the frame is not complete. The buffer has room for `len` bytes, and
        // is not changed while it is mapped.
        unsafe {
            (gles.bind_frame)(FRAME, self.frame);
            (gles.attach_texture)(FRAME, COLOUR, FLAT, texture, 0);
            let mut is_done = (gles.frame_status)(FRAME) == COMPLETE;
            if is_done {
                (gles.bind_buffer)(BUFFER, self.buffer);
                if self.len < len {
                    (gles.size_buffer)(BUFFER, len as isize, null(), READ_OFTEN);
                    self.len = len;
                }
                (gles.read_pixels)(x, y, width, height, order, BYTES, null_mut());
                is_done = (gles.error)() == 0;
                if is_done {
                    let data = (gles.map_buffer)(BUFFER, 0, len as isize, TO_READ);
                    is_done = !data.is_null();
                    if is_done {
                        take(std::slice::from_raw_parts(data.cast(), len));
                        (gles.unmap_buffer)(BUFFER);
                    }
                }
            }
            (gles.attach_texture)(FRAME, COLOUR, FLAT, 0, 0);
            if !is_done {
                self.len = 0;
                // There can be one of each kind.
                for _ in 0..8 {
                    if (gles.error)() == 0 {
                        break;
                    }
                }
            }
            is_done.then_some(())
        }
    }

    pub fn close(self, display: &Display) {
        // SAFETY: it is ours, never current outside of `with_context`, and not used again.
        unsafe { display.destroy_context(self.context) };
    }
}

/// In which order OpenGL has to write the colours for one of the renderer's formats.
fn order(format: u32) -> Option<u32> {
    const RED_FIRST: u32 = 0x1908;
    const BLUE_FIRST: u32 = 0x80e1;
    match format {
        1 | 2 => Some(BLUE_FIRST),
        67 | 134 => Some(RED_FIRST),
        _ => None,
    }
}

/// Where the rows of a picture go.
struct Layout {
    offset: usize,
    stride: usize,
    row: usize,
    rows: usize,
}

impl Layout {
    fn fits(&self, places: &[libc::iovec]) -> bool {
        let room: usize = places.iter().map(|place| place.iov_len).sum();
        let end = (self.rows.saturating_sub(1))
            .checked_mul(self.stride)
            .and_then(|start| start.checked_add(self.row)?.checked_add(self.offset));
        self.stride >= self.row && end.is_some_and(|end| end <= room)
    }

    /// # Safety
    ///
    /// The picture fits into the places, which are writable memory outside of `data`.
    unsafe fn scatter(&self, data: &[u8], places: &[libc::iovec]) {
        let mut places = places.iter();
        // The current place, and how far it is from the start of the first one.
        let (mut place, mut start) = (places.next(), 0);
        for (number, mut row) in data.chunks_exact(self.row).take(self.rows).enumerate() {
            let mut to = self.offset + number * self.stride;
            while let (Some(current), false) = (place, row.is_empty()) {
                let within = to - start;
                if within >= current.iov_len {
                    start += current.iov_len;
                    place = places.next();
                    continue;
                }
                let (now, later) = row.split_at(row.len().min(current.iov_len - within));
                // SAFETY: as the caller promises. It ends where the place does, or before.
                unsafe {
                    let target = current.iov_base.cast::<u8>().add(within);
                    target.copy_from_nonoverlapping(now.as_ptr(), now.len());
                }
                to += now.len();
                row = later;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::c_void;

    fn places(memory: &mut [Vec<u8>]) -> Vec<libc::iovec> {
        memory
            .iter_mut()
            .map(|piece| libc::iovec {
                iov_base: piece.as_mut_ptr().cast::<c_void>(),
                iov_len: piece.len(),
            })
            .collect()
    }

    #[test]
    fn scatters_rows_over_places() {
        let data: Vec<u8> = (1..=12).collect();
        for sizes in [&[40][..], &[3, 0, 5, 1, 31], &[7, 7, 7, 7, 7, 7]] {
            let mut memory: Vec<_> = sizes.iter().map(|&size| vec![0; size]).collect();
            let layout = Layout {
                offset: 2,
                stride: 6,
                row: 4,
                rows: 3,
            };
            let list = places(&mut memory);
            assert!(layout.fits(&list));
            // SAFETY: it fits, and the memory is ours.
            unsafe { layout.scatter(&data, &list) };
            let mut wanted = vec![0; sizes.iter().sum()];
            for (row, bytes) in data.chunks(4).enumerate() {
                wanted[2 + row * 6..][..4].copy_from_slice(bytes);
            }
            assert_eq!(memory.concat(), wanted);
        }
    }

    #[test]
    fn refuses_what_does_not_fit() {
        let mut memory = [vec![0; 10], vec![0; 8]];
        let list = places(&mut memory);
        let layout = |offset, stride, row, rows| Layout {
            offset,
            stride,
            row,
            rows,
        };
        assert!(layout(2, 6, 4, 3).fits(&list));
        assert!(!layout(3, 6, 4, 3).fits(&list));
        assert!(!layout(0, 3, 4, 2).fits(&list));
        assert!(!layout(usize::MAX, 6, 4, 3).fits(&list));
        assert!(!layout(0, usize::MAX, 4, 3).fits(&list));
        assert!(!layout(0, 6, 4, 1).fits(&[]));
    }
}
