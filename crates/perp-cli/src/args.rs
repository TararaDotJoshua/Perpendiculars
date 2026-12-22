use clap::{Args, Parser, Subcommand, ValueEnum};
use perp_config::MIB;
use std::path::PathBuf;

/// Create and run virtual machines
#[derive(Parser)]
#[command(name = "perp", version)]
pub struct Cli {
    /// Print results, and errors, as JSON
    #[arg(long, global = true)]
    pub json: bool,
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Subcommand)]
pub enum Command {
    /// List every VM
    #[command(visible_alias = "ls")]
    List,
    /// Create a VM
    Create(Create),
    /// Show one VM
    Info { vm: String },
    /// Install macOS into a VM, erasing what it had
    Install {
        vm: String,
        /// The macOS restore image
        #[arg(long, value_name = "FILE")]
        ipsw: PathBuf,
        /// Return at once and install in the background
        #[arg(long)]
        no_wait: bool,
    },
    /// Start a VM
    Start {
        vm: String,
        /// Do not open a window. `perp show` can open one later
        #[arg(long)]
        headless: bool,
    },
    /// Ask the guest to shut down
    Stop {
        vm: String,
        /// Cut the power instead. The guest can lose unsaved data
        #[arg(long, short, conflicts_with = "timeout")]
        force: bool,
        /// How long to wait for the guest
        #[arg(long, value_name = "SECONDS", default_value_t = 60)]
        timeout: u32,
    },
    /// Freeze a running VM, keeping it in memory
    Pause { vm: String },
    /// Continue a paused VM
    Resume { vm: String },
    /// Open the window of a running VM
    Show { vm: String },
    /// Connect to the serial console of a running Linux VM
    Console {
        vm: String,
        /// Print what the guest has written so far, and exit
        #[arg(long)]
        log: bool,
    },
    /// Run a program in a running Windows VM, as the user who is signed in there. It gets our
    /// input, and we end with its exit code. Windows needs the tools from their disc for it
    Exec {
        vm: String,
        /// The folder in Windows to start in, instead of the user's own
        #[arg(long, value_name = "FOLDER")]
        folder: Option<String>,
        /// Like `-- cmd /c ver`
        #[arg(required = true, last = true)]
        program: Vec<String>,
    },
    /// List the programs in a Windows VM that `perp open` can open. It may be off
    Apps {
        vm: String,
        /// Ask Windows for the list again
        #[arg(long)]
        refresh: bool,
    },
    /// Open a program or the Mac's files in a Windows VM, which starts if it is off
    Open {
        vm: String,
        /// Its name, a part of that, or its ID from `perp apps --json`. Or a file, which Windows
        /// then opens with the program it has for that
        program: String,
        /// What to open with it. Windows needs access to the Mac's files for this
        files: Vec<PathBuf>,
    },
    /// Save the state of a VM, and go back to it later
    #[command(subcommand)]
    Snapshot(Snapshot),
    /// Change a VM. A running one keeps its CPUs, memory and ISO until it starts again
    #[command(group(clap::ArgGroup::new("change").required(true).multiple(true)))]
    Set {
        vm: String,
        #[arg(long, value_name = "COUNT", group = "change")]
        cpus: Option<u32>,
        /// Memory, like 4G
        #[arg(long, value_name = "SIZE", value_parser = parse_size, group = "change")]
        memory: Option<u64>,
        /// Put an ISO in the drive
        #[arg(long, value_name = "FILE", group = "change", conflicts_with = "eject")]
        iso: Option<PathBuf>,
        /// Remove the ISO, for example after installing from it
        #[arg(long, group = "change")]
        eject: bool,
        /// Let Windows open everything on this Mac that you can open, as a network drive
        #[arg(long, value_enum, value_name = "ACCESS", group = "change")]
        mac_files: Option<Files>,
        /// Which way things that you copy may go. Windows needs the tools from their disc for it
        #[arg(long, value_enum, value_name = "WAY", group = "change")]
        clipboard: Option<Way>,
        /// Let Windows draw every pixel of a Retina screen. Without it, pictures are less sharp,
        /// and heavy 3D is faster
        #[arg(long, value_enum, value_name = "SWITCH", group = "change")]
        retina: Option<Switch>,
        /// Give every window in Windows one of its own on the Mac. Windows needs the tools from
        /// their disc for it
        #[arg(long, value_enum, value_name = "SWITCH", group = "change")]
        separate_windows: Option<Switch>,
        /// Play on the Mac what Windows plays
        #[arg(long, value_enum, value_name = "SWITCH", group = "change")]
        sound: Option<Switch>,
        /// Have the left Command key be Control in Windows, so that Command-C copies there too. The
        /// right one stays the Windows key
        #[arg(long, value_enum, value_name = "SWITCH", group = "change")]
        mac_shortcuts: Option<Switch>,
        /// Make a Mac app for each program in Windows, so that Spotlight finds them and they can be
        /// in the Dock
        #[arg(long, value_enum, value_name = "SWITCH", group = "change")]
        launchers: Option<Switch>,
    },
    /// Delete a stopped VM and its disks for good
    Delete {
        vm: String,
        /// Do not ask
        #[arg(long, short)]
        yes: bool,
    },
    /// Manage the background process
    #[command(subcommand)]
    Daemon(Daemon),
}

#[derive(Subcommand)]
pub enum Snapshot {
    /// List the saved states of a VM
    #[command(visible_alias = "ls")]
    List { vm: String },
    /// Save the state of a VM that is off. It takes a moment, and space only as things change
    Create {
        vm: String,
        /// Without one, it gets a number
        name: Option<String>,
    },
    /// Go back to a saved state. What has changed in the VM since then is lost
    Restore {
        vm: String,
        /// The name or ID of the snapshot
        snapshot: String,
        /// Do not ask
        #[arg(long, short)]
        yes: bool,
    },
    /// Delete a saved state. The present one and the others stay
    Delete {
        vm: String,
        /// The name or ID of the snapshot
        snapshot: String,
        /// Do not ask
        #[arg(long, short)]
        yes: bool,
    },
}

#[derive(Args)]
pub struct Create {
    pub name: String,
    #[arg(long, value_enum, default_value_t = Os::Linux)]
    pub os: Os,
    /// Linux and Windows: an arm64 ISO to boot from
    #[arg(long, value_name = "FILE")]
    pub iso: Option<PathBuf>,
    /// Linux and Windows: a raw disk image to start from. It is copied
    #[arg(long, value_name = "FILE")]
    pub disk_image: Option<PathBuf>,
    /// Windows: the folder of another machine, turned off, to copy with its disk and TPM
    #[arg(long, value_name = "FOLDER", conflicts_with = "disk_image")]
    pub copy_of: Option<PathBuf>,
    /// macOS: the restore image to install
    #[arg(long, value_name = "FILE", conflicts_with_all = ["iso", "disk_image", "copy_of"])]
    pub ipsw: Option<PathBuf>,
    #[arg(long, value_name = "COUNT")]
    pub cpus: Option<u32>,
    /// Memory, like 4G
    #[arg(long, value_name = "SIZE", value_parser = parse_size)]
    pub memory: Option<u64>,
    /// Size of the disk, like 64G. Space is used only as the guest fills it
    #[arg(long, value_name = "SIZE", value_parser = parse_size)]
    pub disk: Option<u64>,
    /// Size of the screen, like 1920x1200
    #[arg(long, value_name = "WxH", value_parser = parse_display)]
    pub display: Option<(u32, u32)>,
    /// Leave out the network card
    #[arg(long)]
    pub no_network: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Switch {
    On,
    Off,
}

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Os {
    Linux,
    Windows,
    Macos,
}

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Files {
    Off,
    ReadOnly,
    Full,
}

#[derive(Clone, Copy, ValueEnum)]
pub enum Way {
    Both,
    MacToGuest,
    GuestToMac,
    Off,
}

#[derive(Subcommand)]
pub enum Daemon {
    /// Show the daemon's version and how many VMs it has
    Status,
    /// Stop the daemon. Running VMs keep running
    Stop,
}

/// Parses `512M`, `4G` or `1T`. A bare number is refused, because its unit would be a guess.
fn parse_size(text: &str) -> Result<u64, String> {
    let error = || format!("{text:?} is not a size like 512M, 4G or 1T");
    let upper = text.to_ascii_uppercase();
    let upper = upper
        .strip_suffix("IB")
        .or(upper.strip_suffix('B'))
        .unwrap_or(&upper);
    let (number, unit) = upper
        .split_at_checked(upper.len().saturating_sub(1))
        .ok_or_else(error)?;
    let unit = match unit {
        "M" => MIB,
        "G" => 1024 * MIB,
        "T" => 1024 * 1024 * MIB,
        _ => return Err(error()),
    };
    if !number.bytes().all(|b| b.is_ascii_digit()) {
        return Err(error());
    }
    let number: u64 = number.parse().map_err(|_| error())?;
    number.checked_mul(unit).ok_or_else(error)
}

fn parse_display(text: &str) -> Result<(u32, u32), String> {
    text.split_once('x')
        .and_then(|(width, height)| Some((width.parse().ok()?, height.parse().ok()?)))
        .ok_or_else(|| format!("{text:?} is not a size like 1920x1200"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn arguments_are_consistent() {
        Cli::command().debug_assert();
    }

    #[test]
    fn sizes() {
        for (text, bytes) in [
            ("512M", 512 * MIB),
            ("4g", 4096 * MIB),
            ("4GB", 4096 * MIB),
            ("4GiB", 4096 * MIB),
            ("1T", 1024 * 1024 * MIB),
        ] {
            assert_eq!(parse_size(text), Ok(bytes), "{text}");
        }
        for text in [
            "",
            "G",
            "4",
            "4K",
            "-4G",
            "+4G",
            "4.5G",
            "4é",
            "99999999999999T",
        ] {
            assert!(parse_size(text).is_err(), "{text}");
        }
    }

    #[test]
    fn displays() {
        assert_eq!(parse_display("1920x1200"), Ok((1920, 1200)));
        assert!(parse_display("1920").is_err());
        assert!(parse_display("x").is_err());
    }
}
