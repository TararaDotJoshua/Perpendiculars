mod apps;
mod args;
mod client;
mod console;
mod exec;
mod output;

use args::{Cli, Command, Create, Daemon, Files, Os, Snapshot, Switch, Way};
use clap::Parser;
use client::{Client, unexpected};
use perp_agent_proto::run::Launch;
use perp_config::{Clipboard, Display, MIB, MacFiles};
use perp_proto::Paths;
use perp_proto::api::{
    self, ApiError, ConfigChange, CreateSpec, ErrorCode, Firmware, IsoChange, NewGuest, Reply,
    StopMode, VmInfo, VmState,
};
use perp_proto::engine::Allocation;
use serde_json::{Value, json};
use std::fs::File;
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::thread;
use std::time::Duration;

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(&cli) {
        Ok(code) => code,
        Err(error) if cli.json => {
            eprintln!("{}", json!({ "error": error }));
            ExitCode::FAILURE
        }
        Err(error) => {
            eprintln!("perp: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: &Cli) -> Result<ExitCode, ApiError> {
    let paths = Paths::from_env().map_err(ApiError::internal)?;
    if let Command::Exec {
        vm,
        folder,
        program,
    } = &cli.command
    {
        let vm = Client::connect(&paths)?.call_vm(api::Command::Info { vm: vm.clone() })?;
        return exec(&vm, folder.as_deref(), program);
    }
    act(cli, &paths).map(|()| ExitCode::SUCCESS)
}

fn act(cli: &Cli, paths: &Paths) -> Result<(), ApiError> {
    let show = |vm: &VmInfo, message: String| {
        if cli.json {
            print_json(&json!(vm))
        } else {
            print(&(message + "\n"))
        }
    };

    if let Command::Daemon(command) = &cli.command {
        return daemon(command, paths, cli.json);
    }
    let mut client = Client::connect(paths)?;

    match &cli.command {
        Command::Daemon(_) | Command::Exec { .. } => unreachable!("handled above"),
        Command::List => {
            let vms = match client.call(api::Command::List)? {
                Reply::Vms(vms) => vms,
                other => return Err(unexpected(&other)),
            };
            if cli.json {
                print_json(&json!(vms))
            } else {
                print(&output::table(&vms))
            }
        }
        Command::Create(create) => {
            let ipsw = create.ipsw.as_deref().map(existing_file).transpose()?;
            let vm = client.call_vm(api::Command::Create {
                spec: create_spec(create)?,
            })?;
            let Some(ipsw) = ipsw else {
                return show(&vm, format!("Created {}.", vm.config.name));
            };
            if !cli.json {
                print(&format!("Created {}. Installing macOS.\n", vm.config.name))?;
            }
            let vm = install(&mut client, vm.config.id.to_string(), ipsw, true)?;
            show(&vm, format!("Installed macOS in {}.", vm.config.name))
        }
        Command::Info { vm } => {
            let vm = client.call_vm(api::Command::Info { vm: vm.clone() })?;
            if cli.json {
                print_json(&json!(vm))
            } else {
                print(&output::details(&vm))
            }
        }
        Command::Install { vm, ipsw, no_wait } => {
            let vm = install(&mut client, vm.clone(), existing_file(ipsw)?, !no_wait)?;
            let done = if *no_wait { "Installing" } else { "Installed" };
            show(&vm, format!("{done} macOS in {}.", vm.config.name))
        }
        Command::Start { vm, headless } => {
            let vm = client.call_vm(api::Command::Start {
                vm: vm.clone(),
                headless: *headless,
            })?;
            show(&vm, format!("{} is {}.", vm.config.name, vm.state))
        }
        Command::Apps { vm, refresh } => {
            let vm = client.call_vm(api::Command::Info { vm: vm.clone() })?;
            let list = apps::list(&vm, *refresh)?;
            if cli.json {
                print_json(&json!(list.apps))
            } else {
                print(&output::apps(&list))
            }
        }
        Command::Open { vm, program, files } => {
            let vm = client.call_vm(api::Command::Info { vm: vm.clone() })?;
            let what = apps::open(&mut client, &vm, program, files)?;
            show(&vm, format!("Opened {what} in {}.", vm.config.name))
        }
        Command::Stop { vm, force, timeout } => {
            let how = if *force {
                StopMode::Force
            } else {
                StopMode::Graceful {
                    timeout_secs: *timeout,
                }
            };
            let vm = client.call_vm(api::Command::Stop {
                vm: vm.clone(),
                how,
            })?;
            show(&vm, format!("{} is {}.", vm.config.name, vm.state))
        }
        Command::Pause { vm } => {
            let vm = client.call_vm(api::Command::Pause { vm: vm.clone() })?;
            show(&vm, format!("{} is {}.", vm.config.name, vm.state))
        }
        Command::Resume { vm } => {
            let vm = client.call_vm(api::Command::Resume { vm: vm.clone() })?;
            show(&vm, format!("{} is {}.", vm.config.name, vm.state))
        }
        Command::Show { vm } => {
            let vm = client.call_vm(api::Command::ShowWindow { vm: vm.clone() })?;
            show(&vm, format!("Opened the window of {}.", vm.config.name))
        }
        Command::Console { vm, log } => {
            let vm = client.call_vm(api::Command::Info { vm: vm.clone() })?;
            drop(client);
            if *log {
                print_log(&vm.console_log)
            } else {
                let socket = vm.console_socket.as_deref().ok_or_else(|| {
                    ApiError::new(
                        ErrorCode::InvalidState,
                        "only a running Linux VM has a serial console",
                    )
                })?;
                console::attach(socket)
                    .map_err(|error| ApiError::internal(format!("console: {error}")))
            }
        }
        Command::Set {
            vm,
            cpus,
            memory,
            iso,
            eject,
            mac_files,
            clipboard,
            retina,
            separate_windows,
            sound,
            mac_shortcuts,
            launchers,
        } => {
            let iso = match iso {
                Some(iso) => Some(IsoChange::Attach(existing_file(iso)?)),
                None => eject.then_some(IsoChange::Eject),
            };
            let vm = client.call_vm(api::Command::Configure {
                vm: vm.clone(),
                change: ConfigChange {
                    cpus: *cpus,
                    memory_mib: memory.map(|bytes| bytes / MIB),
                    iso,
                    mac_files: mac_files.map(|access| match access {
                        Files::Off => MacFiles::Off,
                        Files::ReadOnly => MacFiles::ReadOnly,
                        Files::Full => MacFiles::Full,
                    }),
                    clipboard: clipboard.map(|way| match way {
                        Way::Both => Clipboard::Both,
                        Way::MacToGuest => Clipboard::MacToGuest,
                        Way::GuestToMac => Clipboard::GuestToMac,
                        Way::Off => Clipboard::Off,
                    }),
                    retina: retina.map(|switch| switch == Switch::On),
                    separate_windows: separate_windows.map(|switch| switch == Switch::On),
                    sound: sound.map(|switch| switch == Switch::On),
                    mac_shortcuts: mac_shortcuts.map(|switch| switch == Switch::On),
                    launchers: launchers.map(|switch| switch == Switch::On),
                },
            })?;
            let now = Allocation {
                cpus: vm.config.cpus,
                memory_mib: vm.config.memory_mib,
            };
            let when = match vm.allocation {
                Some(running) if running != now => {
                    " It gets the new CPUs and memory at its next start."
                }
                _ => "",
            };
            show(&vm, format!("Changed {}.{when}", vm.config.name))
        }
        Command::Snapshot(Snapshot::List { vm }) => {
            let vm = client.call_vm(api::Command::Info { vm: vm.clone() })?;
            if cli.json {
                print_json(&json!({ "snapshots": vm.snapshots, "origin": vm.origin }))
            } else {
                print(&output::snapshots(&vm))
            }
        }
        Command::Snapshot(Snapshot::Create { vm, name }) => {
            let vm = client.call_vm(api::Command::TakeSnapshot {
                vm: vm.clone(),
                name: name.clone(),
            })?;
            let name = vm.snapshots.last().map_or("it", |last| &last.name);
            show(&vm, format!("Saved {name:?} of {}.", vm.config.name))
        }
        Command::Snapshot(Snapshot::Restore { vm, snapshot, yes }) => {
            if !yes {
                confirm(
                    &format!("Go back to {snapshot:?}? Everything in {vm} since then is lost."),
                    "nothing has changed",
                )?;
            }
            let vm = client.call_vm(api::Command::GoBack {
                vm: vm.clone(),
                snapshot: snapshot.clone(),
            })?;
            show(&vm, format!("{} is as it was then.", vm.config.name))
        }
        Command::Snapshot(Snapshot::Delete { vm, snapshot, yes }) => {
            if !yes {
                confirm(
                    &format!("Delete the snapshot {snapshot:?} of {vm}? This cannot be undone."),
                    "nothing was deleted",
                )?;
            }
            let vm = client.call_vm(api::Command::DeleteSnapshot {
                vm: vm.clone(),
                snapshot: snapshot.clone(),
            })?;
            show(&vm, format!("Deleted {snapshot:?}."))
        }
        Command::Delete { vm, yes } => {
            let info = client.call_vm(api::Command::Info { vm: vm.clone() })?;
            if !yes {
                let name = &info.config.name;
                confirm(
                    &format!("Delete {name} and its disks? This cannot be undone."),
                    "nothing was deleted",
                )?;
            }
            // By ID, so that it is certainly the VM that was shown.
            client.call(api::Command::Delete {
                vm: info.config.id.to_string(),
            })?;
            if cli.json {
                print_json(&json!({ "deleted": info.config.id }))
            } else {
                print(&format!("Deleted {}.\n", info.config.name))
            }
        }
    }
}

/// Returns what the program in the guest returned.
fn exec(vm: &VmInfo, folder: Option<&str>, program: &[String]) -> Result<ExitCode, ApiError> {
    let socket = vm.command_socket.as_deref().ok_or_else(|| {
        let message = "only a running Windows VM can run programs for the Mac so far";
        ApiError::new(ErrorCode::InvalidState, message)
    })?;
    let [program, arguments @ ..] = program else {
        unreachable!("the parser wants at least one");
    };
    let launch = Launch {
        program: program.clone(),
        arguments: arguments.to_vec(),
        folder: folder.map(Into::into),
    };
    let code = exec::run(socket, launch)
        .map_err(|error| ApiError::internal(format!("{program}: {error}")))?;
    // Windows has more codes than fit, and none of them must look like a success.
    let fits = u8::try_from(code).unwrap_or(u8::MAX);
    Ok(ExitCode::from(fits))
}

fn daemon(command: &Daemon, paths: &Paths, json: bool) -> Result<(), ApiError> {
    let Some(mut client) = Client::connect_if_running(paths)? else {
        return if json {
            print_json(&json!({ "running": false }))
        } else {
            print("perpd is not running. It starts when it is needed.\n")
        };
    };
    let info = match client.call(api::Command::Status) {
        Ok(Reply::Daemon(info)) => info,
        Ok(other) => return Err(unexpected(&other)),
        // One that kept running while the app was replaced.
        Err(error)
            if error.code == ErrorCode::ProtocolMismatch && matches!(command, Daemon::Stop) =>
        {
            client.stop_old_daemon()?;
            return if json {
                print_json(&json!({ "running": false }))
            } else {
                print("Stopped an older perpd. VMs that are on keep running.\n")
            };
        }
        Err(error) => return Err(error),
    };
    let running = match command {
        Daemon::Status => true,
        Daemon::Stop => {
            client.call(api::Command::Shutdown)?;
            false
        }
    };
    if json {
        return print_json(&json!({ "running": running, "daemon": info }));
    }
    let active = info.active_vms;
    print(&match command {
        Daemon::Status => format!(
            "perpd {} is running (process {}) with {} VMs, {active} of them active.\n",
            info.version, info.pid, info.vms
        ),
        Daemon::Stop if active > 0 => format!(
            "Stopped perpd. {active} active VMs keep running, and the next `perp` command finds them.\n"
        ),
        Daemon::Stop => "Stopped perpd.\n".into(),
    })
}

fn create_spec(create: &Create) -> Result<CreateSpec, ApiError> {
    let os = if create.ipsw.is_some() {
        Os::Macos
    } else {
        create.os
    };
    let file = |path: &Option<PathBuf>| path.as_deref().map(existing_file).transpose();
    let (iso, mut disk_image) = (file(&create.iso)?, file(&create.disk_image)?);
    let mut firmware = None;
    if let Some(folder) = &create.copy_of {
        // Made by hand or by the daemon.
        let disk = ["disk.raw", "disk0.img"].map(|name| folder.join(name));
        let disk = disk.iter().find(|path| path.exists()).unwrap_or(&disk[0]);
        disk_image = Some(existing_file(disk)?);
        firmware = Some(Firmware {
            variables: existing_file(&folder.join("variables.fd"))?,
            tpm: existing_file(&folder.join("tpm"))?,
        });
    }
    let guest = match os {
        Os::Windows => NewGuest::Windows {
            iso,
            disk_image,
            firmware,
        },
        _ if firmware.is_some() => {
            return Err(ApiError::new(
                ErrorCode::InvalidArgument,
                "--copy-of is for --os windows",
            ));
        }
        Os::Linux => NewGuest::Linux { iso, disk_image },
        Os::Macos if iso.is_some() || disk_image.is_some() => {
            return Err(ApiError::new(
                ErrorCode::InvalidArgument,
                "--iso and --disk-image are for Linux and Windows; macOS is installed with --ipsw",
            ));
        }
        Os::Macos => NewGuest::Macos,
    };
    Ok(CreateSpec {
        name: create.name.clone(),
        guest,
        cpus: create.cpus,
        memory_mib: create.memory.map(|bytes| bytes / MIB),
        disk_bytes: create.disk,
        display: create.display.map(|(width, height)| Display {
            width,
            height,
            ..Display::default()
        }),
        network: !create.no_network,
    })
}

/// The daemon has another working directory, so paths have to be absolute.
fn existing_file(path: &Path) -> Result<PathBuf, ApiError> {
    let invalid = |message: String| {
        ApiError::new(
            ErrorCode::InvalidArgument,
            format!("{}: {message}", path.display()),
        )
    };
    let absolute = path.canonicalize().map_err(|e| invalid(e.to_string()))?;
    if absolute.is_file() {
        Ok(absolute)
    } else {
        Err(invalid("not a file".into()))
    }
}

/// Starts an installation and, if `wait` is set, follows it to its end.
fn install(client: &mut Client, vm: String, ipsw: PathBuf, wait: bool) -> Result<VmInfo, ApiError> {
    let mut info = client.call_vm(api::Command::Install {
        vm,
        restore_image: ipsw,
    })?;
    if !wait {
        return Ok(info);
    }
    let vm = info.config.id.to_string();
    let show_progress = io::stderr().is_terminal();
    while info.state != VmState::Stopped {
        if show_progress {
            match info.install_progress {
                Some(progress) => eprint!("\rInstalling macOS: {:3.0}%", progress * 100.0),
                None => eprint!("\rPreparing the installation"),
            }
        }
        thread::sleep(Duration::from_millis(500));
        info = client.call_vm(api::Command::Info { vm: vm.clone() })?;
    }
    if show_progress {
        eprintln!();
    }
    match &info.last_error {
        Some(error) => Err(ApiError::new(ErrorCode::EngineFailed, error)),
        None if info.needs_install => Err(ApiError::new(
            ErrorCode::EngineFailed,
            "the installation was cancelled",
        )),
        None => Ok(info),
    }
}

/// Fails with `otherwise` unless somebody says yes.
fn confirm(question: &str, otherwise: &str) -> Result<(), ApiError> {
    let refuse = |message| Err(ApiError::new(ErrorCode::InvalidArgument, message));
    if !io::stdin().is_terminal() {
        return refuse("add --yes to do that without being asked");
    }
    eprint!("{question} [y/N] ");
    let mut answer = String::new();
    io::stdin()
        .read_line(&mut answer)
        .map_err(ApiError::internal)?;
    if matches!(answer.trim().to_lowercase().as_str(), "y" | "yes") {
        Ok(())
    } else {
        refuse(otherwise)
    }
}

fn print_log(path: &Path) -> Result<(), ApiError> {
    let mut log = match File::open(path) {
        Ok(log) => log,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(ApiError::internal(error)),
    };
    finish_output(io::copy(&mut log, &mut io::stdout().lock()).map(drop))
}

fn print_json(value: &Value) -> Result<(), ApiError> {
    print(&format!("{value:#}\n"))
}

fn print(text: &str) -> Result<(), ApiError> {
    let mut stdout = io::stdout().lock();
    finish_output(
        stdout
            .write_all(text.as_bytes())
            .and_then(|()| stdout.flush()),
    )
}

/// `perp list | head -1` is not an error.
fn finish_output(result: io::Result<()>) -> Result<(), ApiError> {
    match result {
        Err(error) if error.kind() != io::ErrorKind::BrokenPipe => Err(ApiError::internal(error)),
        _ => Ok(()),
    }
}
