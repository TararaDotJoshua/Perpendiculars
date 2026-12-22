//! Pictures on their way to the screen, which never leave the graphics card.

use crate::memory::View;
use block2::RcBlock;
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::ProtocolObject;
use objc2_metal::{
    MTLBlitCommandEncoder, MTLBuffer, MTLCommandBuffer, MTLCommandEncoder, MTLCommandQueue,
    MTLCreateSystemDefaultDevice, MTLDevice, MTLOrigin, MTLPixelFormat, MTLResourceOptions,
    MTLSize, MTLStorageMode, MTLTexture, MTLTextureDescriptor, MTLTextureUsage,
};
use perp_devices::gpu::{Frame, Plane, Refused};
use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

pub type Device = ProtocolObject<dyn MTLDevice>;
pub type Queue = ProtocolObject<dyn MTLCommandQueue>;

/// The largest side of a texture.
const MOST_ACROSS: u32 = 16384;
/// How many textures to keep for the next pictures: one is shown, one is about to be, and one is
/// being filled.
const SPARE: usize = 3;

/// The graphics card. Everything that this process gives it goes through one queue, so that a
/// picture is copied before it is drawn, and drawn before its texture gets the next one.
pub struct Metal {
    pub device: Retained<Device>,
    pub queue: Retained<Queue>,
}

impl Metal {
    pub fn get() -> Result<&'static Self, String> {
        static METAL: OnceLock<Option<Metal>> = OnceLock::new();
        let make = || {
            let device = MTLCreateSystemDefaultDevice()?;
            let queue = device.newCommandQueue()?;
            Some(Metal { device, queue })
        };
        let metal = METAL.get_or_init(make).as_ref();
        metal.ok_or_else(|| "this Mac has no graphics card for Metal".into())
    }

    pub fn texture(
        &self,
        format: MTLPixelFormat,
        (width, height): (u32, u32),
        storage: MTLStorageMode,
    ) -> Option<Texture> {
        if width == 0 || height == 0 || width.max(height) > MOST_ACROSS {
            return None;
        }
        // SAFETY: the size is one that textures can have.
        let descriptor = unsafe {
            MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
                format,
                width as usize,
                height as usize,
                false,
            )
        };
        descriptor.setUsage(MTLTextureUsage::ShaderRead);
        descriptor.setStorageMode(storage);
        self.device
            .newTextureWithDescriptor(&descriptor)
            .map(Texture)
    }
}

/// A flat picture with four bytes for each pixel.
#[derive(Clone)]
pub struct Texture(pub Retained<ProtocolObject<dyn MTLTexture>>);

// SAFETY: Metal lets any thread use a texture. We only change them through the one queue, or
// while nobody else has them.
unsafe impl Send for Texture {}
// SAFETY: as above.
unsafe impl Sync for Texture {}

impl Texture {
    pub fn size(&self) -> (u32, u32) {
        (self.0.width() as u32, self.0.height() as u32)
    }
}

/// Memory of the render server as the graphics card sees it.
pub struct Source {
    buffer: Retained<ProtocolObject<dyn MTLBuffer>>,
    len: u64,
}

impl Source {
    pub fn new(view: View) -> Result<Self, Refused> {
        let metal = Metal::get().map_err(|_| Refused)?;
        let len = view.whole();
        let start = NonNull::new(view.start().cast::<c_void>()).ok_or(Refused)?;
        // The memory goes away with the block, which Metal keeps for as long as it needs either.
        let done = RcBlock::new(move |_: NonNull<c_void>, _: usize| {
            let _ = &view;
        });
        // SAFETY: the memory is mapped in whole pages, and stays so until the block is dropped.
        let buffer = unsafe {
            metal
                .device
                .newBufferWithBytesNoCopy_length_options_deallocator(
                    start,
                    len.next_multiple_of(page_size()),
                    MTLResourceOptions::StorageModeShared,
                    Some(&done),
                )
        };
        Ok(Self {
            buffer: buffer.ok_or(Refused)?,
            len: len as u64,
        })
    }
}

fn page_size() -> usize {
    // SAFETY: only returns a number.
    let size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    usize::try_from(size).unwrap_or(16384)
}

/// Textures that were used and may be used again.
#[derive(Default)]
pub struct Album(Arc<Mutex<Vec<Texture>>>);

fn lock(spare: &Mutex<Vec<Texture>>) -> MutexGuard<'_, Vec<Texture>> {
    spare
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl Album {
    /// Lets the graphics card copy a picture. It may still be busy with that when this returns, but
    /// what it gets to do later comes later.
    pub fn capture(&self, source: &Source, plane: &Plane) -> Result<Arc<dyn Frame>, Refused> {
        let (width, height) = (plane.width, plane.height);
        let row = u64::from(width) * 4;
        let stride = u64::from(plane.stride);
        // Metal does not check any of this.
        let is_fine = width > 0
            && height > 0
            && width.max(height) <= MOST_ACROSS
            && stride >= row
            && stride.is_multiple_of(4)
            && plane.offset.is_multiple_of(4);
        let end = (u64::from(height.max(1) - 1) * stride + row).checked_add(plane.offset);
        if !is_fine || end.is_none_or(|end| end > source.len) {
            return Err(Refused);
        }
        let metal = Metal::get().map_err(|_| Refused)?;
        let format = if plane.is_red_first {
            MTLPixelFormat::RGBA8Unorm
        } else {
            MTLPixelFormat::BGRA8Unorm
        };
        let texture = {
            let mut spare = lock(&self.0);
            // Others are from before the picture became another size.
            spare.retain(|old| old.size() == (width, height) && old.0.pixelFormat() == format);
            spare.pop()
        };
        let texture = texture
            .or_else(|| metal.texture(format, (width, height), MTLStorageMode::Private))
            .ok_or(Refused)?;
        autoreleasepool(|_| {
            let commands = metal.queue.commandBuffer().ok_or(Refused)?;
            let copy = commands.blitCommandEncoder().ok_or(Refused)?;
            // SAFETY: checked above that the picture is in the buffer. The texture has its size, and
            // the commands keep both.
            unsafe {
                copy.copyFromBuffer_sourceOffset_sourceBytesPerRow_sourceBytesPerImage_sourceSize_toTexture_destinationSlice_destinationLevel_destinationOrigin(
                    &source.buffer,
                    plane.offset as usize,
                    plane.stride as usize,
                    0,
                    whole(&texture),
                    &texture.0,
                    0,
                    0,
                    START,
                );
            }
            copy.endEncoding();
            commands.commit();
            Ok(())
        })?;
        Ok(Arc::new(Shot {
            texture,
            spare: self.0.clone(),
        }))
    }
}

const START: MTLOrigin = MTLOrigin { x: 0, y: 0, z: 0 };

fn whole(texture: &Texture) -> MTLSize {
    let (width, height) = texture.size();
    MTLSize {
        width: width as usize,
        height: height as usize,
        depth: 1,
    }
}

/// A picture that the guest showed.
pub struct Shot {
    pub texture: Texture,
    spare: Arc<Mutex<Vec<Texture>>>,
}

impl Frame for Shot {
    fn size(&self) -> (u32, u32) {
        self.texture.size()
    }

    fn read(&self) -> Vec<u32> {
        let (width, height) = self.texture.size();
        let row = width as usize * 4;
        let len = row * height as usize;
        let read = || -> Option<Vec<u32>> {
            let metal = Metal::get().ok()?;
            let options = MTLResourceOptions::StorageModeShared;
            let target = metal.device.newBufferWithLength_options(len, options)?;
            let commands = metal.queue.commandBuffer()?;
            let copy = commands.blitCommandEncoder()?;
            // SAFETY: the buffer has room for the whole texture, and the commands keep both.
            unsafe {
                copy.copyFromTexture_sourceSlice_sourceLevel_sourceOrigin_sourceSize_toBuffer_destinationOffset_destinationBytesPerRow_destinationBytesPerImage(
                    &self.texture.0,
                    0,
                    0,
                    START,
                    whole(&self.texture),
                    &target,
                    0,
                    row,
                    0,
                );
            }
            copy.endEncoding();
            commands.commit();
            commands.waitUntilCompleted();
            // SAFETY: the buffer is that long, and the graphics card is done with it.
            let bytes =
                unsafe { std::slice::from_raw_parts(target.contents().as_ptr().cast::<u8>(), len) };
            Some(
                bytes
                    .as_chunks()
                    .0
                    .iter()
                    .map(|b| u32::from_le_bytes(*b))
                    .collect(),
            )
        };
        let mut pixels = autoreleasepool(|_| read()).unwrap_or_else(|| vec![0; len / 4]);
        let is_red_first = self.texture.0.pixelFormat() == MTLPixelFormat::RGBA8Unorm;
        for pixel in &mut pixels {
            if is_red_first {
                *pixel = pixel.swap_bytes() >> 8;
            }
            *pixel &= 0xff_ffff;
        }
        pixels
    }
}

impl Drop for Shot {
    fn drop(&mut self) {
        let mut spare = lock(&self.spare);
        if spare.len() < SPARE {
            spare.push(self.texture.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;
    use std::io::Write;
    use std::os::fd::IntoRawFd;

    /// Pixels that count up, in a file like those of the render server.
    fn source(pixels: u32) -> Source {
        let mut file = tempfile::tempfile().unwrap();
        for number in 0..pixels {
            file.write_all(&(0xff00_0000 | number).to_le_bytes())
                .unwrap();
        }
        // SAFETY: nobody else has the file.
        let view = unsafe { View::new(File::into_raw_fd(file)) }.unwrap();
        Source::new(view).unwrap()
    }

    #[test]
    fn captures_a_part_of_a_buffer() {
        let source = source(64 * 40);
        let album = Album::default();
        let plane = Plane {
            offset: (64 * 2 + 5) * 4,
            stride: 64 * 4,
            width: 3,
            height: 2,
            is_red_first: false,
        };
        let frame = album.capture(&source, &plane).unwrap();
        assert_eq!(frame.size(), (3, 2));
        assert_eq!(frame.read(), [133, 134, 135, 197, 198, 199]);
        // The same texture gets the next picture.
        drop(frame);
        assert_eq!(lock(&album.0).len(), 1);
        let next = Plane { offset: 0, ..plane };
        let frame = album.capture(&source, &next).unwrap();
        assert!(lock(&album.0).is_empty());
        assert_eq!(frame.read(), [0, 1, 2, 64, 65, 66]);
        let red = Plane {
            is_red_first: true,
            ..next
        };
        let frame = album.capture(&source, &red).unwrap();
        assert_eq!(
            frame.read(),
            [0, 0x01_0000, 0x02_0000, 0x40_0000, 0x41_0000, 0x42_0000]
        );
    }

    #[test]
    fn refuses_what_is_not_in_the_buffer() {
        let source = source(64 * 4);
        let fine = Plane {
            offset: 0,
            stride: 256,
            width: 64,
            height: 4,
            is_red_first: false,
        };
        let album = Album::default();
        assert!(album.capture(&source, &fine).is_ok());
        for bad in [
            Plane { offset: 4, ..fine },
            Plane {
                offset: 2,
                width: 1,
                ..fine
            },
            Plane {
                offset: u64::MAX - 3,
                ..fine
            },
            Plane {
                stride: 252,
                ..fine
            },
            Plane {
                stride: 258,
                width: 1,
                ..fine
            },
            Plane {
                stride: u32::MAX - 3,
                ..fine
            },
            Plane { width: 0, ..fine },
            Plane { height: 0, ..fine },
            Plane { height: 5, ..fine },
            Plane {
                width: 1,
                height: 1 << 20,
                stride: 0,
                ..fine
            },
        ] {
            assert!(album.capture(&source, &bad).is_err(), "{bad:?}");
        }
    }
}
