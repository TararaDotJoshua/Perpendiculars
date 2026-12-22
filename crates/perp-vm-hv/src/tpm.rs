//! Talks to the TPM, which runs as a program of its own.
//!
//! It holds the guest's secrets and runs a lot of code on what the guest sends, so it is kept
//! away from everything else. It gets each command as its length in four bytes and the command,
//! and answers in the same way. It ends when the connection does.

use perp_devices::tpm::{self, Tpm};
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Child, Command};
use std::time::{Duration, Instant};

/// The slowest commands create keys, which takes a few seconds at most.
const LONGEST_COMMAND: Duration = Duration::from_secs(60);
const LONGEST_EXIT: Duration = Duration::from_secs(2);

pub struct TpmProcess {
    child: Child,
    connection: UnixStream,
}

impl TpmProcess {
    /// Turns on the TPM that keeps its contents in the file `state`.
    pub fn new(state: &Path) -> io::Result<Self> {
        let program = std::env::current_exe()?.with_file_name("perp-tpm");
        Self::start(Command::new(program).arg(state))
    }

    fn start(command: &mut Command) -> io::Result<Self> {
        let (connection, theirs) = UnixStream::pair()?;
        connection.set_read_timeout(Some(LONGEST_COMMAND))?;
        connection.set_write_timeout(Some(LONGEST_COMMAND))?;
        let input: OwnedFd = theirs.try_clone()?.into();
        let output: OwnedFd = theirs.into();
        let child = command.stdin(input).stdout(output).spawn()?;
        Ok(Self { child, connection })
    }
}

impl Tpm for TpmProcess {
    fn execute(&mut self, command: &[u8]) -> io::Result<Vec<u8>> {
        let mut message = (command.len() as u32).to_le_bytes().to_vec();
        message.extend(command);
        let result = self.connection.write_all(&message).and_then(|()| {
            let mut len = [0; 4];
            self.connection.read_exact(&mut len)?;
            let len = u32::from_le_bytes(len);
            if u64::from(len) > tpm::SIZE {
                return Err(io::Error::other("the response is too long"));
            }
            let mut response = vec![0; len as usize];
            self.connection.read_exact(&mut response)?;
            Ok(response)
        });
        if result.is_err() {
            // A late answer must not look like the answer to the next command.
            let _ = self.connection.shutdown(Shutdown::Both);
        }
        result
    }
}

impl Drop for TpmProcess {
    fn drop(&mut self) {
        let _ = self.connection.shutdown(Shutdown::Both);
        let started = Instant::now();
        while matches!(self.child.try_wait(), Ok(None)) {
            if started.elapsed() > LONGEST_EXIT {
                let _ = self.child.kill();
                let _ = self.child.wait();
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn carries_commands_and_answers() {
        // Sends back everything it gets.
        let mut tpm = TpmProcess::start(&mut Command::new("/bin/cat")).unwrap();
        for len in [10, 4000, 11] {
            assert_eq!(
                tpm.execute(&vec![len as u8; len]).unwrap(),
                vec![len as u8; len]
            );
        }
    }

    #[test]
    fn a_dead_tpm_is_an_error() {
        let mut tpm = TpmProcess::start(&mut Command::new("/usr/bin/true")).unwrap();
        assert!(tpm.execute(&[0; 10]).is_err());
        assert!(tpm.execute(&[0; 10]).is_err());
    }

    #[test]
    fn answers_that_are_too_long_are_refused() {
        let mut command = Command::new("/bin/sh");
        command.args([
            "-c",
            "printf '\\377\\377\\377\\177xxxxxxxxxxxxxxx'; cat >/dev/null",
        ]);
        let mut tpm = TpmProcess::start(&mut command).unwrap();
        assert!(tpm.execute(&[0; 10]).is_err());
    }
}
