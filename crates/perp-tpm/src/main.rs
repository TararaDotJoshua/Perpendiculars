//! The TPM of one guest. It is on for as long as this program runs.
//!
//! `perp-tpm FILE` reads commands from standard input, each with its length before it as four
//! bytes, and writes the responses to standard output in the same way. It ends with the input.
//!
//! FILE holds the TPM's secrets. If it does not exist, this is a new TPM.

mod library;

use library::{Store, Tpm};
use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::process::ExitCode;

/// The size of the buffer that the guest's hardware has for commands and responses.
const LARGEST: u32 = 3968;

struct StateFile {
    path: PathBuf,
    contents: Option<Vec<u8>>,
}

impl StateFile {
    fn open(path: PathBuf) -> io::Result<Self> {
        let contents = match fs::read(&path) {
            Ok(contents) => Some(contents),
            Err(error) if error.kind() == ErrorKind::NotFound => None,
            // Not a reason to start over: the guest may need the secrets in there.
            Err(error) => return Err(error),
        };
        Ok(Self { path, contents })
    }
}

impl Store for StateFile {
    fn load(&self) -> Option<&[u8]> {
        self.contents.as_deref()
    }

    /// Replaces the file as a whole, so that a crash cannot leave half of one behind.
    fn save(&mut self, contents: &[u8]) -> io::Result<()> {
        if self.contents.as_deref() == Some(contents) {
            return Ok(());
        }
        let mut name = self.path.clone().into_os_string();
        name.push(".new");
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&name)?;
        file.write_all(contents)?;
        file.sync_all()?;
        fs::rename(&name, &self.path)?;
        self.contents = Some(contents.to_vec());
        Ok(())
    }
}

fn serve(path: PathBuf) -> Result<(), String> {
    let mut output = library::take_output().map_err(|error| error.to_string())?;
    let store =
        StateFile::open(path.clone()).map_err(|error| format!("{}: {error}", path.display()))?;
    let mut tpm = Tpm::turn_on(Box::new(store), LARGEST).map_err(|error| error.to_string())?;
    let mut input = io::stdin().lock();
    loop {
        let mut len = [0; 4];
        match input.read_exact(&mut len) {
            Err(error) if error.kind() == ErrorKind::UnexpectedEof => return Ok(()),
            result => result.map_err(|error| error.to_string())?,
        }
        let len = u32::from_le_bytes(len);
        if len > LARGEST {
            return Err(format!("a command of {len} bytes is too long"));
        }
        let mut command = vec![0; len as usize];
        input
            .read_exact(&mut command)
            .map_err(|error| error.to_string())?;
        let response = tpm
            .execute(&mut command)
            .map_err(|error| error.to_string())?;
        send(&mut output, response).map_err(|error| error.to_string())?;
    }
}

fn send(output: &mut File, response: &[u8]) -> io::Result<()> {
    let mut message = (response.len() as u32).to_le_bytes().to_vec();
    message.extend(response);
    output.write_all(&message)
}

fn main() -> ExitCode {
    let mut arguments = std::env::args_os().skip(1);
    let (Some(path), None) = (arguments.next(), arguments.next()) else {
        eprintln!("usage: perp-tpm FILE");
        return ExitCode::from(2);
    };
    match serve(path.into()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("the TPM stopped: {error}");
            ExitCode::FAILURE
        }
    }
}
