//! The parts of `<Hypervisor/Hypervisor.h>` that we use, from the macOS 27 SDK.

use std::ffi::c_void;

pub type Return = i32;
pub type Object = *mut c_void;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Exit {
    pub reason: u32,
    pub syndrome: u64,
    pub virtual_address: u64,
    pub physical_address: u64,
}

pub const EXIT_CANCELED: u32 = 0;
pub const EXIT_EXCEPTION: u32 = 1;
pub const EXIT_VTIMER: u32 = 2;

pub const REG_PC: u32 = 31;
pub const REG_CPSR: u32 = 34;

pub const IPA_GRANULE_4KB: u32 = 0;

#[link(name = "Hypervisor", kind = "framework")]
unsafe extern "C" {
    pub fn hv_vm_config_create() -> Object;
    pub fn hv_vm_config_get_max_ipa_size(bits: *mut u32) -> Return;
    pub fn hv_vm_config_set_ipa_size(config: Object, bits: u32) -> Return;
    pub fn hv_vm_config_set_ipa_granule(config: Object, granule: u32) -> Return;
    pub fn hv_vm_create(config: Object) -> Return;
    pub fn hv_vm_destroy() -> Return;
    pub fn hv_vm_get_max_vcpu_count(count: *mut u32) -> Return;
    pub fn hv_vm_map(address: *mut c_void, ipa: u64, size: usize, flags: u64) -> Return;

    pub fn hv_vcpu_set_vtimer_offset(vcpu: u64, offset: u64) -> Return;
    pub fn mach_absolute_time() -> u64;

    pub fn hv_vm_unmap(ipa: u64, size: usize) -> Return;
    pub fn hv_vm_protect(ipa: u64, size: usize, flags: u64) -> Return;

    pub fn hv_gic_config_create() -> Object;
    pub fn hv_gic_config_set_distributor_base(config: Object, ipa: u64) -> Return;
    pub fn hv_gic_config_set_redistributor_base(config: Object, ipa: u64) -> Return;
    pub fn hv_gic_config_set_msi_region_base(config: Object, ipa: u64) -> Return;
    pub fn hv_gic_config_set_msi_interrupt_range(config: Object, base: u32, count: u32) -> Return;
    pub fn hv_gic_get_distributor_size(size: *mut usize) -> Return;
    pub fn hv_gic_get_redistributor_region_size(size: *mut usize) -> Return;
    pub fn hv_gic_get_msi_region_size(size: *mut usize) -> Return;
    pub fn hv_gic_get_spi_interrupt_range(base: *mut u32, count: *mut u32) -> Return;
    pub fn hv_gic_create(config: Object) -> Return;
    pub fn hv_gic_set_spi(intid: u32, level: bool) -> Return;
    pub fn hv_gic_send_msi(address: u64, intid: u32) -> Return;

    pub fn hv_vcpu_create(vcpu: *mut u64, exit: *mut *const Exit, config: Object) -> Return;
    pub fn hv_vcpu_destroy(vcpu: u64) -> Return;
    pub fn hv_vcpu_run(vcpu: u64) -> Return;
    pub fn hv_vcpus_exit(vcpus: *const u64, count: u32) -> Return;
    pub fn hv_vcpu_get_reg(vcpu: u64, reg: u32, value: *mut u64) -> Return;
    pub fn hv_vcpu_set_reg(vcpu: u64, reg: u32, value: u64) -> Return;
    pub fn hv_vcpu_get_sys_reg(vcpu: u64, reg: u16, value: *mut u64) -> Return;
    pub fn hv_vcpu_set_sys_reg(vcpu: u64, reg: u16, value: u64) -> Return;
}

unsafe extern "C" {
    pub fn os_release(object: Object);
}
