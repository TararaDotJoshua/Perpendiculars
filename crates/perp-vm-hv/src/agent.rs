//! The agent for Windows, which travels as source code, and what connects to it.

use perp_agent_host::{Directions, Host, MacBoard, Program};
use perp_config::Clipboard;
use std::path::PathBuf;
use std::sync::Arc;

pub use perp_agent_proto::PORT;

const SOURCES: [&str; 11] = [
    include_str!("../../../agent/windows/Link.cs"),
    include_str!("../../../agent/windows/Pictures.cs"),
    include_str!("../../../agent/windows/Clipboard.cs"),
    include_str!("../../../agent/windows/Files.cs"),
    include_str!("../../../agent/windows/Popups.cs"),
    include_str!("../../../agent/windows/Windows.cs"),
    include_str!("../../../agent/windows/Pointer.cs"),
    include_str!("../../../agent/windows/Power.cs"),
    include_str!("../../../agent/windows/Apps.cs"),
    include_str!("../../../agent/windows/Run.cs"),
    include_str!("../../../agent/windows/Agent.cs"),
];

/// The agent that this build brings, as one file.
pub fn program() -> Program {
    let source = SOURCES.concat();
    // FNV-1a: only has to be another number for another source.
    let hash = source
        .bytes()
        .fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
        });
    let build = format!("{hash:016x}");
    // The compiler takes a file for UTF-8 only if it starts like this.
    let source = format!("\u{feff}{}", source.replace("{build}", &build));
    Program {
        build,
        content: source.into_bytes(),
    }
}

/// `folder` is for files from the guest, until somebody has pasted them.
pub fn host(secret: String, folder: PathBuf) -> Arc<Host> {
    let board = Arc::new(MacBoard::new(folder));
    Host::new(secret, Some(program()), board)
}

pub fn directions(clipboard: Clipboard) -> Directions {
    Directions {
        to_guest: matches!(clipboard, Clipboard::Both | Clipboard::MacToGuest),
        to_host: matches!(clipboard, Clipboard::Both | Clipboard::GuestToMac),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_agent_knows_its_build() {
        let program = program();
        let source = String::from_utf8(program.content).unwrap();
        let expected = format!("const string Build = \"{}\"", program.build);
        assert!(source.contains(&expected));
        // Only at the top of a namespace, or the files could not become one.
        assert!(!source.lines().any(|line| line.starts_with("using ")));
    }
}
