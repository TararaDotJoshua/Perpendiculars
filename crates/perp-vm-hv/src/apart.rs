//! Shows each window of the guest as a window of the Mac.
//!
//! The guest's screen lies exactly on the Mac's main one, so every window is where the guest has it.
//! Whatever shows a pixel of the Mac's screen shows the same pixel of the guest's. A window of the
//! Mac that is late to move cuts off a little for a moment, but its picture never jumps.
//!
//! The guest's picture has only what can be seen there. So the windows have the same order on both
//! sides, and what one hides there is hidden here as well.

use crate::front::{Front, Pointer};
use crate::window::News;
use objc2::MainThreadMarker;
use objc2::rc::Retained;
use objc2_app_kit::{
    NSApplication, NSEvent, NSMainMenuWindowLevel, NSNormalWindowLevel, NSScreen, NSWindow,
    NSWindowCollectionBehavior, NSWindowNumberListOptions, NSWindowOrderingMode,
};
use objc2_foundation::{NSPoint, NSRect, NSSize};
use perp_agent_host::{Area, Order, Window as Guests};
use perp_devices::gpu::{Look, Mode};
use perp_gpu::{Part, Screen, native_window};
use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use winit::dpi::{PhysicalPosition, PhysicalSize};
use winit::event_loop::{ActiveEventLoop, EventLoopProxy};
use winit::platform::macos::WindowAttributesExtMacOS;
use winit::window::{Window, WindowId};

/// How round Windows makes the corners of a window, at a density of 1.
const RADIUS: f64 = 8.0;
/// The menus that have them too, of older and of modern programs.
const MENUS: [&str; 2] = ["#32768", "Microsoft.UI.Content.PopupWindowSiteBridge"];
/// How often to look for no reason.
const LONG: Duration = Duration::from_secs(1);

/// All windows of the guest on the Mac. For the main thread.
pub struct Apart {
    front: Arc<Front>,
    stage: Arc<Stage>,
    place: Desk,
    windows: HashMap<u64, Own>,
    /// The visible ones from the front to the back, as they are on the Mac if nobody else moved
    /// them.
    order: Vec<u64>,
    /// Which one the Mac's keyboard belongs to.
    key: Option<WindowId>,
    asked: Asked,
    /// Whether the guest knows that the user works in it.
    has_focus: bool,
    /// Whether a window covers everything, also the Mac's menu bar.
    is_filled: bool,
}

struct Own {
    guests: Guests,
    window: Window,
    native: Retained<NSWindow>,
}

/// How the guest's screen lies on the Mac's.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Desk {
    /// The size of the Mac's screen in points.
    size: (f64, f64),
    /// The part of it without the menu bar and the Dock.
    free: NSRect,
    /// Pixels of the guest in a point.
    density: f64,
    /// Pixels of the Mac in a point.
    backing: f64,
}

impl Desk {
    /// The whole main screen. Without Retina, the guest gets one pixel for each point.
    pub fn new(is_retina: bool, main_thread: MainThreadMarker) -> Option<Self> {
        // The first one is where the coordinates start.
        let screen = NSScreen::screens(main_thread).firstObject()?;
        let (size, backing) = (screen.frame().size, screen.backingScaleFactor());
        Some(Self {
            size: (size.width, size.height),
            free: screen.visibleFrame(),
            density: if is_retina { backing } else { 1.0 },
            backing,
        })
    }

    /// Where windows should be, in the guest's pixels: not under the Mac's menu bar or its Dock.
    pub fn room(&self) -> Area {
        let pixels = |points: f64| (points * self.density).round() as i32;
        let free = self.free;
        Area {
            left: pixels(free.origin.x),
            top: pixels(self.size.1 - free.origin.y - free.size.height),
            width: pixels(free.size.width),
            height: pixels(free.size.height),
        }
    }

    /// What the guest should draw.
    pub fn mode(&self) -> Mode {
        let pixels = |points: f64| (points * self.density).round() as u32;
        Mode {
            density: self.density,
            ..Mode::plain(pixels(self.size.0), pixels(self.size.1))
        }
    }

    /// Whether a window fills the whole screen, for a game or a film.
    fn is_filled_by(&self, guests: &Guests) -> bool {
        let mode = self.mode();
        let Area {
            left,
            top,
            width,
            height,
        } = guests.area;
        !guests.minimized
            && left <= 0
            && top <= 0
            && i64::from(left) + i64::from(width) >= i64::from(mode.width)
            && i64::from(top) + i64::from(height) >= i64::from(mode.height)
    }

    /// Where a place of the guest is on the Mac, whose coordinates go up.
    fn frame(&self, area: Area) -> NSRect {
        let points = |pixels: i32| f64::from(pixels) / self.density;
        let height = points(area.height);
        NSRect::new(
            NSPoint::new(points(area.left), self.size.1 - points(area.top) - height),
            NSSize::new(points(area.width), height),
        )
    }

    /// Where a point of the Mac is in the guest.
    fn pointer(&self, at: NSPoint) -> Pointer {
        let mode = self.mode();
        Pointer {
            x: at.x * self.density,
            y: (self.size.1 - at.y) * self.density,
            width: mode.width.into(),
            height: mode.height.into(),
            ..Pointer::default()
        }
    }

    /// What the Mac's window for one of the guest shows.
    fn part(&self, guests: &Guests) -> Part {
        let scale = self.backing / self.density;
        let whole = whole(guests);
        let side = |pixels: i32| (f64::from(pixels) * scale).round();
        // The Mac draws a line of its own around windows.
        let line = guests.border.clamp(0, 10);
        let start = [guests.area.left - whole.left, guests.area.top - whole.top];
        let end = [start[0] + guests.area.width, start[1] + guests.area.height];
        let is_round =
            !guests.maximized && (!guests.popup || MENUS.contains(&guests.class.as_str()));
        Part {
            window: (side(whole.width) as u32, side(whole.height) as u32),
            scale,
            start: (whole.left, whole.top),
            seen: [
                start[0] + line,
                start[1] + line,
                end[0] - line,
                end[1] - line,
            ]
            .map(|at| side(at) as f32),
            radius: if is_round {
                (RADIUS * self.backing - side(line)) as f32
            } else {
                0.0
            },
        }
    }
}

/// The window with its invisible edges, which the pointer needs to resize it.
fn whole(guests: &Guests) -> Area {
    let Area {
        left,
        top,
        width,
        height,
    } = guests.area;
    if guests.maximized {
        return guests.area;
    }
    let edges = guests.edges.map(|edge| edge.clamp(0, 100));
    Area {
        left: left.saturating_sub(edges[0]),
        top: top.saturating_sub(edges[1]),
        width: width.saturating_add(edges[0] + edges[2]),
        height: height.saturating_add(edges[1] + edges[3]),
    }
}

/// Whether a window makes sense on the Mac: a guest can say anything.
fn is_real(guests: &Guests) -> bool {
    const FAR: std::ops::RangeInclusive<i32> = -100_000..=100_000;
    const LARGEST: i32 = 16_384;
    let Area {
        left,
        top,
        width,
        height,
    } = guests.area;
    FAR.contains(&left)
        && FAR.contains(&top)
        && (1..=LARGEST).contains(&width)
        && (1..=LARGEST).contains(&height)
}

/// Which window the guest should have made active, and when it was asked to.
#[derive(Default)]
struct Asked(Option<(u64, Instant)>);

impl Asked {
    /// Whether the guest has heard it, now that it says which one is active. Until then it talks
    /// about the past, and following that would take the keyboard away from the window again.
    fn is_over(&mut self, active: Option<u64>, now: Instant) -> bool {
        const PATIENCE: Duration = Duration::from_millis(500);
        self.0
            .take_if(|(id, since)| active == Some(*id) || now - *since >= PATIENCE);
        self.0.is_none()
    }
}

/// How to get from one order of windows to another.
#[derive(Debug, PartialEq, Eq)]
enum Change {
    Nothing,
    /// Only the first one has to come to the front.
    Raise,
    /// Each goes behind the one before it.
    All,
}

fn change(old: &[u64], new: &[u64]) -> Change {
    let still: Vec<u64> = old.iter().copied().filter(|id| new.contains(id)).collect();
    if still == new {
        return Change::Nothing;
    }
    let Some((first, rest)) = new.split_first() else {
        return Change::Nothing;
    };
    if still.iter().filter(|id| *id != first).eq(rest) {
        Change::Raise
    } else {
        Change::All
    }
}

/// Whether what is in both lists has the same order there.
fn is_same_order(one: &[isize], other: &[isize]) -> bool {
    let common = one.iter().filter(|number| other.contains(number));
    common.eq(other.iter().filter(|number| one.contains(number)))
}

impl Apart {
    pub fn new(
        front: &Arc<Front>,
        news: &EventLoopProxy<News>,
        place: Desk,
    ) -> Result<Self, Box<dyn Error>> {
        let stage = Arc::new(Stage::default());
        std::thread::Builder::new().name("screen".into()).spawn({
            let (stage, front, news) = (stage.clone(), front.clone(), news.clone());
            move || stage.show(&front, &news)
        })?;
        front.watch(Some(Arc::new({
            let stage = stage.clone();
            move || stage.change(|_| ())
        })));
        front.resize(place.mode());
        Ok(Self {
            front: front.clone(),
            stage,
            place,
            windows: HashMap::new(),
            order: Vec::new(),
            key: None,
            asked: Asked::default(),
            has_focus: false,
            is_filled: false,
        })
    }

    pub fn density(&self) -> f64 {
        self.place.density
    }

    /// The guest has these windows now, from the front to the back.
    pub fn arrange(
        &mut self,
        events: &ActiveEventLoop,
        list: Vec<Guests>,
        main_thread: MainThreadMarker,
    ) -> Result<(), Box<dyn Error>> {
        let is_here = NSApplication::sharedApplication(main_thread).isActive();
        let list: Vec<Guests> = list.into_iter().filter(is_real).collect();
        let ids: HashSet<u64> = list.iter().map(|guests| guests.id).collect();
        let active = list
            .iter()
            .find(|guests| guests.active)
            .map(|guests| guests.id);
        let order: Vec<u64> = list
            .iter()
            .filter(|guests| !guests.minimized)
            .map(|guests| guests.id)
            .collect();
        let mut new = Vec::new();
        for guests in list {
            match self.windows.get_mut(&guests.id) {
                Some(own) => own.update(guests, &self.place),
                // It gets its window when there is something to see.
                None if guests.minimized => {}
                None => {
                    let (own, screen) = Own::new(events, guests, &self.place, main_thread)?;
                    own.set_above_menus(self.is_filled);
                    new.push((own.guests.id, screen));
                    self.windows.insert(own.guests.id, own);
                }
            }
        }
        self.restack(order, is_here);
        let is_true = self.asked.is_over(active, Instant::now());
        if is_true {
            self.repair(main_thread);
        }
        // Before the others go, or macOS picks the next one for the keyboard by itself.
        if is_here
            && is_true
            && let Some(own) = active.and_then(|id| self.windows.get(&id))
            && !own.guests.minimized
            && !own.guests.popup
            && self.key != Some(own.window.id())
        {
            own.native.makeKeyWindow();
        }
        let gone = |own: &Own| !ids.contains(&own.guests.id);
        if self
            .windows
            .values()
            .any(|own| gone(own) && self.key == Some(own.window.id()))
        {
            self.key = None;
        }
        self.windows.retain(|_, own| !gone(own));
        // Tells the drawing thread where everything is.
        let part = |own: &Own| (!own.guests.minimized).then(|| self.place.part(&own.guests));
        let parts = self
            .windows
            .iter()
            .map(|(id, own)| (*id, part(own)))
            .collect();
        self.stage.change(|props| {
            props.parts = parts;
            props.new.extend(new);
            props.hidden.retain(|id| ids.contains(id));
        });
        Ok(())
    }

    /// Corrects the order if macOS has made another one. It puts a window in front of all others
    /// when it comes out of the Dock, and that is after we have put it in its place.
    fn repair(&mut self, main_thread: MainThreadMarker) {
        let number = |id: &u64| self.windows.get(id).map(|own| own.native.windowNumber());
        let ours: Vec<isize> = self.order.iter().filter_map(number).collect();
        let options = NSWindowNumberListOptions(0);
        let Some(all) = NSWindow::windowNumbersWithOptions(options, main_thread) else {
            return;
        };
        let all: Vec<isize> = all.iter().map(|number| number.as_isize()).collect();
        if !is_same_order(&ours, &all) {
            let order = std::mem::take(&mut self.order);
            self.restack(order, false);
        }
    }

    fn restack(&mut self, order: Vec<u64>, is_here: bool) {
        let native = |id: &u64| self.windows.get(id).map(|own| &own.native);
        match change(&self.order, &order) {
            Change::Nothing => {}
            Change::Raise => {
                if let Some(first) = order.first().and_then(native) {
                    // Without disturbing whoever works in another program.
                    if is_here {
                        first.orderFrontRegardless();
                    } else {
                        first.orderFront(None);
                    }
                }
            }
            Change::All => {
                let mut before: Option<&Retained<NSWindow>> = None;
                for next in order.iter().filter_map(native) {
                    match before {
                        Some(before) => next.orderWindow_relativeTo(
                            NSWindowOrderingMode::Below,
                            before.windowNumber(),
                        ),
                        None => next.orderFront(None),
                    }
                    before = Some(next);
                }
            }
        }
        self.order = order;
    }

    /// Brings all of them to the front.
    pub fn show(&self, main_thread: MainThreadMarker) {
        NSApplication::sharedApplication(main_thread).activate();
        for own in self
            .order
            .iter()
            .rev()
            .filter_map(|id| self.windows.get(id))
        {
            own.native.orderFrontRegardless();
        }
        if let Some(first) = self.order.first().and_then(|id| self.windows.get(id)) {
            first.native.makeKeyWindow();
        }
    }

    fn find(&self, id: WindowId) -> Option<&Own> {
        self.windows.values().find(|own| own.window.id() == id)
    }

    fn tell(&self, id: u64, order: Order) {
        if let Some(host) = self.front.agent() {
            host.order_window(id, order);
        }
    }

    /// The Mac's keyboard comes to a window, or leaves it.
    pub fn focused(&mut self, id: WindowId, has_focus: bool) {
        if !has_focus {
            // Another one of ours may get it right after this. See `settle`.
            if self.key == Some(id) {
                self.key = None;
            }
            return;
        }
        self.key = Some(id);
        let Some(own) = self.find(id) else { return };
        // When the last other window closes, macOS gives the keyboard to one in the Dock. That is no
        // reason to take it out of there.
        if own.guests.minimized && own.native.isMiniaturized() {
            return;
        }
        let (guests, id) = (&own.guests, own.guests.id);
        // A menu goes away when something else becomes active, even the menu.
        if !guests.popup && (!guests.active || guests.minimized) {
            self.tell(id, Order::Activate);
            self.asked = Asked(Some((id, Instant::now())));
        }
    }

    /// For the window that the keyboard belongs to.
    pub fn tell_key(&self, order: Order) {
        if let Some(own) = self.key.and_then(|id| self.find(id)) {
            self.tell(own.guests.id, order);
        }
    }

    /// Everything that happened together has been heard. Says whether the keyboard has left all of
    /// the windows since the last time.
    pub fn settle(&mut self) -> bool {
        let has_focus = self.key.is_some();
        // The Mac's menu bar and its Dock go away only for a window that fills the screen, and only
        // while the user works with it.
        let mut order = self.order.iter().filter_map(|id| self.windows.get(id));
        let first = order.find(|own| !own.guests.popup);
        let is_filled = has_focus && first.is_some_and(|own| self.place.is_filled_by(&own.guests));
        if is_filled != self.is_filled {
            self.is_filled = is_filled;
            for own in self.windows.values() {
                own.set_above_menus(is_filled);
            }
        }
        if has_focus != self.has_focus {
            self.has_focus = has_focus;
            self.front.set_focus(has_focus);
            return !has_focus;
        }
        false
    }

    /// The user wants to close a window. Its program decides.
    pub fn close_requested(&self, id: WindowId) {
        if let Some(own) = self.find(id) {
            self.tell(own.guests.id, Order::Close);
        }
    }

    /// The Mac shows less of a window than usual, or more again.
    pub fn occluded(&mut self, id: WindowId, is_hidden: bool) {
        if !is_hidden
            && self.asked.0.is_none()
            && let Some(main_thread) = MainThreadMarker::new()
        {
            self.repair(main_thread);
        }
        let Some(own) = self.find(id) else { return };
        let (id, was_minimized) = (own.guests.id, own.guests.minimized);
        // The user has taken it out of the Dock.
        if !is_hidden && was_minimized && !own.native.isMiniaturized() {
            self.tell(id, Order::Activate);
        }
        self.stage.change(|props| {
            if is_hidden {
                props.hidden.insert(id);
            } else {
                props.hidden.remove(&id);
            }
        });
    }

    /// Where the pointer is now, in the guest's pixels. Not from an event, because that says where
    /// it is in a window, and the window may have moved since.
    pub fn pointer(&self) -> Pointer {
        self.place.pointer(NSEvent::mouseLocation())
    }
}

impl Drop for Apart {
    fn drop(&mut self) {
        self.front.watch(None);
        self.front.set_focus(false);
        self.front.release_all_keys();
        self.stage.change(|props| props.is_over = true);
    }
}

impl Own {
    fn new(
        events: &ActiveEventLoop,
        guests: Guests,
        place: &Desk,
        main_thread: MainThreadMarker,
    ) -> Result<(Self, Screen), Box<dyn Error>> {
        let (width, height) = place.part(&guests).window;
        let attributes = Window::default_attributes()
            .with_title(&guests.title)
            .with_inner_size(PhysicalSize::new(width, height))
            .with_position(PhysicalPosition::new(0, 0))
            .with_decorations(false)
            .with_resizable(false)
            .with_transparent(true)
            .with_visible(false)
            .with_active(false)
            .with_has_shadow(!guests.through);
        let window = events.create_window(attributes)?;
        let native = native_window(&window, main_thread)?;
        // Said explicitly, it also counts for the parts that are transparent.
        native.setIgnoresMouseEvents(guests.through);
        if guests.popup {
            native.setCollectionBehavior(
                NSWindowCollectionBehavior::Transient | NSWindowCollectionBehavior::IgnoresCycle,
            );
        }
        native.setFrame_display(place.frame(whole(&guests)), false);
        let screen = Screen::new(&window, main_thread)?;
        screen.set_transparent(main_thread);
        let own = Self {
            guests,
            window,
            native,
        };
        Ok((own, screen))
    }

    fn set_above_menus(&self, is_above: bool) {
        self.native.setLevel(if is_above {
            NSMainMenuWindowLevel + 1
        } else {
            NSNormalWindowLevel
        });
    }

    fn update(&mut self, guests: Guests, place: &Desk) {
        let old = std::mem::replace(&mut self.guests, guests);
        let new = &self.guests;
        if old.title != new.title {
            self.window.set_title(&new.title);
        }
        if old.minimized != new.minimized {
            if new.minimized {
                self.native.miniaturize(None);
            } else {
                self.native.deminiaturize(None);
            }
        }
        if !new.minimized && whole(&old) != whole(new) {
            self.native.setFrame_display(place.frame(whole(new)), false);
        }
    }
}

#[derive(Default)]
struct Props {
    /// What each window shows. Nothing while it is minimized.
    parts: HashMap<u64, Option<Part>>,
    /// Windows that the drawing thread does not know yet.
    new: Vec<(u64, Screen)>,
    /// Those that are behind others or on another desktop of the Mac.
    hidden: HashSet<u64>,
    is_over: bool,
    has_news: bool,
}

#[derive(Default)]
struct Stage {
    props: Mutex<Props>,
    news: Condvar,
}

struct Shown {
    screen: Screen,
    /// The version of the picture, and how it was cut.
    last: Option<(u64, Part)>,
}

impl Stage {
    fn lock(&self) -> MutexGuard<'_, Props> {
        self.props
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn change(&self, change: impl FnOnce(&mut Props)) {
        let mut props = self.lock();
        change(&mut props);
        props.has_news = true;
        drop(props);
        self.news.notify_one();
    }

    /// Draws all windows until there are none any more.
    fn show(&self, front: &Front, news: &EventLoopProxy<News>) {
        perp_hv::hurry();
        let mut look = Look::default();
        let mut screens: HashMap<u64, Shown> = HashMap::new();
        let mut pointer = None;
        loop {
            let props = self.lock();
            let waited = self
                .news
                .wait_timeout_while(props, LONG, |props| !props.has_news && !props.is_over);
            let mut props = waited.unwrap_or_else(|poisoned| poisoned.into_inner()).0;
            if props.is_over {
                return;
            }
            props.has_news = false;
            let new = std::mem::take(&mut props.new);
            let (parts, hidden) = (props.parts.clone(), props.hidden.clone());
            drop(props);
            screens.extend(
                new.into_iter()
                    .map(|(id, screen)| (id, Shown { screen, last: None })),
            );
            screens.retain(|id, _| parts.contains_key(id));
            front.look(&mut look);
            let wanted = look.is_pointer_visible.then_some(look.pointer_version);
            if pointer != Some(wanted) {
                pointer = Some(wanted);
                // Fails only at the very end.
                let _ = news.send_event(News::Pointer(wanted.map(|_| look.pointer.clone())));
            }
            for (id, shown) in &mut screens {
                let part = parts.get(id).and_then(Option::as_ref);
                let Some(part) = part.filter(|_| !hidden.contains(id)) else {
                    shown.last = None;
                    continue;
                };
                let next = Some((look.picture_version, *part));
                if shown.last != next && shown.screen.draw_part(&look, part) {
                    shown.last = next;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn desk(density: f64) -> Desk {
        Desk {
            size: (1000.0, 600.0),
            free: NSRect::new(NSPoint::new(0.0, 60.0), NSSize::new(1000.0, 510.0)),
            density,
            backing: 2.0,
        }
    }

    fn guests(area: [i32; 4], edges: [i32; 4]) -> Guests {
        Guests {
            area: area.into(),
            edges,
            ..Guests::default()
        }
    }

    #[test]
    fn only_common_windows_have_an_order() {
        assert!(is_same_order(&[1, 2, 3], &[9, 1, 3]));
        assert!(!is_same_order(&[1, 2, 3], &[3, 9, 1]));
        assert!(is_same_order(&[1, 2], &[]));
    }

    #[test]
    fn windows_are_at_the_same_place_on_both_screens() {
        let frame = desk(2.0).frame([20, 100, 400, 300].into());
        assert_eq!(frame.origin, NSPoint::new(10.0, 600.0 - 50.0 - 150.0));
        assert_eq!(frame.size, NSSize::new(200.0, 150.0));
        // The upper left corner of that, for the pointer.
        let pointer = desk(2.0).pointer(NSPoint::new(10.0, 550.0));
        assert_eq!((pointer.x, pointer.y), (20.0, 100.0));
        assert_eq!((pointer.width, pointer.height), (2000.0, 1200.0));
        assert_eq!(desk(2.0).room(), [0, 60, 2000, 1020].into());
        let mode = desk(1.0).mode();
        assert_eq!((mode.width, mode.height), (1000, 600));
        let fills = |area| desk(2.0).is_filled_by(&guests(area, [0; 4]));
        assert!(fills([0, 0, 2000, 1200]));
        assert!(!fills([0, 60, 2000, 1140]));
    }

    #[test]
    fn edges_belong_to_the_window_but_are_not_seen() {
        let mut window = guests([20, 100, 400, 300], [14, 0, 14, 14]);
        let part = desk(2.0).part(&window);
        assert_eq!(part.window, (428, 314));
        assert_eq!(part.start, (6, 100));
        assert_eq!(part.seen, [14.0, 0.0, 414.0, 300.0]);
        assert_eq!(part.radius, 16.0);
        // Each pixel of the guest takes two on the Mac.
        let part = desk(1.0).part(&window);
        assert_eq!((part.window, part.scale), ((856, 628), 2.0));
        assert_eq!(part.seen, [28.0, 0.0, 828.0, 600.0]);
        window.border = 2;
        let part = desk(2.0).part(&window);
        assert_eq!(part.seen, [16.0, 2.0, 412.0, 298.0]);
        assert_eq!((part.window, part.radius), ((428, 314), 14.0));
        window.border = 0;
        window.maximized = true;
        let part = desk(2.0).part(&window);
        assert_eq!((part.window, part.radius), ((400, 300), 0.0));
    }

    #[test]
    fn odd_windows_are_left_out() {
        let is_real = |area| is_real(&guests(area, [0; 4]));
        assert!(is_real([-50, -50, 100, 100]));
        assert!(!is_real([0, 0, 0, 100]));
        assert!(!is_real([0, 0, i32::MAX, 100]));
        assert!(!is_real([i32::MIN, 0, 10, 10]));
        let extreme = guests([-100_000, 0, 16_384, 16_384], [i32::MIN, i32::MAX, 5, 5]);
        assert_eq!(whole(&extreme), [-100_000, -100, 16_389, 16_489].into());
    }

    #[test]
    fn old_news_do_not_take_the_keyboard_away() {
        let now = Instant::now();
        let later = now + Duration::from_millis(600);
        let mut asked = Asked::default();
        assert!(asked.is_over(Some(1), now));
        asked = Asked(Some((2, now)));
        assert!(!asked.is_over(Some(1), now));
        assert!(asked.is_over(Some(2), now));
        assert!(asked.is_over(Some(1), now));
        // The guest may refuse.
        asked = Asked(Some((2, now)));
        assert!(asked.is_over(Some(1), later));
    }

    #[test]
    fn moves_no_more_windows_than_necessary() {
        assert_eq!(change(&[1, 2, 3], &[1, 2, 3]), Change::Nothing);
        assert_eq!(change(&[1, 2, 3], &[1, 3]), Change::Nothing);
        assert_eq!(change(&[1, 2, 3], &[3, 1, 2]), Change::Raise);
        assert_eq!(change(&[1, 2, 3], &[4, 1, 3]), Change::Raise);
        assert_eq!(change(&[1, 2, 3], &[3, 2, 1]), Change::All);
        assert_eq!(change(&[1, 2], &[1, 2, 3]), Change::All);
        assert_eq!(change(&[], &[1]), Change::Raise);
        assert_eq!(change(&[1], &[]), Change::Nothing);
    }
}
