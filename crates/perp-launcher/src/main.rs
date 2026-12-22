//! The program in the apps that [`perp_launcher`] makes. It opens one program of a guest, and is
//! gone when that has worked.

use std::error::Error;
use std::fs;
use std::io;
use std::path::PathBuf;
use std::process::{Command, ExitCode, Output, Stdio};

/// Of the app with everything else.
const MAIN_APP: &str = "org.perpendiculars.app";

fn main() -> ExitCode {
    let mut name = String::from("the program");
    match open(&mut name) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            complain(&format!("Cannot open {name}"), &error.to_string());
            ExitCode::FAILURE
        }
    }
}

fn open(name: &mut String) -> Result<(), Box<dyn Error>> {
    let contents = std::env::current_exe()?;
    let contents = contents.parent().and_then(|folder| folder.parent());
    let contents = contents.ok_or("this is not an app")?;
    if let Some(app) = contents.parent().and_then(|app| app.file_stem()) {
        *name = app.to_string_lossy().into_owned();
    }
    let text = fs::read_to_string(contents.join(perp_launcher::TARGET))?;
    let mut lines = text.lines();
    let mut next = || lines.next().ok_or("this app is damaged");
    let (command, machine, program, home) = (next()?, next()?, next()?, next()?);

    let run = |command: PathBuf| -> io::Result<Output> {
        let mut command = Command::new(command);
        command.args(["open", "--", machine, program]);
        if !home.is_empty() {
            command.env("PERP_HOME", home);
        }
        command.stdin(Stdio::null()).output()
    };
    let output = match run(command.into()) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            // It has been moved. The next start of it makes this app again.
            let app = find().ok_or("Perpendiculars is not on this Mac anymore.")?;
            run(app.join("Contents/MacOS/perp"))?
        }
        output => output?,
    };
    if output.status.success() {
        return Ok(());
    }
    let text = String::from_utf8_lossy(&output.stderr);
    // There may be news about the VM before it.
    let reason = text.lines().find_map(|line| line.strip_prefix("perp: "));
    let reason = reason.unwrap_or(text.trim());
    Err(reason.into())
}

fn find() -> Option<PathBuf> {
    let output = Command::new("/usr/bin/mdfind")
        .arg(format!("kMDItemCFBundleIdentifier == '{MAIN_APP}'"))
        .output()
        .ok()?;
    let text = String::from_utf8(output.stdout).ok()?;
    let mut apps = text.lines().map(PathBuf::from);
    apps.find(|app| app.join("Contents/MacOS/perp").exists())
}

/// Shows a message, and waits until somebody has read it.
fn complain(title: &str, message: &str) {
    let script = [
        "on run argv",
        "display alert (item 1 of argv) message (item 2 of argv) as critical",
        "end run",
    ];
    let mut command = Command::new("/usr/bin/osascript");
    for line in script {
        command.args(["-e", line]);
    }
    if command.args([title, message]).output().is_err() {
        eprintln!("{title}: {message}");
    }
}
