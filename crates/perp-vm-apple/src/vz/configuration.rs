//! Translates our settings into a `VZVirtualMachineConfiguration`.

use super::{describe, file_url};
use crate::console::GuestPorts;
use objc2::AnyThread;
use objc2::rc::Retained;
use objc2_foundation::{NSArray, NSData, NSFileHandle, NSString};
use objc2_virtualization::*;
use perp_config::{Bundle, Disk, Display, Guest, MIB, MacAddress, Network, VmConfig};
use std::fs;
use std::io;
use std::os::fd::{IntoRawFd, OwnedFd};
use std::path::Path;

/// Creates the devices for `config`. The result has passed the framework's validation.
///
/// `console` becomes the serial port of a Linux guest. macOS guests do not use one.
pub fn build(
    config: &VmConfig,
    bundle: &Bundle,
    console: Option<GuestPorts>,
) -> Result<Retained<VZVirtualMachineConfiguration>, String> {
    // SAFETY: plain setters on objects that nothing else refers to yet. All URLs are file URLs.
    unsafe {
        let vz = VZVirtualMachineConfiguration::new();
        vz.setCPUCount(config.cpus as usize);
        vz.setMemorySize(config.memory_mib * MIB);

        let mut storage: Vec<Retained<VZStorageDeviceConfiguration>> = Vec::new();
        match &config.guest {
            Guest::Linux { iso } => {
                let platform = linux_platform(bundle)?;
                vz.setPlatform(&platform);
                let boot_loader = efi_boot_loader(bundle)?;
                vz.setBootLoader(Some(&boot_loader));
                vz.setGraphicsDevices(&one(virtio_graphics(config.display).into_super()));
                vz.setKeyboards(&one(VZUSBKeyboardConfiguration::new().into_super()));
                vz.setPointingDevices(&one(VZUSBScreenCoordinatePointingDeviceConfiguration::new(
                )
                .into_super()));
                if let Some(ports) = console {
                    vz.setSerialPorts(&one(serial_port(ports).into_super()));
                }
                if let Some(iso) = iso {
                    storage.push(usb_iso(iso)?.into_super());
                }
            }
            Guest::Windows { .. } => return Err("Windows needs the other engine".into()),
            Guest::Macos {} => {
                let platform = mac_platform(bundle)?;
                vz.setPlatform(&platform);
                vz.setBootLoader(Some(&VZMacOSBootLoader::new()));
                vz.setGraphicsDevices(&one(mac_graphics(config.display).into_super()));
                vz.setKeyboards(&one(VZMacKeyboardConfiguration::new().into_super()));
                // Guests before macOS 13 do not know the trackpad and use the USB device.
                vz.setPointingDevices(&NSArray::from_retained_slice(&[
                    VZMacTrackpadConfiguration::new().into_super(),
                    VZUSBScreenCoordinatePointingDeviceConfiguration::new().into_super(),
                ]));
            }
        }

        for disk in &config.disks {
            storage.push(virtio_disk(disk, bundle)?.into_super());
        }
        vz.setStorageDevices(&NSArray::from_retained_slice(&storage));

        if let Network::Nat { mac } = &config.network {
            vz.setNetworkDevices(&one(nat_network(mac)?.into_super()));
        }
        vz.setEntropyDevices(&one(VZVirtioEntropyDeviceConfiguration::new().into_super()));
        vz.setMemoryBalloonDevices(&one(
            VZVirtioTraditionalMemoryBalloonDeviceConfiguration::new().into_super(),
        ));

        vz.validateWithError().map_err(|error| describe(&error))?;
        Ok(vz)
    }
}

fn one<T: objc2::Message>(object: Retained<T>) -> Retained<NSArray<T>> {
    NSArray::from_retained_slice(&[object])
}

unsafe fn linux_platform(
    bundle: &Bundle,
) -> Result<Retained<VZGenericPlatformConfiguration>, String> {
    let path = bundle.machine_identifier();
    // SAFETY: plain initializers and setters.
    unsafe {
        let identifier = match read_optional(&path)? {
            Some(data) => VZGenericMachineIdentifier::initWithDataRepresentation(
                VZGenericMachineIdentifier::alloc(),
                &data,
            )
            .ok_or_else(|| damaged(&path))?,
            None => {
                let identifier = VZGenericMachineIdentifier::new();
                write_new(&path, &identifier.dataRepresentation())?;
                identifier
            }
        };
        let platform = VZGenericPlatformConfiguration::new();
        platform.setMachineIdentifier(&identifier);
        Ok(platform)
    }
}

unsafe fn efi_boot_loader(bundle: &Bundle) -> Result<Retained<VZEFIBootLoader>, String> {
    let path = bundle.efi_variables();
    let url = file_url(&path)?;
    // SAFETY: plain initializers and setters, with a file URL.
    unsafe {
        let store = if path.exists() {
            VZEFIVariableStore::initWithURL(VZEFIVariableStore::alloc(), &url)
        } else {
            VZEFIVariableStore::initCreatingVariableStoreAtURL_options_error(
                VZEFIVariableStore::alloc(),
                &url,
                VZEFIVariableStoreInitializationOptions::empty(),
            )
            .map_err(|error| describe(&error))?
        };
        let loader = VZEFIBootLoader::new();
        loader.setVariableStore(Some(&store));
        Ok(loader)
    }
}

unsafe fn mac_platform(bundle: &Bundle) -> Result<Retained<VZMacPlatformConfiguration>, String> {
    let load = |path: &Path| {
        read_optional(path)?.ok_or_else(|| "macOS has not been installed in this VM".to_owned())
    };
    let model_path = bundle.mac_hardware_model();
    let model_data = load(&model_path)?;
    let identifier_path = bundle.machine_identifier();
    let identifier_data = load(&identifier_path)?;
    let auxiliary_url = file_url(&bundle.mac_auxiliary_storage())?;
    // SAFETY: plain initializers and setters, with a file URL.
    unsafe {
        let model = VZMacHardwareModel::initWithDataRepresentation(
            VZMacHardwareModel::alloc(),
            &model_data,
        )
        .ok_or_else(|| damaged(&model_path))?;
        if !model.isSupported() {
            return Err("this Mac cannot run the Mac model this VM was installed for".into());
        }
        let identifier = VZMacMachineIdentifier::initWithDataRepresentation(
            VZMacMachineIdentifier::alloc(),
            &identifier_data,
        )
        .ok_or_else(|| damaged(&identifier_path))?;
        let auxiliary =
            VZMacAuxiliaryStorage::initWithURL(VZMacAuxiliaryStorage::alloc(), &auxiliary_url);

        let platform = VZMacPlatformConfiguration::new();
        platform.setHardwareModel(&model);
        platform.setMachineIdentifier(&identifier);
        platform.setAuxiliaryStorage(Some(&auxiliary));
        Ok(platform)
    }
}

/// Writes the files [`mac_platform`] needs, for a Mac of the given model.
pub fn create_mac_platform(bundle: &Bundle, hardware_model: &[u8]) -> Result<(), String> {
    let model_data = NSData::with_bytes(hardware_model);
    let auxiliary_url = file_url(&bundle.mac_auxiliary_storage())?;
    // SAFETY: plain initializers, with a file URL.
    unsafe {
        let model = VZMacHardwareModel::initWithDataRepresentation(
            VZMacHardwareModel::alloc(),
            &model_data,
        )
        .ok_or("the restore image describes an unknown Mac model")?;
        VZMacAuxiliaryStorage::initCreatingStorageAtURL_hardwareModel_options_error(
            VZMacAuxiliaryStorage::alloc(),
            &auxiliary_url,
            &model,
            VZMacAuxiliaryStorageInitializationOptions::AllowOverwrite,
        )
        .map_err(|error| describe(&error))?;
        write_new(&bundle.mac_hardware_model(), &model_data)?;

        // Installing again keeps the VM's identity.
        let identifier = bundle.machine_identifier();
        if !identifier.exists() {
            write_new(
                &identifier,
                &VZMacMachineIdentifier::new().dataRepresentation(),
            )?;
        }
    }
    Ok(())
}

unsafe fn virtio_disk(
    disk: &Disk,
    bundle: &Bundle,
) -> Result<Retained<VZVirtioBlockDeviceConfiguration>, String> {
    let path = bundle.disk(disk);
    let url = file_url(&path)?;
    // SAFETY: plain initializers, with a file URL.
    unsafe {
        let attachment =
            VZDiskImageStorageDeviceAttachment::initWithURL_readOnly_cachingMode_synchronizationMode_error(
                VZDiskImageStorageDeviceAttachment::alloc(),
                &url,
                false,
                // The automatic mode may bypass the host's cache, which is reported to corrupt
                // Linux file systems.
                VZDiskImageCachingMode::Cached,
                VZDiskImageSynchronizationMode::Full,
            )
            .map_err(|error| format!("{}: {}", path.display(), describe(&error)))?;
        Ok(VZVirtioBlockDeviceConfiguration::initWithAttachment(
            VZVirtioBlockDeviceConfiguration::alloc(),
            &attachment,
        ))
    }
}

unsafe fn usb_iso(path: &Path) -> Result<Retained<VZUSBMassStorageDeviceConfiguration>, String> {
    let url = file_url(path)?;
    // SAFETY: plain initializers, with a file URL.
    unsafe {
        let attachment = VZDiskImageStorageDeviceAttachment::initWithURL_readOnly_error(
            VZDiskImageStorageDeviceAttachment::alloc(),
            &url,
            true,
        )
        .map_err(|error| format!("{}: {}", path.display(), describe(&error)))?;
        Ok(VZUSBMassStorageDeviceConfiguration::initWithAttachment(
            VZUSBMassStorageDeviceConfiguration::alloc(),
            &attachment,
        ))
    }
}

unsafe fn nat_network(
    mac: &MacAddress,
) -> Result<Retained<VZVirtioNetworkDeviceConfiguration>, String> {
    // SAFETY: plain initializers and setters.
    unsafe {
        let address = VZMACAddress::initWithString(
            VZMACAddress::alloc(),
            &NSString::from_str(&mac.to_string()),
        )
        .ok_or_else(|| format!("the framework rejected the MAC address {mac}"))?;
        let device = VZVirtioNetworkDeviceConfiguration::new();
        device.setMACAddress(&address);
        device.setAttachment(Some(&VZNATNetworkDeviceAttachment::new()));
        Ok(device)
    }
}

unsafe fn serial_port(ports: GuestPorts) -> Retained<VZVirtioConsoleDeviceSerialPortConfiguration> {
    let handle = |fd: OwnedFd| {
        NSFileHandle::initWithFileDescriptor_closeOnDealloc(
            NSFileHandle::alloc(),
            fd.into_raw_fd(),
            true,
        )
    };
    // SAFETY: both handles own an open descriptor.
    unsafe {
        let attachment =
            VZFileHandleSerialPortAttachment::initWithFileHandleForReading_fileHandleForWriting(
                VZFileHandleSerialPortAttachment::alloc(),
                Some(&handle(ports.input.into())),
                Some(&handle(ports.output.into())),
            );
        let port = VZVirtioConsoleDeviceSerialPortConfiguration::new();
        port.setAttachment(Some(&attachment));
        port
    }
}

unsafe fn virtio_graphics(display: Display) -> Retained<VZVirtioGraphicsDeviceConfiguration> {
    // SAFETY: plain initializers and setters.
    unsafe {
        let device = VZVirtioGraphicsDeviceConfiguration::new();
        device.setScanouts(&one(
            VZVirtioGraphicsScanoutConfiguration::initWithWidthInPixels_heightInPixels(
                VZVirtioGraphicsScanoutConfiguration::alloc(),
                display.width as isize,
                display.height as isize,
            ),
        ));
        device
    }
}

unsafe fn mac_graphics(display: Display) -> Retained<VZMacGraphicsDeviceConfiguration> {
    /// Only until a window opens, which then sets the size and density itself.
    const PIXELS_PER_INCH: isize = 80;
    // SAFETY: plain initializers and setters.
    unsafe {
        let device = VZMacGraphicsDeviceConfiguration::new();
        device.setDisplays(&one(
            VZMacGraphicsDisplayConfiguration::initWithWidthInPixels_heightInPixels_pixelsPerInch(
                VZMacGraphicsDisplayConfiguration::alloc(),
                display.width as isize,
                display.height as isize,
                PIXELS_PER_INCH,
            ),
        ));
        device
    }
}

fn read_optional(path: &Path) -> Result<Option<Retained<NSData>>, String> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(NSData::with_bytes(&bytes))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("{}: {error}", path.display())),
    }
}

/// Writes a small file that is either complete or absent afterwards.
fn write_new(path: &Path, data: &NSData) -> Result<(), String> {
    let temporary = path.with_extension("new");
    fs::write(&temporary, data.to_vec())
        .and_then(|()| fs::rename(&temporary, path))
        .map_err(|error| format!("{}: {error}", path.display()))
}

fn damaged(path: &Path) -> String {
    format!("{} is damaged", path.display())
}
