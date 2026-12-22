//! The VM and its life cycle. Everything here runs on the main thread.

use super::{check, configuration, describe, window};
use crate::console;
use block2::RcBlock;
use dispatch2::DispatchQueue;
use objc2::rc::Retained;
use objc2::runtime::{NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{AnyThread, MainThreadMarker, MainThreadOnly, define_class, msg_send};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSApplicationDelegate,
    NSApplicationTerminateReply, NSWindow,
};
use objc2_foundation::{NSActivityOptions, NSError, NSProcessInfo, ns_string};
use objc2_virtualization::{
    VZMacOSInstaller, VZNetworkDevice, VZVirtualMachine, VZVirtualMachineConfiguration,
    VZVirtualMachineDelegate, VZVirtualMachineState,
};
use perp_config::{Bundle, Guest, VmConfig};
use perp_proto::control::{self, Reporter};
use perp_proto::engine::{Allocation, EngineCommand, EngineState};
use std::cell::{OnceCell, RefCell};
use std::fs::File;
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::thread;

thread_local! {
    /// Only ever set on the main thread. Lets callbacks from Apple's frameworks and closures
    /// sent to the main queue find the engine without carrying a reference across threads.
    static ENGINE: OnceCell<Rc<Engine>> = const { OnceCell::new() };
}

pub struct Engine {
    mtm: MainThreadMarker,
    pub(super) bundle: Bundle,
    console_socket: PathBuf,
    pub(super) reporter: Arc<Reporter>,
    delegate: Retained<Delegate>,
    machine: RefCell<Option<Machine>>,
    pub(super) installer: RefCell<Option<Retained<VZMacOSInstaller>>>,
}

struct Machine {
    vm: Retained<VZVirtualMachine>,
    config: VmConfig,
    window: Option<Retained<NSWindow>>,
    /// Keeps other processes away from the VM's files.
    _lock: File,
}

/// Runs the process until its VM has ended. Only returns if it cannot start.
pub fn run(bundle: Bundle, console_socket: PathBuf, listener: UnixListener) -> Result<(), String> {
    let mtm = MainThreadMarker::new().ok_or("the engine must run on the main thread")?;
    let app = NSApplication::sharedApplication(mtm);
    // No Dock icon until there is a window.
    app.setActivationPolicy(NSApplicationActivationPolicy::Prohibited);
    let delegate = Delegate::new(mtm);
    app.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));

    // Without this, macOS may slow down a VM whose window is hidden. It lasts until exit.
    let activity = NSProcessInfo::processInfo().beginActivityWithOptions_reason(
        NSActivityOptions::UserInitiatedAllowingIdleSystemSleep,
        ns_string!("Running a virtual machine"),
    );

    let reporter = Arc::new(Reporter::new());
    let engine = Rc::new(Engine {
        mtm,
        bundle,
        console_socket,
        reporter: reporter.clone(),
        delegate,
        machine: RefCell::default(),
        installer: RefCell::default(),
    });
    ENGINE.with(|cell| cell.set(engine).ok());

    thread::spawn(move || {
        control::serve(&listener, &reporter, |command| {
            DispatchQueue::main().exec_async(move || Engine::current().handle(command));
        });
        eprintln!("the daemon left before starting the VM");
        std::process::exit(0);
    });

    app.run();
    drop(activity);
    Ok(())
}

impl Engine {
    /// The engine of this process. Panics when called off the main thread.
    pub(super) fn current() -> Rc<Self> {
        ENGINE.with(|cell| cell.get().cloned().expect("called off the main thread"))
    }

    fn handle(&self, command: EngineCommand) {
        match command {
            EngineCommand::Start { window } => self.start(window),
            EngineCommand::InstallMacos { restore_image } => self.install_macos(&restore_image),
            EngineCommand::Pause => self.pause(),
            EngineCommand::Resume => self.resume(),
            EngineCommand::RequestStop => self.request_stop(),
            EngineCommand::ForceStop => self.force_stop(),
            EngineCommand::ShowWindow => self.show_window(),
            // All of them wait for the next start.
            EngineCommand::SettingsChanged => {}
        }
    }

    /// Reports how the VM ended and exits. One process never runs a second VM.
    pub(super) fn finish(&self, error: Option<String>) -> ! {
        if let Some(error) = &error {
            eprintln!("ended: {error}");
        }
        self.reporter.ended(error);
        std::process::exit(0)
    }

    pub(super) fn vm(&self) -> Option<Retained<VZVirtualMachine>> {
        self.machine.borrow().as_ref().map(|m| m.vm.clone())
    }

    fn start(&self, window: bool) {
        self.reporter.set_state(EngineState::Starting);
        let vm = match self.prepare() {
            Ok(vm) => vm,
            Err(error) => self.finish(Some(error)),
        };
        let done = RcBlock::new(move |error: *mut NSError| {
            let engine = Self::current();
            if let Err(error) = check(error) {
                engine.finish(Some(error));
            }
            engine.reporter.set_state(EngineState::Running);
            if window {
                engine.show_window();
            }
        });
        // SAFETY: main thread; the VM is new and therefore stopped.
        unsafe { vm.startWithCompletionHandler(&done) };
    }

    fn prepare(&self) -> Result<Retained<VZVirtualMachine>, String> {
        let config = self.bundle.load().map_err(|error| error.to_string())?;
        let lock = self.lock_bundle()?;
        let console = match config.guest {
            Guest::Linux { .. } => Some(
                console::open(&self.bundle.console_log(), &self.console_socket)
                    .map_err(|error| format!("cannot open the serial console: {error}"))?,
            ),
            Guest::Macos {} => None,
            Guest::Windows { .. } => return Err("Windows needs the other engine".into()),
        };
        let configuration = configuration::build(&config, &self.bundle, console)?;
        self.reporter.allocated(Allocation {
            cpus: config.cpus,
            memory_mib: config.memory_mib,
        });
        Ok(self.create_machine(&configuration, config, lock))
    }

    pub(super) fn lock_bundle(&self) -> Result<File, String> {
        let path = self.bundle.lock_file();
        let lock = File::create(&path).map_err(|error| format!("{}: {error}", path.display()))?;
        lock.try_lock()
            .map_err(|_| "another process is using this VM")?;
        Ok(lock)
    }

    /// `configuration` must come from [`configuration::build`].
    pub(super) fn create_machine(
        &self,
        configuration: &VZVirtualMachineConfiguration,
        config: VmConfig,
        lock: File,
    ) -> Retained<VZVirtualMachine> {
        // SAFETY: main thread, and `build` has validated the configuration. The VM refers to its
        // delegate weakly; the engine keeps it alive.
        let vm = unsafe {
            let vm =
                VZVirtualMachine::initWithConfiguration(VZVirtualMachine::alloc(), configuration);
            vm.setDelegate(Some(ProtocolObject::from_ref(&*self.delegate)));
            vm
        };
        *self.machine.borrow_mut() = Some(Machine {
            vm: vm.clone(),
            config,
            window: None,
            _lock: lock,
        });
        vm
    }

    fn pause(&self) {
        // SAFETY: main thread; the framework is asked first whether the call is allowed.
        let Some(vm) = self.vm().filter(|vm| unsafe { vm.canPause() }) else {
            return self.reject("the VM cannot be paused right now");
        };
        self.reporter.set_state(EngineState::Pausing);
        // SAFETY: as above.
        unsafe { vm.pauseWithCompletionHandler(&Self::settle_block(EngineState::Paused)) };
    }

    fn resume(&self) {
        // SAFETY: main thread; the framework is asked first whether the call is allowed.
        let Some(vm) = self.vm().filter(|vm| unsafe { vm.canResume() }) else {
            return self.reject("the VM cannot be resumed right now");
        };
        self.reporter.set_state(EngineState::Resuming);
        // SAFETY: as above.
        unsafe { vm.resumeWithCompletionHandler(&Self::settle_block(EngineState::Running)) };
    }

    /// Reports `state` on success, and the error with the VM's real state on failure.
    fn settle_block(state: EngineState) -> RcBlock<dyn Fn(*mut NSError)> {
        RcBlock::new(move |error: *mut NSError| {
            let engine = Self::current();
            match check(error) {
                Ok(()) => engine.reporter.set_state(state),
                Err(error) => engine.reject(&error),
            }
        })
    }

    /// The state stays as it is until the guest has shut down, because it may refuse to.
    fn request_stop(&self) {
        // SAFETY: main thread; the framework is asked first whether the call is allowed.
        let Some(vm) = self.vm().filter(|vm| unsafe { vm.canRequestStop() }) else {
            return self.reject("the VM cannot be asked to shut down right now");
        };
        // SAFETY: as above.
        if let Err(error) = unsafe { vm.requestStopWithError() } {
            self.reject(&describe(&error));
        }
    }

    fn force_stop(&self) {
        if self.reporter.state() == EngineState::Installing {
            return self.cancel_install();
        }
        // SAFETY: main thread; the framework is asked first whether the call is allowed.
        let Some(vm) = self.vm().filter(|vm| unsafe { vm.canStop() }) else {
            // There is no VM, or it is between states. Exiting ends it either way.
            self.finish(None);
        };
        self.reporter.set_state(EngineState::Stopping);
        let done = RcBlock::new(|error: *mut NSError| {
            if let Err(error) = check(error) {
                eprintln!("stopping: {error}");
            }
            // Even if that failed: the user asked for the VM to be gone, and exiting does that.
            Self::current().finish(None);
        });
        // SAFETY: as above.
        unsafe { vm.stopWithCompletionHandler(&done) };
    }

    fn show_window(&self) {
        let mut machine = self.machine.borrow_mut();
        let Some(machine) = machine.as_mut() else {
            return;
        };
        let window = machine
            .window
            .get_or_insert_with(|| window::create(self.mtm, &machine.vm, &machine.config));
        window::show(self.mtm, window);
    }

    fn reject(&self, message: &str) {
        self.reporter
            .reject(self.actual_state(), message.to_owned());
    }

    fn actual_state(&self) -> EngineState {
        if self.installer.borrow().is_some() {
            return EngineState::Installing;
        }
        let Some(vm) = self.vm() else {
            return self.reporter.state();
        };
        // SAFETY: main thread.
        match unsafe { vm.state() } {
            VZVirtualMachineState::Running => EngineState::Running,
            VZVirtualMachineState::Paused
            | VZVirtualMachineState::Saving
            | VZVirtualMachineState::Restoring => EngineState::Paused,
            VZVirtualMachineState::Starting => EngineState::Starting,
            VZVirtualMachineState::Pausing => EngineState::Pausing,
            VZVirtualMachineState::Resuming => EngineState::Resuming,
            // Stopped, failed or on the way there: a delegate call is about to end the process.
            _ => EngineState::Stopping,
        }
    }
}

define_class!(
    // SAFETY: NSObject has no rules for subclasses, and this class does not implement Drop.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "PerpEngineDelegate"]
    struct Delegate;

    // SAFETY: nothing to uphold.
    unsafe impl NSObjectProtocol for Delegate {}

    // SAFETY: the signatures match the protocol. The VM calls these on the main thread.
    unsafe impl VZVirtualMachineDelegate for Delegate {
        #[unsafe(method(guestDidStopVirtualMachine:))]
        fn guest_did_stop(&self, _vm: &VZVirtualMachine) {
            Engine::current().finish(None);
        }

        #[unsafe(method(virtualMachine:didStopWithError:))]
        fn did_stop_with_error(&self, _vm: &VZVirtualMachine, error: &NSError) {
            Engine::current().finish(Some(describe(error)));
        }

        #[unsafe(method(virtualMachine:networkDevice:attachmentWasDisconnectedWithError:))]
        fn network_disconnected(
            &self,
            _vm: &VZVirtualMachine,
            _device: &VZNetworkDevice,
            error: &NSError,
        ) {
            eprintln!("the network was disconnected: {}", describe(error));
        }
    }

    // SAFETY: the signature matches the protocol.
    unsafe impl NSApplicationDelegate for Delegate {
        /// Quitting would pull the plug, so ask the guest to shut down instead. The process
        /// exits when it has.
        #[unsafe(method(applicationShouldTerminate:))]
        fn should_terminate(&self, _app: &NSApplication) -> NSApplicationTerminateReply {
            Engine::current().request_stop();
            NSApplicationTerminateReply::TerminateCancel
        }
    }
);

impl Delegate {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(());
        // SAFETY: NSObject's `init` takes no arguments and returns the object.
        unsafe { msg_send![super(this), init] }
    }
}
