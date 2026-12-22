//! The few functions of libtpms that we need.
//!
//! It keeps everything in global variables, so there can only be one TPM in a process.

#![allow(unsafe_code)]

use std::ffi::{CStr, c_char, c_int, c_uchar};
use std::io;
use std::ptr;
use std::sync::Mutex;

type Result = u32;
const SUCCESS: Result = 0;
const FAIL: Result = 9;
/// Means that there is nothing stored under a name.
const RETRY: Result = 0x800;
const VERSION_2: c_int = 1;

#[repr(C)]
struct Callbacks {
    size: c_int,
    nvram_init: Option<unsafe extern "C" fn() -> Result>,
    nvram_load:
        Option<unsafe extern "C" fn(*mut *mut c_uchar, *mut u32, u32, *const c_char) -> Result>,
    nvram_store: Option<unsafe extern "C" fn(*const c_uchar, u32, u32, *const c_char) -> Result>,
    nvram_delete: Option<unsafe extern "C" fn(u32, *const c_char, c_uchar) -> Result>,
    io_init: Option<unsafe extern "C" fn() -> Result>,
    io_locality: Option<unsafe extern "C" fn(*mut u32, u32) -> Result>,
    io_presence: Option<unsafe extern "C" fn(*mut c_uchar, u32) -> Result>,
}

unsafe extern "C" {
    fn TPMLIB_ChooseTPMVersion(version: c_int) -> Result;
    fn TPMLIB_RegisterCallbacks(callbacks: *mut Callbacks) -> Result;
    fn TPMLIB_SetProfile(profile: *const c_char) -> Result;
    fn TPMLIB_SetBufferSize(wanted: u32, min: *mut u32, max: *mut u32) -> u32;
    fn TPMLIB_MainInit() -> Result;
    fn TPMLIB_Process(
        response: *mut *mut c_uchar,
        response_size: *mut u32,
        response_capacity: *mut u32,
        command: *mut c_uchar,
        command_size: u32,
    ) -> Result;
    fn TPMLIB_Terminate();
}

/// Where the TPM keeps what survives when it is turned off.
pub trait Store: Send {
    fn load(&self) -> Option<&[u8]>;
    fn save(&mut self, contents: &[u8]) -> io::Result<()>;
}

static STORE: Mutex<Option<Box<dyn Store>>> = Mutex::new(None);

/// Runs `act` on the store, if `name` is that of the permanent contents.
fn with_store(name: *const c_char, act: impl FnOnce(&mut dyn Store) -> Result) -> Result {
    const PERMANENT: &CStr = c"permall";
    // SAFETY: libtpms passes one of its constant names, which end with a zero.
    let is_permanent = !name.is_null() && unsafe { CStr::from_ptr(name) } == PERMANENT;
    let mut store = STORE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    match store.as_mut() {
        Some(store) if is_permanent => act(store.as_mut()),
        _ => RETRY,
    }
}

unsafe extern "C" fn init() -> Result {
    SUCCESS
}

unsafe extern "C" fn load(
    data: *mut *mut c_uchar,
    length: *mut u32,
    _: u32,
    name: *const c_char,
) -> Result {
    with_store(name, |store| {
        let Some(contents) = store.load() else {
            return RETRY;
        };
        // SAFETY: the copy is as long as the contents, and the caller frees it. `data` and `length`
        // are variables of the caller.
        unsafe {
            let copy = libc::malloc(contents.len().max(1)).cast::<c_uchar>();
            if copy.is_null() {
                return FAIL;
            }
            ptr::copy_nonoverlapping(contents.as_ptr(), copy, contents.len());
            *data = copy;
            *length = contents.len() as u32;
        }
        SUCCESS
    })
}

unsafe extern "C" fn save(
    data: *const c_uchar,
    length: u32,
    _: u32,
    name: *const c_char,
) -> Result {
    if data.is_null() {
        return FAIL;
    }
    // SAFETY: libtpms passes a buffer of this length, which stays as it is until we return.
    let contents = unsafe { std::slice::from_raw_parts(data, length as usize) };
    let result = with_store(name, |store| match store.save(contents) {
        Ok(()) => SUCCESS,
        Err(error) => {
            eprintln!("cannot save the TPM's contents: {error}");
            FAIL
        }
    });
    // Only the permanent contents may be stored.
    if result == RETRY { FAIL } else { result }
}

unsafe extern "C" fn delete(_: u32, _: *const c_char, _: c_uchar) -> Result {
    SUCCESS
}

/// The one TPM of this process.
pub struct Tpm {
    response: *mut c_uchar,
    capacity: u32,
}

#[derive(Debug)]
pub struct Failed(&'static str, Result);

impl std::fmt::Display for Failed {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "{} failed with code {:#x}", self.0, self.1)
    }
}

fn check(what: &'static str, result: Result) -> std::result::Result<(), Failed> {
    if result == SUCCESS {
        Ok(())
    } else {
        Err(Failed(what, result))
    }
}

impl Tpm {
    /// Turns the TPM on. If the store is empty, this makes a new one with new secrets.
    /// `largest` is the size of the largest command and response.
    ///
    /// Panics if called twice.
    pub fn turn_on(store: Box<dyn Store>, largest: u32) -> std::result::Result<Self, Failed> {
        let earlier = STORE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .replace(store);
        assert!(earlier.is_none(), "there can only be one TPM");
        let mut callbacks = Callbacks {
            size: size_of::<Callbacks>() as c_int,
            nvram_init: Some(init),
            nvram_load: Some(load),
            nvram_store: Some(save),
            nvram_delete: Some(delete),
            io_init: None,
            io_locality: None,
            io_presence: None,
        };
        // Everything that this version of libtpms can do. It remembers the choice.
        const PROFILE: &CStr = c"{\"Name\":\"default-v1\"}";
        // SAFETY: called once, as the check above makes sure, in the order that libtpms asks for.
        // It copies the callbacks and the profile, and accepts null for the limits.
        unsafe {
            check("choosing TPM 2.0", TPMLIB_ChooseTPMVersion(VERSION_2))?;
            check("setup", TPMLIB_RegisterCallbacks(&mut callbacks))?;
            check("choosing features", TPMLIB_SetProfile(PROFILE.as_ptr()))?;
            TPMLIB_SetBufferSize(largest, ptr::null_mut(), ptr::null_mut());
            check("starting", TPMLIB_MainInit())?;
        }
        Ok(Self {
            response: ptr::null_mut(),
            capacity: 0,
        })
    }

    pub fn execute(&mut self, command: &mut [u8]) -> std::result::Result<&[u8], Failed> {
        let mut size = 0;
        // SAFETY: the pointers and sizes describe the command, and a buffer that libtpms allocates
        // and grows itself. `&mut self` makes sure that nothing else runs or uses the last response.
        unsafe {
            let result = TPMLIB_Process(
                &mut self.response,
                &mut size,
                &mut self.capacity,
                command.as_mut_ptr(),
                command.len() as u32,
            );
            check("a command", result)?;
            if self.response.is_null() || size > self.capacity {
                return Err(Failed("a command", FAIL));
            }
            Ok(std::slice::from_raw_parts(self.response, size as usize))
        }
    }
}

impl Drop for Tpm {
    fn drop(&mut self) {
        // SAFETY: the TPM is on, and nobody uses it or its response any more.
        unsafe {
            TPMLIB_Terminate();
            libc::free(self.response.cast());
        }
    }
}

/// Lets whatever libtpms prints go to standard error, and returns the real standard output.
pub fn take_output() -> io::Result<std::fs::File> {
    use std::os::fd::AsFd;
    let output = io::stdout().as_fd().try_clone_to_owned()?;
    // SAFETY: both are open and stay open, and nothing was written to standard output yet.
    if unsafe { libc::dup2(libc::STDERR_FILENO, libc::STDOUT_FILENO) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(output.into())
}
