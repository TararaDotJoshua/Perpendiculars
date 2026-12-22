//! Draws what guests ask for in 3D.
//!
//! virglrenderer does the work. What guests want from OpenGL is drawn in this process, with ANGLE
//! on Metal. Direct3D and Vulkan are drawn by its render server, a process of its own, with DXMT
//! and MoltenVK on Metal. For Direct3D 12, vkd3d-proton turns it into Vulkan first.
#![allow(unsafe_code)]

mod cursor;
mod egl;
mod ffi;
mod memory;
mod metal;
mod pulse;
mod readback;
mod screen;

pub use cursor::Cursor;
pub use metal::differences;
pub use pulse::Pulse;
pub use screen::{Part, Placement, Screen, native_window, refresh_rate};

use ffi::{
    BlobArguments, Callbacks, Context, ContextParameters, Cuboid, TextureArguments, TextureInfo,
    Virgl,
};
use memory::View;
use metal::{Album, Source};
use perp_devices::gpu::{
    Backing, Blob, Capset, Finished, Frame, Mapping, Plane, Refused, Renderer, Texture, Timeline,
    Transfer,
};
use perp_hv::Shares;
use readback::Readback;
use std::cell::Cell;
use std::collections::{HashMap, VecDeque};
use std::ffi::{CStr, OsString, c_char, c_int, c_void};
use std::marker::PhantomData;
use std::path::Path;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use vm_memory::{GuestMemoryBackend, GuestMemoryMmap};

/// What has to be in the environment of the program before it starts drawing. The libraries and
/// the render server read it. `folder` has the graphics libraries.
pub fn environment(folder: &Path) -> Vec<(&'static str, OsString)> {
    let dxmt = folder.join("dxmt-native.framework/dxmt-native");
    // The app has `perp-direct3d` in front of DXMT.
    let mut direct3d = folder.join("perp-direct3d.dylib");
    if !direct3d.exists() {
        direct3d.clone_from(&dxmt);
    }
    // The app has `perp-vulkan` in front of MoltenVK.
    let mut vulkan = folder.join("vulkan/perp-vulkan.json");
    if !vulkan.exists() {
        vulkan = folder.join("vulkan/MoltenVK_icd.json");
    }
    let mut variables: Vec<(&'static str, OsString)> = vec![
        (
            "RENDER_SERVER_EXEC_PATH",
            folder.join("virgl_render_server").into(),
        ),
        ("VK_DRIVER_FILES", vulkan.into()),
        ("ANGLE_DEFAULT_PLATFORM", "metal".into()),
        ("NPT_BACKEND", "dxmt".into()),
        ("NPT_D3D11_LIBRARY_PATH", direct3d.into()),
        ("NPT_DXGI_LIBRARY_PATH", dxmt.clone().into()),
    ];
    let direct3d12 = folder.join("direct3d12");
    if direct3d12.is_dir() {
        variables.extend([
            (
                "NPT_D3D12_LIBRARY_PATH",
                direct3d12.join("libvkd3d-proton-d3d12.dylib").into(),
            ),
            // Without `perp-vulkan`: that hides something that this needs.
            (
                "VKD3D_VULKAN_LIBRARY",
                folder.join("MoltenVK.framework/MoltenVK").into(),
            ),
            // Otherwise it writes files into the current folder.
            ("VKD3D_SHADER_CACHE_PATH", "0".into()),
            (DIRECT3D_12, "1".into()),
        ]);
    } else {
        // It has no Direct3D 12, but otherwise they would look for one in many places.
        variables.push(("NPT_D3D12_LIBRARY_PATH", dxmt.into()));
    }
    variables
}

/// Whether there is a library for Direct3D 12.
const DIRECT3D_12: &str = "NPT_CAPSET_D3D12";

/// What the renderer tells guests about Direct3D: a version, these bits, and more.
fn offer_direct3d_12(capset: &mut [u32]) {
    const DIRECT3D_12: u32 = 1 << 0;
    /// Takes shaders in the newer of the two formats. Windows only gets Direct3D 12 with this.
    const NEW_SHADERS: u32 = 1 << 6;
    // The renderer thinks that DXMT does everything, and that has no Direct3D 12.
    if let Some(bits) = capset.get_mut(1) {
        *bits |= DIRECT3D_12 | NEW_SHADERS;
    }
}

/// The renderer keeps everything in global variables, so there can only be one at a time.
static IS_TAKEN: AtomicBool = AtomicBool::new(false);

static CALLBACKS: Callbacks = Callbacks {
    version: 4,
    write_fence,
    create_context,
    destroy_context,
    make_current,
    get_drm_fd: None,
    write_context_fence,
    get_server_fd: None,
    get_egl_display,
};

/// What the callbacks get to see.
struct Shared {
    display: egl::Display,
    finished: Finished,
    /// Fences that only finish when somebody polls.
    open: Mutex<VecDeque<(Timeline, u32)>>,
}

impl Shared {
    fn open(&self) -> MutexGuard<'_, VecDeque<(Timeline, u32)>> {
        self.open
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn finish(&self, timeline: Timeline, ticket: u32) {
        self.open().retain(|&(other, later)| {
            other != timeline || ticket.wrapping_sub(later) > u32::MAX / 2
        });
        (self.finished)(timeline, ticket);
    }
}

/// # Safety
///
/// `cookie` is what [`VirglRenderer::new`] gave to the renderer, which calls nobody after its
/// cleanup.
unsafe fn shared<'a>(cookie: *mut c_void) -> &'a Shared {
    // SAFETY: it lives until after the cleanup, and is only used through shared references. The
    // parts that other threads use can be shared.
    unsafe { &*cookie.cast::<Shared>() }
}

unsafe extern "C" fn write_fence(cookie: *mut c_void, ticket: u32) {
    // SAFETY: called by the renderer with our cookie.
    unsafe { shared(cookie) }.finish(Timeline::Global, ticket);
}

unsafe extern "C" fn write_context_fence(
    cookie: *mut c_void,
    context: u32,
    ring: u32,
    ticket: u64,
) {
    let ring = ring as u8;
    // SAFETY: called by the renderer with our cookie.
    unsafe { shared(cookie) }.finish(Timeline::Ring { context, ring }, ticket as u32);
}

unsafe extern "C" fn create_context(
    cookie: *mut c_void,
    _: c_int,
    parameters: *mut ContextParameters,
) -> Context {
    // SAFETY: called by the renderer with our cookie and valid parameters.
    unsafe { shared(cookie).display.create_context(&*parameters) }
}

unsafe extern "C" fn destroy_context(cookie: *mut c_void, context: Context) {
    // SAFETY: called by the renderer with our cookie and a context from `create_context`.
    unsafe { shared(cookie).display.destroy_context(context) }
}

unsafe extern "C" fn make_current(cookie: *mut c_void, _: c_int, context: Context) -> c_int {
    // SAFETY: called by the renderer with our cookie and a context from `create_context`.
    let is_current = unsafe { shared(cookie).display.make_current(context) };
    if is_current { 0 } else { -1 }
}

unsafe extern "C" fn get_egl_display(cookie: *mut c_void) -> *mut c_void {
    // SAFETY: called by the renderer with our cookie.
    unsafe { shared(cookie) }.display.display()
}

unsafe extern "C" fn log(level: c_int, message: *const c_char, _: *mut c_void) {
    const WARNING: c_int = 2;
    if level >= WARNING || std::env::var_os("PERP_GPU_LOG").is_some() {
        // SAFETY: the renderer gives us a C string.
        let message = unsafe { CStr::from_ptr(message) }.to_string_lossy();
        eprintln!("renderer: {}", message.trim_end());
    }
}

fn check(code: c_int) -> Result<(), Refused> {
    if code == 0 { Ok(()) } else { Err(Refused) }
}

pub struct VirglRenderer {
    virgl: &'static Virgl,
    /// Made from a box. The renderer has it too.
    shared: *mut Shared,
    memory: Arc<GuestMemoryMmap>,
    shares: Option<Shares>,
    capsets: Vec<Capset>,
    /// The context set of each context.
    contexts: HashMap<u32, u32>,
    /// Each resource with its places in the guest's memory. The renderer keeps pointers to these
    /// lists, which stay where they are while the map grows.
    resources: HashMap<u32, Vec<libc::iovec>>,
    /// Blobs that we looked into.
    views: HashMap<u32, View>,
    /// Blobs that were on the screen.
    sources: HashMap<u32, Source>,
    album: Album,
    /// Without it, the renderer has to do this.
    readback: Option<Readback>,
    /// Must stay on its thread, because OpenGL's current context belongs to that.
    _thread: PhantomData<Cell<()>>,
}

impl VirglRenderer {
    /// `shares` shows memory to the guest. Without it, blobs cannot be mapped.
    pub fn new(
        memory: Arc<GuestMemoryMmap>,
        shares: Option<Shares>,
        finished: Finished,
    ) -> Result<Self, String> {
        let virgl = Virgl::get()?;
        let display = egl::Display::new()?;
        if IS_TAKEN.swap(true, Ordering::SeqCst) {
            return Err("there is another renderer in this process".into());
        }
        let shared = Box::into_raw(Box::new(Shared {
            display,
            finished,
            open: Mutex::default(),
        }));
        const FLAGS: c_int = ffi::USE_GLES
            | ffi::NATIVE_TEXTURES
            | ffi::THREAD_SYNC
            | ffi::ASYNC_FENCES
            | ffi::RENDER_SERVER
            | ffi::VENUS
            | ffi::NEPTUNE;
        // SAFETY: the callbacks are static, and the cookie lives until after the cleanup. Nobody
        // else uses the renderer, as checked above.
        let code = unsafe {
            (virgl.set_log)(log, null_mut(), None);
            (virgl.init)(shared.cast(), FLAGS, &CALLBACKS)
        };
        let mut renderer = Self {
            virgl,
            shared,
            memory,
            shares,
            capsets: Vec::new(),
            contexts: HashMap::new(),
            resources: HashMap::new(),
            views: HashMap::new(),
            sources: HashMap::new(),
            album: Album::default(),
            readback: None,
            _thread: PhantomData,
        };
        if code != 0 {
            // Dropping it cleans up, which is fine after a failure too.
            return Err(format!("the renderer did not start ({code})"));
        }
        renderer.readback = Readback::new(&renderer.shared().display);
        // Two versions of OpenGL, Vulkan, and Direct3D.
        for id in [1, 2, 4, 7] {
            let (mut version, mut size) = (0, 0);
            // SAFETY: writes two numbers.
            unsafe { (virgl.get_capset)(id, &mut version, &mut size) };
            if size > 0 {
                renderer.capsets.push(Capset { id, version, size });
            }
        }
        Ok(renderer)
    }

    /// Translates the guest's addresses, and refuses those outside of its memory.
    fn places(&self, backing: &Backing) -> Result<Vec<libc::iovec>, Refused> {
        let pieces = backing.pieces().filter(|&(_, len)| len > 0);
        pieces
            .map(|(address, len)| {
                let slice = self.memory.get_slice(address, len as usize);
                let slice = slice.map_err(|_| Refused)?;
                Ok(libc::iovec {
                    iov_base: slice.ptr_guard_mut().as_ptr().cast(),
                    iov_len: slice.len(),
                })
            })
            .collect()
    }

    /// Whether the fences of a timeline need polling, unlike those of the render server.
    fn needs_polling(&self, timeline: Timeline) -> bool {
        const LAST_OPENGL: u32 = 2;
        match timeline {
            Timeline::Global => true,
            Timeline::Ring { context, .. } => self
                .contexts
                .get(&context)
                .is_some_and(|&set| set <= LAST_OPENGL),
        }
    }

    fn shared(&self) -> &Shared {
        // SAFETY: it lives as long as this does.
        unsafe { &*self.shared }
    }

    /// Fails if the renderer has to do it.
    fn store_quickly(&mut self, id: u32, transfer: &Transfer) -> Option<()> {
        let places = self.resources.get(&id)?;
        let mut texture = TextureInfo::default();
        // SAFETY: writes what it knows about the resource, and checks that there is one.
        let code = unsafe { (self.virgl.texture_info)(id as c_int, &mut texture) };
        // SAFETY: it lives as long as this does.
        let display = unsafe { &(*self.shared).display };
        let readback = self.readback.as_mut().filter(|_| code == 0)?;
        readback.store(display, &texture, transfer, places)
    }

    fn view(&mut self, id: u32) -> Result<&View, Refused> {
        if !self.views.contains_key(&id) {
            let view = self.export(id)?;
            self.views.insert(id, view);
        }
        self.views.get(&id).ok_or(Refused)
    }

    /// Opens the memory of a blob.
    fn export(&self, id: u32) -> Result<View, Refused> {
        let (mut kind, mut file) = (0, -1);
        // SAFETY: writes two numbers. The second is a file that belongs to us afterwards.
        check(unsafe { (self.virgl.export)(id, &mut kind, &mut file) })?;
        // SAFETY: as above.
        let view = unsafe { View::new(file) };
        if kind != ffi::FD_SHM {
            return Err(Refused);
        }
        view.map_err(|error| {
            eprintln!("cannot look into a graphics buffer: {error}");
            Refused
        })
    }
}

impl Renderer for VirglRenderer {
    fn capsets(&self) -> Vec<Capset> {
        self.capsets.clone()
    }

    fn capset(&mut self, id: u32, version: u32) -> Result<Vec<u8>, Refused> {
        let capset = self
            .capsets
            .iter()
            .find(|set| set.id == id)
            .ok_or(Refused)?;
        // Of numbers, so that it is aligned for the renderer.
        let mut numbers = vec![0u32; capset.size.div_ceil(4) as usize];
        // SAFETY: there is room for as much as the renderer said it needs.
        unsafe { (self.virgl.fill_capset)(id, version, numbers.as_mut_ptr().cast()) };
        if id == ffi::NEPTUNE_CAPSET && std::env::var_os(DIRECT3D_12).is_some() {
            offer_direct3d_12(&mut numbers);
        }
        let mut bytes: Vec<u8> = numbers.iter().flat_map(|n| n.to_ne_bytes()).collect();
        bytes.truncate(capset.size as usize);
        Ok(bytes)
    }

    fn create_context(&mut self, id: u32, capset: u32, name: &[u8]) -> Result<(), Refused> {
        // SAFETY: the name is only read while this runs, and no further than its length.
        check(unsafe {
            (self.virgl.create_context)(id, capset, name.len() as u32, name.as_ptr().cast())
        })?;
        self.contexts.insert(id, capset);
        Ok(())
    }

    fn destroy_context(&mut self, id: u32) {
        // SAFETY: only takes a number, and ignores those that it does not know.
        unsafe { (self.virgl.destroy_context)(id) };
        self.contexts.remove(&id);
        let is_gone = |timeline: &Timeline| matches!(timeline, Timeline::Ring { context, .. } if *context == id);
        self.shared()
            .open()
            .retain(|(timeline, _)| !is_gone(timeline));
    }

    fn attach(&mut self, context: u32, resource: u32) {
        // SAFETY: only takes numbers, and ignores those that it does not know.
        unsafe { (self.virgl.attach)(context as c_int, resource as c_int) };
    }

    fn detach(&mut self, context: u32, resource: u32) {
        // SAFETY: only takes numbers, and ignores those that it does not know.
        unsafe { (self.virgl.detach)(context as c_int, resource as c_int) };
    }

    fn submit(&mut self, context: u32, commands: &[u8]) -> Result<(), Refused> {
        let (words, rest) = commands.as_chunks::<4>();
        if !rest.is_empty() {
            return Err(Refused);
        }
        // The renderer wants numbers, and may change them.
        let mut words: Vec<_> = words.iter().map(|word| u32::from_ne_bytes(*word)).collect();
        let count = c_int::try_from(words.len()).map_err(|_| Refused)?;
        // SAFETY: there are `count` numbers. The renderer checks what they mean.
        check(unsafe { (self.virgl.submit)(words.as_mut_ptr().cast(), context as c_int, count) })
    }

    fn create_texture(&mut self, id: u32, texture: &Texture) -> Result<(), Refused> {
        let mut arguments = TextureArguments {
            handle: id,
            target: texture.target,
            format: texture.format,
            bind: texture.bind,
            width: texture.width,
            height: texture.height,
            depth: texture.depth,
            array_size: texture.array_size,
            last_level: texture.last_level,
            samples: texture.samples,
            flags: texture.flags,
        };
        // SAFETY: the renderer checks the numbers, and copies them.
        check(unsafe { (self.virgl.create_texture)(&mut arguments, null_mut(), 0) })?;
        self.resources.insert(id, Vec::new());
        Ok(())
    }

    fn create_blob(&mut self, id: u32, blob: &Blob, backing: &Backing) -> Result<(), Refused> {
        let places = self.places(backing)?;
        let arguments = BlobArguments {
            handle: id,
            context: blob.context,
            memory: blob.memory,
            flags: blob.flags,
            id: blob.id,
            size: blob.size,
            iovecs: if places.is_empty() {
                null()
            } else {
                places.as_ptr()
            },
            count: places.len() as u32,
        };
        // SAFETY: the renderer keeps the pointer to the list, which stays in place until the
        // resource is gone. It points into the guest's memory, which `self.memory` keeps.
        check(unsafe { (self.virgl.create_blob)(&arguments) })?;
        self.resources.insert(id, places);
        Ok(())
    }

    fn destroy_resource(&mut self, id: u32) {
        // SAFETY: only takes a number. Afterwards nothing uses the list of places any more.
        unsafe { (self.virgl.destroy_resource)(id) };
        self.resources.remove(&id);
        self.views.remove(&id);
        self.sources.remove(&id);
    }

    fn attach_backing(&mut self, id: u32, backing: &Backing) -> Result<(), Refused> {
        let mut places = self.places(backing)?;
        self.detach_backing(id);
        // SAFETY: as in `create_blob`.
        check(unsafe {
            let count = places.len() as c_int;
            (self.virgl.attach_backing)(id as c_int, places.as_mut_ptr(), count)
        })?;
        self.resources.insert(id, places);
        Ok(())
    }

    fn detach_backing(&mut self, id: u32) {
        let (mut places, mut count) = (null_mut(), 0);
        // SAFETY: writes a pointer and a number, which we do not need. Afterwards the renderer does
        // not use the list any more.
        unsafe { (self.virgl.detach_backing)(id as c_int, &mut places, &mut count) };
        self.resources.insert(id, Vec::new());
    }

    fn load(&mut self, id: u32, context: u32, transfer: &Transfer) -> Result<(), Refused> {
        let mut part = Cuboid(transfer.start, transfer.size);
        // SAFETY: without places of our own it uses those of the resource, and checks the rest.
        check(unsafe {
            (self.virgl.load)(
                id,
                context,
                transfer.level as c_int,
                transfer.stride,
                transfer.layer_stride,
                &mut part,
                transfer.offset,
                null_mut(),
                0,
            )
        })
    }

    fn store(&mut self, id: u32, context: u32, transfer: &Transfer) -> Result<(), Refused> {
        if self.store_quickly(id, transfer).is_some() {
            return Ok(());
        }
        let mut part = Cuboid(transfer.start, transfer.size);
        // SAFETY: as in `load`.
        check(unsafe {
            (self.virgl.store)(
                id,
                context,
                transfer.level,
                transfer.stride,
                transfer.layer_stride,
                &mut part,
                transfer.offset,
                null_mut(),
                0,
            )
        })
    }

    fn read_texture(
        &mut self,
        id: u32,
        start: [u32; 2],
        size: [u32; 2],
        stride: u32,
        data: &mut [u8],
    ) -> Result<(), Refused> {
        let mut part = Cuboid([start[0], start[1], 0], [size[0], size[1], 1]);
        let mut place = libc::iovec {
            iov_base: data.as_mut_ptr().cast(),
            iov_len: data.len(),
        };
        // SAFETY: the renderer checks that the picture fits into the one place we give it, which it
        // only uses while this runs.
        check(unsafe { (self.virgl.store)(id, 0, 0, stride, 0, &mut part, 0, &mut place, 1) })
    }

    fn read_blob(&mut self, id: u32, offset: u64, data: &mut [u8]) -> Result<(), Refused> {
        self.view(id)?.read(offset, data)
    }

    fn capture(&mut self, id: u32, plane: &Plane) -> Result<Arc<dyn Frame>, Refused> {
        if !self.sources.contains_key(&id) {
            let source = Source::new(self.export(id)?)?;
            self.sources.insert(id, source);
        }
        self.album.capture(&self.sources[&id], plane)
    }

    fn map(&mut self, id: u32, address: u64, size: u64) -> Result<Mapping, Refused> {
        let shares = self.shares.as_ref().ok_or(Refused)?;
        let mut caching = 0;
        // SAFETY: writes a number.
        check(unsafe { (self.virgl.map_info)(id, &mut caching) })?;
        let view = self.export(id)?.shorten(size)?;
        let share = shares.add(address, Box::new(view)).map_err(|error| {
            eprintln!("cannot show a graphics buffer to the guest: {error}");
            Refused
        })?;
        const CACHING: u32 = 0xf;
        Ok(Mapping {
            guard: Box::new(share),
            caching: caching & CACHING,
        })
    }

    fn finish(&mut self, timeline: Timeline, ticket: u32) -> Result<(), Refused> {
        let needs_polling = self.needs_polling(timeline);
        if needs_polling {
            self.shared().open().push_back((timeline, ticket));
        }
        // SAFETY: only takes numbers. It may call back right away, which locks nothing of ours.
        let result = check(unsafe {
            match timeline {
                Timeline::Global => (self.virgl.fence)(ticket as c_int, 0),
                Timeline::Ring { context, ring } => {
                    (self.virgl.context_fence)(context, 0, ring.into(), ticket.into())
                }
            }
        });
        if result.is_err() && needs_polling {
            self.shared()
                .open()
                .retain(|&open| open != (timeline, ticket));
        }
        result
    }

    fn poll(&mut self) -> bool {
        if self.shared().open().is_empty() {
            return false;
        }
        // SAFETY: takes nothing. It may call back, and we hold no lock.
        unsafe { (self.virgl.poll)() };
        !self.shared().open().is_empty()
    }

    fn reset(&mut self) {
        let contexts: Vec<_> = self.contexts.keys().copied().collect();
        for id in contexts {
            self.destroy_context(id);
        }
        let resources: Vec<_> = self.resources.keys().copied().collect();
        for id in resources {
            self.destroy_resource(id);
        }
        self.shared().open().clear();
    }
}

impl Drop for VirglRenderer {
    fn drop(&mut self) {
        self.reset();
        if let Some(readback) = self.readback.take() {
            readback.close(&self.shared().display);
        }
        // SAFETY: the cookie is the one from the start. Nothing calls back after the cleanup, so
        // the box is ours again.
        unsafe {
            (self.virgl.cleanup)(self.shared.cast());
            drop(Box::from_raw(self.shared));
        }
        IS_TAKEN.store(false, Ordering::SeqCst);
    }
}
