//! The guest's programs.

use perp_agent_proto::apps::{self, MOST_APPS};
use std::io;

/// A program that the user of the guest can start. All of it is up to the guest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct App {
    pub id: String,
    pub name: String,
    /// Meant to be a PNG file.
    pub icon: Option<Vec<u8>>,
}

/// Takes apart what the agent brought.
pub(crate) fn parse(content: &[u8]) -> io::Result<Vec<App>> {
    let nonsense = || io::Error::new(io::ErrorKind::InvalidData, "the agent sends nonsense");
    let (length, rest) = content.split_first_chunk().ok_or_else(nonsense)?;
    let length = u32::from_le_bytes(*length) as usize;
    let (list, mut icons) = rest.split_at_checked(length).ok_or_else(nonsense)?;
    let list: Vec<apps::App> = serde_json::from_slice(list)?;
    let mut all = Vec::new();
    for app in list.into_iter().take(MOST_APPS) {
        let (icon, rest) = icons
            .split_at_checked(app.icon as usize)
            .ok_or_else(nonsense)?;
        icons = rest;
        all.push(App {
            id: app.id,
            name: app.name,
            icon: (!icon.is_empty()).then(|| icon.to_vec()),
        });
    }
    Ok(all)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn icons_belong_to_their_programs() {
        let list = br#"[{"id":"a","name":"A","icon":2},{"id":"b","name":"B"},{"id":"c","name":"C","icon":1}]"#;
        let mut content = (list.len() as u32).to_le_bytes().to_vec();
        content.extend(list);
        content.extend(b"xyz");
        let icons: Vec<_> = parse(&content)
            .unwrap()
            .into_iter()
            .map(|app| app.icon)
            .collect();
        assert_eq!(icons, [Some(b"xy".to_vec()), None, Some(b"z".to_vec())]);
        for end in [0, 3, 4, 20, content.len() - 1] {
            assert!(parse(&content[..end]).is_err(), "{end}");
        }
    }
}
