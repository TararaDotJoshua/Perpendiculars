//! Installs macOS from a restore image (`.ipsw`).

use super::engine::Engine;
use super::{check, configuration, file_url};
use block2::RcBlock;
use dispatch2::{DispatchQueue, DispatchTime};
use objc2::AnyThread;
use objc2_foundation::NSError;
use objc2_virtualization::{VZMacOSInstaller, VZMacOSRestoreImage};
use perp_config::MIB;
use perp_proto::engine::EngineState;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// What a restore image needs, as plain data that can cross threads.
struct Requirements {
    hardware_model: Vec<u8>,
    min_cpus: usize,
    min_memory_mib: u64,
}

impl Engine {
    pub(super) fn install_macos(&self, image: &Path) {
        self.reporter.set_state(EngineState::Installing);
        let url = match file_url(image) {
            Ok(url) if image.is_file() => url,
            _ => self.finish(Some(format!("{} is not a file", image.display()))),
        };
        let image = image.to_owned();
        let loaded = RcBlock::new(move |restore: *mut VZMacOSRestoreImage, error| {
            let requirements = read_requirements(restore, error);
            let image = image.clone();
            // This runs on any thread; the VM belongs to the main one.
            DispatchQueue::main().exec_async(move || {
                let engine = Self::current();
                if let Err(error) = requirements.and_then(|r| engine.begin_install(&r, image)) {
                    engine.finish(Some(error));
                }
            });
        });
        // SAFETY: `url` is a file URL, and the block may run on any thread because it only
        // captures a path.
        unsafe { VZMacOSRestoreImage::loadFileURL_completionHandler(&url, &loaded) };
    }

    fn begin_install(&self, needs: &Requirements, image: PathBuf) -> Result<(), String> {
        let config = self.bundle.load().map_err(|error| error.to_string())?;
        if (config.cpus as usize) < needs.min_cpus || config.memory_mib < needs.min_memory_mib {
            return Err(format!(
                "this version of macOS needs at least {} CPUs and {} MiB of memory; \
                 the VM has {} and {}",
                needs.min_cpus, needs.min_memory_mib, config.cpus, config.memory_mib
            ));
        }

        let lock = self.lock_bundle()?;
        self.bundle
            .set_macos_installed(false)
            .map_err(|error| error.to_string())?;
        configuration::create_mac_platform(&self.bundle, &needs.hardware_model)?;
        let configuration = configuration::build(&config, &self.bundle, None)?;
        let vm = self.create_machine(&configuration, config, lock);

        let url = file_url(&image)?;
        // SAFETY: main thread; the VM is a stopped Mac, and the image is a file.
        let installer = unsafe {
            VZMacOSInstaller::initWithVirtualMachine_restoreImageURL(
                VZMacOSInstaller::alloc(),
                &vm,
                &url,
            )
        };
        let done = RcBlock::new(|error: *mut NSError| {
            let engine = Self::current();
            let result = check(error).and_then(|()| {
                engine
                    .bundle
                    .set_macos_installed(true)
                    .map_err(|error| error.to_string())
            });
            engine.finish(result.err());
        });
        // SAFETY: main thread; the installer is new, so this is its only installation.
        unsafe { installer.installWithCompletionHandler(&done) };
        *self.installer.borrow_mut() = Some(installer);
        report_progress();
        Ok(())
    }

    /// While the installer runs, the VM itself must not be stopped, only the installation.
    pub(super) fn cancel_install(&self) {
        match &*self.installer.borrow() {
            // SAFETY: main thread. The installation has begun, so cancelling is allowed. Its
            // completion handler then ends the process.
            Some(installer) => unsafe { installer.progress() }.cancel(),
            None => self.finish(Some("the installation was cancelled".into())),
        }
    }
}

fn read_requirements(
    image: *mut VZMacOSRestoreImage,
    error: *mut NSError,
) -> Result<Requirements, String> {
    check(error)?;
    // SAFETY: the framework passes nil or an image that is valid during the callback, and the
    // properties read here do not belong to a thread.
    unsafe {
        let image = image.as_ref().ok_or("the restore image is empty")?;
        let needs = image
            .mostFeaturefulSupportedConfiguration()
            .ok_or("this Mac cannot run the version of macOS in the restore image")?;
        Ok(Requirements {
            hardware_model: needs.hardwareModel().dataRepresentation().to_vec(),
            min_cpus: needs.minimumSupportedCPUCount(),
            min_memory_mib: needs.minimumSupportedMemorySize().div_ceil(MIB),
        })
    }
}

/// Reports now and then once a second until the process exits.
fn report_progress() {
    let engine = Engine::current();
    if let Some(installer) = &*engine.installer.borrow() {
        // SAFETY: main thread.
        let fraction = unsafe { installer.progress() }.fractionCompleted();
        engine.reporter.install_progress(fraction);
    }
    let next = DispatchTime::try_from(Duration::from_secs(1)).unwrap_or(DispatchTime::NOW);
    if DispatchQueue::main().after(next, report_progress).is_err() {
        eprintln!("cannot schedule progress reports");
    }
}
