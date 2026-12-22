//! A virtio GPU: a 2D picture and a pointer, and 3D if there is a [`Renderer`].
//!
//! The driver's requests are carried out on a thread of its own, because drawing takes long.

mod display;
mod edid;
mod engine;
mod renderer;
mod resource;
mod timing;

pub use display::{Display, Look, Mode, Pointer, Watcher, next_version};
pub use edid::USUAL_RATE;
pub use renderer::*;
pub use resource::Backing;

use crate::pci::{Identity, SharedMemory};
use crate::virtio::{Buffer, FIRST_DEVICE, Session, VENDOR, VirtioDevice};
use crate::{reply, value_of};
use engine::Engine;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use timing::Timing;
use vm_memory::GuestMemoryMmap;

const TYPE: u16 = 16;
const FEATURE_VIRGL: u64 = 1 << 0;
const FEATURE_EDID: u64 = 1 << 1;
const FEATURE_RESOURCE_UUID: u64 = 1 << 2;
const FEATURE_RESOURCE_BLOB: u64 = 1 << 3;
const FEATURE_CONTEXT_INIT: u64 = 1 << 4;
const EVENT_DISPLAY: u32 = 1;

/// How many requests to carry out before looking whether the driver is still there.
const BATCH: usize = 64;

/// Room for memory of the renderer that the guest maps.
pub const SHARED_SIZE: u64 = 4 << 30;
/// What virtio calls memory that the guest can see.
const HOST_VISIBLE: u8 = 1;

/// How long to stay awake for more to do. Falling asleep and waking up take longer than most
/// requests, and drivers often wait for one before they send the next.
const PATIENCE: Duration = Duration::from_micros(50);

/// How long to wait before asking the renderer again whether it finished something.
const POLL: Duration = Duration::from_micros(500);

/// Where the guest placed the shared memory.
struct Shared {
    address: Mutex<Option<u64>>,
    mailbox: Arc<Mailbox>,
}

impl Shared {
    fn address(&self) -> Option<u64> {
        *self.lock()
    }

    fn lock(&self) -> MutexGuard<'_, Option<u64>> {
        self.address
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl SharedMemory for Shared {
    fn size(&self) -> u64 {
        SHARED_SIZE
    }

    fn moved(&self, address: Option<u64>) {
        *self.lock() = address;
        self.mailbox.post(|mail| mail.moved = true);
    }
}

#[derive(Default)]
struct Mail {
    start: Option<Session>,
    stop: bool,
    quit: bool,
    notified: bool,
    /// Since when, if the driver did it.
    called: Option<Instant>,
    report: bool,
    resized: bool,
    moved: bool,
    finished: Vec<(Timeline, u32, Instant)>,
}

#[derive(Default)]
struct Mailbox {
    mail: Mutex<Mail>,
    news: Condvar,
    stopped: Condvar,
    /// Whether anything came since the worker last looked.
    is_fresh: AtomicBool,
    /// [`PATIENCE`] in microseconds.
    patience: AtomicU32,
}

impl Mailbox {
    fn lock(&self) -> MutexGuard<'_, Mail> {
        self.mail
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn post(&self, change: impl FnOnce(&mut Mail)) {
        change(&mut self.lock());
        self.is_fresh.store(true, Ordering::Release);
        self.news.notify_one();
    }

    /// Returns early if something comes.
    fn stay_awake(&self) {
        let patience = Duration::from_micros(self.patience.load(Ordering::Relaxed).into());
        let start = Instant::now();
        while !self.is_fresh.load(Ordering::Acquire) && start.elapsed() < patience {
            std::hint::spin_loop();
        }
    }
}

pub struct Gpu {
    mailbox: Arc<Mailbox>,
    display: Arc<Display>,
    events: Arc<AtomicU32>,
    shared: Arc<Shared>,
    /// How many sets of 3D commands there are, if any.
    capsets: Option<u32>,
    thread: Option<JoinHandle<()>>,
}

impl Gpu {
    /// `mode` is what the guest gets to know as the best one for its picture, and `rate` how many
    /// pictures the screen shows in a second.
    pub fn new(
        memory: Arc<GuestMemoryMmap>,
        mode: Mode,
        rate: u32,
        source: Option<Source>,
    ) -> io::Result<Self> {
        let mailbox = Arc::new(Mailbox {
            patience: AtomicU32::new(PATIENCE.as_micros() as u32),
            ..Mailbox::default()
        });
        let display = Arc::new(Display::new(mode));
        let events = Arc::new(AtomicU32::new(0));
        let shared = Arc::new(Shared {
            address: Mutex::default(),
            mailbox: mailbox.clone(),
        });
        let (tell, told) = std::sync::mpsc::channel();
        let thread = std::thread::Builder::new().name("GPU".into()).spawn({
            let (mailbox, events) = (mailbox.clone(), events.clone());
            let (display, shared) = (display.clone(), shared.clone());
            move || {
                let finished = {
                    let mailbox = mailbox.clone();
                    move |timeline, ticket| {
                        mailbox.post(|mail| mail.finished.push((timeline, ticket, Instant::now())));
                    }
                };
                let renderer = match source.map(|make| make(Box::new(finished))).transpose() {
                    Ok(renderer) => renderer,
                    Err(error) => {
                        let _ = tell.send(Err(error));
                        return;
                    }
                };
                let capsets = renderer.as_ref().map(|r| r.capsets().len() as u32);
                let _ = tell.send(Ok(capsets));
                Worker {
                    mailbox: &mailbox,
                    engine: Engine::new(memory, display, rate, shared, renderer),
                    events: &events,
                    session: None,
                    waiting: Vec::new(),
                    timing: Timing::default(),
                }
                .work();
            }
        })?;
        let capsets = match told.recv() {
            Ok(Ok(capsets)) => capsets,
            Ok(Err(error)) => return Err(io::Error::other(error)),
            Err(_) => return Err(io::Error::other("the graphics thread ended")),
        };
        Ok(Self {
            mailbox,
            display,
            events,
            shared,
            capsets,
            thread: Some(thread),
        })
    }

    pub fn display(&self) -> &Arc<Display> {
        &self.display
    }

    /// Prints how long requests took since the last time.
    pub fn report(&self) {
        self.mailbox.post(|mail| mail.report = true);
    }

    /// For finding out how long to wait for more to do before sleeping, in microseconds.
    pub fn set_patience(&self, patience: u32) {
        self.mailbox.patience.store(patience, Ordering::Relaxed);
    }

    /// Asks the guest to use another size for its picture.
    pub fn resize(&self, mode: Mode) {
        if self.display.want(mode) {
            self.mailbox.post(|mail| mail.resized = true);
        }
    }
}

impl Drop for Gpu {
    fn drop(&mut self) {
        self.mailbox.post(|mail| mail.quit = true);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// A request that is carried out, but not finished.
struct Waiting {
    timeline: Timeline,
    ticket: u32,
    queue: usize,
    buffer: Buffer,
    answer: Vec<u8>,
    since: Instant,
}

struct Worker<'a> {
    mailbox: &'a Mailbox,
    engine: Engine,
    events: &'a AtomicU32,
    session: Option<Session>,
    waiting: Vec<Waiting>,
    timing: Timing,
}

impl Worker<'_> {
    fn work(&mut self) {
        let mut is_drawing = false;
        while self.receive(is_drawing) {
            self.answer_requests();
            is_drawing = self.engine.poll();
        }
        self.engine.reset();
    }

    /// Waits for news and handles all but requests. Returns false at the end.
    fn receive(&mut self, is_drawing: bool) -> bool {
        let mut mail = self.mailbox.lock();
        let mut is_patient = true;
        loop {
            self.mailbox.is_fresh.store(false, Ordering::Relaxed);
            if mail.quit {
                return false;
            }
            if mail.stop {
                self.session = None;
                self.waiting.clear();
                // Not with the lock, because the renderer may be about to tell something.
                drop(mail);
                self.engine.reset();
                self.events.store(0, Ordering::SeqCst);
                mail = self.mailbox.lock();
                mail.finished.clear();
                mail.stop = false;
                self.mailbox.stopped.notify_all();
            }
            if let Some(new) = mail.start.take() {
                self.session = Some(new);
                mail.notified = true;
            }
            if std::mem::take(&mut mail.resized)
                && let Some(session) = &self.session
            {
                self.events.fetch_or(EVENT_DISPLAY, Ordering::SeqCst);
                session.settings.changed();
            }
            if std::mem::take(&mut mail.moved) {
                self.engine.window_moved();
            }
            if std::mem::take(&mut mail.report) {
                self.timing.report();
            }
            for (timeline, ticket, when) in std::mem::take(&mut mail.finished) {
                self.finish(when, |waiting| {
                    // Tickets start again at zero after the last one.
                    waiting.timeline == timeline
                        && ticket.wrapping_sub(waiting.ticket) <= u32::MAX / 2
                });
            }
            if let Some(called) = mail.called.take() {
                self.timing.woke(called);
            }
            if std::mem::take(&mut mail.notified) {
                return true;
            }
            if std::mem::take(&mut is_patient) {
                drop(mail);
                self.mailbox.stay_awake();
                mail = self.mailbox.lock();
                continue;
            }
            is_patient = true;
            let news = &self.mailbox.news;
            if is_drawing {
                let waited = news.wait_timeout(mail, POLL);
                let (after, timeout) = waited.unwrap_or_else(|poisoned| poisoned.into_inner());
                mail = after;
                if timeout.timed_out() {
                    return true;
                }
            } else {
                let waited = news.wait(mail);
                mail = waited.unwrap_or_else(|poisoned| poisoned.into_inner());
            }
        }
    }

    /// Answers the requests that were waiting for something that finished.
    fn finish(&mut self, when: Instant, is_finished: impl Fn(&Waiting) -> bool) {
        let Some(session) = &mut self.session else {
            return;
        };
        for waiting in self.waiting.extract_if(.., |waiting| is_finished(waiting)) {
            if let Some(queue) = session.queues.get_mut(waiting.queue) {
                queue.answer(waiting.buffer, &waiting.answer);
                self.timing.answered(waiting.since, when);
            }
        }
    }

    fn answer_requests(&mut self) {
        let queues = self
            .session
            .as_ref()
            .map_or(0, |session| session.queues.len());
        for index in 0..queues {
            let mut left = BATCH;
            while left > 0
                && let Some(session) = &mut self.session
                && let Some(queue) = session.queues.get_mut(index)
                && let Some(buffer) = queue.take()
            {
                left -= 1;
                let since = Instant::now();
                let is_global = |waiting: &Waiting| waiting.timeline == Timeline::Global;
                let is_busy = self.waiting.iter().any(is_global);
                let reply = self.engine.execute(&buffer, is_busy);
                match reply.after {
                    None => queue.answer(buffer, &reply.answer),
                    Some((timeline, ticket)) => self.waiting.push(Waiting {
                        timeline,
                        ticket,
                        queue: index,
                        buffer,
                        answer: reply.answer,
                        since,
                    }),
                }
                self.timing.executed(since);
                if let Some(ended) = reply.ended {
                    self.finish(Instant::now(), |waiting| {
                        matches!(waiting.timeline, Timeline::Ring { context, .. } if context == ended)
                    });
                }
            }
            if left == 0 {
                self.mailbox.lock().notified = true;
            }
        }
    }
}

impl VirtioDevice for Gpu {
    fn identity(&self) -> Identity {
        Identity {
            revision: 1,
            // Windows' drivers insist on these.
            subsystem: (VENDOR, 0x1100),
            // A display controller that is not VGA.
            ..Identity::new(VENDOR, FIRST_DEVICE + TYPE, [3, 0x80, 0])
        }
    }

    fn features(&self) -> u64 {
        const FEATURES_3D: u64 =
            FEATURE_VIRGL | FEATURE_RESOURCE_UUID | FEATURE_RESOURCE_BLOB | FEATURE_CONTEXT_INIT;
        FEATURE_EDID | self.capsets.map_or(0, |_| FEATURES_3D)
    }

    /// One for requests, and one for the pointer.
    fn queues(&self) -> &[u16] {
        &[256, 16]
    }

    /// When Windows stops the driver, that says that the picture is where the registers start. Windows
    /// then clears as much memory there as the picture needs, and must not reach other devices.
    fn reserved(&self) -> u64 {
        128 << 20
    }

    fn shared_memory(&self) -> Option<(u8, &dyn SharedMemory)> {
        Some((HOST_VISIBLE, self.shared.as_ref()))
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        let value = match offset {
            0 => self.events.load(Ordering::SeqCst),
            // One screen.
            8 => 1,
            12 => self.capsets.unwrap_or(0),
            _ => 0,
        };
        reply(data, value.into());
    }

    fn write_config(&self, offset: u64, data: &[u8]) {
        if offset == 4 {
            let seen = value_of(data) as u32;
            self.events.fetch_and(!seen, Ordering::SeqCst);
        }
    }

    fn start(&self, session: Session) {
        self.mailbox.post(|mail| mail.start = Some(session));
    }

    fn stop(&self) {
        let mut mail = self.mailbox.lock();
        mail.start = None;
        mail.notified = false;
        mail.stop = true;
        self.mailbox.is_fresh.store(true, Ordering::Release);
        self.mailbox.news.notify_one();
        while mail.stop && self.thread.as_ref().is_some_and(|t| !t.is_finished()) {
            let wait = Duration::from_millis(100);
            let waited = self.mailbox.stopped.wait_timeout(mail, wait);
            mail = waited.unwrap_or_else(|poisoned| poisoned.into_inner()).0;
        }
    }

    fn notify(&self) {
        self.mailbox.post(|mail| {
            mail.notified = true;
            mail.called.get_or_insert_with(Instant::now);
        });
    }
}

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_3d;
