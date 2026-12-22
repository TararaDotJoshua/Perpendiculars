//! Messages between Perpendiculars processes.
//!
//! [`api`] is what front ends say to the daemon, [`engine`] is what the daemon says to the
//! process running a VM, with that process's side of it in [`control`]. Both are one JSON object per line over a Unix socket.

pub mod api;
pub mod control;
pub mod engine;
mod paths;

pub use paths::Paths;
pub use perp_agent_proto::framing;
