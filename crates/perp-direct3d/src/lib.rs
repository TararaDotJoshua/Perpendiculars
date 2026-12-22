//! Direct3D 11 for the render server. Hands everything to DXMT, except for how pictures begin that
//! several programs share. The render server loads it again for each program of the guest.
//!
//! DXMT fills a new picture with zeros, or with what the program gave for it, but only together with
//! the next work of the same program. Other programs can open a shared picture before that. Whatever
//! they have drawn into it by then is gone, and that program never draws it again. In Windows, the
//! desktop draws text and icons into pictures of programs. So parts of windows stayed empty or dark.
//!
//! So this makes the memory of a shared picture itself, which macOS gives out filled with zeros, and
//! has DXMT open it as if it came from another program. There is nothing left to fill then. For the
//! few kinds where that does not work, it waits until DXMT has filled the picture.
//!
//! The render server asks this library for everything that is not part of Direct3D itself. That
//! includes one function of Direct3D 12, which comes from vkd3d-proton.
#![allow(unsafe_code)]

mod later;
mod order;

use std::ffi::{CStr, CString, OsStr, c_int, c_void};
use std::mem::transmute_copy;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Once, OnceLock};
use std::thread::sleep;
use std::time::{Duration, Instant};

/// Zero or more is a success.
type Outcome = i32;
const FAILED: Outcome = 0x8000_4005_u32 as i32;
const INVALID_ARGUMENT: Outcome = 0x8007_0057_u32 as i32;
/// A success too: the graphics card is not there yet.
const NOT_YET: Outcome = 1;

/// An object of Direct3D. It begins with the address of its list of functions.
type Object = *mut c_void;

/// Places in these lists.
const ADD_REFERENCE: usize = 1;
const RELEASE: usize = 2;
const DEVICE_CREATE_TEXTURE_2D: usize = 5;
const DEVICE_CREATE_QUERY: usize = 24;
const DEVICE_OPEN_SHARED: usize = 28;
const DEVICE_GET_CONTEXT: usize = 40;
const DEVICE_CREATE_TEXTURE_2D_1: usize = 54;
const CONTEXT_END: usize = 28;
const CONTEXT_GET_DATA: usize = 29;

/// `D3D11_TEXTURE2D_DESC`
#[repr(C)]
#[derive(Clone, Copy)]
struct Description {
    size: [u32; 2],
    levels: u32,
    layers: u32,
    format: u32,
    samples: [u32; 2],
    usage: u32,
    bind: u32,
    processor_access: u32,
    more: u32,
}

/// `D3D11_TEXTURE2D_DESC1`
#[repr(C)]
#[derive(Clone, Copy)]
struct Description1 {
    first: Description,
    layout: u32,
}

/// Bits of `more`: shared in one of three ways. The first is the plain one.
const SHARED: u32 = PLAINLY_SHARED | 0x100 | 0x800;
const PLAINLY_SHARED: u32 = 0x2;

/// What DXMT takes and gives as the handle of a shared picture: `dxn_shared_texture` in
/// `dxn_shared.h` of github.com/osy/directx-native.
#[repr(C)]
struct SharedPicture {
    magic: u32,
    version: u32,
    size: u32,
    file: c_int,
    description: Description1,
    modifier: u64,
    plane_count: u32,
    reserved: u32,
    planes: [Plane; 4],
    bytes: u64,
}
const _: () = assert!(size_of::<SharedPicture>() == 152);

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Plane {
    offset: u64,
    /// From one row to the next.
    pitch: u64,
}

/// An ID of an interface.
#[repr(C)]
struct Id(u32, u16, u16, [u8; 8]);
/// `ID3D11Texture2D1`, which begins like `ID3D11Texture2D`.
const TEXTURE_2D_1: Id = Id(
    0x5121_8251,
    0x1e33,
    0x4617,
    [0x9c, 0xcb, 0x4d, 0x3a, 0x43, 0x67, 0xe7, 0xbb],
);

/// `D3D11_QUERY_DESC`
#[repr(C)]
struct Question {
    kind: u32,
    more: u32,
}
const EVENT: u32 = 0;
const TIMESTAMP: u32 = 2;

unsafe extern "C" {
    /// Not in `libc`.
    fn vm_protect(
        task: libc::mach_port_t,
        address: usize,
        size: usize,
        maximum: c_int,
        access: c_int,
    ) -> c_int;
}

type CreateDevice = unsafe extern "C" fn(
    Object,
    u32,
    Object,
    u32,
    *const u32,
    u32,
    u32,
    *mut Object,
    *mut u32,
    *mut Object,
) -> Outcome;
type Open = unsafe extern "C" fn(Object, *const c_void, *const Id, *mut Object) -> Outcome;
type Release = unsafe extern "C" fn(Object) -> u32;
type GetContext = unsafe extern "C" fn(Object, *mut Object);
type CreateTexture =
    unsafe extern "C" fn(Object, *const Description1, *const c_void, *mut Object) -> Outcome;

/// DXMT's library, which is next to this one.
fn library() -> Option<*mut c_void> {
    // The address of the library, because a pointer cannot be in a static.
    static LIBRARY: OnceLock<Option<usize>> = OnceLock::new();
    LIBRARY
        .get_or_init(|| load().map(|library| library as usize))
        .map(|library| library as *mut c_void)
}

fn load() -> Option<*mut c_void> {
    let library = load_next_to_this(c"dxmt-native.framework/dxmt-native");
    if library.is_none() {
        eprintln!("cannot load DXMT");
    }
    library
}

/// Loads a library that is in the same folder as this one, or a folder in there.
fn load_next_to_this(name: &CStr) -> Option<*mut c_void> {
    // SAFETY: only asks where this function is. The answer lives as long as this library.
    let own = unsafe {
        let mut found: libc::Dl_info = std::mem::zeroed();
        if libc::dladdr(load_next_to_this as *const c_void, &mut found) == 0 {
            return None;
        }
        CStr::from_ptr(found.dli_fname)
    };
    let mut folder = Path::new(OsStr::from_bytes(own.to_bytes())).parent()?;
    if cfg!(test) {
        folder = Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../target/graphics"
        ));
    }
    let path = folder.join(OsStr::from_bytes(name.to_bytes()));
    let path = CString::new(path.as_os_str().as_bytes()).ok()?;
    // SAFETY: loading DXMT or vkd3d-proton only sets up its own variables.
    let library = unsafe { libc::dlopen(path.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
    (!library.is_null()).then_some(library)
}

/// # Safety
///
/// `T` has to be the type of DXMT's function with this name.
unsafe fn find<T: Copy>(name: &CStr) -> Option<T> {
    // SAFETY: the library is loaded, and the caller promises the type.
    unsafe {
        let function = libc::dlsym(library()?, name.as_ptr());
        (!function.is_null()).then(|| transmute_copy(&function))
    }
}

/// # Safety
///
/// `object` has to be a Direct3D object, and `T` the type of the function in this place.
unsafe fn method<T: Copy>(object: Object, place: usize) -> T {
    // SAFETY: the caller promises it.
    unsafe { transmute_copy(&*(*object.cast::<*const *const c_void>()).add(place)) }
}

/// Gives DXMT's functions under the names that the render server looks for.
macro_rules! pass_on {
    ($($name:ident($($argument:ident: $type:ty),*) -> $result:ty, or $otherwise:expr;)*) => {$(
        /// # Safety
        ///
        /// As DXMT's `dxmt_native.h` says.
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $name($($argument: $type),*) -> $result {
            const NAME: &CStr =
                match CStr::from_bytes_with_nul(concat!(stringify!($name), "\0").as_bytes()) {
                    Ok(name) => name,
                    Err(_) => c"",
                };
            // SAFETY: the types are from `dxmt_native.h`, and the caller promises the rest.
            unsafe {
                match find::<unsafe extern "C" fn($($type),*) -> $result>(NAME) {
                    Some(function) => function($($argument),*),
                    None => $otherwise,
                }
            }
        }
    )*};
}

pass_on! {
    dxmt_native_abi_version() -> u32, or 0;
    dxmt_event_create(manual: c_int, begins: c_int) -> *mut c_void, or null_mut();
    dxmt_event_close(event: *mut c_void) -> (), or ();
    dxmt_event_dup_fd(event: *mut c_void) -> c_int, or -1;
    dxmt_d3d11_buffer_bind_external_fd(buffer: Object, file: c_int, length: u64, cookie: u32)
        -> Outcome, or FAILED;
    dxmt_d3d11_buffer_external_cookie(buffer: Object, mapped: *const c_void, cookie: *mut u32)
        -> c_int, or -1;
}

type OpenHeap =
    unsafe extern "C" fn(Object, c_int, u64, u64, u32, u32, *const c_void, *mut Object) -> Outcome;

/// Makes a heap of Direct3D 12 from memory of the guest, so that nobody has to copy it. DXMT has no
/// Direct3D 12, so this one is from vkd3d-proton.
///
/// # Safety
///
/// As `dxn_native.h` says. `device` has to be a device of vkd3d-proton.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn dxmt_open_existing_heap_from_fd(
    device: Object,
    file: c_int,
    offset: u64,
    size: u64,
    kind: u32,
    flags: u32,
    id: *const c_void,
    heap: *mut Object,
) -> Outcome {
    static OPEN: OnceLock<Option<OpenHeap>> = OnceLock::new();
    let open = OPEN.get_or_init(|| {
        let library = load_next_to_this(c"direct3d12/libvkd3d-proton-d3d12.dylib")?;
        // SAFETY: this is the type of the function with this name.
        unsafe {
            let open = libc::dlsym(library, c"vkd3d_open_existing_heap_from_fd".as_ptr());
            (!open.is_null()).then(|| transmute_copy(&open))
        }
    });
    match open {
        // SAFETY: the caller promises it.
        Some(open) => unsafe { open(device, file, offset, size, kind, flags, id, heap) },
        None => FAILED,
    }
}

/// # Safety
///
/// As Direct3D's documentation says.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn D3D11CreateDevice(
    adapter: Object,
    kind: u32,
    software: Object,
    flags: u32,
    levels: *const u32,
    level_count: u32,
    version: u32,
    device: *mut Object,
    level: *mut u32,
    context: *mut Object,
) -> Outcome {
    // SAFETY: this is the type of the function, and what the caller promises to us, it promises to DXMT.
    unsafe {
        let Some(create) = find::<CreateDevice>(c"D3D11CreateDevice") else {
            return FAILED;
        };
        let outcome = create(
            adapter,
            kind,
            software,
            flags,
            levels,
            level_count,
            version,
            device,
            level,
            context,
        );
        if outcome >= 0 && !device.is_null() && !(*device).is_null() {
            stand_in_front(*device);
            let mut context = null_mut();
            method::<GetContext>(*device, DEVICE_GET_CONTEXT)(*device, &mut context);
            if !context.is_null() {
                static ONCE: Once = Once::new();
                ONCE.call_once(|| {
                    if !order::stand_in_front(*device, context) {
                        eprintln!("shared pictures may come too late");
                    }
                });
                order::begin(context);
                method::<Release>(context, RELEASE)(context);
            }
        }
        outcome
    }
}

/// DXMT's functions for new pictures, and for those of others.
static CREATE_TEXTURE: OnceLock<CreateTexture> = OnceLock::new();
static OPEN_SHARED: OnceLock<Open> = OnceLock::new();

/// Puts our functions for new pictures into the list that all devices use.
///
/// # Safety
///
/// `device` has to be a device of DXMT.
unsafe fn stand_in_front(device: Object) {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        // SAFETY: the caller promises it. All of DXMT's devices know the functions of
        // `ID3D11Device5`, and more than these.
        let done = unsafe {
            CREATE_TEXTURE.get_or_init(|| method(device, DEVICE_CREATE_TEXTURE_2D_1));
            OPEN_SHARED.get_or_init(|| method(device, DEVICE_OPEN_SHARED));
            let list = *device.cast::<*mut *const c_void>();
            let ours = [
                (DEVICE_CREATE_TEXTURE_2D, create_texture as *const c_void),
                (
                    DEVICE_CREATE_TEXTURE_2D_1,
                    create_texture_1 as *const c_void,
                ),
                (DEVICE_OPEN_SHARED, open_shared as *const c_void),
            ];
            let more = later::stand_ins(device);
            ours.into_iter()
                .chain(more)
                .all(|(place, function)| replace(list.add(place), function))
        };
        if !done {
            eprintln!("shared pictures may lose parts");
        }
    });
}

/// Changes one entry of a list that macOS has made read-only.
///
/// # Safety
///
/// `place` has to be such an entry, and `function` has to have the type that belongs there.
unsafe fn replace(place: *mut *const c_void, function: *const c_void) -> bool {
    /// Not in `libc` either: changes this program's own copy.
    const COPY: libc::vm_prot_t = 0x10;
    // SAFETY: only changes access to the page of this entry, and nothing else can be in the middle of
    // writing to it. An address is written in one piece, so others see the old or the new one.
    unsafe {
        #[allow(deprecated)]
        let own = libc::mach_task_self();
        let allow = |access| {
            let size = size_of::<*const c_void>();
            vm_protect(own, place as usize, size, 0, access) == libc::KERN_SUCCESS
        };
        if !allow(libc::VM_PROT_READ | libc::VM_PROT_WRITE | COPY) {
            return false;
        }
        place.write_volatile(function);
        allow(libc::VM_PROT_READ)
    }
}

/// # Safety
///
/// As Direct3D's documentation says.
unsafe extern "C" fn create_texture(
    device: Object,
    description: *const Description,
    contents: *const c_void,
    texture: *mut Object,
) -> Outcome {
    if description.is_null() {
        return INVALID_ARGUMENT;
    }
    // SAFETY: the caller promises it.
    unsafe {
        let description = Description1 {
            first: *description,
            layout: 0,
        };
        create_texture_1(device, &description, contents, texture)
    }
}

/// # Safety
///
/// As Direct3D's documentation says.
unsafe extern "C" fn create_texture_1(
    device: Object,
    description: *const Description1,
    contents: *const c_void,
    texture: *mut Object,
) -> Outcome {
    let Some(create) = CREATE_TEXTURE.get() else {
        return FAILED;
    };
    // SAFETY: the caller promises it.
    unsafe {
        let Some(description) = description.as_ref() else {
            return INVALID_ARGUMENT;
        };
        let mut description = *description;
        description.first.usage = later::usage(description.first.usage, !contents.is_null());
        if texture.is_null() || description.first.more & SHARED == 0 {
            return create(device, &description, contents, texture);
        }
        if contents.is_null() && open_empty(device, &description, texture) {
            return 0;
        }
        let outcome = create(device, &description, contents, texture);
        if outcome >= 0 {
            finish(device);
        }
        outcome
    }
}

/// Opens a shared picture. DXMT counts one more reference to it than it gives, and so its memory was
/// never free again: with each window that somebody opened, tens of megabytes. This takes it back.
///
/// # Safety
///
/// As Direct3D's documentation and `dxn_shared.h` say.
unsafe fn open(
    device: Object,
    shared: *const c_void,
    id: *const Id,
    result: *mut Object,
) -> Outcome {
    let Some(open) = OPEN_SHARED.get() else {
        return FAILED;
    };
    // SAFETY: the caller promises it. Nobody else knows the new texture yet.
    unsafe {
        let outcome = open(device, shared, id, result);
        if outcome >= 0 && !result.is_null() && !(*result).is_null() {
            let texture = *result;
            let release: Release = method(texture, RELEASE);
            method::<Release>(texture, ADD_REFERENCE)(texture);
            if release(texture) == 2 {
                release(texture);
            }
        }
        outcome
    }
}

/// # Safety
///
/// As Direct3D's documentation and `dxn_shared.h` say.
unsafe extern "C" fn open_shared(
    device: Object,
    shared: *const c_void,
    id: *const Id,
    result: *mut Object,
) -> Outcome {
    // SAFETY: the caller promises it. DXMT has checked the description when it could open it.
    unsafe {
        let outcome = open(device, shared, id, result);
        if outcome >= 0 && !result.is_null() && !(*result).is_null() {
            let shared = shared.cast::<SharedPicture>();
            if (*shared).magic == u32::from_le_bytes(*b"DXNt") {
                order::remember(*result, (*shared).file, false);
            }
        }
        outcome
    }
}

/// Bytes of a pixel, for the formats that programs share pictures in. DXMT knows how to open these.
fn pixel(format: u32) -> Option<u64> {
    Some(match format {
        // R16G16B16A16
        9..=14 => 8,
        // R10G10B10A2, R11G11B10, R8G8B8A8, B8G8R8A8 and B8G8R8X8
        23..=32 | 87 | 88 | 90..=93 => 4,
        // R8G8
        48..=52 => 2,
        // R8 and A8
        60..=65 => 1,
        _ => return None,
    })
}

/// Makes a shared picture of zeros that DXMT has nothing to do for. Says whether it could.
///
/// # Safety
///
/// `device` has to be a device of DXMT, and `texture` a place for the picture.
unsafe fn open_empty(device: Object, description: &Description1, texture: *mut Object) -> bool {
    /// Metal takes rows of any format at multiples of this.
    const ROW: u64 = 256;
    /// Direct3D has no larger ones.
    const LARGEST: u32 = 16384;

    let wanted = &description.first;
    let [width, height] = wanted.size;
    let simple = wanted.levels == 1
        && wanted.layers == 1
        && wanted.samples == [1, 0]
        && wanted.usage == 0
        && wanted.processor_access == 0
        && wanted.more & SHARED == PLAINLY_SHARED
        && description.layout == 0
        && (1..=LARGEST).contains(&width)
        && (1..=LARGEST).contains(&height);
    let Some(pixel) = pixel(wanted.format).filter(|_| simple) else {
        return false;
    };
    let pitch = (u64::from(width) * pixel).next_multiple_of(ROW);
    let bytes = pitch * u64::from(height);
    let Some(memory) = memory(bytes) else {
        return false;
    };
    let mut planes = [Plane::default(); 4];
    planes[0].pitch = pitch;
    let shared = SharedPicture {
        magic: u32::from_le_bytes(*b"DXNt"),
        version: 1,
        size: size_of::<SharedPicture>() as u32,
        file: memory.as_raw_fd(),
        description: *description,
        modifier: 0,
        plane_count: 1,
        reserved: 0,
        planes,
        bytes,
    };
    // SAFETY: the caller promises the objects. DXMT reads the rest only during the call, and makes its
    // own copy of the file.
    unsafe {
        let done = open(device, (&raw const shared).cast(), &TEXTURE_2D_1, texture) >= 0
            && !(*texture).is_null();
        if done {
            order::remember(*texture, shared.file, true);
        }
        done
    }
}

/// Memory that programs can share, filled with zeros, and a page for [`order`] behind it. It has no
/// name, so only who gets it can use it.
fn memory(bytes: u64) -> Option<OwnedFd> {
    static NUMBER: AtomicU32 = AtomicU32::new(0);
    let number = NUMBER.fetch_add(1, Ordering::Relaxed);
    let name = CString::new(format!("/perp-{}-{number}", std::process::id())).ok()?;
    let size = bytes.next_multiple_of(order::PAGE) + order::PAGE;
    let size = size.try_into().ok()?;
    // SAFETY: the name ends with a zero, and nobody else knows the new file yet. macOS closes it by
    // itself in programs that this one starts.
    unsafe {
        let access = libc::O_CREAT | libc::O_EXCL | libc::O_RDWR;
        let file = libc::shm_open(name.as_ptr(), access, 0o600 as libc::c_uint);
        if file < 0 {
            return None;
        }
        let file = OwnedFd::from_raw_fd(file);
        libc::shm_unlink(name.as_ptr());
        (libc::ftruncate(file.as_raw_fd(), size) == 0).then_some(file)
    }
}

/// Lets the graphics card finish all that this device has to do so far. For one new picture, that
/// takes well below a millisecond.
///
/// # Safety
///
/// `device` has to be a device of DXMT that only this thread uses at the moment. The render server
/// has one thread for each program.
unsafe fn finish(device: Object) {
    type CreateQuery = unsafe extern "C" fn(Object, *const Question, *mut Object) -> Outcome;
    type End = unsafe extern "C" fn(Object, Object);
    type GetData = unsafe extern "C" fn(Object, Object, *mut c_void, u32, u32) -> Outcome;
    /// Only a graphics card in trouble needs so long, and then a picture is the smaller problem.
    const LONGEST: Duration = Duration::from_millis(500);

    // SAFETY: the types are from Direct3D's documentation, and everything is released only once.
    unsafe {
        let mut context = null_mut();
        method::<GetContext>(device, DEVICE_GET_CONTEXT)(device, &mut context);
        if context.is_null() {
            return;
        }
        let end: End = method(context, CONTEXT_END);
        let ask = |kind| {
            let mut query = null_mut();
            let question = Question { kind, more: 0 };
            method::<CreateQuery>(device, DEVICE_CREATE_QUERY)(device, &question, &mut query);
            if !query.is_null() {
                end(context, query);
            }
            query
        };
        // DXMT only sends work to the card if there is any, and filling a picture does not count.
        // Asking for the time does.
        let queries = [ask(TIMESTAMP), ask(EVENT)];
        if queries.iter().all(|query| !query.is_null()) {
            let get: GetData = method(context, CONTEXT_GET_DATA);
            let start = Instant::now();
            // The first call also sends the work.
            while get(context, queries[1], null_mut(), 0, 0) == NOT_YET && start.elapsed() < LONGEST
            {
                sleep(Duration::from_micros(50));
            }
        }
        for object in queries.into_iter().chain([context]) {
            if !object.is_null() {
                method::<Release>(object, RELEASE)(object);
            }
        }
    }
}

#[cfg(test)]
mod tests;
