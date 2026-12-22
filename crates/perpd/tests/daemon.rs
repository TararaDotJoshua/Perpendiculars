//! Runs the real daemon with a fake engine, and treats both badly.

use perp_config::MacFiles;
use perp_proto::Paths;
use perp_proto::api::{
    ApiError, Command, ConfigChange, CreateSpec, ErrorCode, NewGuest, Reply, Request, Response,
    StopMode, VmInfo, VmState,
};
use perp_proto::framing;
use rustix::process::{Pid, Signal, kill_process};
use std::io::BufReader;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Child, Stdio};
use std::thread;
use std::time::{Duration, Instant};
use tempfile::TempDir;

struct Daemon {
    // Dropped in this order: the process first, then its folder.
    process: Child,
    paths: Paths,
    _home: TempDir,
}

impl Daemon {
    fn new() -> Self {
        // Socket paths are limited to 103 bytes, which the default folder may already use up.
        let home = tempfile::Builder::new()
            .prefix("perp")
            .tempdir_in("/tmp")
            .unwrap();
        let paths = Paths::new(home.path());
        Self {
            process: spawn(&paths),
            paths,
            _home: home,
        }
    }

    /// Ends the daemon without warning and starts another.
    fn crash_and_restart(&mut self) {
        self.process.kill().unwrap();
        self.process.wait().unwrap();
        self.process = spawn(&self.paths);
    }

    fn call(&self, command: Command) -> Result<Reply, ApiError> {
        let socket = self.paths.daemon_socket();
        let mut stream = eventually(|| UnixStream::connect(&socket).ok());
        framing::write(&mut stream, &Request::new(command)).unwrap();
        match framing::read(&mut BufReader::new(stream)).unwrap().unwrap() {
            Response::Ok(reply) => Ok(reply),
            Response::Error(error) => Err(error),
        }
    }

    fn vm(&self, command: Command) -> Result<VmInfo, ApiError> {
        self.call(command).map(|reply| match reply {
            Reply::Vm(info) => *info,
            other => panic!("unexpected {other:?}"),
        })
    }

    fn create(&self, name: &str) -> Result<VmInfo, ApiError> {
        self.vm(Command::Create {
            spec: CreateSpec {
                name: name.into(),
                guest: NewGuest::Linux {
                    iso: None,
                    disk_image: None,
                },
                cpus: None,
                memory_mib: None,
                disk_bytes: None,
                display: None,
                network: true,
            },
        })
    }

    fn start(&self, vm: &str) -> Result<VmInfo, ApiError> {
        let vm = vm.into();
        self.vm(Command::Start { vm, headless: true })
    }

    fn stop(&self, vm: &str, how: StopMode) -> Result<VmInfo, ApiError> {
        let vm = vm.into();
        self.vm(Command::Stop { vm, how })
    }

    fn info(&self, vm: &str) -> VmInfo {
        self.vm(Command::Info { vm: vm.into() }).unwrap()
    }

    /// The process running a VM, as it introduces itself.
    fn engine_pid(&self, vm: &VmInfo) -> Pid {
        let log = vm.path.join("engine.log");
        let output = std::process::Command::new("/usr/sbin/lsof")
            .arg("-t")
            .arg(log)
            .output()
            .unwrap();
        let pid = String::from_utf8(output.stdout).unwrap();
        Pid::from_raw(pid.trim().parse().unwrap()).unwrap()
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        // A failed test must not leave engines behind. They belong to this daemon's VMs only.
        if let Ok(Reply::Vms(vms)) = self.call(Command::List) {
            for vm in vms.iter().filter(|vm| vm.state != VmState::Stopped) {
                let _ = self.stop(&vm.config.name, StopMode::Force);
            }
        }
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

fn spawn(paths: &Paths) -> Child {
    let daemon = PathBuf::from(env!("CARGO_BIN_EXE_perpd"));
    std::process::Command::new(&daemon)
        .env("PERP_HOME", paths.root())
        .env("PERP_ENGINE", daemon.with_file_name("examples/fake-engine"))
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap()
}

fn eventually<T>(mut attempt: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(value) = attempt() {
            return value;
        }
        assert!(Instant::now() < deadline, "timed out");
        thread::sleep(Duration::from_millis(10));
    }
}

const FORCE: StopMode = StopMode::Force;
const PATIENT: StopMode = StopMode::Graceful { timeout_secs: 10 };

#[test]
fn runs_a_vm_from_creation_to_deletion() {
    let daemon = Daemon::new();
    let vm = daemon.create("a").unwrap();
    assert_eq!(vm.state, VmState::Stopped);
    assert_eq!(daemon.start("a").unwrap().state, VmState::Running);
    let named = |vm: &str| vm.to_owned();
    let pause = Command::Pause { vm: named("A") };
    assert_eq!(daemon.vm(pause).unwrap().state, VmState::Paused);
    let resume = Command::Resume {
        vm: vm.config.id.to_string(),
    };
    assert_eq!(daemon.vm(resume).unwrap().state, VmState::Running);

    let delete = Command::Delete { vm: named("a") };
    let refused = daemon.call(delete.clone()).unwrap_err();
    assert_eq!(refused.code, ErrorCode::InvalidState);
    assert_eq!(daemon.stop("a", PATIENT).unwrap().state, VmState::Stopped);
    daemon.call(delete.clone()).unwrap();
    assert!(!vm.path.exists());
    assert_eq!(daemon.call(delete).unwrap_err().code, ErrorCode::NotFound);
}

#[test]
fn a_running_vm_gets_new_memory_when_it_starts_again() {
    let daemon = Daemon::new();
    daemon.create("a").unwrap();
    let change = |change| Command::Configure {
        vm: "a".to_owned(),
        change,
    };
    let started = daemon.start("a").unwrap();
    let before = started.allocation.unwrap();
    assert_eq!(before.memory_mib, started.config.memory_mib);
    assert!(started.pid.is_some());
    let more = ConfigChange {
        cpus: Some(before.cpus + 1),
        memory_mib: Some(before.memory_mib + 1024),
        ..ConfigChange::default()
    };
    let changed = daemon.vm(change(more)).unwrap();
    assert_eq!(changed.config.memory_mib, before.memory_mib + 1024);
    assert_eq!(changed.allocation, Some(before));

    let stopped = daemon.stop("a", PATIENT).unwrap();
    assert_eq!((stopped.allocation, stopped.pid), (None, None));
    let after = daemon.start("a").unwrap().allocation.unwrap();
    assert_eq!(after.cpus, before.cpus + 1);
    assert_eq!(after.memory_mib, before.memory_mib + 1024);

    let too_much = ConfigChange {
        cpus: Some(1000),
        ..ConfigChange::default()
    };
    let error = daemon.vm(change(too_much)).unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidArgument);
    let files = ConfigChange {
        mac_files: Some(MacFiles::Full),
        ..ConfigChange::default()
    };
    // This one is not Windows.
    let error = daemon.vm(change(files)).unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidArgument);
}

#[test]
fn names_are_unique_without_case() {
    let daemon = Daemon::new();
    daemon.create("Ubuntu").unwrap();
    let error = daemon.create("ubuntu").unwrap_err();
    assert_eq!(error.code, ErrorCode::AlreadyExists);
}

#[test]
fn a_vm_survives_a_daemon_crash() {
    let mut daemon = Daemon::new();
    for name in ["running", "paused", "stopped"] {
        daemon.create(name).unwrap();
    }
    let started = daemon.start("running").unwrap();
    daemon.start("paused").unwrap();
    let vm = "paused".to_owned();
    daemon.vm(Command::Pause { vm }).unwrap();
    let pid = daemon.engine_pid(&started);

    daemon.crash_and_restart();
    assert_eq!(daemon.info("running").state, VmState::Running);
    assert_eq!(daemon.info("paused").state, VmState::Paused);
    assert_eq!(daemon.info("stopped").state, VmState::Stopped);
    assert_eq!(daemon.engine_pid(&started), pid);

    // The new daemon controls them too, and notices when an adopted one dies.
    let vm = "paused".to_owned();
    daemon.vm(Command::Resume { vm }).unwrap();
    daemon.stop("paused", PATIENT).unwrap();
    kill_process(pid, Signal::KILL).unwrap();
    eventually(|| (daemon.info("running").state == VmState::Stopped).then_some(()));
    assert!(daemon.info("running").last_error.is_some());
}

#[test]
fn an_engine_crash_stops_only_its_vm() {
    let daemon = Daemon::new();
    daemon.create("a").unwrap();
    daemon.create("b").unwrap();
    let a = daemon.start("a").unwrap();
    daemon.start("b").unwrap();
    kill_process(daemon.engine_pid(&a), Signal::KILL).unwrap();
    eventually(|| (daemon.info("a").state == VmState::Stopped).then_some(()));
    let error = daemon.info("a").last_error.unwrap();
    assert!(error.contains("signal 9"), "{error}");
    assert_eq!(daemon.info("b").state, VmState::Running);

    let restarted = daemon.start("a").unwrap();
    assert_eq!(restarted.last_error, None);
}

#[test]
fn a_failed_start_says_why() {
    let daemon = Daemon::new();
    daemon.create("no-start").unwrap();
    let error = daemon.start("no-start").unwrap_err();
    assert_eq!(error.code, ErrorCode::EngineFailed);
    assert_eq!(error.message, "no bootable device");
    assert_eq!(daemon.info("no-start").state, VmState::Stopped);
}

#[test]
fn a_stubborn_guest_keeps_running_until_forced() {
    let daemon = Daemon::new();
    daemon.create("stubborn").unwrap();
    daemon.start("stubborn").unwrap();
    let impatient = StopMode::Graceful { timeout_secs: 1 };
    let error = daemon.stop("stubborn", impatient).unwrap_err();
    assert_eq!(error.code, ErrorCode::EngineFailed);
    assert_eq!(daemon.info("stubborn").state, VmState::Running);
    let stopped = daemon.stop("stubborn", FORCE).unwrap();
    assert_eq!(stopped.state, VmState::Stopped);
}
