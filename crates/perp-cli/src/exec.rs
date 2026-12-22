//! Runs a program in the guest, as if it were one here.

use perp_agent_proto::content::Sender;
use perp_agent_proto::errand::Errand;
use perp_agent_proto::framing;
use perp_agent_proto::run::{Launch, Part};
use std::io::{self, BufReader, IsTerminal, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::thread;

/// Returns the program's exit code. Interrupting us ends the program, too, because then the
/// connection closes.
pub fn run(socket: &Path, launch: Launch) -> io::Result<i32> {
    let mut stream = UnixStream::connect(socket)?;
    framing::write(&mut stream, &Errand::Run(launch))?;
    let to_guest = stream.try_clone()?;
    thread::spawn(move || {
        let stdin = io::stdin();
        let mut sender = Sender::new(to_guest);
        // Without a file or another program behind it, input comes line by line.
        let result = if stdin.is_terminal() {
            type_into(&mut sender)
        } else {
            io::copy(&mut stdin.lock(), &mut sender).map(|_| ())
        };
        // The program may be gone already.
        let _ = result.and_then(|()| sender.finish());
    });
    let mut from_guest = BufReader::new(stream);
    loop {
        let part = Part::read(&mut from_guest).map_err(|error| match error.kind() {
            io::ErrorKind::UnexpectedEof => io::Error::other("the connection ended too early"),
            _ => error,
        })?;
        match part {
            Part::Output(data) => pass_on(io::stdout().lock(), &data)?,
            Part::Errors(data) => pass_on(io::stderr().lock(), &data)?,
            Part::Ended(code) => return Ok(code),
            Part::Failed(reason) => return Err(io::Error::other(reason)),
        }
    }
}

fn pass_on(mut to: impl Write, data: &[u8]) -> io::Result<()> {
    to.write_all(data)?;
    to.flush()
}

fn type_into(sender: &mut Sender<UnixStream>) -> io::Result<()> {
    let mut line = String::new();
    while io::stdin().read_line(&mut line)? > 0 {
        // What Windows expects at the end of one.
        sender.write_all(line.trim_end_matches('\n').as_bytes())?;
        sender.write_all(b"\r\n")?;
        sender.flush()?;
        line.clear();
    }
    Ok(())
}
