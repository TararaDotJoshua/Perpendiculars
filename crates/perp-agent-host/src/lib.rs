//! The host's side of the agent in a guest: its connections, and the shared clipboard.
//!
//! Whoever is at the other end may be any program in the guest, and is not to be trusted.

mod apps;
mod clipboard;
mod files;
mod mac;
mod windows;

pub use apps::App;
pub use clipboard::{Board, Contents, Directions};
pub use mac::{MacBoard, permission};
pub use perp_agent_proto::pointer::Shape;
pub use perp_agent_proto::windows::{Area, Order, Window};
pub use windows::Watcher;

use clipboard::Clipboard;
use perp_agent_proto::apps::{MOST_BYTES, Opened};
use perp_agent_proto::content::{Receiver, Sender};
use perp_agent_proto::framing;
use perp_agent_proto::run::Launch;
use perp_agent_proto::{Hello, PROTOCOL, Piece, ToGuest, ToHost, Wants, Welcome};
use std::collections::HashMap;
use std::io::{self, BufReader, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{SyncSender, sync_channel};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use windows::Windows;

/// How long the agent may take for something that it does without anybody's help.
const PATIENCE: Duration = Duration::from_secs(10);
/// More connections at a time than any agent needs.
const MOST_CONNECTIONS: usize = 64;

/// The agent that belongs to this host.
#[derive(Debug, Clone)]
pub struct Program {
    pub build: String,
    pub content: Vec<u8>,
}

/// Talks to the agents of one guest.
pub struct Host {
    secret: String,
    program: Option<Program>,
    clipboard: Clipboard,
    windows: Windows,
    screen: Mutex<Screen>,
    apps: Mutex<Option<AppsWatcher>>,
    connections: AtomicUsize,
    /// The agent in whose session the user is: the one that came last.
    agent: Mutex<Option<Agent>>,
    /// Who waits for which connection.
    waiting: Mutex<HashMap<u64, SyncSender<BufReader<UnixStream>>>>,
    tickets: AtomicU64,
    /// When the user has clicked last, or done something to a window.
    touched: Mutex<Option<Instant>>,
}

/// Hears what the guest's pointer looks like, or that the host has nothing to draw: because a
/// program hides it, or because the guest draws it itself. Called on another thread.
pub type PointerWatcher = Arc<dyn Fn(Option<&Shape>) + Send + Sync>;

/// Hears the fingerprint of the list of programs that the guest has now. Called on the thread that
/// everything else from the agent has to wait for.
pub type AppsWatcher = Arc<dyn Fn(String) + Send + Sync>;

/// What somebody sees who looks at the guest's screen, apart from the picture.
#[derive(Default)]
struct Screen {
    watcher: Option<PointerWatcher>,
    pointer: Option<Shape>,
}

struct Agent {
    id: u64,
    stream: UnixStream,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl Host {
    /// `secret` is what the agent has to know, and `program` what older agents get.
    pub fn new(secret: String, program: Option<Program>, board: Arc<dyn Board>) -> Arc<Self> {
        Arc::new_cyclic(|host| Self {
            secret,
            program,
            clipboard: Clipboard::new(board, host.clone()),
            windows: Windows::default(),
            screen: Mutex::default(),
            apps: Mutex::default(),
            connections: AtomicUsize::new(0),
            agent: Mutex::default(),
            waiting: Mutex::default(),
            tickets: AtomicU64::new(1),
            touched: Mutex::default(),
        })
    }

    /// Whether an agent runs in the guest.
    pub fn is_connected(&self) -> bool {
        lock(&self.agent).is_some()
    }

    /// Which way the clipboard may go.
    pub fn set_clipboard(&self, directions: Directions) {
        self.clipboard.set_directions(directions);
    }

    /// Tells whether the user is working in the guest. Its clipboard and the Mac's have nothing to
    /// do with each other otherwise.
    pub fn set_focus(&self, has_focus: bool) {
        self.clipboard.set_focus(has_focus);
    }

    /// Has `watcher` hear about the guest's windows from now on, instead of the one before. `room`
    /// is the part of the guest's screen that they should keep to, if they are shown among the
    /// Mac's.
    pub fn watch_windows(&self, watcher: Option<Watcher>, room: Option<Area>) {
        self.windows.set_watcher(watcher, room);
        // If there is no agent, the next one will hear it.
        self.tell(&self.windows.wish());
    }

    /// The guest's windows, from the front to the back, if somebody watches them.
    pub fn windows(&self) -> Option<Vec<Window>> {
        self.windows.list()
    }

    /// Tells whether somebody looks at the guest's screen, and has to know about the pointer.
    pub fn watch_screen(&self, watcher: Option<PointerWatcher>) {
        let watched = watcher.is_some();
        *lock(&self.screen) = Screen {
            watcher,
            pointer: None,
        };
        // If there is no agent, the next one will hear it.
        self.tell(&ToGuest::Screen { watched });
    }

    /// What the host has to draw as the pointer.
    pub fn pointer(&self) -> Option<Shape> {
        lock(&self.screen).pointer.clone()
    }

    fn pointer_is(&self, pointer: Option<Shape>) {
        let watcher = {
            let mut screen = lock(&self.screen);
            // It may not have heard yet that nobody looks any more.
            let Some(watcher) = screen.watcher.clone() else {
                return;
            };
            screen.pointer.clone_from(&pointer);
            watcher
        };
        watcher(pointer.as_ref());
    }

    /// Returns false if there is nobody to ask.
    pub fn order_window(&self, id: u64, order: Order) -> bool {
        self.touch();
        self.tell(&ToGuest::Window { id, order })
    }

    /// The user clicks. A window of the guest may change now.
    pub fn hurry(&self) -> bool {
        self.touch();
        self.tell(&ToGuest::Hurry)
    }

    fn touch(&self) {
        *lock(&self.touched) = Some(Instant::now());
    }

    /// How long ago the user has clicked, or done something to a window.
    pub fn touched(&self) -> Option<Duration> {
        lock(&self.touched).map(|touched| touched.elapsed())
    }

    /// Takes a connection of the guest.
    pub fn serve(self: &Arc<Self>, stream: UnixStream) {
        if self.connections.fetch_add(1, Ordering::Relaxed) >= MOST_CONNECTIONS {
            self.connections.fetch_sub(1, Ordering::Relaxed);
            return;
        }
        let host = self.clone();
        let worker = std::thread::Builder::new().name("agent".into());
        let result = worker.spawn(move || {
            if let Err(error) = host.answer(stream) {
                eprintln!("agent: {error}");
            }
            host.connections.fetch_sub(1, Ordering::Relaxed);
        });
        if let Err(error) = result {
            self.connections.fetch_sub(1, Ordering::Relaxed);
            eprintln!("cannot talk to the agent: {error}");
        }
    }

    fn answer(self: &Arc<Self>, mut stream: UnixStream) -> io::Result<()> {
        stream.set_read_timeout(Some(PATIENCE))?;
        stream.set_write_timeout(Some(PATIENCE))?;
        let mut reader = BufReader::new(stream.try_clone()?);
        let Some(hello) = framing::read::<Hello>(&mut reader).map_err(io::Error::other)? else {
            return Ok(());
        };
        let refusal = if hello.secret != self.secret {
            Some("wrong secret")
        } else if hello.protocol != PROTOCOL {
            Some("another protocol")
        } else if hello.wants == Wants::Unknown {
            Some("unknown wish")
        } else {
            None
        };
        if let Some(reason) = refusal {
            // Updates are for exactly this case, too.
            let is_update = hello.wants == Wants::Update && hello.secret == self.secret;
            if !is_update {
                let reason = reason.to_owned();
                framing::write(&mut stream, &Welcome::Refused { reason })?;
                return Ok(());
            }
        }
        let welcome = Welcome::Welcome {
            protocol: PROTOCOL,
            build: self.program.as_ref().map(|program| program.build.clone()),
        };
        framing::write(&mut stream, &welcome)?;
        match hello.wants {
            Wants::Talk => self.listen(stream, reader),
            Wants::Get(piece) => self.give(stream, piece),
            Wants::Bring { ticket } => {
                let waiting = lock(&self.waiting).remove(&ticket);
                if let Some(waiting) = waiting {
                    // Fails when it came too late.
                    let _ = waiting.try_send(reader);
                }
                Ok(())
            }
            Wants::Update => {
                let mut sender = Sender::new(stream);
                match &self.program {
                    Some(program) => {
                        sender.write_all(&program.content)?;
                        sender.finish()
                    }
                    None => sender.fail(),
                }
            }
            Wants::Unknown => Ok(()),
        }
    }

    /// Hears what the agent says until it leaves.
    fn listen(
        self: &Arc<Self>,
        stream: UnixStream,
        mut reader: BufReader<UnixStream>,
    ) -> io::Result<()> {
        stream.set_read_timeout(None)?;
        let id = self.tickets.fetch_add(1, Ordering::Relaxed);
        let agent = Agent { id, stream };
        if let Some(old) = lock(&self.agent).replace(agent) {
            let _ = old.stream.shutdown(Shutdown::Both);
        }
        self.clipboard.agent_came();
        if self.windows.is_watching() {
            self.tell(&self.windows.wish());
        }
        if lock(&self.screen).watcher.is_some() {
            self.tell(&ToGuest::Screen { watched: true });
        }
        let result = loop {
            match framing::read::<ToHost>(&mut reader) {
                Ok(Some(ToHost::Clipboard(offer))) => self.clipboard.guest_has(offer),
                Ok(Some(ToHost::Windows { windows, covered })) => {
                    self.windows.are((!covered).then_some(windows));
                }
                Ok(Some(ToHost::Pointer { shape })) => self.pointer_is(shape),
                Ok(Some(ToHost::Apps { fingerprint })) => {
                    let watcher = lock(&self.apps).clone();
                    if let Some(watcher) = watcher {
                        watcher(fingerprint);
                    }
                }
                Ok(Some(ToHost::Unknown)) => {}
                Ok(None) => break Ok(()),
                // The guest was turned off, or another agent took over.
                Err(framing::FrameError::Io(_)) => break Ok(()),
                Err(error) => break Err(io::Error::other(error)),
            }
        };
        let was_last = lock(&self.agent).take_if(|agent| agent.id == id).is_some();
        if was_last {
            // They may still be there, but nobody knows where.
            self.windows.are(None);
            self.pointer_is(None);
        }
        result
    }

    /// Sends a message to the agent, if there is one.
    fn tell(&self, message: &ToGuest) -> bool {
        let mut agent = lock(&self.agent);
        let Some(current) = agent.as_mut() else {
            return false;
        };
        if framing::write(&mut current.stream, message).is_ok() {
            return true;
        }
        // Half a message may have gone out, so there is no way on.
        let _ = current.stream.shutdown(Shutdown::Both);
        *agent = None;
        false
    }

    fn give(&self, stream: UnixStream, piece: Piece) -> io::Result<()> {
        // Whoever pastes decides how fast it goes.
        stream.set_write_timeout(Some(Duration::from_secs(60)))?;
        let mut sender = Sender::new(stream);
        match self.clipboard.read(piece) {
            Some(mut contents) => match io::copy(&mut contents, &mut sender) {
                Ok(_) => sender.finish(),
                Err(error) => sender.fail().and(Err(error)),
            },
            None => sender.fail(),
        }
    }

    /// Asks the agent for something that it has offered.
    fn fetch(&self, piece: Piece, most: u64) -> io::Result<Receiver<BufReader<UnixStream>>> {
        let reader = self.ask(|ticket| ToGuest::Send { ticket, piece })?;
        Ok(Receiver::new(reader, most))
    }

    /// Starts a program in the guest. [`run`](perp_agent_proto::run) describes what the connection
    /// carries. Closing it ends the program.
    pub fn run(&self, launch: Launch) -> io::Result<BufReader<UnixStream>> {
        let reader = self.ask(|ticket| ToGuest::Run { ticket, launch })?;
        // It may think, or wait for its input, for as long as it likes.
        reader.get_ref().set_read_timeout(None)?;
        reader.get_ref().set_write_timeout(None)?;
        Ok(reader)
    }

    pub fn watch_apps(&self, watcher: AppsWatcher) {
        *lock(&self.apps) = Some(watcher);
    }

    /// The programs that the user of the guest can start. Takes some seconds, for the icons.
    pub fn apps(&self) -> io::Result<Vec<App>> {
        let reader = self.ask(|ticket| ToGuest::Apps { ticket })?;
        let patience = Some(Duration::from_secs(120));
        reader.get_ref().set_read_timeout(patience)?;
        apps::parse(&Receiver::new(reader, MOST_BYTES).all()?)
    }

    /// Opens one of those programs, or whatever the guest has for these files. They are paths on a
    /// network drive that the guest knows.
    pub fn open(&self, app: Option<String>, files: Vec<String>) -> io::Result<()> {
        let mut reader = self.ask(|ticket| ToGuest::Open { ticket, app, files })?;
        let opened = framing::read::<Opened>(&mut reader).map_err(io::Error::other)?;
        match opened {
            Some(Opened { problem: None }) => Ok(()),
            Some(Opened {
                problem: Some(problem),
            }) => Err(io::Error::other(problem)),
            None => Err(io::ErrorKind::UnexpectedEof.into()),
        }
    }

    /// Asks the agent for something that needs a connection of its own. If there is no agent, the
    /// error is [`io::ErrorKind::NotConnected`].
    fn ask(&self, message: impl FnOnce(u64) -> ToGuest) -> io::Result<BufReader<UnixStream>> {
        let ticket = self.tickets.fetch_add(1, Ordering::Relaxed);
        let (send, receive) = sync_channel(1);
        lock(&self.waiting).insert(ticket, send);
        let is_asked = self.tell(&message(ticket));
        let answer = if is_asked {
            receive.recv_timeout(PATIENCE).ok()
        } else {
            None
        };
        lock(&self.waiting).remove(&ticket);
        answer.ok_or_else(|| {
            if is_asked {
                io::Error::new(io::ErrorKind::TimedOut, "the agent does not answer")
            } else {
                let reason = "there is no agent, or nobody is signed in";
                io::Error::new(io::ErrorKind::NotConnected, reason)
            }
        })
    }
}

#[cfg(test)]
mod tests;
