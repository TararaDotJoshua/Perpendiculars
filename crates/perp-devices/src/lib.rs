//! The hardware that Engine B's guests see.
//!
//! The guest is hostile: every offset, length, address and queue index in this crate may come
//! from it. Devices must answer nonsense with an error or silence, never with a panic, and must
//! only reach guest memory through [`vm_memory`], which checks every address.

pub mod bus;
pub mod disk;
pub mod flash;
pub mod fw_cfg;
pub mod gpu;
pub mod hda;
pub mod msix;
pub mod nvme;
pub mod pci;
pub mod pl011;
pub mod pl031;
pub mod ramfb;
pub mod tpm;
pub mod usb;
pub mod virtio;
pub mod xhci;

pub use bus::{Bus, Device};
pub use disk::Disk;

/// How devices interrupt the guest.
pub trait Interrupts: Send + Sync {
    /// Sets the level of a shared peripheral interrupt.
    fn set_line(&self, intid: u32, level: bool);
    /// Delivers a message-signaled interrupt.
    fn send_message(&self, address: u64, data: u32);
    /// Has the calling thread woken without delay from now on. For threads that the guest waits
    /// for, and that never work for long.
    fn hurry(&self) {}
}

/// Answers a register read with the low bytes of `value`.
fn reply(data: &mut [u8], value: u64) {
    data.fill(0);
    for (to, from) in data.iter_mut().zip(value.to_le_bytes()) {
        *to = from;
    }
}

/// The value of a register write of up to 8 bytes.
fn value_of(data: &[u8]) -> u64 {
    data.iter()
        .take(8)
        .rev()
        .fold(0, |value, &byte| value << 8 | u64::from(byte))
}
