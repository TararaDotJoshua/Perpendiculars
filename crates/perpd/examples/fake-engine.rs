//! Stands in for `perp-vm-apple` in the daemon's tests, so they need no entitlement or guest.
//!
//! The VM's name chooses how it misbehaves: `no-start` fails to start, `stubborn` ignores the
//! power button.

use perp_config::{Bundle, HostLimits};
use perp_proto::engine::{Allocation, EngineCommand, EngineEvent, EngineState, PROTOCOL};
use perp_proto::framing;
use std::io::BufReader;
use std::os::fd::AsFd;
use std::os::unix::net::UnixListener;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args[1] == "host-limits" {
        let limits = HostLimits {
            min_cpus: 1,
            max_cpus: 8,
            min_memory_mib: 4,
            max_memory_mib: 16384,
        };
        println!("{}", serde_json::json!(limits));
        return;
    }

    // run --bundle <path> --console-socket <path>
    let bundle = Bundle::new(&args[3]);
    let name = bundle.load().unwrap().name;
    let listener = UnixListener::from(std::io::stdin().as_fd().try_clone_to_owned().unwrap());
    let mut state = EngineState::Idle;
    for stream in listener.incoming() {
        let mut writer = stream.unwrap();
        let mut reader = BufReader::new(writer.try_clone().unwrap());
        let mut send = |event| {
            // Fails when the daemon is gone, which the read below notices.
            let _ = framing::write(&mut writer, &event);
        };
        send(EngineEvent::Hello {
            protocol: PROTOCOL,
            pid: std::process::id(),
            state,
        });
        while let Ok(Some(command)) = framing::read(&mut reader) {
            let starts = matches!(command, EngineCommand::Start { .. });
            state = match command {
                EngineCommand::Start { .. } if name == "no-start" => {
                    let error = Some("no bootable device".into());
                    return send(EngineEvent::Ended { error });
                }
                EngineCommand::Start { .. } | EngineCommand::Resume => EngineState::Running,
                EngineCommand::Pause => EngineState::Paused,
                EngineCommand::RequestStop if name == "stubborn" => continue,
                EngineCommand::RequestStop | EngineCommand::ForceStop => {
                    return send(EngineEvent::Ended { error: None });
                }
                EngineCommand::InstallMacos { .. } => EngineState::Installing,
                EngineCommand::ShowWindow | EngineCommand::SettingsChanged => continue,
            };
            if starts {
                let config = bundle.load().unwrap();
                send(EngineEvent::Allocated(Allocation {
                    cpus: config.cpus,
                    memory_mib: config.memory_mib,
                }));
            }
            send(EngineEvent::State { state });
        }
        if state == EngineState::Idle {
            return;
        }
    }
}
