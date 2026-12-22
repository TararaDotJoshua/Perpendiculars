//! Settings for one virtual machine.
//!
//! A VM lives in a directory (its [`Bundle`]) holding `config.json`, its disks and the
//! files its engine needs. Everything saved is versioned; see [`migrate`].

pub mod apps;
mod bundle;
mod mac;
mod migrate;
pub mod snapshots;

pub use bundle::{Bundle, BundleError};
pub use mac::{MacAddress, ParseMacError};
pub use migrate::{CURRENT_VERSION, MigrationError};

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use uuid::Uuid;

pub const MIB: u64 = 1024 * 1024;
pub const GIB: u64 = 1024 * MIB;

const MAX_NAME_CHARS: usize = 64;
const MAX_CPUS: u32 = 256;
const MIN_MEMORY_MIB: u64 = 256;
const MAX_MEMORY_MIB: u64 = 16 * 1024 * 1024;
const MIN_DISK_BYTES: u64 = 16 * MIB;
const MAX_DISK_BYTES: u64 = 64 * 1024 * GIB;
/// Disk sizes must be whole sectors. 4096 also covers 4K-native guests.
const DISK_ALIGNMENT: u64 = 4096;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VmConfig {
    pub version: u32,
    pub id: Uuid,
    pub name: String,
    pub guest: Guest,
    pub cpus: u32,
    pub memory_mib: u64,
    pub disks: Vec<Disk>,
    pub network: Network,
    pub display: Display,
    pub mac_files: MacFiles,
    pub clipboard: Clipboard,
    /// Whether the Mac plays what the guest plays. The guest has a sound card either way.
    pub sound: bool,
    /// Whether the Mac's left Command key is Control in the guest, for the same shortcuts on both.
    /// Otherwise it is the Windows key, like the right one.
    pub mac_shortcuts: bool,
    /// Whether each of the guest's programs has an app on the Mac that opens it.
    pub launchers: bool,
}

/// Whether the guest gets a network drive with everything that this user can open on the Mac.
/// Only Windows VMs have one so far.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MacFiles {
    #[default]
    Off,
    ReadOnly,
    Full,
}

/// Which way things that are copied may go between the Mac and the guest. It takes the agent.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Clipboard {
    #[default]
    Both,
    MacToGuest,
    GuestToMac,
    Off,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "os", rename_all = "snake_case", deny_unknown_fields)]
pub enum Guest {
    /// Boots through EFI, from the ISO if one is attached and otherwise from disk.
    Linux {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        iso: Option<PathBuf>,
    },
    /// Boots through UEFI, from the ISO if one is attached and otherwise from disk.
    Windows {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        iso: Option<PathBuf>,
    },
    /// Installed from an `.ipsw`. Whether that has happened is recorded by
    /// [`Bundle::is_macos_installed`], because the engine can finish while no daemon is running.
    Macos {},
}

impl Guest {
    /// The image in the DVD drive, if this kind of guest has one.
    pub fn iso_drive(&mut self) -> Option<&mut Option<PathBuf>> {
        match self {
            Self::Linux { iso } | Self::Windows { iso } => Some(iso),
            Self::Macos {} => None,
        }
    }

    pub fn iso(&self) -> Option<&Path> {
        match self {
            Self::Linux { iso } | Self::Windows { iso } => iso.as_deref(),
            Self::Macos {} => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Disk {
    /// A plain file name inside the bundle.
    pub file: String,
    pub size_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub enum Network {
    Nat {
        /// Kept in the settings so the guest gets the same address on every boot.
        mac: MacAddress,
    },
    None {},
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Display {
    /// In points: on a Retina screen each has several pixels.
    pub width: u32,
    pub height: u32,
    /// Whether the guest draws every pixel of a Retina screen. It takes a graphics driver, and
    /// in Windows a larger scale in its settings.
    pub retina: bool,
    /// Whether every window of the guest is one on the Mac, instead of all of them in one. It takes
    /// the agent.
    pub separate_windows: bool,
}

impl Default for Display {
    fn default() -> Self {
        Self {
            width: 1280,
            height: 800,
            retina: false,
            separate_windows: false,
        }
    }
}

/// What the host's virtualization framework accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostLimits {
    pub min_cpus: u32,
    pub max_cpus: u32,
    pub min_memory_mib: u64,
    pub max_memory_mib: u64,
}

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum ConfigError {
    #[error("the settings are version {0}, but this build writes version {CURRENT_VERSION}")]
    Version(u32),
    #[error("a VM name needs 1 to {MAX_NAME_CHARS} characters")]
    NameLength,
    #[error("a VM name cannot contain '/' or control characters")]
    NameCharacters,
    #[error("a VM name cannot begin or end with a space, or begin with '-' or '.'")]
    NameEdges,
    #[error("a VM name cannot be a UUID, because commands accept either")]
    NameIsUuid,
    #[error("{0} CPUs is outside the allowed range of {1} to {2}")]
    Cpus(u32, u32, u32),
    #[error("{0} MiB of memory is outside the allowed range of {1} to {2} MiB")]
    Memory(u64, u64, u64),
    #[error("a VM needs at least one disk")]
    NoDisks,
    #[error("disk file {0:?} must be a plain file name inside the VM's folder")]
    DiskFile(String),
    #[error("two disks use the same file {0:?}")]
    DuplicateDisk(String),
    #[error("disk {0:?} must be between 16 MiB and 64 TiB, in multiples of 4 KiB")]
    DiskSize(String),
    #[error("the ISO path {0:?} must be absolute")]
    IsoPath(PathBuf),
    #[error("a display of {0}x{1} is outside the allowed range of 640x480 to 7680x4320")]
    Display(u32, u32),
}

impl VmConfig {
    /// Checks everything that does not depend on the host.
    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.version != CURRENT_VERSION {
            return Err(ConfigError::Version(self.version));
        }
        validate_name(&self.name)?;
        check_cpus(self.cpus, 1, MAX_CPUS)?;
        check_memory(self.memory_mib, MIN_MEMORY_MIB, MAX_MEMORY_MIB)?;

        if self.disks.is_empty() {
            return Err(ConfigError::NoDisks);
        }
        for (index, disk) in self.disks.iter().enumerate() {
            disk.validate()?;
            if self.disks[..index].iter().any(|d| d.file == disk.file) {
                return Err(ConfigError::DuplicateDisk(disk.file.clone()));
            }
        }

        if let Some(iso) = self.guest.iso()
            && !iso.is_absolute()
        {
            return Err(ConfigError::IsoPath(iso.to_owned()));
        }

        let Display { width, height, .. } = self.display;
        if !(640..=7680).contains(&width) || !(480..=4320).contains(&height) {
            return Err(ConfigError::Display(width, height));
        }
        Ok(())
    }

    /// Checks the settings against what this Mac can run.
    pub fn validate_for_host(&self, host: &HostLimits) -> Result<(), ConfigError> {
        self.validate()?;
        check_cpus(self.cpus, host.min_cpus, host.max_cpus)?;
        check_memory(self.memory_mib, host.min_memory_mib, host.max_memory_mib)
    }
}

impl Disk {
    fn validate(&self) -> Result<(), ConfigError> {
        // The name is joined to the bundle path, so it must not be able to leave it.
        let plain = !self.file.is_empty()
            && !self.file.starts_with('.')
            && self
                .file
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'));
        if !plain {
            return Err(ConfigError::DiskFile(self.file.clone()));
        }
        if !(MIN_DISK_BYTES..=MAX_DISK_BYTES).contains(&self.size_bytes)
            || !self.size_bytes.is_multiple_of(DISK_ALIGNMENT)
        {
            return Err(ConfigError::DiskSize(self.file.clone()));
        }
        Ok(())
    }
}

pub fn validate_name(name: &str) -> Result<(), ConfigError> {
    if name.is_empty() || name.chars().count() > MAX_NAME_CHARS {
        return Err(ConfigError::NameLength);
    }
    if name.chars().any(|c| c == '/' || c.is_control()) {
        return Err(ConfigError::NameCharacters);
    }
    if name.trim() != name || name.starts_with(['-', '.']) {
        return Err(ConfigError::NameEdges);
    }
    if Uuid::try_parse(name).is_ok() {
        return Err(ConfigError::NameIsUuid);
    }
    Ok(())
}

fn check_cpus(cpus: u32, min: u32, max: u32) -> Result<(), ConfigError> {
    if (min..=max).contains(&cpus) {
        Ok(())
    } else {
        Err(ConfigError::Cpus(cpus, min, max))
    }
}

fn check_memory(mib: u64, min: u64, max: u64) -> Result<(), ConfigError> {
    if (min..=max).contains(&mib) {
        Ok(())
    } else {
        Err(ConfigError::Memory(mib, min, max))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn sample() -> VmConfig {
        VmConfig {
            version: CURRENT_VERSION,
            id: Uuid::from_u128(7),
            name: "Ubuntu 26".into(),
            guest: Guest::Linux { iso: None },
            cpus: 4,
            memory_mib: 4096,
            disks: vec![Disk {
                file: "disk0.img".into(),
                size_bytes: 64 * GIB,
            }],
            network: Network::Nat {
                mac: "02:00:00:12:34:56".parse().unwrap(),
            },
            display: Display::default(),
            mac_files: MacFiles::Off,
            clipboard: Clipboard::Both,
            sound: true,
            mac_shortcuts: true,
            launchers: false,
        }
    }

    fn rejects(change: impl FnOnce(&mut VmConfig)) -> ConfigError {
        let mut config = sample();
        change(&mut config);
        config.validate().unwrap_err()
    }

    #[test]
    fn accepts_a_normal_vm() {
        sample().validate().unwrap();
    }

    #[test]
    fn json_round_trips() {
        for guest in [
            Guest::Linux { iso: None },
            Guest::Linux {
                iso: Some("/isos/a.iso".into()),
            },
            Guest::Windows { iso: None },
            Guest::Macos {},
        ] {
            let config = VmConfig { guest, ..sample() };
            let json = serde_json::to_string(&config).unwrap();
            assert_eq!(serde_json::from_str::<VmConfig>(&json).unwrap(), config);
        }
    }

    #[test]
    fn rejects_unknown_fields() {
        let mut json = serde_json::to_value(sample()).unwrap();
        json["memroy_mib"] = 1.into();
        assert!(serde_json::from_value::<VmConfig>(json).is_err());
    }

    #[test]
    fn rejects_bad_names() {
        for (name, expected) in [
            ("", ConfigError::NameLength),
            (&"x".repeat(65), ConfigError::NameLength),
            ("a/b", ConfigError::NameCharacters),
            ("a\u{1b}[31m", ConfigError::NameCharacters),
            (" a", ConfigError::NameEdges),
            ("-rf", ConfigError::NameEdges),
            ("..", ConfigError::NameEdges),
            (
                "67e55044-10b1-426f-9247-bb680e5fe0c8",
                ConfigError::NameIsUuid,
            ),
        ] {
            assert_eq!(validate_name(name), Err(expected), "{name:?}");
        }
        validate_name("Développement 開発").unwrap();
    }

    #[test]
    fn disk_files_cannot_leave_the_bundle() {
        for file in [
            "",
            ".",
            "..",
            "../x",
            "/etc/passwd",
            "a/b",
            ".hidden",
            "a\0b",
        ] {
            assert_eq!(
                rejects(|c| c.disks[0].file = file.into()),
                ConfigError::DiskFile(file.into())
            );
        }
    }

    #[test]
    fn rejects_bad_disks() {
        assert_eq!(rejects(|c| c.disks.clear()), ConfigError::NoDisks);
        assert!(matches!(
            rejects(|c| c.disks[0].size_bytes = GIB + 1),
            ConfigError::DiskSize(_)
        ));
        assert!(matches!(
            rejects(|c| c.disks[0].size_bytes = 0),
            ConfigError::DiskSize(_)
        ));
        assert!(matches!(
            rejects(|c| c.disks.push(c.disks[0].clone())),
            ConfigError::DuplicateDisk(_)
        ));
    }

    #[test]
    fn rejects_relative_iso_and_odd_display() {
        assert!(matches!(
            rejects(|c| c.guest = Guest::Linux {
                iso: Some("a.iso".into())
            }),
            ConfigError::IsoPath(_)
        ));
        assert_eq!(
            rejects(|c| c.display.width = 10),
            ConfigError::Display(10, 800)
        );
    }

    #[test]
    fn host_limits_are_enforced() {
        let host = HostLimits {
            min_cpus: 1,
            max_cpus: 10,
            min_memory_mib: 4,
            max_memory_mib: 32768,
        };
        let mut config = sample();
        config.validate_for_host(&host).unwrap();
        config.cpus = 11;
        assert_eq!(
            config.validate_for_host(&host),
            Err(ConfigError::Cpus(11, 1, 10))
        );
        config.cpus = 1;
        config.memory_mib = 40000;
        assert_eq!(
            config.validate_for_host(&host),
            Err(ConfigError::Memory(40000, 4, 32768))
        );
    }
}
