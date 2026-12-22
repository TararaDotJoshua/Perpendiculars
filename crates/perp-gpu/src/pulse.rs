//! Does something for every picture that the Mac's screen shows.

use objc2::rc::Retained;
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::NSWindow;
use objc2_foundation::{NSObject, NSRunLoop, NSRunLoopCommonModes};
use objc2_quartz_core::{CACurrentMediaTime, CADisplayLink, CAFrameRateRange};
use std::io;
use std::sync::mpsc::{Sender, channel};
use std::thread;
use std::time::Duration;

/// When to do it, as a part of the time between two pictures. macOS collects where the windows are
/// at the start of a picture. Whoever moves one just then is sometimes in this picture and sometimes
/// in the next, and that shows. This leaves enough time before the next one, and not more.
const MOMENT: f64 = 0.75;

define_class!(
    // SAFETY: NSObject has no rules for its subclasses, and this one has no `Drop`.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "PerpPulse"]
    #[ivars = Sender<Duration>]
    struct Target;

    impl Target {
        #[unsafe(method(beat:))]
        fn beat(&self, link: &CADisplayLink) {
            let wanted = link.timestamp() + link.duration() * MOMENT;
            let rest = Duration::try_from_secs_f64(wanted - CACurrentMediaTime());
            let _ = self.ivars().send(rest.unwrap_or_default());
        }
    }
);

/// Goes on until it is dropped.
pub struct Pulse(Retained<CADisplayLink>);

impl Pulse {
    /// Calls `beat` on a thread of its own, shortly before each picture of the screen that the
    /// window is on.
    pub fn new(
        window: &NSWindow,
        main_thread: MainThreadMarker,
        beat: impl Fn() + Send + 'static,
    ) -> io::Result<Self> {
        let (sender, receiver) = channel();
        // Ends together with the target.
        thread::Builder::new().name("pulse".into()).spawn(move || {
            perp_hv::hurry();
            for rest in receiver {
                thread::sleep(rest);
                beat();
            }
        })?;
        let target = Target::alloc(main_thread).set_ivars(sender);
        // SAFETY: this is how NSObject is made.
        let target: Retained<Target> = unsafe { msg_send![super(target), init] };
        // SAFETY: the target has this method, and the link keeps the target.
        let link = unsafe { window.displayLinkWithTarget_selector(&target, sel!(beat:)) };
        // Otherwise macOS may take less, to save power.
        link.setPreferredFrameRateRange(CAFrameRateRange {
            minimum: 60.0,
            maximum: 240.0,
            preferred: 240.0,
        });
        // SAFETY: the mode is one of macOS, and this is the main thread.
        unsafe { link.addToRunLoop_forMode(&NSRunLoop::mainRunLoop(), NSRunLoopCommonModes) };
        Ok(Self(link))
    }
}

impl Drop for Pulse {
    fn drop(&mut self) {
        self.0.invalidate();
    }
}
