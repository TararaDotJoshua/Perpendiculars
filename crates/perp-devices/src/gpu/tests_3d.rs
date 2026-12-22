//! 3D with a renderer that only writes down what it is asked for.

use super::tests::{Guest, PIXELS};
use super::*;
use std::collections::{HashMap, HashSet};
use std::time::Instant;
use vm_memory::{Bytes, GuestAddress};

const DONE: u32 = 0x1100;
const WINDOW: u64 = 0x4_0000_0000;
const CREATE_BLOB: u32 = 0x10c;
const SCANOUT_BLOB: u32 = 0x10d;
const CREATE_CONTEXT: u32 = 0x200;
const DESTROY_CONTEXT: u32 = 0x201;
const CREATE_TEXTURE: u32 = 0x204;
const SUBMIT: u32 = 0x207;
const MAP: u32 = 0x208;
const UNMAP: u32 = 0x209;

#[derive(Default)]
struct Seen {
    contexts: HashSet<u32>,
    /// Resources, and whether they are blobs.
    resources: HashMap<u32, bool>,
    submitted: Vec<(u32, Vec<u8>)>,
    transfers: Vec<(u32, u32, Transfer)>,
    /// What the guest sees, with the resource.
    mapped: Vec<(u32, u64, u64)>,
    fences: Vec<(Timeline, u32)>,
    resets: usize,
    finished: Option<Finished>,
}

#[derive(Clone, Default)]
struct Notes(Arc<Mutex<Seen>>);

impl Notes {
    fn lock(&self) -> MutexGuard<'_, Seen> {
        self.0.lock().unwrap()
    }

    /// Says that the oldest fence of a timeline is finished.
    fn finish(&self, timeline: Timeline) {
        let mut seen = self.lock();
        let at = seen.fences.iter().position(|fence| fence.0 == timeline);
        let (_, ticket) = seen.fences.remove(at.expect("a fence"));
        seen.finished.as_ref().unwrap()(timeline, ticket);
    }
}

struct Mapped(Notes, u32);
impl Drop for Mapped {
    fn drop(&mut self) {
        self.0.lock().mapped.retain(|mapped| mapped.0 != self.1);
    }
}

struct Fake(Notes);

/// A frame that says where it is from.
struct Still(Plane);

impl Frame for Still {
    fn size(&self) -> (u32, u32) {
        (self.0.width, self.0.height)
    }
    fn read(&self) -> Vec<u32> {
        vec![
            self.0.offset as u32,
            self.0.stride,
            self.0.is_red_first.into(),
        ]
    }
}

impl Renderer for Fake {
    fn capsets(&self) -> Vec<Capset> {
        let set = |id| Capset {
            id,
            version: 1,
            size: 8,
        };
        vec![set(2), set(7)]
    }
    fn capset(&mut self, id: u32, _: u32) -> Result<Vec<u8>, Refused> {
        Ok(vec![id as u8; 8])
    }
    fn create_context(&mut self, id: u32, capset: u32, _: &[u8]) -> Result<(), Refused> {
        if ![2, 7].contains(&capset) {
            return Err(Refused);
        }
        assert!(self.0.lock().contexts.insert(id));
        Ok(())
    }
    fn destroy_context(&mut self, id: u32) {
        assert!(self.0.lock().contexts.remove(&id));
    }
    fn attach(&mut self, context: u32, resource: u32) {
        let seen = self.0.lock();
        assert!(seen.contexts.contains(&context) && seen.resources.contains_key(&resource));
    }
    fn detach(&mut self, context: u32, resource: u32) {
        self.attach(context, resource);
    }
    fn submit(&mut self, context: u32, commands: &[u8]) -> Result<(), Refused> {
        let mut seen = self.0.lock();
        assert!(seen.contexts.contains(&context));
        seen.submitted.push((context, commands.to_vec()));
        Ok(())
    }
    fn create_texture(&mut self, id: u32, _: &Texture) -> Result<(), Refused> {
        assert_eq!(self.0.lock().resources.insert(id, false), None);
        Ok(())
    }
    fn create_blob(&mut self, id: u32, _: &Blob, _: &Backing) -> Result<(), Refused> {
        assert_eq!(self.0.lock().resources.insert(id, true), None);
        Ok(())
    }
    fn destroy_resource(&mut self, id: u32) {
        let mut seen = self.0.lock();
        assert!(seen.resources.remove(&id).is_some());
        assert!(seen.mapped.iter().all(|mapped| mapped.0 != id));
    }
    fn attach_backing(&mut self, id: u32, _: &Backing) -> Result<(), Refused> {
        assert_eq!(self.0.lock().resources.get(&id), Some(&false));
        Ok(())
    }
    fn detach_backing(&mut self, id: u32) {
        assert_eq!(self.0.lock().resources.get(&id), Some(&false));
    }
    fn load(&mut self, id: u32, context: u32, transfer: &Transfer) -> Result<(), Refused> {
        let mut seen = self.0.lock();
        assert!(seen.resources.contains_key(&id));
        seen.transfers.push((id, context, *transfer));
        Ok(())
    }
    fn store(&mut self, id: u32, context: u32, transfer: &Transfer) -> Result<(), Refused> {
        self.load(id, context, transfer)
    }
    /// Every pixel says where it is.
    fn read_texture(
        &mut self,
        id: u32,
        start: [u32; 2],
        size: [u32; 2],
        stride: u32,
        data: &mut [u8],
    ) -> Result<(), Refused> {
        assert_eq!(self.0.lock().resources.get(&id), Some(&false));
        assert!(data.len() as u64 >= u64::from(stride) * u64::from(size[1]));
        for (y, row) in (start[1]..).zip(data.chunks_mut(stride as usize)) {
            for (x, pixel) in (start[0]..).zip(row.chunks_mut(4)) {
                pixel.copy_from_slice(&[x as u8, y as u8, id as u8, 0xff]);
            }
        }
        Ok(())
    }
    /// Every four bytes say where they are.
    fn read_blob(&mut self, id: u32, offset: u64, data: &mut [u8]) -> Result<(), Refused> {
        assert_eq!(self.0.lock().resources.get(&id), Some(&true));
        for (i, pixel) in data.chunks_mut(4).enumerate() {
            let number = (offset / 4) as u32 + i as u32;
            pixel.copy_from_slice(&number.to_le_bytes());
        }
        Ok(())
    }
    /// Only knows how to do it for one size.
    fn capture(&mut self, id: u32, plane: &Plane) -> Result<Arc<dyn Frame>, Refused> {
        assert_eq!(self.0.lock().resources.get(&id), Some(&true));
        if (plane.width, plane.height) != (3, 1) {
            return Err(Refused);
        }
        Ok(Arc::new(Still(*plane)))
    }
    fn map(&mut self, id: u32, address: u64, size: u64) -> Result<Mapping, Refused> {
        let mut seen = self.0.lock();
        assert_eq!(seen.resources.get(&id), Some(&true));
        assert!(address >= WINDOW && address + size <= WINDOW + SHARED_SIZE);
        assert!(size > 0 && (address | size).is_multiple_of(4096));
        for &(other, start, len) in &seen.mapped {
            assert!(other != id && (address >= start + len || start >= address + size));
        }
        seen.mapped.push((id, address, size));
        Ok(Mapping {
            guard: Box::new(Mapped(self.0.clone(), id)),
            caching: 1,
        })
    }
    fn finish(&mut self, timeline: Timeline, ticket: u32) -> Result<(), Refused> {
        self.0.lock().fences.push((timeline, ticket));
        Ok(())
    }
    fn poll(&mut self) -> bool {
        false
    }
    fn reset(&mut self) {
        let mut seen = self.0.lock();
        assert_eq!(seen.mapped, []);
        seen.contexts.clear();
        seen.resources.clear();
        seen.fences.clear();
        seen.resets += 1;
    }
}

fn guest() -> (Guest, Notes) {
    let notes = Notes::default();
    let source: Source = Box::new({
        let notes = notes.clone();
        move |finished| {
            notes.lock().finished = Some(finished);
            Ok(Box::new(Fake(notes)))
        }
    });
    let guest = Guest::with(Some(source));
    guest.driver.device().shared.moved(Some(WINDOW));
    (guest, notes)
}

impl Guest {
    fn ask_in(&mut self, context: u32, kind: u32, fields: &[u32]) -> (u32, Vec<u8>) {
        let request = Self::request(kind, 0, context, 0, fields);
        let answer = self.driver.ask(&request);
        let kind = u32::from_le_bytes(answer[..4].try_into().unwrap());
        (kind, answer[24..].to_vec())
    }

    #[track_caller]
    fn done(&mut self, context: u32, kind: u32, fields: &[u32]) {
        assert_eq!(self.ask_in(context, kind, fields).0, DONE, "{kind:#x}");
    }

    /// Whether an answer arrives within a short time.
    fn has_answer(&mut self, slot: u16) -> bool {
        let start = Instant::now();
        while start.elapsed() < Duration::from_millis(50) {
            if self.driver.answer(slot).is_some() {
                return true;
            }
            std::thread::sleep(Duration::from_micros(100));
        }
        false
    }
}

const FENCE: u32 = 1;
const RING: u32 = 2;

#[test]
fn tells_about_its_commands() {
    let (mut guest, _) = guest();
    let features = guest.driver.device().features();
    assert_eq!(features & 0b11111, 0b11111);
    assert_eq!(guest.driver.get::<4>(0x2000 + 12), [2, 0, 0, 0]);
    let (kind, info) = guest.ask(0x108, &[1, 0]);
    assert_eq!((kind, info.len()), (0x1102, 16));
    assert_eq!(info[..12], [7, 0, 0, 0, 1, 0, 0, 0, 8, 0, 0, 0]);
    assert_eq!(guest.ask(0x108, &[2, 0]).0, 0x1205);
    assert_eq!(guest.ask(0x109, &[7, 1]), (0x1103, vec![7; 8]));
    assert_eq!(guest.ask(0x109, &[7, 2]).0, 0x1205);
    assert_eq!(guest.ask(0x109, &[4, 0]).0, 0x1205);
}

#[test]
fn passes_commands_on() {
    let (mut guest, notes) = guest();
    guest.done(3, CREATE_CONTEXT, &[4, 7, 0x74736574]);
    assert_eq!(guest.ask_in(3, CREATE_CONTEXT, &[0, 7]).0, 0x1204);
    assert_eq!(guest.ask_in(4, CREATE_CONTEXT, &[0, 5]).0, 0x1200);
    guest.done(5, CREATE_CONTEXT, &[0, 0]);
    guest.done(3, SUBMIT, &[8, 0, 11, 12, 13]);
    assert_eq!(guest.ask_in(3, SUBMIT, &[16, 0, 11, 12, 13]).0, 0x1205);
    assert_eq!(guest.ask_in(4, SUBMIT, &[4, 0, 11]).0, 0x1204);
    let commands = vec![11, 0, 0, 0, 12, 0, 0, 0];
    assert_eq!(notes.lock().submitted, [(3, commands)]);

    guest.done(0, CREATE_TEXTURE, &[5, 2, 1, 2, 64, 32, 1, 1, 0, 0, 0, 0]);
    guest.done(3, 0x202, &[5, 0]);
    let fields = [1, 2, 0, 3, 4, 1, 100, 0, 5, 0, 256, 0];
    guest.done(3, 0x205, &fields);
    guest.done(3, 0x206, &fields);
    let transfer = Transfer {
        start: [1, 2, 0],
        size: [3, 4, 1],
        offset: 100,
        level: 0,
        stride: 256,
        layer_stride: 0,
    };
    assert_eq!(notes.lock().transfers, [(5, 3, transfer); 2]);

    let uuids: Vec<_> = [5, 5]
        .map(|id| guest.ask(0x10b, &[id, 0]))
        .into_iter()
        .collect();
    assert_eq!((uuids[0].0, uuids[0].1.len()), (0x1105, 16));
    assert_eq!(uuids[0], uuids[1]);

    guest.done(3, DESTROY_CONTEXT, &[]);
    assert_eq!(guest.ask_in(3, DESTROY_CONTEXT, &[]).0, 0x1204);
    guest.driver.start(0);
    assert!(notes.lock().resources.is_empty());
}

#[test]
fn answers_when_the_drawing_is_finished() {
    let (mut guest, notes) = guest();
    guest.done(3, CREATE_CONTEXT, &[0, 7]);
    let submit = |flags, ring| Guest::request(SUBMIT, flags, 3, ring, &[4, 0, 1]);
    let global = guest.driver.send(&submit(FENCE, 0));
    let first = guest.driver.send(&submit(FENCE | RING, 1));
    let second = guest.driver.send(&submit(FENCE | RING, 1));
    let other = guest.driver.send(&submit(FENCE | RING, 2));
    // A request without a fence does not wait, but one with a fence stays behind the drawing.
    guest.do_all(&[(0x101, &[1, 1, 64, 64])]);
    let after = guest
        .driver
        .send(&Guest::request(0x101, FENCE, 0, 0, &[2, 1, 64, 64]));
    for slot in [global, first, second, other, after] {
        assert!(!guest.has_answer(slot));
    }
    let ring = |ring| Timeline::Ring { context: 3, ring };
    notes.finish(ring(1));
    assert!(guest.has_answer(first));
    assert!(!guest.has_answer(second));
    // A later fence stands for all before it.
    let last = notes.lock().fences.len() - 1;
    notes.lock().fences.swap(0, last);
    notes.finish(Timeline::Global);
    assert!(guest.has_answer(global) && guest.has_answer(after));
    assert!(!guest.has_answer(second));
    // Nothing can finish in a context that is gone.
    guest.done(3, DESTROY_CONTEXT, &[]);
    assert!(guest.has_answer(second) && guest.has_answer(other));
    // Without drawing there is nothing to wait for.
    let answer = guest
        .driver
        .ask(&Guest::request(0x102, FENCE, 0, 0, &[2, 0]));
    assert_eq!(answer[..8], [0, 0x11, 0, 0, 1, 0, 0, 0]);
}

#[test]
fn a_reset_ends_all_waiting() {
    let (mut guest, notes) = guest();
    guest.done(3, CREATE_CONTEXT, &[0, 7]);
    let submit = Guest::request(SUBMIT, FENCE, 3, 0, &[4, 0, 1]);
    guest.driver.send(&submit);
    while notes.lock().fences.is_empty() {
        std::thread::yield_now();
    }
    let (timeline, ticket) = notes.lock().fences[0];
    guest.driver.start(FEATURE_VIRGL);
    // Too late, and for a request that is gone.
    notes.lock().finished.as_ref().unwrap()(timeline, ticket);
    guest.done(3, CREATE_CONTEXT, &[0, 7]);
    let slot = guest.driver.send(&submit);
    assert!(!guest.has_answer(slot));
    notes.finish(Timeline::Global);
    assert!(guest.has_answer(slot));
}

fn blob(id: u32, memory: u32, size: u32) -> [u32; 8] {
    [id, memory, 1, 0, 0, 0, size, 0]
}

#[test]
fn shows_memory_to_the_guest() {
    let (mut guest, notes) = guest();
    assert_eq!(guest.ask_in(3, CREATE_BLOB, &blob(1, 2, 4096)).0, 0x1204);
    guest.done(3, CREATE_CONTEXT, &[0, 7]);
    guest.done(3, CREATE_BLOB, &blob(1, 2, 0x2001));
    guest.done(3, CREATE_BLOB, &blob(2, 2, 0x1000));
    assert_eq!(guest.ask_in(3, CREATE_BLOB, &blob(1, 2, 4096)).0, 0x1203);
    assert_eq!(guest.ask_in(3, CREATE_BLOB, &blob(4, 4, 4096)).0, 0x1205);
    assert_eq!(guest.ask_in(3, CREATE_BLOB, &blob(4, 2, 0)).0, 0x1205);
    let half = (SHARED_SIZE / 2) as u32;
    let (kind, info) = guest.ask(MAP, &[1, 0, half, 0]);
    assert_eq!((kind, info), (0x1106, vec![1, 0, 0, 0, 0, 0, 0, 0]));
    let start = WINDOW + u64::from(half);
    assert_eq!(notes.lock().mapped, [(1, start, 0x3000)]);
    for (id, offset, high) in [
        (1, 0x8000, 0),          // already there
        (2, half + 0x2000, 0),   // on top of the other
        (2, half + 1, 0),        // not a page
        (2, 0, 1),               // behind the window
        (2, u32::MAX, u32::MAX), // beyond everything
        (2, 0xffff_f000, u32::MAX),
    ] {
        assert_eq!(guest.ask(MAP, &[id, 0, offset, high]).0, 0x1205);
    }
    assert_eq!(guest.ask(MAP, &[2, 0, 0xffff_f000, 0]).0, 0x1106);
    assert_eq!(guest.ask(MAP, &[7, 0, 0, 0]).0, 0x1203);
    guest.done(0, UNMAP, &[1, 0]);
    assert_eq!(notes.lock().mapped.len(), 1);
    guest.done(0, 0x102, &[2, 0]);
    assert_eq!(notes.lock().mapped, []);
    // Nothing stays where the window was.
    assert_eq!(guest.ask(MAP, &[1, 0, 0, 0]).0, 0x1106);
    guest.driver.device().shared.moved(None);
    assert_eq!(guest.ask(MAP, &[1, 0, 0, 0]).0, 0x1200);
    assert_eq!(notes.lock().mapped, []);
    guest.driver.device().shared.moved(Some(WINDOW));
    assert_eq!(guest.ask(MAP, &[1, 0, 0, 0]).0, 0x1106);
    guest.driver.start(0);
    assert_eq!(notes.lock().mapped, []);
}

#[test]
fn shows_what_the_renderer_drew() {
    let (mut guest, _) = guest();
    guest.done(0, CREATE_TEXTURE, &[5, 2, 1, 2, 8, 8, 1, 1, 0, 0, 0, 0]);
    guest.done(0, 0x103, &[2, 3, 2, 2, 0, 5]);
    guest.done(0, 0x104, &[3, 0, 5, 8, 5, 0]);
    // Only the right half changed.
    assert_eq!(
        guest.picture().unwrap().pixels,
        [0, 0x05_0303, 0, 0x05_0403]
    );
    // Another picture replaces it without a gap.
    guest.done(0, CREATE_TEXTURE, &[6, 2, 1, 2, 8, 8, 1, 1, 0, 0, 0, 0]);
    guest.done(0, 0x102, &[5, 0]);
    assert!(guest.picture().is_some());
    guest.done(0, 0x103, &[0, 0, 1, 1, 0, 6]);
    guest.done(0, 0x104, &[0, 0, 8, 8, 6, 0]);
    assert_eq!(guest.picture().unwrap().pixels, [0x06_0000]);

    guest.done(3, CREATE_CONTEXT, &[0, 7]);
    guest.done(3, CREATE_BLOB, &blob(7, 2, 4096));
    let layout = |size: [u32; 2], format, stride, offset| {
        let area = [0, 0, size[0], size[1], 0, 7];
        let layout = [
            size[0], size[1], format, 0, stride, 0, 0, 0, offset, 0, 0, 0,
        ];
        [&area[..], &layout].concat()
    };
    guest.done(0, SCANOUT_BLOB, &layout([2, 2], 1, 64, 32));
    guest.done(0, 0x104, &[0, 0, 2, 2, 7, 0]);
    assert_eq!(guest.picture().unwrap().pixels, [8, 9, 24, 25]);
    for bad in [
        layout([2, 2], 99, 64, 32),
        layout([2, 2], 1, 4, 32),
        layout([2, 64], 1, 64, 32),
        layout([2, 2], 1, u32::MAX, u32::MAX),
        layout([0, 0], 1, 64, 0),
        layout([1 << 30, 1], 1, 0, 0),
    ] {
        assert_eq!(guest.ask(SCANOUT_BLOB, &bad).0, 0x1205);
    }
    // Pictures of this size stay with the renderer, even if only a part changed.
    let mut wide = layout([8, 4], 67, 64, 32);
    wide[..4].copy_from_slice(&[1, 2, 3, 1]);
    guest.done(0, SCANOUT_BLOB, &wide);
    guest.done(0, 0x104, &[1, 2, 1, 1, 7, 0]);
    let mut look = Look::default();
    assert!(guest.display.look(&mut look));
    assert_eq!((look.size(), look.frame.is_some()), ((3, 1), true));
    assert_eq!(guest.picture().unwrap().pixels, [32 + 2 * 64 + 4, 64, 1]);
    // The guest's own memory needs no renderer.
    let pixels = [1u8, 0, 0, 0, 2, 0, 0, 0];
    let place = GuestAddress(PIXELS.into());
    guest.driver.memory.write_slice(&pixels, place).unwrap();
    guest.done(
        0,
        CREATE_BLOB,
        &[8, 1, 1, 1, 0, 0, 4096, 0, PIXELS, 0, 4096, 0],
    );
    let mut own = layout([2, 1], 1, 8, 0);
    own[5] = 8;
    guest.done(0, SCANOUT_BLOB, &own);
    guest.done(0, 0x104, &[0, 0, 2, 1, 8, 0]);
    assert_eq!(guest.picture().unwrap().pixels, [1, 2]);
}

#[test]
fn a_renderer_that_does_not_start_is_an_error() {
    let memory = GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 1 << 20)]).unwrap();
    let source: Source = Box::new(|_| Err("no".into()));
    let result = Gpu::new(
        Arc::new(memory),
        Mode::plain(1280, 800),
        USUAL_RATE,
        Some(source),
    );
    assert_eq!(result.err().unwrap().to_string(), "no");
}

#[test]
fn survives_nonsense() {
    let (mut guest, notes) = guest();
    let mut seed = 9u64;
    let mut random = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    const KINDS: [u32; 23] = [
        0x101, 0x102, 0x103, 0x104, 0x105, 0x106, 0x107, 0x108, 0x109, 0x10b, 0x10c, 0x10c, 0x10d,
        0x200, 0x201, 0x202, 0x203, 0x204, 0x205, 0x206, 0x207, 0x208, 0x209,
    ];
    for round in 0..8_000 {
        let kind = KINDS[random() as usize % KINDS.len()];
        let len = random() as usize % 20;
        let fields: Vec<_> = (0..len)
            .map(|_| match random() % 16 {
                0 => random() as u32,
                1 => PIXELS,
                2 | 3 => (random() as u32 % 8) << 12,
                4 => 7,
                _ => random() as u32 % 6,
            })
            .collect();
        let context = random() as u32 % 4;
        guest.ask_in(context, kind, &fields);
        if round % 1000 == 999 {
            guest.driver.start(0);
        }
    }
    assert!(notes.lock().resets >= 8);
}
