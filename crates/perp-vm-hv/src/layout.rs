//! Where everything is in guest physical memory.
//!
//! This follows QEMU's "virt" machine, because the open firmware for virtual Arm machines expects
//! its fixed addresses. The one difference is the redistributors: Hypervisor.framework always
//! reserves room for its maximum number of vCPUs, which does not fit in QEMU's place for them.

use perp_hv::GicLayout;
use std::ops::Range;

/// The firmware, which the guest cannot change, and after it the settings that it keeps.
pub const FIRMWARE: u64 = 0;
pub const FIRMWARE_SIZE: u64 = 0x0400_0000;
pub const VARIABLES: u64 = 0x0400_0000;
pub const VARIABLES_MAX_SIZE: u64 = 0x0400_0000;

pub const GIC_DISTRIBUTOR: u64 = 0x0800_0000;
pub const GIC_DISTRIBUTOR_SIZE: u64 = 0x1_0000;
pub const GIC_MSI_FRAME: u64 = 0x0802_0000;
pub const GIC_MSI_FRAME_SIZE: u64 = 0x1_0000;
pub const GIC_REDISTRIBUTORS: u64 = 0x0a00_0000;
pub const GIC_REDISTRIBUTORS_SIZE: u64 = 0x0200_0000;

pub const SERIAL: u64 = 0x0900_0000;
pub const CLOCK: u64 = 0x0901_0000;
pub const FIRMWARE_CONFIG: u64 = 0x0902_0000;
pub const PERIPHERAL_SIZE: u64 = 0x1000;

pub const TPM: u64 = 0x0c00_0000;

pub const PCI_WINDOW: u64 = 0x1000_0000;
pub const PCI_WINDOW_SIZE: u64 = 0x2eff_0000;
pub const PCI_ECAM: u64 = 0x3f00_0000;
pub const PCI_ECAM_SIZE: u64 = perp_devices::pci::ECAM_BUS_SIZE;

pub const RAM: u64 = 0x4000_0000;

/// Room for regions of PCI devices that are too large for the first window.
pub const PCI_HIGH_WINDOW_SIZE: u64 = 2 * perp_devices::gpu::SHARED_SIZE;

/// Where that is: after the RAM.
pub fn pci_high_window(memory: u64) -> Range<u64> {
    let start = (RAM + memory).next_multiple_of(PCI_HIGH_WINDOW_SIZE);
    start..start + PCI_HIGH_WINDOW_SIZE
}

/// Interrupt numbers as the GIC counts them. Shared ones start at 32.
pub const SERIAL_INTERRUPT: u32 = 33;
pub const POWER_BUTTON_INTERRUPT: u32 = 34;
/// For PCI devices whose drivers want a line instead of messages. They share it.
pub const PCI_INTERRUPT: u32 = 35;
pub const PERFORMANCE_INTERRUPT: u32 = 23;
pub const MSI_INTERRUPTS: Range<u32> = 256..768;

pub fn gic() -> GicLayout {
    GicLayout {
        distributor: GIC_DISTRIBUTOR,
        redistributors: GIC_REDISTRIBUTORS,
        redistributors_size: GIC_REDISTRIBUTORS_SIZE,
        msi_frame: GIC_MSI_FRAME,
        msi_intids: MSI_INTERRUPTS,
    }
}
