//! Does [`errand`](perp_agent_proto::errand)s in the guest for programs on the Mac.

use crate::apps::Catalog;
use crate::sharing::Sharing;
use perp_agent_host::Host;
use perp_agent_proto::errand::{Answer, Errand};
use perp_agent_proto::framing;
use perp_agent_proto::run::{Launch, Part};
use std::fs;
use std::io::{self, BufReader};
use std::net::Shutdown;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// What the errands need.
pub struct Services {
    pub host: Arc<Host>,
    pub catalog: Arc<Catalog>,
    pub sharing: Arc<Sharing>,
    /// Lets the user see what the guest shows.
    pub show: Box<dyn Fn() + Send + Sync>,
}

/// Listens at `socket`, which has to be in a folder that only this user can open.
pub fn serve(socket: &Path, services: Services) -> io::Result<()> {
    if let Err(error) = fs::remove_file(socket)
        && error.kind() != io::ErrorKind::NotFound
    {
        return Err(error);
    }
    let listener = UnixListener::bind(socket)?;
    let services = Arc::new(services);
    let name = std::thread::Builder::new().name("commands".into());
    name.spawn(move || {
        for stream in listener.incoming().flatten() {
            let services = services.clone();
            // If there is no thread for it, the connection closes.
            let _ = std::thread::Builder::new().spawn(move || {
                // Whoever asked is gone if it fails, and does not have to hear about it.
                let _ = answer(stream, &services);
            });
        }
    })?;
    Ok(())
}

fn answer(mut client: UnixStream, services: &Services) -> io::Result<()> {
    client.set_read_timeout(Some(Duration::from_secs(5)))?;
    let mut from_client = BufReader::new(client.try_clone()?);
    let errand = framing::read::<Errand>(&mut from_client).map_err(io::Error::other)?;
    client.set_read_timeout(None)?;
    let result = match errand {
        None => return Ok(()),
        Some(Errand::Run(launch)) => return run(client, from_client, launch, &services.host),
        Some(Errand::Open { app, files }) => open(app, &files, services),
        Some(Errand::RefreshApps) => services.catalog.refresh(),
    };
    let answer = match result {
        Ok(()) => Answer::Done,
        Err(error) if error.kind() == io::ErrorKind::NotConnected => Answer::NotYet,
        Err(error) => Answer::Failed {
            reason: error.to_string(),
        },
    };
    framing::write(&mut client, &answer)
}

fn open(app: Option<String>, files: &[PathBuf], services: &Services) -> io::Result<()> {
    let files: io::Result<_> = files
        .iter()
        .map(|file| services.sharing.guest_path(file))
        .collect();
    services.catalog.open(app, files?)?;
    (services.show)();
    Ok(())
}

fn run(
    mut client: UnixStream,
    mut from_client: BufReader<UnixStream>,
    launch: Launch,
    host: &Host,
) -> io::Result<()> {
    let mut from_guest = match host.run(launch) {
        Ok(reader) => reader,
        Err(error) => return Part::Failed(error.to_string()).write(&mut client),
    };
    let mut to_guest = from_guest.get_ref().try_clone()?;
    std::thread::Builder::new().spawn(move || {
        let _ = io::copy(&mut from_client, &mut to_guest);
        // Also ends the program, if it still runs.
        let _ = to_guest.shutdown(Shutdown::Both);
    })?;
    let result = io::copy(&mut from_guest, &mut client);
    let _ = client.shutdown(Shutdown::Both);
    result.map(|_| ())
}
