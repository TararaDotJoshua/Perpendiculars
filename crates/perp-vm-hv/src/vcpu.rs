//! Runs one vCPU and handles whatever the hypervisor cannot do itself.

use crate::pace::Runners;
use crate::power::{Outcome, Power};
use crate::psci::{self, Answer};
use perp_devices::Bus;
use perp_devices::pci::Window;
use perp_hv::{Error, Exit, SysReg, Vcpu, Vm};
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// EL1 with its own stack, and all interrupts masked.
const BOOT_STATE: u64 = 0x3c5;

pub struct Context {
    pub bus: Bus,
    pub power: Arc<Power>,
    pub runners: Arc<Runners>,
    /// Where the graphics card shares its memory, if there is one.
    pub shared: Option<Shared>,
}

pub struct Shared {
    pub range: Range<u64>,
    pub window: Arc<Window>,
    /// How often the guest used memory there that is gone.
    pub misses: AtomicU64,
}

impl Shared {
    /// Whether the guest expects memory there that is gone, or not there yet.
    fn is_missed(&self, address: u64) -> bool {
        self.range.contains(&address) && !self.window.is_used(address)
    }

    fn report(&self, address: u64, pc: u64) {
        const MOST: u64 = 20;
        if self.misses.fetch_add(1, Ordering::Relaxed) < MOST {
            eprintln!("the guest used graphics memory at {address:#x} that is gone, from {pc:#x}");
        }
    }
}

/// The body of a vCPU's thread.
pub fn run(vm: &Vm, context: &Arc<Context>, index: u32) {
    if let Err(error) = try_run(vm, context, index) {
        eprintln!("vCPU {index} stopped: {error}");
        context.power.stop(Outcome::Crashed);
    }
}

#[derive(Debug, thiserror::Error)]
enum Stop {
    #[error(transparent)]
    Hypervisor(#[from] Error),
    #[error("the guest did something unsupported at {pc:#x}: {what} (syndrome {syndrome:#x})")]
    Unsupported {
        what: String,
        syndrome: u64,
        pc: u64,
    },
}

fn try_run(vm: &Vm, context: &Context, index: u32) -> Result<(), Stop> {
    // One after the other, so that the interrupt controller numbers them in order.
    if !context.power.wait_for_registered(index as usize) {
        return Ok(());
    }
    let mut vcpu = Vcpu::new(vm)?;
    vcpu.set_sys_reg(SysReg::MPIDR_EL1, 1 << 31 | u64::from(index))?;
    announce_performance_unit(&mut vcpu)?;
    context.runners.join();
    context.power.register(vcpu.kick());
    let first_sctlr = vcpu.sys_reg(SysReg::SCTLR_EL1)?;

    while let Some(entry) = context.power.wait_for_start(index) {
        // A vCPU that was on before starts again with its caches and address translation off.
        vcpu.set_sys_reg(SysReg::SCTLR_EL1, first_sctlr)?;
        vcpu.set_cpsr(BOOT_STATE)?;
        vcpu.set_pc(entry.address)?;
        vcpu.set_x(0, entry.argument)?;
        run_until_off(vm, &mut vcpu, context, index)?;
        context.power.turned_off(index);
    }
    Ok(())
}

/// Windows does not start without the processor's performance counters. macOS provides them, but
/// only if the identification register says that they are there.
fn announce_performance_unit(vcpu: &mut Vcpu) -> Result<(), Error> {
    const FIELD: u64 = 0xf << 8;
    const VERSION_3: u64 = 1 << 8;
    let features = vcpu.sys_reg(SysReg::ID_AA64DFR0_EL1)?;
    vcpu.set_sys_reg(SysReg::ID_AA64DFR0_EL1, features & !FIELD | VERSION_3)
}

fn run_until_off(vm: &Vm, vcpu: &mut Vcpu, context: &Context, index: u32) -> Result<(), Stop> {
    let mut missed = 0;
    while let Some(paused) = context.power.wait_to_run() {
        if paused != missed {
            vcpu.set_clock_offset(paused)?;
            missed = paused;
        }
        let (syndrome, address) = match vcpu.run()? {
            Exit::Exception {
                syndrome,
                physical_address,
                ..
            } => (syndrome, physical_address),
            // The machine stops or pauses, or somebody wants a report.
            Exit::Kicked => {
                if context.power.should_report(index) {
                    let last = [SysReg::ESR_EL1, SysReg::ELR_EL1, SysReg::FAR_EL1];
                    let [syndrome, from, address] = last.map(|reg| vcpu.sys_reg(reg));
                    eprintln!(
                        "vCPU {index} is at {:#x}; its last exception was {:#x} at {:#x}, \
                         address {:#x}",
                        vcpu.pc()?,
                        syndrome?,
                        from?,
                        address?
                    );
                }
                continue;
            }
            // The timer interrupts through the GIC.
            Exit::VirtualTimer => continue,
            Exit::Unknown(reason) => {
                return Err(unsupported(vcpu, format!("exit reason {reason}"), 0));
            }
        };
        const WAIT: u64 = 0x01;
        const HYPERVISOR_CALL: u64 = 0x16;
        const SECURE_MONITOR_CALL: u64 = 0x17;
        const SYSTEM_REGISTER: u64 = 0x18;
        const DATA_ABORT: u64 = 0x24;
        match syndrome >> 26 & 0x3f {
            WAIT => {
                std::thread::yield_now();
                skip_instruction(vcpu)?;
            }
            call @ (HYPERVISOR_CALL | SECURE_MONITOR_CALL) => {
                if call == SECURE_MONITOR_CALL {
                    skip_instruction(vcpu)?;
                }
                let arguments = [vcpu.x(0)?, vcpu.x(1)?, vcpu.x(2)?, vcpu.x(3)?];
                match psci::call(&context.power, arguments) {
                    Answer::Return(value) => vcpu.set_x(0, value)?,
                    Answer::Leave => return Ok(()),
                }
            }
            SYSTEM_REGISTER => {
                access_register(vcpu, syndrome)?;
                skip_instruction(vcpu)?;
            }
            DATA_ABORT => {
                if let Some(shared) = &context.shared
                    && shared.is_missed(address)
                {
                    shared.report(address, vcpu.pc()?);
                    // Then it tries again.
                    vm.fill_hole(address)?;
                    // Another vCPU may have put a device there in the meantime.
                    if !shared.is_missed(address) {
                        vm.shares().close_holes()?;
                    }
                    continue;
                }
                access_device(vcpu, &context.bus, syndrome, address)?;
                skip_instruction(vcpu)?;
            }
            class => {
                let what = format!("exception class {class:#x} at address {address:#x}");
                return Err(unsupported(vcpu, what, syndrome));
            }
        }
    }
    Ok(())
}

fn unsupported(vcpu: &Vcpu, what: String, syndrome: u64) -> Stop {
    Stop::Unsupported {
        what,
        syndrome,
        pc: vcpu.pc().unwrap_or(0),
    }
}

fn skip_instruction(vcpu: &mut Vcpu) -> Result<(), Error> {
    vcpu.set_pc(vcpu.pc()?.wrapping_add(4))
}

/// A load or store, as the processor describes it.
#[derive(Debug, PartialEq, Eq)]
struct Access {
    register: u8,
    size: usize,
    write: bool,
    sign_extend: bool,
    wide: bool,
}

impl Access {
    /// Returns nothing if the processor could not describe the instruction.
    fn decode(syndrome: u64) -> Option<Self> {
        let bit = |n: u32| syndrome >> n & 1 != 0;
        bit(24).then(|| Self {
            register: (syndrome >> 16 & 0x1f) as u8,
            size: 1 << (syndrome >> 22 & 0b11),
            write: bit(6),
            sign_extend: bit(21),
            wide: bit(15),
        })
    }

    /// What the register holds after a load of `raw`.
    fn extend(&self, raw: u64) -> u64 {
        if !self.sign_extend {
            return raw;
        }
        let unused = 64 - 8 * self.size as u32;
        let value = ((raw << unused) as i64 >> unused) as u64;
        if self.wide {
            value
        } else {
            value & 0xffff_ffff
        }
    }
}

fn access_device(vcpu: &mut Vcpu, bus: &Bus, syndrome: u64, address: u64) -> Result<(), Stop> {
    const CACHE_MAINTENANCE: u64 = 1 << 8;
    if syndrome & CACHE_MAINTENANCE != 0 {
        return Ok(());
    }
    let Some(access) = Access::decode(syndrome) else {
        let what = format!("an unusual access to {address:#x}");
        return Err(unsupported(vcpu, what, syndrome));
    };
    let mut data = [0; 8];
    if access.write {
        data = vcpu.x(access.register)?.to_le_bytes();
        // Nothing there: the write is lost.
        let _ = bus.write(address, &data[..access.size]);
    } else {
        // Nothing there: reads as zero.
        let _ = bus.read(address, &mut data[..access.size]);
        vcpu.set_x(access.register, access.extend(u64::from_le_bytes(data)))?;
    }
    Ok(())
}

/// Registers that the hypervisor leaves to us. None of them matter to how a guest runs: they are
/// about debugging and performance counters, so they read as zero and ignore writes.
fn access_register(vcpu: &mut Vcpu, syndrome: u64) -> Result<(), Stop> {
    let field = |shift: u32, bits: u32| (syndrome >> shift & ((1 << bits) - 1)) as u16;
    let (op0, op1, crn, crm, op2) = (
        field(20, 2),
        field(14, 3),
        field(10, 4),
        field(1, 4),
        field(17, 3),
    );
    let is_debug = op0 == 2;
    let is_performance = op0 == 3 && matches!((op1, crn), (3, 9 | 14) | (0, 9));
    if !is_debug && !is_performance {
        let what = format!("system register {op0}_{op1}_c{crn}_c{crm}_{op2}");
        return Err(unsupported(vcpu, what, syndrome));
    }
    let is_read = syndrome & 1 != 0;
    if is_read {
        vcpu.set_x(field(5, 5) as u8, 0)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_loads_and_stores() {
        // ldrsb w3: valid, one byte, signed, register 3, 32 bits.
        let load = Access::decode(1 << 24 | 1 << 21 | 3 << 16).unwrap();
        assert_eq!((load.register, load.size, load.write), (3, 1, false));
        assert_eq!(load.extend(0x80), 0xffff_ff80);
        let load = Access {
            size: 4,
            wide: true,
            ..load
        };
        assert_eq!(load.extend(0x8000_0000), 0xffff_ffff_8000_0000);
        let store = Access::decode(1 << 24 | 3 << 22 | 31 << 16 | 1 << 6).unwrap();
        assert_eq!((store.register, store.size, store.write), (31, 8, true));
        assert_eq!(Access::decode(0), None);
    }
}
