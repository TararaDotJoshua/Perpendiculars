//! How results look to people.

use perp_config::apps::AppList;
use perp_config::{Clipboard, GIB, Guest, MIB, MacFiles, Network};
use perp_proto::api::VmInfo;
use std::fmt::Write;
use std::process::Command;

pub fn table(vms: &[VmInfo]) -> String {
    if vms.is_empty() {
        return "No VMs yet. Create one with `perp create`.\n".into();
    }
    let width = vms
        .iter()
        .map(|vm| vm.config.name.chars().count())
        .fold(4, usize::max);
    let mut text = format!(
        "{:width$}  {:10}  {:7}  {:>4}  {:>7}  {:>7}\n",
        "NAME", "STATE", "OS", "CPUS", "MEMORY", "DISK"
    );
    for vm in vms {
        let config = &vm.config;
        let _ = writeln!(
            text,
            "{:width$}  {:10}  {:7}  {:>4}  {:>7}  {:>7}",
            config.name,
            vm.state,
            os(&config.guest),
            config.cpus,
            size(config.memory_mib * MIB),
            size(config.disks.iter().map(|disk| disk.size_bytes).sum()),
        );
    }
    text
}

/// One name in each line.
pub fn apps(list: &AppList) -> String {
    list.apps
        .iter()
        .map(|app| app.name.clone() + "\n")
        .collect()
}

/// From old to new, with the one that the present state comes from marked.
pub fn snapshots(vm: &VmInfo) -> String {
    if vm.snapshots.is_empty() {
        return "No snapshots yet. Save one with `perp snapshot create`.\n".into();
    }
    let name = |id| vm.snapshots.iter().find(|one| one.id == id);
    let mut text = String::new();
    for snapshot in &vm.snapshots {
        let is_origin = vm.origin == Some(snapshot.id);
        let mark = if is_origin { "*" } else { " " };
        let _ = write!(
            text,
            "{mark} {}  {}",
            date(snapshot.created_ms / 1000),
            snapshot.name
        );
        if let Some(parent) = snapshot.parent.and_then(name) {
            let _ = write!(text, " (after {})", parent.name);
        }
        text.push('\n');
    }
    if vm.origin.is_some() {
        text.push_str("* What the VM is now came from here.\n");
    }
    text
}

/// In the Mac's time zone. Only the system knows it, and it has a program for that.
fn date(seconds: u64) -> String {
    let output = Command::new("/bin/date")
        .args(["-r", &seconds.to_string(), "+%Y-%m-%d %H:%M"])
        .output();
    let text = output.map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned());
    text.unwrap_or_else(|_| seconds.to_string())
}

pub fn details(vm: &VmInfo) -> String {
    let config = &vm.config;
    let mut state = vm.state.to_string();
    if let Some(progress) = vm.install_progress {
        let _ = write!(state, " ({:.0}%)", progress * 100.0);
    } else if vm.needs_install {
        state.push_str(" (macOS is not installed)");
    }
    let mut rows = vec![
        ("Name", config.name.clone()),
        ("ID", config.id.to_string()),
        ("State", state),
        ("OS", os(&config.guest).into()),
        ("CPUs", config.cpus.to_string()),
        ("Memory", size(config.memory_mib * MIB)),
    ];
    let current = vm
        .allocation
        .filter(|now| (now.cpus, now.memory_mib) != (config.cpus, config.memory_mib));
    if let Some(now) = current {
        let memory = size(now.memory_mib * MIB);
        rows.push((
            "Now",
            format!("{} CPUs, {memory}, until it starts again", now.cpus),
        ));
    }
    match config.mac_files {
        MacFiles::Off => {}
        MacFiles::ReadOnly => rows.push(("Mac files", "can be read".into())),
        MacFiles::Full => rows.push(("Mac files", "can be read and changed".into())),
    }
    if matches!(config.guest, Guest::Windows { .. }) {
        let retina = if config.display.retina { "on" } else { "off" };
        rows.push(("Retina", retina.into()));
        let windows = if config.display.separate_windows {
            "each by itself on the Mac"
        } else {
            "together in one"
        };
        rows.push(("Windows", windows.into()));
        let clipboard = match config.clipboard {
            Clipboard::Both => "both ways",
            Clipboard::MacToGuest => "only from the Mac to Windows",
            Clipboard::GuestToMac => "only from Windows to the Mac",
            Clipboard::Off => "not shared",
        };
        rows.push(("Clipboard", clipboard.into()));
        let sound = if config.sound { "on" } else { "off" };
        rows.push(("Sound", sound.into()));
        let command = if config.mac_shortcuts {
            "Control on the left, the Windows key on the right"
        } else {
            "the Windows key"
        };
        rows.push(("Command key", command.into()));
        let programs = if config.launchers {
            "also as apps on the Mac"
        } else {
            "only in the menu bar"
        };
        rows.push(("Programs", programs.into()));
    }
    for disk in &config.disks {
        rows.push(("Disk", size(disk.size_bytes)));
    }
    if let Some(iso) = config.guest.iso() {
        rows.push(("ISO", iso.display().to_string()));
    }
    rows.push((
        "Network",
        match &config.network {
            Network::Nat { mac } => format!("NAT ({mac})"),
            Network::None {} => "none".into(),
        },
    ));
    rows.push(("Folder", vm.path.display().to_string()));
    if let Some(error) = &vm.last_error {
        rows.push(("Last error", error.clone()));
    }

    rows.iter().fold(String::new(), |mut text, (name, value)| {
        let _ = writeln!(text, "{name:11} {value}");
        text
    })
}

fn os(guest: &Guest) -> &'static str {
    match guest {
        Guest::Linux { .. } => "linux",
        Guest::Windows { .. } => "windows",
        Guest::Macos {} => "macos",
    }
}

fn size(bytes: u64) -> String {
    if bytes >= GIB {
        // One decimal, but no ".0".
        let tenths = (bytes as f64 / GIB as f64 * 10.0).round() / 10.0;
        format!("{tenths}G")
    } else {
        format!("{}M", bytes / MIB)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes() {
        assert_eq!(size(64 * GIB), "64G");
        assert_eq!(size(GIB * 7 / 2), "3.5G");
        assert_eq!(size(512 * MIB), "512M");
    }
}
