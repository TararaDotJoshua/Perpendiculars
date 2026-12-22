//! Keeps the Mac from falling asleep by itself while the guest works hard.
//!
//! A simulation can take a night, and nobody touches the Mac in that time. Its screen may go dark.
//! A guest that does next to nothing does not keep the Mac awake: its clock goes on, so after a
//! sleep it has the right time.

use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::{NSObjectProtocol, ProtocolObject};
use objc2_foundation::{NSActivityOptions, NSProcessInfo, ns_string};
use std::time::Duration;

/// How many processors are hard work. A program with a single thread has to be enough,
const HARD: f64 = 0.8;
/// and it may stop for a while, for example to write its results.
const EASY: f64 = 0.4;
/// The work counts over about this time, in seconds, so that opening a program is not enough.
const MEMORY: f64 = 60.0;

#[derive(Default)]
pub struct Awake {
    work: Work,
    /// The Mac stays awake as long as this exists.
    activity: Option<Activity>,
}

impl Awake {
    /// Takes how many processors were busy for this time.
    pub fn step(&mut self, busy: f64, time: Duration) {
        match (self.work.step(busy, time), &self.activity) {
            (true, None) => self.activity = Some(Activity::begin()),
            (false, Some(_)) => self.activity = None,
            _ => {}
        }
    }

    /// The guest does nothing for now.
    pub fn rest(&mut self) {
        *self = Self::default();
    }
}

#[derive(Default)]
struct Work {
    average: f64,
    is_hard: bool,
}

impl Work {
    fn step(&mut self, busy: f64, time: Duration) -> bool {
        // All processors of the Mac should not take longer to forget than one.
        self.average += (busy.min(2.0) - self.average) * (time.as_secs_f64() / MEMORY).min(1.0);
        self.is_hard = self.average > if self.is_hard { EASY } else { HARD };
        self.is_hard
    }
}

struct Activity(#[expect(dead_code)] Retained<ProtocolObject<dyn NSObjectProtocol>>);

impl Activity {
    fn begin() -> Self {
        // Without a pool, something would hold on to it forever.
        autoreleasepool(|_| {
            Self(
                NSProcessInfo::processInfo().beginActivityWithOptions_reason(
                    NSActivityOptions::IdleSystemSleepDisabled,
                    ns_string!("a virtual machine works hard"),
                ),
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_long_work_counts() {
        let mut work = Work::default();
        let mut run = |busy, seconds| {
            (0..seconds * 10).fold(false, |_, _| work.step(busy, Duration::from_millis(100)))
        };
        assert!(!run(0.2, 3600));
        // A program starts.
        assert!(!run(4.0, 15));
        assert!(!run(0.1, 300));
        // One thread calculates, and stops for a moment.
        assert!(run(1.0, 180));
        assert!(run(0.05, 45));
        assert!(run(1.0, 60));
        assert!(!run(0.1, 180));
        // Many do.
        assert!(run(10.0, 60));
        assert!(!run(0.1, 200));
    }
}
