//! Knows the guest's windows while somebody wants to.

use crate::lock;
use perp_agent_proto::ToGuest;
use perp_agent_proto::windows::{Area, MOST_WINDOWS, Window};
use std::sync::{Arc, Mutex};

/// Gets all windows, from the front to the back, whenever one changes. Nothing if they cannot be
/// seen, or if nobody knows. Called on another thread.
pub type Watcher = Arc<dyn Fn(Option<&[Window]>) + Send + Sync>;

#[derive(Default)]
pub(crate) struct Windows(Mutex<State>);

#[derive(Default)]
struct State {
    watcher: Option<Watcher>,
    room: Option<Area>,
    windows: Option<Vec<Window>>,
    /// Whether the guest has said anything about them.
    is_known: bool,
}

impl Windows {
    pub fn set_watcher(&self, watcher: Option<Watcher>, room: Option<Area>) {
        *lock(&self.0) = State {
            watcher,
            room,
            windows: None,
            is_known: false,
        };
    }

    /// What the agent should know.
    pub fn wish(&self) -> ToGuest {
        let state = lock(&self.0);
        ToGuest::Watch {
            windows: state.watcher.is_some(),
            room: state.room,
        }
    }

    pub fn is_watching(&self) -> bool {
        lock(&self.0).watcher.is_some()
    }

    pub fn list(&self) -> Option<Vec<Window>> {
        lock(&self.0).windows.clone()
    }

    /// The guest says what it has. Nothing without an agent.
    pub fn are(&self, mut windows: Option<Vec<Window>>) {
        if let Some(windows) = &mut windows {
            windows.truncate(MOST_WINDOWS);
        }
        let watcher = {
            let mut state = lock(&self.0);
            // It may not have heard yet that nobody cares any more.
            let Some(watcher) = state.watcher.clone() else {
                return;
            };
            if state.windows == windows && state.is_known {
                return;
            }
            state.is_known = true;
            state.windows.clone_from(&windows);
            watcher
        };
        watcher(windows.as_deref());
    }
}
