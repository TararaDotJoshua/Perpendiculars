//! The machine's window: shows the picture, and passes on the keyboard and the pointer.

use crate::apart::{Apart, Desk, Ear};
use crate::front::{Front, Pointer};
use crate::keys;
use crate::shortcuts::{Shortcuts, Step};
use crate::stage::Stage;
use objc2::MainThreadMarker;
use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy};
use objc2_foundation::{NSActivityOptions, NSProcessInfo, ns_string};
use perp_agent_host::{Order, PointerWatcher, Watcher};
use perp_devices::gpu::{self, Mode};
use perp_gpu::{Cursor, Placement, Screen};
use std::collections::HashSet;
use std::error::Error;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, Instant};
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalPosition};
use winit::event::{ElementState, MouseButton, MouseScrollDelta, StartCause, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::PhysicalKey;
use winit::platform::macos::{ActivationPolicy, EventLoopBuilderExtMacOS};
use winit::window::{Window, WindowId};

/// How long the window keeps its size before the guest hears about it.
const SETTLED: Duration = Duration::from_millis(300);
/// How long the guest's windows may take before all that it shows comes in one.
const PATIENCE: Duration = Duration::from_secs(1);
/// macOS changes the pointer without saying so, so it hears about it again. While many windows show
/// something new, that takes up to 23 ms each time, and nothing else can happen meanwhile.
const CURSOR_AGAIN: Duration = Duration::from_millis(100);

pub struct Look {
    pub title: String,
    pub size: (u32, u32),
    /// Whether the window is there from the start. [`WindowControl::show`] can open it later.
    pub is_visible: bool,
    /// Whether the guest should draw every pixel of a Retina screen.
    pub is_retina: bool,
    /// Whether each of the guest's windows should be one of the Mac.
    pub is_apart: bool,
    /// Whether the left Command key is Control for the guest.
    pub has_mac_shortcuts: bool,
    /// Whether closing the window leaves the machine alone, instead of asking it to shut down.
    pub keeps_running: bool,
}

/// Opens the window from any thread.
pub struct WindowControl(EventLoopProxy<News>);

impl WindowControl {
    pub fn show(&self) {
        // Fails only at the very end.
        let _ = self.0.send_event(News::Show);
    }

    pub fn set_retina(&self, is_retina: bool) {
        let _ = self.0.send_event(News::Retina(is_retina));
    }

    /// Whether the guest's windows are each a window of the Mac.
    pub fn set_apart(&self, is_apart: bool) {
        let _ = self.0.send_event(News::Apart(is_apart));
    }

    pub fn set_mac_shortcuts(&self, is_on: bool) {
        let _ = self.0.send_event(News::MacShortcuts(is_on));
    }

    /// As if the Mac's pointer were here, in the guest's pixels.
    pub fn pointer(&self, pointer: Pointer) {
        let _ = self.0.send_event(News::Hand(pointer));
    }

    /// As if somebody pressed or let go of this key of the Mac.
    pub fn key(&self, usage: u8, pressed: bool) {
        let _ = self.0.send_event(News::Key(usage, pressed));
    }
}

#[derive(Debug)]
pub enum News {
    Show,
    /// What the Mac should show as the pointer. If nothing, the picture has it, if anything.
    Pointer(Option<gpu::Pointer>),
    /// The same from the agent, which knows it even if the graphics card does not.
    AgentPointer(Option<gpu::Pointer>),
    Retina(bool),
    Apart(bool),
    MacShortcuts(bool),
    Key(u8, bool),
    Hand(Pointer),
    /// The Mac's screen has taken a picture, while the user moves a window.
    Refreshed,
    /// The guest's picture shows where the user has moved a window to.
    Arrived,
    /// All of the guest's windows, from the front to the back. Nothing if they cannot be seen.
    Windows(Option<Vec<perp_agent_host::Window>>),
    /// These windows are in the picture now. Some of them are empty so far.
    Seen(Vec<perp_agent_host::Window>, HashSet<u64>),
    /// The Mac has finished showing how windows change.
    Settled,
    /// This one is not empty any more.
    Filled(u64),
    Ended(ExitCode),
}

/// Takes care of the window until `machine`, which runs on its own thread, returns.
pub fn run(
    look: Look,
    front: Arc<Front>,
    ready: impl FnOnce(WindowControl),
    machine: impl FnOnce() -> ExitCode + Send + 'static,
) -> Result<ExitCode, Box<dyn Error>> {
    // Otherwise macOS slows the machine down to almost nothing while its window is covered.
    let _activity = NSProcessInfo::processInfo().beginActivityWithOptions_reason(
        NSActivityOptions::UserInitiatedAllowingIdleSystemSleep
            | NSActivityOptions::LatencyCritical,
        ns_string!("running a virtual machine"),
    );
    let mut events = EventLoop::<News>::with_user_event();
    // Without a menu, Command-Q and the like reach the guest.
    events.with_default_menu(false);
    if !look.is_visible {
        // Not in the Dock, and nobody loses the keyboard.
        events.with_activation_policy(ActivationPolicy::Accessory);
        events.with_activate_ignoring_other_apps(false);
    }
    let events = events.build()?;
    ready(WindowControl(events.create_proxy()));
    let done = events.create_proxy();
    std::thread::Builder::new()
        .name("machine".into())
        .spawn(move || {
            let _ = done.send_event(News::Ended(machine()));
        })?;
    let mut app = App {
        is_wanted: look.is_visible,
        size: look.size,
        shortcuts: Shortcuts::new(look.has_mac_shortcuts),
        look,
        front,
        news: events.create_proxy(),
        view: None,
        desk: None,
        apart: None,
        expected: None,
        comes_forward: false,
        shape: None,
        agent_shape: None,
        is_watched: false,
        cursor: None,
        cursor_set: None,
        pointer: Pointer::default(),
        buttons: 0,
        ear: Ear::default(),
        wheel: 0.0,
        resized: None,
        exit: ExitCode::FAILURE,
        error: None,
    };
    events.run_app(&mut app)?;
    match app.error {
        Some(error) => Err(error),
        None => Ok(app.exit),
    }
}

/// Whether the program has an icon in the Dock, which only makes sense with a window.
fn set_in_dock(is_there: bool) {
    let policy = if is_there {
        NSApplicationActivationPolicy::Regular
    } else {
        NSApplicationActivationPolicy::Accessory
    };
    if let Some(main_thread) = MainThreadMarker::new() {
        NSApplication::sharedApplication(main_thread).setActivationPolicy(policy);
    }
}

struct View {
    window: Window,
    stage: Arc<Stage>,
}

struct App {
    look: Look,
    is_wanted: bool,
    size: (u32, u32),
    front: Arc<Front>,
    news: EventLoopProxy<News>,
    view: Option<View>,
    /// The guest's screen on the Mac's, if its windows should be by themselves.
    desk: Option<Desk>,
    /// Those windows, instead of the view, while the guest shows them.
    apart: Option<Apart>,
    /// Since when there is nothing to see, because these windows are about to come.
    expected: Option<Instant>,
    /// Whether they should then be in front of other programs.
    comes_forward: bool,
    /// The guest's pointer, if the Mac should draw it.
    shape: Option<gpu::Pointer>,
    /// The same from the agent, which goes first.
    agent_shape: Option<gpu::Pointer>,
    /// Whether the agent knows that the user sees the guest's screen.
    is_watched: bool,
    /// It as the Mac's, and for how many pixels in a point it was made.
    cursor: Option<(Cursor, f64)>,
    /// When macOS has last been told about it.
    cursor_set: Option<Instant>,
    pointer: Pointer,
    /// The ones that were down at last.
    buttons: u8,
    ear: Ear,
    shortcuts: Shortcuts,
    /// Parts of a wheel step that the guest has not seen yet.
    wheel: f64,
    /// Since when the window has its size, if the guest does not know it.
    resized: Option<Instant>,
    exit: ExitCode,
    error: Option<Box<dyn Error>>,
}

/// Places a picture as large as fits, in the middle.
pub fn fit(picture: (u32, u32), window: (u32, u32)) -> Placement {
    let [width, height] = [picture.0, picture.1].map(|side| f64::from(side.max(1)));
    let (across, down) = (f64::from(window.0), f64::from(window.1));
    let scale = (across / width).min(down / height);
    Placement {
        window,
        scale,
        left: ((across - width * scale) / 2.0).floor(),
        top: ((down - height * scale) / 2.0).floor(),
    }
}

impl View {
    fn new(app: &App, events: &ActiveEventLoop) -> Result<Self, Box<dyn Error>> {
        let attributes = Window::default_attributes()
            .with_title(&app.look.title)
            .with_inner_size(LogicalSize::new(app.size.0, app.size.1))
            .with_min_inner_size(LogicalSize::new(320, 240));
        set_in_dock(true);
        let window = events.create_window(attributes)?;
        let main_thread = MainThreadMarker::new().ok_or("this is not the main thread")?;
        let screen = Screen::new(&window, main_thread)?;
        let stage = Arc::new(Stage::default());
        stage.set_size(window.inner_size());
        let (front, news) = (app.front.clone(), app.news.clone());
        std::thread::Builder::new().name("screen".into()).spawn({
            let stage = stage.clone();
            move || stage.show(&front, screen, &news)
        })?;
        app.front.watch(Some(Arc::new({
            let stage = stage.clone();
            move || stage.change(|_| ())
        })));
        Ok(Self { window, stage })
    }
}

impl App {
    fn fail(&mut self, events: &ActiveEventLoop, error: Box<dyn Error>) {
        self.error = Some(error);
        events.exit();
    }

    fn close(&mut self) {
        if let Some(view) = self.view.take() {
            self.front.watch(None);
            self.front.set_focus(false);
            view.stage.change(|props| props.is_over = true);
        }
    }

    /// Shows the guest's windows by themselves from now on, or all together in one, as the person
    /// wants it.
    fn choose_view(&mut self, events: &ActiveEventLoop) {
        let main_thread = MainThreadMarker::new();
        let desk = main_thread
            .filter(|_| self.look.is_apart && self.is_wanted)
            .and_then(|main_thread| Desk::new(self.look.is_retina, main_thread));
        if desk == self.desk {
            return;
        }
        let Some(host) = self.front.agent().cloned() else {
            return;
        };
        self.desk = desk;
        self.expected = None;
        self.close_apart();
        if let Some(desk) = desk {
            let (news, ear) = (self.news.clone(), self.ear.clone());
            let watcher: Watcher = Arc::new(move |windows| {
                let windows = match windows {
                    Some(windows) => match ear.hear(windows.to_vec()) {
                        Some(windows) => Some(windows),
                        None => return,
                    },
                    None => {
                        ear.forget();
                        None
                    }
                };
                let _ = news.send_event(News::Windows(windows));
            });
            if self.view.is_none() && host.is_connected() {
                self.expected = Some(Instant::now());
                self.set_alarm(events);
            }
            host.watch_windows(Some(watcher), Some(desk.room()));
        } else {
            host.watch_windows(None, None);
            if let Some(view) = &self.view {
                self.resize_guest(view);
            }
        }
        self.show_view(events);
    }

    /// Opens the window with all that the guest shows, unless there is something else to see.
    fn show_view(&mut self, events: &ActiveEventLoop) {
        if !self.is_wanted || self.view.is_some() || self.apart.is_some() || self.expected.is_some()
        {
            return;
        }
        match View::new(self, events) {
            Ok(view) => {
                self.resize_guest(&view);
                self.view = Some(view);
            }
            Err(error) => self.fail(events, error),
        }
    }

    fn close_apart(&mut self) {
        if self.apart.take().is_some() {
            self.cursor = None;
        }
    }

    /// Has `new_events` called when something is due.
    fn set_alarm(&self, events: &ActiveEventLoop) {
        let settled = self.resized.map(|since| since + SETTLED);
        let late = self.expected.map(|since| since + PATIENCE);
        let next = settled.into_iter().chain(late).min();
        events.set_control_flow(next.map_or(ControlFlow::Wait, ControlFlow::WaitUntil));
    }

    /// Shows these windows of the guest, or all that it shows in one, if they cannot be seen: before
    /// somebody signs in, or when Windows asks for the administrator.
    fn set_windows(
        &mut self,
        events: &ActiveEventLoop,
        windows: Option<Vec<perp_agent_host::Window>>,
    ) {
        self.expected = None;
        let comes_forward = std::mem::take(&mut self.comes_forward);
        let result = match (windows, self.desk, MainThreadMarker::new()) {
            (Some(windows), Some(desk), Some(main_thread)) => {
                self.close();
                let result = self.show_apart(events, desk, windows, main_thread);
                if let Some(apart) = self.apart.as_ref().filter(|_| comes_forward) {
                    apart.show(main_thread);
                }
                result
            }
            _ => {
                self.close_apart();
                self.show_view(events);
                Ok(())
            }
        };
        if let Err(error) = result {
            self.fail(events, error);
        }
    }

    fn show_apart(
        &mut self,
        events: &ActiveEventLoop,
        desk: Desk,
        windows: Vec<perp_agent_host::Window>,
        main_thread: MainThreadMarker,
    ) -> Result<(), Box<dyn Error>> {
        if let Some(apart) = &mut self.apart {
            return apart.arrange(events, windows, &HashSet::new(), main_thread);
        }
        set_in_dock(true);
        self.cursor = None;
        let mut apart = Apart::new(&self.front, &self.news, &self.ear, desk)?;
        let result = apart.arrange(events, windows, &HashSet::new(), main_thread);
        self.apart = Some(apart);
        result
    }

    /// What the guest should draw for the window.
    fn mode(&self, view: &View) -> Mode {
        let density = view.window.scale_factor();
        if self.look.is_retina && density > 1.0 {
            let size = view.window.inner_size();
            return Mode {
                density,
                ..Mode::plain(size.width, size.height)
            };
        }
        Mode::plain(self.size.0, self.size.1)
    }

    /// Has the guest draw what fits into the window. While its windows are meant to be apart, it
    /// keeps the size of the Mac's screen, because this is only for a moment.
    fn resize_guest(&self, view: &View) {
        if self.desk.is_none() {
            self.front.resize(self.mode(view));
        }
    }

    /// The Mac draws the guest's pointer, so that it is never behind the hand.
    fn renew_cursor(&mut self) {
        self.cursor = None;
        self.show_cursor();
    }

    /// Lets the agent know when the user starts or stops seeing the guest's screen.
    fn watch_screen(&mut self) {
        let is_watched = self.view.is_some() || self.apart.is_some();
        if is_watched == self.is_watched {
            return;
        }
        let Some(host) = self.front.agent() else {
            return;
        };
        self.is_watched = is_watched;
        self.agent_shape = None;
        let news = self.news.clone();
        let watcher: PointerWatcher = Arc::new(move |shape| {
            let pointer = shape.and_then(|shape| {
                Some(gpu::Pointer {
                    width: shape.width,
                    height: shape.height,
                    pixels: shape.pixels()?,
                    hot: shape.hot.into(),
                })
            });
            let _ = news.send_event(News::AgentPointer(pointer));
        });
        host.watch_screen(is_watched.then_some(watcher));
    }

    fn show_cursor(&mut self) {
        let Some(main_thread) = MainThreadMarker::new() else {
            return;
        };
        // How many pixels of the guest there are in a point of the Mac.
        let scale = match (&self.apart, &self.view) {
            (Some(apart), _) => apart.density(),
            (None, Some(view)) => {
                let window = view.window.inner_size();
                let place = fit(view.stage.lock().picture, (window.width, window.height));
                view.window.scale_factor() / place.scale
            }
            (None, None) => return,
        };
        if !self.is_inside() {
            Cursor::arrow().set(main_thread);
            return;
        }
        if self.cursor.as_ref().is_none_or(|(_, old)| *old != scale) {
            // The guest draws its own, or there is none.
            let cursor = self
                .agent_shape
                .as_ref()
                .or(self.shape.as_ref())
                .and_then(|shape| Cursor::new(shape, scale))
                .or_else(Cursor::invisible);
            self.cursor = cursor.map(|cursor| (cursor, scale));
        }
        let is_recent = |set: Instant| set.elapsed() < CURSOR_AGAIN;
        let can_wait = self.apart.is_some() && self.cursor_set.is_some_and(is_recent);
        if let Some((cursor, _)) = &self.cursor
            && !(can_wait && cursor.is_set(main_thread))
        {
            cursor.set(main_thread);
            self.cursor_set = Some(Instant::now());
        }
    }

    fn key(&mut self, usage: u8, pressed: bool) {
        let steps = self.shortcuts.key(usage, pressed, self.apart.is_some());
        self.take(steps);
    }

    fn take(&self, steps: Vec<Step>) {
        for step in steps {
            match (step, &self.apart, MainThreadMarker::new()) {
                (Step::Key(usage, pressed), ..) => self.front.key(usage, pressed),
                (Step::Close, Some(apart), _) => apart.tell_key(Order::Close),
                (Step::Minimize, Some(apart), _) => apart.tell_key(Order::Minimize),
                (Step::Hide, _, Some(main_thread)) => {
                    NSApplication::sharedApplication(main_thread).hide(None);
                }
                _ => {}
            }
        }
    }

    /// The keyboard belongs to another program now.
    fn release_keys(&mut self) {
        self.shortcuts.release_all();
        self.front.release_all_keys();
    }

    fn is_inside(&self) -> bool {
        (0.0..self.pointer.width).contains(&self.pointer.x)
            && (0.0..self.pointer.height).contains(&self.pointer.y)
    }

    /// The pointer is somewhere on the screen that the guest's windows share with the Mac's.
    fn point(&mut self, pointer: Pointer) {
        self.pointer = pointer;
        // It looks the same until the user lets go.
        if !self.apart.as_ref().is_some_and(Apart::is_dragging) {
            self.show_cursor();
        }
        self.tell_pointer();
    }

    fn tell_pointer(&mut self) {
        let pointer = self.pointer;
        if self.apart.is_some()
            && std::mem::replace(&mut self.buttons, pointer.buttons) != pointer.buttons
            && let Some(host) = self.front.agent()
        {
            host.hurry();
        }
        if self.apart.as_mut().is_none_or(|apart| apart.point(pointer)) {
            self.front.pointer(pointer);
        }
    }

    fn move_pointer(&mut self, position: PhysicalPosition<f64>) {
        if let Some(apart) = &self.apart {
            let buttons = self.pointer.buttons;
            self.point(Pointer {
                buttons,
                ..apart.pointer()
            });
            return;
        }
        let Some(view) = &self.view else { return };
        let window = view.window.inner_size();
        let (width, height) = view.stage.lock().picture;
        let place = fit((width, height), (window.width, window.height));
        let was_inside = self.is_inside();
        self.pointer.x = (position.x - place.left) / place.scale;
        self.pointer.y = (position.y - place.top) / place.scale;
        (self.pointer.width, self.pointer.height) = (width.into(), height.into());
        let is_inside = self.is_inside();
        let sent = is_inside.then(|| ((self.pointer.x, self.pointer.y), Instant::now()));
        view.stage.lock().hand = sent;
        if is_inside != was_inside {
            view.stage.change(|_| ());
        }
        // Each time, because macOS changes it without saying so.
        self.show_cursor();
        self.front.pointer(self.pointer);
    }

    fn scroll(&mut self, delta: MouseScrollDelta) {
        const PIXELS_PER_STEP: f64 = 40.0;
        self.wheel += match delta {
            MouseScrollDelta::LineDelta(_, lines) => lines.into(),
            MouseScrollDelta::PixelDelta(distance) => distance.y / PIXELS_PER_STEP,
        };
        let steps = self.wheel.trunc().clamp(-127.0, 127.0);
        if steps != 0.0 {
            let control = self.shortcuts.control();
            self.take(control);
            self.wheel = 0.0;
            self.front.pointer(Pointer {
                wheel: steps as i8,
                ..self.pointer
            });
        }
    }
}

impl ApplicationHandler<News> for App {
    fn resumed(&mut self, events: &ActiveEventLoop) {
        self.choose_view(events);
        self.show_view(events);
    }

    fn new_events(&mut self, events: &ActiveEventLoop, cause: StartCause) {
        if matches!(
            cause,
            StartCause::Init | StartCause::ResumeTimeReached { .. }
        ) {
            let settled = self.resized.take_if(|since| since.elapsed() >= SETTLED);
            if let (Some(_), Some(view)) = (settled, &self.view) {
                self.resize_guest(view);
            }
            let late = self.expected.take_if(|since| since.elapsed() >= PATIENCE);
            if late.is_some() {
                self.show_view(events);
            }
            self.set_alarm(events);
        }
    }

    fn user_event(&mut self, events: &ActiveEventLoop, news: News) {
        match news {
            News::Show => {
                self.is_wanted = true;
                self.resumed(events);
                self.comes_forward = self.expected.is_some();
                if let (Some(apart), Some(main_thread)) = (&self.apart, MainThreadMarker::new()) {
                    apart.show(main_thread);
                }
                if let Some(view) = &self.view {
                    view.window.set_minimized(false);
                    view.window.focus_window();
                }
            }
            News::Pointer(pointer) => {
                self.shape = pointer;
                self.renew_cursor();
            }
            News::AgentPointer(pointer) => {
                self.agent_shape = pointer;
                self.renew_cursor();
            }
            News::Retina(is_retina) => {
                self.look.is_retina = is_retina;
                if self.desk.is_some() {
                    self.choose_view(events);
                } else if let Some(view) = &self.view {
                    self.resize_guest(view);
                }
            }
            News::Apart(is_apart) => {
                self.look.is_apart = is_apart;
                self.choose_view(events);
            }
            News::MacShortcuts(is_on) => self.shortcuts.is_on = is_on,
            News::Key(usage, pressed) => self.key(usage, pressed),
            News::Hand(pointer) => self.point(pointer),
            News::Settled => {
                if let (Some(apart), Some(main_thread)) = (&mut self.apart, MainThreadMarker::new())
                {
                    apart.settled(main_thread);
                }
            }
            News::Filled(id) => {
                if let (Some(apart), Some(main_thread)) = (&mut self.apart, MainThreadMarker::new())
                {
                    apart.filled(id, main_thread);
                }
            }
            News::Refreshed => {
                if let Some(apart) = &self.apart {
                    apart.show_drag();
                }
            }
            News::Arrived => {
                if let Some(next) = self.apart.as_mut().and_then(Apart::arrived) {
                    self.front.pointer(next);
                }
            }
            News::Windows(windows) => self.set_windows(events, windows),
            News::Seen(windows, empty) => {
                if let (Some(apart), Some(main_thread)) = (&mut self.apart, MainThreadMarker::new())
                    && apart.is_curious()
                    && let Err(error) = apart.arrange(events, windows, &empty, main_thread)
                {
                    self.fail(events, error);
                }
            }
            News::Ended(exit) => {
                self.exit = exit;
                events.exit();
            }
        }
    }

    fn about_to_wait(&mut self, events: &ActiveEventLoop) {
        self.watch_screen();
        if self.apart.as_mut().is_some_and(Apart::settle) {
            self.release_keys();
        }
        if self.desk.is_some() {
            // The Mac may have another screen now, or its Dock may be elsewhere.
            self.choose_view(events);
        }
    }

    fn window_event(&mut self, events: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
        if let Some(apart) = &mut self.apart {
            match event {
                WindowEvent::CloseRequested => return apart.close_requested(id),
                WindowEvent::Focused(has_focus) => return apart.focused(id, has_focus),
                WindowEvent::Occluded(is_hidden) => return apart.occluded(id, is_hidden),
                _ => {}
            }
        }
        match event {
            WindowEvent::CloseRequested if self.look.keeps_running => {
                self.release_keys();
                self.is_wanted = false;
                self.choose_view(events);
                self.close();
                set_in_dock(false);
            }
            // The guest gets to save its work, and closes the window by turning off.
            WindowEvent::CloseRequested => self.front.press_power_button(),
            WindowEvent::Resized(size) => {
                if let Some(view) = &self.view {
                    view.stage.set_size(size);
                    let size: LogicalSize<u32> = size.to_logical(view.window.scale_factor());
                    self.size = (size.width, size.height);
                    self.resized = Some(Instant::now());
                    self.set_alarm(events);
                }
            }
            WindowEvent::Focused(has_focus) => {
                self.front.set_focus(has_focus);
                if !has_focus {
                    self.release_keys();
                }
            }
            WindowEvent::KeyboardInput { event, .. } if !event.repeat => {
                if let PhysicalKey::Code(code) = event.physical_key
                    && let Some(usage) = keys::usage(code)
                {
                    self.key(usage, event.state == ElementState::Pressed);
                }
            }
            WindowEvent::CursorMoved { position, .. } => self.move_pointer(position),
            WindowEvent::CursorLeft { .. } => {
                if let Some(view) = &self.view {
                    view.stage.change(|props| props.hand = None);
                }
                // So that coming back counts as news.
                self.pointer.x = -1.0;
                self.show_cursor();
            }
            WindowEvent::MouseInput { state, button, .. } => {
                let button = match button {
                    MouseButton::Left => 1,
                    MouseButton::Right => 2,
                    MouseButton::Middle => 4,
                    MouseButton::Back => 8,
                    MouseButton::Forward => 16,
                    MouseButton::Other(_) => return,
                };
                match state {
                    ElementState::Pressed => {
                        let control = self.shortcuts.control();
                        self.take(control);
                        self.pointer.buttons |= button;
                    }
                    ElementState::Released => self.pointer.buttons &= !button,
                }
                self.tell_pointer();
            }
            WindowEvent::MouseWheel { delta, .. } => self.scroll(delta),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pictures_fill_the_window_and_stay_in_the_middle() {
        let place = |picture, window| {
            let place = fit(picture, window);
            (place.scale, place.left, place.top)
        };
        assert_eq!(place((800, 600), (1600, 1200)), (2.0, 0.0, 0.0));
        assert_eq!(place((2, 2), (6, 4)), (2.0, 1.0, 0.0));
        assert_eq!(place((100, 50), (50, 50)), (0.5, 0.0, 12.0));
        assert_eq!(place((0, 0), (3, 5)), (3.0, 0.0, 1.0));
    }
}
