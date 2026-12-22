use crate::{Disk, MigrationError, VmConfig, migrate};
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// The folder that holds everything belonging to one VM.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bundle(PathBuf);

#[derive(Debug, thiserror::Error)]
pub enum BundleError {
    #[error("cannot read {path}: {source}")]
    Read { path: PathBuf, source: io::Error },
    #[error("cannot write {path}: {source}")]
    Write { path: PathBuf, source: io::Error },
    #[error("{path}: {source}")]
    Settings {
        path: PathBuf,
        source: MigrationError,
    },
    #[error("{path}: {source}")]
    Invalid {
        path: PathBuf,
        source: crate::ConfigError,
    },
}

impl Bundle {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self(path.into())
    }

    pub fn path(&self) -> &Path {
        &self.0
    }

    pub fn config_file(&self) -> PathBuf {
        self.0.join("config.json")
    }

    pub fn disk(&self, disk: &Disk) -> PathBuf {
        self.0.join(&disk.file)
    }

    /// Held by the engine for as long as the VM exists, so two engines cannot share a disk.
    pub fn lock_file(&self) -> PathBuf {
        self.0.join("lock")
    }

    pub fn efi_variables(&self) -> PathBuf {
        self.0.join("efi-variables.bin")
    }

    /// The settings that the UEFI firmware of our own engine keeps, such as what to start first.
    pub fn uefi_variables(&self) -> PathBuf {
        self.0.join("variables.fd")
    }

    /// The contents of the TPM. Windows encrypts the disk with a key from it.
    pub fn tpm(&self) -> PathBuf {
        self.0.join("tpm")
    }

    /// What the guest signs in with to open the Mac's files.
    pub fn mac_files_password(&self) -> PathBuf {
        self.0.join("mac-files-password")
    }

    /// What the agent in the guest has to know.
    pub fn agent_secret(&self) -> PathBuf {
        self.0.join("agent-secret")
    }

    /// Files that were copied in the guest, while somebody pastes them.
    pub fn clipboard(&self) -> PathBuf {
        self.0.join("clipboard")
    }

    /// What the Mac knows about the guest's programs, with their icons.
    pub fn apps(&self) -> PathBuf {
        self.0.join("apps")
    }

    pub fn app_list(&self) -> PathBuf {
        self.apps().join("list.json")
    }

    /// A disc with drivers for the guest, made anew at each start.
    pub fn tools(&self) -> PathBuf {
        self.0.join("tools.iso")
    }

    pub fn machine_identifier(&self) -> PathBuf {
        self.0.join("machine-id.bin")
    }

    pub fn mac_hardware_model(&self) -> PathBuf {
        self.0.join("mac-hardware-model.bin")
    }

    pub fn mac_auxiliary_storage(&self) -> PathBuf {
        self.0.join("mac-aux.img")
    }

    pub(crate) fn macos_installed_marker(&self) -> PathBuf {
        self.0.join("macos-installed")
    }

    /// Saved states, each in a folder of its own.
    pub fn snapshots(&self) -> PathBuf {
        self.0.join("snapshots")
    }

    /// Everything the guest has written to its serial console since it last started.
    pub fn console_log(&self) -> PathBuf {
        self.0.join("console.log")
    }

    /// Messages from the engine process itself.
    pub fn engine_log(&self) -> PathBuf {
        self.0.join("engine.log")
    }

    pub fn is_macos_installed(&self) -> bool {
        self.macos_installed_marker().exists()
    }

    pub fn set_macos_installed(&self, installed: bool) -> Result<(), BundleError> {
        let path = self.macos_installed_marker();
        let result = if installed {
            File::create(&path).and_then(|file| file.sync_all())
        } else {
            match fs::remove_file(&path) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
                other => other,
            }
        };
        result.map_err(|source| BundleError::Write { path, source })
    }

    /// Reads the settings, upgrading them if an older build wrote them.
    pub fn load(&self) -> Result<VmConfig, BundleError> {
        let path = self.config_file();
        let json = match fs::read(&path) {
            Ok(json) => json,
            Err(source) => return Err(BundleError::Read { path, source }),
        };
        let config = match migrate::parse(&json) {
            Ok(config) => config,
            Err(source) => return Err(BundleError::Settings { path, source }),
        };
        match config.validate() {
            Ok(()) => Ok(config),
            Err(source) => Err(BundleError::Invalid { path, source }),
        }
    }

    /// Replaces the settings in one step, so a crash leaves either the old or the new file.
    pub fn save(&self, config: &VmConfig) -> Result<(), BundleError> {
        let path = self.config_file();
        if let Err(source) = config.validate() {
            return Err(BundleError::Invalid { path, source });
        }
        let temporary = self.0.join("config.json.new");
        write_synced(&temporary, config)
            .and_then(|()| fs::rename(&temporary, &path))
            .map_err(|source| BundleError::Write { path, source })
    }
}

fn write_synced(path: &Path, config: &VmConfig) -> io::Result<()> {
    let mut file = File::create(path)?;
    serde_json::to_writer_pretty(&mut file, config)?;
    file.write_all(b"\n")?;
    file.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::sample;

    #[test]
    fn saves_and_loads() {
        let dir = tempfile::tempdir().unwrap();
        let bundle = Bundle::new(dir.path());
        let mut config = sample();
        bundle.save(&config).unwrap();
        assert_eq!(bundle.load().unwrap(), config);

        config.cpus = 2;
        bundle.save(&config).unwrap();
        assert_eq!(bundle.load().unwrap().cpus, 2);
        assert!(!dir.path().join("config.json.new").exists());
    }

    #[test]
    fn refuses_to_save_invalid_settings() {
        let dir = tempfile::tempdir().unwrap();
        let bundle = Bundle::new(dir.path());
        bundle.save(&sample()).unwrap();
        let mut broken = sample();
        broken.cpus = 0;
        assert!(matches!(
            bundle.save(&broken),
            Err(BundleError::Invalid { .. })
        ));
        assert_eq!(bundle.load().unwrap(), sample());
    }

    #[test]
    fn load_validates_hand_edited_settings() {
        let dir = tempfile::tempdir().unwrap();
        let bundle = Bundle::new(dir.path());
        let mut json = serde_json::to_value(sample()).unwrap();
        json["disks"][0]["file"] = "../../secrets".into();
        fs::write(bundle.config_file(), json.to_string()).unwrap();
        assert!(matches!(bundle.load(), Err(BundleError::Invalid { .. })));
    }

    #[test]
    fn remembers_that_macos_is_installed() {
        let dir = tempfile::tempdir().unwrap();
        let bundle = Bundle::new(dir.path());
        assert!(!bundle.is_macos_installed());
        bundle.set_macos_installed(true).unwrap();
        assert!(bundle.is_macos_installed());
        bundle.set_macos_installed(false).unwrap();
        bundle.set_macos_installed(false).unwrap();
        assert!(!bundle.is_macos_installed());
    }
}
