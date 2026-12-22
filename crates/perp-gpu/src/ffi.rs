//! The parts of `virglrenderer.h` and EGL that we use. The libraries are opened when they are
//! needed, so that everything else works without them.

use std::ffi::{CStr, c_char, c_int, c_uint, c_void};
use std::sync::OnceLock;

pub type Context = *mut c_void;

#[repr(C)]
pub struct ContextParameters {
    pub version: c_int,
    pub shared: bool,
    pub major: c_int,
    pub minor: c_int,
    pub is_compatible: c_int,
}

#[repr(C)]
pub struct Callbacks {
    pub version: c_int,
    pub write_fence: unsafe extern "C" fn(*mut c_void, u32),
    pub create_context: unsafe extern "C" fn(*mut c_void, c_int, *mut ContextParameters) -> Context,
    pub destroy_context: unsafe extern "C" fn(*mut c_void, Context),
    pub make_current: unsafe extern "C" fn(*mut c_void, c_int, Context) -> c_int,
    pub get_drm_fd: Option<unsafe extern "C" fn(*mut c_void) -> c_int>,
    pub write_context_fence: unsafe extern "C" fn(*mut c_void, u32, u32, u64),
    pub get_server_fd: Option<unsafe extern "C" fn(*mut c_void, u32) -> c_int>,
    pub get_egl_display: unsafe extern "C" fn(*mut c_void) -> *mut c_void,
}

#[repr(C)]
pub struct TextureArguments {
    pub handle: u32,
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

#[repr(C)]
pub struct BlobArguments {
    pub handle: u32,
    pub context: u32,
    pub memory: u32,
    pub flags: u32,
    pub id: u64,
    pub size: u64,
    pub iovecs: *const libc::iovec,
    pub count: u32,
}

#[repr(C)]
#[derive(Default)]
pub struct TextureInfo {
    pub handle: u32,
    pub format: u32,
    pub width: u32,
    pub height: u32,
    pub depth: u32,
    pub flags: u32,
    /// Its name in OpenGL.
    pub texture: u32,
    pub stride: u32,
    pub fourcc: c_int,
    pub fd: c_int,
}

/// First x, y and z, then the size in the same order.
#[repr(C)]
pub struct Cuboid(pub [u32; 3], pub [u32; 3]);

pub const USE_GLES: c_int = 1 << 4;
pub const VENUS: c_int = 1 << 6;
pub const THREAD_SYNC: c_int = 1 << 1;
pub const ASYNC_FENCES: c_int = 1 << 8;
pub const RENDER_SERVER: c_int = 1 << 9;
pub const NATIVE_TEXTURES: c_int = 1 << 12;
pub const NEPTUNE: c_int = 1 << 15;

/// The number of what the renderer can do for Direct3D.
pub const NEPTUNE_CAPSET: u32 = 7;

pub const FD_SHM: u32 = 3;

pub const EGL_NONE: c_int = 0x3038;

macro_rules! library {
    ($name:ident, $path:literal, { $($field:ident = $symbol:literal: fn($($argument:ty),*) $(-> $result:ty)?;)* }) => {
        pub struct $name { $(pub $field: unsafe extern "C" fn($($argument),*) $(-> $result)?,)* }

        impl $name {
            /// Opens the library once, and keeps it for as long as the program runs.
            pub fn get() -> Result<&'static Self, String> {
                static LIBRARY: OnceLock<Result<$name, String>> = OnceLock::new();
                LIBRARY.get_or_init(Self::open).as_ref().map_err(String::clone)
            }

            fn open() -> Result<Self, String> {
                let library = open($path)?;
                Ok(Self {
                    $($field: {
                        let symbol = find(library, $symbol)?;
                        // SAFETY: the types are those of the library's header.
                        unsafe {
                            std::mem::transmute::<
                                *mut c_void,
                                unsafe extern "C" fn($($argument),*) $(-> $result)?,
                            >(symbol)
                        }
                    },)*
                })
            }
        }
    };
}

fn last_error() -> String {
    // SAFETY: the text stays valid until the next call on this thread, and is copied before.
    unsafe {
        let text = libc::dlerror();
        if text.is_null() {
            return "unknown error".into();
        }
        CStr::from_ptr(text).to_string_lossy().into_owned()
    }
}

fn open(path: &CStr) -> Result<*mut c_void, String> {
    // SAFETY: the path is a C string. Loading runs the library's own setup and nothing else.
    let library = unsafe { libc::dlopen(path.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
    if library.is_null() {
        return Err(last_error());
    }
    Ok(library)
}

fn find(library: *mut c_void, name: &CStr) -> Result<*mut c_void, String> {
    // SAFETY: the library is open and never closed.
    let symbol = unsafe { libc::dlsym(library, name.as_ptr()) };
    if symbol.is_null() {
        return Err(last_error());
    }
    Ok(symbol)
}

library!(Virgl, c"@rpath/virglrenderer.1.framework/virglrenderer.1", {
    init = c"virgl_renderer_init": fn(*mut c_void, c_int, *const Callbacks) -> c_int;
    cleanup = c"virgl_renderer_cleanup": fn(*mut c_void);
    poll = c"virgl_renderer_poll": fn();
    set_log = c"virgl_set_log_callback": fn(
        unsafe extern "C" fn(c_int, *const c_char, *mut c_void),
        *mut c_void,
        Option<unsafe extern "C" fn(*mut c_void)>
    );
    get_capset = c"virgl_renderer_get_cap_set": fn(u32, *mut u32, *mut u32);
    fill_capset = c"virgl_renderer_fill_caps": fn(u32, u32, *mut c_void);
    create_context = c"virgl_renderer_context_create_with_flags":
        fn(u32, u32, u32, *const c_char) -> c_int;
    destroy_context = c"virgl_renderer_context_destroy": fn(u32);
    attach = c"virgl_renderer_ctx_attach_resource": fn(c_int, c_int);
    detach = c"virgl_renderer_ctx_detach_resource": fn(c_int, c_int);
    submit = c"virgl_renderer_submit_cmd": fn(*mut c_void, c_int, c_int) -> c_int;
    create_texture = c"virgl_renderer_resource_create":
        fn(*mut TextureArguments, *mut libc::iovec, u32) -> c_int;
    create_blob = c"virgl_renderer_resource_create_blob": fn(*const BlobArguments) -> c_int;
    destroy_resource = c"virgl_renderer_resource_unref": fn(u32);
    attach_backing = c"virgl_renderer_resource_attach_iov":
        fn(c_int, *mut libc::iovec, c_int) -> c_int;
    detach_backing = c"virgl_renderer_resource_detach_iov":
        fn(c_int, *mut *mut libc::iovec, *mut c_int);
    load = c"virgl_renderer_transfer_write_iov":
        fn(u32, u32, c_int, u32, u32, *mut Cuboid, u64, *mut libc::iovec, c_uint) -> c_int;
    store = c"virgl_renderer_transfer_read_iov":
        fn(u32, u32, u32, u32, u32, *mut Cuboid, u64, *mut libc::iovec, c_int) -> c_int;
    texture_info = c"virgl_renderer_resource_get_info": fn(c_int, *mut TextureInfo) -> c_int;
    map_info = c"virgl_renderer_resource_get_map_info": fn(u32, *mut u32) -> c_int;
    export = c"virgl_renderer_resource_export_blob": fn(u32, *mut u32, *mut c_int) -> c_int;
    fence = c"virgl_renderer_create_fence": fn(c_int, u32) -> c_int;
    context_fence = c"virgl_renderer_context_create_fence": fn(u32, u32, u32, u64) -> c_int;
});

library!(Egl, c"@rpath/EGL.framework/EGL", {
    get_display = c"eglGetPlatformDisplay": fn(c_uint, *mut c_void, *const isize) -> *mut c_void;
    initialize = c"eglInitialize": fn(*mut c_void, *mut c_int, *mut c_int) -> c_uint;
    bind_api = c"eglBindAPI": fn(c_uint) -> c_uint;
    choose_config = c"eglChooseConfig":
        fn(*mut c_void, *const c_int, *mut *mut c_void, c_int, *mut c_int) -> c_uint;
    create_context = c"eglCreateContext":
        fn(*mut c_void, *mut c_void, Context, *const c_int) -> Context;
    destroy_context = c"eglDestroyContext": fn(*mut c_void, Context) -> c_uint;
    make_current = c"eglMakeCurrent":
        fn(*mut c_void, *mut c_void, *mut c_void, Context) -> c_uint;
    current_context = c"eglGetCurrentContext": fn() -> Context;
});

library!(Gles, c"@rpath/GLESv2.framework/GLESv2", {
    error = c"glGetError": fn() -> c_uint;
    new_frames = c"glGenFramebuffers": fn(c_int, *mut c_uint);
    bind_frame = c"glBindFramebuffer": fn(c_uint, c_uint);
    attach_texture = c"glFramebufferTexture2D": fn(c_uint, c_uint, c_uint, c_uint, c_int);
    frame_status = c"glCheckFramebufferStatus": fn(c_uint) -> c_uint;
    new_buffers = c"glGenBuffers": fn(c_int, *mut c_uint);
    bind_buffer = c"glBindBuffer": fn(c_uint, c_uint);
    size_buffer = c"glBufferData": fn(c_uint, isize, *const c_void, c_uint);
    read_pixels = c"glReadPixels": fn(c_int, c_int, c_int, c_int, c_uint, c_uint, *mut c_void);
    map_buffer = c"glMapBufferRange": fn(c_uint, isize, isize, c_uint) -> *mut c_void;
    unmap_buffer = c"glUnmapBuffer": fn(c_uint) -> u8;
});
