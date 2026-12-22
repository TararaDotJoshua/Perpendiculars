use perp_proto::Paths;
use perpd::engine::Programs;
use perpd::registry::Registry;
use perpd::server;
use std::error::Error;
use std::fs::{self, DirBuilder, File, TryLockError};
use std::os::unix::fs::DirBuilderExt;
use std::path::PathBuf;
use std::process::ExitCode;
use tokio::net::UnixListener;
use tokio::signal::unix::{SignalKind, signal};

#[tokio::main]
async fn main() -> ExitCode {
    match run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("perpd: {error}");
            ExitCode::FAILURE
        }
    }
}

async fn run() -> Result<(), Box<dyn Error>> {
    let paths = Paths::from_env()?;
    for dir in [paths.root().to_owned(), paths.vms(), paths.sockets()] {
        // Only this user may see the VMs or talk to the daemon.
        DirBuilder::new().recursive(true).mode(0o700).create(&dir)?;
    }

    let lock = File::create(paths.daemon_lock())?;
    match lock.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => return Err("another perpd is already running".into()),
        Err(TryLockError::Error(error)) => return Err(error.into()),
    }

    // Adopt VMs before accepting requests, so that nobody sees a running VM as stopped.
    let registry = Registry::open(paths.clone(), engine_programs()?).await?;

    let socket = paths.daemon_socket();
    // With the lock held, a socket here can only be left over from a crash.
    if socket.exists() {
        fs::remove_file(&socket)?;
    }
    let listener = UnixListener::bind(&socket)
        .map_err(|error| format!("cannot listen on {}: {error}", socket.display()))?;

    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    // Closing the terminal that started the daemon must not end it.
    let _hangup = signal(SignalKind::hangup())?;
    eprintln!("perpd {} is ready", env!("CARGO_PKG_VERSION"));
    tokio::select! {
        () = server::serve(listener, registry) => {}
        _ = terminate.recv() => {}
        _ = interrupt.recv() => {}
    }
    fs::remove_file(&socket)?;
    eprintln!("perpd has stopped");
    Ok(())
}

/// They are installed next to this program, except that ours is an app of its own inside the
/// menu bar app. Otherwise macOS takes its windows for that app. `PERP_ENGINE` replaces both for
/// testing.
fn engine_programs() -> Result<Programs, Box<dyn Error>> {
    if let Some(path) = std::env::var_os("PERP_ENGINE").map(PathBuf::from) {
        return Ok(Programs {
            apple: path.clone(),
            own: path,
        });
    }
    let daemon = std::env::current_exe()?;
    Ok(Programs {
        apple: daemon.with_file_name("perp-vm-apple"),
        own: [
            "perp-vm-hv",
            "../Helpers/Virtual Machine.app/Contents/MacOS/perp-vm-hv",
        ]
        .map(|path| daemon.with_file_name(path))
        .into_iter()
        .find(|path| path.exists())
        .ok_or("perp-vm-hv is missing")?,
    })
}
