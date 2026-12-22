use super::*;
use crate::ramfb::Picture;
use crate::virtio::tests::{Driver, RAM};
use vm_memory::{Bytes, GuestAddress};

fn request(kind: u32, fields: &[u32]) -> Vec<u8> {
    let header = [kind, 0, 0, 0, 0, 0];
    let numbers = header.iter().chain(fields);
    numbers.flat_map(|number| number.to_le_bytes()).collect()
}

pub struct Guest {
    pub driver: Driver<Gpu>,
    pub display: Arc<Display>,
}

impl Guest {
    fn new() -> Self {
        Self::with(None)
    }

    pub fn with(source: Option<Source>) -> Self {
        // The device only gets to know its memory when it is made, so make that first.
        let memory = GuestMemoryMmap::from_ranges(&[(GuestAddress(0), RAM)]).unwrap();
        let memory = Arc::new(memory);
        let gpu = Gpu::new(memory.clone(), Mode::plain(1280, 800), USUAL_RATE, source).unwrap();
        let display = gpu.display().clone();
        let mut driver = Driver::with_memory(gpu, memory);
        let features = driver.device().features();
        driver.start(features);
        Self { driver, display }
    }

    /// A request with a context, and with a fence if there are flags.
    pub fn request(kind: u32, flags: u32, context: u32, ring: u8, fields: &[u32]) -> Vec<u8> {
        let mut bytes = request(kind, fields);
        bytes[4..8].copy_from_slice(&flags.to_le_bytes());
        bytes[16..20].copy_from_slice(&context.to_le_bytes());
        bytes[20] = ring;
        bytes
    }

    pub fn ask(&mut self, kind: u32, fields: &[u32]) -> (u32, Vec<u8>) {
        let answer = self.driver.ask(&request(kind, fields));
        let kind = u32::from_le_bytes(answer[..4].try_into().unwrap());
        (kind, answer[24..].to_vec())
    }

    pub fn do_all(&mut self, requests: &[(u32, &[u32])]) {
        for (kind, fields) in requests {
            assert_eq!(self.ask(*kind, fields).0, 0x1100, "{kind:#x} {fields:?}");
        }
    }

    pub fn picture(&self) -> Option<Picture> {
        let mut picture = Picture::default();
        self.display.copy_to(&mut picture).then_some(picture)
    }
}

pub const PIXELS: u32 = 0x100_0000;

#[test]
fn describes_the_screen() {
    let mut guest = Guest::new();
    let (kind, info) = guest.ask(0x100, &[]);
    assert_eq!((kind, info.len()), (0x1101, 384));
    let numbers: Vec<_> = info
        .as_chunks()
        .0
        .iter()
        .map(|n| u32::from_le_bytes(*n))
        .collect();
    assert_eq!(numbers[..6], [0, 0, 1280, 800, 1, 0]);
    assert!(numbers[6..].iter().all(|&number| number == 0));
    let (kind, edid) = guest.ask(0x10a, &[0, 0]);
    assert_eq!((kind, edid.len()), (0x1104, 8 + 1024));
    assert_eq!(
        edid[8..136],
        edid::build(Mode::plain(1280, 800), USUAL_RATE)
    );
    assert_eq!(guest.ask(0x10a, &[1, 0]).0, 0x1202);
}

#[test]
fn shows_a_picture() {
    let mut guest = Guest::new();
    assert_eq!(guest.picture(), None);
    // 4 by 3 pixels in two pieces, of which 2 by 2 are on the screen.
    let pixels: Vec<u8> = (1..=12u32)
        .flat_map(|n| (n | 0xff00_0000).to_le_bytes())
        .collect();
    let (first, second) = pixels.split_at(20);
    let places = [PIXELS, PIXELS + 0x5000];
    for (place, bytes) in places.iter().zip([first, second]) {
        guest
            .driver
            .memory
            .write_slice(bytes, GuestAddress(u64::from(*place)))
            .unwrap();
    }
    guest.do_all(&[
        (0x101, &[5, 2, 4, 3]),
        (0x106, &[5, 2, places[0], 0, 20, 0, places[1], 0, 28, 0]),
        (0x103, &[1, 1, 2, 2, 0, 5]),
        (0x105, &[0, 0, 4, 3, 0, 0, 5, 0]),
    ]);
    assert_eq!(
        guest.picture().unwrap().pixels,
        [0; 4],
        "nothing until it is flushed"
    );
    guest.do_all(&[(0x104, &[0, 0, 4, 3, 5, 0])]);
    let picture = guest.picture().unwrap();
    assert_eq!((picture.width, picture.height), (2, 2));
    assert_eq!(picture.pixels, [6, 7, 10, 11]);
    // Only one pixel changes.
    let changed = GuestAddress(u64::from(places[1]) + 4 * 5);
    guest
        .driver
        .memory
        .write_slice(&99u32.to_le_bytes(), changed)
        .unwrap();
    guest.do_all(&[
        (0x105, &[2, 2, 1, 1, 40, 0, 5, 0]),
        (0x104, &[2, 2, 1, 1, 5, 0]),
    ]);
    assert_eq!(guest.picture().unwrap().pixels, [6, 7, 10, 99]);
    // A pointer that is one white pixel, from the same buffer in another order of colours.
    guest.do_all(&[
        (0x101, &[6, 1, 1, 1]),
        (0x106, &[6, 1, PIXELS + 0x9000, 0, 4, 0]),
    ]);
    guest
        .driver
        .memory
        .write_slice(&[0xff; 4], GuestAddress(u64::from(PIXELS) + 0x9000))
        .unwrap();
    guest.do_all(&[
        (0x105, &[0, 0, 1, 1, 0, 0, 6, 0]),
        (0x300, &[0, 1, 0, 0, 6, 0, 0, 0]),
    ]);
    assert_eq!(guest.picture().unwrap().pixels, [6, 0xff_ffff, 10, 99]);
    guest.do_all(&[(0x301, &[0, 0, 1, 0, 6, 0, 0, 0])]);
    assert_eq!(guest.picture().unwrap().pixels, [6, 7, 0xff_ffff, 99]);
    guest.do_all(&[(0x102, &[5, 0])]);
    assert_eq!(guest.picture(), None);
}

#[test]
fn hears_of_requests_that_it_asked_to_hear_of() {
    let mut guest = Guest::new();
    guest
        .driver
        .start(FEATURE_EDID | crate::virtio::RING_EVENT_INDEX);
    for _ in 0..1000 {
        assert_eq!(guest.ask(0x100, &[]).0, 0x1101);
    }
}

#[test]
fn returns_fences() {
    let mut guest = Guest::new();
    let mut with_fence = request(0x100, &[]);
    with_fence[4] = 1;
    with_fence[8..16].copy_from_slice(&77u64.to_le_bytes());
    let answer = guest.driver.ask(&with_fence);
    assert_eq!(answer[4], 1);
    assert_eq!(answer[8..16], 77u64.to_le_bytes());
}

#[test]
fn a_new_size_is_announced() {
    let mut guest = Guest::new();
    const CONFIG: u64 = 0x2000;
    assert_eq!(guest.driver.get::<4>(CONFIG), [0; 4]);
    assert_eq!(guest.driver.get::<4>(CONFIG + 8), [1, 0, 0, 0]);
    guest.driver.device().resize(Mode::plain(1603, 900));
    while guest.driver.get::<4>(CONFIG) == [0; 4] {
        std::thread::yield_now();
    }
    guest.driver.set(CONFIG + 4, [1, 0, 0, 0]);
    assert_eq!(guest.driver.get::<4>(CONFIG), [0; 4]);
    let (_, info) = guest.ask(0x100, &[]);
    assert_eq!(info[8..12], 1600u32.to_le_bytes());
}

#[test]
fn a_reset_forgets_everything() {
    let mut guest = Guest::new();
    guest.do_all(&[(0x101, &[1, 1, 64, 64]), (0x103, &[0, 0, 64, 64, 0, 1])]);
    assert!(guest.picture().is_some());
    guest.driver.start(0);
    assert_eq!(guest.picture(), None);
    guest.do_all(&[(0x101, &[1, 1, 64, 64])]);
}

#[test]
fn refuses_what_makes_no_sense() {
    let mut guest = Guest::new();
    guest.do_all(&[(0x101, &[1, 1, 64, 64])]);
    for (kind, fields) in [
        (0x101, vec![1, 1, 64, 64]),
        (0x101, vec![0, 1, 64, 64]),
        (0x101, vec![2, 9, 64, 64]),
        (0x101, vec![2, 1, 0, 64]),
        (0x101, vec![2, 1, u32::MAX, u32::MAX]),
        (0x101, vec![2]),
        (0x102, vec![9, 0]),
        (0x103, vec![0, 0, 65, 64, 0, 1]),
        (0x103, vec![0, 0, 64, 64, 3, 1]),
        (0x104, vec![u32::MAX, 0, 2, 1, 1, 0]),
        (0x105, vec![0, 0, 64, 64, 0, 0, 1, 0]),
        (0x106, vec![1, u32::MAX, 0, 0]),
        (0x207, vec![]),
        (0x300, vec![0, 0, 0, 0, 9, 0, 0, 0]),
    ] {
        let (answer, body) = guest.ask(kind, &fields);
        assert!(answer >= 0x1200 && body.is_empty(), "{kind:#x} {fields:?}");
    }
    assert_eq!(guest.driver.ask(&[1, 2, 3])[..4], 0x1200u32.to_le_bytes());
    // More than all resources may take together: 8192 by 8192 pixels are 256 MiB.
    let answers: Vec<_> = (10..15)
        .map(|id| guest.ask(0x101, &[id, 1, 8192, 8192]).0)
        .collect();
    assert_eq!(answers, [0x1100, 0x1100, 0x1100, 0x1201, 0x1201]);
}

#[test]
fn survives_nonsense() {
    let mut guest = Guest::new();
    let mut seed = 3u64;
    let mut random = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    const KINDS: [u32; 11] = [
        0x100, 0x101, 0x102, 0x103, 0x104, 0x105, 0x106, 0x107, 0x10a, 0x300, 0x301,
    ];
    for _ in 0..5_000 {
        let kind = KINDS[random() as usize % KINDS.len()];
        let len = random() as usize % 14;
        let fields: Vec<_> = (0..len)
            .map(|_| match random() % 8 {
                0 => random() as u32,
                1 => PIXELS,
                _ => random() as u32 % 6,
            })
            .collect();
        guest.ask(kind, &fields);
    }
    guest.driver.start(0);
    assert_eq!(guest.ask(0x100, &[]).0, 0x1101);
}
