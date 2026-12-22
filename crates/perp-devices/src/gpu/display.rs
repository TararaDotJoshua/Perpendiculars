//! What the guest's graphics driver shows.

use super::renderer::Frame;
use crate::ramfb::Picture;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

pub const SMALLEST_SIDE: u32 = 64;
pub const LARGEST_SIDE: u32 = 8192;

/// The picture of the pointer, as blue, green, red and opacity from the lowest byte on.
#[derive(Debug, Clone, Default)]
pub struct Pointer {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u32>,
    /// The pixel of it that points.
    pub hot: (u32, u32),
}

/// Numbers that no picture of any screen had before, so that they tell them apart.
pub fn next_version() -> u64 {
    static LAST: AtomicU64 = AtomicU64::new(0);
    LAST.fetch_add(1, Ordering::Relaxed) + 1
}

/// Called when there is something new to see, from any thread. Must not take long.
pub type Watcher = Arc<dyn Fn() + Send + Sync>;

#[derive(Default)]
struct State {
    /// What the guest should use.
    wanted: Mode,
    is_on: bool,
    /// What is on the screen, unless there is a frame.
    picture: Picture,
    frame: Option<Arc<dyn Frame>>,
    pointer: Pointer,
    position: (u32, u32),
    is_pointer_visible: bool,
    /// Are other ones after every change of the picture or frame, and of the pointer's own picture.
    picture_version: u64,
    pointer_version: u64,
    watcher: Option<Watcher>,
}

/// What somebody saw when they last looked at a [`Display`].
#[derive(Default)]
pub struct Look {
    /// What is on the screen. If this is nothing, it is `picture`.
    pub frame: Option<Arc<dyn Frame>>,
    pub picture: Picture,
    pub pointer: Pointer,
    pub position: (u32, u32),
    pub is_pointer_visible: bool,
    /// Are other ones when the parts change.
    pub picture_version: u64,
    pub pointer_version: u64,
}

impl Look {
    pub fn size(&self) -> (u32, u32) {
        match &self.frame {
            Some(frame) => frame.size(),
            None => (self.picture.width, self.picture.height),
        }
    }
}

/// A size for the guest's picture.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Mode {
    pub width: u32,
    pub height: u32,
    /// How many times as many pixels as usual there are along a line of the same length. Guests
    /// draw everything larger by that.
    pub density: f64,
}

impl Default for Mode {
    fn default() -> Self {
        Self::plain(1280, 800)
    }
}

impl Mode {
    pub fn plain(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            density: 1.0,
        }
    }
}

pub struct Display(Mutex<State>);

impl Display {
    pub(super) fn new(wanted: Mode) -> Self {
        let display = Self(Mutex::default());
        display.want(wanted);
        display
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Changes something, and tells the watcher.
    fn change(&self, change: impl FnOnce(&mut State)) {
        let mut state = self.lock();
        change(&mut state);
        let watcher = state.watcher.clone();
        drop(state);
        if let Some(watcher) = watcher {
            watcher();
        }
    }

    pub fn watch(&self, watcher: Option<Watcher>) {
        self.change(|state| state.watcher = watcher);
    }

    /// Returns whether this is news.
    pub(super) fn want(&self, mode: Mode) -> bool {
        let limit = |side: u32| side.clamp(SMALLEST_SIDE, LARGEST_SIDE);
        let mode = Mode {
            // Timings, and with them the EDID, only allow for multiples of 8.
            width: limit(mode.width) & !7,
            height: limit(mode.height),
            density: mode.density,
        };
        std::mem::replace(&mut self.lock().wanted, mode) != mode
    }

    pub(super) fn wanted(&self) -> Mode {
        self.lock().wanted
    }

    pub(super) fn turn_off(&self) {
        self.change(|state| {
            state.is_on = false;
            state.is_pointer_visible = false;
            state.picture = Picture::default();
            state.frame = None;
            state.picture_version = next_version();
        });
    }

    /// Lets `draw` change the picture, after making it as large as `size`.
    pub(super) fn update(&self, size: (u32, u32), draw: impl FnOnce(&mut [u32])) {
        self.change(|state| {
            let picture = &mut state.picture;
            if (picture.width, picture.height) != size {
                (picture.width, picture.height) = size;
                picture.pixels.clear();
                picture.pixels.resize(size.0 as usize * size.1 as usize, 0);
            }
            draw(&mut picture.pixels);
            state.frame = None;
            state.is_on = true;
            state.picture_version = next_version();
        });
    }

    pub(super) fn show(&self, frame: Arc<dyn Frame>) {
        self.change(|state| {
            state.frame = Some(frame);
            state.is_on = true;
            state.picture_version = next_version();
        });
    }

    pub(super) fn set_pointer(&self, pointer: Pointer) {
        self.change(|state| {
            state.pointer = pointer;
            state.pointer_version = next_version();
        });
    }

    pub(super) fn move_pointer(&self, position: (u32, u32), is_visible: bool) {
        self.change(|state| {
            state.position = position;
            state.is_pointer_visible = is_visible;
        });
    }

    /// Brings `look` up to date. Returns false if the driver shows nothing.
    pub fn look(&self, look: &mut Look) -> bool {
        let state = self.lock();
        if !state.is_on {
            return false;
        }
        if look.picture_version != state.picture_version {
            look.picture_version = state.picture_version;
            look.frame.clone_from(&state.frame);
            if state.frame.is_none() {
                look.picture.clone_from(&state.picture);
            }
        }
        if look.pointer_version != state.pointer_version {
            look.pointer_version = state.pointer_version;
            look.pointer.clone_from(&state.pointer);
        }
        look.position = state.position;
        look.is_pointer_visible = state.is_pointer_visible;
        true
    }

    /// Copies the picture with the pointer on it. Returns false if the driver shows nothing.
    pub fn copy_to(&self, target: &mut Picture) -> bool {
        let mut look = Look::default();
        if !self.look(&mut look) {
            return false;
        }
        (target.width, target.height) = look.size();
        target.pixels = match &look.frame {
            Some(frame) => frame.read(),
            None => look.picture.pixels,
        };
        if look.is_pointer_visible {
            draw_pointer(&look.pointer, look.position, target);
        }
        true
    }
}

fn draw_pointer(pointer: &Pointer, position: (u32, u32), target: &mut Picture) {
    let across = target.width as usize;
    let place = |at: u32, position: u32, hot: u32, end: u32| {
        // Drivers give positions left of and above the picture as negative numbers.
        let at = i64::from(position as i32) + i64::from(at) - i64::from(hot);
        usize::try_from(at).ok().filter(|&at| at < end as usize)
    };
    let rows = pointer.pixels.chunks_exact(pointer.width.max(1) as usize);
    for (y, row) in (0..pointer.height).zip(rows) {
        let Some(y) = place(y, position.1, pointer.hot.1, target.height) else {
            continue;
        };
        for (x, &pixel) in (0..).zip(row) {
            if let Some(x) = place(x, position.0, pointer.hot.0, target.width) {
                let below = &mut target.pixels[y * across + x];
                *below = blend(*below, pixel);
            }
        }
    }
}

/// Puts a pixel with opacity on one without.
fn blend(below: u32, above: u32) -> u32 {
    let opacity = above >> 24;
    let mix = |shift: u32| {
        let [below, above] = [below, above].map(|pixel| pixel >> shift & 0xff);
        ((below * (255 - opacity) + above * opacity + 127) / 255) << shift
    };
    mix(0) | mix(8) | mix(16)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_pointer_is_cut_off_at_the_edges() {
        let display = Display::new(Mode::plain(800, 600));
        let mut seen = Picture::default();
        assert!(!display.copy_to(&mut seen));
        display.update((3, 2), |pixels| pixels.fill(0x10_2030));
        display.set_pointer(Pointer {
            width: 2,
            height: 2,
            pixels: vec![0xff00_0001, 0xff00_0002, 0x0000_0003, 0x80ff_ffff],
            hot: (1, 0),
        });
        const B: u32 = 0x10_2030;
        for (position, expected) in [
            ((1, 0), [1, 2, B, B, 0x88_9098, B]),
            ((0, 0), [2, B, B, 0x88_9098, B, B]),
            ((3, 1), [B, B, B, B, B, 1]),
            ((0, -1i32 as u32), [0x88_9098, B, B, B, B, B]),
            ((u32::MAX / 2, 7), [B; 6]),
        ] {
            display.move_pointer(position, true);
            assert!(display.copy_to(&mut seen));
            assert_eq!(seen.pixels, expected, "{position:?}");
        }
    }
}
