//! An engine's connection to the daemon.

use crate::engine::{Allocation, EngineCommand, EngineEvent, EngineState, PROTOCOL};
use crate::framing;
use std::io::{self, BufReader};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

/// Tells the daemon what the VM is doing, and remembers it for daemons that connect later.
pub struct Reporter(Mutex<Inner>);

struct Inner {
    state: EngineState,
    allocation: Option<Allocation>,
    daemon: Option<UnixStream>,
}

impl Default for Reporter {
    fn default() -> Self {
        Self::new()
    }
}

impl Reporter {
    pub fn new() -> Self {
        Self(Mutex::new(Inner {
            state: EngineState::Idle,
            allocation: None,
            daemon: None,
        }))
    }

    pub fn state(&self) -> EngineState {
        self.lock().state
    }

    pub fn set_state(&self, state: EngineState) {
        let mut inner = self.lock();
        inner.state = state;
        inner.send(&EngineEvent::State { state });
    }

    /// Reports a command that left the VM in `state`.
    pub fn reject(&self, state: EngineState, message: String) {
        let mut inner = self.lock();
        inner.state = state;
        inner.send(&EngineEvent::Rejected { state, message });
    }

    pub fn allocated(&self, allocation: Allocation) {
        let mut inner = self.lock();
        inner.allocation = Some(allocation);
        inner.send(&EngineEvent::Allocated(allocation));
    }

    pub fn apps_changed(&self) {
        self.lock().send(&EngineEvent::AppsChanged);
    }

    pub fn install_progress(&self, fraction: f64) {
        self.lock().send(&EngineEvent::InstallProgress { fraction });
    }

    pub fn ended(&self, error: Option<String>) {
        self.lock().send(&EngineEvent::Ended { error });
    }

    fn attach(&self, stream: &UnixStream) -> io::Result<()> {
        let stream = stream.try_clone()?;
        // A stuck daemon must not be able to freeze the VM's main thread.
        stream.set_write_timeout(Some(Duration::from_secs(2)))?;
        let mut inner = self.lock();
        inner.daemon = Some(stream);
        let state = inner.state;
        inner.send(&EngineEvent::Hello {
            protocol: PROTOCOL,
            pid: std::process::id(),
            state,
        });
        if let Some(allocation) = inner.allocation {
            inner.send(&EngineEvent::Allocated(allocation));
        }
        Ok(())
    }

    fn detach(&self) {
        self.lock().daemon = None;
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Inner {
    fn send(&mut self, event: &EngineEvent) {
        if let Some(daemon) = &mut self.daemon
            && let Err(error) = framing::write(daemon, event)
        {
            eprintln!("lost the daemon: {error}");
            self.daemon = None;
        }
    }
}

/// Handles one daemon at a time, forever. Returns if a daemon leaves before starting the VM.
pub fn serve(listener: &UnixListener, reporter: &Reporter, on_command: impl Fn(EngineCommand)) {
    for stream in listener.incoming() {
        let result = stream.and_then(|stream| {
            reporter.attach(&stream)?;
            let mut reader = BufReader::new(stream);
            loop {
                match framing::read(&mut reader) {
                    Ok(Some(command)) => on_command(command),
                    Ok(None) => return Ok(()),
                    Err(error) => return Err(io::Error::other(error)),
                }
            }
        });
        reporter.detach();
        if let Err(error) = result {
            eprintln!("control connection: {error}");
        }
        if reporter.state() == EngineState::Idle {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::thread;

    fn next(reader: &mut BufReader<UnixStream>) -> EngineEvent {
        framing::read(reader).unwrap().unwrap()
    }

    #[test]
    fn a_new_daemon_learns_the_current_state() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s");
        let listener = UnixListener::bind(&path).unwrap();
        let reporter = Reporter::new();
        let (commands, received) = mpsc::channel();

        thread::scope(|scope| {
            scope.spawn(|| serve(&listener, &reporter, |c| commands.send(c).unwrap()));

            let mut first = BufReader::new(UnixStream::connect(&path).unwrap());
            let hello = |state| EngineEvent::Hello {
                protocol: PROTOCOL,
                pid: std::process::id(),
                state,
            };
            assert_eq!(next(&mut first), hello(EngineState::Idle));
            framing::write(first.get_mut(), &EngineCommand::Pause).unwrap();
            assert_eq!(received.recv().unwrap(), EngineCommand::Pause);
            reporter.set_state(EngineState::Running);
            assert_eq!(
                next(&mut first),
                EngineEvent::State {
                    state: EngineState::Running
                }
            );
            let allocation = Allocation {
                cpus: 2,
                memory_mib: 512,
            };
            reporter.allocated(allocation);
            assert_eq!(next(&mut first), EngineEvent::Allocated(allocation));
            drop(first);

            let mut second = BufReader::new(UnixStream::connect(&path).unwrap());
            assert_eq!(next(&mut second), hello(EngineState::Running));
            assert_eq!(next(&mut second), EngineEvent::Allocated(allocation));

            // Back to idle, so that `serve` returns when this connection closes.
            reporter.set_state(EngineState::Idle);
            drop(second);
        });
    }
}
