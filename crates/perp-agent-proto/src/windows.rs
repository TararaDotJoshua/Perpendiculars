//! The guest's windows, for showing them among those of the host.

use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;

/// More than any guest has. The host ignores the rest.
pub const MOST_WINDOWS: usize = 1000;

/// A window that the user of the guest can see, or has minimized.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Window {
    pub id: u64,
    /// The window that this one stays in front of, such as a dialog's. 0 if there is none.
    pub owner: u64,
    pub title: String,
    /// What its program calls this kind of window.
    pub class: String,
    /// The path of its program. Empty if the guest keeps it to itself.
    pub program: String,
    /// What can be seen of it, without shadows.
    pub area: Area,
    /// How far it goes on beyond that, invisibly, on the left, at the top, on the right and at the
    /// bottom. The pointer resizes it there.
    pub edges: [i32; 4],
    /// How thick the line around it is, inside of `area`. Something of what is behind the window can
    /// be seen through it.
    pub border: i32,
    pub minimized: bool,
    pub maximized: bool,
    /// Whether it gets what is typed.
    pub active: bool,
    /// The user has taken hold of it, and it follows the pointer without changing its size.
    pub moving: bool,
    /// A menu, a tooltip or the like, which comes and goes with another window.
    pub popup: bool,
    /// The pointer goes to what is behind it.
    pub through: bool,
}

/// For lists that people read.
impl fmt::Display for Window {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Area {
            left,
            top,
            width,
            height,
        } = self.area;
        write!(f, "{}: {width}x{height} at {left} {top}", self.id)?;
        let is = [
            (self.active, "active"),
            (self.moving, "moving"),
            (self.minimized, "minimized"),
            (self.maximized, "maximized"),
            (self.popup, "popup"),
            (self.through, "not for the pointer"),
        ];
        for (_, name) in is.iter().filter(|(is_so, _)| *is_so) {
            write!(f, ", {name}")?;
        }
        if self.owner != 0 {
            write!(f, ", of {}", self.owner)?;
        }
        let program = self.program.rsplit('\\').next().unwrap_or_default();
        write!(f, ", {program} {}: {:?}", self.class, self.title)
    }
}

/// In the pixels of the guest's picture. Travels as `[left, top, width, height]`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "[i32; 4]", into = "[i32; 4]")]
pub struct Area {
    pub left: i32,
    pub top: i32,
    pub width: i32,
    pub height: i32,
}

impl From<[i32; 4]> for Area {
    fn from([left, top, width, height]: [i32; 4]) -> Self {
        Self {
            left,
            top,
            width,
            height,
        }
    }
}

impl From<Area> for [i32; 4] {
    fn from(area: Area) -> Self {
        [area.left, area.top, area.width, area.height]
    }
}

/// What the host can ask of a window. Its program may refuse.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "do", rename_all = "snake_case")]
pub enum Order {
    /// To the front, and to the keyboard.
    Activate,
    /// As with the button in its corner, so the program can ask whether to save.
    Close,
    Minimize,
    Maximize,
    /// Neither minimized nor maximized.
    Restore,
    Place {
        area: Area,
    },
    #[serde(other)]
    Unknown,
}

/// Reads the name of an order, with `LEFT TOP WIDTH HEIGHT` after `place`.
impl FromStr for Order {
    type Err = &'static str;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        Ok(match text {
            "activate" => Self::Activate,
            "close" => Self::Close,
            "minimize" => Self::Minimize,
            "maximize" => Self::Maximize,
            "restore" => Self::Restore,
            _ => {
                let numbers = text.strip_prefix("place ").ok_or("unknown order")?;
                let numbers: Result<Vec<i32>, _> = numbers.split(' ').map(str::parse).collect();
                let numbers = numbers.ok().and_then(|numbers| numbers.try_into().ok());
                let area: [i32; 4] = numbers.ok_or("expected four numbers")?;
                Self::Place { area: area.into() }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ToGuest, ToHost};
    use serde_json::json;

    /// The agent for Windows is not written in Rust, so this is what it relies on.
    #[test]
    fn messages_have_a_stable_shape() {
        let area = Area::from([-8, 0, 640, 480]);
        assert_eq!(
            serde_json::to_value(ToGuest::Watch {
                windows: true,
                room: Some(area),
            })
            .unwrap(),
            json!({"message": "watch", "windows": true, "room": [-8, 0, 640, 480]})
        );
        let stop = ToGuest::Watch {
            windows: false,
            room: None,
        };
        assert_eq!(
            serde_json::to_value(stop).unwrap(),
            json!({"message": "watch", "windows": false})
        );
        assert_eq!(
            serde_json::to_value(ToGuest::Hurry).unwrap(),
            json!({"message": "hurry"})
        );
        let order = Order::Place { area };
        assert_eq!(
            serde_json::to_value(ToGuest::Window { id: 7, order }).unwrap(),
            json!({"message": "window", "id": 7, "do": "place", "area": [-8, 0, 640, 480]})
        );
        let order = Order::Activate;
        assert_eq!(
            serde_json::to_value(ToGuest::Window { id: 7, order }).unwrap(),
            json!({"message": "window", "id": 7, "do": "activate"})
        );
        let news = json!({"message": "windows", "windows": [
            {"id": 7, "title": "Notes", "area": [-8, 0, 640, 480], "active": true, "colour": "red"},
            {"id": 9},
        ]});
        let first = Window {
            id: 7,
            title: "Notes".into(),
            area,
            active: true,
            ..Window::default()
        };
        let second = Window {
            id: 9,
            ..Window::default()
        };
        assert_eq!(
            serde_json::from_value::<ToHost>(news).unwrap(),
            ToHost::Windows {
                windows: vec![first, second],
                covered: false
            }
        );
    }

    #[test]
    fn people_can_read_and_write_them() {
        let window = Window {
            id: 7,
            owner: 5,
            title: "Save as".into(),
            class: "#32770".into(),
            program: r"C:\Windows\notepad.exe".into(),
            area: [-8, 0, 640, 480].into(),
            active: true,
            ..Window::default()
        };
        let expected = r#"7: 640x480 at -8 0, active, of 5, notepad.exe #32770: "Save as""#;
        assert_eq!(window.to_string(), expected);
        let area = window.area;
        assert_eq!("close".parse(), Ok(Order::Close));
        assert_eq!("place -8 0 640 480".parse(), Ok(Order::Place { area }));
        assert!("place 1 2 3".parse::<Order>().is_err());
        assert!("explode".parse::<Order>().is_err());
    }
}
