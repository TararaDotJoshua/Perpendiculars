//! An interactive serial console.

use rustix::termios::{OptionalActions, Termios, isatty, tcgetattr, tcsetattr};
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::thread;

/// Ctrl-], as in telnet.
const DETACH: u8 = 0x1d;

/// Connects the terminal to the guest until the user detaches or the VM ends.
pub fn attach(socket: &Path) -> io::Result<()> {
    let mut from_guest = UnixStream::connect(socket)?;
    let mut to_guest = from_guest.try_clone()?;
    let raw = RawTerminal::enter()?;
    if raw.is_some() {
        eprint!("Connected. Press Ctrl-] to leave, or Return to see a prompt.\r\n");
    }

    let interactive = raw.is_some();
    thread::spawn(move || {
        let mut stdin = io::stdin().lock();
        let mut buffer = [0; 1024];
        while let Ok(count @ 1..) = stdin.read(&mut buffer) {
            let typed = &buffer[..count];
            let detach = typed.iter().position(|b| interactive && *b == DETACH);
            if to_guest
                .write_all(&typed[..detach.unwrap_or(count)])
                .is_err()
            {
                return;
            }
            if detach.is_some() {
                // Ends the copy below.
                let _ = to_guest.shutdown(Shutdown::Both);
                return;
            }
        }
        // Input from a file or pipe has ended. Keep showing what the guest prints.
    });

    let mut stdout = io::stdout().lock();
    let mut buffer = [0; 16 * 1024];
    while let Ok(count @ 1..) = from_guest.read(&mut buffer) {
        stdout.write_all(&buffer[..count])?;
        stdout.flush()?;
    }
    drop(raw);
    if interactive {
        eprintln!("\nDisconnected.");
    }
    Ok(())
}

/// Passes every key to the guest, and puts the terminal back when dropped.
struct RawTerminal(Termios);

impl RawTerminal {
    fn enter() -> io::Result<Option<Self>> {
        let stdin = io::stdin();
        if !isatty(&stdin) {
            return Ok(None);
        }
        let original = tcgetattr(&stdin)?;
        let mut raw = original.clone();
        raw.make_raw();
        tcsetattr(&stdin, OptionalActions::Now, &raw)?;
        Ok(Some(Self(original)))
    }
}

impl Drop for RawTerminal {
    fn drop(&mut self) {
        let _ = tcsetattr(io::stdin(), OptionalActions::Now, &self.0);
    }
}
