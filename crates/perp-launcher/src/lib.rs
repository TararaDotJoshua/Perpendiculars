//! Makes a small Mac app for each program of a guest, so that Spotlight, the Dock and the Finder
//! know them like any other.
//!
//! All of them have the same program inside, and only say which VM and which of its programs they
//! stand for. No path or command of the guest is in them. Names and icons come from the guest, so
//! they are cleaned and drawn anew.
//!
//! Each VM has a folder. A file in it says which apps are ours, and nothing else is ever deleted
//! there.

mod icon;
mod plist;

use perp_config::apps::App;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use uuid::Uuid;

/// Change this when the apps have to be made again although nothing about them has changed.
const EDITION: u32 = 1;
/// Where an app keeps what it opens, in its folder `Contents`. The lines are the `perp` to call, the
/// ID of the VM, the ID of the program, and a `PERP_HOME` or nothing.
pub const TARGET: &str = "Resources/target";
const RECORD: &str = ".launchers.json";
/// How many are made at the same time.
const WORKERS: usize = 4;

/// What the apps need from the Mac's side.
#[derive(Debug, Clone)]
pub struct Tools {
    /// The program that every app gets a copy of.
    pub launcher: PathBuf,
    /// The `perp` that it calls.
    pub command: PathBuf,
    /// For its `PERP_HOME`, if it needs one.
    pub home: Option<PathBuf>,
    /// Where the folders of the VMs are.
    pub folder: PathBuf,
    /// Whether to tell macOS about them, which would find them later anyway.
    pub announces: bool,
}

/// A VM, and what it has.
#[derive(Debug, Clone, Copy)]
pub struct Machine<'a> {
    pub id: Uuid,
    pub name: &'a str,
    pub apps: &'a [App],
    /// Where the icons are.
    pub icons: &'a Path,
}

/// What is in a VM's folder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Record {
    machine: Uuid,
    /// The names of the apps, and what each was made from.
    apps: BTreeMap<String, String>,
}

impl Record {
    fn load(folder: &Path) -> Option<Self> {
        serde_json::from_slice(&fs::read(folder.join(RECORD)).ok()?).ok()
    }

    fn save(&self, folder: &Path) -> io::Result<()> {
        let new = folder.join(".launchers.new");
        fs::write(&new, serde_json::to_vec_pretty(self)?)?;
        fs::rename(new, folder.join(RECORD))
    }
}

/// Makes the apps of a VM what they should be. Returns how many had to be made.
pub fn update(tools: &Tools, machine: Machine) -> io::Result<usize> {
    let folder = settle(&tools.folder, machine)?;
    let mut record = Record::load(&folder).unwrap_or(Record {
        machine: machine.id,
        apps: BTreeMap::new(),
    });
    let wanted = plan(tools, machine)?;
    let old = std::mem::take(&mut record.apps);
    let missing: Vec<&Wanted> = wanted
        .iter()
        .filter(|app| {
            old.get(&app.file) != Some(&app.made_from) || !folder.join(&app.file).exists()
        })
        .collect();
    let names: HashSet<&str> = wanted.iter().map(|app| app.file.as_str()).collect();
    let gone: Vec<&String> = old
        .keys()
        .filter(|name| !names.contains(name.as_str()))
        .collect();
    if missing.is_empty() && gone.is_empty() {
        return Ok(0);
    }

    // Whatever happens from here on, all that is ours is in the record.
    record.apps.clone_from(&old);
    for app in &missing {
        if !old.contains_key(&app.file) && folder.join(&app.file).exists() {
            let reason = format!("{} is not ours", folder.join(&app.file).display());
            return Err(io::Error::new(io::ErrorKind::AlreadyExists, reason));
        }
        record.apps.insert(app.file.clone(), String::new());
    }
    record.save(&folder)?;
    let gone: Vec<PathBuf> = gone.into_iter().map(|name| folder.join(name)).collect();
    announce(tools, "-u", &gone);
    let (made, result) = make_all(tools, machine, &folder, &missing);
    for app in &gone {
        delete(app)?;
    }
    record.apps.retain(|name, _| names.contains(name.as_str()));
    for app in &made {
        record.apps.insert(app.file.clone(), app.made_from.clone());
    }
    record.save(&folder)?;
    let made: Vec<PathBuf> = made.iter().map(|app| folder.join(&app.file)).collect();
    announce(tools, "-f", &made);
    result.map(|()| missing.len())
}

/// Deletes the apps of a VM.
pub fn remove(tools: &Tools, machine: Uuid) -> io::Result<()> {
    let Some((folder, record)) = find(&tools.folder, machine)? else {
        return Ok(());
    };
    let apps: Vec<PathBuf> = record.apps.keys().map(|name| folder.join(name)).collect();
    announce(tools, "-u", &apps);
    for app in &apps {
        delete(app)?;
    }
    fs::remove_file(folder.join(RECORD))?;
    // The Finder's own file. The folders stay if there is anything else.
    let _ = fs::remove_file(folder.join(".DS_Store"));
    if fs::remove_dir(&folder).is_ok() {
        let _ = fs::remove_file(tools.folder.join(".DS_Store"));
        let _ = fs::remove_dir(&tools.folder);
    }
    Ok(())
}

/// The folder of a VM, wherever it is.
fn find(root: &Path, machine: Uuid) -> io::Result<Option<(PathBuf, Record)>> {
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    Ok(entries.flatten().find_map(|entry| {
        let record = Record::load(&entry.path())?;
        (record.machine == machine).then(|| (entry.path(), record))
    }))
}

/// Makes sure that the VM's folder is there and has the VM's name.
fn settle(root: &Path, machine: Machine) -> io::Result<PathBuf> {
    fs::create_dir_all(root)?;
    let old = find(root, machine.id)?.map(|(folder, _)| folder);
    let name = file_name(machine.name).unwrap_or_else(|| "Windows".into());
    let id = machine.id.simple().to_string();
    for name in [name.clone(), format!("{name} ({})", &id[..8])] {
        let folder = root.join(name);
        if old.as_ref() == Some(&folder) {
            return Ok(folder);
        }
        if folder.exists() {
            continue;
        }
        match &old {
            Some(old) => fs::rename(old, &folder)?,
            None => {
                fs::create_dir(&folder)?;
                let apps = BTreeMap::new();
                let machine = machine.id;
                Record { machine, apps }.save(&folder)?;
            }
        }
        return Ok(folder);
    }
    let reason = format!(
        "there is already something at {}",
        root.join(name).display()
    );
    Err(io::Error::new(io::ErrorKind::AlreadyExists, reason))
}

struct Wanted<'a> {
    app: &'a App,
    /// The name of the app's file, with its ending.
    file: String,
    /// Another one if anything about the app is different.
    made_from: String,
}

fn plan<'a>(tools: &Tools, machine: Machine<'a>) -> io::Result<Vec<Wanted<'a>>> {
    let program = format!("{:016x}", hash(&fs::read(&tools.launcher)?));
    let command = tools.command.to_string_lossy();
    let home = tools.home.as_deref().unwrap_or(Path::new(""));
    let home = home.to_string_lossy();
    if !plist::is_fine(&command) || !plist::is_fine(&home) {
        return Err(io::Error::other("there is a line break in a path"));
    }
    let mut taken = HashSet::new();
    let mut wanted = Vec::new();
    for app in machine.apps {
        let Some(name) = file_name(&app.name).filter(|_| plist::is_fine(&app.id)) else {
            continue;
        };
        // The Mac makes no difference between large and small letters here.
        let file = (1..)
            .map(|number| match number {
                1 => format!("{name}.app"),
                _ => format!("{name} {number}.app"),
            })
            .find(|file| taken.insert(file.to_lowercase()));
        let Some(file) = file else { continue };
        let parts = [
            &EDITION.to_string(),
            &program,
            &*command,
            &*home,
            &app.id,
            &app.name,
            // Icons are named after what is in them.
            app.icon.as_deref().unwrap_or_default(),
        ];
        let made_from = format!("{:016x}", hash(parts.join("\n").as_bytes()));
        wanted.push(Wanted {
            app,
            file,
            made_from,
        });
    }
    Ok(wanted)
}

/// A name that a file can have, or nothing if none is left.
fn file_name(name: &str) -> Option<String> {
    const LONGEST: usize = 200;
    let name = name.replace(['/', ':'], "-").replace(char::is_control, "");
    let name = name.trim().trim_start_matches('.').trim_start();
    let mut end = name.len().min(LONGEST);
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    let name = name[..end].trim_end();
    (!name.is_empty()).then(|| name.to_owned())
}

/// Stays the same between builds, unlike the one of the standard library.
fn hash(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x100_0000_01b3)
    })
}

/// Returns those that work, and the first problem.
fn make_all<'a, 'b>(
    tools: &Tools,
    machine: Machine,
    folder: &Path,
    missing: &'b [&'b Wanted<'a>],
) -> (Vec<&'b Wanted<'a>>, io::Result<()>) {
    let next = Mutex::new(missing.iter().enumerate());
    let made = Mutex::new((Vec::new(), Ok(())));
    std::thread::scope(|scope| {
        for _ in 0..WORKERS.min(missing.len()) {
            scope.spawn(|| {
                loop {
                    let job = next.lock().ok().and_then(|mut next| next.next());
                    let Some((number, app)) = job else { return };
                    let result = make(tools, machine, folder, app, number);
                    let Ok(mut made) = made.lock() else { return };
                    match result {
                        Ok(()) => made.0.push(*app),
                        Err(error) if made.1.is_ok() => made.1 = Err(error),
                        Err(_) => {}
                    }
                }
            });
        }
    });
    made.into_inner()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn make(
    tools: &Tools,
    machine: Machine,
    folder: &Path,
    wanted: &Wanted,
    number: usize,
) -> io::Result<()> {
    let app = wanted.app;
    // Nobody should open it before it is ready.
    let new = folder.join(format!(".new-{number}.app"));
    delete(&new)?;
    let contents = new.join("Contents");
    fs::create_dir_all(contents.join("MacOS"))?;
    fs::create_dir(contents.join("Resources"))?;
    // Shares the space of the original.
    fs::copy(&tools.launcher, contents.join("MacOS/launcher"))?;
    let picture = app.icon.as_ref().map(|file| machine.icons.join(file));
    let icon = icon::draw(picture.and_then(|path| fs::read(path).ok()).as_deref())?;
    fs::write(contents.join("Resources/icon.icns"), icon)?;
    let name = wanted.file.trim_end_matches(".app");
    let id = format!(
        "org.perpendiculars.launcher.{}.{:016x}",
        machine.id.simple(),
        hash(app.id.as_bytes())
    );
    let entries = [
        ("CFBundleIdentifier", id.as_str()),
        ("CFBundleName", name),
        ("CFBundleDisplayName", name),
        ("CFBundleExecutable", "launcher"),
        ("CFBundleIconFile", "icon"),
        ("CFBundlePackageType", "APPL"),
        ("CFBundleInfoDictionaryVersion", "6.0"),
        ("CFBundleShortVersionString", "1.0"),
        ("CFBundleVersion", "1"),
        ("LSMinimumSystemVersion", "15.0"),
    ];
    fs::write(contents.join("Info.plist"), plist::write(&entries))?;
    let command = tools.command.to_string_lossy();
    let home = tools.home.as_deref().unwrap_or(Path::new(""));
    let home = home.to_string_lossy();
    let target = format!("{command}\n{}\n{}\n{home}\n", machine.id, app.id);
    fs::write(contents.join(TARGET), target)?;
    // Apple silicon runs nothing without a signature.
    let output = Command::new("/usr/bin/codesign")
        .args(["--force", "--sign", "-"])
        .arg(&new)
        .stdin(Stdio::null())
        .output()?;
    if !output.status.success() {
        let reason = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        delete(&new)?;
        return Err(io::Error::other(format!("cannot sign {name}: {reason}")));
    }
    let app = folder.join(&wanted.file);
    delete(&app)?;
    fs::rename(new, app)
}

/// Tells Launch Services about new apps (`-f`) or about those that will be gone (`-u`). It is only
/// faster than waiting until macOS sees them, so it may fail.
fn announce(tools: &Tools, how: &str, apps: &[PathBuf]) {
    const TOOL: &str = "/System/Library/Frameworks/CoreServices.framework/Frameworks/\
                        LaunchServices.framework/Support/lsregister";
    if tools.announces && !apps.is_empty() {
        let mut command = Command::new(TOOL);
        let _ = command.arg(how).args(apps).stdin(Stdio::null()).output();
    }
}

fn delete(app: &Path) -> io::Result<()> {
    match fs::remove_dir_all(app) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests;
