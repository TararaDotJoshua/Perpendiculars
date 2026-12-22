//! One task per VM. It is the only place where that VM's state changes.

use crate::engine::{Engine, Programs, remove_if_present};
use crate::launchers::Launchers;
use crate::machine::{Fact, Machine, Request};
use perp_config::snapshots::Snapshots;
use perp_config::{Bundle, Guest, HostLimits, MacFiles, VmConfig};
use perp_proto::Paths;
use perp_proto::api::{ApiError, ConfigChange, ErrorCode, IsoChange, StopMode, VmInfo, VmState};
use perp_proto::engine::{Allocation, EngineCommand, EngineEvent, EngineState};
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::{Instant, sleep_until};

const START_LIMIT: Duration = Duration::from_secs(120);
const FORCE_STOP_LIMIT: Duration = Duration::from_secs(15);
const EXIT_LIMIT: Duration = Duration::from_secs(5);

type Reply<T> = oneshot::Sender<Result<T, ApiError>>;

enum Message {
    Do(Action, Reply<()>),
    Configure(ConfigChange, HostLimits, Reply<()>),
    Snapshot(SnapshotChange, Reply<()>),
    Delete(Reply<()>),
}

enum Action {
    Start { headless: bool },
    Install { restore_image: PathBuf },
    Pause,
    Resume,
    Stop(StopMode),
    ShowWindow,
}

enum SnapshotChange {
    Take { name: Option<String> },
    GoBack { snapshot: String },
    Delete { snapshot: String },
}

/// Sends requests to a VM's task. Cheap to clone.
#[derive(Clone)]
pub struct Vm {
    messages: mpsc::Sender<Message>,
    info: watch::Receiver<VmInfo>,
}

impl Vm {
    /// Starts the task for a VM, taking over its process if an earlier daemon left one running.
    pub async fn open(
        paths: &Paths,
        programs: Arc<Programs>,
        launchers: Launchers,
        bundle: Bundle,
        mut config: VmConfig,
    ) -> Self {
        let control_socket = paths.engine_socket(config.id);
        let mut machine = Machine::default();
        let mut engine = None;
        if let Some((adopted, hello)) = Engine::adopt(&control_socket).await
            && let EngineEvent::Hello { state, .. } = hello
            // An idle process exits by itself when this connection closes.
            && state != EngineState::Idle
        {
            eprintln!("{}: adopted a VM that is {state:?}", config.name);
            machine.observe(Fact::Engine(state));
            engine = Some(adopted);
        }

        launchers.update(&config, &bundle);
        // While the VM runs, nothing can be interrupted, and nothing may be finished.
        let snapshots = if engine.is_none() {
            Snapshots::open(&bundle, &mut config)
        } else {
            Snapshots::load(&bundle)
        };
        let snapshots = snapshots.unwrap_or_else(|error| {
            eprintln!("{}: cannot read the snapshots: {error}", config.name);
            Snapshots::default()
        });
        let mut task = Task {
            programs,
            launchers,
            control_socket,
            console_socket: paths.console_socket(config.id),
            bundle,
            config,
            snapshots,
            machine,
            engine,
            allocation: None,
            deadline: None,
        };
        let (messages, inbox) = mpsc::channel(16);
        let (publisher, info) = watch::channel(task.info());
        tokio::spawn(async move { task.run(inbox, publisher).await });
        Self { messages, info }
    }

    pub fn info(&self) -> VmInfo {
        self.info.borrow().clone()
    }

    pub async fn start(&self, headless: bool) -> Result<VmInfo, ApiError> {
        self.act(Action::Start { headless }).await?;
        let info = self.settled().await?;
        match &info.last_error {
            Some(error) if info.state == VmState::Stopped => Err(failed(error)),
            _ => Ok(info),
        }
    }

    pub async fn install(&self, restore_image: PathBuf) -> Result<VmInfo, ApiError> {
        self.act(Action::Install { restore_image }).await?;
        Ok(self.info())
    }

    pub async fn stop(&self, how: StopMode) -> Result<VmInfo, ApiError> {
        self.act(Action::Stop(how)).await?;
        self.reach(VmState::Stopped).await
    }

    pub async fn pause(&self) -> Result<VmInfo, ApiError> {
        self.act(Action::Pause).await?;
        self.reach(VmState::Paused).await
    }

    pub async fn resume(&self) -> Result<VmInfo, ApiError> {
        self.act(Action::Resume).await?;
        self.reach(VmState::Running).await
    }

    pub async fn show_window(&self) -> Result<VmInfo, ApiError> {
        self.act(Action::ShowWindow).await?;
        Ok(self.info())
    }

    pub async fn configure(
        &self,
        change: ConfigChange,
        limits: HostLimits,
    ) -> Result<VmInfo, ApiError> {
        self.ask(|reply| Message::Configure(change, limits, reply))
            .await?;
        Ok(self.info())
    }

    pub async fn take_snapshot(&self, name: Option<String>) -> Result<VmInfo, ApiError> {
        self.change_snapshots(SnapshotChange::Take { name }).await
    }

    pub async fn go_back(&self, snapshot: String) -> Result<VmInfo, ApiError> {
        let change = SnapshotChange::GoBack { snapshot };
        self.change_snapshots(change).await
    }

    pub async fn delete_snapshot(&self, snapshot: String) -> Result<VmInfo, ApiError> {
        let change = SnapshotChange::Delete { snapshot };
        self.change_snapshots(change).await
    }

    async fn change_snapshots(&self, change: SnapshotChange) -> Result<VmInfo, ApiError> {
        self.ask(|reply| Message::Snapshot(change, reply)).await?;
        Ok(self.info())
    }

    /// Deletes the VM's files and ends its task.
    pub async fn delete(&self) -> Result<(), ApiError> {
        self.ask(Message::Delete).await
    }

    async fn act(&self, action: Action) -> Result<(), ApiError> {
        self.ask(|reply| Message::Do(action, reply)).await
    }

    async fn ask(&self, message: impl FnOnce(Reply<()>) -> Message) -> Result<(), ApiError> {
        let (reply, answer) = oneshot::channel();
        self.messages
            .send(message(reply))
            .await
            .map_err(|_| deleted())?;
        answer.await.map_err(|_| deleted())?
    }

    /// Waits until the VM is stopped, running or paused.
    ///
    /// The task publishes the new state before it answers a request, so this never sees the
    /// state from before the request.
    async fn settled(&self) -> Result<VmInfo, ApiError> {
        let mut info = self.info.clone();
        let settled = info.wait_for(|info| info.state.is_settled()).await;
        settled.map(|info| info.clone()).map_err(|_| deleted())
    }

    async fn reach(&self, state: VmState) -> Result<VmInfo, ApiError> {
        let info = self.settled().await?;
        if info.state == state {
            return Ok(info);
        }
        Err(match &info.last_error {
            Some(error) => failed(error),
            None => failed(&format!("the VM is {} instead of {state}", info.state)),
        })
    }
}

struct Task {
    programs: Arc<Programs>,
    launchers: Launchers,
    control_socket: PathBuf,
    console_socket: PathBuf,
    bundle: Bundle,
    config: VmConfig,
    snapshots: Snapshots,
    machine: Machine,
    engine: Option<Engine>,
    allocation: Option<Allocation>,
    deadline: Option<Deadline>,
}

struct Deadline {
    at: Instant,
    then: Overdue,
}

enum Overdue {
    /// The guest may be busy or showing a dialog. Leave it running.
    GiveUpOnShutdown {
        seconds: u32,
    },
    Kill {
        reason: &'static str,
    },
}

impl Task {
    async fn run(&mut self, mut inbox: mpsc::Receiver<Message>, publisher: watch::Sender<VmInfo>) {
        loop {
            let mut deleted = false;
            let mut answer: Option<(Reply<()>, Result<(), ApiError>)> = None;
            tokio::select! {
                message = inbox.recv() => match message {
                    None => return,
                    Some(Message::Do(action, reply)) => {
                        answer = Some((reply, self.act(action).await));
                    }
                    Some(Message::Configure(change, limits, reply)) => {
                        answer = Some((reply, self.configure(change, &limits).await));
                    }
                    Some(Message::Snapshot(change, reply)) => {
                        answer = Some((reply, self.change_snapshots(change).await));
                    }
                    Some(Message::Delete(reply)) => {
                        let result = self.delete().await;
                        deleted = result.is_ok();
                        answer = Some((reply, result));
                    }
                },
                event = next_event(&mut self.engine) => self.on_event(event).await,
                () = overdue(self.deadline.as_ref()) => self.on_overdue(),
            }
            if self.machine.state().is_settled() {
                self.deadline = None;
            }
            publisher.send_replace(self.info());
            if let Some((reply, result)) = answer {
                // The front end may have disconnected. The request still counts.
                let _ = reply.send(result);
            }
            if deleted {
                return;
            }
        }
    }

    fn info(&self) -> VmInfo {
        let state = self.machine.state();
        let is_linux = matches!(self.config.guest, Guest::Linux { .. });
        let is_macos = matches!(self.config.guest, Guest::Macos {});
        let is_windows = matches!(self.config.guest, Guest::Windows { .. });
        VmInfo {
            state,
            last_error: self.machine.last_error().map(str::to_owned),
            install_progress: self.machine.install_progress(),
            needs_install: is_macos && !self.bundle.is_macos_installed(),
            path: self.bundle.path().to_owned(),
            console_socket: (is_linux && state != VmState::Stopped)
                .then(|| self.console_socket.clone()),
            // The engines have different uses for it.
            command_socket: (is_windows && state != VmState::Stopped)
                .then(|| self.console_socket.clone()),
            console_log: self.bundle.console_log(),
            pid: self.engine.as_ref().and_then(Engine::pid),
            allocation: self.allocation,
            snapshots: self.snapshots.all.clone(),
            origin: self.snapshots.origin,
            config: self.config.clone(),
        }
    }

    async fn act(&mut self, action: Action) -> Result<(), ApiError> {
        match action {
            Action::Start { headless } => {
                if matches!(self.config.guest, Guest::Macos {})
                    && !self.bundle.is_macos_installed()
                    && self.machine.state() == VmState::Stopped
                {
                    return Err(ApiError::new(
                        ErrorCode::InvalidState,
                        "macOS is not installed in this VM yet; use `perp install`",
                    ));
                }
                self.machine.request(Request::Start)?;
                self.limit(START_LIMIT, "the VM took too long to start");
                self.launch(EngineCommand::Start { window: !headless })
                    .await
            }
            Action::Install { restore_image } => {
                if !matches!(self.config.guest, Guest::Macos {}) {
                    return Err(ApiError::new(
                        ErrorCode::InvalidArgument,
                        "only macOS VMs are installed from a restore image; \
                         start a Linux VM with an ISO instead",
                    ));
                }
                self.machine.request(Request::Install)?;
                self.launch(EngineCommand::InstallMacos { restore_image })
                    .await
            }
            Action::Pause => {
                self.machine.request(Request::Pause)?;
                self.send(EngineCommand::Pause).await;
                Ok(())
            }
            Action::Resume => {
                self.machine.request(Request::Resume)?;
                self.send(EngineCommand::Resume).await;
                Ok(())
            }
            Action::Stop(StopMode::Graceful { timeout_secs }) => {
                self.machine.request(Request::Shutdown)?;
                self.deadline = Some(Deadline {
                    at: Instant::now() + Duration::from_secs(timeout_secs.into()),
                    then: Overdue::GiveUpOnShutdown {
                        seconds: timeout_secs,
                    },
                });
                self.send(EngineCommand::RequestStop).await;
                Ok(())
            }
            Action::Stop(StopMode::Force) => {
                self.machine.request(Request::ForceStop)?;
                self.limit(FORCE_STOP_LIMIT, "the VM did not react and was killed");
                self.send(EngineCommand::ForceStop).await;
                Ok(())
            }
            Action::ShowWindow => {
                if !matches!(self.machine.state(), VmState::Running | VmState::Paused) {
                    return Err(ApiError::new(
                        ErrorCode::InvalidState,
                        format!("the VM is {}, so it has no screen", self.machine.state()),
                    ));
                }
                self.send(EngineCommand::ShowWindow).await;
                Ok(())
            }
        }
    }

    async fn launch(&mut self, command: EngineCommand) -> Result<(), ApiError> {
        match Engine::spawn(
            self.programs.for_guest(&self.config.guest),
            &self.bundle,
            &self.control_socket,
            &self.console_socket,
        ) {
            Ok(engine) => {
                self.engine = Some(engine);
                self.send(command).await;
                Ok(())
            }
            Err(error) => {
                let message = format!("cannot start the VM's process: {error}");
                self.machine.observe(Fact::ProcessGone(message.clone()));
                Err(failed(&message))
            }
        }
    }

    async fn send(&mut self, command: EngineCommand) {
        if let Some(engine) = &mut self.engine {
            engine.send(&command).await;
        }
    }

    fn limit(&mut self, time: Duration, reason: &'static str) {
        self.deadline = Some(Deadline {
            at: Instant::now() + time,
            then: Overdue::Kill { reason },
        });
    }

    async fn on_event(&mut self, event: Option<EngineEvent>) {
        let fact = match event {
            Some(EngineEvent::Hello { state, .. } | EngineEvent::State { state }) => {
                Fact::Engine(state)
            }
            Some(EngineEvent::Rejected { state, message }) => Fact::Rejected(state, message),
            Some(EngineEvent::Allocated(allocation)) => {
                self.allocation = Some(allocation);
                return;
            }
            Some(EngineEvent::AppsChanged) => {
                self.launchers.update(&self.config, &self.bundle);
                return;
            }
            Some(EngineEvent::InstallProgress { fraction }) => Fact::InstallProgress(fraction),
            Some(EngineEvent::Ended { error }) => {
                self.limit(EXIT_LIMIT, "the VM's process did not exit and was killed");
                Fact::Ended(error)
            }
            None => {
                let Some(mut engine) = self.engine.take() else {
                    return;
                };
                self.allocation = None;
                // It may also have closed the connection because it is broken.
                engine.kill();
                let reason = engine.wait().await;
                for socket in [&self.control_socket, &self.console_socket] {
                    if let Err(error) = remove_if_present(socket) {
                        eprintln!("{}: {error}", socket.display());
                    }
                }
                Fact::ProcessGone(reason)
            }
        };
        self.machine.observe(fact);
        if let (VmState::Stopped, Some(error)) = (self.machine.state(), self.machine.last_error()) {
            eprintln!("{}: {error}", self.config.name);
        }
    }

    fn on_overdue(&mut self) {
        match self.deadline.take().map(|deadline| deadline.then) {
            None => {}
            Some(Overdue::GiveUpOnShutdown { seconds }) => {
                self.machine.observe(Fact::ShutdownTimedOut(format!(
                    "the guest did not shut down within {seconds} seconds and is still running; \
                     try again, or force it to stop"
                )));
            }
            Some(Overdue::Kill { reason }) => {
                eprintln!("{}: {reason}", self.config.name);
                if let Some(engine) = &mut self.engine {
                    engine.kill();
                }
            }
        }
    }

    /// A running VM keeps its ISO, CPUs and memory until it starts again. The rest counts at once.
    async fn configure(
        &mut self,
        change: ConfigChange,
        limits: &HostLimits,
    ) -> Result<(), ApiError> {
        let invalid = |message: &str| ApiError::new(ErrorCode::InvalidArgument, message);
        let mut config = self.config.clone();
        if let Some(cpus) = change.cpus {
            config.cpus = cpus;
        }
        if let Some(memory_mib) = change.memory_mib {
            config.memory_mib = memory_mib;
        }
        if let Some(iso) = change.iso {
            let drive = config.guest.iso_drive();
            *drive.ok_or_else(|| invalid("a macOS VM has no ISO drive"))? = match iso {
                IsoChange::Attach(path) => Some(path),
                IsoChange::Eject => None,
            };
        }
        if let Some(mac_files) = change.mac_files {
            if mac_files != MacFiles::Off && !matches!(config.guest, Guest::Windows { .. }) {
                return Err(invalid("only Windows VMs can open the Mac's files so far"));
            }
            config.mac_files = mac_files;
        }
        if let Some(clipboard) = change.clipboard {
            config.clipboard = clipboard;
        }
        if let Some(retina) = change.retina {
            config.display.retina = retina;
        }
        if let Some(separate_windows) = change.separate_windows {
            if separate_windows && !matches!(config.guest, Guest::Windows { .. }) {
                return Err(invalid("only Windows VMs can have separate windows so far"));
            }
            config.display.separate_windows = separate_windows;
        }
        if let Some(sound) = change.sound {
            config.sound = sound;
        }
        if let Some(mac_shortcuts) = change.mac_shortcuts {
            config.mac_shortcuts = mac_shortcuts;
        }
        if let Some(launchers) = change.launchers {
            if launchers && !matches!(config.guest, Guest::Windows { .. }) {
                return Err(invalid("only Windows VMs can have apps on the Mac so far"));
            }
            config.launchers = launchers;
        }
        config
            .validate_for_host(limits)
            .map_err(|error| invalid(&error.to_string()))?;
        self.bundle.save(&config).map_err(ApiError::internal)?;
        self.launchers.update(&config, &self.bundle);
        self.config = config;
        self.send(EngineCommand::SettingsChanged).await;
        Ok(())
    }

    async fn change_snapshots(&mut self, change: SnapshotChange) -> Result<(), ApiError> {
        match change {
            SnapshotChange::Take { .. } => self.require_stopped("saved")?,
            SnapshotChange::GoBack { .. } => self.require_stopped("changed")?,
            SnapshotChange::Delete { .. } => {}
        }
        // Copies take a while where files cannot share blocks.
        let mut snapshots = self.snapshots.clone();
        let (bundle, mut config) = (self.bundle.clone(), self.config.clone());
        let work = move || {
            let result = match change {
                SnapshotChange::Take { name } => snapshots
                    .take(&bundle, &config, name.as_deref())
                    .map(|_| ()),
                SnapshotChange::GoBack { snapshot } => {
                    snapshots.go_back(&bundle, &mut config, &snapshot)
                }
                SnapshotChange::Delete { snapshot } => snapshots.delete(&bundle, &snapshot),
            };
            (snapshots, config, result)
        };
        let result = tokio::task::spawn_blocking(work).await;
        let (snapshots, config, result) = result.map_err(ApiError::internal)?;
        (self.snapshots, self.config) = (snapshots, config);
        result.map_err(|error| {
            let code = match error.kind() {
                io::ErrorKind::InvalidInput => ErrorCode::InvalidArgument,
                io::ErrorKind::NotFound => ErrorCode::NotFound,
                _ => ErrorCode::Internal,
            };
            ApiError::new(code, error.to_string())
        })
    }

    async fn delete(&mut self) -> Result<(), ApiError> {
        self.require_stopped("deleted")?;
        // Renaming first means a crash halfway cannot leave a damaged VM in the list.
        let path = self.bundle.path();
        let doomed = path.with_file_name(format!(".deleting-{}", self.config.id));
        tokio::fs::rename(path, &doomed)
            .await
            .map_err(ApiError::internal)?;
        self.launchers.remove(self.config.id);
        if let Err(error) = tokio::fs::remove_dir_all(&doomed).await {
            // The VM is gone from the list; the next daemon tries again to remove the rest.
            eprintln!("{}: {error}", doomed.display());
        }
        Ok(())
    }

    fn require_stopped(&self, verb: &str) -> Result<(), ApiError> {
        match self.machine.state() {
            VmState::Stopped => Ok(()),
            state => Err(ApiError::new(
                ErrorCode::InvalidState,
                format!("the VM is {state}; stop it before it can be {verb}"),
            )),
        }
    }
}

async fn next_event(engine: &mut Option<Engine>) -> Option<EngineEvent> {
    match engine {
        Some(engine) => engine.next_event().await,
        None => std::future::pending().await,
    }
}

async fn overdue(deadline: Option<&Deadline>) {
    match deadline {
        Some(deadline) => sleep_until(deadline.at).await,
        None => std::future::pending().await,
    }
}

fn failed(message: &str) -> ApiError {
    ApiError::new(ErrorCode::EngineFailed, message)
}

fn deleted() -> ApiError {
    ApiError::new(ErrorCode::NotFound, "the VM has been deleted")
}
