//! The guest's serial port: everything it prints goes to a log and to connected clients.

use std::fs::{self, File};
use std::io::{self, PipeReader, PipeWriter, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::Duration;

/// The guest decides how much it prints, so the log on disk has to be bounded.
/// At most twice this is kept, in the log and one older file.
const MAX_LOG_BYTES: u64 = 8 * 1024 * 1024;

/// The ends of the serial port to connect to the VM.
pub struct GuestPorts {
    /// The guest reads its input here.
    pub input: PipeReader,
    /// The guest writes its output here.
    pub output: PipeWriter,
}

type Clients = Arc<Mutex<Vec<(u64, UnixStream)>>>;

pub fn open(log: &Path, socket: &Path) -> io::Result<GuestPorts> {
    let mut log = BoundedLog::create(log, MAX_LOG_BYTES)?;
    match fs::remove_file(socket) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    let listener = UnixListener::bind(socket)?;
    let (mut from_guest, output) = io::pipe()?;
    let (input, to_guest) = io::pipe()?;
    let clients = Clients::default();

    let readers = clients.clone();
    thread::spawn(move || {
        let mut buffer = [0; 16 * 1024];
        while let Ok(count @ 1..) = from_guest.read(&mut buffer) {
            if let Err(error) = log.write(&buffer[..count]) {
                eprintln!("console log: {error}");
            }
            // A client that has stopped reading is dropped, so it cannot stall the guest.
            readers
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .retain_mut(|(_, client)| client.write_all(&buffer[..count]).is_ok());
        }
    });

    let to_guest = Arc::new(to_guest);
    thread::spawn(move || {
        for (id, client) in (0..).zip(listener.incoming()) {
            let clients = clients.clone();
            let to_guest = to_guest.clone();
            if let Err(error) = client.and_then(|c| attach(id, c, &clients, to_guest)) {
                eprintln!("console client: {error}");
            }
        }
    });

    Ok(GuestPorts { input, output })
}

fn attach(
    id: u64,
    mut client: UnixStream,
    clients: &Clients,
    to_guest: Arc<PipeWriter>,
) -> io::Result<()> {
    client.set_write_timeout(Some(Duration::from_secs(1)))?;
    let lock = |clients: &Clients, change: &mut dyn FnMut(&mut Vec<_>)| {
        change(&mut clients.lock().unwrap_or_else(PoisonError::into_inner));
    };
    let mut writer = Some(client.try_clone()?);
    lock(clients, &mut |list| {
        list.extend(writer.take().map(|w| (id, w)))
    });

    let clients = clients.clone();
    thread::spawn(move || {
        let _ = io::copy(&mut client, &mut &*to_guest);
        let _ = client.shutdown(Shutdown::Both);
        lock(&clients, &mut |list| list.retain(|(other, _)| *other != id));
    });
    Ok(())
}

/// A log that starts empty and moves itself aside to `<name>.1` when it gets too big.
struct BoundedLog {
    path: PathBuf,
    file: File,
    written: u64,
    limit: u64,
}

impl BoundedLog {
    fn create(path: &Path, limit: u64) -> io::Result<Self> {
        Ok(Self {
            path: path.to_owned(),
            file: File::create(path)?,
            written: 0,
            limit,
        })
    }

    fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        if self.written + bytes.len() as u64 > self.limit {
            let mut older = self.path.clone().into_os_string();
            older.push(".1");
            fs::rename(&self.path, older)?;
            *self = Self::create(&self.path, self.limit)?;
        }
        self.file.write_all(bytes)?;
        self.written += bytes.len() as u64;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_is_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("console.log");
        let mut log = BoundedLog::create(&path, 10).unwrap();
        for text in ["aaaa", "bbbb", "cccc", "dddd", "eeee"] {
            log.write(text.as_bytes()).unwrap();
        }
        assert_eq!(fs::read_to_string(&path).unwrap(), "eeee");
        assert_eq!(
            fs::read_to_string(dir.path().join("console.log.1")).unwrap(),
            "ccccdddd"
        );
    }

    #[test]
    fn clients_talk_to_the_guest() {
        let dir = tempfile::tempdir().unwrap();
        let (log, socket) = (dir.path().join("log"), dir.path().join("s"));
        let mut guest = open(&log, &socket).unwrap();

        let mut client = UnixStream::connect(&socket).unwrap();
        client.write_all(b"ls\n").unwrap();
        let mut typed = [0; 3];
        guest.input.read_exact(&mut typed).unwrap();
        assert_eq!(&typed, b"ls\n");

        // The guest received input, so the client is attached and will see this.
        guest.output.write_all(b"bin").unwrap();
        let mut printed = [0; 3];
        client.read_exact(&mut printed).unwrap();
        assert_eq!(&printed, b"bin");
        assert_eq!(fs::read(&log).unwrap(), b"bin");
    }
}
