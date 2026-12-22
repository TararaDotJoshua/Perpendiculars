//! Has graphics work wait for other work that draws into the same shared picture.
//!
//! Many Windows programs use two devices: one draws icons and texts into shared pictures, and the
//! other puts the window together from them. The desktop then takes the pictures of all programs. On
//! a PC, the graphics card does all of this in the order in which it was handed over. Here every
//! device of every program has its own queue to the Mac's graphics card, and the Windows driver
//! leaves it to chance which of them is first. If the pictures came too late, windows had empty
//! places and old texts, and kept them until something there was drawn again.
//!
//! So each shared picture has a page of memory behind it that counts the work that draws into it.
//! Before a device uses the picture, this waits until the work of others that was handed over
//! earlier is done. It looks at each use and not only when the device hands over its work, because
//! DXMT gives parts of it to the graphics card before that.

use super::{Id, Object, Outcome, Release, find, method, replace};
use std::collections::{BTreeMap, HashMap};
use std::ffi::{c_int, c_void};
use std::ptr::{NonNull, null_mut};
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError, RwLock};
use std::time::{Duration, Instant};

/// Of the memory of Apple's processors.
pub const PAGE: u64 = 16384;

/// The page behind a shared picture, which is the same in all processes. Nothing in it can be relied
/// on: a process may have crashed in the middle.
#[repr(C)]
struct Notes {
    magic: AtomicU32,
    /// The process that drew last.
    drawer: AtomicU32,
    /// How often work that draws into this picture was handed over, and how often it was done. Both
    /// start again at 0 after the largest number.
    begun: AtomicU32,
    done: AtomicU32,
}
const MAGIC: u32 = u32::from_le_bytes(*b"PERP");

/// What one device knows about a shared picture.
struct Picture {
    notes: NonNull<Notes>,
    /// The part that is from this device. The graphics card does that in order by itself.
    begun: AtomicU32,
    done: AtomicU32,
    /// How much work of others did not get done in time. Its process may be gone.
    lost: AtomicU32,
}

// SAFETY: the page stays where it is, and everything in it is atomic.
unsafe impl Send for Picture {}
// SAFETY: as above.
unsafe impl Sync for Picture {}

impl Drop for Picture {
    fn drop(&mut self) {
        // SAFETY: `open` has mapped it, and nobody else has the address.
        unsafe { libc::munmap(self.notes.as_ptr().cast(), PAGE as usize) };
    }
}

impl Picture {
    /// Takes the page at the end of `file`, if this is a file from [`super::memory`].
    fn open(file: c_int, is_new: bool) -> Option<Self> {
        // SAFETY: this only maps a page that is inside of the file.
        let notes = unsafe {
            let mut state: libc::stat = std::mem::zeroed();
            if libc::fstat(file, &mut state) != 0 {
                return None;
            }
            let place = state.st_size - PAGE as i64;
            if place <= 0 || place % PAGE as i64 != 0 {
                return None;
            }
            let access = libc::PROT_READ | libc::PROT_WRITE;
            let shared = libc::MAP_SHARED;
            let page = libc::mmap(null_mut(), PAGE as usize, access, shared, file, place);
            if page == libc::MAP_FAILED {
                return None;
            }
            NonNull::new(page.cast::<Notes>())?
        };
        let picture = Self {
            notes,
            begun: AtomicU32::new(0),
            done: AtomicU32::new(0),
            lost: AtomicU32::new(0),
        };
        if is_new {
            picture.notes().magic.store(MAGIC, Ordering::Release);
        }
        (picture.notes().magic.load(Ordering::Acquire) == MAGIC).then_some(picture)
    }

    fn notes(&self) -> &Notes {
        // SAFETY: mapped as long as this exists.
        unsafe { self.notes.as_ref() }
    }

    fn begin(&self) {
        let notes = self.notes();
        notes.drawer.store(std::process::id(), Ordering::SeqCst);
        // The own part first, here and below: then no other thread takes it for the work of others.
        self.begun.fetch_add(1, Ordering::SeqCst);
        notes.begun.fetch_add(1, Ordering::SeqCst);
    }

    fn end(&self) {
        let notes = self.notes();
        self.done.fetch_add(1, Ordering::SeqCst);
        notes.done.fetch_add(1, Ordering::SeqCst);
        // SAFETY: the address is mapped.
        unsafe {
            libc::os_sync_wake_by_address_all(
                notes.done.as_ptr().cast(),
                size_of::<u32>(),
                libc::OS_SYNC_WAKE_BY_ADDRESS_SHARED,
            );
        }
    }

    /// Waits until the work of others that has begun is done. Later work does not matter, or a busy
    /// program could keep everybody waiting for ever.
    fn wait(&self) {
        let notes = self.notes();
        let begun = notes.begun.load(Ordering::SeqCst);
        let begun = begun.wrapping_sub(self.begun.load(Ordering::SeqCst));
        let mut end = None;
        loop {
            let all = notes.done.load(Ordering::SeqCst);
            let done = all.wrapping_sub(self.done.load(Ordering::SeqCst));
            // Less than zero if later work is done too.
            let left = begun
                .wrapping_sub(done)
                .cast_signed()
                .max(0)
                .cast_unsigned();
            if self.lost.fetch_min(left, Ordering::SeqCst) >= left {
                return;
            }
            let end = *end.get_or_insert_with(|| Instant::now() + self.longest());
            let time = end.saturating_duration_since(Instant::now());
            if time.is_zero() {
                self.lost.store(left, Ordering::SeqCst);
                return;
            }
            // SAFETY: the address is mapped. This returns at once if the number is another one by now.
            unsafe {
                libc::os_sync_wait_on_address_with_timeout(
                    notes.done.as_ptr().cast(),
                    all.into(),
                    size_of::<u32>(),
                    libc::OS_SYNC_WAIT_ON_ADDRESS_SHARED,
                    libc::OS_CLOCK_MACH_ABSOLUTE_TIME,
                    time.as_nanos() as u64,
                );
            }
        }
    }

    fn longest(&self) -> Duration {
        if self.notes().drawer.load(Ordering::SeqCst) == std::process::id() {
            Duration::from_secs(1)
        } else {
            // One program must not make the desktop stand still.
            Duration::from_millis(50)
        }
    }
}

/// The textures that are shared pictures, and the views of these, by their addresses.
static KNOWN: LazyLock<RwLock<HashMap<usize, Arc<Picture>>>> = LazyLock::new(RwLock::default);

/// A COM object that belongs to a texture or view. When that goes away, this does too, and with it
/// the entry in [`KNOWN`].
#[repr(C)]
struct Mark {
    functions: *const MarkFunctions,
    count: AtomicU32,
    owner: usize,
}

/// `IUnknown`
#[repr(C)]
struct MarkFunctions {
    query: unsafe extern "C" fn(Object, *const Id, *mut Object) -> Outcome,
    add: unsafe extern "C" fn(Object) -> u32,
    release: Release,
}

unsafe extern "C" fn query_mark(_: Object, _: *const Id, result: *mut Object) -> Outcome {
    const NO_INTERFACE: Outcome = 0x8000_4002_u32.cast_signed();
    // SAFETY: whoever asks gives a place for the answer. Nobody does so far.
    unsafe { *result = null_mut() };
    NO_INTERFACE
}

unsafe extern "C" fn add_mark(mark: Object) -> u32 {
    // SAFETY: only those who have a reference call this.
    unsafe { (*mark.cast::<Mark>()).count.fetch_add(1, Ordering::SeqCst) + 1 }
}

unsafe extern "C" fn release_mark(mark: Object) -> u32 {
    // SAFETY: only those who have a reference call this, once for each. After the last one, nobody has
    // the address.
    unsafe {
        let mark = mark.cast::<Mark>();
        let left = (*mark).count.fetch_sub(1, Ordering::SeqCst) - 1;
        if left == 0 {
            let owner = Box::from_raw(mark).owner;
            let mut known = KNOWN.write().unwrap_or_else(PoisonError::into_inner);
            known.remove(&owner);
        }
        left
    }
}

static MARK_FUNCTIONS: MarkFunctions = MarkFunctions {
    query: query_mark,
    add: add_mark,
    release: release_mark,
};

/// An ID of our own, under which a texture or view keeps its [`Mark`].
static MARK: Id = Id(
    0x9d6c_2f41,
    0x73b8,
    0x4c0e,
    [0xa1, 0x5f, 0x2e, 0x90, 0x44, 0xd7, 0x1b, 0x6a],
);

/// Takes note that a new texture belongs to the shared picture in `file`.
///
/// # Safety
///
/// `texture` has to be a texture of DXMT.
pub unsafe fn remember(texture: Object, file: c_int, is_new: bool) {
    if let Some(picture) = Picture::open(file, is_new) {
        // SAFETY: the caller promises it.
        unsafe { mark(texture, Arc::new(picture)) };
    }
}

/// # Safety
///
/// `owner` has to be a texture or view of DXMT.
unsafe fn mark(owner: Object, picture: Arc<Picture>) {
    type SetPrivateObject = unsafe extern "C" fn(Object, *const Id, Object) -> Outcome;
    const SET_PRIVATE_OBJECT: usize = 6;

    {
        let mut known = KNOWN.write().unwrap_or_else(PoisonError::into_inner);
        if known.insert(owner as usize, picture).is_some() {
            // One function of DXMT can call the other, and then this was here before.
            return;
        }
    }
    let mark = Box::into_raw(Box::new(Mark {
        functions: &raw const MARK_FUNCTIONS,
        count: AtomicU32::new(1),
        owner: owner as usize,
    }));
    // SAFETY: the caller promises it. DXMT takes its own reference. If it cannot, giving back ours
    // removes the entry.
    unsafe {
        method::<SetPrivateObject>(owner, SET_PRIVATE_OBJECT)(owner, &MARK, mark.cast());
        release_mark(mark.cast());
    }
}

fn known(object: Object) -> Option<Arc<Picture>> {
    if object.is_null() {
        return None;
    }
    let known = KNOWN.read().unwrap_or_else(PoisonError::into_inner);
    known.get(&(object as usize)).cloned()
}

/// Where a device keeps pictures that its next work uses.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Place {
    /// Drawing uses these. Only the shaders for pixels and for computing: others do not need pictures.
    Pixels = 1,
    Compute = 2,
    /// Drawing goes to these.
    Target = 4,
    PixelsOut = 8,
    ComputeOut = 16,
}

/// What a device does.
#[derive(Default)]
struct Work {
    bound: BTreeMap<(Place, u32), Arc<Picture>>,
    /// Whether nothing was drawn since something was bound or handed over.
    is_new: bool,
    /// What the work that was not handed over yet draws into, and what it needs.
    drawn: Vec<Arc<Picture>>,
    needed: Vec<Arc<Picture>>,
    watcher: Option<Sender<Batch>>,
}

/// By the address of the device's context.
static WORK: Mutex<BTreeMap<usize, Work>> = Mutex::new(BTreeMap::new());
/// Whether `is_new` is set for any of them, and in which places they have pictures. Programs that
/// draw a lot do not need to look any further most of the time.
static HAS_NEW: AtomicBool = AtomicBool::new(false);
static PLACES: AtomicU32 = AtomicU32::new(0);

fn work() -> MutexGuard<'static, BTreeMap<usize, Work>> {
    WORK.lock().unwrap_or_else(PoisonError::into_inner)
}

fn change<T>(context: Object, action: impl FnOnce(&mut Work) -> T) -> T {
    let mut all = work();
    let result = action(all.entry(context as usize).or_default());
    let places = all.values().flat_map(|work| work.bound.keys());
    let places = places.fold(0, |places, (place, _)| places | *place as u32);
    PLACES.store(places, Ordering::Relaxed);
    HAS_NEW.store(all.values().any(|work| work.is_new), Ordering::Relaxed);
    result
}

fn add(list: &mut Vec<Arc<Picture>>, picture: Arc<Picture>) {
    if !list.iter().any(|other| Arc::ptr_eq(other, &picture)) {
        list.push(picture);
    }
}

impl Work {
    fn put(&mut self, place: Place, number: u32, picture: Arc<Picture>) {
        self.is_new = true;
        self.bound.insert((place, number), picture);
    }

    /// Takes note that something is drawn with everything that is bound, and gives that.
    fn draw(&mut self) -> Vec<Arc<Picture>> {
        self.is_new = false;
        for ((place, _), picture) in &self.bound {
            let list = if *place < Place::Target {
                &mut self.needed
            } else {
                &mut self.drawn
            };
            add(list, picture.clone());
        }
        self.bound.values().cloned().collect()
    }

    /// Gives what the work so far draws into and needs, and begins anew. What is bound stays bound.
    fn take(&mut self) -> [Vec<Arc<Picture>>; 2] {
        self.is_new = !self.bound.is_empty();
        [&mut self.drawn, &mut self.needed].map(std::mem::take)
    }
}

/// Views get into places from `first`. What was there goes, and with `ends`, also what comes after.
///
/// # Safety
///
/// `views` has to have so many views, or be null.
unsafe fn bind(
    context: Object,
    place: Place,
    [first, count]: [u32; 2],
    views: *const Object,
    ends: bool,
) {
    /// More than Direct3D has.
    const MOST: u32 = 128;
    let count = count.min(MOST);
    let mut found = Vec::new();
    if !views.is_null() {
        let known = KNOWN.read().unwrap_or_else(PoisonError::into_inner);
        for number in 0..count {
            // SAFETY: the caller promises it.
            let view = unsafe { *views.add(number as usize) };
            if let Some(picture) = known.get(&(view as usize)) {
                found.push((first + number, picture.clone()));
            }
        }
    }
    if found.is_empty() && PLACES.load(Ordering::Relaxed) & place as u32 == 0 {
        return;
    }
    let end = if ends { u32::MAX } else { first + count };
    change(context, |work| {
        work.bound
            .retain(|&(other, number), _| other != place || !(first..end).contains(&number));
        for (number, picture) in found {
            work.put(place, number, picture);
        }
    });
}

fn draw(context: Object) {
    if HAS_NEW.load(Ordering::Relaxed) {
        for picture in change(context, Work::draw) {
            picture.wait();
        }
    }
}

/// Something is drawn into `to`, with contents of `from`.
fn copy(context: Object, to: Object, from: Object) {
    let [to, from] = [to, from].map(known);
    for picture in [&to, &from].into_iter().flatten() {
        picture.wait();
    }
    if to.is_some() || from.is_some() {
        change(context, |work| {
            to.into_iter().for_each(|to| add(&mut work.drawn, to));
            from.into_iter()
                .for_each(|from| add(&mut work.needed, from));
        });
    }
}

/// `ID3D11DeviceContext3::Flush1`
type HandOver = unsafe extern "C" fn(Object, u32, Object);
const HAND_OVER: usize = 144;

/// Gives work to the graphics card when it can begin.
///
/// # Safety
///
/// As Direct3D's documentation says about `Flush1`.
unsafe fn hand_over(context: Object, kind: u32, event: Object) {
    let [drawn, needed] = change(context, Work::take);
    // Others may have handed over something since the pictures were used.
    for picture in needed.iter().chain(&drawn) {
        picture.wait();
    }
    // SAFETY: the caller promises it.
    unsafe {
        let original: HandOver = std::mem::transmute(ORIGINALS[HAND_OVER].load(Ordering::Acquire));
        if let Some(done) = (!drawn.is_empty()).then(Event::new).flatten() {
            drawn.iter().for_each(|picture| picture.begin());
            original(context, kind, done.0);
            watch(context, Batch { done, drawn });
            if event.is_null() {
                return;
            }
        }
        original(context, kind, event);
    }
}

/// Work that the graphics card has.
struct Batch {
    done: Event,
    drawn: Vec<Arc<Picture>>,
}

impl Drop for Batch {
    fn drop(&mut self) {
        self.drawn.iter().for_each(|picture| picture.end());
    }
}

fn watch(context: Object, batch: Batch) {
    let watcher = change(context, |work| {
        if work.watcher.is_none() {
            let (sender, batches) = channel();
            let thread = std::thread::Builder::new().name("shared pictures".into());
            if thread.spawn(move || wait_for_all(batches)).is_ok() {
                work.watcher = Some(sender);
            }
        }
        work.watcher.clone()
    });
    // Without a watcher, nobody waits for this work, as if this module was not there.
    if let Some(watcher) = watcher {
        let _ = watcher.send(batch);
    }
}

fn wait_for_all(batches: Receiver<Batch>) {
    for batch in batches {
        batch.done.wait();
    }
}

/// Something that DXMT sets when the graphics card has done some work.
struct Event(Object);

// SAFETY: they are for one thread to wait for another.
unsafe impl Send for Event {}

impl Event {
    fn new() -> Option<Self> {
        type Create = unsafe extern "C" fn(c_int, c_int) -> Object;
        // SAFETY: the type is from `dxmt_native.h`.
        let event = unsafe { find::<Create>(c"dxmt_event_create")?(1, 0) };
        (!event.is_null()).then_some(Self(event))
    }

    fn wait(&self) {
        type Wait = unsafe extern "C" fn(Object, u64) -> c_int;
        /// In nanoseconds. macOS stops work that takes longer.
        const LONGEST: u64 = 10_000_000_000;
        // SAFETY: as above.
        if let Some(wait) = unsafe { find::<Wait>(c"dxmt_event_wait") } {
            // SAFETY: as above, and it exists as long as this.
            unsafe { wait(self.0, LONGEST) };
        }
    }
}

impl Drop for Event {
    fn drop(&mut self) {
        type Close = unsafe extern "C" fn(Object);
        // SAFETY: as above. DXMT keeps its own reference for as long as it needs one.
        unsafe {
            if let Some(close) = find::<Close>(c"dxmt_event_close") {
                close(self.0);
            }
        }
    }
}

/// DXMT's functions of contexts and devices that ours stand in front of, by their places.
static ORIGINALS: [AtomicPtr<c_void>; 149] = [const { AtomicPtr::new(null_mut()) }; 149];
static DEVICE_ORIGINALS: [AtomicPtr<c_void>; 60] = [const { AtomicPtr::new(null_mut()) }; 60];

/// Functions that take note of something, and then call DXMT's in the same place.
macro_rules! stand_ins {
    ($($place:literal $name:ident($context:ident $(, $argument:ident: $type:ty)*) $first:expr;)*) => {
        $(
            unsafe extern "C" fn $name($context: Object $(, $argument: $type)*) {
                // SAFETY: the types are from Direct3D's documentation, and whoever calls this keeps
                // to it. The original has the same type.
                unsafe {
                    $first;
                    let original = ORIGINALS[$place].load(Ordering::Acquire);
                    let original: unsafe extern "C" fn(Object $(, $type)*) =
                        std::mem::transmute(original);
                    original($context $(, $argument)*);
                }
            }
        )*
        const STAND_INS: &[(usize, *const c_void)] = &[$(($place, $name as *const c_void)),*];
    };
}

/// Says that the places for targets stay as they are.
const KEEP: u32 = u32::MAX;

stand_ins! {
    8 set_sources(context, first: u32, count: u32, views: *const Object)
        bind(context, Place::Pixels, [first, count], views, false);
    67 set_compute_sources(context, first: u32, count: u32, views: *const Object)
        bind(context, Place::Compute, [first, count], views, false);
    68 set_compute_targets(context, first: u32, count: u32, views: *const Object, counts: *const u32)
        bind(context, Place::ComputeOut, [first, count], views, false);
    33 set_targets(context, count: u32, views: *const Object, depth: Object) {
        bind(context, Place::Target, [0, count], views, true);
        bind(context, Place::PixelsOut, [0, 0], views, true)
    };
    34 set_all_targets(context, count: u32, views: *const Object, depth: Object, first: u32,
        more: u32, more_views: *const Object, counts: *const u32) {
        if count != KEEP {
            bind(context, Place::Target, [0, count], views, true);
        }
        if more != KEEP {
            bind(context, Place::PixelsOut, [0, 0], more_views, true);
            bind(context, Place::PixelsOut, [first, more], more_views, true);
        }
    };
    110 clear_state(context)
        change(context, |work| { work.bound.clear(); work.is_new = false });

    12 draw_indexed(context, a: u32, b: u32, c: i32) draw(context);
    13 draw_plain(context, a: u32, b: u32) draw(context);
    20 draw_indexed_instanced(context, a: u32, b: u32, c: u32, d: i32, e: u32) draw(context);
    21 draw_instanced(context, a: u32, b: u32, c: u32, d: u32) draw(context);
    38 draw_auto(context) draw(context);
    39 draw_indexed_indirect(context, a: Object, b: u32) draw(context);
    40 draw_indirect(context, a: Object, b: u32) draw(context);
    41 dispatch(context, a: u32, b: u32, c: u32) draw(context);
    42 dispatch_indirect(context, a: Object, b: u32) draw(context);

    46 copy_part(context, to: Object, a: u32, x: u32, y: u32, z: u32, from: Object, b: u32,
        part: *const c_void) copy(context, to, from);
    115 copy_part_1(context, to: Object, a: u32, x: u32, y: u32, z: u32, from: Object, b: u32,
        part: *const c_void, flags: u32) copy(context, to, from);
    47 copy_all(context, to: Object, from: Object) copy(context, to, from);
    57 resolve(context, to: Object, a: u32, from: Object, b: u32, format: u32)
        copy(context, to, from);
    48 update(context, to: Object, a: u32, part: *const c_void, data: *const c_void, row: u32,
        depth: u32) copy(context, to, null_mut());
    116 update_1(context, to: Object, a: u32, part: *const c_void, data: *const c_void, row: u32,
        depth: u32, flags: u32) copy(context, to, null_mut());
    50 clear(context, view: Object, color: *const f32) copy(context, view, null_mut());
    51 clear_numbers(context, view: Object, color: *const u32) copy(context, view, null_mut());
    52 clear_fractions(context, view: Object, color: *const f32) copy(context, view, null_mut());
    132 clear_parts(context, view: Object, color: *const f32, parts: *const c_void, count: u32)
        copy(context, view, null_mut());
}

/// `ID3D11DeviceContext::Flush`
unsafe extern "C" fn flush(context: Object) {
    // SAFETY: the same as `Flush1` with these.
    unsafe { hand_over(context, 0, null_mut()) }
}

/// `ID3D11DeviceContext3::Flush1`
unsafe extern "C" fn flush_1(context: Object, kind: u32, event: Object) {
    // SAFETY: the caller promises it.
    unsafe { hand_over(context, kind, event) }
}

/// All six functions of a device that make views, which have the same type.
unsafe extern "C" fn create_view<const PLACE: usize>(
    device: Object,
    resource: Object,
    description: *const c_void,
    view: *mut Object,
) -> Outcome {
    type Create = unsafe extern "C" fn(Object, Object, *const c_void, *mut Object) -> Outcome;
    // SAFETY: as Direct3D's documentation says. The original has the same type.
    unsafe {
        let original = DEVICE_ORIGINALS[PLACE].load(Ordering::Acquire);
        let outcome = std::mem::transmute::<*mut c_void, Create>(original)(
            device,
            resource,
            description,
            view,
        );
        let done = outcome >= 0 && !view.is_null() && !(*view).is_null();
        if let Some(picture) = known(resource).filter(|_| done) {
            mark(*view, picture);
        }
        outcome
    }
}

/// Puts our functions into the lists that all devices and their contexts use.
///
/// # Safety
///
/// These have to be a device of DXMT and its context. Nobody may use the lists yet.
pub unsafe fn stand_in_front(device: Object, context: Object) -> bool {
    let own = [
        (111, flush as *const c_void),
        (HAND_OVER, flush_1 as *const c_void),
    ];
    let views = [
        (7, create_view::<7> as *const c_void),
        (8, create_view::<8> as *const c_void),
        (9, create_view::<9> as *const c_void),
        (57, create_view::<57> as *const c_void),
        (58, create_view::<58> as *const c_void),
        (59, create_view::<59> as *const c_void),
    ];
    // SAFETY: the caller promises it, and the types are the same.
    let put = |object: Object, originals: &[AtomicPtr<c_void>], (place, function)| unsafe {
        let entry = (*object.cast::<*mut *const c_void>()).add(place);
        originals[place].store((*entry).cast_mut(), Ordering::Release);
        replace(entry, function)
    };
    let views = views
        .into_iter()
        .all(|entry| put(device, &DEVICE_ORIGINALS, entry));
    // Without all of these, waiting could be wrong, so handing over comes last.
    let mut functions = STAND_INS.iter().copied().chain(own);
    views && functions.all(|entry| put(context, &ORIGINALS, entry))
}

/// To be called for a new device, whose context may have the address of an old one.
pub fn begin(context: Object) {
    let old = work().remove(&(context as usize));
    drop(old);
}

#[cfg(test)]
pub fn is_known(object: Object) -> bool {
    known(object).is_some()
}

#[cfg(test)]
mod tests {
    use super::super::memory;
    use super::*;
    use std::os::fd::AsRawFd;
    use std::thread::{scope, sleep};

    /// The same picture in two devices.
    fn pair() -> [Picture; 2] {
        let file = memory(100).unwrap();
        [true, false].map(|is_new| Picture::open(file.as_raw_fd(), is_new).unwrap())
    }

    fn time(action: impl FnOnce()) -> Duration {
        let start = Instant::now();
        action();
        start.elapsed()
    }

    const SHORT: Duration = Duration::from_millis(20);

    #[test]
    fn waits_until_others_are_done() {
        let [one, two] = pair();
        assert!(time(|| two.wait()) < SHORT);
        one.begin();
        one.begin();
        one.end();
        // The own work does not matter.
        assert!(time(|| one.wait()) < SHORT);
        scope(|scope| {
            scope.spawn(|| {
                sleep(5 * SHORT);
                // This is too late to be waited for.
                one.begin();
                one.end();
            });
            let time = time(|| two.wait());
            assert!(time >= 4 * SHORT && time < 20 * SHORT, "{time:?}");
        });
    }

    #[test]
    fn waits_only_once_for_a_program_that_is_gone() {
        let [one, two] = pair();
        one.begin();
        // Like from another process.
        let elsewhere = || one.notes().drawer.store(1, Ordering::SeqCst);
        elsewhere();
        assert!(time(|| two.wait()) >= Duration::from_millis(50));
        assert!(time(|| two.wait()) < SHORT);
        // New work counts again.
        one.begin();
        elsewhere();
        assert!(time(|| two.wait()) >= Duration::from_millis(50));
        one.end();
        one.end();
        two.wait();
        one.begin();
        elsewhere();
        assert!(time(|| two.wait()) >= Duration::from_millis(50));
    }

    #[test]
    fn numbers_can_be_anything() {
        let [one, two] = pair();
        for (begun, done, waits) in [
            (0, 5, false),
            (5, u32::MAX, true),
            (u32::MAX, 5, false),
            (3, 0x8000_0000, false),
            (3, 0x9000_0000, true),
        ] {
            let notes = one.notes();
            notes.begun.store(begun, Ordering::SeqCst);
            notes.done.store(done, Ordering::SeqCst);
            assert_eq!(time(|| two.wait()) >= Duration::from_millis(50), waits);
            assert!(time(|| two.wait()) < SHORT);
            one.notes().done.store(begun, Ordering::SeqCst);
            two.wait();
        }
    }

    #[test]
    fn only_takes_own_files() {
        let file = memory(100).unwrap();
        assert!(Picture::open(file.as_raw_fd(), false).is_none());
        assert!(Picture::open(-1, true).is_none());
        // One without a page behind it.
        let file = std::fs::File::open("/dev/null").unwrap();
        assert!(Picture::open(file.as_raw_fd(), true).is_none());
    }

    #[test]
    fn uses_what_is_bound() {
        let [one, two] = pair().map(Arc::new);
        let mut work = Work::default();
        work.put(Place::Pixels, 3, one.clone());
        work.put(Place::Target, 0, two.clone());
        for _ in 0..2 {
            assert!(work.is_new && work.drawn.is_empty() && work.needed.is_empty());
            for _ in 0..2 {
                assert_eq!(work.draw().len(), 2);
                assert!(!work.is_new);
            }
            let [drawn, needed] = work.take();
            assert!(drawn.len() == 1 && Arc::ptr_eq(&drawn[0], &two));
            assert!(needed.len() == 1 && Arc::ptr_eq(&needed[0], &one));
        }
        work.bound.clear();
        assert_eq!(work.draw().len(), 0);
        work.take();
        assert!(!work.is_new);
    }
}
