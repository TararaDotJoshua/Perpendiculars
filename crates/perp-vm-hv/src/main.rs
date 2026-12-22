//! Engine B: runs one VM on Hypervisor.framework, with our own devices.

mod acpi;
mod agent;
mod apart;
mod apps;
mod awake;
mod commands;
mod fdt;
mod front;
mod keys;
mod layout;
mod machine;
mod pace;
mod power;
mod psci;
mod remote;
mod service;
mod sharing;
mod shortcuts;
mod stage;
mod tools;
mod tpm;
mod variables;
mod vcpu;
mod window;

use clap::Parser;
use front::Front;
use machine::Boot;
use perp_sound::MacSpeakers;
use power::Outcome;
use rustix::process::{Resource, getrlimit, setrlimit};
use std::ffi::OsString;
use std::fs;
use std::io::{self, Write};
use std::os::unix::net::UnixListener;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Arc, OnceLock};
use window::{Look, WindowControl};

/// For development: the serial port is on this terminal.
#[derive(Parser)]
struct Arguments {
    #[command(subcommand)]
    boot: Command,
    /// Raw image to show as an NVMe disk. Can be repeated.
    #[arg(long, global = true)]
    disk: Vec<PathBuf>,
    /// Disc image for the USB DVD drive.
    #[arg(long, global = true)]
    iso: Option<PathBuf>,
    #[arg(long, global = true, default_value_t = 2, value_parser = clap::value_parser!(u32).range(1..=64))]
    cpus: u32,
    #[arg(long, global = true, default_value_t = 2048)]
    memory_mib: u64,
    /// Shows the machine in a window.
    #[arg(long, global = true)]
    window: bool,
    /// The size of the guest's screen.
    #[arg(long, global = true, default_value = "1280x800", value_parser = parse_resolution)]
    resolution: (u32, u32),
    /// Adds a graphics card, which lets a guest with a driver for it follow the window's size.
    #[arg(long, global = true)]
    gpu: bool,
    /// Leaves out the network adapter.
    #[arg(long, global = true)]
    no_network: bool,
    /// Where to listen for scripts that look at the screen and press keys.
    #[arg(long, global = true)]
    remote: Option<PathBuf>,
}

#[derive(clap::Subcommand)]
enum Command {
    /// Starts a Linux kernel directly.
    Linux {
        #[arg(long)]
        kernel: PathBuf,
        #[arg(long)]
        initrd: Option<PathBuf>,
        #[arg(long, default_value = "console=ttyAMA0")]
        arguments: String,
    },
    /// Starts UEFI firmware, which starts what it finds on the disks and the DVD.
    Firmware {
        #[arg(long)]
        code: PathBuf,
        /// The firmware's settings. Written to by the guest.
        #[arg(long)]
        variables: PathBuf,
        /// Adds a TPM that keeps its contents in this file. A new file means a new TPM.
        #[arg(long)]
        tpm: Option<PathBuf>,
    },
    /// Runs a machine of the daemon, taking commands from the listening socket on standard input.
    Run {
        #[arg(long)]
        bundle: PathBuf,
        /// Where to listen for `perp exec`. The other engine has its serial console there.
        #[arg(long)]
        console_socket: Option<PathBuf>,
    },
    /// Writes the firmware settings of a new machine, with Secure Boot on.
    NewVariables {
        /// The empty settings that come with the firmware.
        #[arg(long)]
        template: PathBuf,
        out: PathBuf,
    },
}

fn parse_resolution(text: &str) -> Result<(u32, u32), String> {
    let sides = text
        .split_once('x')
        .and_then(|(width, height)| Some((width.parse().ok()?, height.parse().ok()?)));
    match sides {
        Some(sides @ (1024..=8192, 768..=8192)) => Ok(sides),
        _ => Err("expected something like 1280x800, and at least 1024x768".into()),
    }
}

fn new_variables(template: &Path, out: &Path) -> io::Result<()> {
    let variables = variables::with_secure_boot(&fs::read(template)?)?;
    // Never replaces the settings of an existing machine.
    fs::File::create_new(out)?.write_all(&variables)
}

/// Finds a folder that belongs to the program: next to its own folder, or with the resources of
/// the app that has this program's own app inside.
fn beside_program(name: &str) -> Option<PathBuf> {
    let program = std::env::current_exe().ok()?.canonicalize().ok()?;
    let near = program.ancestors().nth(2)?.join(name);
    let app = program.ancestors().nth(5);
    let inside = app.map(|contents| contents.join("Resources").join(name));
    [Some(near), inside]
        .into_iter()
        .flatten()
        .find(|folder| folder.is_dir())
}

/// Makes sure that the graphics libraries find each other. Returns false if there are none.
fn prepare_renderer() -> bool {
    let Some(folder) = beside_program("graphics") else {
        eprintln!("there are no graphics libraries, so the guest only gets 2D");
        return false;
    };
    let environment = perp_gpu::environment(&folder);
    let is_set = |(name, value): &(&str, OsString)| std::env::var_os(name).as_ref() == Some(value);
    if environment.iter().all(is_set) {
        return true;
    }
    // Libraries read the environment whenever they like, so it cannot change while this runs.
    let error = std::env::current_exe().map(|program| {
        let mut again = std::process::Command::new(program);
        again
            .args(std::env::args_os().skip(1))
            .envs(environment)
            .exec()
    });
    let error = error.unwrap_or_else(|error| error);
    eprintln!("cannot start again with 3D: {error}");
    false
}

/// Guests can have many of the Mac's files open, but macOS lets programs start with few.
fn allow_many_files() {
    const ENOUGH: u64 = 10240;
    let mut limits = getrlimit(Resource::Nofile);
    limits.current = Some(limits.maximum.map_or(ENOUGH, |most| most.min(ENOUGH)));
    if let Err(error) = setrlimit(Resource::Nofile, limits) {
        eprintln!("cannot open more files than usual: {error}");
    }
}

fn main() -> ExitCode {
    let arguments = Arguments::parse();
    allow_many_files();
    if let Command::Run {
        bundle,
        console_socket,
    } = arguments.boot
    {
        return service::run(bundle, console_socket, prepare_renderer())
            .unwrap_or(ExitCode::FAILURE);
    }
    let has_renderer = arguments.gpu && prepare_renderer();
    let speakers = match MacSpeakers::new() {
        Ok(speakers) => Arc::new(speakers),
        Err(error) => {
            eprintln!("cannot play sound: {error}");
            return ExitCode::FAILURE;
        }
    };
    let settings = machine::Settings {
        cpus: arguments.cpus,
        memory: arguments.memory_mib << 20,
        disks: arguments.disk,
        iso: arguments.iso,
        // Each guest is alone on its network, so they can all have the same one.
        mac: (!arguments.no_network).then_some([0x52, 0x54, 0x0a, 0x4d, 0x00, 0x02]),
        tools: None,
        sharing: None,
        agent: None,
        speakers,
        disk_id: *b"Perpendiculars 0",
        resolution: arguments.resolution,
        gpu: arguments.gpu,
        has_renderer,
        has_terminal: true,
        boot: match arguments.boot {
            Command::Linux {
                kernel,
                initrd,
                arguments,
            } => Boot::Linux {
                kernel,
                initrd,
                arguments,
            },
            Command::Firmware {
                code,
                variables,
                tpm,
            } => Boot::Firmware {
                code,
                variables,
                tpm,
            },
            Command::Run { .. } => unreachable!("handled above"),
            Command::NewVariables { template, out } => {
                return match new_variables(&template, &out) {
                    Ok(()) => ExitCode::SUCCESS,
                    Err(error) => {
                        eprintln!("cannot create {}: {error}", out.display());
                        ExitCode::FAILURE
                    }
                };
            }
        },
    };
    let front = Arc::new(Front::default());
    let window: Arc<OnceLock<WindowControl>> = Arc::default();
    if let Some(path) = arguments.remote {
        match UnixListener::bind(&path) {
            Ok(listener) => {
                let front = front.clone();
                let window = window.clone();
                std::thread::spawn(move || remote::serve(listener, front, window));
            }
            Err(error) => {
                eprintln!("cannot listen on {}: {error}", path.display());
                return ExitCode::FAILURE;
            }
        }
    }
    if !arguments.window {
        return run(&settings, &front);
    }
    let look = Look {
        title: "Perpendiculars".into(),
        size: settings.resolution,
        is_visible: true,
        is_retina: false,
        is_apart: false,
        has_mac_shortcuts: false,
        keeps_running: false,
    };
    let shared = front.clone();
    let machine = move || run(&settings, &shared);
    let ready = move |control| {
        let _ = window.set(control);
    };
    match window::run(look, front, ready, machine) {
        Ok(exit) => exit,
        Err(error) => {
            eprintln!("cannot show the window: {error}");
            ExitCode::FAILURE
        }
    }
}

/// Runs the machine until it turns off, starting it again when it resets.
fn run(settings: &machine::Settings, front: &Front) -> ExitCode {
    loop {
        match machine::run(settings, front, &|| ()) {
            Ok(Outcome::Reset) => {}
            Ok(Outcome::Off) => return ExitCode::SUCCESS,
            Ok(Outcome::Crashed) => return ExitCode::FAILURE,
            Err(error) => {
                eprintln!("{error}");
                return ExitCode::FAILURE;
            }
        }
    }
}
