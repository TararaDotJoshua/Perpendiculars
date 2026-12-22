//! Plays the host for an agent that runs in some Windows, without a virtual machine around it, and
//! with a clipboard that is not the user's:
//!
//!     cargo run -p perp-agent-host --example listen -- 192.168.1.2:7717 SECRET FOLDER [AGENT.cs]
//!
//! Everybody on the network can connect, so make up a new secret each time. Lines on standard
//! input are commands: `copy TYPE FILE` puts the content of a file on the clipboard, `files PATH…`
//! puts files on it, `types` shows what there is, `focus on|off`, and `way both|to-guest|to-host|off`.
//! `watch on|off` prints the guest's windows whenever one changes. With `LEFT TOP WIDTH HEIGHT` after
//! it, they get only this room, and the taskbar goes away. And `window ID ORDER` does
//! something with one: see [`Order`].

use objc2::runtime::ProtocolObject;
use objc2_app_kit::{NSPasteboard, NSPasteboardItem, NSPasteboardWriting};
use objc2_foundation::{NSArray, NSData, NSDate, NSRunLoop, NSString, NSURL};
use perp_agent_host::{Directions, Host, MacBoard, Order, Program, Watcher};
use std::io::{self, BufRead};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::os::unix::net::UnixStream;
use std::process::ExitCode;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

const NAME: &str = "perpendiculars-test";

/// Copies in both directions until both are over.
fn connect(outside: TcpStream, inside: UnixStream) -> io::Result<()> {
    outside.set_nodelay(true)?;
    let (mut from, mut to) = (outside.try_clone()?, inside.try_clone()?);
    std::thread::spawn(move || {
        let _ = io::copy(&mut from, &mut to);
        let _ = to.shutdown(Shutdown::Write);
    });
    let (mut from, mut to) = (inside, outside);
    std::thread::spawn(move || {
        let _ = io::copy(&mut from, &mut to);
        let _ = to.shutdown(Shutdown::Write);
    });
    Ok(())
}

fn run(line: &str, host: &Host, start: Instant) -> Result<String, Box<dyn std::error::Error>> {
    let board = NSPasteboard::pasteboardWithName(&NSString::from_str(NAME));
    let words: Vec<_> = line.split(' ').collect();
    Ok(match words[..] {
        ["copy", name, file] => {
            let data = NSData::with_bytes(&std::fs::read(file)?);
            board.clearContents();
            let is_there = board.setData_forType(Some(&data), &NSString::from_str(name));
            format!("copied: {is_there}")
        }
        ["files", ref paths @ ..] => {
            let items: Vec<_> = paths
                .iter()
                .filter_map(|path| {
                    let url = NSURL::fileURLWithPath(&NSString::from_str(path)).absoluteString()?;
                    let item = NSPasteboardItem::new();
                    item.setString_forType(&url, &NSString::from_str("public.file-url"));
                    Some(ProtocolObject::<dyn NSPasteboardWriting>::from_retained(
                        item,
                    ))
                })
                .collect();
            board.clearContents();
            let is_there = board.writeObjects(&NSArray::from_retained_slice(&items));
            format!("copied: {is_there}")
        }
        ["types"] => {
            let types = board.types();
            let types = types.iter().flat_map(|types| types.iter());
            let types: Vec<_> = types.map(|name| name.to_string()).collect();
            let items = board.pasteboardItems().map_or(0, |items| items.count());
            format!("{items} items: {}", types.join(", "))
        }
        ["focus", state] => {
            host.set_focus(state == "on");
            "ok".into()
        }
        ["way", way] => {
            host.set_clipboard(Directions {
                to_guest: matches!(way, "both" | "to-guest"),
                to_host: matches!(way, "both" | "to-host"),
            });
            "ok".into()
        }
        ["watch", "off"] => {
            host.watch_windows(None, None);
            "ok".into()
        }
        ["watch", _, ref room @ ..] => {
            let room: Result<Vec<i32>, _> = room.iter().map(|number| number.parse()).collect();
            let room: Option<[i32; 4]> = room?.try_into().ok();
            let watcher: Watcher = Arc::new(move |windows| {
                let time = start.elapsed().as_millis();
                let Some(windows) = windows else {
                    return println!("{time} ms: covered");
                };
                let list: Vec<_> = windows.iter().map(|window| format!("  {window}")).collect();
                println!("{time} ms: {} windows\n{}", list.len(), list.join("\n"));
            });
            host.watch_windows(Some(watcher), room.map(Into::into));
            "ok".into()
        }
        ["window", id, ref order @ ..] => {
            let order: Order = order.join(" ").parse()?;
            let is_asked = host.order_window(id.parse()?, order);
            format!("{} ms: asked: {is_asked}", start.elapsed().as_millis())
        }
        _ => return Err("unknown command".into()),
    })
}

fn main() -> ExitCode {
    let arguments: Vec<_> = std::env::args().skip(1).collect();
    let [address, secret, folder, rest @ ..] = &arguments[..] else {
        eprintln!("expected an address, a secret and a folder");
        return ExitCode::FAILURE;
    };
    let program = rest.first().map(|path| Program {
        build: "test".into(),
        content: std::fs::read(path).expect("cannot read the agent"),
    });
    let host = Host::new(
        secret.clone(),
        program,
        Arc::new(MacBoard::named(NAME, folder.into())),
    );
    host.set_clipboard(Directions {
        to_guest: true,
        to_host: true,
    });
    host.set_focus(true);
    let listener = TcpListener::bind(address).expect("cannot listen");
    std::thread::spawn({
        let host = host.clone();
        move || {
            for stream in listener.incoming().map_while(Result::ok) {
                let (inside, other) = UnixStream::pair().expect("no sockets");
                if connect(stream, inside).is_ok() {
                    host.serve(other);
                }
            }
        }
    });
    let (send, lines) = mpsc::channel();
    std::thread::spawn(move || {
        for line in io::stdin().lock().lines().map_while(Result::ok) {
            let _ = send.send(line);
        }
    });
    // Pasting asks the main thread for the content, so that has to listen.
    let run_loop = NSRunLoop::mainRunLoop();
    let start = Instant::now();
    loop {
        run_loop.runUntilDate(&NSDate::dateWithTimeIntervalSinceNow(0.02));
        match lines.recv_timeout(Duration::from_millis(1)) {
            Ok(line) => match run(&line, &host, start) {
                Ok(answer) => println!("{answer}"),
                Err(error) => println!("{error}"),
            },
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => return ExitCode::SUCCESS,
        }
    }
}
