//! Shares a folder on a port of this Mac, for tests with real clients:
//!
//!     listen PORT FOLDER full|read-only USER PASSWORD
//!
//! Other programs on the Mac can connect too, so use it only for folders with test files.

use perp_smb::{Access, Server, Settings};
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::os::unix::net::UnixStream;
use std::process::ExitCode;
use std::sync::Arc;
use std::thread;

fn main() -> ExitCode {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let [port, root, access, user, password] = &arguments[..] else {
        eprintln!("usage: listen PORT FOLDER full|read-only USER PASSWORD");
        return ExitCode::FAILURE;
    };
    let access = match &access[..] {
        "full" => Access::Full,
        "read-only" => Access::ReadOnly,
        _ => {
            eprintln!("the access is \"full\" or \"read-only\"");
            return ExitCode::FAILURE;
        }
    };
    let settings = Settings {
        share: "Mac".into(),
        root: root.into(),
        access,
        user: user.clone(),
        password: password.clone(),
    };
    match listen(port, settings) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("cannot share {root}: {error}");
            ExitCode::FAILURE
        }
    }
}

fn listen(port: &str, settings: Settings) -> io::Result<()> {
    let port = port.parse().map_err(io::Error::other)?;
    let server = Arc::new(Server::new(settings)?);
    let listener = TcpListener::bind(("127.0.0.1", port))?;
    println!("listening on {}", listener.local_addr()?);
    for client in listener.incoming() {
        let client = client?;
        let server = server.clone();
        thread::spawn(move || {
            println!("connected");
            match bridge(client, &server) {
                Ok(()) => println!("disconnected"),
                Err(error) => println!("disconnected: {error}"),
            }
        });
    }
    Ok(())
}

/// Connects a client to the server as the app's network does.
fn bridge(client: TcpStream, server: &Server) -> io::Result<()> {
    client.set_nodelay(true)?;
    let (ours, theirs) = UnixStream::pair()?;
    let to_server = (client.try_clone()?, ours.try_clone()?);
    let to_client = (ours, client);
    let up = thread::spawn(move || {
        let _ = copy(&to_server.0, &to_server.1);
        let _ = to_server.1.shutdown(Shutdown::Write);
    });
    let down = thread::spawn(move || {
        let _ = copy(&to_client.0, &to_client.1);
        let _ = to_client.1.shutdown(Shutdown::Both);
    });
    let result = server.serve(theirs);
    let _ = down.join();
    let _ = up.join();
    result
}

fn copy(mut from: impl Read, mut to: impl Write) -> io::Result<()> {
    let mut buffer = vec![0; 1 << 18];
    loop {
        match from.read(&mut buffer)? {
            0 => return Ok(()),
            len => to.write_all(&buffer[..len])?,
        }
    }
}
