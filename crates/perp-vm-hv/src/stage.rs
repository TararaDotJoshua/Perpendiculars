//! Keeps the window's picture up to date, on a thread of its own.

use crate::front::{Front, Seen};
use crate::window::{News, fit};
use perp_devices::gpu::Look;
use perp_gpu::Screen;
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use winit::dpi::PhysicalSize;
use winit::event_loop::EventLoopProxy;

/// How often to look at a picture whose changes nobody tells about.
const FRAME: Duration = Duration::from_micros(16_667);
/// How often to look for no reason.
const LONG: Duration = Duration::from_secs(1);
/// How long a guest may take to move its pointer to where the hand is.
const PATIENCE: Duration = Duration::from_millis(200);

#[derive(Debug, Default)]
pub struct Props {
    /// The size of the window in its pixels.
    window: (u32, u32),
    /// The size of the picture that is shown.
    pub picture: (u32, u32),
    /// Where the Mac's pointer is in the picture, and since when.
    pub hand: Option<((f64, f64), Instant)>,
    pub is_over: bool,
    has_news: bool,
}

#[derive(Debug, Default)]
pub struct Stage {
    props: Mutex<Props>,
    news: Condvar,
}

/// Who shows the guest's pointer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PointerBy {
    Nobody,
    Mac,
    Picture,
}

/// All that makes one picture in the window different from another.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Shown {
    window: (u32, u32),
    picture: u64,
    /// Its version and place, if it is in the picture.
    pointer: Option<(u64, (u32, u32))>,
}

impl Stage {
    pub fn lock(&self) -> MutexGuard<'_, Props> {
        self.props
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Changes something and has it shown.
    pub fn change(&self, change: impl FnOnce(&mut Props)) {
        let mut props = self.lock();
        change(&mut props);
        props.has_news = true;
        drop(props);
        self.news.notify_one();
    }

    pub fn set_size(&self, size: PhysicalSize<u32>) {
        self.change(|props| props.window = (size.width, size.height));
    }

    /// Waits for news, but not forever. Returns false if there will not be any.
    fn wait(&self, longest: Duration) -> bool {
        let props = self.lock();
        let waited = self
            .news
            .wait_timeout_while(props, longest, |props| !props.has_news && !props.is_over);
        let mut props = waited.unwrap_or_else(|poisoned| poisoned.into_inner()).0;
        props.has_news = false;
        !props.is_over
    }

    /// Draws until the window is closed.
    pub(crate) fn show(&self, front: &Front, mut screen: Screen, news: &EventLoopProxy<News>) {
        perp_hv::hurry();
        let mut look = Look::default();
        let mut shown = None;
        let mut macs_pointer = None;
        let mut pause = Duration::ZERO;
        while self.wait(pause) {
            let seen = front.look(&mut look);
            let (window, by) = {
                let mut props = self.lock();
                props.picture = look.size();
                (props.window, pointer_by(&look, props.hand))
            };
            pause = match seen {
                Seen::Nothing | Seen::Early => FRAME,
                Seen::Driver if by == PointerBy::Mac => PATIENCE,
                Seen::Driver => LONG,
            };
            let wanted = (by == PointerBy::Mac).then_some(look.pointer_version);
            if wanted != macs_pointer {
                macs_pointer = wanted;
                let pointer = wanted.map(|_| look.pointer.clone());
                // Fails only at the very end.
                let _ = news.send_event(News::Pointer(pointer));
            }
            let has_pointer = by == PointerBy::Picture;
            let describe = |look: &Look| Shown {
                window,
                picture: look.picture_version,
                pointer: has_pointer.then_some((look.pointer_version, look.position)),
            };
            if shown == Some(describe(&look)) {
                continue;
            }
            let latest = &mut look;
            let is_drawn = screen.draw(window, move || {
                // It may have taken a while until there was something to draw to.
                front.look(latest);
                let latest = &*latest;
                Some((latest, fit(latest.size(), window), has_pointer))
            });
            shown = is_drawn.then(|| describe(&look));
            if !is_drawn {
                pause = FRAME;
            }
        }
    }
}

/// The Mac's pointer does not have to wait for a picture. But it only says the truth if the guest's
/// pointer follows it.
fn pointer_by(look: &Look, hand: Option<((f64, f64), Instant)>) -> PointerBy {
    const CLOSE: f64 = 3.0;
    let Some(((x, y), since)) = hand else {
        // Not over the picture.
        return if look.is_pointer_visible {
            PointerBy::Picture
        } else {
            PointerBy::Nobody
        };
    };
    if !look.is_pointer_visible {
        return PointerBy::Nobody;
    }
    let is_close = |hand: f64, guest: u32| (hand - f64::from(guest as i32)).abs() <= CLOSE;
    let is_there = is_close(x, look.position.0) && is_close(y, look.position.1);
    if is_there || since.elapsed() < PATIENCE {
        PointerBy::Mac
    } else {
        PointerBy::Picture
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_mac_shows_the_pointer_while_it_is_right() {
        let mut look = Look {
            position: (100, 50),
            is_pointer_visible: true,
            ..Look::default()
        };
        let now = Instant::now();
        let Some(before) = now.checked_sub(PATIENCE) else {
            return;
        };
        assert_eq!(pointer_by(&look, None), PointerBy::Picture);
        assert_eq!(
            pointer_by(&look, Some(((101.5, 50.0), before))),
            PointerBy::Mac
        );
        // The guest has not caught up yet.
        assert_eq!(
            pointer_by(&look, Some(((300.0, 50.0), now))),
            PointerBy::Mac
        );
        // It put the pointer somewhere else.
        assert_eq!(
            pointer_by(&look, Some(((300.0, 50.0), before))),
            PointerBy::Picture
        );
        look.is_pointer_visible = false;
        assert_eq!(pointer_by(&look, None), PointerBy::Nobody);
        assert_eq!(
            pointer_by(&look, Some(((100.0, 50.0), before))),
            PointerBy::Nobody
        );
    }

    #[test]
    fn news_ends_the_waiting() {
        let stage = Stage::default();
        assert!(stage.wait(Duration::ZERO));
        stage.set_size(PhysicalSize::new(3, 4));
        assert!(stage.wait(LONG * 60));
        assert_eq!(stage.lock().window, (3, 4));
        stage.change(|props| props.is_over = true);
        assert!(!stage.wait(LONG * 60));
    }
}
