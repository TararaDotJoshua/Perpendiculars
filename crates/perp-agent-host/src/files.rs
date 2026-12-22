//! Copied files, on their way in both directions.

use crate::clipboard::Contents;
use perp_agent_proto::content::Entry;
use perp_agent_proto::{Kind, Piece};
use std::ffi::OsStr;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

const MOST_ENTRIES: usize = 100_000;

/// What the user has copied on the host.
pub struct Copied {
    pub offer: u64,
    entries: Vec<(PathBuf, Entry)>,
}

impl Copied {
    pub fn new(offer: u64, paths: &[PathBuf]) -> Self {
        let mut entries = Vec::new();
        for path in paths {
            // What the user chose may be a link, but links further down could lead anywhere.
            if let Ok(path) = path.canonicalize() {
                add(&path, &mut Vec::new(), &mut entries);
            }
        }
        Self { offer, entries }
    }

    /// The list for the guest, as JSON.
    pub fn list(&self) -> Vec<u8> {
        let entries: Vec<_> = self.entries.iter().map(|(_, entry)| entry).collect();
        serde_json::to_vec(&entries).expect("text and numbers always serialize")
    }

    pub fn open(&self, place: u32) -> Option<Contents> {
        let (path, entry) = self.entries.get(place as usize)?;
        let size = entry.size?;
        // It may have grown, but the guest expects no more than what the list says.
        Some(Box::new(File::open(path).ok()?.take(size)))
    }
}

/// Adds a file, or a folder with everything in it.
fn add(path: &Path, parents: &mut Vec<String>, entries: &mut Vec<(PathBuf, Entry)>) {
    let Ok(metadata) = path.symlink_metadata() else {
        return;
    };
    if entries.len() >= MOST_ENTRIES || !(metadata.is_file() || metadata.is_dir()) {
        return;
    }
    parents.push(path.file_name().map_or("Mac".into(), harmless));
    let entry = Entry {
        path: parents.clone(),
        size: metadata.is_file().then_some(metadata.len()),
    };
    if entry.is_harmless() {
        entries.push((path.into(), entry));
        if metadata.is_dir()
            && let Ok(children) = fs::read_dir(path)
        {
            let mut children: Vec<_> = children.flatten().map(|child| child.path()).collect();
            children.sort();
            for child in children {
                add(&child, parents, entries);
            }
        }
    }
    parents.pop();
}

/// A name that Windows can have, too.
fn harmless(name: &OsStr) -> String {
    let name = name.to_string_lossy();
    let name = name.trim_end_matches(['.', ' ']);
    name.chars()
        .map(|c| {
            if c.is_control() || r#"/\:*?"<>|"#.contains(c) {
                '_'
            } else {
                c
            }
        })
        .collect()
}

type Get<'a> = &'a dyn Fn(Piece) -> io::Result<Contents>;

/// Gets all files that the guest has offered into a new folder in `folder`, and says where the
/// ones are that were copied, without those in folders. What was there before is gone then.
pub fn stage(folder: &Path, offer: u64, fetch: Get) -> io::Result<Vec<PathBuf>> {
    match fs::remove_dir_all(folder) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    let mut private = DirBuilder::new();
    private.mode(0o700).recursive(true);
    private.create(folder)?;
    let get = |file| {
        let kind = Kind::Files;
        fetch(Piece { offer, kind, file })
    };
    let list: Vec<Entry> = serde_json::from_reader(io::BufReader::new(get(None)?))?;
    if list.len() > MOST_ENTRIES || !list.iter().all(Entry::is_harmless) {
        return Err(io::Error::other(
            "the guest sent an impossible list of files",
        ));
    }
    let mut copied = Vec::new();
    for (place, entry) in (0..).zip(&list) {
        let mut path = folder.to_owned();
        path.extend(&entry.path);
        match entry.size {
            None => private.recursive(false).create(&path)?,
            Some(size) => {
                // Never over something, and never through a link: the folder has only what this
                // has put there.
                let mut file = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(&path)?;
                let got = io::copy(&mut get(Some(place))?.take(size), &mut file)?;
                if got != size {
                    return Err(io::Error::other("a file of the guest ended too early"));
                }
            }
        }
        if entry.path.len() == 1 {
            copied.push(path);
        }
    }
    Ok(copied)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path, content: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    #[test]
    fn files_and_folders_arrive_as_they_were() {
        let folder = tempfile::tempdir().unwrap();
        let from = folder.path().join("from");
        write(&from.join("Work/a.txt"), "first");
        write(&from.join("Work/deep/er/b.txt"), "second");
        write(&from.join("Work/empty"), "");
        write(&from.join("alone.txt"), "third");
        std::os::unix::fs::symlink("/", from.join("Work/everything")).unwrap();
        let copied = Copied::new(3, &[from.join("Work"), from.join("alone.txt")]);
        let fetch = |piece: Piece| -> io::Result<Contents> {
            assert_eq!((piece.offer, piece.kind), (3, Kind::Files));
            Ok(match piece.file {
                None => Box::new(io::Cursor::new(copied.list())),
                Some(place) => copied.open(place).unwrap(),
            })
        };
        let to = folder.path().join("to");
        write(&to.join("old"), "from before");
        let paths = stage(&to, 3, &fetch).unwrap();
        assert_eq!(paths, [to.join("Work"), to.join("alone.txt")]);
        let read = |name: &str| fs::read_to_string(to.join(name)).unwrap();
        assert_eq!(read("Work/a.txt"), "first");
        assert_eq!(read("Work/deep/er/b.txt"), "second");
        assert_eq!(read("Work/empty"), "");
        assert_eq!(read("alone.txt"), "third");
        assert_eq!(fs::read_dir(to.join("Work")).unwrap().count(), 3);
        assert!(!to.join("old").exists());
    }

    #[test]
    fn a_guest_cannot_write_elsewhere() {
        let folder = tempfile::tempdir().unwrap();
        let to = folder.path().join("to");
        let gets = |list: &'static str| {
            let fetch = move |piece: Piece| -> io::Result<Contents> {
                Ok(match piece.file {
                    None => Box::new(list.as_bytes()),
                    Some(_) => Box::new(&b"12345"[..]),
                })
            };
            stage(&to, 1, &fetch)
        };
        assert!(gets(r#"[{"path": ["a"], "size": 5}]"#).is_ok());
        for bad in [
            r#"[{"path": ["..", "a"], "size": 5}]"#,
            r#"[{"path": ["/etc/a"], "size": 5}]"#,
            r#"[{"path": [], "size": 5}]"#,
            // Too short, twice the same, and in a folder that is not there.
            r#"[{"path": ["a"], "size": 6}]"#,
            r#"[{"path": ["a"], "size": 5}, {"path": ["a"], "size": 5}]"#,
            r#"[{"path": ["b", "a"], "size": 5}]"#,
        ] {
            assert!(gets(bad).is_err(), "{bad}");
        }
        assert_eq!(fs::read_dir(folder.path()).unwrap().count(), 1);
    }

    #[test]
    fn names_become_possible_in_windows() {
        for (name, expected) in [("a:b?.txt", "a_b_.txt"), ("end. ", "end"), ("ä b", "ä b")] {
            assert_eq!(harmless(OsStr::new(name)), expected);
        }
    }
}
