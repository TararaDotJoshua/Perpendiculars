//! Carries out the driver's requests.

use super::display::{Display, LARGEST_SIDE, Mode, Pointer};
use super::edid;
use super::renderer::{Blob, Mapping, Plane, Refused, Renderer, Texture, Timeline, Transfer};
use super::resource::{Area, Backing, Format, Resource};
use super::{SHARED_SIZE, Shared};
use crate::virtio::Buffer;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use vm_memory::GuestMemoryMmap;

/// Enough for the list of a large picture's pages, and for many commands at once.
const LARGEST_REQUEST: usize = 16 << 20;
/// How much all resources of a guest may take together: those kept here, and the renderer's.
const MOST_BYTES: u64 = 1 << 30;
const MOST_RENDERED_BYTES: u64 = 16 << 30;
const MOST_RESOURCES: usize = 4096;
const MOST_RENDERED_RESOURCES: usize = 1 << 16;
const MOST_CONTEXTS: usize = 1024;
const SCREENS: usize = 16;

const HEADER: usize = 24;
const FLAG_FENCE: u32 = 1;
const FLAG_RING: u32 = 2;

mod request {
    pub const GET_DISPLAY_INFO: u32 = 0x100;
    pub const RESOURCE_CREATE_2D: u32 = 0x101;
    pub const RESOURCE_UNREF: u32 = 0x102;
    pub const SET_SCANOUT: u32 = 0x103;
    pub const RESOURCE_FLUSH: u32 = 0x104;
    pub const TRANSFER_TO_HOST_2D: u32 = 0x105;
    pub const RESOURCE_ATTACH_BACKING: u32 = 0x106;
    pub const RESOURCE_DETACH_BACKING: u32 = 0x107;
    pub const GET_CAPSET_INFO: u32 = 0x108;
    pub const GET_CAPSET: u32 = 0x109;
    pub const GET_EDID: u32 = 0x10a;
    pub const RESOURCE_ASSIGN_UUID: u32 = 0x10b;
    pub const RESOURCE_CREATE_BLOB: u32 = 0x10c;
    pub const SET_SCANOUT_BLOB: u32 = 0x10d;
    pub const CONTEXT_CREATE: u32 = 0x200;
    pub const CONTEXT_DESTROY: u32 = 0x201;
    pub const CONTEXT_ATTACH: u32 = 0x202;
    pub const CONTEXT_DETACH: u32 = 0x203;
    pub const RESOURCE_CREATE_3D: u32 = 0x204;
    pub const TRANSFER_TO_HOST_3D: u32 = 0x205;
    pub const TRANSFER_FROM_HOST_3D: u32 = 0x206;
    pub const SUBMIT_3D: u32 = 0x207;
    pub const RESOURCE_MAP_BLOB: u32 = 0x208;
    pub const RESOURCE_UNMAP_BLOB: u32 = 0x209;
    pub const UPDATE_CURSOR: u32 = 0x300;
    pub const MOVE_CURSOR: u32 = 0x301;
}

const DONE: u32 = 0x1100;
const DISPLAY_INFO: u32 = 0x1101;
const CAPSET_INFO: u32 = 0x1102;
const CAPSET: u32 = 0x1103;
const EDID: u32 = 0x1104;
const RESOURCE_UUID: u32 = 0x1105;
const MAP_INFO: u32 = 0x1106;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
enum Failure {
    Unspecified = 0x1200,
    OutOfMemory = 0x1201,
    Screen = 0x1202,
    Resource = 0x1203,
    Context = 0x1204,
    Parameter = 0x1205,
}

impl From<Refused> for Failure {
    fn from(_: Refused) -> Self {
        Self::Unspecified
    }
}

/// The kind of answer, and what comes after its header.
type Answer = Result<(u32, Vec<u8>), Failure>;

fn done() -> Answer {
    Ok((DONE, Vec::new()))
}

/// The numbers in a request.
struct Fields<'a>(&'a [u8]);

impl<'a> Fields<'a> {
    fn bytes<const N: usize>(&mut self) -> Result<[u8; N], Failure> {
        let (first, rest) = self.0.split_first_chunk().ok_or(Failure::Parameter)?;
        self.0 = rest;
        Ok(*first)
    }

    fn u32(&mut self) -> Result<u32, Failure> {
        self.bytes().map(u32::from_le_bytes)
    }

    fn u64(&mut self) -> Result<u64, Failure> {
        self.bytes().map(u64::from_le_bytes)
    }

    /// A list of pieces of the guest's memory, which comes last.
    fn backing(&self, count: u32) -> Result<Backing, Failure> {
        let list = self.0.as_chunks().0.get(..count as usize);
        Ok(Backing::new(list.ok_or(Failure::Parameter)?))
    }

    fn area(&mut self) -> Result<Area, Failure> {
        Ok(Area {
            x: self.u32()?,
            y: self.u32()?,
            width: self.u32()?,
            height: self.u32()?,
        })
    }
}

/// A picture in the memory of a blob.
#[derive(Clone, Copy)]
struct Layout {
    format: Format,
    stride: u32,
    offset: u32,
}

/// Which part of which resource is on the screen.
#[derive(Clone, Copy)]
struct Scanout {
    resource: u32,
    area: Area,
    /// Only for blobs, which do not know it themselves.
    layout: Option<Layout>,
}

/// Where the contents of a resource are.
enum Contents {
    /// Here, because there is no renderer.
    Picture(Resource),
    Texture {
        width: u32,
        height: u32,
        format: u32,
    },
    Blob {
        size: u64,
        /// If it is the guest's own memory.
        guest: Option<Backing>,
    },
}

struct Stored {
    contents: Contents,
    /// What it counts for the limit.
    bytes: u64,
    uuid: Option<[u8; 16]>,
}

/// A blob that the guest sees.
struct Mapped {
    size: u64,
    resource: u32,
    _mapping: Mapping,
}

/// An answer for the driver.
pub struct Reply {
    pub answer: Vec<u8>,
    /// What has to finish before the driver gets it.
    pub after: Option<(Timeline, u32)>,
    /// A context that is gone, so nothing in it can finish any more.
    pub ended: Option<u32>,
}

pub struct Engine {
    memory: Arc<GuestMemoryMmap>,
    display: Arc<Display>,
    /// How many pictures the screen shows in a second.
    rate: u32,
    window: Arc<Shared>,
    renderer: Option<Box<dyn Renderer>>,
    resources: HashMap<u32, Stored>,
    bytes: u64,
    contexts: HashSet<u32>,
    /// By their place in the window.
    mapped: BTreeMap<u64, Mapped>,
    scanout: Option<Scanout>,
    last_ticket: u32,
    /// One screenful of the renderer's bytes.
    row_buffer: Vec<u8>,
    /// How many problems were written down.
    complaints: u32,
}

/// What a request says about itself.
#[derive(Clone, Copy, Default)]
struct Header {
    kind: u32,
    flags: u32,
    context: u32,
    ring: u8,
}

impl Engine {
    pub fn new(
        memory: Arc<GuestMemoryMmap>,
        display: Arc<Display>,
        rate: u32,
        window: Arc<Shared>,
        renderer: Option<Box<dyn Renderer>>,
    ) -> Self {
        Self {
            memory,
            display,
            rate,
            window,
            renderer,
            resources: HashMap::new(),
            bytes: 0,
            contexts: HashSet::new(),
            mapped: BTreeMap::new(),
            scanout: None,
            last_ticket: 0,
            row_buffer: Vec::new(),
            complaints: 0,
        }
    }

    pub fn reset(&mut self) {
        // The guest must not see the renderer's memory after that is gone.
        self.mapped.clear();
        if let Some(renderer) = &mut self.renderer {
            renderer.reset();
        }
        self.contexts.clear();
        self.resources.clear();
        self.bytes = 0;
        self.scanout = None;
        self.display.turn_off();
    }

    /// The guest moved the window, so nothing is where it was.
    pub fn window_moved(&mut self) {
        self.mapped.clear();
    }

    /// Looks for finished work. Returns whether to do that again soon.
    pub fn poll(&mut self) -> bool {
        self.renderer
            .as_mut()
            .is_some_and(|renderer| renderer.poll())
    }

    /// `is_busy` tells whether the driver still waits for something on the global timeline.
    pub fn execute(&mut self, buffer: &Buffer, is_busy: bool) -> Reply {
        let request = buffer.request(&self.memory, LARGEST_REQUEST);
        self.answer(&request.unwrap_or_default(), is_busy)
    }

    fn answer(&mut self, request: &[u8], is_busy: bool) -> Reply {
        let mut start = [0; HEADER];
        let mut header = Header::default();
        let result = match request.split_at_checked(HEADER) {
            Some((bytes, rest)) => {
                start.copy_from_slice(bytes);
                let number = |at: usize| {
                    u32::from_le_bytes([start[at], start[at + 1], start[at + 2], start[at + 3]])
                };
                header = Header {
                    kind: number(0),
                    flags: number(4),
                    context: number(16),
                    ring: start[20],
                };
                self.run(header, Fields(rest))
            }
            None => Err(Failure::Unspecified),
        };
        if let Err(failure) = &result {
            self.complain(header, &format!("{failure:?}"));
        }
        let is_done = matches!(&result, Ok((DONE, _)));
        let (kind, body) = result.unwrap_or_else(|failure| (failure as u32, Vec::new()));
        start[..4].copy_from_slice(&kind.to_le_bytes());
        // The driver wants its fence back.
        let flags = header.flags & (FLAG_FENCE | FLAG_RING);
        start[4..8].copy_from_slice(&flags.to_le_bytes());
        if flags & FLAG_FENCE == 0 {
            start[8..].fill(0);
        }
        let ended = is_done && header.kind == request::CONTEXT_DESTROY;
        Reply {
            answer: [&start, body.as_slice()].concat(),
            after: if is_done && flags & FLAG_FENCE != 0 {
                self.fence(header, is_busy)
            } else {
                None
            },
            ended: ended.then_some(header.context),
        }
    }

    /// Writes down what went wrong for the guest. A guest that makes many mistakes must not fill the
    /// Mac's disk with that.
    fn complain(&mut self, header: Header, problem: &str) {
        const MOST_COMPLAINTS: u32 = 500;
        if self.complaints < MOST_COMPLAINTS {
            self.complaints += 1;
            let Header {
                kind,
                context,
                ring,
                ..
            } = header;
            eprintln!("graphics request {kind:#x} (context {context}, ring {ring}): {problem}");
        }
    }

    /// Asks the renderer to tell when a request is finished, unless it is already.
    fn fence(&mut self, header: Header, is_busy: bool) -> Option<(Timeline, u32)> {
        let timeline = if header.flags & FLAG_RING != 0 {
            Timeline::Ring {
                context: header.context,
                ring: header.ring,
            }
        } else {
            Timeline::Global
        };
        let draws = matches!(
            header.kind,
            request::SUBMIT_3D | request::TRANSFER_TO_HOST_3D | request::TRANSFER_FROM_HOST_3D
        );
        // Some drivers take a fence as a sign that everything before it is finished as well.
        if !draws && timeline == Timeline::Global && !is_busy {
            return None;
        }
        let ticket = self.last_ticket.wrapping_add(1);
        let renderer = self.renderer.as_mut()?;
        if renderer.finish(timeline, ticket).is_err() {
            self.complain(header, "no fence");
            return None;
        }
        self.last_ticket = ticket;
        Some((timeline, ticket))
    }

    fn run(&mut self, header: Header, mut fields: Fields<'_>) -> Answer {
        match header.kind {
            request::GET_DISPLAY_INFO => {
                let Mode { width, height, .. } = self.display.wanted();
                let mut body = vec![0; SCREENS * 24];
                for (at, value) in [(8, width), (12, height), (16, 1)] {
                    body[at..at + 4].copy_from_slice(&value.to_le_bytes());
                }
                Ok((DISPLAY_INFO, body))
            }
            request::GET_EDID => {
                if fields.u32()? != 0 {
                    return Err(Failure::Screen);
                }
                let edid = edid::build(self.display.wanted(), self.rate);
                let mut body = vec![0; 8 + 1024];
                body[..4].copy_from_slice(&(edid.len() as u32).to_le_bytes());
                body[8..8 + edid.len()].copy_from_slice(&edid);
                Ok((EDID, body))
            }
            request::RESOURCE_CREATE_2D => {
                let [id, format, width, height] =
                    [fields.u32()?, fields.u32()?, fields.u32()?, fields.u32()?];
                self.create(id, format, width, height)
            }
            request::RESOURCE_UNREF => {
                let id = fields.u32()?;
                self.destroy(id)
            }
            request::RESOURCE_ATTACH_BACKING => {
                let (id, count) = (fields.u32()?, fields.u32()?);
                let backing = fields.backing(count)?;
                match &mut self.find(id)?.contents {
                    Contents::Picture(picture) => picture.backing = Some(backing),
                    Contents::Texture { .. } => self.renderer()?.attach_backing(id, &backing)?,
                    Contents::Blob { .. } => return Err(Failure::Resource),
                }
                done()
            }
            request::RESOURCE_DETACH_BACKING => {
                let id = fields.u32()?;
                match &mut self.find(id)?.contents {
                    Contents::Picture(picture) => picture.backing = None,
                    Contents::Texture { .. } => self.renderer()?.detach_backing(id),
                    Contents::Blob { .. } => return Err(Failure::Resource),
                }
                done()
            }
            request::TRANSFER_TO_HOST_2D => {
                let (area, offset, id) = (fields.area()?, fields.u64()?, fields.u32()?);
                let memory = self.memory.clone();
                match &mut self.find(id)?.contents {
                    Contents::Picture(picture) => {
                        if !picture.load(&memory, area, offset) {
                            return Err(Failure::Parameter);
                        }
                    }
                    Contents::Texture { .. } => {
                        let transfer = Transfer {
                            start: [area.x, area.y, 0],
                            size: [area.width, area.height, 1],
                            offset,
                            ..Transfer::default()
                        };
                        self.renderer()?.load(id, 0, &transfer)?;
                    }
                    // The renderer sees the same memory as the guest.
                    Contents::Blob { .. } => {}
                }
                done()
            }
            request::SET_SCANOUT => {
                let (area, screen, id) = (fields.area()?, fields.u32()?, fields.u32()?);
                self.set_scanout(area, screen, id)
            }
            request::SET_SCANOUT_BLOB => self.set_scanout_blob(fields),
            request::RESOURCE_FLUSH => {
                let (area, id) = (fields.area()?, fields.u32()?);
                match self.find(id)?.contents {
                    Contents::Picture(Resource { width, height, .. })
                    | Contents::Texture { width, height, .. }
                        if !area.fits(width, height) =>
                    {
                        Err(Failure::Parameter)
                    }
                    _ => self.show(id, area),
                }
            }
            request::UPDATE_CURSOR | request::MOVE_CURSOR => self.set_pointer(header.kind, fields),
            _ if self.renderer.is_some() => self.run_3d(header, fields),
            _ => Err(Failure::Unspecified),
        }
    }

    fn renderer(&mut self) -> Result<&mut dyn Renderer, Failure> {
        match &mut self.renderer {
            Some(renderer) => Ok(renderer.as_mut()),
            None => Err(Failure::Unspecified),
        }
    }

    /// Requests that only a renderer can carry out.
    fn run_3d(&mut self, header: Header, mut fields: Fields<'_>) -> Answer {
        let context = header.context;
        let check = |contexts: &HashSet<u32>| {
            let is_known = contexts.contains(&context);
            is_known.then_some(()).ok_or(Failure::Context)
        };
        match header.kind {
            request::GET_CAPSET_INFO => {
                let index = fields.u32()? as usize;
                let capsets = self.renderer()?.capsets();
                let capset = capsets.get(index).ok_or(Failure::Parameter)?;
                let numbers = [capset.id, capset.version, capset.size, 0];
                Ok((CAPSET_INFO, numbers.map(u32::to_le_bytes).concat()))
            }
            request::GET_CAPSET => {
                let (id, version) = (fields.u32()?, fields.u32()?);
                let renderer = self.renderer()?;
                let known = |set: &super::Capset| set.id == id && version <= set.version;
                if !renderer.capsets().iter().any(known) {
                    return Err(Failure::Parameter);
                }
                Ok((CAPSET, renderer.capset(id, version)?))
            }
            request::RESOURCE_ASSIGN_UUID => {
                let id = fields.u32()?;
                let uuid = self.find(id)?.uuid.get_or_insert_with(|| {
                    // Has to be the only one with this number on this device, no more.
                    let mut uuid = *b"Perpendicula\0\0\0\0";
                    uuid[12..].copy_from_slice(&id.to_le_bytes());
                    uuid
                });
                Ok((RESOURCE_UUID, uuid.to_vec()))
            }
            request::RESOURCE_CREATE_BLOB => self.create_blob(context, fields),
            request::CONTEXT_CREATE => {
                let (length, capset) = (fields.u32()? as usize, fields.u32()?);
                let name = &fields.0[..length.min(fields.0.len()).min(64)];
                if context == 0 || self.contexts.contains(&context) {
                    return Err(Failure::Context);
                }
                if self.contexts.len() >= MOST_CONTEXTS {
                    return Err(Failure::OutOfMemory);
                }
                const CAPSET_BITS: u32 = 0xff;
                // Older drivers do not say it, because there was only one.
                const OPENGL: u32 = 2;
                let capset = match capset & CAPSET_BITS {
                    0 => OPENGL,
                    capset => capset,
                };
                self.renderer()?.create_context(context, capset, name)?;
                self.contexts.insert(context);
                done()
            }
            request::CONTEXT_DESTROY => {
                if !self.contexts.remove(&context) {
                    return Err(Failure::Context);
                }
                self.renderer()?.destroy_context(context);
                done()
            }
            request::CONTEXT_ATTACH | request::CONTEXT_DETACH => {
                let id = fields.u32()?;
                check(&self.contexts)?;
                self.find(id)?;
                if header.kind == request::CONTEXT_ATTACH {
                    self.renderer()?.attach(context, id);
                } else {
                    self.renderer()?.detach(context, id);
                }
                done()
            }
            request::RESOURCE_CREATE_3D => {
                let id = fields.u32()?;
                let texture = Texture {
                    target: fields.u32()?,
                    format: fields.u32()?,
                    bind: fields.u32()?,
                    width: fields.u32()?,
                    height: fields.u32()?,
                    depth: fields.u32()?,
                    array_size: fields.u32()?,
                    last_level: fields.u32()?,
                    samples: fields.u32()?,
                    flags: fields.u32()?,
                };
                self.create_texture(id, &texture)
            }
            request::TRANSFER_TO_HOST_3D | request::TRANSFER_FROM_HOST_3D => {
                let start = [fields.u32()?, fields.u32()?, fields.u32()?];
                let size = [fields.u32()?, fields.u32()?, fields.u32()?];
                let offset = fields.u64()?;
                let id = fields.u32()?;
                let transfer = Transfer {
                    start,
                    size,
                    offset,
                    level: fields.u32()?,
                    stride: fields.u32()?,
                    layer_stride: fields.u32()?,
                };
                if context != 0 {
                    check(&self.contexts)?;
                }
                self.find(id)?;
                if header.kind == request::TRANSFER_TO_HOST_3D {
                    self.renderer()?.load(id, context, &transfer)?;
                } else {
                    self.renderer()?.store(id, context, &transfer)?;
                }
                done()
            }
            request::SUBMIT_3D => {
                let (size, _) = (fields.u32()? as usize, fields.u32()?);
                let commands = fields.0.get(..size).ok_or(Failure::Parameter)?;
                check(&self.contexts)?;
                if !commands.is_empty() {
                    self.renderer()?.submit(context, commands)?;
                }
                done()
            }
            request::RESOURCE_MAP_BLOB => {
                let (id, _, offset) = (fields.u32()?, fields.u32()?, fields.u64()?);
                self.map(id, offset)
            }
            request::RESOURCE_UNMAP_BLOB => {
                let id = fields.u32()?;
                self.find(id)?;
                self.mapped.retain(|_, mapped| mapped.resource != id);
                done()
            }
            _ => Err(Failure::Unspecified),
        }
    }

    fn map(&mut self, id: u32, offset: u64) -> Answer {
        let &Contents::Blob { size, .. } = &self.find(id)?.contents else {
            return Err(Failure::Resource);
        };
        const PAGE: u64 = 4096;
        let size = size.next_multiple_of(PAGE);
        let end = offset.checked_add(size).filter(|&end| end <= SHARED_SIZE);
        let end = end.ok_or(Failure::Parameter)?;
        let below = self.mapped.range(..end).next_back();
        let is_taken = below.is_some_and(|(start, mapped)| start + mapped.size > offset);
        let is_mapped = self.mapped.values().any(|mapped| mapped.resource == id);
        if !offset.is_multiple_of(PAGE) || is_taken || is_mapped {
            return Err(Failure::Parameter);
        }
        let window = self.window.address().ok_or(Failure::Unspecified)?;
        let mapping = self.renderer()?.map(id, window + offset, size)?;
        let caching = [mapping.caching, 0].map(u32::to_le_bytes).concat();
        let mapped = Mapped {
            size,
            resource: id,
            _mapping: mapping,
        };
        self.mapped.insert(offset, mapped);
        Ok((MAP_INFO, caching))
    }

    fn find(&mut self, id: u32) -> Result<&mut Stored, Failure> {
        self.resources.get_mut(&id).ok_or(Failure::Resource)
    }

    /// Checks that there is room for a new resource.
    fn check_new(&self, id: u32, bytes: u64) -> Result<(), Failure> {
        if id == 0 || self.resources.contains_key(&id) {
            return Err(Failure::Resource);
        }
        let (most_bytes, most) = if self.renderer.is_some() {
            (MOST_RENDERED_BYTES, MOST_RENDERED_RESOURCES)
        } else {
            (MOST_BYTES, MOST_RESOURCES)
        };
        let total = self.bytes.checked_add(bytes);
        if total.is_none_or(|total| total > most_bytes) || self.resources.len() >= most {
            return Err(Failure::OutOfMemory);
        }
        Ok(())
    }

    fn keep(&mut self, id: u32, bytes: u64, contents: Contents) -> Answer {
        self.bytes += bytes;
        let stored = Stored {
            contents,
            bytes,
            uuid: None,
        };
        self.resources.insert(id, stored);
        done()
    }

    fn create(&mut self, id: u32, number: u32, width: u32, height: u32) -> Answer {
        let format = Format::new(number).ok_or(Failure::Parameter)?;
        let sides = 1..=LARGEST_SIDE;
        if !sides.contains(&width) || !sides.contains(&height) {
            return Err(Failure::Parameter);
        }
        if self.renderer.is_some() {
            const TEXTURE_2D: u32 = 2;
            const RENDER_TARGET: u32 = 1 << 1;
            const TOP_FIRST: u32 = 1;
            let texture = Texture {
                target: TEXTURE_2D,
                format: number,
                bind: RENDER_TARGET,
                width,
                height,
                depth: 1,
                array_size: 1,
                last_level: 0,
                samples: 0,
                flags: TOP_FIRST,
            };
            return self.create_texture(id, &texture);
        }
        let bytes = u64::from(width) * u64::from(height) * 4;
        self.check_new(id, bytes)?;
        let picture = Resource::new(width, height, format);
        self.keep(id, bytes, Contents::Picture(picture))
    }

    fn create_texture(&mut self, id: u32, texture: &Texture) -> Answer {
        // About as much as it takes: buffers count bytes, and textures pixels.
        let sides = [
            texture.height,
            texture.depth,
            texture.array_size,
            texture.samples,
        ];
        let bytes = sides
            .iter()
            .try_fold(u64::from(texture.width), |bytes, &side| {
                bytes.checked_mul(side.max(1).into())
            });
        let size = if texture.target == 0 { 1 } else { 4 };
        let bytes = bytes.and_then(|bytes| bytes.checked_mul(size));
        let bytes = bytes.ok_or(Failure::Parameter)?;
        self.check_new(id, bytes)?;
        self.renderer()?.create_texture(id, texture)?;
        let contents = Contents::Texture {
            width: texture.width,
            height: texture.height,
            format: texture.format,
        };
        self.keep(id, bytes, contents)
    }

    fn create_blob(&mut self, context: u32, mut fields: Fields<'_>) -> Answer {
        let (id, memory, flags) = (fields.u32()?, fields.u32()?, fields.u32()?);
        let count = fields.u32()?;
        let blob = Blob {
            context,
            memory,
            flags,
            id: fields.u64()?,
            size: fields.u64()?,
        };
        let backing = fields.backing(count)?;
        const GUEST: u32 = 1;
        if blob.size == 0 || !(GUEST..=3).contains(&memory) {
            return Err(Failure::Parameter);
        }
        if memory != GUEST && !self.contexts.contains(&context) {
            return Err(Failure::Context);
        }
        self.check_new(id, blob.size)?;
        self.renderer()?.create_blob(id, &blob, &backing)?;
        let contents = Contents::Blob {
            size: blob.size,
            guest: (memory == GUEST).then_some(backing),
        };
        self.keep(id, blob.size, contents)
    }

    fn destroy(&mut self, id: u32) -> Answer {
        let stored = self.resources.remove(&id).ok_or(Failure::Resource)?;
        self.bytes -= stored.bytes;
        self.mapped.retain(|_, mapped| mapped.resource != id);
        if let Some(renderer) = &mut self.renderer {
            renderer.destroy_resource(id);
        }
        if self.scanout.is_some_and(|scanout| scanout.resource == id) {
            self.scanout = None;
            // With 3D, drivers show each picture from another resource. The next one follows.
            if self.renderer.is_none() {
                self.display.turn_off();
            }
        }
        done()
    }

    fn set_scanout(&mut self, area: Area, screen: u32, id: u32) -> Answer {
        if screen != 0 {
            return Err(Failure::Screen);
        }
        if id == 0 {
            self.scanout = None;
            self.display.turn_off();
            return done();
        }
        let (width, height, is_here) = match &self.find(id)?.contents {
            Contents::Picture(picture) => (picture.width, picture.height, true),
            &Contents::Texture {
                width,
                height,
                format,
            } => {
                Format::new(format).ok_or(Failure::Parameter)?;
                (width, height, false)
            }
            Contents::Blob { .. } => return Err(Failure::Resource),
        };
        let largest = width.max(height) <= LARGEST_SIDE;
        if area.width == 0 || area.height == 0 || !area.fits(width, height) || !largest {
            return Err(Failure::Parameter);
        }
        self.scanout = Some(Scanout {
            resource: id,
            area,
            layout: None,
        });
        if is_here { self.show(id, area) } else { done() }
    }

    fn set_scanout_blob(&mut self, mut fields: Fields<'_>) -> Answer {
        let (area, screen, id) = (fields.area()?, fields.u32()?, fields.u32()?);
        if screen != 0 || id == 0 {
            return self.set_scanout(area, screen, id);
        }
        let (width, height) = (fields.u32()?, fields.u32()?);
        let (format, _) = (fields.u32()?, fields.u32()?);
        let strides = [fields.u32()?, fields.u32()?, fields.u32()?, fields.u32()?];
        let layout = Layout {
            format: Format::new(format).ok_or(Failure::Parameter)?,
            stride: strides[0],
            offset: fields.u32()?,
        };
        let &Contents::Blob { size, .. } = &self.find(id)?.contents else {
            return Err(Failure::Resource);
        };
        let sides = 1..=LARGEST_SIDE;
        let end = u64::from(layout.stride) * u64::from(height) + u64::from(layout.offset);
        if !sides.contains(&width)
            || !sides.contains(&height)
            || layout.stride < width * 4
            || end > size
            || area.width == 0
            || area.height == 0
            || !area.fits(width, height)
        {
            return Err(Failure::Parameter);
        }
        self.scanout = Some(Scanout {
            resource: id,
            area,
            layout: Some(layout),
        });
        done()
    }

    /// Copies what changed of a resource to the screen, if it is there.
    fn show(&mut self, id: u32, changed: Area) -> Answer {
        let Some(scanout) = self.scanout.filter(|scanout| scanout.resource == id) else {
            return done();
        };
        let Some(area) = scanout.area.overlap(&changed) else {
            return done();
        };
        let size = (scanout.area.width, scanout.area.height);
        // Where a row of the changed area is in the picture on the screen.
        let target = |y: u32| {
            let y = (area.y - scanout.area.y + y) as usize;
            let start = y * size.0 as usize + (area.x - scanout.area.x) as usize;
            start..start + area.width as usize
        };
        let across = area.width as usize * 4;
        let stored = self.resources.get(&id).ok_or(Failure::Resource)?;
        let format = match (&stored.contents, scanout.layout) {
            (Contents::Picture(picture), _) => {
                self.display.update(size, |pixels| {
                    for y in 0..area.height {
                        let start = (area.y + y) as usize * picture.width as usize;
                        let start = start + area.x as usize;
                        let from = &picture.pixels[start..start + area.width as usize];
                        for (to, from) in pixels[target(y)].iter_mut().zip(from) {
                            *to = from & 0xff_ffff;
                        }
                    }
                });
                return done();
            }
            (&Contents::Texture { format, .. }, _) => {
                let renderer = self.renderer.as_mut().ok_or(Failure::Unspecified)?;
                self.row_buffer.resize(across * area.height as usize, 0);
                renderer.read_texture(
                    id,
                    [area.x, area.y],
                    [area.width, area.height],
                    area.width * 4,
                    &mut self.row_buffer,
                )?;
                Format::new(format).ok_or(Failure::Parameter)?
            }
            (Contents::Blob { guest, .. }, Some(layout)) => {
                if guest.is_none()
                    && let Some(is_red_first) = layout.format.is_red_first()
                    && let Some(renderer) = &mut self.renderer
                {
                    // The whole picture, because every frame starts empty.
                    let whole = scanout.area;
                    let before = u64::from(whole.y) * u64::from(layout.stride);
                    let plane = Plane {
                        offset: u64::from(layout.offset) + before + u64::from(whole.x) * 4,
                        stride: layout.stride,
                        width: whole.width,
                        height: whole.height,
                        is_red_first,
                    };
                    if let Ok(frame) = renderer.capture(id, &plane) {
                        self.display.show(frame);
                        return done();
                    }
                }
                self.row_buffer.resize(across * area.height as usize, 0);
                for (y, row) in (0..).zip(self.row_buffer.chunks_exact_mut(across)) {
                    let offset = u64::from(layout.offset)
                        + u64::from(area.y + y) * u64::from(layout.stride)
                        + u64::from(area.x) * 4;
                    match (guest, &mut self.renderer) {
                        (Some(backing), _) => {
                            if !backing.read(&self.memory, offset, row) {
                                return Err(Failure::Parameter);
                            }
                        }
                        (None, Some(renderer)) => renderer.read_blob(id, offset, row)?,
                        (None, None) => return Err(Failure::Unspecified),
                    }
                }
                layout.format
            }
            (Contents::Blob { .. }, None) => return Err(Failure::Resource),
        };
        let bytes = &self.row_buffer;
        self.display.update(size, |pixels| {
            for (y, row) in (0..).zip(bytes.chunks_exact(across)) {
                for (to, from) in pixels[target(y)].iter_mut().zip(row.as_chunks().0) {
                    *to = format.convert(*from) & 0xff_ffff;
                }
            }
        });
        done()
    }

    /// The pixels of a small picture, for the pointer.
    fn pointer_picture(&mut self, id: u32) -> Result<(u32, u32, Vec<u32>), Failure> {
        const LARGEST_POINTER: u32 = 256;
        let is_small = |width: u32, height: u32| {
            let is_small =
                (1..=LARGEST_POINTER).contains(&width) && (1..=LARGEST_POINTER).contains(&height);
            is_small.then_some(()).ok_or(Failure::Parameter)
        };
        match &self.find(id)?.contents {
            Contents::Picture(picture) => {
                is_small(picture.width, picture.height)?;
                Ok((picture.width, picture.height, picture.pixels.clone()))
            }
            &Contents::Texture {
                width,
                height,
                format,
            } => {
                is_small(width, height)?;
                let format = Format::new(format).ok_or(Failure::Parameter)?;
                let mut bytes = vec![0; width as usize * height as usize * 4];
                let renderer = self.renderer()?;
                renderer.read_texture(id, [0, 0], [width, height], width * 4, &mut bytes)?;
                let pixels = bytes.as_chunks().0.iter();
                let pixels = pixels.map(|pixel| format.convert(*pixel)).collect();
                Ok((width, height, pixels))
            }
            Contents::Blob { .. } => Err(Failure::Resource),
        }
    }

    fn set_pointer(&mut self, kind: u32, mut fields: Fields<'_>) -> Answer {
        let (screen, x, y, _) = (fields.u32()?, fields.u32()?, fields.u32()?, fields.u32()?);
        if screen != 0 {
            return Err(Failure::Screen);
        }
        let (id, hot) = (fields.u32()?, (fields.u32()?, fields.u32()?));
        if kind == request::UPDATE_CURSOR && id != 0 {
            let (width, height, pixels) = self.pointer_picture(id)?;
            let pointer = Pointer {
                width,
                height,
                pixels,
                hot,
            };
            self.display.set_pointer(pointer);
        }
        self.display.move_pointer((x, y), id != 0);
        done()
    }
}
