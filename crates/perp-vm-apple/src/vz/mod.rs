//! Everything that touches Apple's frameworks, and the only `unsafe` code in the project.
//!
//! The rules that make the calls sound, referred to by the `SAFETY` comments here:
//!
//! 1. *Main thread.* A `VZVirtualMachine` made without a queue may only be used on the main
//!    thread. [`engine::Engine`] holds a `MainThreadMarker` and is not `Send`, so it cannot
//!    leave it.
//! 2. *Valid configuration.* Creating a VM from an invalid configuration raises an exception.
//!    [`configuration::build`] validates before returning.
//! 3. *File URLs.* APIs that take a URL to a file raise an exception for anything else.
//!    [`file_url`] only makes file URLs.
#![allow(unsafe_code)]

mod configuration;
mod engine;
mod install;
mod window;

pub use engine::run;

use objc2::rc::Retained;
use objc2_foundation::{NSError, NSURL};
use objc2_virtualization::{VZErrorCode, VZVirtualMachine, VZVirtualMachineConfiguration};
use perp_config::{HostLimits, MIB};
use std::path::Path;

pub fn host_limits() -> Result<HostLimits, String> {
    type Limits = VZVirtualMachineConfiguration;
    // SAFETY: class properties that only read constants.
    unsafe {
        if !VZVirtualMachine::isSupported() {
            return Err("this Mac does not support virtualization".into());
        }
        Ok(HostLimits {
            min_cpus: Limits::minimumAllowedCPUCount() as u32,
            max_cpus: Limits::maximumAllowedCPUCount() as u32,
            min_memory_mib: Limits::minimumAllowedMemorySize().div_ceil(MIB),
            max_memory_mib: Limits::maximumAllowedMemorySize() / MIB,
        })
    }
}

fn file_url(path: &Path) -> Result<Retained<NSURL>, String> {
    NSURL::from_file_path(path).ok_or_else(|| format!("{} is not a usable path", path.display()))
}

/// Everything an error has to say, on one line.
fn describe(error: &NSError) -> String {
    let mut text = error.localizedDescription().to_string();
    if let Some(reason) = error.localizedFailureReason() {
        let reason = reason.to_string();
        if !text.contains(&reason) {
            text = format!("{text} {reason}");
        }
    }
    if error.code() == VZErrorCode::VirtualMachineLimitExceeded.0
        && error.domain().to_string() == "VZErrorDomain"
    {
        text.push_str(" macOS allows two macOS VMs to run at once on each Mac.");
    }
    text
}

/// Turns the nullable error of a completion handler into a `Result`.
fn check(error: *mut NSError) -> Result<(), String> {
    // SAFETY: the framework passes nil or an error that is valid during the callback.
    match unsafe { error.as_ref() } {
        None => Ok(()),
        Some(error) => Err(describe(error)),
    }
}
