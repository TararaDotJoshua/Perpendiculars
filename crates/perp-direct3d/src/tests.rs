//! These use the Mac's graphics card. Without DXMT in `target/graphics`, there is nothing to test.
use super::*;

/// `IDXGIResource`
const SHARED_RESOURCE: Id = Id(
    0x035f_3ab4,
    0x482e,
    0x4e50,
    [0xb4, 0x1f, 0x8a, 0x7f, 0x8b, 0xd8, 0x96, 0x0b],
);
const QUERY_INTERFACE: usize = 0;
const GET_SHARED_HANDLE: usize = 8;

type QueryInterface = unsafe extern "C" fn(Object, *const Id, *mut Object) -> Outcome;
type GetSharedHandle = unsafe extern "C" fn(Object, *mut *const SharedPicture) -> Outcome;

fn device() -> Option<Object> {
    library()?;
    let (mut device, hardware, version) = (null_mut(), 1, 7);
    // SAFETY: as Direct3D's documentation says.
    let outcome = unsafe {
        D3D11CreateDevice(
            null_mut(),
            hardware,
            null_mut(),
            0,
            std::ptr::null(),
            0,
            version,
            &mut device,
            null_mut(),
            null_mut(),
        )
    };
    assert!(outcome >= 0, "{outcome:x}");
    Some(device)
}

fn picture(format: u32, size: [u32; 2]) -> Description {
    Description {
        size,
        levels: 1,
        layers: 1,
        format,
        samples: [1, 0],
        usage: 0,
        // To draw into, and to draw with.
        bind: 0x28,
        processor_access: 0,
        more: PLAINLY_SHARED,
    }
}

/// # Safety
///
/// `texture` has to be a shared texture. The result is valid as long as it.
unsafe fn handle<'a>(texture: Object) -> &'a SharedPicture {
    // SAFETY: as Direct3D's documentation says.
    unsafe {
        let (mut resource, mut shared) = (null_mut(), std::ptr::null());
        let query: QueryInterface = method(texture, QUERY_INTERFACE);
        assert!(query(texture, &SHARED_RESOURCE, &mut resource) >= 0);
        let get: GetSharedHandle = method(resource, GET_SHARED_HANDLE);
        assert!(get(resource, &mut shared) >= 0);
        method::<Release>(resource, RELEASE)(resource);
        &*shared
    }
}

/// # Safety
///
/// As Direct3D's documentation says.
unsafe fn create(device: Object, wanted: &Description, contents: *const c_void) -> Object {
    type Create =
        unsafe extern "C" fn(Object, *const Description, *const c_void, *mut Object) -> Outcome;
    let mut texture = null_mut();
    // SAFETY: the caller promises it.
    let outcome = unsafe {
        method::<Create>(device, DEVICE_CREATE_TEXTURE_2D)(device, wanted, contents, &mut texture)
    };
    assert!(outcome >= 0, "format {}: {outcome:x}", wanted.format);
    texture
}

/// Makes a picture, draws into it like another program, lets the first program work, and says what
/// is in the picture before and after that.
fn draw(device: Object, wanted: &Description, contents: *const c_void) -> [Vec<u8>; 2] {
    // SAFETY: as Direct3D's documentation says. The memory is as large as the picture says.
    unsafe {
        let texture = create(device, wanted, contents);
        let shared = handle(texture);
        assert_eq!(shared.description.first.size, wanted.size);
        assert_eq!(shared.description.first.format, wanted.format);
        assert_eq!(shared.description.first.bind, wanted.bind);

        let length = shared.bytes as usize;
        let access = libc::PROT_READ | libc::PROT_WRITE;
        let memory = libc::mmap(null_mut(), length, access, libc::MAP_SHARED, shared.file, 0);
        assert_ne!(memory, libc::MAP_FAILED);
        let memory = std::slice::from_raw_parts_mut(memory.cast::<u8>(), length);
        let before = memory.to_vec();
        memory.fill(0xb3);
        finish(device);
        let after = memory.to_vec();

        libc::munmap(memory.as_mut_ptr().cast(), length);
        method::<Release>(texture, RELEASE)(texture);
        [before, after]
    }
}

#[test]
fn what_others_draw_into_a_new_picture_stays() {
    let Some(device) = device() else { return };
    for format in [10, 24, 28, 29, 49, 61, 65, 87, 88, 91] {
        for size in [[1, 1], [37, 5], [1024, 1024]] {
            let [before, after] = draw(device, &picture(format, size), std::ptr::null());
            assert!(before.iter().all(|&byte| byte == 0), "format {format}");
            assert!(after.iter().all(|&byte| byte == 0xb3), "format {format}");
        }
    }
}

#[test]
fn a_picture_with_contents_has_them_from_the_start() {
    /// `D3D11_SUBRESOURCE_DATA`
    #[repr(C)]
    struct Contents {
        start: *const u8,
        pitch: [u32; 2],
    }
    let Some(device) = device() else { return };
    let pixels = [0x5a; 64 * 64 * 4];
    let contents = Contents {
        start: pixels.as_ptr(),
        pitch: [64 * 4, 0],
    };
    let [before, after] = draw(device, &picture(87, [64, 64]), (&raw const contents).cast());
    assert_eq!(before, pixels);
    assert!(after.iter().all(|&byte| byte == 0xb3));
}

#[test]
fn only_simple_pictures_are_opened() {
    let Some(device) = device() else { return };
    let mut texture = null_mut();
    let mut opens = |change: fn(&mut Description)| {
        let mut first = picture(87, [16, 16]);
        change(&mut first);
        // SAFETY: the device is one of DXMT.
        unsafe { open_empty(device, &Description1 { first, layout: 0 }, &mut texture) }
    };
    assert!(opens(|_| ()));
    assert!(!opens(|picture| picture.levels = 0));
    assert!(!opens(|picture| picture.layers = 2));
    assert!(!opens(|picture| picture.samples = [4, 0]));
    assert!(!opens(|picture| picture.more = 0x100));
    assert!(!opens(|picture| picture.size = [0, 16]));
    assert!(!opens(|picture| picture.size = [16, 20000]));
    // A compressed one.
    assert!(!opens(|picture| picture.format = 71));
}

/// One device draws into a picture and takes long for it. Another one takes a copy at once.
#[test]
fn another_device_gets_what_was_drawn_before() {
    type CreateView = unsafe extern "C" fn(Object, Object, *const c_void, *mut Object) -> Outcome;
    type Clear = unsafe extern "C" fn(Object, Object, *const [f32; 4]);
    type Copy = unsafe extern "C" fn(Object, Object, Object);
    type Update = unsafe extern "C" fn(Object, Object, u32, *const c_void, *const c_void, u32, u32);
    type Flush = unsafe extern "C" fn(Object);
    type FlushAnd = unsafe extern "C" fn(Object, u32, Object);
    type Map = unsafe extern "C" fn(Object, Object, u32, u32, u32, *mut Mapped) -> Outcome;
    type Unmap = unsafe extern "C" fn(Object, Object, u32);
    /// `D3D11_MAPPED_SUBRESOURCE`
    #[repr(C)]
    struct Mapped {
        start: *const u8,
        pitch: [u32; 2],
    }
    const CREATE_TARGET: usize = 9;

    let (Some(one), Some(two)) = (device(), device()) else {
        return;
    };
    // SAFETY: as Direct3D's documentation says. All of these objects exist until the end.
    unsafe {
        let [draws, copies] = [one, two].map(|device| {
            let mut context = null_mut();
            method::<GetContext>(device, DEVICE_GET_CONTEXT)(device, &mut context);
            context
        });
        let nothing = std::ptr::null();
        let texture = create(one, &picture(87, [64, 64]), nothing);
        let mut target = null_mut();
        let made = method::<CreateView>(one, CREATE_TARGET)(one, texture, nothing, &mut target);
        assert!(made >= 0);
        let mut opened = null_mut();
        let shared = (&raw const *handle(texture)).cast();
        let open: Open = method(two, DEVICE_OPEN_SHARED);
        assert!(open(two, shared, &TEXTURE_2D_1, &mut opened) >= 0);
        let mut readable = picture(87, [64, 64]);
        (readable.usage, readable.bind) = (3, 0);
        (readable.processor_access, readable.more) = (0x2_0000, 0);
        let readable = create(two, &readable, nothing);
        let mut large = picture(87, [4096, 4096]);
        large.more = 0;
        let large = [(); 2].map(|()| create(one, &large, nothing));

        let mut private = picture(87, [64, 64]);
        private.more = 0;
        let private = create(two, &private, nothing);
        let mut private_target = null_mut();
        let make: CreateView = method(two, CREATE_TARGET);
        assert!(make(two, private, nothing, &mut private_target) >= 0);
        let pixels = [0_u8; 64 * 64 * 4];

        let copy: Copy = method(draws, 47);
        for turn in 0..6_u8 {
            for _ in 0..40 {
                copy(draws, large[0], large[1]);
                copy(draws, large[1], large[0]);
            }
            let shade = f32::from(turn % 2 * 255) / 255.0;
            method::<Clear>(draws, 50)(draws, target, &[shade; 4]);
            if turn < 3 {
                method::<Flush>(draws, 111)(draws);
            } else {
                method::<FlushAnd>(draws, 144)(draws, 0, null_mut());
            }

            // DXMT gives the copy to the graphics card because of what comes after it.
            let early = turn % 3 != 0;
            copy(copies, readable, opened);
            if early {
                let change: Update = method(copies, 48);
                for picture in [private, readable, private] {
                    if picture == readable {
                        method::<Clear>(copies, 50)(copies, private_target, &[0.5; 4]);
                    } else {
                        change(
                            copies,
                            picture,
                            0,
                            nothing,
                            pixels.as_ptr().cast(),
                            64 * 4,
                            0,
                        );
                    }
                }
                sleep(Duration::from_millis(10));
            }
            method::<Flush>(copies, 111)(copies);
            let mut mapped = Mapped {
                start: std::ptr::null(),
                pitch: [0; 2],
            };
            let read = 1;
            let map: Map = method(copies, 14);
            assert!(map(copies, readable, 0, read, 0, &mut mapped) >= 0);
            let row = std::slice::from_raw_parts(mapped.start, 64 * 4);
            assert!(
                row.iter().all(|&byte| byte == turn % 2 * 255),
                "{turn}: {row:?}"
            );
            method::<Unmap>(copies, 15)(copies, readable, 0);
        }

        assert_eq!([texture, target, opened].map(order::is_known), [true; 3]);
        for object in [target, texture, opened] {
            assert_eq!(method::<Release>(object, RELEASE)(object), 0);
        }
        finish(one);
        finish(two);
        // DXMT lets go of them soon after the graphics card has done the work.
        let start = Instant::now();
        while [texture, target, opened].into_iter().any(order::is_known) {
            assert!(start.elapsed() < Duration::from_secs(5));
            finish(one);
            finish(two);
        }
    }
}

/// Something large is made as if it never changes, then filled, and used at once.
#[test]
fn what_is_filled_later_is_used_after_that() {
    type Create =
        unsafe extern "C" fn(Object, *const [u32; 6], *const c_void, *mut Object) -> Outcome;
    type Update = unsafe extern "C" fn(Object, Object, u32, *const c_void, *const c_void, u32, u32);
    type CopyPart =
        unsafe extern "C" fn(Object, Object, u32, u32, u32, u32, Object, u32, *const [u32; 6]);
    type Map = unsafe extern "C" fn(Object, Object, u32, u32, u32, *mut Mapped) -> Outcome;
    type Unmap = unsafe extern "C" fn(Object, Object, u32);
    /// `D3D11_MAPPED_SUBRESOURCE`
    #[repr(C)]
    struct Mapped {
        start: *const u8,
        pitch: [u32; 2],
    }
    const SIDE: u32 = 4096;
    const PART: u32 = 64;
    const IMMUTABLE: u32 = 1;
    const STAGING: u32 = 3;
    const READ: u32 = 0x2_0000;

    let Some(device) = device() else { return };
    // SAFETY: as Direct3D's documentation says. The contents are as large as what they are for.
    unsafe {
        let mut context = null_mut();
        method::<GetContext>(device, DEVICE_GET_CONTEXT)(device, &mut context);
        let nothing = std::ptr::null();

        let make_picture = |side, usage, bind, access| {
            let mut wanted = picture(87, [side, side]);
            (wanted.usage, wanted.bind, wanted.more) = (usage, bind, 0);
            wanted.processor_access = access;
            create(device, &wanted, nothing)
        };
        let make_buffer = |size, usage, bind, access| {
            let mut buffer = null_mut();
            let make: Create = method(device, 3);
            let wanted = [size, usage, bind, access, 0, 0];
            assert!(make(device, &wanted, nothing, &mut buffer) >= 0);
            buffer
        };
        let size = SIDE * SIDE * 4;
        let [from, to] = [SIDE - PART, SIDE];
        let kinds = [
            (
                &(|| make_picture(SIDE, IMMUTABLE, 8, 0)) as &dyn Fn() -> Object,
                make_picture(PART, STAGING, 0, READ),
                [from, from, 0, to, to, 1],
            ),
            (
                &|| make_buffer(size, IMMUTABLE, 1, 0),
                make_buffer(PART * 4, STAGING, 0, READ),
                [size - PART * 4, 0, 0, size, 1, 1],
            ),
        ];
        for turn in 1..=8_u8 {
            let contents = vec![turn; size as usize];
            for (make, readable, part) in &kinds {
                let made = make();
                let start = contents.as_ptr().cast();
                let update: Update = method(context, 48);
                if part[1] == 0 {
                    // A buffer in pieces, for one piece goes in without the graphics card.
                    for piece in [[0, 0, 0, size / 2, 1, 1], [size / 2, 0, 0, size, 1, 1]] {
                        update(context, made, 0, (&raw const piece).cast(), start, 0, 0);
                    }
                } else {
                    update(context, made, 0, nothing, start, SIDE * 4, 0);
                }
                let copy: CopyPart = method(context, 46);
                copy(context, *readable, 0, 0, 0, 0, made, 0, part);
                method::<Release>(made, RELEASE)(made);

                let mut mapped = Mapped {
                    start: std::ptr::null(),
                    pitch: [0; 2],
                };
                let map: Map = method(context, 14);
                assert!(map(context, *readable, 0, 1, 0, &mut mapped) >= 0);
                let row = std::slice::from_raw_parts(mapped.start, PART as usize * 4);
                assert!(row.iter().all(|&byte| byte == turn), "{turn}: {row:?}");
                method::<Unmap>(context, 15)(context, *readable, 0);
            }
        }
    }
}
