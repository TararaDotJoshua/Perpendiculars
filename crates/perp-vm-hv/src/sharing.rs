//! The Mac's files, as a network drive that only this guest can reach.

use perp_config::MacFiles;
use perp_smb::{Access, Server, Settings};
use std::fs::{self, File};
use std::io::{self, ErrorKind, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

/// Where every guest looks for network drives.
pub const PORT: u16 = 445;
pub const SHARE: &str = "Mac";
pub const USER: &str = "mac";

/// Turned on and off, and changed, while the guest runs.
pub struct Sharing {
    root: PathBuf,
    password: String,
    server: Mutex<(MacFiles, Option<Arc<Server>>)>,
}

impl Sharing {
    pub fn new(root: PathBuf, password: String) -> Self {
        Self {
            root,
            password,
            server: Mutex::new((MacFiles::Off, None)),
        }
    }

    pub fn set(&self, files: MacFiles) -> io::Result<()> {
        let mut current = self.lock();
        if current.0 == files {
            return Ok(());
        }
        // Whatever the guest has open belongs to the old access.
        if let Some(server) = current.1.take() {
            server.close();
        }
        current.0 = MacFiles::Off;
        let access = match files {
            MacFiles::Off => return Ok(()),
            MacFiles::ReadOnly => Access::ReadOnly,
            MacFiles::Full => Access::Full,
        };
        let server = Server::new(Settings {
            share: SHARE.into(),
            root: self.root.clone(),
            access,
            user: USER.into(),
            password: self.password.clone(),
        })?;
        *current = (files, Some(Arc::new(server)));
        Ok(())
    }

    /// Where the guest finds this file of the Mac. A full path without links is expected.
    pub fn guest_path(&self, file: &Path) -> io::Result<String> {
        if self.lock().1.is_none() {
            let reason = "\"Mac files\" is off for this machine";
            return Err(io::Error::new(ErrorKind::PermissionDenied, reason));
        }
        let path = file
            .strip_prefix(&self.root)
            .ok()
            .and_then(perp_smb::guest_path);
        let path = path.ok_or_else(|| {
            let reason = format!("the guest cannot open {}", file.display());
            io::Error::new(ErrorKind::InvalidInput, reason)
        })?;
        Ok(format!("\\\\{}\\{SHARE}{path}", perp_net::GATEWAY))
    }

    /// Takes a connection of the guest. While sharing is off, it just ends.
    pub fn serve(&self, stream: UnixStream) {
        let Some(server) = self.lock().1.clone() else {
            return;
        };
        let worker = std::thread::Builder::new().name("files".into());
        let result = worker.spawn(move || {
            perp_hv::hurry();
            if let Err(error) = server.serve(stream) {
                eprintln!("a connection to the Mac's files failed: {error}");
            }
        });
        if let Err(error) = result {
            eprintln!("cannot serve the Mac's files: {error}");
        }
    }

    fn lock(&self) -> MutexGuard<'_, (MacFiles, Option<Arc<Server>>)> {
        self.server
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// The password in `path`, which is made up when there is none yet. Windows insists on having
/// one, even though nobody else can get to the server.
pub fn password(path: &Path) -> io::Result<String> {
    match fs::read_to_string(path) {
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        result => return result,
    }
    let mut random = [0; 24];
    File::open("/dev/urandom")?.read_exact(&mut random)?;
    // Letters and digits only, because it goes through a Windows script.
    const LETTERS: &[u8; 32] = b"abcdefghijkmnpqrstuvwxyz23456789";
    let password: String = random
        .iter()
        .map(|byte| char::from(LETTERS[usize::from(byte % 32)]))
        .collect();
    let mut file = File::options()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(password.as_bytes())?;
    Ok(password)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_password_stays() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("password");
        let first = password(&path).unwrap();
        assert_eq!(first.len(), 24);
        assert!(first.bytes().all(|byte| byte.is_ascii_alphanumeric()));
        assert_eq!(password(&path).unwrap(), first);
        assert_ne!(password(&folder.path().join("other")).unwrap(), first);
    }

    #[test]
    fn the_guest_gets_its_own_paths() {
        let folder = tempfile::tempdir().unwrap();
        let sharing = Sharing::new(folder.path().into(), "secret".into());
        let file = folder.path().join("a/b c.txt");
        let error = sharing.guest_path(&file).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::PermissionDenied);
        sharing.set(MacFiles::ReadOnly).unwrap();
        let path = sharing.guest_path(&file).unwrap();
        assert_eq!(path, r"\\10.77.0.1\Mac\a\b c.txt");
        assert!(sharing.guest_path(Path::new("/etc/hosts")).is_err());
    }

    #[test]
    fn turning_it_off_ends_connections() {
        let folder = tempfile::tempdir().unwrap();
        let sharing = Sharing::new(folder.path().into(), "secret".into());
        let ends = |sharing: &Sharing| {
            let (mut guest, server) = UnixStream::pair().unwrap();
            guest
                .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                .unwrap();
            sharing.serve(server);
            move || matches!(guest.read(&mut [0]), Ok(0))
        };
        assert!(ends(&sharing)());
        sharing.set(MacFiles::ReadOnly).unwrap();
        let mut has_ended = ends(&sharing);
        sharing.set(MacFiles::Off).unwrap();
        assert!(has_ended());
        assert!(ends(&sharing)());
    }
}
