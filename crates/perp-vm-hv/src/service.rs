//! Runs a machine for the daemon, which gives the orders.

use crate::agent;
use crate::apps::Catalog;
use crate::commands::{self, Services};
use crate::front::Front;
use crate::machine::{self, Boot, Settings};
use crate::power::Outcome;
use crate::remote;
use crate::sharing::{self, Sharing};
use crate::tools;
use crate::variables;
use crate::window::{self, Look, WindowControl};
use perp_agent_host::Host;
use perp_config::{Bundle, Network, VmConfig};
use perp_proto::control::{self, Reporter};
use perp_proto::engine::{Allocation, EngineCommand, EngineState};
use perp_sound::MacSpeakers;
use std::fs::{self, File};
use std::io::{self, Write};
use std::os::fd::AsFd;
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, OnceLock};

/// Runs the machine in `bundle`, taking commands from the listening socket on standard input.
///
/// Programs that want to run something in the guest can connect to `command_socket`.
pub fn run(
    bundle: PathBuf,
    command_socket: Option<PathBuf>,
    has_renderer: bool,
) -> Result<ExitCode, String> {
    let listener = io::stdin()
        .as_fd()
        .try_clone_to_owned()
        .map(UnixListener::from)
        .map_err(|error| format!("cannot use the control socket: {error}"))?;
    let reporter = Arc::new(Reporter::new());
    let (send, commands) = channel();
    std::thread::spawn({
        let reporter = reporter.clone();
        move || {
            control::serve(&listener, &reporter, |command| {
                // Fails only when the machine is gone.
                let _ = send.send(command);
            });
        }
    });

    // The main thread belongs to the window, but there is none before the start.
    let is_visible = loop {
        match commands.recv() {
            Ok(EngineCommand::Start { window }) => break window,
            Ok(EngineCommand::ForceStop) | Err(_) => return Ok(ExitCode::SUCCESS),
            Ok(_) => reporter.reject(EngineState::Idle, "the VM has not started yet".into()),
        }
    };
    reporter.set_state(EngineState::Starting);
    let result = start(
        Bundle::new(bundle),
        command_socket,
        has_renderer,
        is_visible,
        &reporter,
        commands,
    );
    if let Err(error) = &result {
        eprintln!("{error}");
        reporter.ended(Some(error.clone()));
    }
    result
}

fn start(
    bundle: Bundle,
    command_socket: Option<PathBuf>,
    has_renderer: bool,
    is_visible: bool,
    reporter: &Arc<Reporter>,
    commands: Receiver<EngineCommand>,
) -> Result<ExitCode, String> {
    let lock = lock(&bundle)?;
    let config = load(&bundle)?;
    prepare(&bundle)?;
    let (sharing, host) = prepare_tools(&bundle)?;
    share(&sharing, &config);
    host.set_clipboard(agent::directions(config.clipboard));
    let window: Arc<OnceLock<WindowControl>> = Arc::default();
    let catalog = Catalog::new(bundle.clone(), host.clone(), reporter.clone());
    if let Some(socket) = command_socket {
        let window = window.clone();
        let services = Services {
            host: host.clone(),
            catalog,
            sharing: sharing.clone(),
            show: Box::new(move || {
                if let Some(window) = window.get() {
                    window.show();
                }
            }),
        };
        commands::serve(&socket, services)
            .map_err(|error| format!("cannot listen for commands: {error}"))?;
    }
    let speakers = MacSpeakers::new().map_err(|error| format!("cannot play sound: {error}"))?;
    let speakers = Arc::new(speakers);
    speakers.set_muted(!config.sound);
    let front = Arc::new(Front::default());
    front.set_agent(host.clone());
    if let Some(folder) = std::env::var_os("PERP_REMOTE") {
        // For tests of whole guests.
        let socket = PathBuf::from(folder).join(config.id.to_string());
        // One from before, which nobody listens to: the bundle is locked.
        let _ = std::fs::remove_file(&socket);
        let listener = UnixListener::bind(socket)
            .map_err(|error| format!("cannot listen for scripts: {error}"))?;
        let (front, window) = (front.clone(), window.clone());
        std::thread::spawn(move || remote::serve(listener, front, window));
    }
    std::thread::spawn({
        let (front, window, reporter) = (front.clone(), window.clone(), reporter.clone());
        let (bundle, sharing, host) = (bundle.clone(), sharing.clone(), host.clone());
        let speakers = speakers.clone();
        move || {
            for command in commands {
                if command == EngineCommand::SettingsChanged {
                    // CPUs and memory are read again when the guest restarts.
                    match load(&bundle) {
                        Ok(config) => {
                            share(&sharing, &config);
                            host.set_clipboard(agent::directions(config.clipboard));
                            speakers.set_muted(!config.sound);
                            if let Some(window) = window.get() {
                                window.set_retina(config.display.retina);
                                window.set_apart(config.display.separate_windows);
                                window.set_mac_shortcuts(config.mac_shortcuts);
                            }
                        }
                        Err(error) => eprintln!("{error}"),
                    }
                    continue;
                }
                obey(command, &front, &window, &reporter);
            }
        }
    });
    let look = Look {
        title: config.name.clone(),
        size: (config.display.width, config.display.height),
        is_visible,
        is_retina: config.display.retina,
        is_apart: config.display.separate_windows,
        has_mac_shortcuts: config.mac_shortcuts,
        keeps_running: true,
    };
    let machine = {
        let (front, reporter) = (front.clone(), reporter.clone());
        move || {
            let _lock = lock;
            let error = run_until_off(
                &bundle,
                has_renderer,
                &sharing,
                &host,
                &speakers,
                &front,
                &reporter,
            )
            .err();
            let exit = ExitCode::from(u8::from(error.is_some()));
            if let Some(error) = &error {
                eprintln!("{error}");
            }
            reporter.ended(error);
            exit
        }
    };
    let ready = move |control| {
        let _ = window.set(control);
    };
    window::run(look, front, ready, machine)
        .map_err(|error| format!("cannot use the screen: {error}"))
}

fn obey(
    command: EngineCommand,
    front: &Front,
    window: &OnceLock<WindowControl>,
    reporter: &Reporter,
) {
    match command {
        EngineCommand::Start { .. } => {
            reporter.reject(reporter.state(), "the VM has already started".into());
        }
        EngineCommand::InstallMacos { .. } => {
            reporter.reject(reporter.state(), "this engine does not run macOS".into());
        }
        EngineCommand::Pause => {
            front.pause();
            reporter.set_state(EngineState::Paused);
        }
        EngineCommand::Resume => {
            front.resume();
            reporter.set_state(EngineState::Running);
        }
        EngineCommand::RequestStop => front.press_power_button(),
        EngineCommand::ForceStop => front.turn_off(),
        EngineCommand::ShowWindow => {
            if let Some(window) = window.get() {
                window.show();
            }
        }
        EngineCommand::SettingsChanged => unreachable!("handled where the bundle is"),
    }
}

/// Runs the machine until it turns off. When the guest restarts, it gets the latest settings.
fn run_until_off(
    bundle: &Bundle,
    has_renderer: bool,
    sharing: &Arc<Sharing>,
    host: &Arc<Host>,
    speakers: &Arc<MacSpeakers>,
    front: &Front,
    reporter: &Reporter,
) -> Result<(), String> {
    loop {
        let config = load(bundle)?;
        let started = || {
            reporter.allocated(Allocation {
                cpus: config.cpus,
                memory_mib: config.memory_mib,
            });
            reporter.set_state(EngineState::Running);
        };
        let settings = settings(
            bundle,
            &config,
            has_renderer,
            sharing.clone(),
            host.clone(),
            speakers.clone(),
        )?;
        match machine::run(&settings, front, &started) {
            Ok(Outcome::Reset) => {}
            Ok(Outcome::Off) => return Ok(()),
            Ok(Outcome::Crashed) => return Err("the VM crashed; its engine.log says why".into()),
            Err(error) => return Err(error.to_string()),
        }
    }
}

fn settings(
    bundle: &Bundle,
    config: &VmConfig,
    has_renderer: bool,
    sharing: Arc<Sharing>,
    host: Arc<Host>,
    speakers: Arc<MacSpeakers>,
) -> Result<Settings, String> {
    let code = firmware()?.join("code.fd");
    Ok(Settings {
        cpus: config.cpus,
        memory: config.memory_mib << 20,
        disks: config.disks.iter().map(|disk| bundle.disk(disk)).collect(),
        disk_id: *config.id.as_bytes(),
        iso: config.guest.iso().map(Into::into),
        tools: Some(bundle.tools()).filter(|disc| disc.exists()),
        sharing: Some(sharing),
        agent: Some(host),
        speakers,
        mac: match &config.network {
            Network::Nat { mac } => Some(mac.octets()),
            Network::None {} => None,
        },
        // Windows does not install on anything smaller.
        resolution: (
            config.display.width.max(1024),
            config.display.height.max(768),
        ),
        gpu: true,
        has_renderer,
        has_terminal: false,
        boot: Boot::Firmware {
            code,
            variables: bundle.uefi_variables(),
            tpm: Some(bundle.tpm()),
        },
    })
}

/// Makes the disc for the guest, and what the things on it need on this side.
fn prepare_tools(bundle: &Bundle) -> Result<(Arc<Sharing>, Arc<Host>), String> {
    let password = sharing::password(&bundle.mac_files_password())
        .map_err(|error| format!("cannot keep a password for the Mac's files: {error}"))?;
    let secret = sharing::password(&bundle.agent_secret())
        .map_err(|error| format!("cannot keep a secret for the agent: {error}"))?;
    let driver = crate::beside_program("guest-driver");
    if let Err(error) = tools::write_disc(&bundle.tools(), driver.as_deref(), &password, &secret) {
        // The guest runs without it.
        eprintln!("cannot make the disc with the tools: {error}");
    }
    // The whole Mac, as far as this user may see it.
    let sharing = Sharing::new("/".into(), password);
    Ok((Arc::new(sharing), agent::host(secret, bundle.clipboard())))
}

fn share(sharing: &Sharing, config: &VmConfig) {
    if let Err(error) = sharing.set(config.mac_files) {
        eprintln!("cannot share the Mac's files: {error}");
    }
}

fn load(bundle: &Bundle) -> Result<VmConfig, String> {
    bundle.load().map_err(|error| error.to_string())
}

fn firmware() -> Result<PathBuf, String> {
    crate::beside_program("firmware").ok_or_else(|| "the firmware is missing".into())
}

fn lock(bundle: &Bundle) -> Result<File, String> {
    let path = bundle.lock_file();
    let lock = File::create(&path).map_err(|error| format!("{}: {error}", path.display()))?;
    lock.try_lock()
        .map_err(|_| "another process is using this VM")?;
    Ok(lock)
}

/// Gives a new machine its firmware settings, with Secure Boot on. Its TPM makes its own file.
fn prepare(bundle: &Bundle) -> Result<(), String> {
    let path = bundle.uefi_variables();
    if path.exists() {
        return Ok(());
    }
    let template = firmware()?.join("variables.fd");
    // Complete or not at all, because this only happens once.
    let unfinished = path.with_extension("new");
    fs::read(&template)
        .and_then(|empty| variables::with_secure_boot(&empty))
        .and_then(|contents| {
            let mut file = File::create(&unfinished)?;
            file.write_all(&contents)?;
            file.sync_all()?;
            fs::rename(&unfinished, &path)
        })
        .map_err(|error| format!("cannot create the firmware's settings: {error}"))
}
