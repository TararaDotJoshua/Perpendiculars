//! Things that never change, but get their contents only after they were made.
//!
//! Windows gives the contents of an immutable picture or buffer when it makes it. The driver in the
//! guest makes it without them, and then fills it like any other. DXMT believes that it never changes,
//! and so does not have work that uses it wait for the work that fills it. When the graphics card is
//! busy, it is used while it is still empty. In programs like Paint this is a white dot that all icons
//! are drawn with, and none of them could be seen until something drew them again.
//!
//! Direct3D does not allow this without contents, so nobody else can mean it. We say that it can
//! change.
use super::{Object, Outcome, method};
use std::ffi::c_void;
use std::mem::transmute;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicPtr, Ordering};

/// The functions of devices that make something, by their places.
type Create = unsafe extern "C" fn(Object, *const c_void, *const c_void, *mut Object) -> Outcome;
const CREATE_BUFFER: usize = 3;
const CREATE_TEXTURE_1D: usize = 4;
const CREATE_TEXTURE_3D: usize = 6;
const CREATE_TEXTURE_3D_1: usize = 55;
static ORIGINALS: [AtomicPtr<c_void>; 56] = [const { AtomicPtr::new(null_mut()) }; 56];

/// Values of `D3D11_USAGE`
const DEFAULT: u32 = 0;
const IMMUTABLE: u32 = 1;

/// What to say about the use of something.
pub fn usage(wanted: u32, has_contents: bool) -> u32 {
    if wanted == IMMUTABLE && !has_contents {
        DEFAULT
    } else {
        wanted
    }
}

/// Our functions, for the places in the list of a device's functions.
///
/// # Safety
///
/// `device` has to be a device of DXMT whose list has nothing of ours in these places yet.
pub unsafe fn stand_ins(device: Object) -> [(usize, *const c_void); 4] {
    let ours = [
        // The number of values that describe it, and which of them says how it is used.
        (CREATE_BUFFER, create::<CREATE_BUFFER, 6, 1> as Create),
        (CREATE_TEXTURE_1D, create::<CREATE_TEXTURE_1D, 8, 4>),
        (CREATE_TEXTURE_3D, create::<CREATE_TEXTURE_3D, 9, 5>),
        (CREATE_TEXTURE_3D_1, create::<CREATE_TEXTURE_3D_1, 10, 5>),
    ];
    ours.map(|(place, function)| {
        // SAFETY: the caller promises it, and all of DXMT's devices know the functions of
        // `ID3D11Device5`.
        let original: *mut c_void = unsafe { method(device, place) };
        ORIGINALS[place].store(original, Ordering::Release);
        (place, function as *const c_void)
    })
}

/// # Safety
///
/// As Direct3D's documentation says.
unsafe extern "C" fn create<const PLACE: usize, const COUNT: usize, const USAGE: usize>(
    device: Object,
    description: *const c_void,
    contents: *const c_void,
    made: *mut Object,
) -> Outcome {
    // SAFETY: the caller promises it. The original is there before this function can be called, has
    // the same type, and does not keep the description.
    unsafe {
        let original = ORIGINALS[PLACE].load(Ordering::Acquire);
        let original = transmute::<*mut c_void, Create>(original);
        let Some(description) = description.cast::<[u32; COUNT]>().as_ref() else {
            return original(device, description, contents, made);
        };
        let mut description = *description;
        description[USAGE] = usage(description[USAGE], !contents.is_null());
        original(device, description.as_ptr().cast(), contents, made)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_what_is_filled_later_can_change() {
        assert_eq!(usage(IMMUTABLE, false), DEFAULT);
        assert_eq!(usage(IMMUTABLE, true), IMMUTABLE);
        for other in [0, 2, 3] {
            assert_eq!([false, true].map(|has| usage(other, has)), [other; 2]);
        }
    }
}
