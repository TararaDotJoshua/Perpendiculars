//! Describes the machine to firmware and Linux as a flattened device tree.

use crate::layout::*;
use std::ops::Range;
use vm_fdt::{Error, FdtWriter};

const GIC: u32 = 1;
const MSI: u32 = 2;
const APB_CLOCK: u32 = 3;

const SHARED: u32 = 0;
const PRIVATE: u32 = 1;
const LEVEL: u32 = 4;

pub struct Machine<'a> {
    pub cpus: u32,
    pub memory: u64,
    pub arguments: &'a str,
    pub initrd: Option<Range<u64>>,
    /// How much room the firmware has for its settings, if there is firmware.
    pub variables_size: Option<u64>,
    pub has_tpm: bool,
    /// Where large regions of PCI devices go, if there is room for them.
    pub high_window: Option<Range<u64>>,
}

/// Splits addresses and sizes into the 32-bit cells that make up a property.
fn cells(values: &[u64]) -> Vec<u32> {
    values
        .iter()
        .flat_map(|value| [(value >> 32) as u32, *value as u32])
        .collect()
}

pub fn build(machine: &Machine) -> Result<Vec<u8>, Error> {
    let mut fdt = FdtWriter::new()?;
    let root = fdt.begin_node("")?;
    fdt.property_string("compatible", "linux,dummy-virt")?;
    fdt.property_string("model", "Perpendiculars")?;
    fdt.property_u32("#address-cells", 2)?;
    fdt.property_u32("#size-cells", 2)?;
    fdt.property_u32("interrupt-parent", GIC)?;

    let chosen = fdt.begin_node("chosen")?;
    fdt.property_string("bootargs", machine.arguments)?;
    fdt.property_string("stdout-path", &format!("/pl011@{SERIAL:x}"))?;
    if let Some(initrd) = &machine.initrd {
        fdt.property_u64("linux,initrd-start", initrd.start)?;
        fdt.property_u64("linux,initrd-end", initrd.end)?;
    }
    fdt.end_node(chosen)?;

    let memory = fdt.begin_node(&format!("memory@{RAM:x}"))?;
    fdt.property_string("device_type", "memory")?;
    fdt.property_array_u64("reg", &[RAM, machine.memory])?;
    fdt.end_node(memory)?;

    let cpus = fdt.begin_node("cpus")?;
    fdt.property_u32("#address-cells", 1)?;
    fdt.property_u32("#size-cells", 0)?;
    for cpu in 0..machine.cpus {
        let node = fdt.begin_node(&format!("cpu@{cpu:x}"))?;
        fdt.property_string("device_type", "cpu")?;
        fdt.property_string("compatible", "arm,armv8")?;
        fdt.property_string("enable-method", "psci")?;
        fdt.property_u32("reg", cpu)?;
        fdt.end_node(node)?;
    }
    fdt.end_node(cpus)?;

    let psci = fdt.begin_node("psci")?;
    let versions = ["arm,psci-1.0", "arm,psci-0.2"].map(String::from);
    fdt.property_string_list("compatible", versions.into())?;
    fdt.property_string("method", "hvc")?;
    fdt.end_node(psci)?;

    let timer = fdt.begin_node("timer")?;
    fdt.property_string("compatible", "arm,armv8-timer")?;
    // Secure, non-secure, virtual and hypervisor timers.
    let interrupts = [13, 14, 11, 10].map(|number| [PRIVATE, number, LEVEL]);
    fdt.property_array_u32("interrupts", interrupts.as_flattened())?;
    fdt.property_null("always-on")?;
    fdt.end_node(timer)?;

    let gic = fdt.begin_node(&format!("intc@{GIC_DISTRIBUTOR:x}"))?;
    fdt.property_string("compatible", "arm,gic-v3")?;
    fdt.property_null("interrupt-controller")?;
    fdt.property_u32("#interrupt-cells", 3)?;
    fdt.property_u32("#address-cells", 2)?;
    fdt.property_u32("#size-cells", 2)?;
    fdt.property_null("ranges")?;
    fdt.property_phandle(GIC)?;
    let regions = [
        GIC_DISTRIBUTOR,
        GIC_DISTRIBUTOR_SIZE,
        GIC_REDISTRIBUTORS,
        GIC_REDISTRIBUTORS_SIZE,
    ];
    fdt.property_array_u64("reg", &regions)?;
    let msi = fdt.begin_node(&format!("v2m@{GIC_MSI_FRAME:x}"))?;
    fdt.property_string("compatible", "arm,gic-v2m-frame")?;
    fdt.property_null("msi-controller")?;
    fdt.property_array_u64("reg", &[GIC_MSI_FRAME, GIC_MSI_FRAME_SIZE])?;
    fdt.property_u32("arm,msi-base-spi", MSI_INTERRUPTS.start)?;
    fdt.property_u32("arm,msi-num-spis", MSI_INTERRUPTS.len() as u32)?;
    fdt.property_phandle(MSI)?;
    fdt.end_node(msi)?;
    fdt.end_node(gic)?;

    let clock = fdt.begin_node("apb-pclk")?;
    fdt.property_string("compatible", "fixed-clock")?;
    fdt.property_u32("#clock-cells", 0)?;
    fdt.property_u32("clock-frequency", 24_000_000)?;
    fdt.property_string("clock-output-names", "clk24mhz")?;
    fdt.property_phandle(APB_CLOCK)?;
    fdt.end_node(clock)?;

    let serial = fdt.begin_node(&format!("pl011@{SERIAL:x}"))?;
    let compatible = ["arm,pl011", "arm,primecell"].map(String::from);
    fdt.property_string_list("compatible", compatible.into())?;
    fdt.property_array_u64("reg", &[SERIAL, PERIPHERAL_SIZE])?;
    fdt.property_array_u32("interrupts", &[SHARED, SERIAL_INTERRUPT - 32, LEVEL])?;
    fdt.property_array_u32("clocks", &[APB_CLOCK, APB_CLOCK])?;
    fdt.property_string_list(
        "clock-names",
        ["uartclk", "apb_pclk"].map(String::from).into(),
    )?;
    fdt.end_node(serial)?;

    let clock = fdt.begin_node(&format!("pl031@{CLOCK:x}"))?;
    let compatible = ["arm,pl031", "arm,primecell"].map(String::from);
    fdt.property_string_list("compatible", compatible.into())?;
    fdt.property_array_u64("reg", &[CLOCK, PERIPHERAL_SIZE])?;
    fdt.property_array_u32("clocks", &[APB_CLOCK])?;
    fdt.property_string("clock-names", "apb_pclk")?;
    fdt.end_node(clock)?;

    if let Some(size) = machine.variables_size {
        let flash = fdt.begin_node(&format!("flash@{FIRMWARE:x}"))?;
        fdt.property_string("compatible", "cfi-flash")?;
        fdt.property_array_u64("reg", &[FIRMWARE, FIRMWARE_SIZE, VARIABLES, size])?;
        fdt.property_u32("bank-width", 4)?;
        fdt.end_node(flash)?;
        let config = fdt.begin_node(&format!("fw-cfg@{FIRMWARE_CONFIG:x}"))?;
        fdt.property_string("compatible", "qemu,fw-cfg-mmio")?;
        fdt.property_array_u64("reg", &[FIRMWARE_CONFIG, perp_devices::fw_cfg::SIZE])?;
        fdt.property_null("dma-coherent")?;
        fdt.end_node(config)?;
    }

    if machine.has_tpm {
        let tpm = fdt.begin_node(&format!("tpm@{TPM:x}"))?;
        // The firmware only looks for this name, and then finds out by itself that the registers
        // are those of the newer kind.
        fdt.property_string("compatible", "tcg,tpm-tis-mmio")?;
        fdt.property_array_u64("reg", &[TPM, perp_devices::tpm::SIZE])?;
        fdt.end_node(tpm)?;
    }

    let pci = fdt.begin_node(&format!("pcie@{PCI_ECAM:x}"))?;
    fdt.property_string("compatible", "pci-host-ecam-generic")?;
    fdt.property_string("device_type", "pci")?;
    fdt.property_u32("#address-cells", 3)?;
    fdt.property_u32("#size-cells", 2)?;
    fdt.property_u32("linux,pci-domain", 0)?;
    fdt.property_array_u32("bus-range", &[0, 0])?;
    fdt.property_null("dma-coherent")?;
    fdt.property_array_u64("reg", &[PCI_ECAM, PCI_ECAM_SIZE])?;
    const MEMORY_32: u32 = 0x0200_0000;
    let mut ranges = vec![MEMORY_32];
    ranges.extend(cells(&[PCI_WINDOW, PCI_WINDOW, PCI_WINDOW_SIZE]));
    if let Some(high) = &machine.high_window {
        // Not marked as prefetchable, which the firmware would ignore together with the range. Then
        // no device gets an address.
        const MEMORY_64: u32 = 0x0300_0000;
        ranges.push(MEMORY_64);
        ranges.extend(cells(&[high.start, high.start, high.end - high.start]));
    }
    fdt.property_array_u32("ranges", &ranges)?;
    fdt.property_array_u32("msi-map", &[0, MSI, 0, 0x1_0000])?;
    // Every device's first line leads to the same interrupt.
    fdt.property_u32("#interrupt-cells", 1)?;
    fdt.property_array_u32("interrupt-map-mask", &[0, 0, 0, 7])?;
    let line = [0, 0, 0, 1, GIC, 0, 0, SHARED, PCI_INTERRUPT - 32, LEVEL];
    fdt.property_array_u32("interrupt-map", &line)?;
    fdt.end_node(pci)?;

    fdt.end_node(root)?;
    fdt.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds() {
        let machine = Machine {
            cpus: 4,
            memory: 1 << 32,
            arguments: "quiet",
            initrd: Some(0..5),
            variables_size: Some(1 << 20),
            has_tpm: true,
            high_window: Some(0x2_0000_0000..0x4_0000_0000),
        };
        let fdt = build(&machine).unwrap();
        assert_eq!(fdt[..4], [0xd0, 0x0d, 0xfe, 0xed]);
        assert!(fdt.windows(6).any(|bytes| bytes == b"quiet\0"));
    }
}
