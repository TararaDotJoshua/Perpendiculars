//! The process that runs one VM, and the connection to it.

use perp_config::{Bundle, Guest, HostLimits};
use perp_proto::engine::{EngineCommand, EngineEvent, PROTOCOL};
use perp_proto::framing::{self, MAX_MESSAGE_BYTES};
use rustix::process::{Pid, Signal, kill_process};
use std::fs::{self, File};
use std::io;
use std::os::fd::OwnedFd;
use std::os::unix::net::{UnixListener, UnixStream as StdUnixStream};
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::process::{Child, Command};
use tokio::sync::mpsc;
use tokio::time::timeout;

/// The programs that run VMs.
pub struct Programs {
    /// Uses Apple's Virtualization framework, for Linux and macOS.
    pub apple: PathBuf,
    /// Has devices of our own, for Windows.
    pub own: PathBuf,
}

impl Programs {
    pub fn for_guest(&self, guest: &Guest) -> &Path {
        match guest {
            Guest::Linux { .. } | Guest::Macos {} => &self.apple,
            Guest::Windows { .. } => &self.own,
        }
    }
}

pub struct Engine {
    writer: OwnedWriteHalf,
    events: mpsc::Receiver<EngineEvent>,
    process: Process,
}

enum Process {
    Child(Child),
    /// Started by an earlier daemon, so its exit status is not ours to collect.
    Adopted(Option<Pid>),
}

impl Engine {
    /// Starts a process for the VM. It stays idle until it receives a command.
    pub fn spawn(
        program: &Path,
        bundle: &Bundle,
        control_socket: &Path,
        console_socket: &Path,
    ) -> io::Result<Self> {
        remove_if_present(control_socket)?;
        let listener = UnixListener::bind(control_socket)?;
        // Connecting before the process exists means there is never a moment to wait for: if it
        // dies early, this connection simply closes.
        let stream = StdUnixStream::connect(control_socket)?;
        let log = File::create(bundle.engine_log())?;

        let child = Command::new(program)
            .arg("run")
            .arg("--bundle")
            .arg(bundle.path())
            .arg("--console-socket")
            .arg(console_socket)
            .stdin(Stdio::from(OwnedFd::from(listener)))
            .stdout(log.try_clone()?)
            .stderr(log)
            // Signals meant for the daemon's terminal must not reach the VM.
            .process_group(0)
            .spawn()
            .map_err(|error| {
                io::Error::new(error.kind(), format!("{}: {error}", program.display()))
            })?;
        Self::new(stream, Process::Child(child))
    }

    /// Connects to a process left running by an earlier daemon, if there is one.
    pub async fn adopt(control_socket: &Path) -> Option<(Self, EngineEvent)> {
        let stream = StdUnixStream::connect(control_socket).ok()?;
        let mut engine = Self::new(stream, Process::Adopted(None)).ok()?;
        let hello = timeout(Duration::from_secs(5), engine.next_event())
            .await
            .ok()??;
        let EngineEvent::Hello { pid, .. } = hello else {
            return None;
        };
        engine.process = Process::Adopted(i32::try_from(pid).ok().and_then(Pid::from_raw));
        Some((engine, hello))
    }

    fn new(stream: StdUnixStream, process: Process) -> io::Result<Self> {
        stream.set_nonblocking(true)?;
        let (reader, writer) = UnixStream::from_std(stream)?.into_split();
        let (sender, events) = mpsc::channel(64);
        tokio::spawn(read_events(reader, sender));
        Ok(Self {
            writer,
            events,
            process,
        })
    }

    /// The next event, or `None` when the process is gone or no longer makes sense.
    /// Cancel safe.
    pub async fn next_event(&mut self) -> Option<EngineEvent> {
        self.events.recv().await
    }

    pub async fn send(&mut self, command: &EngineCommand) {
        // If this fails the process is gone, and `next_event` reports that.
        let _ = self.writer.write_all(&framing::encode(command)).await;
    }

    pub fn pid(&self) -> Option<u32> {
        match &self.process {
            Process::Child(child) => child.id(),
            Process::Adopted(pid) => pid.map(|pid| pid.as_raw_nonzero().get().unsigned_abs()),
        }
    }

    /// Ends the process at once. The connection then closes.
    pub fn kill(&mut self) {
        match &mut self.process {
            Process::Child(child) => {
                let _ = child.start_kill();
            }
            // The open connection shows that this is still the process that sent its ID.
            Process::Adopted(Some(pid)) => {
                let _ = kill_process(*pid, Signal::KILL);
            }
            Process::Adopted(None) => {}
        }
    }

    /// Makes sure the process has exited after its connection closed, and says how.
    pub async fn wait(mut self) -> String {
        let Process::Child(child) = &mut self.process else {
            return "the VM's process exited unexpectedly".into();
        };
        let status = match timeout(Duration::from_secs(5), child.wait()).await {
            Ok(status) => status,
            Err(_) => {
                let _ = child.start_kill();
                child.wait().await
            }
        };
        match status {
            Ok(status) => format!("the VM's process exited unexpectedly ({})", explain(status)),
            Err(error) => format!("the VM's process was lost: {error}"),
        }
    }
}

fn explain(status: ExitStatus) -> String {
    use std::os::unix::process::ExitStatusExt;
    match (status.code(), status.signal()) {
        (Some(code), _) => format!("exit code {code}"),
        (_, Some(signal)) => format!("signal {signal}"),
        _ => status.to_string(),
    }
}

async fn read_events(reader: OwnedReadHalf, sender: mpsc::Sender<EngineEvent>) {
    let mut reader = BufReader::new(reader);
    let mut line = Vec::new();
    loop {
        line.clear();
        let limit = MAX_MESSAGE_BYTES as u64 + 1;
        if (&mut reader)
            .take(limit)
            .read_until(b'\n', &mut line)
            .await
            .is_err()
        {
            return;
        }
        let event = match framing::decode_line(&line) {
            Ok(None) => return,
            Ok(Some(message)) => serde_json::from_slice(message).map_err(|e| e.to_string()),
            Err(error) => Err(error.to_string()),
        };
        match event {
            Ok(EngineEvent::Hello { protocol, .. }) if protocol != PROTOCOL => {
                eprintln!("a VM process speaks protocol {protocol} instead of {PROTOCOL}");
                return;
            }
            Ok(event) => {
                if sender.send(event).await.is_err() {
                    return;
                }
            }
            Err(error) => {
                eprintln!("a VM process sent something unexpected: {error}");
                return;
            }
        }
    }
}

/// Asks the engine what this Mac can run.
pub async fn host_limits(program: &Path) -> Result<HostLimits, String> {
    let output = Command::new(program)
        .arg("host-limits")
        .stdin(Stdio::null())
        .output()
        .await
        .map_err(|error| format!("cannot run {}: {error}", program.display()))?;
    if !output.status.success() {
        let message = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "{} failed ({}): {}",
            program.display(),
            explain(output.status),
            message.trim()
        ));
    }
    let mut limits: HostLimits = serde_json::from_slice(&output.stdout)
        .map_err(|error| format!("{} gave a bad answer: {error}", program.display()))?;
    // Apple's framework allows more CPUs than the Mac has, but they only get in each other's way.
    if let Ok(cores) = std::thread::available_parallelism() {
        let cores = u32::try_from(cores.get()).unwrap_or(u32::MAX);
        limits.max_cpus = limits.max_cpus.min(cores).max(limits.min_cpus);
    }
    Ok(limits)
}

pub fn remove_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}
