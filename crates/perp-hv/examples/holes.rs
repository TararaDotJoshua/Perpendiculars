//! Checks what happens to a guest that uses shared memory which is gone. It needs the right to use
//! the hypervisor:
//!
//! ```sh
//! cargo build -p perp-hv --example holes
//! codesign -s - -f --entitlements crates/perp-vm-hv/entitlements.plist target/debug/examples/holes
//! target/debug/examples/holes
//! ```
#![allow(unsafe_code)]

use perp_hv::{Error, Exit, HostMemory, Vcpu, Vm};
use std::sync::Arc;
use vm_memory::{Bytes, GuestAddress, GuestMemoryBackend, GuestMemoryMmap};

const RAM: u64 = 0x4000_0000;
const SIZE: usize = 1 << 20;
/// Close to the end of a page, like what Windows did.
const PLACE: u64 = 0x4_8161_2ff8;
const PAGE: u64 = 0x4_8161_2000;

/// Writes to `x2` and what follows, reads it back, adds one to `x5` and tells us.
const PROGRAM: [u32; 5] = [
    0xa900_0440, // stp x0, x1, [x2]
    0xa940_1043, // ldp x3, x4, [x2]
    0x9100_04a5, // add x5, x5, #1
    0xd400_0002, // hvc #0
    0x17ff_fffc, // b to the start
];

struct Memory(GuestMemoryMmap);

// SAFETY: the memory stays mapped for as long as this exists.
unsafe impl HostMemory for Memory {
    fn address(&self) -> *mut u8 {
        self.0.get_host_address(GuestAddress(0)).unwrap()
    }

    fn len(&self) -> usize {
        SIZE
    }
}

fn main() -> Result<(), Error> {
    let ram = Arc::new(GuestMemoryMmap::from_ranges(&[(GuestAddress(RAM), SIZE)]).unwrap());
    for (at, word) in (0..).step_by(4).zip(PROGRAM) {
        ram.write_obj(word, GuestAddress(RAM + at)).unwrap();
    }
    let vm = Vm::new(ram)?;
    let shares = vm.shares();
    let mut vcpu = Vcpu::new(&vm)?;
    vcpu.set_pc(RAM)?;
    const EL1_WITHOUT_INTERRUPTS: u64 = 0x3c5;
    vcpu.set_cpsr(EL1_WITHOUT_INTERRUPTS)?;
    for (register, value) in [(0, 7), (1, 8), (2, PLACE), (5, 0)] {
        vcpu.set_x(register, value)?;
    }

    // Two pages are missing.
    assert_eq!(run(&vm, &mut vcpu)?, 2);
    assert_eq!(run(&vm, &mut vcpu)?, 0);
    // Real memory takes their place.
    let memory = GuestMemoryMmap::from_ranges(&[(GuestAddress(0), SIZE)]).unwrap();
    let view = memory.clone();
    let share = shares.add(PAGE, Box::new(Memory(memory)))?;
    vcpu.set_x(0, 9)?;
    assert_eq!(run(&vm, &mut vcpu)?, 0);
    assert_eq!(view.read_obj::<u64>(GuestAddress(PLACE - PAGE)).unwrap(), 9);
    // A processor that comes late finds it there.
    vm.fill_hole(PLACE)?;
    // It goes away, and does not see what comes next.
    drop(share);
    vcpu.set_x(0, 10)?;
    assert_eq!(run(&vm, &mut vcpu)?, 2);
    assert_eq!(view.read_obj::<u64>(GuestAddress(PLACE - PAGE)).unwrap(), 9);
    // So many pages that the first ones make room.
    for page in 1..10_000 {
        vm.fill_hole(PAGE + page * 4096)?;
    }
    assert_eq!(run(&vm, &mut vcpu)?, 2);
    println!("ok, {} rounds", vcpu.x(5)?);
    Ok(())
}

/// Runs the program once. Returns how many holes it met.
fn run(vm: &Vm, vcpu: &mut Vcpu) -> Result<u32, Error> {
    let mut holes = 0;
    loop {
        match vcpu.run()? {
            Exit::Exception {
                syndrome,
                physical_address,
                ..
            } => match syndrome >> 26 {
                0x16 => {
                    assert_eq!((vcpu.x(3)?, vcpu.x(4)?), (vcpu.x(0)?, vcpu.x(1)?));
                    return Ok(holes);
                }
                0x24 => {
                    holes += 1;
                    vm.fill_hole(physical_address)?;
                }
                class => panic!("exception class {class:#x} at {physical_address:#x}"),
            },
            Exit::VirtualTimer => {}
            exit => panic!("{exit:?}"),
        }
    }
}
