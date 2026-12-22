//! The programs in a guest.

use crate::client::Client;
use perp_agent_proto::errand::{Answer, Errand};
use perp_agent_proto::framing;
use perp_config::apps::{App, AppList};
use perp_config::{Bundle, MacFiles};
use perp_proto::api::{self, ApiError, ErrorCode, VmInfo, VmState};
use std::fs;
use std::io::{self, BufReader};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::thread::sleep;
use std::time::{Duration, Instant};

/// How long somebody may take to sign in.
const PATIENCE: Duration = Duration::from_secs(15 * 60);

pub fn list(vm: &VmInfo, refresh: bool) -> Result<AppList, ApiError> {
    if refresh {
        let socket = vm.command_socket.as_deref().ok_or_else(|| {
            let message = "only a running Windows VM can list its programs again";
            ApiError::new(ErrorCode::InvalidState, message)
        })?;
        match ask(socket, &Errand::RefreshApps).map_err(ApiError::internal)? {
            Answer::Done => {}
            Answer::NotYet => {
                let message = "nobody is signed in to Windows, or it does not have the tools";
                return Err(ApiError::new(ErrorCode::InvalidState, message));
            }
            Answer::Failed { reason } => return Err(ApiError::internal(reason)),
        }
    }
    let list = AppList::load(&Bundle::new(&vm.path)).map_err(ApiError::internal)?;
    list.ok_or_else(|| {
        let message = "Windows has not listed its programs yet. It does so shortly after \
                       somebody signs in, if it has the tools from their disc";
        ApiError::new(ErrorCode::NotFound, message)
    })
}

/// Whether somebody means a file, and not a program that is called like that.
fn is_file(what: &str) -> bool {
    let path = Path::new(what);
    let looks_like_one = what.contains('/') || path.extension().is_some();
    what.starts_with(['/', '.']) || looks_like_one && path.exists()
}

fn find(vm: &VmInfo, what: &str) -> Result<App, ApiError> {
    let list = list(vm, false)?;
    let app = list.find(what).map_err(|others| {
        let message = if others.is_empty() {
            format!("{} has no program called {what:?}", vm.config.name)
        } else {
            format!("{what:?} could be {}", others.join(", "))
        };
        ApiError::new(ErrorCode::NotFound, message)
    })?;
    Ok(app.clone())
}

/// Opens a program, or files with it, starting the VM first if it has to. If `what` is a file, too,
/// the guest chooses the program. Returns a name for all that.
pub fn open(
    client: &mut Client,
    vm: &VmInfo,
    what: &str,
    files: &[PathBuf],
) -> Result<String, ApiError> {
    let (app, name) = if is_file(what) {
        (None, what.to_owned())
    } else {
        let app = find(vm, what)?;
        (Some(app.id), app.name)
    };
    let first = app.is_none().then(|| Path::new(what));
    let files = first.into_iter().chain(files.iter().map(PathBuf::as_path));
    let files: Vec<PathBuf> = files
        .map(|file| {
            // Windows does not know where we are, and links lead nowhere there.
            fs::canonicalize(file).map_err(|error| {
                let message = format!("cannot open {}: {error}", file.display());
                ApiError::new(ErrorCode::NotFound, message)
            })
        })
        .collect::<Result<_, _>>()?;
    if !files.is_empty() && vm.config.mac_files == MacFiles::Off {
        let message = format!(
            "{name} is out of reach: turn on \"Mac files\" for {0}, for example with \
             `perp set {0:?} --mac-files read-only`",
            vm.config.name
        );
        return Err(ApiError::new(ErrorCode::InvalidState, message));
    }
    // By ID, so that it stays the same one.
    let id = vm.config.id.to_string();
    let errand = Errand::Open { app, files };
    let start = Instant::now();
    let mut is_told = false;
    loop {
        let vm = client.call_vm(api::Command::Info { vm: id.clone() })?;
        let answer = match (vm.state, vm.command_socket.as_deref()) {
            (VmState::Stopped, _) if is_told => {
                let message = format!("{} was turned off", vm.config.name);
                return Err(ApiError::new(ErrorCode::InvalidState, message));
            }
            (VmState::Stopped, _) => {
                let vm = id.clone();
                let headless = false;
                client.call_vm(api::Command::Start { vm, headless })?;
                None
            }
            (VmState::Paused, _) => {
                client.call_vm(api::Command::Resume { vm: id.clone() })?;
                None
            }
            // Fails while the VM starts or stops.
            (_, Some(socket)) => ask(socket, &errand).ok(),
            (_, None) => None,
        };
        match answer {
            Some(Answer::Done) => return Ok(name),
            Some(Answer::Failed { reason }) => return Err(ApiError::internal(reason)),
            Some(Answer::NotYet) | None => {}
        }
        if !is_told {
            is_told = true;
            eprintln!("Waiting until somebody is signed in to {}", vm.config.name);
            // Where they can do that.
            let _ = client.call_vm(api::Command::ShowWindow { vm: id.clone() });
        }
        if start.elapsed() > PATIENCE {
            let message = "nobody has signed in";
            return Err(ApiError::new(ErrorCode::InvalidState, message));
        }
        sleep(Duration::from_millis(500));
    }
}

fn ask(socket: &Path, errand: &Errand) -> io::Result<Answer> {
    let mut stream = UnixStream::connect(socket)?;
    framing::write(&mut stream, errand)?;
    let answer = framing::read(&mut BufReader::new(stream)).map_err(io::Error::other)?;
    answer.ok_or_else(|| io::Error::other("the VM closed the connection"))
}
