//! Puts a virtual machine together and runs it until it turns off.

use crate::agent;
use crate::front::{Front, NETWORK_PORT, Parts, Sound};
use crate::layout::*;
use crate::pace::Runners;
use crate::power::{Entry, Outcome, Power};
use crate::sharing::{self, Sharing};
use crate::tpm::TpmProcess;
use crate::vcpu::{self, Context, Shared};
use crate::{acpi, fdt};
use objc2_foundation::NSTimeZone;
use perp_agent_host::Host;
use perp_devices::flash::{self, Flash};
use perp_devices::fw_cfg::{self, FwCfg};
use perp_devices::gpu::{self, Gpu, Mode};
use perp_devices::hda::Hda;
use perp_devices::nvme::Nvme;
use perp_devices::pci::{Ecam, PciDevice, PciRoot, Window};
use perp_devices::pl011::Pl011;
use perp_devices::pl031::Pl031;
use perp_devices::ramfb::{self, RamFb};
use perp_devices::tpm::{self, Crb};
use perp_devices::usb::ncm::{Ncm, Network};
use perp_devices::usb::{UsbDevice, cdrom::CdRom, hid::Hid};
use perp_devices::virtio::{VirtioDevice, VirtioPci};
use perp_devices::xhci::Xhci;
use perp_devices::{Bus, Interrupts, disk::RawDisk};
use perp_gpu::VirglRenderer;
use perp_hv::{Access, Added, InterruptLines, Vm};
use perp_net::{Nat, Service};
use perp_sound::MacSpeakers;
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, OnceLock, Weak};
use vm_memory::{Bytes, GuestAddress, GuestMemoryMmap};

pub struct Settings {
    pub cpus: u32,
    pub memory: u64,
    pub disks: Vec<PathBuf>,
    pub iso: Option<PathBuf>,
    /// A second disc, always there.
    pub tools: Option<PathBuf>,
    pub sharing: Option<Arc<Sharing>>,
    /// Talks to the agent in the guest.
    pub agent: Option<Arc<Host>>,
    pub speakers: Arc<MacSpeakers>,
    /// Tells this machine's disks apart from others. The first ten bytes are also the serial
    /// number of the first one.
    pub disk_id: [u8; 16],
    /// The address of the guest's network adapter, if it has one.
    pub mac: Option<[u8; 6]>,
    /// The size of the picture until the guest has a graphics driver.
    pub resolution: (u32, u32),
    /// Whether there is a graphics card, for guests that have a driver for it.
    pub gpu: bool,
    /// Whether that can draw in 3D. The program needs [`perp_gpu::environment`] for this.
    pub has_renderer: bool,
    /// Whether to connect the serial port to standard input.
    pub has_terminal: bool,
    pub boot: Boot,
}

/// What the machine starts with.
pub enum Boot {
    /// Straight into a kernel, without any firmware.
    Linux {
        kernel: PathBuf,
        initrd: Option<PathBuf>,
        arguments: String,
    },
    /// UEFI, which looks for something to start on the disks and the DVD.
    Firmware {
        code: PathBuf,
        /// Where the firmware keeps its settings. Belongs to this one machine.
        variables: PathBuf,
        /// Where the TPM keeps its contents, if there is one.
        tpm: Option<PathBuf>,
    },
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Hypervisor(#[from] perp_hv::Error),
    #[error("{0}: {1}")]
    File(PathBuf, io::Error),
    #[error("{0} is not an uncompressed arm64 Linux kernel")]
    NotAKernel(PathBuf),
    #[error("{0} does not look like firmware for this machine")]
    NotFirmware(PathBuf),
    #[error("not enough memory for the guest to start")]
    TooSmall,
    #[error("cannot set up the machine: {0}")]
    Setup(Box<dyn std::error::Error + Send + Sync>),
}

fn setup(error: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> Error {
    Error::Setup(error.into())
}

struct Gic(InterruptLines, Arc<Runners>);

impl Interrupts for Gic {
    fn set_line(&self, intid: u32, level: bool) {
        // Only the sound card has a line, and the guest must fill its buffer in time.
        if intid == PCI_INTERRUPT {
            if level {
                self.1.alert();
            } else {
                self.1.answered();
            }
        }
        if let Err(error) = self.0.set_spi(intid, level) {
            eprintln!("interrupt {intid} was lost: {error}");
        }
    }

    fn send_message(&self, address: u64, data: u32) {
        // The guest chose both values, so a failure is its own mistake. The hypervisor checks
        // that they belong to the MSI frame.
        let _ = self.0.send_msi(address, data);
    }

    fn hurry(&self) {
        perp_hv::hurry();
    }
}

/// Between the guest's network adapter and the Mac.
struct Wire(Nat);

impl Network for Wire {
    fn has_room(&self) -> bool {
        self.0.has_room()
    }

    fn send(&self, frame: &[u8]) {
        self.0.send(frame);
    }

    fn flush(&self) {
        self.0.flush();
    }

    fn next_frame(&self, max: usize) -> Option<Vec<u8>> {
        self.0.next_frame(max)
    }
}

/// How many seconds the Mac's local time is ahead of UTC.
fn local_time_offset() -> i32 {
    let seconds = NSTimeZone::localTimeZone().secondsFromGMT();
    i32::try_from(seconds).unwrap_or(0)
}

/// Runs the machine once, from power-on until it turns off or resets.
/// Calls `started` once the guest is running.
pub fn run(settings: &Settings, front: &Front, started: &dyn Fn()) -> Result<Outcome, Error> {
    let size = usize::try_from(settings.memory).map_err(setup)?;
    let memory = GuestMemoryMmap::from_ranges(&[(GuestAddress(RAM), size)]).map_err(setup)?;
    let memory = Arc::new(memory);
    let entry = match &settings.boot {
        Boot::Linux { .. } => load_linux(settings, &memory)?,
        Boot::Firmware { .. } => Entry {
            address: FIRMWARE,
            argument: RAM,
        },
    };

    let mut vm = Vm::new(memory.clone())?;
    let runners = Arc::new(Runners::default());
    let interrupts: Arc<dyn Interrupts> = Arc::new(Gic(vm.create_gic(&gic())?, runners.clone()));

    let output = Box::new(io::stdout());
    let serial = Arc::new(Pl011::new(output, interrupts.clone(), SERIAL_INTERRUPT));
    // Told about frames for the guest. The controller comes later, because it owns the adapter.
    let controller: Arc<OnceLock<Weak<Xhci>>> = Arc::default();
    let on_frames = Box::new({
        let controller = controller.clone();
        move || {
            if let Some(xhci) = controller.get().and_then(Weak::upgrade) {
                xhci.wake(NETWORK_PORT);
            }
        }
    });
    let mut services: Vec<(u16, Service)> = Vec::new();
    if let Some(sharing) = settings.sharing.clone() {
        services.push((sharing::PORT, Box::new(move |stream| sharing.serve(stream))));
    }
    if let Some(host) = settings.agent.clone() {
        services.push((agent::PORT, Box::new(move |stream| host.serve(stream))));
    }
    let network = Arc::new(Wire(
        Nat::new(on_frames, services, perp_hv::hurry).map_err(setup)?,
    ));
    // The order matters to `front`.
    let mut usb: Vec<Box<dyn UsbDevice>> =
        vec![Box::new(Hid::keyboard()), Box::new(Hid::pointer())];
    if let Some(mac) = settings.mac {
        usb.push(Box::new(Ncm::new(network, mac)));
    }
    for path in settings.iso.iter().chain(&settings.tools) {
        let disc = File::open(path).and_then(RawDisk::new);
        let disc = disc.map_err(|error| Error::File(path.clone(), error))?;
        usb.push(Box::new(CdRom::new(Box::new(disc))));
    }
    let xhci = Xhci::new(memory.clone(), usb, interrupts.clone()).map_err(setup)?;
    let xhci = Arc::new(xhci);
    let _ = controller.set(Arc::downgrade(&xhci));
    let mut functions: Vec<Arc<dyn PciDevice>> = vec![xhci.clone()];
    for (i, path) in settings.disks.iter().enumerate() {
        let file = File::options().read(true).write(true).open(path);
        let disk = file
            .and_then(|file| {
                // Two guests on one disk destroy it.
                file.try_lock()
                    .map_err(|_| io::Error::other("another program is using it"))?;
                RawDisk::new(file)
            })
            .map_err(|error| Error::File(path.clone(), error))?;
        // Guests refuse a second disk with the same serial number.
        let mut id = settings.disk_id;
        id[9] = id[9].wrapping_add(i as u8);
        let nvme = Nvme::new(memory.clone(), Box::new(disk), id, interrupts.clone());
        functions.push(Arc::new(nvme.map_err(setup)?));
    }
    let gpu = if settings.gpu {
        let mode = Mode::plain(settings.resolution.0, settings.resolution.1);
        let rate = perp_gpu::refresh_rate().unwrap_or(gpu::USUAL_RATE);
        let source = settings.has_renderer.then(|| -> gpu::Source {
            let (memory, shares) = (memory.clone(), vm.shares());
            Box::new(move |finished| {
                // This runs on the graphics thread, which passes work on to other processes.
                perp_hv::hurry();
                let renderer = VirglRenderer::new(memory, Some(shares), finished)?;
                Ok(Box::new(renderer))
            })
        });
        let gpu = Gpu::new(memory.clone(), mode, rate, source).map_err(setup)?;
        Some(Arc::new(gpu))
    } else {
        None
    };
    if let Some(gpu) = &gpu {
        let function = VirtioPci::new(gpu.clone(), memory.clone(), interrupts.clone());
        functions.push(Arc::new(function));
    }
    // Last, because guests know their devices by their place.
    let speakers = settings.speakers.clone();
    let sound = Hda::new(memory.clone(), speakers, PCI_INTERRUPT, interrupts.clone());
    let sound = Arc::new(sound.map_err(setup)?);
    functions.push(sound.clone());
    let root = Arc::new(PciRoot::new(functions));

    let clock_offset = match settings.boot {
        Boot::Linux { .. } => 0,
        // For Windows, mostly.
        Boot::Firmware { .. } => local_time_offset(),
    };
    let mut bus = Bus::default();
    bus.add(SERIAL, PERIPHERAL_SIZE, serial.clone())
        .map_err(setup)?;
    bus.add(CLOCK, PERIPHERAL_SIZE, Arc::new(Pl031::new(clock_offset)))
        .map_err(setup)?;
    let shares = vm.shares();
    let ecam = Ecam::new(root.clone(), move || {
        if let Err(error) = shares.close_holes() {
            eprintln!("a device's registers may be hidden: {error}");
        }
    });
    bus.add(PCI_ECAM, PCI_ECAM_SIZE, Arc::new(ecam))
        .map_err(setup)?;
    let window = Arc::new(Window::new(root.clone(), PCI_WINDOW));
    bus.add(PCI_WINDOW, PCI_WINDOW_SIZE, window)
        .map_err(setup)?;
    let mut shared = None;
    if settings.gpu {
        // Firmware places the small regions of all devices here too.
        let high = pci_high_window(settings.memory);
        let window = Arc::new(Window::new(root, high.start));
        bus.add(high.start, high.end - high.start, window.clone())
            .map_err(setup)?;
        shared = Some(Shared {
            range: high,
            window,
            misses: AtomicU64::new(0),
        });
    }

    let screen = Arc::new(RamFb::new(memory.clone()));
    if let Boot::Firmware { .. } = &settings.boot {
        add_firmware(&mut vm, &mut bus, settings, &memory, screen.clone())?;
    }

    if settings.has_terminal {
        std::thread::spawn(move || {
            let mut buffer = [0; 256];
            while let Ok(count @ 1..) = io::stdin().read(&mut buffer) {
                serial.receive(&buffer[..count]);
            }
        });
    }

    let context = Arc::new(Context {
        bus,
        power: Arc::new(Power::new(settings.cpus)),
        runners,
        shared,
    });
    let power = context.power.clone();
    let sound = Sound {
        card: sound,
        speakers: settings.speakers.clone(),
    };
    front.attach(Parts::new(
        screen,
        gpu.clone(),
        xhci,
        sound,
        power,
        interrupts,
    ));
    context
        .power
        .start(0, entry)
        .map_err(|_| setup("the machine has no vCPU"))?;
    started();
    std::thread::scope(|scope| {
        let watcher = std::thread::Builder::new().name("vCPU pace".into());
        let watched = watcher.spawn_scoped(scope, || context.runners.watch(&context.power));
        if let Err(error) = watched {
            // Then they would hurry forever.
            eprintln!("cannot watch the vCPUs: {error}");
            context.power.stop(Outcome::Crashed);
        }
        for index in 0..settings.cpus {
            let (vm, context) = (&vm, &context);
            let thread = std::thread::Builder::new().name(format!("vCPU {index}"));
            if let Err(error) = thread.spawn_scoped(scope, move || vcpu::run(vm, context, index)) {
                eprintln!("cannot start vCPU {index}: {error}");
                context.power.stop(Outcome::Crashed);
            }
        }
    });
    front.detach();
    if let Some(gpu) = gpu {
        // The guest must not see the renderer's memory any more when the VM goes away.
        gpu.stop();
    }
    let _ = io::stdout().flush();
    Ok(context.power.outcome().unwrap_or(Outcome::Crashed))
}

/// Memory that the guest reads directly, while a device sees what it writes.
struct Shown {
    start: u64,
    memory: Arc<GuestMemoryMmap>,
    added: Added,
    access: Access,
}

impl Shown {
    fn new(vm: &mut Vm, start: u64, size: u64, access: Access) -> Result<Self, Error> {
        let memory = region(start, size)?;
        let added = vm.add_memory(memory.clone(), Access::None)?;
        Ok(Self {
            start,
            memory,
            added,
            access,
        })
    }
}

fn region(start: u64, size: u64) -> Result<Arc<GuestMemoryMmap>, Error> {
    let memory = GuestMemoryMmap::from_ranges(&[(GuestAddress(start), size as usize)]);
    memory.map(Arc::new).map_err(setup)
}

impl flash::Array for Shown {
    fn read(&self, offset: usize, data: &mut [u8]) {
        if self
            .memory
            .read_slice(data, GuestAddress(self.start + offset as u64))
            .is_err()
        {
            data.fill(0);
        }
    }

    fn write(&self, offset: usize, data: &[u8]) {
        let _ = self
            .memory
            .write_slice(data, GuestAddress(self.start + offset as u64));
    }

    fn show(&self, visible: bool) {
        let access = if visible { self.access } else { Access::None };
        if let Err(error) = self.added.set_access(access) {
            eprintln!("memory at {:#x} is out of reach: {error}", self.start);
        }
    }
}

fn add_firmware(
    vm: &mut Vm,
    bus: &mut Bus,
    settings: &Settings,
    memory: &Arc<GuestMemoryMmap>,
    screen: Arc<RamFb>,
) -> Result<(), Error> {
    let Boot::Firmware {
        code,
        variables,
        tpm,
    } = &settings.boot
    else {
        return Err(setup("there is no firmware to start"));
    };
    let contents = std::fs::read(code).map_err(|e| Error::File(code.clone(), e))?;
    if contents.is_empty() || contents.len() as u64 > FIRMWARE_SIZE {
        return Err(Error::NotFirmware(code.clone()));
    }
    let rom = region(FIRMWARE, FIRMWARE_SIZE)?;
    rom.write_slice(&contents, GuestAddress(FIRMWARE))
        .map_err(setup)?;
    vm.add_memory(rom, Access::ReadExecute)?;

    let file = File::options().read(true).write(true).open(variables);
    let file = file.map_err(|e| Error::File(variables.clone(), e))?;
    let size = file
        .metadata()
        .map_err(|e| Error::File(variables.clone(), e))?
        .len();
    if size == 0 || size > VARIABLES_MAX_SIZE || !size.is_multiple_of(flash::BLOCK as u64) {
        return Err(Error::NotFirmware(variables.clone()));
    }
    let array = Box::new(Shown::new(vm, VARIABLES, size, Access::ReadExecute)?);
    let flash = Flash::new(file, array).map_err(|e| Error::File(variables.clone(), e))?;
    bus.add(VARIABLES, size, Arc::new(flash)).map_err(setup)?;

    if let Some(state) = tpm {
        let process = TpmProcess::new(state).map_err(|e| Error::File(state.clone(), e))?;
        let page = Box::new(Shown::new(vm, TPM, tpm::SIZE, Access::Read)?);
        let registers = Crb::new(TPM, page, Box::new(process)).map_err(setup)?;
        bus.add(TPM, tpm::SIZE, Arc::new(registers))
            .map_err(setup)?;
    }

    let config = FwCfg::new(memory.clone(), settings.cpus as u16);
    let high_window = settings.gpu.then(|| pci_high_window(settings.memory));
    acpi::add_to(&config, settings.cpus, tpm.is_some(), high_window.as_ref());
    let (width, height) = settings.resolution;
    let resolution = [width.to_le_bytes(), height.to_le_bytes()].concat();
    config.add("opt/perpendiculars/resolution", resolution);
    let configure = move |file: &[u8]| screen.configure(file);
    config.add_writable(ramfb::FILE, ramfb::FILE_SIZE, Box::new(configure));
    bus.add(FIRMWARE_CONFIG, fw_cfg::SIZE, Arc::new(config))
        .map_err(setup)?;

    let machine = fdt::Machine {
        cpus: settings.cpus,
        memory: settings.memory,
        arguments: "",
        initrd: None,
        variables_size: Some(size),
        has_tpm: tpm.is_some(),
        high_window,
    };
    let tree = fdt::build(&machine).map_err(setup)?;
    memory
        .write_slice(&tree, GuestAddress(RAM))
        .map_err(|_| Error::TooSmall)
}

/// Places a Linux kernel in memory the way its boot protocol asks for.
fn load_linux(settings: &Settings, memory: &GuestMemoryMmap) -> Result<Entry, Error> {
    let Boot::Linux {
        kernel: path,
        initrd,
        arguments,
    } = &settings.boot
    else {
        return Err(setup("there is no kernel to start"));
    };
    const ALIGNMENT: u64 = 2 << 20;
    let read = |path: &PathBuf| std::fs::read(path).map_err(|e| Error::File(path.clone(), e));
    let kernel = read(path)?;
    let not_a_kernel = || Error::NotAKernel(path.clone());
    let field = |at: usize| -> Option<u64> {
        Some(u64::from_le_bytes(kernel.get(at..at + 8)?.try_into().ok()?))
    };
    if kernel.get(56..60) != Some(b"ARM\x64") {
        return Err(not_a_kernel());
    }
    let offset = field(8).ok_or_else(not_a_kernel)?;
    let size = field(16).ok_or_else(not_a_kernel)?.max(kernel.len() as u64);

    let start = RAM.checked_add(offset).ok_or_else(not_a_kernel)?;
    let after = start
        .checked_add(size)
        .and_then(|end| end.checked_next_multiple_of(ALIGNMENT));
    let tree = after.ok_or_else(not_a_kernel)?;
    memory
        .write_slice(&kernel, GuestAddress(start))
        .map_err(|_| Error::TooSmall)?;
    let initrd = match initrd {
        Some(path) => {
            let data = read(path)?;
            let start = tree + ALIGNMENT;
            memory
                .write_slice(&data, GuestAddress(start))
                .map_err(|_| Error::TooSmall)?;
            Some(start..start + data.len() as u64)
        }
        None => None,
    };
    let machine = fdt::Machine {
        cpus: settings.cpus,
        memory: settings.memory,
        arguments,
        initrd,
        variables_size: None,
        has_tpm: false,
        high_window: settings.gpu.then(|| pci_high_window(settings.memory)),
    };
    let fdt = fdt::build(&machine).map_err(setup)?;
    memory
        .write_slice(&fdt, GuestAddress(tree))
        .map_err(|_| Error::TooSmall)?;
    Ok(Entry {
        address: start,
        argument: tree,
    })
}
