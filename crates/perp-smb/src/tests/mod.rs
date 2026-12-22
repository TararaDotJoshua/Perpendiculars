//! The whole server, used by a small client of our own.

mod client;
pub mod example;
mod files;
mod hostile;
mod leases;
mod login;

use crate::Access;
use client::Client;
use std::fs;
use std::os::unix::fs::{MetadataExt, symlink};
use std::path::Path;
use std::sync::Arc;
use tempfile::TempDir;

/// A folder with a bit of everything, and a file next to it that nobody may reach.
struct Folder {
    all: TempDir,
}

impl Folder {
    fn new() -> Self {
        let all = tempfile::tempdir().unwrap();
        fs::write(all.path().join("secret"), "secret").unwrap();
        fs::create_dir(all.path().join("outside")).unwrap();
        fs::write(all.path().join("outside/secret"), "secret").unwrap();
        let share = all.path().join("share");
        fs::create_dir(&share).unwrap();
        fs::write(share.join("file.txt"), "content").unwrap();
        fs::create_dir(share.join("folder")).unwrap();
        fs::write(share.join("folder/inner.txt"), "inner").unwrap();
        fs::create_dir(share.join("empty")).unwrap();
        symlink("folder/inner.txt", share.join("good link")).unwrap();
        symlink("folder", share.join("folder link")).unwrap();
        symlink("../secret", share.join("bad link")).unwrap();
        symlink("../outside", share.join("bad folder link")).unwrap();
        symlink(all.path().join("secret"), share.join("absolute link")).unwrap();
        symlink("nowhere", share.join("dead link")).unwrap();
        symlink("loop", share.join("loop")).unwrap();
        Self { all }
    }

    fn share(&self) -> std::path::PathBuf {
        self.all.path().join("share")
    }

    fn connect(&self, access: Access) -> Client {
        Client::new(&client::server(&self.share(), access))
    }

    /// Everything about all files, to see whether something changed.
    fn snapshot(&self) -> Vec<String> {
        fn visit(path: &Path, found: &mut Vec<String>) {
            let data = fs::symlink_metadata(path).unwrap();
            let content = if data.is_file() {
                fs::read(path).unwrap()
            } else {
                Vec::new()
            };
            found.push(format!(
                "{path:?} {} {:o} {} {:?} {:?} {:?} {content:?}",
                data.ino(),
                data.mode(),
                data.len(),
                data.modified().unwrap(),
                data.created().unwrap(),
                (data.ctime(), data.ctime_nsec()),
            ));
            if data.is_dir() {
                let mut names: Vec<_> = fs::read_dir(path)
                    .unwrap()
                    .map(|entry| entry.unwrap().path())
                    .collect();
                names.sort();
                names.iter().for_each(|path| visit(path, found));
            }
        }
        let mut found = Vec::new();
        visit(self.all.path(), &mut found);
        found
    }
}

#[test]
fn servers_need_good_settings() {
    let folder = Folder::new();
    let try_with = |change: fn(&mut crate::Settings)| {
        let mut settings = crate::Settings {
            share: "Mac".into(),
            root: folder.share(),
            access: Access::Full,
            user: "u".into(),
            password: "p".into(),
        };
        change(&mut settings);
        crate::Server::new(settings).map(|_| ())
    };
    try_with(|_| {}).unwrap();
    try_with(|settings| settings.share.clear()).unwrap_err();
    try_with(|settings| settings.share = "a\\b".into()).unwrap_err();
    try_with(|settings| settings.share = "ipc$".into()).unwrap_err();
    try_with(|settings| settings.user.clear()).unwrap_err();
    try_with(|settings| settings.password.clear()).unwrap_err();
    try_with(|settings| settings.root.push("file.txt")).unwrap_err();
    try_with(|settings| settings.root.push("missing")).unwrap_err();
}

#[test]
fn servers_can_be_shared_by_threads() {
    fn check<T: Send + Sync>(_: Arc<T>) {}
    check(client::server(&Folder::new().share(), Access::Full));
}
