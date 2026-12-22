//! What the process of a VM and the agent in its guest say to each other.
//!
//! The agent connects to [`PORT`] on the address of the network's gateway, which only this guest
//! can reach. Every connection starts with a [`Hello`] and a [`Welcome`]. One stays open for
//! messages, [`ToGuest`] and [`ToHost`]. Whatever may be long has a connection of its own, so
//! that nothing has to wait for it: see [`content`].
//!
//! Both sides are updated at different times, so unknown fields are ignored, and messages with an
//! unknown name arrive as `Unknown`.

pub mod apps;
pub mod content;
pub mod errand;
pub mod framing;
pub mod pointer;
pub mod run;
pub mod windows;

use serde::{Deserialize, Serialize};

pub const PORT: u16 = 7717;

/// Changes only when the two sides could not understand each other otherwise.
pub const PROTOCOL: u32 = 1;

/// The first message of every connection, from the agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hello {
    pub protocol: u32,
    /// Shows that this is the guest that the host has in mind. It does not make it trustworthy:
    /// every program in the guest can find out.
    pub secret: String,
    /// Which build of the agent this is. The host offers its own if that is another one.
    pub build: String,
    pub wants: Wants,
}

/// What a connection is for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "wants", rename_all = "snake_case")]
pub enum Wants {
    /// Messages in both directions, until one side leaves.
    Talk,
    /// The content of something that the host has offered. Follows the [`Welcome`].
    Get(Piece),
    /// To bring what the host asked for in a message with this ticket. Follows the [`Welcome`].
    Bring { ticket: u64 },
    /// The host's own build of the agent. Follows the [`Welcome`].
    Update,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "answer", rename_all = "snake_case")]
pub enum Welcome {
    Welcome {
        protocol: u32,
        /// The build of the agent that the host has, if any.
        build: Option<String>,
    },
    /// The host closes the connection after this.
    Refused { reason: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "message", rename_all = "snake_case")]
pub enum ToGuest {
    /// The clipboard of the Mac has something new.
    Clipboard(Offer),
    /// The host wants something that the guest has offered. The agent opens a connection with this
    /// ticket.
    Send {
        ticket: u64,
        #[serde(flatten)]
        piece: Piece,
    },
    /// Whether the host wants to hear about [`ToHost::Windows`]. At first it does not.
    Watch {
        windows: bool,
        /// The part of the screen where windows should be, if the host shows them among its own.
        /// The taskbar and the like are only in the way then.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        room: Option<windows::Area>,
    },
    /// Whether somebody looks at the guest's screen through the host. The host draws the pointer
    /// then, so the guest must not, but says what it looks like with [`ToHost::Pointer`]. The guest
    /// also keeps its screen on.
    Screen { watched: bool },
    /// Something to do with one of the guest's windows.
    Window {
        id: u64,
        #[serde(flatten)]
        order: windows::Order,
    },
    /// The user has pressed a button of the mouse or let go of it, so a window may change now. The
    /// host wants to hear about that before it can be seen.
    Hurry,
    /// The host wants to know which programs there are. The agent opens a connection with this
    /// ticket. See [`apps`].
    Apps { ticket: u64 },
    /// Opens one of those programs, as the Start menu would, with each of the files. Without a
    /// program, the guest chooses. The agent opens a connection with this ticket, and says
    /// [`apps::Opened`] there.
    Open {
        ticket: u64,
        app: Option<String>,
        /// Paths on a network drive, like `\\server\share\folder\file`.
        files: Vec<String>,
    },
    /// Starts a program. The agent opens a connection with this ticket for it. See [`run`].
    Run {
        ticket: u64,
        #[serde(flatten)]
        launch: run::Launch,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "message", rename_all = "snake_case")]
pub enum ToHost {
    /// The clipboard of the guest has something new.
    Clipboard(Offer),
    /// All windows of the guest, from the front to the back. Comes again whenever one changes.
    Windows {
        windows: Vec<windows::Window>,
        /// Something else is in front of all of them, which is no window: the lock screen, or a
        /// question that only the administrator may answer.
        #[serde(default)]
        covered: bool,
    },
    /// What the pointer looks like from now on. Nothing if a program hides it.
    Pointer { shape: Option<pointer::Shape> },
    /// The guest's programs may be others than before. Another list has another fingerprint.
    Apps { fingerprint: String },
    #[serde(other)]
    Unknown,
}

/// Something on a clipboard. Its content only travels when somebody pastes it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Offer {
    /// Counts up. Whoever offered it forgets the ones before.
    pub offer: u64,
    /// None means that there is nothing any more.
    pub kinds: Vec<Kind>,
    /// With [`Kind::Files`], how many files and folders were copied, not counting what is in them.
    #[serde(default)]
    pub files: u32,
}

/// What one connection carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Piece {
    pub offer: u64,
    pub kind: Kind,
    /// Without it, [`Kind::Files`] means the list of [`content::Entry`]s as JSON. With it, what is
    /// in the file at this place of the list.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<u32>,
}

/// The kinds of content, in the forms in which they travel. Each side converts from and to what
/// its system uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// UTF-8, with `\n` between lines.
    Text,
    /// UTF-8 as well: a fragment of a page.
    Html,
    Rtf,
    Png,
    /// See [`Piece::file`].
    Files,
    #[serde(other)]
    Unknown,
}

impl Kind {
    /// More than that is a mistake, or an attack.
    pub fn most_bytes(self) -> u64 {
        const MIB: u64 = 1 << 20;
        match self {
            Self::Text | Self::Html | Self::Rtf => 64 * MIB,
            Self::Png => 512 * MIB,
            // Only the list.
            Self::Files => 64 * MIB,
            Self::Unknown => 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn newer_messages_do_not_break_older_programs() {
        let offer = json!({
            "message": "clipboard", "offer": 7, "kinds": ["text", "hologram"], "from": "Notepad"
        });
        let expected = Offer {
            offer: 7,
            kinds: vec![Kind::Text, Kind::Unknown],
            files: 0,
        };
        assert_eq!(
            serde_json::from_value::<ToHost>(offer).unwrap(),
            ToHost::Clipboard(expected)
        );
        let news = json!({"message": "weather", "list": []});
        assert_eq!(
            serde_json::from_value::<ToGuest>(news).unwrap(),
            ToGuest::Unknown
        );
        let hello = json!({
            "protocol": 1, "secret": "s", "build": "b", "wants": {"wants": "dance", "with": 2}
        });
        let hello: Hello = serde_json::from_value(hello).unwrap();
        assert_eq!(hello.wants, Wants::Unknown);
    }

    /// The agent for Windows is not written in Rust, so this is what it relies on.
    #[test]
    fn messages_have_a_stable_shape() {
        let piece = Piece {
            offer: 7,
            kind: Kind::Files,
            file: Some(3),
        };
        assert_eq!(
            serde_json::to_value(Wants::Get(piece)).unwrap(),
            json!({"wants": "get", "offer": 7, "kind": "files", "file": 3})
        );
        let piece = Piece {
            kind: Kind::Text,
            file: None,
            ..piece
        };
        assert_eq!(
            serde_json::to_value(ToGuest::Send { ticket: 1, piece }).unwrap(),
            json!({"message": "send", "ticket": 1, "offer": 7, "kind": "text"})
        );
        let launch = run::Launch {
            program: "where".into(),
            arguments: vec!["cmd".into()],
            folder: None,
        };
        assert_eq!(
            serde_json::to_value(ToGuest::Run { ticket: 2, launch }).unwrap(),
            json!({"message": "run", "ticket": 2, "program": "where", "arguments": ["cmd"]})
        );
        let welcome = Welcome::Welcome {
            protocol: 1,
            build: None,
        };
        assert_eq!(
            serde_json::to_value(welcome).unwrap(),
            json!({"answer": "welcome", "protocol": 1, "build": null})
        );
    }
}
