use std::env;
use std::io;
use std::path::{Path, PathBuf};
use uuid::Uuid;

/// Where Perpendiculars keeps its files. Set `PERP_HOME` to use another folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Paths {
    root: PathBuf,
    /// Only for the usual folder.
    home: Option<PathBuf>,
}

impl Paths {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            home: None,
        }
    }

    pub fn from_env() -> io::Result<Self> {
        if let Some(root) = env::var_os("PERP_HOME").filter(|v| !v.is_empty()) {
            return Ok(Self::new(std::path::absolute(root)?));
        }
        let home = env::home_dir()
            .ok_or_else(|| io::Error::other("cannot find your home folder; set PERP_HOME"))?;
        Ok(Self {
            root: home.join("Library/Application Support/Perpendiculars"),
            home: Some(home),
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Whether this is the usual folder, and not one of `PERP_HOME`.
    pub fn is_usual(&self) -> bool {
        self.home.is_some()
    }

    /// The apps that open the guests' programs.
    pub fn launchers(&self) -> PathBuf {
        match &self.home {
            Some(home) => home.join("Applications/Perpendiculars"),
            None => self.root.join("Applications"),
        }
    }

    pub fn vms(&self) -> PathBuf {
        self.root.join("vms")
    }

    pub fn daemon_lock(&self) -> PathBuf {
        self.root.join("perpd.lock")
    }

    pub fn daemon_log(&self) -> PathBuf {
        self.root.join("perpd.log")
    }

    pub fn sockets(&self) -> PathBuf {
        self.root.join("run")
    }

    pub fn daemon_socket(&self) -> PathBuf {
        self.sockets().join("perpd.sock")
    }

    pub fn engine_socket(&self, vm: Uuid) -> PathBuf {
        self.sockets().join(format!("{}.vm", short(vm)))
    }

    pub fn console_socket(&self, vm: Uuid) -> PathBuf {
        self.sockets().join(format!("{}.con", short(vm)))
    }
}

/// macOS limits a socket's path to 103 bytes, so the whole ID would not fit.
fn short(vm: Uuid) -> String {
    let mut id = vm.simple().to_string();
    id.truncate(12);
    id
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn socket_paths_fit_for_a_long_user_name() {
        let home = format!("/Users/{}", "x".repeat(30));
        let paths = Paths::new(format!("{home}/Library/Application Support/Perpendiculars"));
        for path in [
            paths.daemon_socket(),
            paths.engine_socket(Uuid::nil()),
            paths.console_socket(Uuid::nil()),
        ] {
            assert!(path.as_os_str().len() <= 103, "{path:?}");
        }
    }
}
