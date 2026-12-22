//! A safe wrapper for Hypervisor.framework.
//!
//! The framework allows one VM per process, so [`Vm`] can exist only once. A [`Vcpu`] belongs to
//! the thread that created it. Other threads can only [`Kick`] it.
#![allow(unsafe_code)]

mod ffi;
mod haste;

pub use haste::{Haste, Thread, fast_processors, hurry};
use std::collections::{BTreeMap, BTreeSet};
use std::marker::PhantomData;
use std::ptr;
use std::sync::{Arc, Mutex, MutexGuard};
use vm_memory::{GuestAddress, GuestMemoryBackend, GuestMemoryMmap, GuestMemoryRegion};

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    #[error(
        "macOS refused access to the hypervisor; the program needs the \
         com.apple.security.hypervisor entitlement"
    )]
    Denied,
    #[error("the hypervisor is busy; a process can only have one VM")]
    Busy,
    #[error("{0} failed with hypervisor error {1:#x}")]
    Failed(&'static str, u32),
    #[error("the guest's memory map does not fit this Mac: {0}")]
    Layout(&'static str),
}

type Result<T> = std::result::Result<T, Error>;

fn check(what: &'static str, code: ffi::Return) -> Result<()> {
    match code as u32 {
        0 => Ok(()),
        0xfae9_4007 => Err(Error::Denied),
        0xfae9_4002 => Err(Error::Busy),
        code => Err(Error::Failed(what, code)),
    }
}

/// Calls a function that returns a number through a pointer.
fn query<T: Default>(
    what: &'static str,
    f: unsafe extern "C" fn(*mut T) -> ffi::Return,
) -> Result<T> {
    let mut value = T::default();
    // SAFETY: every function used here only writes one `T` through the pointer.
    check(what, unsafe { f(&mut value) })?;
    Ok(value)
}

/// An OS object that is released when dropped.
struct Object(ffi::Object);

impl Drop for Object {
    fn drop(&mut self) {
        // SAFETY: we own one reference, from a `create` function.
        unsafe { ffi::os_release(self.0) };
    }
}

/// Where the interrupt controller appears in guest memory.
#[derive(Debug, Clone)]
pub struct GicLayout {
    pub distributor: u64,
    pub redistributors: u64,
    /// Space reserved for the redistributors. How much is needed depends on the Mac.
    pub redistributors_size: u64,
    pub msi_frame: u64,
    pub msi_intids: std::ops::Range<u32>,
}

/// What the guest itself may do with a piece of memory. Anything else reaches us as an
/// [`Exit::Exception`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    None,
    Read,
    ReadExecute,
    Full,
}

impl Access {
    fn flags(self) -> u64 {
        match self {
            Self::None => 0,
            Self::Read => 0b001,
            Self::ReadExecute => 0b101,
            Self::Full => 0b111,
        }
    }
}

/// Memory that was added with [`Vm::add_memory`].
#[derive(Debug, Clone, Copy)]
pub struct Added {
    start: u64,
    size: usize,
}

impl Added {
    pub fn set_access(self, access: Access) -> Result<()> {
        // SAFETY: only changes what the guest may do with memory that is mapped already.
        check("protecting memory", unsafe {
            ffi::hv_vm_protect(self.start, self.size, access.flags())
        })
    }
}

/// Memory from elsewhere that the guest may see, such as the graphics driver's.
///
/// # Safety
///
/// The memory has to stay where it is, readable and writable, until this is dropped. Whoever
/// else uses it has to expect that it changes at any time.
pub unsafe trait HostMemory: Send + Sync {
    /// A multiple of the Mac's page size. The length is one of 4 KiB.
    fn address(&self) -> *mut u8;
    fn len(&self) -> usize;
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Shows memory to the guest while it runs. Exists only once there is a VM.
#[derive(Clone)]
pub struct Shares {
    max_address: u64,
    places: Arc<Places>,
}

/// Where the guest sees shared memory, and where it only thinks so.
struct Places {
    taken: Mutex<Taken>,
    /// What the guest gets where shared memory is gone.
    nothing: GuestMemoryMmap,
}

#[derive(Default)]
struct Taken {
    /// The start and size of what is there.
    shares: BTreeMap<u64, usize>,
    /// Pages that show `nothing`.
    holes: BTreeSet<u64>,
}

/// The guest's page size, and the Mac's.
const PAGE: usize = 4 << 10;
const HOST_PAGE: usize = 16 << 10;
/// More than this many holes at once are not worth keeping.
const MOST_HOLES: usize = 4096;

impl Places {
    fn new() -> Result<Self> {
        let nothing = GuestMemoryMmap::from_ranges(&[(GuestAddress(0), HOST_PAGE)]);
        Ok(Self {
            taken: Mutex::default(),
            nothing: nothing.map_err(|_| Error::Layout("no memory is left"))?,
        })
    }

    fn lock(&self) -> MutexGuard<'_, Taken> {
        self.taken
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Lets the guest use memory of no importance at `address`, if nothing else is there.
    fn fill(&self, address: u64) -> Result<()> {
        let page = address & !(PAGE as u64 - 1);
        let mut taken = self.lock();
        let below = taken.shares.range(..=page).next_back();
        // It may have appeared since the guest failed to use it.
        if below.is_some_and(|(start, len)| page - start < *len as u64)
            || taken.holes.contains(&page)
        {
            return Ok(());
        }
        if taken.holes.len() >= MOST_HOLES {
            taken.close_holes()?;
        }
        let nothing = self
            .nothing
            .get_host_address(GuestAddress(0))
            .map_err(|_| Error::Layout("a region has no address"))?;
        // SAFETY: the memory is ours and only used for this. `Vm` keeps it until the VM is gone.
        check("filling a hole", unsafe {
            ffi::hv_vm_map(nothing.cast(), page, PAGE, Access::Full.flags())
        })?;
        taken.holes.insert(page);
        Ok(())
    }
}

impl Taken {
    fn close_holes(&mut self) -> Result<()> {
        while let Some(page) = self.holes.first().copied() {
            // SAFETY: only takes away what `fill` mapped.
            check("closing a hole", unsafe { ffi::hv_vm_unmap(page, PAGE) })?;
            self.holes.remove(&page);
        }
        Ok(())
    }
}

impl Shares {
    /// Takes back what [`Vm::fill_hole`] has put anywhere, because something else may be there now.
    pub fn close_holes(&self) -> Result<()> {
        self.places.lock().close_holes()
    }

    /// Lets the guest use `memory` at `address`, until the result is dropped.
    pub fn add(&self, address: u64, memory: Box<dyn HostMemory>) -> Result<Share> {
        let len = memory.len();
        let end = address.checked_add(len as u64);
        if len == 0 || end.is_none_or(|end| end > self.max_address) {
            return Err(Error::Layout("shared memory lies outside of the guest"));
        }
        let mut taken = self.places.lock();
        taken.close_holes()?;
        // SAFETY: the memory stays valid until it is dropped, and `Share` unmaps it before that.
        check("sharing memory", unsafe {
            ffi::hv_vm_map(memory.address().cast(), address, len, Access::Full.flags())
        })?;
        taken.shares.insert(address, len);
        drop(taken);
        Ok(Share {
            address,
            memory: Some(memory),
            places: self.places.clone(),
        })
    }
}

/// Memory that the guest can use for as long as this exists.
pub struct Share {
    address: u64,
    memory: Option<Box<dyn HostMemory>>,
    places: Arc<Places>,
}

impl Drop for Share {
    fn drop(&mut self) {
        let Some(memory) = self.memory.take() else {
            return;
        };
        let mut taken = self.places.lock();
        // SAFETY: only takes away what `Shares::add` mapped.
        let code = unsafe { ffi::hv_vm_unmap(self.address, memory.len()) };
        if code != 0 {
            // The guest may still reach it, so it must never be used for anything else.
            std::mem::forget(memory);
        } else {
            taken.shares.remove(&self.address);
        }
    }
}

pub struct Vm {
    max_address: u64,
    /// Keeps everything mapped for as long as the guest can reach it. RAM comes first.
    memories: Vec<Arc<GuestMemoryMmap>>,
    places: Arc<Places>,
}

impl Vm {
    /// Creates the VM of this process with `memory` as its RAM.
    pub fn new(memory: Arc<GuestMemoryMmap>) -> Result<Self> {
        let max_bits = query(
            "reading the address size",
            ffi::hv_vm_config_get_max_ipa_size,
        )?;
        // SAFETY: `config` is a live object, and the setters only take plain values.
        unsafe {
            let config = Object(ffi::hv_vm_config_create());
            check(
                "setting the address size",
                ffi::hv_vm_config_set_ipa_size(config.0, max_bits),
            )?;
            // PCI devices and firmware use 4 KiB pages, whatever the Mac uses.
            check(
                "setting the page size",
                ffi::hv_vm_config_set_ipa_granule(config.0, ffi::IPA_GRANULE_4KB),
            )?;
            check("creating the VM", ffi::hv_vm_create(config.0))?;
        }
        let mut vm = Self {
            max_address: 1 << max_bits,
            memories: Vec::new(),
            places: Arc::new(Places::new()?),
        };
        vm.map(memory, Access::Full)?;
        Ok(vm)
    }

    /// Adds memory other than RAM, such as firmware. It has to be a single region.
    pub fn add_memory(&mut self, memory: Arc<GuestMemoryMmap>, access: Access) -> Result<Added> {
        if memory.num_regions() != 1 {
            return Err(Error::Layout("only one region can be added at a time"));
        }
        let start = memory.iter().map(|region| region.start_addr().0).next();
        let size = memory.iter().map(|region| region.len() as usize).next();
        let added = Added {
            start: start.unwrap_or_default(),
            size: size.unwrap_or_default(),
        };
        self.map(memory, access)?;
        Ok(added)
    }

    fn map(&mut self, memory: Arc<GuestMemoryMmap>, access: Access) -> Result<()> {
        // Kept even if something fails below, as a part may be mapped by then.
        self.memories.push(memory.clone());
        for region in memory.iter() {
            let host = memory
                .get_host_address(region.start_addr())
                .map_err(|_| Error::Layout("a region has no address"))?;
            let end = region.start_addr().0.checked_add(region.len());
            if end.is_none_or(|end| end > self.max_address) {
                return Err(Error::Layout(
                    "memory lies beyond the largest guest address",
                ));
            }
            // SAFETY: the region is `len` bytes of our own memory, and `self.memories` keeps it
            // mapped until after the VM is destroyed. All host access goes through `vm-memory`,
            // which expects the guest to change it at any time.
            check("mapping memory", unsafe {
                ffi::hv_vm_map(
                    host.cast(),
                    region.start_addr().0,
                    region.len() as usize,
                    access.flags(),
                )
            })?;
        }
        Ok(())
    }

    pub fn shares(&self) -> Shares {
        Shares {
            max_address: self.max_address,
            places: self.places.clone(),
        }
    }

    /// For a guest that uses shared memory which is gone. On a real computer nothing happens then,
    /// so this puts memory of no importance there until something else needs the place. The guest
    /// has to try again.
    pub fn fill_hole(&self, address: u64) -> Result<()> {
        self.places.fill(address)
    }

    /// Adds a GICv3 with a GICv2m frame for MSIs. Must happen before the first vCPU is created.
    pub fn create_gic(&self, layout: &GicLayout) -> Result<InterruptLines> {
        let needed = query("sizing the GIC", ffi::hv_gic_get_redistributor_region_size)? as u64;
        if needed > layout.redistributors_size {
            return Err(Error::Layout("no room for the GIC's redistributors"));
        }
        // SAFETY: `config` is a live object, and the setters only take plain values.
        unsafe {
            let config = Object(ffi::hv_gic_config_create());
            let set = "configuring the GIC";
            check(
                set,
                ffi::hv_gic_config_set_distributor_base(config.0, layout.distributor),
            )?;
            check(
                set,
                ffi::hv_gic_config_set_redistributor_base(config.0, layout.redistributors),
            )?;
            check(
                set,
                ffi::hv_gic_config_set_msi_region_base(config.0, layout.msi_frame),
            )?;
            check(
                set,
                ffi::hv_gic_config_set_msi_interrupt_range(
                    config.0,
                    layout.msi_intids.start,
                    layout.msi_intids.len() as u32,
                ),
            )?;
            check("creating the GIC", ffi::hv_gic_create(config.0))?;
        }
        Ok(InterruptLines(()))
    }
}

impl Drop for Vm {
    fn drop(&mut self) {
        // Fails while vCPUs exist. Then the memory must stay mapped, so leak it.
        // SAFETY: takes no arguments.
        if unsafe { ffi::hv_vm_destroy() } != 0 {
            std::mem::forget(std::mem::take(&mut self.memories));
            std::mem::forget(self.places.clone());
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct GicInfo {
    pub distributor_size: u64,
    pub redistributors_size: u64,
    pub msi_frame_size: u64,
    pub spis: (u32, u32),
    pub max_vcpus: u32,
}

/// What the interrupt controller looks like on this Mac.
pub fn gic_info() -> Result<GicInfo> {
    let (mut base, mut count) = (0, 0);
    // SAFETY: writes two numbers through valid pointers.
    check("reading the SPI range", unsafe {
        ffi::hv_gic_get_spi_interrupt_range(&mut base, &mut count)
    })?;
    let what = "sizing the GIC";
    Ok(GicInfo {
        distributor_size: query(what, ffi::hv_gic_get_distributor_size)? as u64,
        redistributors_size: query(what, ffi::hv_gic_get_redistributor_region_size)? as u64,
        msi_frame_size: query(what, ffi::hv_gic_get_msi_region_size)? as u64,
        spis: (base, count),
        max_vcpus: query("counting vCPUs", ffi::hv_vm_get_max_vcpu_count)?,
    })
}

/// Raises interrupts. Exists only once there is a GIC.
#[derive(Debug, Clone, Copy)]
pub struct InterruptLines(());

impl InterruptLines {
    pub fn set_spi(self, intid: u32, level: bool) -> Result<()> {
        // SAFETY: takes plain values and rejects bad ones.
        check("raising an interrupt", unsafe {
            ffi::hv_gic_set_spi(intid, level)
        })
    }

    pub fn send_msi(self, address: u64, intid: u32) -> Result<()> {
        // SAFETY: takes plain values and rejects bad ones.
        check("sending an MSI", unsafe {
            ffi::hv_gic_send_msi(address, intid)
        })
    }
}

/// A system register, as `op0, op1, CRn, CRm, op2`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SysReg(pub u16);

impl SysReg {
    pub const fn new(op0: u16, op1: u16, crn: u16, crm: u16, op2: u16) -> Self {
        Self(op0 << 14 | op1 << 11 | crn << 7 | crm << 3 | op2)
    }

    pub const MPIDR_EL1: Self = Self::new(3, 0, 0, 0, 5);
    pub const ID_AA64DFR0_EL1: Self = Self::new(3, 0, 0, 5, 0);
    pub const ESR_EL1: Self = Self::new(3, 0, 5, 2, 0);
    pub const FAR_EL1: Self = Self::new(3, 0, 6, 0, 0);
    pub const ELR_EL1: Self = Self::new(3, 0, 4, 0, 1);
    pub const SCTLR_EL1: Self = Self::new(3, 0, 1, 0, 0);
}

#[derive(Debug, Clone, Copy)]
pub enum Exit {
    /// Somebody used [`Kick`].
    Kicked,
    /// The guest did something that the hypervisor does not handle itself.
    Exception {
        syndrome: u64,
        virtual_address: u64,
        physical_address: u64,
    },
    VirtualTimer,
    Unknown(u32),
}

pub struct Vcpu {
    id: u64,
    exit: *const ffi::Exit,
    /// Hypervisor.framework ties a vCPU to its thread.
    _not_send: PhantomData<*const ()>,
}

/// The Mac's clock, in the ticks of the guest's.
pub fn now() -> u64 {
    // SAFETY: only reads a counter.
    unsafe { ffi::mach_absolute_time() }
}

impl Vcpu {
    /// Creates a vCPU that belongs to the current thread.
    pub fn new(_vm: &Vm) -> Result<Self> {
        let (mut id, mut exit) = (0, ptr::null());
        // SAFETY: both pointers are valid, and a null configuration means the default one.
        check("creating a vCPU", unsafe {
            ffi::hv_vcpu_create(&mut id, &mut exit, ptr::null_mut())
        })?;
        Ok(Self {
            id,
            exit,
            _not_send: PhantomData,
        })
    }

    pub fn kick(&self) -> Kick {
        Kick(self.id)
    }

    /// How far the guest's clock is behind [`now`].
    pub fn set_clock_offset(&mut self, ticks: u64) -> Result<()> {
        // SAFETY: we are on the vCPU's thread, as it is not `Send`.
        check("setting the clock", unsafe {
            ffi::hv_vcpu_set_vtimer_offset(self.id, ticks)
        })
    }

    /// Runs the guest until something needs attention.
    pub fn run(&mut self) -> Result<Exit> {
        // SAFETY: we are on the vCPU's thread, as it is not `Send`.
        check("running a vCPU", unsafe { ffi::hv_vcpu_run(self.id) })?;
        // SAFETY: the framework keeps this valid as long as the vCPU, and only writes to it
        // during `hv_vcpu_run`.
        let exit = unsafe { *self.exit };
        Ok(match exit.reason {
            ffi::EXIT_CANCELED => Exit::Kicked,
            ffi::EXIT_EXCEPTION => Exit::Exception {
                syndrome: exit.syndrome,
                virtual_address: exit.virtual_address,
                physical_address: exit.physical_address,
            },
            ffi::EXIT_VTIMER => Exit::VirtualTimer,
            other => Exit::Unknown(other),
        })
    }

    /// Reads `Xn`. Register 31 is the zero register.
    pub fn x(&self, n: u8) -> Result<u64> {
        if n >= 31 { Ok(0) } else { self.reg(n.into()) }
    }

    pub fn set_x(&mut self, n: u8, value: u64) -> Result<()> {
        if n >= 31 {
            Ok(())
        } else {
            self.set_reg(n.into(), value)
        }
    }

    pub fn pc(&self) -> Result<u64> {
        self.reg(ffi::REG_PC)
    }

    pub fn set_pc(&mut self, value: u64) -> Result<()> {
        self.set_reg(ffi::REG_PC, value)
    }

    pub fn set_cpsr(&mut self, value: u64) -> Result<()> {
        self.set_reg(ffi::REG_CPSR, value)
    }

    pub fn sys_reg(&self, reg: SysReg) -> Result<u64> {
        let mut value = 0;
        // SAFETY: on the vCPU's thread, with a valid pointer. Unknown registers are rejected.
        check("reading a system register", unsafe {
            ffi::hv_vcpu_get_sys_reg(self.id, reg.0, &mut value)
        })?;
        Ok(value)
    }

    pub fn set_sys_reg(&mut self, reg: SysReg, value: u64) -> Result<()> {
        // SAFETY: on the vCPU's thread. Unknown registers are rejected.
        check("writing a system register", unsafe {
            ffi::hv_vcpu_set_sys_reg(self.id, reg.0, value)
        })
    }

    fn reg(&self, reg: u32) -> Result<u64> {
        let mut value = 0;
        // SAFETY: on the vCPU's thread, with a valid register and pointer.
        check("reading a register", unsafe {
            ffi::hv_vcpu_get_reg(self.id, reg, &mut value)
        })?;
        Ok(value)
    }

    fn set_reg(&mut self, reg: u32, value: u64) -> Result<()> {
        // SAFETY: on the vCPU's thread, with a valid register.
        check("writing a register", unsafe {
            ffi::hv_vcpu_set_reg(self.id, reg, value)
        })
    }
}

impl Drop for Vcpu {
    fn drop(&mut self) {
        // SAFETY: on the vCPU's thread, and nothing uses the vCPU afterwards.
        unsafe { ffi::hv_vcpu_destroy(self.id) };
    }
}

/// Makes a vCPU leave the guest, from any thread.
#[derive(Debug, Clone, Copy)]
pub struct Kick(u64);

impl Kick {
    pub fn kick(self) {
        // Fails if the vCPU is gone already, which is as good.
        // SAFETY: passes one valid element.
        unsafe { ffi::hv_vcpus_exit(&self.0, 1) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_registers_use_apples_encoding() {
        // Values from hv_vcpu_types.h.
        assert_eq!(SysReg::MPIDR_EL1.0, 0xc005);
        assert_eq!(SysReg::ID_AA64DFR0_EL1.0, 0xc028);
        assert_eq!(SysReg::SCTLR_EL1.0, 0xc080);
        assert_eq!(SysReg::new(3, 3, 14, 3, 1).0, 0xdf19);
    }
}
