//! A window that shows the VM's screen. Closing it only hides it; the VM keeps running.

use objc2::rc::Retained;
use objc2::{MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSBackingStoreType, NSWindow, NSWindowStyleMask,
};
use objc2_foundation::{NSPoint, NSRect, NSSize, NSString};
use objc2_virtualization::{VZVirtualMachine, VZVirtualMachineView};
use perp_config::VmConfig;

pub fn create(
    mtm: MainThreadMarker,
    vm: &VZVirtualMachine,
    config: &VmConfig,
) -> Retained<NSWindow> {
    let size = NSSize::new(config.display.width.into(), config.display.height.into());
    let frame = NSRect::new(NSPoint::ZERO, size);
    // SAFETY: main thread. The window is kept by the engine, so it must not free itself on close.
    unsafe {
        let view = VZVirtualMachineView::initWithFrame(VZVirtualMachineView::alloc(mtm), frame);
        view.setVirtualMachine(Some(vm));
        view.setCapturesSystemKeys(true);
        view.setAutomaticallyReconfiguresDisplay(true);

        let window = NSWindow::initWithContentRect_styleMask_backing_defer(
            NSWindow::alloc(mtm),
            frame,
            NSWindowStyleMask::Titled
                | NSWindowStyleMask::Closable
                | NSWindowStyleMask::Miniaturizable
                | NSWindowStyleMask::Resizable,
            NSBackingStoreType::Buffered,
            false,
        );
        window.setReleasedWhenClosed(false);
        window.setTitle(&NSString::from_str(&config.name));
        window.setContentMinSize(NSSize::new(320.0, 240.0));
        window.setContentView(Some(&view));
        window.makeFirstResponder(Some(&view));
        window.center();
        window
    }
}

pub fn show(mtm: MainThreadMarker, window: &NSWindow) {
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Regular);
    window.makeKeyAndOrderFront(None);
    app.activate();
}
