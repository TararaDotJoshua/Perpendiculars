//! What draws for guests that send 3D commands.

use super::resource::Backing;
use std::any::Any;
use std::sync::Arc;

/// A set of commands that the renderer understands, and what a driver may know about it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Capset {
    pub id: u32,
    pub version: u32,
    pub size: u32,
}

/// The renderer could not or would not do it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Refused;

/// Work that finishes in the order in which it was given.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Timeline {
    /// Everything that does not belong to a ring of a context.
    Global,
    Ring {
        context: u32,
        ring: u8,
    },
}

/// Called from any thread when everything up to a ticket of a timeline is finished.
pub type Finished = Box<dyn Fn(Timeline, u32) + Send + Sync>;

/// A picture or buffer that only the renderer can look into. The numbers are virgl's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Texture {
    pub target: u32,
    pub format: u32,
    pub bind: u32,
    pub width: u32,
    pub height: u32,
    pub depth: u32,
    pub array_size: u32,
    pub last_level: u32,
    pub samples: u32,
    pub flags: u32,
}

/// Plain memory with a use that only its context knows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Blob {
    pub context: u32,
    /// 1 is memory of the guest, 2 memory of the renderer, and 3 both.
    pub memory: u32,
    pub flags: u32,
    pub id: u64,
    pub size: u64,
}

/// Which part of a texture to copy, and how it lies in the guest's memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Transfer {
    /// The first pixel and the size, both in three dimensions.
    pub start: [u32; 3],
    pub size: [u32; 3],
    pub offset: u64,
    pub level: u32,
    pub stride: u32,
    pub layer_stride: u32,
}

/// A picture in the memory of a blob, with 4 bytes for each pixel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Plane {
    /// Where its first pixel is.
    pub offset: u64,
    /// Bytes from one row to the next.
    pub stride: u32,
    pub width: u32,
    pub height: u32,
    /// Whether the lowest byte is red, instead of blue.
    pub is_red_first: bool,
}

/// A picture that stays on the graphics card, and that nobody changes any more.
pub trait Frame: Any + Send + Sync {
    fn size(&self) -> (u32, u32);
    /// Its pixels, as blue, green and red from the lowest byte on.
    fn read(&self) -> Vec<u32>;
}

/// Memory that the guest sees until this is dropped.
pub struct Mapping {
    pub guard: Box<dyn Any>,
    /// How the guest should cache it, as a number of virtio's.
    pub caching: u32,
}

/// Lives on the thread that made it. All numbers may come straight from the guest, except that
/// resources and contexts exist and are not made twice.
pub trait Renderer {
    /// What it understands. Always the same.
    fn capsets(&self) -> Vec<Capset>;
    fn capset(&mut self, id: u32, version: u32) -> Result<Vec<u8>, Refused>;

    fn create_context(&mut self, id: u32, capset: u32, name: &[u8]) -> Result<(), Refused>;
    /// Whatever was still to be finished in the context counts as finished.
    fn destroy_context(&mut self, id: u32);
    fn attach(&mut self, context: u32, resource: u32);
    fn detach(&mut self, context: u32, resource: u32);
    fn submit(&mut self, context: u32, commands: &[u8]) -> Result<(), Refused>;

    fn create_texture(&mut self, id: u32, texture: &Texture) -> Result<(), Refused>;
    fn create_blob(&mut self, id: u32, blob: &Blob, backing: &Backing) -> Result<(), Refused>;
    fn destroy_resource(&mut self, id: u32);
    fn attach_backing(&mut self, id: u32, backing: &Backing) -> Result<(), Refused>;
    fn detach_backing(&mut self, id: u32);
    /// Copies from the guest's memory to the texture.
    fn load(&mut self, id: u32, context: u32, transfer: &Transfer) -> Result<(), Refused>;
    /// Copies from the texture to the guest's memory.
    fn store(&mut self, id: u32, context: u32, transfer: &Transfer) -> Result<(), Refused>;

    /// Reads an area of a texture, with `stride` bytes from one row to the next.
    fn read_texture(
        &mut self,
        id: u32,
        start: [u32; 2],
        size: [u32; 2],
        stride: u32,
        data: &mut [u8],
    ) -> Result<(), Refused>;
    /// Reads from the memory of a blob. The guest or the renderer may be changing it.
    fn read_blob(&mut self, id: u32, offset: u64, data: &mut [u8]) -> Result<(), Refused>;
    /// Takes a copy of a picture in a blob, for the screen. If that is refused, the picture can
    /// still be read.
    fn capture(&mut self, id: u32, plane: &Plane) -> Result<Arc<dyn Frame>, Refused>;
    /// Shows a blob of `size` bytes to the guest.
    fn map(&mut self, id: u32, address: u64, size: u64) -> Result<Mapping, Refused>;

    /// Asks to be told when everything so far on the timeline is finished. If it is refused,
    /// there is nothing to wait for.
    fn finish(&mut self, timeline: Timeline, ticket: u32) -> Result<(), Refused>;
    /// Looks for work that finished. Returns whether to call it again soon.
    fn poll(&mut self) -> bool;

    /// Forgets all contexts and resources.
    fn reset(&mut self);
}

/// Makes a renderer on the thread that is going to use it, or tells why not.
pub type Source = Box<dyn FnOnce(Finished) -> Result<Box<dyn Renderer>, String> + Send>;
