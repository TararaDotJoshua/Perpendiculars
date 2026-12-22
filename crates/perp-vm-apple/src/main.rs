//! The process that runs one VM. Started by `perpd`, never by hand.
//!
//! The main thread belongs to AppKit and the VM; every call into Apple's frameworks is in
//! [`vz`]. Other threads only move bytes: [`perp_proto::control`] talks to the daemon, [`console`] serves
//! the serial port.

mod console;
mod vz;

use clap::{Parser, Subcommand};
use perp_config::Bundle;
use std::os::fd::AsFd;
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::process::ExitCode;

#[derive(Parser)]
#[command(version, about)]
struct Args {
    #[command(subcommand)]
    mode: Mode,
}

#[derive(Subcommand)]
enum Mode {
    /// Print the CPU and memory limits of this Mac as JSON
    HostLimits,
    /// Run one VM, taking commands from the listening socket on standard input
    Run {
        #[arg(long)]
        bundle: PathBuf,
        /// Where to listen for serial console clients
        #[arg(long)]
        console_socket: PathBuf,
    },
}

fn main() -> ExitCode {
    let result = match Args::parse().mode {
        Mode::HostLimits => vz::host_limits().map(|limits| {
            println!("{}", serde_json::json!(limits));
        }),
        Mode::Run {
            bundle,
            console_socket,
        } => std::io::stdin()
            .as_fd()
            .try_clone_to_owned()
            .map_err(|error| format!("cannot use the control socket: {error}"))
            .and_then(|fd| vz::run(Bundle::new(bundle), console_socket, UnixListener::from(fd))),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("perp-vm-apple: {error}");
            ExitCode::FAILURE
        }
    }
}
