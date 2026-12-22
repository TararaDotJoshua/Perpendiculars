//! Decides what goes from one clipboard to the other, and when.

use crate::{Host, lock};
use perp_agent_proto::{Kind, Offer, Piece, ToGuest};
use std::io::{self, Read};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

/// How often to look at the Mac's clipboard, which does not say when it changes.
const PERIOD: Duration = Duration::from_millis(250);
/// How long after the user has left the guest its clipboard still counts. Some programs take a
/// moment to copy.
const GRACE: Duration = Duration::from_secs(3);

pub type Contents = Box<dyn Read + Send>;

/// Brings the content when somebody pastes it.
pub type Fetch = Arc<dyn Fn(Piece) -> io::Result<Contents> + Send + Sync>;

/// The clipboard of the host.
pub trait Board: Send + Sync {
    /// Another number whenever there is something else on it.
    fn count(&self) -> u64;
    /// What is on it, without looking at the content. Nothing if it is meant to stay secret.
    fn offer(&self) -> Offer;
    /// The content, if it is still the one of that offer. May ask the user first.
    fn read(&self, piece: Piece) -> Option<Contents>;
    /// Puts something from the guest on it, and returns the new [`count`](Self::count).
    fn put(&self, offer: Offer, fetch: Fetch) -> u64;
}

/// Which way things may go.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Directions {
    pub to_guest: bool,
    pub to_host: bool,
}

pub struct Clipboard {
    board: Arc<dyn Board>,
    host: Weak<Host>,
    /// Never locked for long, because the window's thread needs it.
    pub(crate) focus: Mutex<Focus>,
    state: Mutex<State>,
}

#[derive(Default)]
pub(crate) struct Focus {
    is_here: bool,
    pub(crate) left: Option<Instant>,
    is_watching: bool,
}

#[derive(Default)]
struct State {
    directions: Directions,
    /// The [`Board::count`] that the guest knows about, or that came from it.
    seen: Option<u64>,
    /// What the guest may ask for.
    offered: Offer,
    /// What the host may ask for.
    from_guest: Offer,
}

impl Clipboard {
    pub fn new(board: Arc<dyn Board>, host: Weak<Host>) -> Self {
        Self {
            board,
            host,
            focus: Mutex::default(),
            state: Mutex::default(),
        }
    }

    pub fn set_directions(&self, directions: Directions) {
        let mut state = lock(&self.state);
        if state.directions == directions {
            return;
        }
        state.directions = directions;
        // Look again when it is allowed, and take back what the guest has when it is not.
        state.seen = None;
        if !directions.to_guest && !state.offered.kinds.is_empty() {
            self.tell(&mut state, Offer::default());
        }
        if !directions.to_host {
            state.from_guest = Offer::default();
        }
    }

    pub fn set_focus(&self, is_here: bool) {
        let mut focus = lock(&self.focus);
        if focus.is_here && !is_here {
            focus.left = Some(Instant::now());
        }
        focus.is_here = is_here;
        if is_here && !focus.is_watching {
            let Some(host) = self.host.upgrade() else {
                return;
            };
            let watcher = std::thread::Builder::new().name("clipboard".into());
            focus.is_watching = watcher
                .spawn(move || {
                    while host.clipboard.look() {
                        std::thread::sleep(PERIOD);
                    }
                })
                .is_ok();
        }
    }

    /// Tells the guest about news. Returns whether to go on.
    fn look(&self) -> bool {
        {
            let mut focus = lock(&self.focus);
            if !focus.is_here {
                focus.is_watching = false;
                return false;
            }
        }
        let mut state = lock(&self.state);
        if state.directions.to_guest {
            let count = self.board.count();
            if state.seen != Some(count) {
                let offer = self.board.offer();
                // It may have changed in between. Then the next look sees that.
                state.seen = Some(count);
                if !(offer.kinds.is_empty() && state.offered.kinds.is_empty()) {
                    self.tell(&mut state, offer);
                }
            }
        }
        true
    }

    fn tell(&self, state: &mut State, offer: Offer) {
        state.offered = offer.clone();
        if let Some(host) = self.host.upgrade() {
            host.tell(&ToGuest::Clipboard(offer));
        }
    }

    /// A new agent knows nothing.
    pub fn agent_came(&self) {
        let mut state = lock(&self.state);
        state.from_guest = Offer::default();
        state.offered = Offer::default();
        // What the guest had offered is lost, but it stays where it is.
        state.seen = None;
    }

    /// The guest has something new.
    pub fn guest_has(&self, mut offer: Offer) {
        // Otherwise a guest in the background could replace what the user has just copied.
        let is_here = {
            let focus = lock(&self.focus);
            focus.is_here || focus.left.is_some_and(|left| left.elapsed() < GRACE)
        };
        let mut state = lock(&self.state);
        if !state.directions.to_host || !is_here {
            return;
        }
        offer.kinds.retain(|&kind| kind != Kind::Unknown);
        offer.kinds.sort();
        offer.kinds.dedup();
        state.offered = Offer::default();
        state.from_guest = offer.clone();
        if offer.kinds.is_empty() {
            return;
        }
        let host = self.host.clone();
        let fetch: Fetch = Arc::new(move |piece| {
            let host = host
                .upgrade()
                .ok_or_else(|| io::Error::other("the guest is gone"))?;
            host.clipboard.fetch(&host, piece)
        });
        state.seen = Some(self.board.put(offer, fetch));
    }

    /// What the guest wants to paste.
    pub fn read(&self, piece: Piece) -> Option<Contents> {
        {
            let state = lock(&self.state);
            let is_offered = state.directions.to_guest
                && state.offered.offer == piece.offer
                && state.offered.kinds.contains(&piece.kind);
            if !is_offered {
                return None;
            }
        }
        // Without the lock, because the user may be asked.
        self.board.read(piece)
    }

    /// What somebody on the host wants to paste.
    fn fetch(&self, host: &Host, piece: Piece) -> io::Result<Contents> {
        {
            let state = lock(&self.state);
            let is_offered = state.directions.to_host
                && state.from_guest.offer == piece.offer
                && state.from_guest.kinds.contains(&piece.kind);
            if !is_offered {
                return Err(io::Error::other("the guest does not have it any more"));
            }
        }
        let most = match piece.file {
            Some(_) => u64::MAX,
            None => piece.kind.most_bytes(),
        };
        Ok(Box::new(host.fetch(piece, most)?))
    }
}
