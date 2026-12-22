//! The state machine of one VM. Pure: it decides, [`crate::vm`] acts.
//!
//! [`Machine::request`] is for what users want, and can be refused. [`Machine::observe`] is for
//! what has happened, and cannot.

use perp_proto::api::{ApiError, ErrorCode, VmState};
use perp_proto::engine::EngineState;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Request {
    Start,
    Install,
    Pause,
    Resume,
    Shutdown,
    ForceStop,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Fact {
    /// The engine reports the VM's state.
    Engine(EngineState),
    /// The engine could not do what it was asked; the VM is still in this state.
    Rejected(EngineState, String),
    InstallProgress(f64),
    /// The guest did not shut down in time and is still running.
    ShutdownTimedOut(String),
    /// The VM has ended, but its process has not exited yet.
    Ended(Option<String>),
    /// The process is gone, for the given reason if there was no [`Fact::Ended`] before it.
    ProcessGone(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Machine {
    state: VmState,
    last_error: Option<String>,
    install_progress: Option<f64>,
    ended: bool,
}

impl Default for Machine {
    fn default() -> Self {
        Self {
            state: VmState::Stopped,
            last_error: None,
            install_progress: None,
            ended: false,
        }
    }
}

impl Machine {
    pub fn state(&self) -> VmState {
        self.state
    }

    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    pub fn install_progress(&self) -> Option<f64> {
        self.install_progress
    }

    pub fn request(&mut self, request: Request) -> Result<(), ApiError> {
        use VmState::*;
        let next = match (request, self.state) {
            (Request::Start, Stopped) => Starting,
            (Request::Install, Stopped) => Installing,
            (Request::Pause, Running) => Pausing,
            (Request::Resume, Paused) => Resuming,
            (Request::Shutdown, Running) => Stopping,
            // Also while stopping: that is how to insist when a guest does not shut down.
            (Request::ForceStop, state) if state != Stopped => Stopping,
            _ => return Err(self.refuse(request)),
        };
        self.last_error = None;
        self.enter(next);
        Ok(())
    }

    pub fn observe(&mut self, fact: Fact) {
        match fact {
            Fact::Engine(engine) => {
                if let Some(state) = self.follow(engine) {
                    self.enter(state);
                }
            }
            Fact::Rejected(engine, message) => {
                self.last_error = Some(message);
                if let Some(state) = vm_state(engine) {
                    self.enter(state);
                }
            }
            Fact::InstallProgress(fraction) => {
                if self.state == VmState::Installing {
                    self.install_progress = Some(fraction.clamp(0.0, 1.0));
                }
            }
            Fact::ShutdownTimedOut(message) => {
                if self.state == VmState::Stopping {
                    self.last_error = Some(message);
                    self.enter(VmState::Running);
                }
            }
            Fact::Ended(error) => {
                self.last_error = error;
                self.ended = true;
                // Not stopped yet: until the process exits, it still has the disks open.
                self.enter(VmState::Stopping);
            }
            Fact::ProcessGone(reason) => {
                if !self.ended && self.state != VmState::Stopped {
                    self.last_error = Some(reason);
                }
                self.enter(VmState::Stopped);
            }
        }
    }

    /// The state to take on when the engine reports `engine`, if any.
    fn follow(&self, engine: EngineState) -> Option<VmState> {
        use VmState::*;
        let reported = vm_state(engine)?;
        let ignore = match self.state {
            // On the way down, only the end counts.
            Stopping => true,
            // The engine has not acted on the request yet.
            Pausing => reported == Running,
            Resuming => reported == Paused,
            _ => false,
        };
        (!ignore).then_some(reported)
    }

    fn enter(&mut self, state: VmState) {
        self.state = state;
        if state != VmState::Installing {
            self.install_progress = None;
        }
        if state == VmState::Stopped {
            self.ended = false;
        }
    }

    fn refuse(&self, request: Request) -> ApiError {
        use VmState::*;
        let state = self.state;
        let message = match (request, state) {
            (Request::Shutdown, Paused) => {
                "the VM is paused, so its guest cannot shut down; resume it first, or force it to stop"
                    .to_owned()
            }
            (Request::Shutdown, Installing) => {
                "macOS is being installed; force the VM to stop to cancel that".to_owned()
            }
            (Request::Shutdown | Request::ForceStop, Stopped) => {
                "the VM is already stopped".to_owned()
            }
            (Request::Start, Running) => "the VM is already running".to_owned(),
            (Request::Start, Paused) => "the VM is paused; resume it instead".to_owned(),
            _ => {
                let verb = match request {
                    Request::Start => "started",
                    Request::Install => "installed",
                    Request::Pause => "paused",
                    Request::Resume => "resumed",
                    Request::Shutdown | Request::ForceStop => "stopped",
                };
                format!("the VM is {state}, so it cannot be {verb}")
            }
        };
        ApiError::new(ErrorCode::InvalidState, message)
    }
}

fn vm_state(engine: EngineState) -> Option<VmState> {
    Some(match engine {
        EngineState::Idle => return None,
        EngineState::Installing => VmState::Installing,
        EngineState::Starting => VmState::Starting,
        EngineState::Running => VmState::Running,
        EngineState::Pausing => VmState::Pausing,
        EngineState::Paused => VmState::Paused,
        EngineState::Resuming => VmState::Resuming,
        EngineState::Stopping => VmState::Stopping,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use VmState::*;

    const ALL_STATES: [VmState; 8] = [
        Stopped, Installing, Starting, Running, Pausing, Paused, Resuming, Stopping,
    ];

    fn in_state(state: VmState) -> Machine {
        Machine {
            state,
            ..Machine::default()
        }
    }

    fn gone() -> Fact {
        Fact::ProcessGone("killed by signal 9".into())
    }

    #[test]
    fn full_life_cycle() {
        let mut vm = Machine::default();
        vm.request(Request::Start).unwrap();
        assert_eq!(vm.state(), Starting);
        vm.observe(Fact::Engine(EngineState::Idle));
        vm.observe(Fact::Engine(EngineState::Starting));
        assert_eq!(vm.state(), Starting);
        vm.observe(Fact::Engine(EngineState::Running));
        vm.request(Request::Pause).unwrap();
        vm.observe(Fact::Engine(EngineState::Pausing));
        assert_eq!(vm.state(), Pausing);
        vm.observe(Fact::Engine(EngineState::Paused));
        vm.request(Request::Resume).unwrap();
        vm.observe(Fact::Engine(EngineState::Resuming));
        vm.observe(Fact::Engine(EngineState::Running));
        vm.request(Request::Shutdown).unwrap();
        assert_eq!(vm.state(), Stopping);
        vm.observe(Fact::Ended(None));
        assert_eq!(vm.state(), Stopping, "the process still holds the disks");
        vm.observe(gone());
        assert_eq!(vm, Machine::default());
    }

    #[test]
    fn requests_are_accepted_only_in_the_right_states() {
        for (request, allowed, next) in [
            (Request::Start, &[Stopped][..], Starting),
            (Request::Install, &[Stopped], Installing),
            (Request::Pause, &[Running], Pausing),
            (Request::Resume, &[Paused], Resuming),
            (Request::Shutdown, &[Running], Stopping),
            (Request::ForceStop, &ALL_STATES[1..], Stopping),
        ] {
            for state in ALL_STATES {
                let mut vm = in_state(state);
                let result = vm.request(request);
                if allowed.contains(&state) {
                    assert_eq!(result, Ok(()), "{request:?} while {state}");
                    assert_eq!(vm.state(), next);
                } else {
                    let error = result.unwrap_err();
                    assert_eq!(error.code, ErrorCode::InvalidState);
                    assert_eq!(vm.state(), state, "a refused request changes nothing");
                }
            }
        }
    }

    #[test]
    fn losing_the_process_stops_the_vm_from_any_state() {
        for state in ALL_STATES {
            let mut vm = in_state(state);
            vm.observe(gone());
            assert_eq!(vm.state(), Stopped);
            let expected = (state != Stopped).then_some("killed by signal 9");
            assert_eq!(vm.last_error(), expected, "from {state}");
        }
    }

    #[test]
    fn the_engines_reason_wins_over_the_exit_status() {
        let mut vm = in_state(Starting);
        vm.observe(Fact::Ended(Some("no such disk".into())));
        vm.observe(gone());
        assert_eq!(vm.last_error(), Some("no such disk"));

        // The next run starts clean, and does not mistake a crash for that old ending.
        vm.request(Request::Start).unwrap();
        assert_eq!(vm.last_error(), None);
        vm.observe(gone());
        assert_eq!(vm.last_error(), Some("killed by signal 9"));
    }

    #[test]
    fn a_guest_that_ignores_the_power_button_keeps_running() {
        let mut vm = in_state(Running);
        vm.request(Request::Shutdown).unwrap();
        vm.observe(Fact::Engine(EngineState::Running));
        assert_eq!(vm.state(), Stopping, "running is not news while stopping");
        vm.observe(Fact::ShutdownTimedOut("too slow".into()));
        assert_eq!(vm.state(), Running);
        assert_eq!(vm.last_error(), Some("too slow"));

        vm.request(Request::Shutdown).unwrap();
        vm.request(Request::ForceStop).unwrap();
        assert_eq!(vm.state(), Stopping);
    }

    #[test]
    fn a_timeout_that_comes_too_late_is_ignored() {
        let mut vm = in_state(Stopped);
        vm.observe(Fact::ShutdownTimedOut("too slow".into()));
        assert_eq!(vm, Machine::default());
    }

    #[test]
    fn a_rejected_command_returns_to_the_real_state() {
        let mut vm = in_state(Running);
        vm.request(Request::Pause).unwrap();
        vm.observe(Fact::Engine(EngineState::Running));
        assert_eq!(vm.state(), Pausing);
        vm.observe(Fact::Rejected(EngineState::Running, "busy".into()));
        assert_eq!(vm.state(), Running);
        assert_eq!(vm.last_error(), Some("busy"));

        let mut vm = in_state(Running);
        vm.request(Request::Shutdown).unwrap();
        vm.observe(Fact::Rejected(EngineState::Running, "busy".into()));
        assert_eq!(vm.state(), Running);
    }

    #[test]
    fn a_new_daemon_adopts_the_engines_state() {
        for (engine, state) in [
            (EngineState::Running, Running),
            (EngineState::Paused, Paused),
            (EngineState::Installing, Installing),
        ] {
            let mut vm = Machine::default();
            vm.observe(Fact::Engine(engine));
            assert_eq!(vm.state(), state);
        }
    }

    #[test]
    fn progress_belongs_to_an_installation() {
        let mut vm = Machine::default();
        vm.observe(Fact::InstallProgress(0.5));
        assert_eq!(vm.install_progress(), None);
        vm.request(Request::Install).unwrap();
        vm.observe(Fact::InstallProgress(0.5));
        assert_eq!(vm.install_progress(), Some(0.5));
        vm.observe(Fact::InstallProgress(f64::INFINITY));
        assert_eq!(vm.install_progress(), Some(1.0));
        vm.observe(Fact::Ended(None));
        assert_eq!(vm.install_progress(), None);
    }
}
