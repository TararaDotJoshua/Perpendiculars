//! The daemon. Front ends ask it for things over a socket ([`server`]); it keeps the list of VMs
//! ([`registry`]) and, for each VM, one task ([`vm`]) that owns the state machine ([`machine`])
//! and the connection to the process running the VM ([`engine`]).

pub mod engine;
mod launchers;
pub mod machine;
pub mod registry;
pub mod server;
mod vm;
