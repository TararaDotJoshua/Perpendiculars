//! The programs of a guest, as the Mac remembers them while the VM is off.

use crate::Bundle;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io;

/// In the file `list.json` of the folder [`Bundle::apps`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppList {
    /// The guest's name for exactly this list.
    pub fingerprint: String,
    /// In the order of their names.
    pub apps: Vec<App>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct App {
    /// How the guest calls it. Nothing else is needed to start it.
    pub id: String,
    pub name: String,
    /// The name of a PNG file in the same folder.
    pub icon: Option<String>,
}

impl AppList {
    /// Nothing if the guest never said what it has.
    pub fn load(bundle: &Bundle) -> io::Result<Option<Self>> {
        match fs::read(bundle.app_list()) {
            Ok(json) => Ok(Some(serde_json::from_slice(&json)?)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Finds a program by its ID or its name, or by a part of the name if only one has it. Otherwise
    /// returns the names of those that it could be.
    pub fn find(&self, what: &str) -> Result<&App, Vec<&str>> {
        if let Some(app) = self.apps.iter().find(|app| app.id == what) {
            return Ok(app);
        }
        let what = what.to_lowercase();
        let named = |is_it: &dyn Fn(&str) -> bool| -> Vec<&App> {
            let apps = self.apps.iter();
            apps.filter(|app| is_it(&app.name.to_lowercase())).collect()
        };
        let mut found = Vec::new();
        for is_it in [
            &|name: &str| name == what,
            &|name: &str| name.starts_with(&what),
            &|name: &str| name.contains(&what),
        ] as [&dyn Fn(&str) -> bool; 3]
        {
            found = named(is_it);
            match found[..] {
                [] => {}
                [app] => return Ok(app),
                _ => break,
            }
        }
        Err(found.iter().map(|app| app.name.as_str()).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_programs_as_people_call_them() {
        let app = |id: &str, name: &str| App {
            id: id.into(),
            name: name.into(),
            icon: None,
        };
        let list = AppList {
            fingerprint: String::new(),
            apps: vec![
                app("1", "Notepad"),
                app("2", "Paint"),
                app("3", "Paint 3D"),
                app("4", "Sticky Notes"),
            ],
        };
        let find = |what| list.find(what).map(|app| app.id.as_str());
        assert_eq!(find("4"), Ok("4"));
        assert_eq!(find("paint"), Ok("2"));
        assert_eq!(find("3d"), Ok("3"));
        assert_eq!(find("notes"), Ok("4"));
        // The start of a name counts more than its middle.
        assert_eq!(find("note"), Ok("1"));
        assert_eq!(find("pai"), Err(vec!["Paint", "Paint 3D"]));
        assert_eq!(find("solver"), Err(vec![]));
    }
}
