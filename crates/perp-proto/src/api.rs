//! Between the front ends and the daemon: one [`Response`] for each [`Request`], in order.

use crate::engine::Allocation;
use crate::framing::FrameError;
use perp_config::snapshots::Snapshot;
use perp_config::{Clipboard, Display, HostLimits, MacFiles, VmConfig};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fmt;
use std::path::PathBuf;
use uuid::Uuid;

pub const PROTOCOL: u32 = 4;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Request {
    pub protocol: u32,
    #[serde(flatten)]
    pub command: Command,
}

impl Request {
    pub fn new(command: Command) -> Self {
        Self {
            protocol: PROTOCOL,
            command,
        }
    }

    /// Parses a request, reporting a version mismatch as such instead of as a syntax error.
    pub fn parse(message: &[u8]) -> Result<Self, ApiError> {
        let invalid =
            |error: serde_json::Error| ApiError::new(ErrorCode::InvalidArgument, error.to_string());
        let value: Value = serde_json::from_slice(message).map_err(invalid)?;
        let protocol = value.get("protocol").and_then(Value::as_u64);
        if protocol != Some(PROTOCOL.into()) {
            return Err(ApiError::new(
                ErrorCode::ProtocolMismatch,
                format!(
                    "perpd speaks protocol {PROTOCOL}, but the client uses {}. \
                     Run `perp daemon stop` and try again.",
                    protocol.map_or("none".into(), |p| p.to_string())
                ),
            ));
        }
        serde_json::from_value(value).map_err(invalid)
    }
}

/// `vm` is always a name or an ID.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum Command {
    Status,
    /// How many CPUs and how much memory a VM can have on this Mac.
    Limits,
    /// Stop the daemon. Running VMs keep running, and the next daemon picks them up.
    Shutdown,
    List,
    Create {
        spec: CreateSpec,
    },
    Info {
        vm: String,
    },
    Configure {
        vm: String,
        change: ConfigChange,
    },
    Delete {
        vm: String,
    },
    /// Answered as soon as the installation begins. Follow it with `Info`.
    Install {
        vm: String,
        restore_image: PathBuf,
    },
    Start {
        vm: String,
        headless: bool,
    },
    Stop {
        vm: String,
        how: StopMode,
    },
    Pause {
        vm: String,
    },
    Resume {
        vm: String,
    },
    ShowWindow {
        vm: String,
    },
    /// Save the state of a VM that is off. Without a name, it gets a number.
    TakeSnapshot {
        vm: String,
        name: Option<String>,
    },
    /// Replace the present state of a VM that is off by a saved one. `snapshot` is a name or an ID.
    GoBack {
        vm: String,
        snapshot: String,
    },
    DeleteSnapshot {
        vm: String,
        snapshot: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopMode {
    /// Ask the guest to shut down and wait this long for it to finish.
    Graceful { timeout_secs: u32 },
    /// Cut the power.
    Force,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CreateSpec {
    pub name: String,
    pub guest: NewGuest,
    pub cpus: Option<u32>,
    pub memory_mib: Option<u64>,
    pub disk_bytes: Option<u64>,
    pub display: Option<Display>,
    pub network: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "os", rename_all = "snake_case")]
pub enum NewGuest {
    Linux {
        iso: Option<PathBuf>,
        /// A raw disk image to copy instead of starting with an empty disk.
        disk_image: Option<PathBuf>,
    },
    Windows {
        iso: Option<PathBuf>,
        /// A raw disk image to copy instead of starting with an empty disk.
        disk_image: Option<PathBuf>,
        /// The files that belong to `disk_image`, for a copy of a whole machine. Without its
        /// TPM, Windows asks for the recovery key of an encrypted disk.
        firmware: Option<Firmware>,
    },
    Macos,
}

/// What a machine remembers outside its disks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Firmware {
    pub variables: PathBuf,
    pub tpm: PathBuf,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ConfigChange {
    pub cpus: Option<u32>,
    pub memory_mib: Option<u64>,
    pub iso: Option<IsoChange>,
    pub mac_files: Option<MacFiles>,
    pub clipboard: Option<Clipboard>,
    pub retina: Option<bool>,
    pub separate_windows: Option<bool>,
    pub sound: Option<bool>,
    pub mac_shortcuts: Option<bool>,
    pub launchers: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IsoChange {
    Attach(PathBuf),
    Eject,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Response {
    Ok(Reply),
    Error(ApiError),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reply {
    Done,
    Daemon(DaemonInfo),
    Limits(HostLimits),
    Vm(Box<VmInfo>),
    Vms(Vec<VmInfo>),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DaemonInfo {
    pub version: String,
    pub pid: u32,
    pub vms: usize,
    /// VMs that are not stopped.
    pub active_vms: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VmInfo {
    pub state: VmState,
    /// Why the last operation failed. Cleared when the next one is accepted.
    pub last_error: Option<String>,
    /// How far an installation has come, from 0 to 1.
    pub install_progress: Option<f64>,
    /// A macOS VM that cannot start until it is installed.
    pub needs_install: bool,
    pub path: PathBuf,
    /// Connect here for the serial console. Set while the VM is running.
    pub console_socket: Option<PathBuf>,
    /// Connect here to run programs in the guest. Set while a VM that can do that is running.
    pub command_socket: Option<PathBuf>,
    pub console_log: PathBuf,
    /// The process that runs the VM, while there is one.
    pub pid: Option<u32>,
    /// What the running VM has. Differs from `config` after a change, until the VM starts again.
    pub allocation: Option<Allocation>,
    /// Saved states, from old to new.
    pub snapshots: Vec<Snapshot>,
    /// The one of them that the present state comes from.
    pub origin: Option<Uuid>,
    pub config: VmConfig,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VmState {
    Stopped,
    Installing,
    Starting,
    Running,
    Pausing,
    Paused,
    Resuming,
    Stopping,
}

impl VmState {
    /// Whether the VM stays in this state until somebody asks for something.
    pub fn is_settled(self) -> bool {
        matches!(self, Self::Stopped | Self::Running | Self::Paused)
    }
}

impl fmt::Display for VmState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.pad(match self {
            Self::Stopped => "stopped",
            Self::Installing => "installing",
            Self::Starting => "starting",
            Self::Running => "running",
            Self::Pausing => "pausing",
            Self::Paused => "paused",
            Self::Resuming => "resuming",
            Self::Stopping => "stopping",
        })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, thiserror::Error)]
#[error("{message}")]
pub struct ApiError {
    pub code: ErrorCode,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    NotFound,
    AlreadyExists,
    InvalidArgument,
    /// The VM is in the wrong state for this command.
    InvalidState,
    /// The VM refused or failed to do it.
    EngineFailed,
    ProtocolMismatch,
    /// The daemon could not be reached.
    Unavailable,
    Internal,
}

impl ApiError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    pub fn internal(error: impl fmt::Display) -> Self {
        Self::new(ErrorCode::Internal, error.to_string())
    }
}

impl From<FrameError> for ApiError {
    fn from(error: FrameError) -> Self {
        Self::new(ErrorCode::Unavailable, error.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::framing;

    #[test]
    fn requests_have_a_stable_shape() {
        let request = Request::new(Command::Stop {
            vm: "a".into(),
            how: StopMode::Graceful { timeout_secs: 5 },
        });
        let line = framing::encode(&request);
        assert_eq!(
            String::from_utf8(line.clone()).unwrap(),
            "{\"protocol\":4,\"cmd\":\"stop\",\"vm\":\"a\",\"how\":{\"graceful\":{\"timeout_secs\":5}}}\n"
        );
        assert_eq!(Request::parse(&line).unwrap(), request);
    }

    #[test]
    fn other_versions_get_a_clear_error() {
        for message in [
            &br#"{"protocol":1,"cmd":"teleport"}"#[..],
            br#"{"cmd":"list"}"#,
        ] {
            let error = Request::parse(message).unwrap_err();
            assert_eq!(error.code, ErrorCode::ProtocolMismatch);
        }
        let error = Request::parse(br#"{"protocol":4,"cmd":"teleport"}"#).unwrap_err();
        assert_eq!(error.code, ErrorCode::InvalidArgument);
    }
}
