//! Between the daemon and the process running one VM.
//!
//! The daemon creates the listening socket and passes it to the engine as standard input, so the
//! engine can be reached from the moment it exists. The socket outlives a daemon crash: a new
//! daemon connects to it again and learns the VM's state from [`EngineEvent::Hello`].

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

pub const PROTOCOL: u32 = 3;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum EngineCommand {
    Start {
        window: bool,
    },
    InstallMacos {
        restore_image: PathBuf,
    },
    Pause,
    Resume,
    /// Press the virtual power button.
    RequestStop,
    /// Pull the plug. Also cancels an installation.
    ForceStop,
    ShowWindow,
    /// The settings in the bundle changed. What can change in a running VM does so now, and the
    /// rest when it starts again.
    SettingsChanged,
}

/// What a VM takes from the Mac.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Allocation {
    pub cpus: u32,
    pub memory_mib: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum EngineEvent {
    /// The first message on every connection.
    Hello {
        protocol: u32,
        pid: u32,
        state: EngineState,
    },
    State {
        state: EngineState,
    },
    /// A command did not work and the VM is still in `state`.
    Rejected {
        state: EngineState,
        message: String,
    },
    InstallProgress {
        fraction: f64,
    },
    /// The VM started, or started again, with this. Also sent to a new daemon.
    Allocated(Allocation),
    /// The list of the guest's programs is another one now.
    AppsChanged,
    /// The VM is gone and the process is about to exit.
    Ended {
        error: Option<String>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EngineState {
    /// No VM yet.
    Idle,
    Installing,
    Starting,
    Running,
    Pausing,
    Paused,
    Resuming,
    Stopping,
}
