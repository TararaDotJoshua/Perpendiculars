//! The list of VMs.

use crate::engine::{self, Programs};
use crate::launchers::Launchers;
use crate::vm::Vm;
use perp_config::{
    Bundle, CURRENT_VERSION, Clipboard, Disk, GIB, Guest, HostLimits, MacAddress, MacFiles,
    Network, VmConfig,
};
use perp_proto::Paths;
use perp_proto::api::{ApiError, CreateSpec, ErrorCode, Firmware, NewGuest, VmInfo, VmState};
use std::collections::HashMap;
use std::fs::{self, DirBuilder, File, Permissions};
use std::io;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::{Mutex, OnceCell};
use tokio::task::spawn_blocking;
use uuid::Uuid;

const DISK_FILE: &str = "disk0.img";
/// Prefixes of folders in the middle of being created or deleted.
const UNFINISHED: [&str; 2] = [".creating-", ".deleting-"];

pub struct Registry {
    paths: Paths,
    programs: Arc<Programs>,
    launchers: Launchers,
    limits: OnceCell<HostLimits>,
    /// Only ever locked briefly, so that a slow copy does not hold up other commands.
    vms: Mutex<HashMap<Uuid, Vm>>,
    /// Held for the whole of creating and deleting, which keeps names unique.
    changes: Mutex<()>,
}

impl Registry {
    /// Loads every VM. One that cannot be loaded is reported and skipped.
    pub async fn open(paths: Paths, programs: Programs) -> io::Result<Arc<Self>> {
        let programs = Arc::new(programs);
        let launchers = Launchers::new(&paths)?;
        let mut vms = HashMap::new();
        for entry in fs::read_dir(paths.vms())? {
            let path = entry?.path();
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            if UNFINISHED.iter().any(|prefix| name.starts_with(prefix)) {
                eprintln!("removing the unfinished {}", path.display());
                fs::remove_dir_all(&path)?;
                continue;
            }
            // Finder and others leave files of their own.
            let Ok(id) = Uuid::try_parse(&name) else {
                continue;
            };
            let bundle = Bundle::new(&path);
            match bundle.load() {
                Ok(config) if config.id == id => {
                    vms.insert(
                        id,
                        Vm::open(&paths, programs.clone(), launchers.clone(), bundle, config).await,
                    );
                }
                Ok(config) => eprintln!("{}: has the ID of {}", path.display(), config.id),
                Err(error) => eprintln!("skipping a VM: {error}"),
            }
        }
        Ok(Arc::new(Self {
            paths,
            programs,
            launchers,
            limits: OnceCell::new(),
            vms: Mutex::new(vms),
            changes: Mutex::new(()),
        }))
    }

    /// Every VM, sorted by name.
    pub async fn list(&self) -> Vec<VmInfo> {
        let mut list: Vec<_> = self.vms.lock().await.values().map(Vm::info).collect();
        list.sort_by_cached_key(|info| (info.config.name.to_lowercase(), info.config.id));
        list
    }

    pub async fn active(&self) -> (usize, usize) {
        let vms = self.vms.lock().await;
        let active = vms
            .values()
            .filter(|vm| vm.info().state != VmState::Stopped)
            .count();
        (vms.len(), active)
    }

    pub async fn find(&self, name_or_id: &str) -> Result<Vm, ApiError> {
        find(&*self.vms.lock().await, name_or_id).ok_or_else(|| {
            ApiError::new(
                ErrorCode::NotFound,
                format!("there is no VM named {name_or_id:?}"),
            )
        })
    }

    pub async fn delete(&self, name_or_id: &str) -> Result<(), ApiError> {
        let _changes = self.changes.lock().await;
        let vm = self.find(name_or_id).await?;
        let id = vm.info().config.id;
        vm.delete().await?;
        self.vms.lock().await.remove(&id);
        Ok(())
    }

    /// The same for both engines, because they depend on the Mac.
    pub async fn limits(&self) -> Result<HostLimits, ApiError> {
        self.limits
            .get_or_try_init(|| engine::host_limits(&self.programs.apple))
            .await
            .copied()
            .map_err(|error| ApiError::new(ErrorCode::EngineFailed, error))
    }

    pub async fn create(&self, spec: CreateSpec) -> Result<VmInfo, ApiError> {
        let limits = self.limits().await?;
        let (config, original) = plan(spec, &limits)?;

        let _changes = self.changes.lock().await;
        if self.find(&config.name).await.is_ok() {
            return Err(ApiError::new(
                ErrorCode::AlreadyExists,
                format!("there is already a VM named {:?}", config.name),
            ));
        }

        let path = self.paths.vms().join(config.id.to_string());
        let unfinished = path.with_file_name(format!(".creating-{}", config.id));
        let bundle = Bundle::new(&path);
        let config = spawn_blocking(move || {
            let result = write_bundle(&unfinished, &config, &original)
                .and_then(|()| fs::rename(&unfinished, &path).map_err(ApiError::internal));
            if result.is_err() {
                // Best effort: the next daemon removes whatever is left.
                let _ = fs::remove_dir_all(&unfinished);
            }
            result.map(|()| config)
        })
        .await
        .map_err(ApiError::internal)??;

        let id = config.id;
        let vm = Vm::open(
            &self.paths,
            self.programs.clone(),
            self.launchers.clone(),
            bundle,
            config,
        )
        .await;
        let info = vm.info();
        self.vms.lock().await.insert(id, vm);
        Ok(info)
    }
}

/// Names are compared without case, like file names on a Mac.
fn find(vms: &HashMap<Uuid, Vm>, name_or_id: &str) -> Option<Vm> {
    if let Ok(id) = Uuid::try_parse(name_or_id) {
        return vms.get(&id).cloned();
    }
    let name = name_or_id.to_lowercase();
    vms.values()
        .find(|vm| vm.info().config.name.to_lowercase() == name)
        .cloned()
}

/// Files that a new VM starts with copies of.
#[derive(Debug, Default)]
struct Original {
    disk: Option<PathBuf>,
    firmware: Option<Firmware>,
}

/// Fills in what the user left open.
fn plan(spec: CreateSpec, limits: &HostLimits) -> Result<(VmConfig, Original), ApiError> {
    let invalid = |message: String| ApiError::new(ErrorCode::InvalidArgument, message);
    let few_cpus = (limits.max_cpus / 2).clamp(1, 4);
    let (default_cpus, default_memory_mib, default_disk) = match spec.guest {
        NewGuest::Linux { .. } => (few_cpus, 4 * 1024, 64 * GIB),
        // Leaves something for the Mac.
        NewGuest::Windows { .. } => (
            limits.max_cpus.saturating_sub(2).max(few_cpus),
            8 * 1024,
            128 * GIB,
        ),
        NewGuest::Macos => (few_cpus, 8 * 1024, 80 * GIB),
    };

    let disk = |disk| Original {
        disk,
        firmware: None,
    };
    let (guest, original) = match spec.guest {
        NewGuest::Linux { iso, disk_image } => (Guest::Linux { iso }, disk(disk_image)),
        NewGuest::Windows {
            iso,
            disk_image: disk,
            firmware,
        } => (Guest::Windows { iso }, Original { disk, firmware }),
        NewGuest::Macos => (Guest::Macos {}, Original::default()),
    };
    let firmware = original.firmware.iter();
    let files = [guest.iso(), original.disk.as_deref()]
        .into_iter()
        .flatten()
        .chain(firmware.flat_map(|firmware| [&*firmware.variables, &*firmware.tpm]));
    for path in files {
        let metadata =
            fs::metadata(path).map_err(|error| invalid(format!("{}: {error}", path.display())))?;
        if !metadata.is_file() {
            return Err(invalid(format!("{} is not a file", path.display())));
        }
    }
    let minimum_disk = match &original.disk {
        Some(path) => fs::metadata(path).map_err(ApiError::internal)?.len(),
        None => 0,
    };
    let size_bytes = match spec.disk_bytes {
        Some(size) if size < minimum_disk => {
            return Err(invalid(format!(
                "the disk must be at least as big as the image, which has {minimum_disk} bytes"
            )));
        }
        Some(size) => size,
        // Copying an image without asking for a size keeps its size.
        None if original.disk.is_some() => minimum_disk,
        None => default_disk,
    };

    let config = VmConfig {
        version: CURRENT_VERSION,
        id: Uuid::new_v4(),
        name: spec.name,
        guest,
        cpus: spec.cpus.unwrap_or(default_cpus.max(limits.min_cpus)),
        memory_mib: spec
            .memory_mib
            .unwrap_or_else(|| default_memory_mib.min(limits.max_memory_mib / 2)),
        disks: vec![Disk {
            file: DISK_FILE.into(),
            size_bytes,
        }],
        network: if spec.network {
            Network::Nat {
                mac: MacAddress::random_local(),
            }
        } else {
            Network::None {}
        },
        display: spec.display.unwrap_or_default(),
        mac_files: MacFiles::Off,
        clipboard: Clipboard::default(),
        sound: true,
        mac_shortcuts: true,
        launchers: false,
    };
    config
        .validate_for_host(limits)
        .map_err(|error| invalid(error.to_string()))?;
    Ok((config, original))
}

fn write_bundle(path: &Path, config: &VmConfig, original: &Original) -> Result<(), ApiError> {
    DirBuilder::new()
        .mode(0o700)
        .create(path)
        .map_err(ApiError::internal)?;
    let bundle = Bundle::new(path);
    bundle.save(config).map_err(ApiError::internal)?;

    // On APFS this shares the blocks until they are changed.
    let copy = |source: &Path, target: &Path| -> io::Result<()> {
        // A VM that uses the file locks it.
        let in_use = |_| io::Error::other(format!("{} is in use", source.display()));
        let source_file = File::open(source)?;
        source_file.try_lock_shared().map_err(in_use)?;
        fs::copy(source, target)?;
        fs::set_permissions(target, Permissions::from_mode(0o600))
    };
    let write_disk = |disk: &Disk| -> io::Result<()> {
        let target = bundle.disk(disk);
        let file = match &original.disk {
            Some(image) => {
                copy(image, &target)?;
                File::options().write(true).open(&target)?
            }
            None => File::create_new(&target)?,
        };
        // Sparse: takes no space until the guest writes to it.
        file.set_len(disk.size_bytes)
    };
    for disk in &config.disks {
        write_disk(disk)
            .map_err(|error| ApiError::internal(format!("cannot create the disk: {error}")))?;
    }
    if let Some(Firmware { variables, tpm }) = &original.firmware {
        copy(variables, &bundle.uefi_variables())
            .and_then(|()| copy(tpm, &bundle.tpm()))
            .map_err(|error| ApiError::internal(format!("cannot copy the firmware: {error}")))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    const LIMITS: HostLimits = HostLimits {
        min_cpus: 1,
        max_cpus: 10,
        min_memory_mib: 4,
        max_memory_mib: 32 * 1024,
    };

    fn spec(guest: NewGuest) -> CreateSpec {
        CreateSpec {
            name: "test".into(),
            guest,
            cpus: None,
            memory_mib: None,
            disk_bytes: None,
            display: None,
            network: true,
        }
    }

    fn linux(iso: Option<PathBuf>, disk_image: Option<PathBuf>) -> CreateSpec {
        spec(NewGuest::Linux { iso, disk_image })
    }

    #[test]
    fn defaults_fit_the_host() {
        let (config, _) = plan(spec(NewGuest::Macos), &LIMITS).unwrap();
        assert_eq!((config.cpus, config.memory_mib), (4, 8192));

        let small = HostLimits {
            max_cpus: 2,
            max_memory_mib: 4096,
            ..LIMITS
        };
        let (config, _) = plan(linux(None, None), &small).unwrap();
        assert_eq!((config.cpus, config.memory_mib), (1, 2048));
    }

    #[test]
    fn a_copied_image_sets_the_smallest_disk() {
        let dir = tempfile::tempdir().unwrap();
        let image = dir.path().join("image");
        File::create(&image).unwrap().set_len(GIB).unwrap();

        let (config, copy) = plan(linux(None, Some(image.clone())), &LIMITS).unwrap();
        assert_eq!(config.disks[0].size_bytes, GIB);
        assert_eq!(copy.disk.as_ref(), Some(&image));

        let mut bigger = linux(None, Some(image.clone()));
        bigger.disk_bytes = Some(2 * GIB);
        let (config, _) = plan(bigger, &LIMITS).unwrap();
        assert_eq!(config.disks[0].size_bytes, 2 * GIB);

        let mut smaller = linux(None, Some(image));
        smaller.disk_bytes = Some(GIB / 2);
        assert_eq!(
            plan(smaller, &LIMITS).unwrap_err().code,
            ErrorCode::InvalidArgument
        );
    }

    #[test]
    fn a_copy_of_a_machine_has_its_own_files() {
        let dir = tempfile::tempdir().unwrap();
        let file = |name: &str| {
            let path = dir.path().join(name);
            fs::write(&path, name).unwrap();
            path
        };
        let image = file("disk");
        let disk = File::options().write(true).open(&image).unwrap();
        disk.set_len(GIB).unwrap();
        let guest = NewGuest::Windows {
            iso: None,
            disk_image: Some(image.clone()),
            firmware: Some(Firmware {
                variables: file("variables"),
                tpm: file("tpm"),
            }),
        };
        let (config, original) = plan(spec(guest), &LIMITS).unwrap();
        assert_eq!(config.cpus, 8);
        let path = dir.path().join("vm");
        write_bundle(&path, &config, &original).unwrap();
        let bundle = Bundle::new(&path);
        assert_eq!(fs::read(bundle.uefi_variables()).unwrap(), b"variables");
        assert_eq!(fs::read(bundle.tpm()).unwrap(), b"tpm");
        let mut start = [0; 4];
        let mut copy = File::open(bundle.disk(&config.disks[0])).unwrap();
        copy.read_exact(&mut start).unwrap();
        assert_eq!(&start, b"disk");

        // Half-written files are no good, so a machine that runs is not copied.
        disk.lock().unwrap();
        let error = write_bundle(&dir.path().join("other"), &config, &original).unwrap_err();
        assert!(error.message.contains("is in use"), "{error}");
    }

    #[test]
    fn missing_files_are_refused() {
        for spec in [
            linux(Some("/nonexistent.iso".into()), None),
            linux(None, Some("/tmp".into())),
        ] {
            assert_eq!(
                plan(spec, &LIMITS).unwrap_err().code,
                ErrorCode::InvalidArgument
            );
        }
    }
}
