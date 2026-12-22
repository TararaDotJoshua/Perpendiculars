//! The parts of Core Audio that we use, from the macOS 27 SDK.

use std::ffi::c_void;
use std::mem::offset_of;

pub type Status = i32;
pub type Unit = *mut c_void;
pub type Component = *mut c_void;

pub const PROPERTY_FORMAT: u32 = 8;
pub const PROPERTY_CALLBACK: u32 = 23;
pub const SCOPE_INPUT: u32 = 1;

/// `AudioComponentDescription` of the output that the person chose, whichever that is.
pub const DEFAULT_OUTPUT: Description = Description {
    kind: u32::from_be_bytes(*b"auou"),
    subkind: u32::from_be_bytes(*b"def "),
    manufacturer: u32::from_be_bytes(*b"appl"),
    flags: 0,
    flags_mask: 0,
};

#[repr(C)]
pub struct Description {
    pub kind: u32,
    pub subkind: u32,
    pub manufacturer: u32,
    pub flags: u32,
    pub flags_mask: u32,
}

/// `AudioStreamBasicDescription`
#[repr(C)]
pub struct Format {
    pub rate: f64,
    pub id: u32,
    pub flags: u32,
    pub packet_size: u32,
    pub packet_frames: u32,
    pub frame_size: u32,
    pub channels: u32,
    pub bits: u32,
    pub reserved: u32,
}

pub const FORMAT_PLAIN: u32 = u32::from_be_bytes(*b"lpcm");
pub const FORMAT_FLOAT_PACKED: u32 = 1 | 1 << 3;

pub type Callback = unsafe extern "C" fn(
    context: *mut c_void,
    flags: *mut u32,
    time: *const c_void,
    bus: u32,
    frames: u32,
    data: *mut BufferList,
) -> Status;

/// `AURenderCallbackStruct`
#[repr(C)]
pub struct CallbackAndContext {
    pub callback: Callback,
    pub context: *mut c_void,
}

/// `AudioBufferList` with one buffer, which is what there is when channels take turns.
#[repr(C)]
pub struct BufferList {
    pub count: u32,
    pub first: Buffer,
}

/// `AudioBuffer`
#[repr(C)]
pub struct Buffer {
    pub channels: u32,
    pub size: u32,
    pub data: *mut c_void,
}

const _: () = {
    assert!(size_of::<Format>() == 40);
    assert!(offset_of!(BufferList, first.size) == 12);
    assert!(offset_of!(BufferList, first.data) == 16);
};

/// `mach_timebase_info`: nanoseconds for each of the clock's ticks, as a fraction.
#[repr(C)]
#[derive(Default)]
pub struct Timebase {
    pub nanoseconds: u32,
    pub ticks: u32,
}

unsafe extern "C" {
    pub fn mach_timebase_info(base: *mut Timebase) -> i32;
}

#[link(name = "AudioToolbox", kind = "framework")]
unsafe extern "C" {
    pub fn AudioComponentFindNext(after: Component, wanted: *const Description) -> Component;
    pub fn AudioComponentInstanceNew(component: Component, unit: *mut Unit) -> Status;
    pub fn AudioComponentInstanceDispose(unit: Unit) -> Status;
    pub fn AudioUnitSetProperty(
        unit: Unit,
        property: u32,
        scope: u32,
        element: u32,
        data: *const c_void,
        size: u32,
    ) -> Status;
    pub fn AudioUnitInitialize(unit: Unit) -> Status;
    pub fn AudioUnitUninitialize(unit: Unit) -> Status;
    pub fn AudioOutputUnitStart(unit: Unit) -> Status;
    pub fn AudioOutputUnitStop(unit: Unit) -> Status;
}
