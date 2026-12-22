//! OpenGL ES on Metal, which the renderer uses for everything that is not Direct3D or Vulkan.

use crate::ffi::{Context, ContextParameters, EGL_NONE, Egl};
use std::ffi::{c_int, c_void};
use std::ptr::null_mut;

pub struct Display {
    egl: &'static Egl,
    display: *mut c_void,
    config: *mut c_void,
}

impl Display {
    pub fn new() -> Result<Self, String> {
        const PLATFORM_ANGLE: u32 = 0x3202;
        const ANGLE_TYPE: isize = 0x3203;
        const ANGLE_METAL: isize = 0x3489;
        const OPENGL_ES: u32 = 0x30a0;
        // Contexts for OpenGL ES 3 with 8 bits for each colour, and no window.
        const WANTED: [c_int; 13] = [
            0x3040, 0x40, 0x3024, 8, 0x3023, 8, 0x3022, 8, 0x3021, 8, 0x3033, 1, EGL_NONE,
        ];
        let egl = Egl::get()?;
        let attributes = [ANGLE_TYPE, ANGLE_METAL, EGL_NONE as isize];
        let mut config = null_mut();
        let mut count = 0;
        // SAFETY: both lists end with EGL_NONE, and the results go into live variables.
        let display = unsafe {
            let display = (egl.get_display)(PLATFORM_ANGLE, null_mut(), attributes.as_ptr());
            let is_ready = !display.is_null()
                && (egl.initialize)(display, null_mut(), null_mut()) != 0
                && (egl.bind_api)(OPENGL_ES) != 0
                && (egl.choose_config)(display, WANTED.as_ptr(), &mut config, 1, &mut count) != 0
                && count == 1;
            is_ready.then_some(display)
        };
        Ok(Self {
            egl,
            display: display.ok_or("OpenGL ES did not start")?,
            config,
        })
    }

    pub fn display(&self) -> *mut c_void {
        self.display
    }

    /// Null if there is none.
    pub fn current(&self) -> Context {
        // SAFETY: only returns a pointer.
        unsafe { (self.egl.current_context)() }
    }

    /// Null if this version is not available. The renderer then asks for an older one.
    pub fn create_context(&self, parameters: &ContextParameters) -> Context {
        let attributes = [0x3098, parameters.major, 0x30fb, parameters.minor, EGL_NONE];
        let shared = if parameters.shared {
            self.current()
        } else {
            null_mut()
        };
        // SAFETY: the display and the configuration belong together, and the list ends.
        unsafe { (self.egl.create_context)(self.display, self.config, shared, attributes.as_ptr()) }
    }

    /// # Safety
    ///
    /// The context comes from this display and is not used again.
    pub unsafe fn destroy_context(&self, context: Context) {
        // SAFETY: as the caller promises.
        unsafe { (self.egl.destroy_context)(self.display, context) };
    }

    /// # Safety
    ///
    /// The context is null, or comes from this display and still exists.
    pub unsafe fn make_current(&self, context: Context) -> bool {
        // SAFETY: as the caller promises. Contexts of this display need no surface.
        unsafe { (self.egl.make_current)(self.display, null_mut(), null_mut(), context) != 0 }
    }
}
