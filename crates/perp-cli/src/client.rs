//! The connection to the daemon, which is started when it is not running.

use perp_proto::Paths;
use perp_proto::api::{ApiError, Command, ErrorCode, PROTOCOL, Reply, Request, Response, VmInfo};
use perp_proto::framing;
use std::fs::{DirBuilder, File};
use std::io::{self, BufReader};
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::process::{Child, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const DAEMON_START_LIMIT: Duration = Duration::from_secs(30);

pub struct Client(BufReader<UnixStream>);

impl Client {
    pub fn connect(paths: &Paths) -> Result<Self, ApiError> {
        if let Some(client) = Self::connect_if_running(paths)? {
            return Ok(client);
        }
        let mut daemon = start_daemon(paths)
            .map_err(|error| unavailable(format!("cannot start perpd: {error}")))?;
        let deadline = Instant::now() + DAEMON_START_LIMIT;
        loop {
            // Asked first: if it exits because another one won the race, that one is ready now
            // or will be soon.
            let exited = daemon.try_wait().ok().flatten();
            if let Some(client) = Self::connect_if_running(paths)? {
                return Ok(client);
            }
            if exited.is_some_and(|status| !status.success()) && !daemon_is_locked(paths)
                || Instant::now() > deadline
            {
                return Err(unavailable(format!(
                    "perpd did not start; see {}",
                    paths.daemon_log().display()
                )));
            }
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// Connects without starting a daemon.
    pub fn connect_if_running(paths: &Paths) -> Result<Option<Self>, ApiError> {
        let socket = paths.daemon_socket();
        match UnixStream::connect(&socket) {
            Ok(stream) => Ok(Some(Self(BufReader::new(stream)))),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                ) =>
            {
                Ok(None)
            }
            Err(error) => Err(unavailable(format!("{}: {error}", socket.display()))),
        }
    }

    pub fn call(&mut self, command: Command) -> Result<Reply, ApiError> {
        self.send(&Request::new(command))
    }

    fn send(&mut self, request: &Request) -> Result<Reply, ApiError> {
        framing::write(self.0.get_mut(), request)
            .map_err(|error| unavailable(format!("lost the daemon: {error}")))?;
        match framing::read(&mut self.0)? {
            Some(Response::Ok(reply)) => Ok(reply),
            Some(Response::Error(error)) => Err(error),
            None => Err(unavailable("the daemon closed the connection".into())),
        }
    }

    /// Stops a daemon of any version. Those commands have been the same in all of them.
    pub fn stop_old_daemon(&mut self) -> Result<(), ApiError> {
        for protocol in (1..PROTOCOL).rev() {
            let request = Request {
                protocol,
                command: Command::Shutdown,
            };
            match self.send(&request) {
                Err(error) if error.code == ErrorCode::ProtocolMismatch => {}
                result => return result.map(|_| ()),
            }
        }
        let message = "this daemon is newer than `perp`; use the `perp` that belongs to it";
        Err(ApiError::new(ErrorCode::ProtocolMismatch, message))
    }

    /// For commands that answer with one VM.
    pub fn call_vm(&mut self, command: Command) -> Result<VmInfo, ApiError> {
        match self.call(command)? {
            Reply::Vm(info) => Ok(*info),
            other => Err(unexpected(&other)),
        }
    }
}

pub fn unexpected(reply: &Reply) -> ApiError {
    ApiError::internal(format!("unexpected answer from the daemon: {reply:?}"))
}

fn unavailable(message: String) -> ApiError {
    ApiError::new(ErrorCode::Unavailable, message)
}

fn start_daemon(paths: &Paths) -> io::Result<Child> {
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(paths.root())?;
    let log = File::options()
        .create(true)
        .append(true)
        .open(paths.daemon_log())?;
    let program = std::env::current_exe()?.with_file_name("perpd");
    std::process::Command::new(&program)
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log)
        // Outlives this command, and does not get its Ctrl-C.
        .process_group(0)
        .spawn()
        .map_err(|error| io::Error::new(error.kind(), format!("{}: {error}", program.display())))
}

/// Whether some daemon is alive, even if it does not listen yet.
fn daemon_is_locked(paths: &Paths) -> bool {
    File::open(paths.daemon_lock()).is_ok_and(|lock| lock.try_lock().is_err())
}
