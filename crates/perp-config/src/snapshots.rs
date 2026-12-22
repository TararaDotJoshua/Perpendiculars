//! States of a VM that somebody has saved, to go back to them later.
//!
//! A snapshot has copies of the disks and of everything else that the guest itself remembers. On
//! APFS, a copy shares its blocks with the original until one of them changes, so it takes no time
//! and at first no space. The settings are not in it, apart from the disks: how many CPUs a VM has
//! is no part of its past.
//!
//! The VM has to be off, because what is only in the memory would be missing.

use crate::{Bundle, Disk, VmConfig};
use serde::{Deserialize, Serialize};
use std::fs::{self, File, Permissions};
use std::io::{self, ErrorKind};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use uuid::Uuid;

const MAX_NAME_CHARS: usize = 64;
const DESCRIPTION: &str = "snapshot.json";
/// Says which snapshot the present state comes from.
const ORIGIN: &str = "origin";
/// Copies that will replace the present state, once they are complete.
const NEXT: &str = ".next";
/// Copies that are not complete yet, and what is being deleted.
const UNFINISHED: &str = ".unfinished";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Snapshot {
    pub version: u32,
    pub id: Uuid,
    pub name: String,
    /// In milliseconds since 1970.
    pub created_ms: u64,
    /// The snapshot that the VM came from at that time.
    pub parent: Option<Uuid>,
    pub disks: Vec<Disk>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Snapshots {
    /// From old to new.
    pub all: Vec<Snapshot>,
    /// The one that the present state comes from.
    pub origin: Option<Uuid>,
}

impl Snapshots {
    /// Reads them, and finishes or cleans up what was interrupted. The VM must not run.
    pub fn open(bundle: &Bundle, config: &mut VmConfig) -> io::Result<Self> {
        let folder = bundle.snapshots();
        remove(&folder.join(UNFINISHED))?;
        if folder.join(NEXT).exists() {
            finish_going_back(bundle, config)?;
        }
        Self::load(bundle)
    }

    /// Reads them, and changes nothing.
    pub fn load(bundle: &Bundle) -> io::Result<Self> {
        let folder = bundle.snapshots();
        let entries = match fs::read_dir(&folder) {
            Ok(entries) => entries,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => return Err(error),
        };
        let mut all = Vec::new();
        for entry in entries {
            let entry = entry?;
            // Finder and others leave files of their own.
            let Ok(id) = Uuid::try_parse(&entry.file_name().to_string_lossy()) else {
                continue;
            };
            let snapshot = fs::read(entry.path().join(DESCRIPTION))
                .and_then(|json| Ok(serde_json::from_slice::<Snapshot>(&json)?));
            match snapshot {
                Ok(snapshot) if snapshot.id == id && snapshot.version == 1 => all.push(snapshot),
                Ok(_) => eprintln!("{}: not a snapshot of this build", entry.path().display()),
                Err(error) => eprintln!("{}: {error}", entry.path().display()),
            }
        }
        all.sort_by_key(|snapshot| (snapshot.created_ms, snapshot.id));
        let origin = fs::read_to_string(folder.join(ORIGIN)).ok();
        let origin = origin.and_then(|id| Uuid::try_parse(id.trim()).ok());
        let origin = origin.filter(|id| all.iter().any(|snapshot| snapshot.id == *id));
        Ok(Self { all, origin })
    }

    /// Finds one by its ID or its name, without case.
    pub fn find(&self, name_or_id: &str) -> io::Result<&Snapshot> {
        let id = Uuid::try_parse(name_or_id).ok();
        let name = name_or_id.to_lowercase();
        self.all
            .iter()
            .find(|one| Some(one.id) == id || one.name.to_lowercase() == name)
            .ok_or_else(|| {
                let reason = format!("there is no snapshot named {name_or_id:?}");
                io::Error::new(ErrorKind::NotFound, reason)
            })
    }

    /// Saves the present state. Without a name, it gets a number.
    pub fn take(
        &mut self,
        bundle: &Bundle,
        config: &VmConfig,
        name: Option<&str>,
    ) -> io::Result<&Snapshot> {
        let name = match name {
            Some(name) => name.trim().to_owned(),
            None => (self.all.len() + 1..)
                .map(|number| format!("Snapshot {number}"))
                .find(|name| self.find(name).is_err())
                .unwrap_or_default(),
        };
        let problem = if name.is_empty() {
            Some("a snapshot needs a name")
        } else if name.chars().count() > MAX_NAME_CHARS || name.contains(char::is_control) {
            Some("the name is too long, or has more than one line")
        } else if self.find(&name).is_ok() {
            Some("there is already a snapshot with this name")
        } else {
            None
        };
        if let Some(problem) = problem {
            return Err(io::Error::new(ErrorKind::InvalidInput, problem));
        }
        let now = SystemTime::now().duration_since(UNIX_EPOCH);
        let snapshot = Snapshot {
            version: 1,
            id: Uuid::new_v4(),
            name,
            created_ms: now.unwrap_or_default().as_millis() as u64,
            parent: self.origin,
            disks: config.disks.clone(),
        };
        let folder = bundle.snapshots();
        fs::create_dir_all(&folder)?;
        let unfinished = folder.join(UNFINISHED);
        remove(&unfinished)?;
        fs::create_dir(&unfinished)?;
        let result = copy_state(bundle.path(), &unfinished, &snapshot.disks).and_then(|()| {
            write(
                &unfinished.join(DESCRIPTION),
                &serde_json::to_vec_pretty(&snapshot)?,
            )?;
            fs::rename(&unfinished, folder.join(snapshot.id.to_string()))
        });
        if let Err(error) = result {
            // Best effort: the next one removes it.
            let _ = remove(&unfinished);
            return Err(error);
        }
        self.set_origin(bundle, Some(snapshot.id))?;
        self.all.push(snapshot);
        Ok(&self.all[self.all.len() - 1])
    }

    /// Replaces the present state by a saved one, which stays. Changes the disks in `config`, and
    /// saves it.
    pub fn go_back(
        &mut self,
        bundle: &Bundle,
        config: &mut VmConfig,
        name_or_id: &str,
    ) -> io::Result<()> {
        let snapshot = self.find(name_or_id)?;
        let id = snapshot.id;
        let folder = bundle.snapshots();
        let unfinished = folder.join(UNFINISHED);
        remove(&unfinished)?;
        fs::create_dir(&unfinished)?;
        let result = copy_state(&folder.join(id.to_string()), &unfinished, &snapshot.disks)
            .and_then(|()| {
                write(
                    &unfinished.join(DESCRIPTION),
                    &serde_json::to_vec_pretty(snapshot)?,
                )?;
                // From here on it will happen, even if the Mac loses power.
                fs::rename(&unfinished, folder.join(NEXT))
            });
        if let Err(error) = result {
            let _ = remove(&unfinished);
            return Err(error);
        }
        finish_going_back(bundle, config)?;
        self.origin = Some(id);
        Ok(())
    }

    /// Deletes a saved state. Those that came from it, and the present one, do not need it.
    pub fn delete(&mut self, bundle: &Bundle, name_or_id: &str) -> io::Result<()> {
        let snapshot = self.find(name_or_id)?;
        let (id, parent) = (snapshot.id, snapshot.parent);
        let folder = bundle.snapshots();
        for snapshot in &mut self.all {
            if snapshot.parent == Some(id) {
                snapshot.parent = parent;
                let file = folder.join(snapshot.id.to_string()).join(DESCRIPTION);
                write(&file, &serde_json::to_vec_pretty(snapshot)?)?;
            }
        }
        if self.origin == Some(id) {
            self.set_origin(bundle, parent)?;
        }
        let unfinished = folder.join(UNFINISHED);
        remove(&unfinished)?;
        fs::rename(folder.join(id.to_string()), &unfinished)?;
        self.all.retain(|snapshot| snapshot.id != id);
        remove(&unfinished)
    }

    fn set_origin(&mut self, bundle: &Bundle, origin: Option<Uuid>) -> io::Result<()> {
        let text = origin.map(|id| id.to_string()).unwrap_or_default();
        write(&bundle.snapshots().join(ORIGIN), text.as_bytes())?;
        self.origin = origin;
        Ok(())
    }
}

/// The files, apart from the disks, that belong to what the guest remembers.
fn memory(folder: &Path) -> [PathBuf; 7] {
    let bundle = Bundle::new(folder);
    [
        bundle.efi_variables(),
        bundle.uefi_variables(),
        bundle.tpm(),
        bundle.machine_identifier(),
        bundle.mac_hardware_model(),
        bundle.mac_auxiliary_storage(),
        bundle.macos_installed_marker(),
    ]
}

fn copy_state(from: &Path, to: &Path, disks: &[Disk]) -> io::Result<()> {
    let copy = |source: &Path| -> io::Result<()> {
        let target = to.join(source.file_name().unwrap_or_default());
        // A VM that runs holds the lock on its disk.
        let in_use = |_| io::Error::other(format!("{} is in use", source.display()));
        let file = File::open(source)?;
        file.try_lock_shared().map_err(in_use)?;
        fs::copy(source, &target)?;
        fs::set_permissions(&target, Permissions::from_mode(0o600))?;
        File::open(target)?.sync_all()
    };
    for disk in disks {
        copy(&from.join(&disk.file))?;
    }
    memory(from)
        .iter()
        .filter(|file| file.exists())
        .try_for_each(|file| copy(file))
}

/// Moves the files in [`NEXT`] to where they belong. If that is interrupted, it can start again.
fn finish_going_back(bundle: &Bundle, config: &mut VmConfig) -> io::Result<()> {
    let next = bundle.snapshots().join(NEXT);
    let snapshot: Snapshot = serde_json::from_slice(&fs::read(next.join(DESCRIPTION))?)?;
    let disks = snapshot.disks.iter().map(|disk| next.join(&disk.file));
    for file in disks.chain(memory(&next)) {
        let name = file.file_name().unwrap_or_default();
        match fs::rename(&file, bundle.path().join(name)) {
            // It is already there, or the snapshot never had it.
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            other => other?,
        }
    }
    if config.disks != snapshot.disks {
        // Disks that the snapshot does not know have no place in the VM anymore. Their files stay.
        config.disks = snapshot.disks;
        bundle.save(config).map_err(io::Error::other)?;
    }
    write(
        &bundle.snapshots().join(ORIGIN),
        snapshot.id.to_string().as_bytes(),
    )?;
    remove(&next)
}

/// In one step, so that there is always either the old or the new content.
fn write(path: &Path, content: &[u8]) -> io::Result<()> {
    let new = path.with_extension("new");
    fs::write(&new, content)?;
    File::open(&new)?.sync_all()?;
    fs::rename(new, path)
}

fn remove(folder: &Path) -> io::Result<()> {
    match fs::remove_dir_all(folder) {
        Err(error) if error.kind() != ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::sample;

    struct Machine {
        _dir: tempfile::TempDir,
        bundle: Bundle,
        config: VmConfig,
        snapshots: Snapshots,
    }

    impl Machine {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let bundle = Bundle::new(dir.path());
            let config = sample();
            bundle.save(&config).unwrap();
            let mut machine = Self {
                _dir: dir,
                bundle,
                config,
                snapshots: Snapshots::default(),
            };
            machine.write("1");
            machine
        }

        /// What the guest does.
        fn write(&mut self, content: &str) {
            fs::write(self.bundle.disk(&self.config.disks[0]), content).unwrap();
            fs::write(self.bundle.tpm(), content).unwrap();
        }

        fn read(&self) -> (String, String) {
            let read = |path| fs::read_to_string(path).unwrap();
            let disk = read(self.bundle.disk(&self.config.disks[0]));
            (disk, read(self.bundle.tpm()))
        }

        fn take(&mut self, name: Option<&str>) -> io::Result<Uuid> {
            let snapshot = self.snapshots.take(&self.bundle, &self.config, name)?;
            Ok(snapshot.id)
        }

        fn go_back(&mut self, id: Uuid) {
            let config = &mut self.config;
            let id = id.to_string();
            self.snapshots.go_back(&self.bundle, config, &id).unwrap();
        }

        /// A new daemon finds the same.
        fn check(&mut self) {
            let opened = Snapshots::open(&self.bundle, &mut self.config).unwrap();
            assert_eq!(opened, self.snapshots);
            let left = fs::read_dir(self.bundle.snapshots()).unwrap();
            let left = left.map(|entry| entry.unwrap().file_name());
            let left = left.filter(|name| name.to_string_lossy().starts_with('.'));
            assert_eq!(left.count(), 0);
        }
    }

    #[test]
    fn goes_back_and_forth() {
        let mut vm = Machine::new();
        let first = vm.take(None).unwrap();
        vm.write("2");
        let second = vm.take(Some(" Before the update ")).unwrap();
        vm.write("3");
        vm.check();
        assert_eq!(vm.snapshots.find("snapshot 1").unwrap().id, first);
        assert_eq!(vm.snapshots.find("BEFORE the update").unwrap().id, second);

        vm.go_back(first);
        vm.check();
        assert_eq!(vm.read(), ("1".into(), "1".into()));
        // The saved state is not what the VM writes to.
        vm.write("4");
        let third = vm.take(None).unwrap();
        vm.go_back(second);
        assert_eq!(vm.read(), ("2".into(), "2".into()));
        vm.go_back(first);
        assert_eq!(vm.read(), ("1".into(), "1".into()));
        let parents: Vec<_> = vm.snapshots.all.iter().map(|one| one.parent).collect();
        assert_eq!(parents, [None, Some(first), Some(first)]);
        vm.check();

        // The others do not need what they came from.
        vm.snapshots.delete(&vm.bundle, "Snapshot 1").unwrap();
        assert_eq!(vm.snapshots.origin, None);
        assert!(vm.snapshots.all.iter().all(|one| one.parent.is_none()));
        vm.check();
        vm.go_back(third);
        assert_eq!(vm.read(), ("4".into(), "4".into()));
        vm.check();
    }

    #[test]
    fn finishes_what_was_interrupted() {
        let mut vm = Machine::new();
        let first = vm.take(None).unwrap();
        vm.write("2");
        // As if the Mac had lost power after the first file.
        let folder = vm.bundle.snapshots();
        let next = folder.join(NEXT);
        fs::create_dir(&next).unwrap();
        copy_state(&folder.join(first.to_string()), &next, &vm.config.disks).unwrap();
        let description = folder.join(first.to_string()).join(DESCRIPTION);
        fs::copy(description, next.join(DESCRIPTION)).unwrap();
        let disk = &vm.config.disks[0].file;
        fs::rename(next.join(disk), vm.bundle.path().join(disk)).unwrap();
        fs::create_dir(folder.join(UNFINISHED)).unwrap();
        // It had another size in the meantime.
        vm.config.disks[0].size_bytes *= 2;
        let size = vm.snapshots.all[0].disks[0].size_bytes;
        vm.check();
        assert_eq!(vm.read(), ("1".into(), "1".into()));
        assert_eq!(vm.config.disks[0].size_bytes, size);
        assert_eq!(vm.bundle.load().unwrap(), vm.config);
    }

    #[test]
    fn refuses_what_it_should() {
        let mut vm = Machine::new();
        vm.take(Some("One")).unwrap();
        for name in ["one", " ", "a\nb", &"x".repeat(65)] {
            let error = vm.take(Some(name)).unwrap_err();
            assert_eq!(error.kind(), ErrorKind::InvalidInput, "{name:?}");
        }
        let disk = File::open(vm.bundle.disk(&vm.config.disks[0])).unwrap();
        disk.lock().unwrap();
        assert!(vm.take(None).unwrap_err().to_string().contains("is in use"));
        drop(disk);
        let missing = vm.snapshots.delete(&vm.bundle, "Two").unwrap_err();
        assert_eq!(missing.kind(), ErrorKind::NotFound);
        vm.check();
        assert_eq!(vm.snapshots.all.len(), 1);
    }
}
