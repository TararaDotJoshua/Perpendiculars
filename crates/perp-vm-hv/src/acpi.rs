//! Describes the machine to Windows, and to Linux when it starts through firmware.
//!
//! The firmware fetches the tables, places them in memory, and follows a small script of ours to
//! fill in their addresses and checksums.

use crate::layout::*;
use acpi_tables::aml::*;
use acpi_tables::{Aml, sdt::Sdt};
use perp_devices::fw_cfg::FwCfg;
use std::ops::Range;

const OEM: [u8; 6] = *b"PERPEN";
const OEM_TABLE: [u8; 8] = *b"PERPENVM";
const HEADER: usize = 36;

const TABLES_FILE: &str = "etc/acpi/tables";
const POINTER_FILE: &str = "etc/acpi/rsdp";

/// Offers the tables to the firmware.
/// `high_window` is where large regions of PCI devices go, if there is room for them.
pub fn add_to(config: &FwCfg, cpus: u32, has_tpm: bool, high_window: Option<&Range<u64>>) {
    let (tables, pointer, script) = build(cpus, has_tpm, high_window);
    config.add(TABLES_FILE, tables);
    config.add(POINTER_FILE, pointer);
    config.add("etc/table-loader", script);
}

type Files = (Vec<u8>, Vec<u8>, Vec<u8>);

fn build(cpus: u32, has_tpm: bool, high_window: Option<&Range<u64>>) -> Files {
    let mut set = Set::default();
    let dsdt = set.add(table(b"DSDT", 2, &devices(cpus, has_tpm, high_window)));
    let fadt = set.add(fadt());
    set.point(fadt + 140, dsdt);
    let mut others = vec![fadt, set.add(madt(cpus)), set.add(gtdt()), set.add(mcfg())];
    if has_tpm {
        others.push(set.add(tpm2()));
    }
    let xsdt = set.add(table(b"XSDT", 1, &vec![0; 8 * others.len()]));
    for (i, other) in others.into_iter().enumerate() {
        set.point(xsdt + HEADER + 8 * i, other);
    }
    set.finish(xsdt)
}

/// The tables one after the other, and what the firmware has to do to them.
#[derive(Default)]
struct Set {
    tables: Vec<u8>,
    starts: Vec<usize>,
    pointers: Vec<usize>,
}

impl Set {
    /// Returns where the table starts.
    fn add(&mut self, table: Vec<u8>) -> usize {
        self.tables
            .resize(self.tables.len().next_multiple_of(16), 0);
        let start = self.tables.len();
        self.starts.push(start);
        self.tables.extend(table);
        start
    }

    /// Makes the 64-bit pointer at `at` point to `target`. The firmware adds the actual address.
    fn point(&mut self, at: usize, target: usize) {
        self.tables[at..at + 8].copy_from_slice(&(target as u64).to_le_bytes());
        self.pointers.push(at);
    }

    fn finish(mut self, xsdt: usize) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
        let mut pointer = b"RSD PTR ".to_vec();
        pointer.push(0);
        pointer.extend(OEM);
        pointer.push(2);
        pointer.extend(0u32.to_le_bytes());
        pointer.extend(36u32.to_le_bytes());
        pointer.extend((xsdt as u64).to_le_bytes());
        pointer.extend([0; 4]);

        const HIGH_MEMORY: u8 = 1;
        const LOW_MEMORY: u8 = 2;
        let mut script = Script::default();
        script.allocate(POINTER_FILE, 16, LOW_MEMORY);
        script.allocate(TABLES_FILE, 64, HIGH_MEMORY);
        for at in &self.pointers {
            script.add_pointer(TABLES_FILE, *at);
        }
        script.add_pointer(POINTER_FILE, 24);
        for start in &self.starts {
            self.tables[start + 9] = 0;
            let length = self.tables[start + 4..start + 8]
                .try_into()
                .unwrap_or_default();
            let length = u32::from_le_bytes(length) as usize;
            script.add_checksum(TABLES_FILE, start + 9, *start, length);
        }
        script.add_checksum(POINTER_FILE, 8, 0, 20);
        script.add_checksum(POINTER_FILE, 32, 0, 36);
        (self.tables, pointer, script.0)
    }
}

/// Commands of 128 bytes each, as QEMU defines them.
#[derive(Default)]
struct Script(Vec<u8>);

impl Script {
    fn command(&mut self, number: u32, parts: &[&[u8]]) {
        let end = self.0.len() + 128;
        self.0.extend(number.to_le_bytes());
        parts.iter().for_each(|part| self.0.extend(*part));
        self.0.resize(end, 0);
    }

    fn allocate(&mut self, file: &str, alignment: u32, zone: u8) {
        self.command(1, &[&name(file), &alignment.to_le_bytes(), &[zone]]);
    }

    /// Adds the address of the tables to the eight bytes at `at` of `file`.
    fn add_pointer(&mut self, file: &str, at: usize) {
        let at = (at as u32).to_le_bytes();
        self.command(2, &[&name(file), &name(TABLES_FILE), &at, &[8]]);
    }

    fn add_checksum(&mut self, file: &str, at: usize, start: usize, length: usize) {
        let [at, start, length] = [at, start, length].map(|value| (value as u32).to_le_bytes());
        self.command(3, &[&name(file), &at, &start, &length]);
    }
}

fn name(file: &str) -> [u8; 56] {
    let mut name = [0; 56];
    name[..file.len()].copy_from_slice(file.as_bytes());
    name
}

fn table(signature: &[u8; 4], revision: u8, body: &[u8]) -> Vec<u8> {
    let mut table = Sdt::new(*signature, HEADER as u32, revision, OEM, OEM_TABLE, 1);
    table.append_slice(body);
    table.as_slice().to_vec()
}

fn fadt() -> Vec<u8> {
    let mut table = table(b"FACP", 6, &[0; 276 - HEADER]);
    const HARDWARE_REDUCED: u32 = 1 << 20;
    // Without the flag for sleeping while idle, because Windows would then take its power button for
    // that of a tablet, which only turns off the screen.
    table[112..116].copy_from_slice(&HARDWARE_REDUCED.to_le_bytes());
    const PSCI: u16 = 1 << 0;
    const PSCI_BY_HYPERVISOR_CALL: u16 = 1 << 1;
    table[129..131].copy_from_slice(&(PSCI | PSCI_BY_HYPERVISOR_CALL).to_le_bytes());
    const MINOR_REVISION: u8 = 3;
    table[131] = MINOR_REVISION;
    table
}

/// The interrupt controller, and with it the list of vCPUs.
fn madt(cpus: u32) -> Vec<u8> {
    let mut body = vec![0; 8];
    let mut distributor = vec![12, 24];
    distributor.extend([0; 6]);
    distributor.extend(GIC_DISTRIBUTOR.to_le_bytes());
    distributor.extend([0, 0, 0, 0, 3, 0, 0, 0]);
    body.extend(distributor);
    for cpu in 0..cpus {
        const LENGTH: u8 = 80;
        let mut interface = vec![11, LENGTH, 0, 0];
        interface.extend(cpu.to_le_bytes());
        interface.extend(cpu.to_le_bytes());
        const ENABLED: u32 = 1;
        interface.extend(ENABLED.to_le_bytes());
        interface.extend(0u32.to_le_bytes());
        interface.extend(PERFORMANCE_INTERRUPT.to_le_bytes());
        // No parking protocol, memory-mapped interface or maintenance interrupt.
        interface.extend([0; 8 * 4 + 4]);
        // The redistributor is found through its own entry below.
        interface.extend([0; 8]);
        interface.extend(u64::from(cpu).to_le_bytes());
        interface.resize(LENGTH.into(), 0);
        body.extend(interface);
    }
    let mut redistributors = vec![14, 16, 0, 0];
    redistributors.extend(GIC_REDISTRIBUTORS.to_le_bytes());
    redistributors.extend((GIC_REDISTRIBUTORS_SIZE as u32).to_le_bytes());
    body.extend(redistributors);
    let mut messages = vec![13, 24];
    messages.extend([0; 6]);
    messages.extend(GIC_MSI_FRAME.to_le_bytes());
    const USE_THESE_NUMBERS: u32 = 1;
    messages.extend(USE_THESE_NUMBERS.to_le_bytes());
    messages.extend((MSI_INTERRUPTS.len() as u16).to_le_bytes());
    messages.extend((MSI_INTERRUPTS.start as u16).to_le_bytes());
    body.extend(messages);
    table(b"APIC", 4, &body)
}

/// The processor's timers.
fn gtdt() -> Vec<u8> {
    const NO_ADDRESS: [u8; 8] = [0xff; 8];
    const ALWAYS_ON: u32 = 1 << 2;
    let mut body = NO_ADDRESS.to_vec();
    body.extend([0; 4]);
    // Secure, non-secure, virtual and hypervisor.
    for interrupt in [29u32, 30, 27, 26] {
        body.extend(interrupt.to_le_bytes());
        body.extend(ALWAYS_ON.to_le_bytes());
    }
    body.extend(NO_ADDRESS);
    // No other timers.
    body.extend([0; 8]);
    table(b"GTDT", 2, &body)
}

fn mcfg() -> Vec<u8> {
    let mut body = vec![0; 8];
    body.extend(PCI_ECAM.to_le_bytes());
    // Only bus 0 of segment 0.
    body.extend([0; 8]);
    table(b"MCFG", 1, &body)
}

/// Where the TPM is, and that it takes commands through a buffer.
fn tpm2() -> Vec<u8> {
    const CONTROL_AREA: u64 = TPM + 0x40;
    const COMMAND_RESPONSE_BUFFER: u32 = 7;
    let mut body = vec![0; 4];
    body.extend(CONTROL_AREA.to_le_bytes());
    body.extend(COMMAND_RESPONSE_BUFFER.to_le_bytes());
    // No parameters, and no room for a log. Systems that start through UEFI get it from there.
    body.extend([0; 12 + 4 + 8]);
    table(b"TPM2", 4, &body)
}

fn devices(cpus: u32, has_tpm: bool, high: Option<&Range<u64>>) -> Vec<u8> {
    let mut code = Vec::new();
    for cpu in 0..cpus {
        let id = Name::new("_HID".into(), &"ACPI0007");
        let uid = Name::new("_UID".into(), &cpu);
        let name = format!("_SB_.C{cpu:03X}");
        Device::new(name.as_str().into(), vec![&id, &uid]).to_aml_bytes(&mut code);
    }

    Device::new(
        "_SB_.COM0".into(),
        vec![
            &Name::new("_HID".into(), &"ARMH0011"),
            &Name::new("_UID".into(), &ZERO),
            &Name::new(
                "_CRS".into(),
                &ResourceTemplate::new(vec![
                    &Memory32Fixed::new(true, SERIAL as u32, PERIPHERAL_SIZE as u32),
                    &Interrupt::new(true, false, false, false, SERIAL_INTERRUPT),
                ]),
            ),
        ],
    )
    .to_aml_bytes(&mut code);

    if has_tpm {
        Device::new(
            "_SB_.TPM0".into(),
            vec![
                &Name::new("_HID".into(), &"MSFT0101"),
                &Name::new("_UID".into(), &ZERO),
                &Name::new(
                    "_CRS".into(),
                    &ResourceTemplate::new(vec![&Memory32Fixed::new(
                        true,
                        TPM as u32,
                        perp_devices::tpm::SIZE as u32,
                    )]),
                ),
                &PhysicalPresence,
            ],
        )
        .to_aml_bytes(&mut code);
    }

    // An interrupt that means that somebody pressed the power button.
    Device::new(
        "_SB_.PWRB".into(),
        vec![
            &Name::new("_HID".into(), &EISAName::new("PNP0C0C")),
            &Name::new("_UID".into(), &ZERO),
        ],
    )
    .to_aml_bytes(&mut code);
    const PRESSED: u8 = 0x80;
    Device::new(
        "_SB_.GED0".into(),
        vec![
            &Name::new("_HID".into(), &"ACPI0013"),
            &Name::new("_UID".into(), &ZERO),
            &Name::new(
                "_CRS".into(),
                &ResourceTemplate::new(vec![&Interrupt::new(
                    true,
                    true,
                    false,
                    false,
                    POWER_BUTTON_INTERRUPT,
                )]),
            ),
            &Method::new(
                "_EVT".into(),
                1,
                true,
                vec![&Notify::new(&Path::new("\\_SB_.PWRB"), &PRESSED)],
            ),
        ],
    )
    .to_aml_bytes(&mut code);

    let buses = AddressSpace::new_bus_number(0u16, 0);
    let window = AddressSpace::new_memory(
        AddressSpaceCacheable::NotCacheable,
        true,
        PCI_WINDOW as u32,
        (PCI_WINDOW + PCI_WINDOW_SIZE - 1) as u32,
        None,
    );
    let high = high.map(|high| {
        AddressSpace::new_memory(
            // Not every region that firmware places here is prefetchable.
            AddressSpaceCacheable::NotCacheable,
            true,
            high.start,
            high.end - 1,
            None,
        )
    });
    // Every device's first line leads to the same interrupt. Windows wants to hear about it from a
    // device of its own, because PCI's lines are active when low, but Arm's when high.
    let line = Interrupt::new(true, false, false, false, PCI_INTERRUPT);
    let line = ResourceTemplate::new(vec![&line]);
    let addresses: Vec<u32> = (0..32).map(|slot| slot << 16 | 0xffff).collect();
    let link = Path::new("LNKA");
    let routes: Vec<Package> = addresses
        .iter()
        .map(|address| Package::new(vec![address, &ZERO, &link, &ZERO]))
        .collect();
    let routes = Package::new(routes.iter().map(|route| route as &dyn Aml).collect());
    let mut resources: Vec<&dyn Aml> = vec![&buses, &window];
    resources.extend(high.iter().map(|high| high as &dyn Aml));
    Device::new(
        "_SB_.PCI0".into(),
        vec![
            &Name::new("_HID".into(), &EISAName::new("PNP0A08")),
            &Name::new("_CID".into(), &EISAName::new("PNP0A03")),
            &Name::new("_SEG".into(), &ZERO),
            &Name::new("_BBN".into(), &ZERO),
            &Name::new("_UID".into(), &ZERO),
            // Devices see the same memory contents as the processor.
            &Name::new("_CCA".into(), &ONE),
            &Method::new("_CBA".into(), 0, false, vec![&Return::new(&PCI_ECAM)]),
            &Name::new("_CRS".into(), &ResourceTemplate::new(resources)),
            &pci_control(),
            &Device::new(
                "LNKA".into(),
                vec![
                    &Name::new("_HID".into(), &EISAName::new("PNP0C0F")),
                    &Name::new("_UID".into(), &ZERO),
                    &Name::new("_PRS".into(), &line),
                    &Name::new("_CRS".into(), &line),
                    // There is nothing to choose.
                    &Method::new("_SRS".into(), 1, false, vec![]),
                ],
            ),
            &Name::new("_PRT".into(), &routes),
            // Tells Windows that the configuration space is taken.
            &Device::new(
                "RES0".into(),
                vec![
                    &Name::new("_HID".into(), &EISAName::new("PNP0C02")),
                    &Name::new(
                        "_CRS".into(),
                        &ResourceTemplate::new(vec![&Memory32Fixed::new(
                            true,
                            PCI_ECAM as u32,
                            PCI_ECAM_SIZE as u32,
                        )]),
                    ),
                ],
            ),
        ],
    )
    .to_aml_bytes(&mut code);
    code
}

/// `_DSM` of the TPM: the TCG's "physical presence interface". With it, a guest asks the firmware to
/// do something at the next start that only somebody in front of the machine may allow, such as
/// clearing the TPM. Ours never does any of that. But Windows wants to hear it from here, and
/// otherwise takes the TPM for broken each time it asks.
struct PhysicalPresence;

impl Aml for PhysicalPresence {
    fn to_aml_bytes(&self, sink: &mut dyn acpi_tables::AmlSink) {
        const NOT_IMPLEMENTED: u8 = 1;
        const REBOOT: u8 = 2;
        const NO_LANGUAGES: u8 = 3;
        let functions = BufferData::new(vec![0xff, 1]);
        let nothing_pending = Package::new(vec![&ZERO, &ZERO]);
        let nothing_happened = Package::new(vec![&ZERO, &ZERO, &ZERO]);
        let answers: [&dyn Aml; 9] = [
            &functions,
            &"1.3",
            // Asks for something, without a way to say why that does not work.
            &NOT_IMPLEMENTED,
            // What will be done, and what is needed for that.
            &nothing_pending,
            &REBOOT,
            // What was done last.
            &nothing_happened,
            &NO_LANGUAGES,
            // Asks for something, and whether that would be possible.
            &NOT_IMPLEMENTED,
            &ZERO,
        ];
        let answers: Vec<Return> = answers.into_iter().map(Return::new).collect();
        let numbers: Vec<u8> = (0..answers.len() as u8).collect();
        let questions: Vec<Equal> = numbers
            .iter()
            .map(|number| Equal::new(&Arg(2), number))
            .collect();
        let cases: Vec<If> = questions
            .iter()
            .zip(&answers)
            .map(|(question, answer)| If::new(question, vec![answer]))
            .collect();
        Method::new(
            "_DSM".into(),
            4,
            true,
            vec![
                &If::new(
                    &Equal::new(&Arg(0), &Uuid::new("3dddfaa6-361b-4eb4-a424-8d10089d1653")),
                    cases.iter().map(|case| case as &dyn Aml).collect(),
                ),
                &Return::new(&BufferData::new(vec![0])),
            ],
        )
        .to_aml_bytes(sink);
    }
}

/// `_OSC`, with which the guest asks which PCI Express features it may control itself.
struct PciControl;

fn pci_control() -> PciControl {
    PciControl
}

impl Aml for PciControl {
    fn to_aml_bytes(&self, sink: &mut dyn acpi_tables::AmlSink) {
        const UNKNOWN_REQUEST: u8 = 1 << 2;
        const CAPABILITY_STRUCTURE: u8 = 1 << 4;
        let status = Path::new("CDW1");
        let control = Path::new("CDW3");
        Method::new(
            "_OSC".into(),
            4,
            true,
            vec![
                &CreateDWordField::new(&status, &Arg(3), &ZERO),
                &CreateDWordField::new(&control, &Arg(3), &8u8),
                &If::new(
                    &Equal::new(&Arg(0), &Uuid::new("33db4d5b-1ff7-401c-9657-7441c03dd766")),
                    vec![&And::new(&control, &control, &CAPABILITY_STRUCTURE)],
                ),
                &Else::new(vec![&Or::new(&status, &status, &UNKNOWN_REQUEST)]),
                &Return::new(&Arg(3)),
            ],
        )
        .to_aml_bytes(sink);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Does what the firmware would do, and returns memory that starts at `BASE`.
    fn load(cpus: u32, has_tpm: bool) -> (Vec<u8>, Vec<u8>) {
        let (mut tables, mut pointer, script) =
            build(cpus, has_tpm, Some(&(0x2_0000_0000..0x4_0000_0000)));
        assert_eq!(script.len() % 128, 0);
        for command in script.chunks(128) {
            let word = |at: usize| u32::from_le_bytes(command[at..at + 4].try_into().unwrap());
            let file = if command[4..].starts_with(POINTER_FILE.as_bytes()) {
                &mut pointer
            } else {
                &mut tables
            };
            match word(0) {
                1 => {}
                2 => {
                    let at = word(116) as usize;
                    let value = u64::from_le_bytes(file[at..at + 8].try_into().unwrap()) + BASE;
                    file[at..at + 8].copy_from_slice(&value.to_le_bytes());
                }
                3 => {
                    let [at, start, length] = [60, 64, 68].map(|at| word(at) as usize);
                    let sum = file[start..start + length]
                        .iter()
                        .fold(0u8, |a, b| a.wrapping_add(*b));
                    file[at] = sum.wrapping_neg();
                }
                other => panic!("command {other}"),
            }
        }
        (tables, pointer)
    }

    const BASE: u64 = 0x7000_0000;

    fn sum(data: &[u8]) -> u8 {
        data.iter().fold(0, |a, b| a.wrapping_add(*b))
    }

    fn table_at(tables: &[u8], address: u64) -> &[u8] {
        let start = (address - BASE) as usize;
        let length = u32::from_le_bytes(tables[start + 4..start + 8].try_into().unwrap());
        &tables[start..start + length as usize]
    }

    #[test]
    fn every_table_can_be_found_and_adds_up() {
        let (tables, pointer) = load(8, true);
        assert_eq!((sum(&pointer[..20]), sum(&pointer)), (0, 0));
        let address =
            |data: &[u8], at: usize| u64::from_le_bytes(data[at..at + 8].try_into().unwrap());
        let xsdt = table_at(&tables, address(&pointer, 24));
        assert_eq!((&xsdt[..4], sum(xsdt)), (&b"XSDT"[..], 0));
        let mut names = vec![];
        for at in (HEADER..xsdt.len()).step_by(8) {
            let table = table_at(&tables, address(xsdt, at));
            assert_eq!(sum(table), 0);
            names.push(String::from_utf8(table[..4].to_vec()).unwrap());
        }
        assert_eq!(names, ["FACP", "APIC", "GTDT", "MCFG", "TPM2"]);
        let fadt = table_at(&tables, address(xsdt, HEADER));
        assert_eq!(fadt.len(), 276);
        let dsdt = table_at(&tables, address(fadt, 140));
        assert_eq!((&dsdt[..4], sum(dsdt)), (&b"DSDT"[..], 0));
    }

    #[test]
    fn interrupt_controller_entries_fill_their_table() {
        let table = madt(3);
        let (mut at, mut kinds) = (HEADER + 8, vec![]);
        while at < table.len() {
            kinds.push(table[at]);
            at += usize::from(table[at + 1]);
        }
        assert_eq!(
            (at, &kinds[..]),
            (table.len(), &[12, 11, 11, 11, 14, 13][..])
        );
        assert_eq!(gtdt().len(), 96);
    }
}
