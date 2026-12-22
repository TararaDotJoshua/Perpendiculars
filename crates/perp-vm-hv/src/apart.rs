//! Shows each window of the guest as a window of the Mac.
//!
//! The guest's screen lies exactly on the Mac's main one, so every window is where the guest has it.
//!
//! While the user moves a window, the Mac is ahead: its window follows the hand at once. The guest
//! gets one place of the pointer at a time, and the next one when its picture shows the last. Only
//! such pictures are drawn, because in between, nobody knows where in the picture the window is.
//!
//! The guest's picture has only what can be seen there. So the windows have the same order on both
//! sides, and what one hides there is hidden here as well.

use crate::front::{Front, Pointer};
use crate::window::News;
use objc2::MainThreadMarker;
use objc2::rc::Retained;
use objc2_app_kit::{
    NSAnimatablePropertyContainer, NSAnimationContext, NSApplication, NSEvent,
    NSMainMenuWindowLevel, NSNormalWindowLevel, NSScreen, NSWindow, NSWindowAnimationBehavior,
    NSWindowCollectionBehavior, NSWindowNumberListOptions, NSWindowOrderingMode,
};
use objc2_foundation::{NSPoint, NSRect, NSSize};
use perp_agent_host::{Area, Order, Window as Guests};
use perp_devices::gpu::{Frame, Look, Mode};
use perp_gpu::{Part, Pulse, Screen, differences, native_window};
use std::collections::{HashMap, HashSet, VecDeque};
use std::error::Error;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};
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
/// How long a window takes to become as large as the screen, or small again.
const ZOOM: Duration = Duration::from_millis(200);
/// How long programs take to draw everything again after such a change. Until then, a window shows
/// what it had before: Windows draws them empty at first.
const REDRAW: Duration = Duration::from_millis(150);
/// How long the Mac takes at most to show such a change, also into the Dock or out of it.
const SETTLE: Duration = Duration::from_millis(600);
/// How far the shadow of a window goes, at a density of 1.
const SHADOW: f64 = 48.0;

/// All windows of the guest on the Mac. For the main thread.
pub struct Apart {
    front: Arc<Front>,
    news: EventLoopProxy<News>,
    stage: Arc<Stage>,
    place: Desk,
    windows: HashMap<u64, Own>,
    /// The visible ones from the front to the back, as they are on the Mac if nobody else moved
    /// them.
    order: Vec<u64>,
    /// The same with the empty ones.
    whole_order: Vec<u64>,
    /// Those that Windows has opened, but where their programs have not drawn anything. The user
    /// does not see them so far.
    empty: HashSet<u64>,
    active: Option<u64>,
    /// Which one the Mac's keyboard belongs to.
    key: Option<WindowId>,
    asked: Asked,
    /// Whether the guest knows that the user works in it.
    has_focus: bool,
    /// Whether a window covers everything, also the Mac's menu bar.
    is_filled: bool,
    /// Where the pointer was when its button went down, and all windows.
    press: Option<(Pointer, HashMap<u64, Area>)>,
    /// Until the button is up, the guest moves the window: its program has its own idea of where
    /// that belongs.
    is_theirs: bool,
    drag: Option<Drag>,
    /// Moves that window. Only once for each picture of the Mac's screen: a good mouse is much
    /// faster, and macOS makes whoever wants more wait for several pictures.
    pulse: Option<Pulse>,
    hand: Pointer,
}

/// The user moves a window.
struct Drag {
    id: u64,
    /// From the pointer to the window. Nothing until the guest has shown it.
    offset: Option<(f64, f64)>,
    hand: Pointer,
    /// What the guest knows of the hand.
    sent: Pointer,
    /// Whether the picture does not show that yet.
    is_waiting: bool,
    /// Whether the guest has said something since then.
    is_told: bool,
    /// How often the window was not where the pointer had taken it.
    surprises: u32,
    /// Since when the button is up.
    released: Option<Instant>,
}

impl Drag {
    /// Such a program has its own idea of where its window belongs.
    const MOST_SURPRISES: u32 = 3;

    fn new(id: u64, hand: Pointer, press: &(Pointer, HashMap<u64, Area>), area: Area) -> Self {
        let (pointer, places) = press;
        // A maximized window becomes smaller first, and then it is elsewhere under the pointer.
        let offset = places
            .get(&id)
            .filter(|old| (old.width, old.height) == (area.width, area.height))
            .map(|old| {
                (
                    f64::from(old.left) - pointer.x,
                    f64::from(old.top) - pointer.y,
                )
            });
        Self {
            id,
            offset,
            hand,
            sent: hand,
            is_waiting: true,
            is_told: true,
            surprises: 0,
            released: None,
        }
    }

    /// Where the window is on the Mac.
    fn place(&self, area: Area) -> Area {
        let Some((x, y)) = self.offset else {
            return area;
        };
        Area {
            left: (self.hand.x + x).round() as i32,
            top: (self.hand.y + y).round() as i32,
            ..area
        }
    }

    /// The picture shows the window here, for the pointer that was sent.
    fn learn(&mut self, area: Area) {
        const CLOSE: f64 = 2.0;
        let new = (
            f64::from(area.left) - self.sent.x,
            f64::from(area.top) - self.sent.y,
        );
        let is_close =
            |old: (f64, f64)| (old.0 - new.0).abs() <= CLOSE && (old.1 - new.1).abs() <= CLOSE;
        if self.offset.is_none_or(|old| !is_close(old)) {
            self.surprises += u32::from(self.offset.is_some());
            self.offset = Some(new);
        }
    }

    fn is_behind(&self) -> bool {
        (self.hand.x, self.hand.y) != (self.sent.x, self.sent.y)
    }
}

/// Something that the guest was asked to do, and that its picture should show soon.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Wait {
    since: Instant,
    /// When the guest said that it has done it.
    told: Option<Instant>,
    /// How long after that the picture may stay the same.
    patience: Duration,
}

impl Wait {
    /// How long the guest may say nothing, for example because nothing has moved.
    const SILENCE: Duration = Duration::from_millis(60);
    /// Windows says where a window is before it draws the next picture. That takes up to two
    /// pictures, and one from before may still be on its way. Any later one shows it.
    const EARLIEST: Duration = Duration::from_millis(16);
    /// If only one picture came since, there is no reason for more of them.
    const LATE: Duration = Duration::from_millis(28);

    /// The guest hears where the hand is. Something moves then, so there will be another picture.
    fn for_hand(since: Instant) -> Self {
        Self {
            since,
            told: None,
            patience: Self::SILENCE,
        }
    }

    /// The guest has said something by itself. Maybe the picture already has it.
    fn for_told(told: Instant) -> Self {
        Self {
            since: told,
            told: Some(told),
            patience: Self::LATE,
        }
    }

    /// How much longer to wait, if the last picture came at `pictured`.
    fn rest(&self, pictured: Instant, now: Instant) -> Option<Duration> {
        let end = match self.told {
            None => self.since + Self::SILENCE,
            Some(told) if pictured >= told + Self::EARLIEST => return None,
            Some(told) if pictured > told => told + Self::LATE,
            Some(told) => told + self.patience,
        };
        end.checked_duration_since(now)
            .filter(|rest| !rest.is_zero())
    }
}

struct Own {
    guests: Guests,
    window: Window,
    native: Retained<NSWindow>,
    /// Until when it is on its way to being large, or small again.
    zooms: Option<Instant>,
    /// Until when it is on its way out of the Dock.
    rises: Option<Instant>,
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

/// Hears of the guest's windows on any thread. The main one cannot always listen: macOS stops it
/// while a window is on its way into the Dock.
#[derive(Clone, Default)]
pub struct Ear(Arc<Mutex<Weak<Stage>>>);

impl Ear {
    fn lock(&self) -> MutexGuard<'_, Weak<Stage>> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Nobody can see the guest's windows any more. What comes after that is for the main thread, in
    /// the same order.
    pub fn forget(&self) {
        *self.lock() = Weak::new();
    }

    /// The guest has these windows now, or is about to show them. Returns them if the main thread
    /// should have them right away. Otherwise it gets them when the picture has them.
    pub fn hear(&self, list: Vec<Guests>) -> Option<Vec<Guests>> {
        let stage = self.lock().upgrade();
        match stage {
            Some(stage) => stage.change(|props| props.hear(list, Instant::now())),
            None => Some(list),
        }
    }
}

impl Apart {
    pub fn new(
        front: &Arc<Front>,
        news: &EventLoopProxy<News>,
        ear: &Ear,
        place: Desk,
    ) -> Result<Self, Box<dyn Error>> {
        let stage = Arc::new(Stage::default());
        *ear.lock() = Arc::downgrade(&stage);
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
            news: news.clone(),
            stage,
            place,
            windows: HashMap::new(),
            order: Vec::new(),
            whole_order: Vec::new(),
            empty: HashSet::new(),
            active: None,
            key: None,
            asked: Asked::default(),
            has_focus: false,
            is_filled: false,
            press: None,
            is_theirs: false,
            drag: None,
            pulse: None,
            hand: Pointer::default(),
        })
    }

    pub fn density(&self) -> f64 {
        self.place.density
    }

    /// Whether the user moves a window.
    pub fn is_dragging(&self) -> bool {
        self.drag.is_some()
    }

    /// Whether windows that the picture has are still news.
    pub fn is_curious(&self) -> bool {
        self.stage.lock().is_arranging
    }

    /// The guest has these windows, from the front to the back. Of the new ones, some are still
    /// empty.
    pub fn arrange(
        &mut self,
        events: &ActiveEventLoop,
        list: Vec<Guests>,
        empty: &HashSet<u64>,
        main_thread: MainThreadMarker,
    ) -> Result<(), Box<dyn Error>> {
        let is_here = NSApplication::sharedApplication(main_thread).isActive();
        let list: Vec<Guests> = list.into_iter().filter(is_real).collect();
        let ids: HashSet<u64> = list.iter().map(|guests| guests.id).collect();
        self.active = list
            .iter()
            .find(|guests| guests.active)
            .map(|guests| guests.id);
        self.empty.retain(|id| ids.contains(id));
        self.whole_order = list
            .iter()
            .filter(|guests| !guests.minimized)
            .map(|guests| guests.id)
            .collect();
        let mut new = Vec::new();
        let mut held = Vec::new();
        for guests in list {
            match self.windows.get_mut(&guests.id) {
                Some(own) => {
                    let is_ahead = self
                        .drag
                        .as_ref()
                        .is_some_and(|drag| drag.id == own.guests.id);
                    if let Some(end) = own.update(guests, &self.place, is_ahead) {
                        held.push((own.guests.id, end));
                    }
                }
                // It gets its window when there is something to see.
                None if guests.minimized => {}
                None => {
                    let (own, screen) = Own::new(events, guests, &self.place, main_thread)?;
                    own.set_above_menus(self.is_filled);
                    new.push((own.guests.id, screen));
                    if empty.contains(&own.guests.id) {
                        self.empty.insert(own.guests.id);
                    }
                    self.windows.insert(own.guests.id, own);
                }
            }
        }
        // Before the others go, or macOS picks the next one for the keyboard by itself.
        self.follow_order(is_here, main_thread);
        let gone = |own: &Own| !ids.contains(&own.guests.id);
        if self
            .windows
            .values()
            .any(|own| gone(own) && self.key == Some(own.window.id()))
        {
            self.key = None;
        }
        self.windows.retain(|_, own| !gone(own));
        self.follow_drag(main_thread);
        // Tells the drawing thread where everything is.
        let part = |own: &Own| (!own.guests.minimized).then(|| self.place.part(&own.guests));
        let parts = self
            .windows
            .iter()
            .map(|(id, own)| (*id, part(own)))
            .collect();
        let now = Instant::now();
        let covers = self.covers(now);
        let rises = self.windows.values().filter_map(|own| own.rises);
        let settled = rises.filter(|end| *end > now).max();
        self.stage.change(|props| {
            props.parts = parts;
            props.settled = settled.or(props.settled);
            props.covers = covers;
            if let Some(wait) = &mut props.wait {
                wait.told.get_or_insert_with(Instant::now);
            }
            props.new.extend(new);
            props.hidden.retain(|id| ids.contains(id));
            props.is_fresh = std::mem::take(&mut props.is_arranging);
            props.held.extend(held);
        });
        Ok(())
    }

    /// Gives the windows of the Mac the guest's order, and the right one the keyboard.
    fn follow_order(&mut self, is_here: bool, main_thread: MainThreadMarker) {
        let is_shown = |id: &u64| !self.empty.contains(id);
        let order = self.whole_order.iter().copied().filter(is_shown).collect();
        self.restack(order, is_here);
        let is_true = self.asked.is_over(self.active, Instant::now());
        let rises = self.windows.values().any(Own::rises);
        // Asking macOS for the order takes about as long as one of its pictures.
        if is_true && self.drag.is_none() && !rises {
            self.repair(main_thread);
        }
        if is_here
            && is_true
            && let Some(own) = self.active.and_then(|id| self.windows.get(&id))
            && !own.guests.minimized
            && !own.guests.popup
            && !self.empty.contains(&own.guests.id)
            && !own.rises()
            && self.key != Some(own.window.id())
        {
            own.native.makeKeyWindow();
        }
    }

    /// All windows are where they belong. Unless macOS has seen that differently.
    pub fn settled(&mut self, main_thread: MainThreadMarker) {
        let is_here = NSApplication::sharedApplication(main_thread).isActive();
        self.follow_order(is_here, main_thread);
    }

    /// A window has something to show now, and has drawn it.
    pub fn filled(&mut self, id: u64, main_thread: MainThreadMarker) {
        if self.empty.remove(&id) {
            let is_here = NSApplication::sharedApplication(main_thread).isActive();
            self.follow_order(is_here, main_thread);
        }
    }

    /// The guest has said something about its windows. Maybe the user has taken hold of one, or lets
    /// go of it.
    fn follow_drag(&mut self, main_thread: MainThreadMarker) {
        let guests = |id: u64| self.windows.get(&id).map(|own| &own.guests);
        match &mut self.drag {
            Some(drag) => {
                drag.is_told = true;
                let is_there = guests(drag.id).is_some_and(|guests| !guests.minimized);
                // Without letting go, somebody has pressed Escape.
                let is_moving = guests(drag.id).is_some_and(|guests| guests.moving);
                if !is_there || !is_moving && drag.released.is_none() {
                    self.end_drag();
                }
            }
            None => {
                let moved = self.windows.values().find(|own| own.guests.moving);
                let Some(own) = moved.filter(|own| !own.guests.minimized) else {
                    return;
                };
                let Some(press) = &self.press else { return };
                let (id, area) = (own.guests.id, whole(&own.guests));
                let news = self.news.clone();
                let pulse = Pulse::new(&own.native, main_thread, move || {
                    let _ = news.send_event(News::Refreshed);
                });
                // Without it, the guest moves the window, as if it were not the user.
                let Ok(pulse) = pulse else { return };
                self.pulse = Some(pulse);
                self.drag = Some(Drag::new(id, self.hand, press, area));
                self.stage.change(|props| {
                    props.dragged = Some(id);
                    props.wait = Some(Wait::for_told(Instant::now()));
                });
            }
        }
    }

    /// Puts the window that the user moves where the hand is.
    pub fn show_drag(&self) {
        if let Some(drag) = &self.drag
            && let Some(own) = self.windows.get(&drag.id)
        {
            own.put(drag.place(whole(&own.guests)), &self.place);
        }
    }

    /// The guest knows best again.
    fn end_drag(&mut self) {
        let Some(drag) = self.drag.take() else { return };
        self.pulse = None;
        if let Some(own) = self
            .windows
            .get(&drag.id)
            .filter(|own| !own.guests.minimized)
        {
            own.put(whole(&own.guests), &self.place);
        }
        self.stage.change(|props| {
            props.covers.clear();
            props.dragged = None;
            props.wait = None;
        });
    }

    /// The pointer is here now, or its buttons have changed. Says whether the guest should know at
    /// once. If not, it gets to know later.
    pub fn point(&mut self, pointer: Pointer) -> bool {
        const LEFT: u8 = 1;
        self.hand = pointer;
        let is_held = pointer.buttons & LEFT != 0;
        self.is_theirs &= is_held;
        let is_down = is_held && !self.is_theirs;
        if self.press.is_some() != is_down {
            self.stage.lock().is_pressed = is_down;
        }
        match (&mut self.press, is_down) {
            (None, true) => {
                let place = |own: &Own| (own.guests.id, whole(&own.guests));
                self.press = Some((pointer, self.windows.values().map(place).collect()));
            }
            (Some(_), false) => self.press = None,
            _ => {}
        }
        let Some(drag) = &mut self.drag else {
            return true;
        };
        let is_other = pointer.buttons != drag.hand.buttons;
        drag.hand = pointer;
        if !is_down && drag.released.is_none() {
            drag.released = Some(Instant::now());
        }
        let is_sent = is_other || !drag.is_waiting;
        if is_sent {
            self.send();
        }
        is_sent
    }

    /// The guest is about to hear where the hand is.
    fn send(&mut self) {
        let Some(drag) = &mut self.drag else { return };
        drag.sent = drag.hand;
        (drag.is_waiting, drag.is_told) = (true, false);
        self.stage.change(|props| {
            props.wait = Some(Wait::for_hand(Instant::now()));
        });
    }

    /// The picture shows what the guest was last told about the hand. Says what it should hear next.
    pub fn arrived(&mut self) -> Option<Pointer> {
        /// How long Windows may take to notice that nobody holds the window any more.
        const PATIENCE: Duration = Duration::from_millis(500);
        let drag = self.drag.as_mut()?;
        let own = self.windows.get(&drag.id)?;
        drag.is_waiting = false;
        if drag.is_told && own.guests.moving {
            drag.learn(whole(&own.guests));
        }
        if let Some(released) = drag.released {
            if !own.guests.moving || released.elapsed() >= PATIENCE {
                self.end_drag();
            } else {
                self.stage.change(|props| {
                    props.wait = Some(Wait::for_hand(Instant::now()));
                });
            }
            return None;
        }
        if drag.surprises >= Drag::MOST_SURPRISES {
            let hand = drag.hand;
            self.press = None;
            self.is_theirs = true;
            self.stage.lock().is_pressed = false;
            self.end_drag();
            return Some(hand);
        }
        let next = drag.is_behind().then_some(drag.hand);
        if next.is_some() {
            self.send();
        }
        next
    }

    /// What is in front of each window in the guest's picture, as long as one of the two is elsewhere
    /// on the Mac. Their shadows count as well.
    fn covers(&self, now: Instant) -> HashMap<u64, Vec<Cover>> {
        let shadow = (SHADOW * self.place.density).round() as i32;
        let dragged = self.drag.as_ref().map(|drag| drag.id);
        let mut above: Vec<(&Own, [i32; 4])> = Vec::new();
        let mut covers = HashMap::new();
        for own in self.order.iter().filter_map(|id| self.windows.get(id)) {
            let cover = |(other, area): &(&Own, [i32; 4])| {
                let is_dragged = [own, other]
                    .map(|own| Some(own.guests.id))
                    .contains(&dragged);
                let end = own.arrives(now).max(other.arrives(now));
                (is_dragged || end.is_some()).then_some(Cover {
                    area: *area,
                    end: end.filter(|_| !is_dragged),
                })
            };
            covers.insert(own.guests.id, above.iter().filter_map(cover).collect());
            let Area {
                left,
                top,
                width,
                height,
            } = own.guests.area;
            // Something is behind these, and nobody knows how much of it can be seen.
            if !own.guests.through {
                let area = [
                    left - shadow,
                    top - shadow,
                    left + width + shadow,
                    top + height + shadow,
                ];
                above.push((own, area));
            }
        }
        covers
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

    /// Leaves out those that come out of the Dock. macOS puts them in front by itself, and whoever
    /// asks for that earlier waits until they are there.
    fn restack(&mut self, order: Vec<u64>, is_here: bool) {
        let native = |id: &u64| {
            let own = self.windows.get(id).filter(|own| !own.rises())?;
            Some(&own.native)
        };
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
            native.setAnimationBehavior(NSWindowAnimationBehavior::None);
        } else {
            // It comes and goes like those of the Mac's programs. Without a title bar, macOS would
            // not know that.
            native.setAnimationBehavior(NSWindowAnimationBehavior::DocumentWindow);
        }
        native.setFrame_display(place.frame(whole(&guests)), false);
        let screen = Screen::new(&window, main_thread)?;
        screen.set_transparent(main_thread);
        let own = Self {
            guests,
            window,
            native,
            zooms: None,
            rises: None,
        };
        Ok((own, screen))
    }

    /// Until when it is elsewhere than in the guest's picture, if it is at `now`.
    fn arrives(&self, now: Instant) -> Option<Instant> {
        self.zooms.max(self.rises).filter(|end| *end > now)
    }

    fn rises(&self) -> bool {
        self.rises.is_some_and(|end| Instant::now() < end)
    }

    fn set_above_menus(&self, is_above: bool) {
        self.native.setLevel(if is_above {
            NSMainMenuWindowLevel + 1
        } else {
            NSNormalWindowLevel
        });
    }

    /// Moves the Mac's window to a place of the guest.
    fn put(&self, area: Area, place: &Desk) {
        let frame = place.frame(area);
        if self.native.frame() != frame {
            self.native.setFrame_display(frame, false);
        }
    }

    /// The same, but the user sees how it gets there. Its picture is as large as it will be from the
    /// start, and macOS scales it.
    fn zoom(&self, area: Area, place: &Desk) {
        let frame = place.frame(area);
        NSAnimationContext::beginGrouping();
        NSAnimationContext::currentContext().setDuration(ZOOM.as_secs_f64());
        self.native.animator().setFrame_display(frame, true);
        NSAnimationContext::endGrouping();
    }

    /// If the Mac `is_ahead`, somebody else takes care of its place. Returns until when what the
    /// window has shown so far is better than what it is about to show.
    fn update(&mut self, mut guests: Guests, place: &Desk, is_ahead: bool) -> Option<Instant> {
        // Windows keeps those far away from the screen.
        if guests.minimized {
            (guests.area, guests.edges) = (self.guests.area, self.guests.edges);
            guests.maximized = self.guests.maximized;
        }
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
            self.rises = (!new.minimized).then(|| Instant::now() + SETTLE);
        }
        if new.minimized || is_ahead {
            return None;
        }
        let is_same = whole(&old) == whole(new);
        let now = Instant::now();
        // Windows does it in steps. The way to the first would end there, whatever comes after it.
        let zooms = old.maximized != new.maximized && !old.minimized
            || self.zooms.is_some_and(|end| now < end) && !is_same;
        if zooms {
            self.zooms = Some(now + ZOOM);
            self.zoom(whole(new), place);
        } else if !is_same {
            self.put(whole(new), place);
        }
        if zooms {
            return self.zooms;
        }
        (old.minimized && is_same).then(|| now + REDRAW)
    }
}

/// What one of the guest's windows means for its picture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Layout {
    id: u64,
    area: Area,
    minimized: bool,
    maximized: bool,
    popup: bool,
}

impl From<&Guests> for Layout {
    fn from(guests: &Guests) -> Self {
        Self {
            id: guests.id,
            area: guests.area,
            minimized: guests.minimized,
            maximized: guests.maximized,
            popup: guests.popup,
        }
    }
}

/// What hides a part of a window in the guest's picture, but not on the Mac: one of the two is
/// elsewhere there.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Cover {
    /// Its left, top, right and bottom end.
    area: [i32; 4],
    /// Then they are at the same places again. Nothing if that depends on the user.
    end: Option<Instant>,
}

#[derive(Default)]
struct Props {
    /// What each window shows. Nothing while it is minimized.
    parts: HashMap<u64, Option<Part>>,
    /// Not for windows without any.
    covers: HashMap<u64, Vec<Cover>>,
    /// When no window is on its way out of the Dock any more.
    settled: Option<Instant>,
    /// Until then, the picture may not fit the rest of this.
    wait: Option<Wait>,
    /// What the guest has said about its windows, and when. Its picture is not that far yet.
    told: VecDeque<(Instant, Vec<Guests>)>,
    /// What the last of all these says about the picture.
    layout: Vec<Layout>,
    /// The one that the user moves.
    dragged: Option<u64>,
    /// Whether the left button is down, so that a window that moves is one of those.
    is_pressed: bool,
    /// The first of those is on its way to the main thread, because the picture has it now.
    is_arranging: bool,
    /// It has come back from there, and has not been drawn.
    is_fresh: bool,
    /// Windows that the drawing thread does not know yet.
    new: Vec<(u64, Screen)>,
    /// Those that keep what they show until then.
    held: HashMap<u64, Instant>,
    /// Those that are behind others or on another desktop of the Mac.
    hidden: HashSet<u64>,
    is_over: bool,
    has_news: bool,
}

impl Props {
    /// See [`Ear::hear`].
    fn hear(&mut self, list: Vec<Guests>, now: Instant) -> Option<Vec<Guests>> {
        let layout = list.iter().map(Layout::from).collect();
        let is_new = std::mem::replace(&mut self.layout, layout) != self.layout;
        // The user has taken hold of one. What was before that is over.
        let is_moving = self.is_pressed && list.iter().any(|guests| guests.moving);
        if self.dragged.is_some() || is_moving {
            self.told.clear();
            self.is_arranging = false;
            // The picture may have moved it before the main thread gets to this.
            if self.dragged.is_none() {
                self.wait = Some(Wait::for_told(now));
            }
            return Some(list);
        }
        if !is_new {
            // The picture stays as it is.
            match self.told.back_mut() {
                Some((_, last)) => {
                    *last = list;
                    return None;
                }
                None if !self.is_arranging => return Some(list),
                None => {}
            }
        }
        self.told.push_back((now, list));
        None
    }

    /// The windows of `layouts` that go away, into the Dock, or to another size with an animation:
    /// in what has just been `seen`, or as soon as the picture is that far. It may be already.
    fn leaving(&self, layouts: &[Layout], seen: Option<&[Guests]>) -> HashSet<u64> {
        let stays = |old: &Layout, list: &[Guests]| {
            list.iter()
                .any(|new| new.id == old.id && !new.minimized && new.maximized == old.maximized)
        };
        let leaves = |old: &&Layout| {
            let told = self.told.iter().map(|(_, list)| &**list);
            told.chain(seen).any(|list| !stays(old, list))
        };
        layouts.iter().filter(leaves).map(|old| old.id).collect()
    }

    /// Whether the picture and the windows belong together, as far as anybody knows.
    fn is_calm(&self) -> bool {
        self.told.is_empty()
            && !self.is_arranging
            && !self.is_fresh
            && self.wait.is_none()
            && self.dragged.is_none()
    }

    /// By then, the picture shows what the guest has said, or nobody would see the difference. Some
    /// programs take 120 ms to fill the screen.
    const SURE: Duration = Duration::from_millis(150);

    /// Takes the newest windows that the picture shows. It is from `pictured`, and `is_there` may
    /// know better.
    fn take_seen(
        &mut self,
        pictured: Instant,
        now: Instant,
        is_there: impl Fn(&[Guests]) -> bool,
    ) -> Option<Vec<Guests>> {
        /// Looking takes a moment.
        const MOST: usize = 3;
        let is_seen =
            |(told, _): &&(Instant, _)| Wait::for_told(*told).rest(pictured, now).is_none();
        let count = self.told.iter().take_while(is_seen).count();
        let last = (0..count).rev().take(MOST).find(|index| {
            let (told, list) = &self.told[*index];
            now >= *told + Self::SURE || is_there(list)
        })?;
        self.told.drain(..=last).next_back().map(|(_, list)| list)
    }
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
    /// Whether it has shown anything at all.
    is_drawn: bool,
}

/// A window that Windows has opened, while its program has not drawn anything. What is behind it
/// shows through.
struct Empty {
    before: Arc<dyn Frame>,
    /// Its left, top, right and bottom end.
    area: [i32; 4],
    /// Then the user sees it anyway.
    end: Instant,
    /// The last picture where it was still empty.
    version: u64,
}

impl Empty {
    /// Most programs are much faster.
    const MOST: Duration = Duration::from_millis(400);
    /// How much of it is different then. The title bars of other windows change as well.
    const FILLED: f64 = 0.15;
    /// Shadows of what is behind may change by a little.
    const CLOSE: u8 = 6;

    /// A window that has come after what was on the screen `before`.
    fn new(guests: &Guests, before: &Arc<dyn Frame>, look: &Look, now: Instant) -> Option<Self> {
        let new = Self {
            before: before.clone(),
            area: ends(guests.area),
            end: now + Self::MOST,
            version: look.picture_version,
        };
        (!new.is_filled(look)).then_some(new)
    }

    fn is_filled(&self, look: &Look) -> bool {
        look.frame.as_ref().is_none_or(|frame| {
            differences(&**frame, &*self.before, &[self.area], Self::CLOSE)
                .into_iter()
                .all(|part| part.is_none_or(|part| part >= Self::FILLED))
        })
    }

    fn is_over(&mut self, look: &Look, now: Instant) -> bool {
        let is_new = std::mem::replace(&mut self.version, look.picture_version) != self.version;
        now >= self.end || is_new && self.is_filled(look)
    }
}

/// Whether a window that has grown from `old` to `new` is that large in the picture. Its program may
/// take a while to draw it, and there is something else at its new edge until then.
fn has_grown(old: &Layout, new: &Layout, before: &dyn Frame, now: &dyn Frame) -> bool {
    /// How far to look into the window from there.
    const DEPTH: i32 = 8;
    /// The shadow is there first.
    const CLOSE: u8 = 48;
    const CHANGED: f64 = 0.15;
    let edges = edges(old, new, DEPTH);
    edges.is_empty()
        || differences(now, before, &edges, CLOSE)
            .into_iter()
            .all(|part| part.is_none_or(|part| part >= CHANGED))
}

/// Notices when the picture is ahead of what the guest says about its windows. That happens when
/// Windows stops everybody else while it does something to one.
#[derive(Default)]
struct Doubts {
    /// Until then, the guest may say why.
    end: Option<Instant>,
    /// Windows that have changed without a reason: how often, and until when that is nothing to
    /// wait for.
    odd: HashMap<u64, (u32, Instant)>,
}

impl Doubts {
    /// Only for that long after the user has done something.
    const CARE: Duration = Duration::from_millis(500);
    const PATIENCE: Duration = Duration::from_millis(24);

    /// Compares the edges of the windows in a new picture with those `before`. Hardly any program
    /// draws something else there.
    fn look(&mut self, layouts: &[Layout], before: &dyn Frame, now: &dyn Frame, at: Instant) {
        const CLOSE: u8 = 48;
        const CHANGED: f64 = 0.3;
        /// After the first time without a reason. Twice as long after each further one.
        const PAUSE: Duration = Duration::from_secs(1);
        const MOST: u32 = 6;
        self.odd
            .retain(|id, _| layouts.iter().any(|layout| layout.id == *id));
        let is_calm = |id: &u64| self.odd.get(id).is_none_or(|(_, end)| *end <= at);
        let borders: Vec<(u64, [i32; 4])> = borders(layouts)
            .into_iter()
            .filter(|(id, _)| is_calm(id))
            .collect();
        if borders.is_empty() {
            return;
        }
        let areas: Vec<[i32; 4]> = borders.iter().map(|(_, area)| *area).collect();
        let changes = differences(now, before, &areas, CLOSE);
        let is_changed = |change: &Option<f64>| change.is_some_and(|part| part >= CHANGED);
        let changed: HashSet<u64> = borders
            .iter()
            .zip(changes)
            .filter(|(_, change)| is_changed(change))
            .map(|((id, _), _)| *id)
            .collect();
        for id in changed {
            let times = self.odd.get(&id).map_or(0, |(times, _)| *times);
            self.odd
                .insert(id, (times + 1, at + PAUSE * (1 << times.min(MOST))));
            self.end = Some(at + Self::PATIENCE);
        }
    }

    /// The guest has said something about its windows.
    fn resolve(&mut self) {
        if self.end.take().is_some() {
            self.odd.clear();
        }
    }
}

/// The top and bottom edges of all windows, as far as nothing is in front of them there, each as
/// left, top, right and bottom. A picture that is only half finished may still have one of the two.
/// The windows are in their order from the front to the back.
fn borders(layouts: &[Layout]) -> Vec<(u64, [i32; 4])> {
    const DEPTH: i32 = 8;
    let mut borders = Vec::new();
    let mut above: Vec<[i32; 4]> = Vec::new();
    for layout in layouts.iter().filter(|layout| !layout.minimized) {
        let area = ends(layout.area);
        let [left, top, right, bottom] = area;
        let is_free = |edge: &[i32; 4]| {
            above.iter().all(|other| {
                other[0] >= edge[2]
                    || other[2] <= edge[0]
                    || other[1] >= edge[3]
                    || other[3] <= edge[1]
            })
        };
        let edges = [
            [left, top, right, top.saturating_add(DEPTH)],
            [left, bottom.saturating_sub(DEPTH), right, bottom],
        ];
        if !layout.popup {
            let free = edges.into_iter().filter(is_free);
            borders.extend(free.map(|edge| (layout.id, edge)));
        }
        above.push(area);
    }
    borders
}

/// Its left, top, right and bottom end.
fn ends(area: Area) -> [i32; 4] {
    [
        area.left,
        area.top,
        area.left.saturating_add(area.width),
        area.top.saturating_add(area.height),
    ]
}

/// The new edges of a window that has grown, each as left, top, right and bottom.
fn edges(old: &Layout, new: &Layout, depth: i32) -> Vec<[i32; 4]> {
    if old.minimized || new.minimized {
        return Vec::new();
    }
    let (was, is) = (ends(old.area), ends(new.area));
    let [left, top, right, bottom] = is;
    let mut edges = Vec::new();
    // One that has only moved is elsewhere as a whole.
    if new.area.width > old.area.width {
        if is[0] < was[0] {
            edges.push([left, top, left + depth, bottom]);
        }
        if is[2] > was[2] {
            edges.push([right - depth, top, right, bottom]);
        }
    }
    if new.area.height > old.area.height {
        if is[1] < was[1] {
            edges.push([left, top, right, top + depth]);
        }
        if is[3] > was[3] {
            edges.push([left, bottom - depth, right, bottom]);
        }
    }
    edges
}

impl Stage {
    fn lock(&self) -> MutexGuard<'_, Props> {
        self.props
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn change<T>(&self, change: impl FnOnce(&mut Props) -> T) -> T {
        let mut props = self.lock();
        let result = change(&mut props);
        props.has_news = true;
        drop(props);
        self.news.notify_one();
        result
    }

    /// Draws all windows until there are none any more.
    fn show(&self, front: &Front, news: &EventLoopProxy<News>) {
        perp_hv::hurry();
        let mut look = Look::default();
        let mut screens: HashMap<u64, Shown> = HashMap::new();
        // What was on the screen when everything belonged together.
        let mut before: Option<Arc<dyn Frame>> = None;
        let mut empty: HashMap<u64, Empty> = HashMap::new();
        // Of the windows that the picture showed at last.
        let mut layouts: Vec<Layout> = Vec::new();
        let mut doubts = Doubts::default();
        let mut pointer = None;
        let (mut version, mut pictured) = (None, Instant::now());
        let mut patience = LONG;
        loop {
            let props = self.lock();
            let waited = self
                .news
                .wait_timeout_while(props, patience, |props| !props.has_news && !props.is_over);
            let mut props = waited.unwrap_or_else(|poisoned| poisoned.into_inner()).0;
            if props.is_over {
                return;
            }
            props.has_news = false;
            drop(props);
            front.look(&mut look);
            let now = Instant::now();
            if version.replace(look.picture_version) != Some(look.picture_version) {
                pictured = now;
                let is_touched = || {
                    let touched = front.agent().and_then(|host| host.touched());
                    touched.is_some_and(|ago| ago < Doubts::CARE)
                };
                if let (Some(before), Some(frame)) = (&before, &look.frame)
                    && doubts.end.is_none()
                    && self.lock().is_calm()
                    && is_touched()
                {
                    doubts.look(&layouts, &**before, &**frame, now);
                }
            }
            // From here on, this is newer than the picture, and never the other way round.
            let mut props = self.lock();
            // One after the other, or the main thread would take the second for old news.
            let seen = if props.is_arranging {
                None
            } else {
                props.take_seen(pictured, now, |list| {
                    let (Some(before), Some(frame)) = (&before, &look.frame) else {
                        return true;
                    };
                    list.iter().map(Layout::from).all(|new| {
                        let mut layouts = layouts.iter();
                        let old = layouts.find(|old| old.id == new.id);
                        old.is_none_or(|old| has_grown(old, &new, &**before, &**frame))
                    })
                })
            };
            // The main thread has what the picture showed until now, not more.
            let leaving = props.leaving(&layouts, seen.as_deref());
            if !props.told.is_empty() || seen.is_some() {
                doubts.resolve();
            }
            doubts.end.take_if(|end| *end <= now);
            if let Some(seen) = &seen {
                layouts = seen.iter().map(Layout::from).collect();
            } else if props.told.is_empty() && layouts != props.layout {
                layouts.clone_from(&props.layout);
            }
            props.is_arranging |= seen.is_some();
            let is_fresh = std::mem::take(&mut props.is_fresh);
            let wait = props.wait;
            let next = props.told.front().map(|(told, _)| Wait::for_told(*told));
            let sure = props.told.front().map(|(told, _)| *told + Props::SURE);
            // The next one has to wait for the main thread, and that wakes this one.
            let (next, sure) = if props.is_arranging {
                (None, None)
            } else {
                (next, sure)
            };
            let rest = |wait: Option<Wait>| wait.and_then(|wait| wait.rest(pictured, now));
            let is_early = rest(wait).is_some()
                || props.is_arranging
                || !props.told.is_empty()
                || doubts.end.is_some();
            patience = rest(wait)
                .into_iter()
                .chain(rest(next))
                .chain(sure.map(|sure| sure.saturating_duration_since(now)))
                .chain(doubts.end.map(|end| end - now))
                .fold(LONG, Duration::min);
            let new = std::mem::take(&mut props.new);
            let (parts, hidden) = (props.parts.clone(), props.hidden.clone());
            if props.settled.take_if(|end| *end <= now).is_some() {
                let _ = news.send_event(News::Settled);
            }
            if let Some(end) = props.settled {
                patience = patience.min(end - now);
            }
            let dragged = props.dragged;
            props.covers.retain(|id, covers| {
                covers.retain(|cover| cover.end.is_none_or(|end| end > now));
                !covers.is_empty() || dragged == Some(*id)
            });
            for end in props
                .covers
                .values()
                .flatten()
                .filter_map(|cover| cover.end)
            {
                patience = patience.min(end - now);
            }
            let covers = props.covers.clone();
            props.held.retain(|_, end| *end > now);
            let held = props.held.clone();
            drop(props);
            let ends = held.values().chain(empty.values().map(|empty| &empty.end));
            // Those that are over get their turn with the next picture.
            for end in ends.filter(|end| **end > now) {
                patience = patience.min(end.saturating_duration_since(now));
            }
            if let Some(seen) = seen {
                let mut ids = HashSet::new();
                let is_new = |guests: &&Guests| {
                    !guests.minimized && !guests.popup && !parts.contains_key(&guests.id)
                };
                if let Some(before) = &before {
                    for guests in seen.iter().filter(is_new) {
                        if let Some(new) = Empty::new(guests, before, &look, now) {
                            ids.insert(guests.id);
                            empty.insert(guests.id, new);
                        }
                    }
                }
                let _ = news.send_event(News::Seen(seen, ids));
            }
            screens.extend(new.into_iter().map(|(id, screen)| {
                let shown = Shown {
                    screen,
                    last: None,
                    is_drawn: false,
                };
                (id, shown)
            }));
            screens.retain(|id, _| parts.contains_key(id));
            let wanted = look.is_pointer_visible.then_some(look.pointer_version);
            if pointer != Some(wanted) {
                pointer = Some(wanted);
                // Fails only at the very end.
                let _ = news.send_event(News::Pointer(wanted.map(|_| look.pointer.clone())));
            }
            // The picture and what is known of the windows do not belong together now.
            if is_early && !is_fresh {
                continue;
            }
            for (id, shown) in &mut screens {
                let part = parts.get(id).and_then(Option::as_ref);
                match (part, covers.get(id)) {
                    (Some(part), Some(covers)) => {
                        let covers: Vec<_> = covers.iter().map(|cover| cover.area).collect();
                        // Elsewhere, it had something else there.
                        let is_same = shown.last.is_some_and(|(_, old)| old == *part);
                        let before = before.as_deref().filter(|_| is_same);
                        shown.screen.keep(&look, before, part, &covers);
                    }
                    _ if shown.screen.forget() => shown.last = None,
                    _ => {}
                }
                let Some(part) = part.filter(|_| !hidden.contains(id)) else {
                    shown.last = None;
                    continue;
                };
                let is_kept = held.contains_key(id) || leaving.contains(id);
                if is_kept && shown.is_drawn {
                    continue;
                }
                let next = Some((look.picture_version, *part));
                if shown.last != next && shown.screen.draw_part(&look, part) {
                    shown.last = next;
                    shown.is_drawn = true;
                }
            }
            before.clone_from(&look.frame);
            empty.retain(|id, empty| {
                let is_over = empty.is_over(&look, now);
                if is_over {
                    let _ = news.send_event(News::Filled(*id));
                }
                !is_over
            });
            if wait.is_some() && rest(wait).is_none() {
                // Unless there is something else to wait for by now.
                self.lock().wait.take_if(|now| Some(*now) == wait);
                let _ = news.send_event(News::Arrived);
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
    fn a_window_stays_where_the_hand_holds_it() {
        let at = |x: f64, y: f64| Pointer {
            x,
            y,
            ..Pointer::default()
        };
        let area = |left, top| Area::from([left, top, 400, 300]);
        let press = (at(150.0, 110.0), HashMap::from([(7, area(100, 100))]));
        let mut drag = Drag::new(7, at(180.0, 120.0), &press, area(120, 105));
        assert_eq!(drag.place(area(120, 105)), area(130, 110));
        // What the guest expects, almost.
        drag.learn(area(131, 110));
        assert_eq!(
            (drag.place(area(131, 110)), drag.surprises),
            (area(130, 110), 0)
        );
        assert!(!drag.is_behind());
        drag.hand = at(500.0, 120.0);
        assert!(drag.is_behind());
        assert_eq!(drag.place(area(131, 110)), area(450, 110));
        // It sticks to something.
        drag.learn(area(0, 110));
        assert_eq!(
            (drag.place(area(0, 110)), drag.surprises),
            (area(320, 110), 1)
        );
        // One that was maximized has another size now.
        let drag = Drag::new(7, at(180.0, 120.0), &press, [50, 60, 200, 100].into());
        assert_eq!(
            drag.place([50, 60, 200, 100].into()),
            [50, 60, 200, 100].into()
        );
    }

    #[test]
    fn waits_for_the_picture_that_shows_it() {
        let since = Instant::now();
        let after = |milliseconds| since + Duration::from_millis(milliseconds);
        let rest = |wait: Wait, pictured, now| {
            let rest = wait.rest(after(pictured), after(now));
            rest.map(|rest| rest.as_millis())
        };
        let mut wait = Wait::for_hand(since);
        assert_eq!(rest(wait, 5, 10), Some(50));
        assert_eq!(rest(wait, 5, 60), None);
        wait.told = Some(after(2));
        assert_eq!(rest(wait, 0, 10), Some(52));
        // This one may be from before.
        assert_eq!(rest(wait, 10, 10), Some(20));
        assert_eq!(rest(wait, 10, 30), None);
        assert_eq!(rest(wait, 18, 18), None);
        // If nothing else comes, the picture had it already.
        let wait = Wait::for_told(since);
        assert_eq!(rest(wait, 0, 10), Some(18));
        assert_eq!(rest(wait, 0, 28), None);
    }

    #[test]
    fn windows_come_when_the_picture_has_them() {
        let start = Instant::now();
        let after = |milliseconds| start + Duration::from_millis(milliseconds);
        let list = |id| {
            vec![Guests {
                id,
                ..Guests::default()
            }]
        };
        let mut props = Props::default();
        props
            .told
            .extend([(start, list(1)), (after(8), list(2)), (after(20), list(3))]);
        let yes = |_: &[Guests]| true;
        assert_eq!(props.take_seen(after(10), after(10), yes), None);
        assert_eq!(props.take_seen(after(25), after(25), yes), Some(list(2)));
        assert_eq!(props.told.len(), 1);
        assert_eq!(props.take_seen(after(25), after(48), yes), Some(list(3)));
        assert_eq!(props.take_seen(after(60), after(60), yes), None);
        // The picture is not that far, whatever the time says.
        props
            .told
            .extend([(start, list(1)), (after(8), list(2)), (after(9), list(3))]);
        let first = |list: &[Guests]| list[0].id == 1;
        assert_eq!(props.take_seen(after(40), after(40), first), Some(list(1)));
        assert_eq!(props.take_seen(after(40), after(40), first), None);
        assert_eq!(props.take_seen(after(40), after(157), first), None);
        assert_eq!(props.take_seen(after(40), after(159), first), Some(list(3)));
    }

    #[test]
    fn windows_that_leave_keep_what_they_show() {
        let window = |id, minimized| Guests {
            id,
            minimized,
            ..Guests::default()
        };
        let all = [window(1, false), window(2, false), window(3, false)];
        let layouts = all.each_ref().map(Layout::from);
        let mut props = Props::default();
        props.told.push_back((Instant::now(), all.to_vec()));
        assert!(props.leaving(&layouts, None).is_empty());
        // One is gone then, and another one is in the Dock.
        let next = vec![window(2, true), window(3, false)];
        let both = HashSet::from([1, 2]);
        assert_eq!(props.leaving(&layouts, Some(&next)), both);
        props.told.push_back((Instant::now(), next));
        assert_eq!(props.leaving(&layouts, None), both);
    }

    #[test]
    fn only_windows_that_grow_have_new_edges() {
        let layout = |area: [i32; 4]| Layout {
            id: 7,
            area: area.into(),
            minimized: false,
            maximized: false,
            popup: false,
        };
        let old = layout([100, 100, 400, 300]);
        let edges = |area| edges(&old, &layout(area), 8);
        assert_eq!(edges([100, 100, 500, 300]), [[592, 100, 600, 400]]);
        assert_eq!(edges([50, 100, 450, 300]), [[50, 100, 58, 400]]);
        assert_eq!(edges([0, 0, 1000, 600]).len(), 4);
        assert!(edges([200, 200, 400, 300]).is_empty());
        assert!(edges([100, 100, 300, 200]).is_empty());
    }

    #[test]
    fn covered_edges_say_nothing() {
        let layout = |id, area: [i32; 4]| Layout {
            id,
            area: area.into(),
            minimized: id == 1,
            maximized: false,
            popup: id == 2,
        };
        let layouts = [
            layout(1, [0, 0, 1000, 1000]),
            layout(2, [0, 0, 100, 100]),
            layout(3, [200, 200, 100, 100]),
            layout(4, [250, 100, 300, 300]),
            layout(5, [50, 50, 300, 300]),
            layout(6, [260, 260, 300, 300]),
        ];
        assert_eq!(
            borders(&layouts),
            [
                (3, [200, 200, 300, 208]),
                (3, [200, 292, 300, 300]),
                (4, [250, 100, 550, 108]),
                (4, [250, 392, 550, 400]),
                (6, [260, 552, 560, 560]),
            ]
        );
    }

    #[test]
    fn only_what_changes_the_picture_waits_for_it() {
        let now = Instant::now();
        let window = |left: i32, active| Guests {
            id: 7,
            active,
            moving: true,
            ..guests([left, 0, 400, 300], [0; 4])
        };
        let mut props = Props::default();
        assert_eq!(props.hear(vec![window(0, false)], now), None);
        // Something else about it, before anybody has seen it.
        assert_eq!(props.hear(vec![window(0, true)], now), None);
        assert_eq!(props.told, [(now, vec![window(0, true)])]);
        props.told.clear();
        let list = vec![window(0, false)];
        assert_eq!(props.hear(list.clone(), now), Some(list));
        // The main thread has something else to do first.
        props.is_arranging = true;
        assert_eq!(props.hear(vec![window(0, true)], now), None);
        // The user moves it.
        props.is_pressed = true;
        let list = vec![window(9, true)];
        assert_eq!(props.hear(list.clone(), now), Some(list));
        assert!(props.told.is_empty() && !props.is_arranging);
        assert_eq!(props.wait, Some(Wait::for_told(now)));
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
