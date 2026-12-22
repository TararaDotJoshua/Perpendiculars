//! How soon macOS lets our threads run.
//!
//! macOS saves energy by not being quick: when a usual thread has something to do again, it often
//! waits for milliseconds until a processor is free that macOS considers good enough. That is as
//! true for threads that a person waits for. A guest goes to sleep and wakes up thousands of
//! times each second, so it would be slow all the time. Threads with a fixed priority do not wait.

use std::time::Duration;

/// How a thread competes with those of other programs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Haste {
    /// Like any other. macOS likes to move such threads to the slow processors when there is
    /// anything else to do.
    Usual,
    /// Keeps a fast processor for as long as it works, unless the Mac needs that for what a person
    /// sees. There must not be more of these than fast processors, or other programs would have to
    /// wait for as long as they work.
    Steady,
    /// Runs before everything except the sound and the screen. For threads that never work for
    /// long, because the Mac cannot do anything else on that processor.
    Hurried,
}

/// How many processors are not of the slow and economical kind.
pub fn fast_processors() -> usize {
    let mut count = 0_i32;
    let mut size = size_of_val(&count);
    // SAFETY: the name ends with a zero, and `count` has the size that goes with it.
    let status = unsafe {
        libc::sysctlbyname(
            c"hw.perflevel0.physicalcpu".as_ptr(),
            (&raw mut count).cast(),
            &raw mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    match usize::try_from(count) {
        Ok(count @ 1..) if status == 0 => count,
        _ => 1,
    }
}

/// A thread of this process, whose priority another one can change.
pub struct Thread(libc::thread_t);

impl Thread {
    pub fn current() -> Self {
        // SAFETY: has no conditions. The name stays ours until we give it back.
        #[expect(deprecated, reason = "the replacement is a whole crate")]
        Self(unsafe { libc::mach_thread_self() })
    }

    pub fn set_haste(&self, haste: Haste) {
        const USUAL: i32 = 31;
        // The windows of the Mac's programs have 47, and work that somebody waits for has this.
        const STEADY: i32 = 37;
        // The highest priority that programs can have.
        const HIGHEST: i32 = 63;
        let priority = match haste {
            Haste::Usual => USUAL,
            Haste::Steady => STEADY,
            Haste::Hurried => HIGHEST,
        };
        let mut kind = libc::thread_extended_policy {
            timeshare: (haste == Haste::Usual).into(),
        };
        let mut importance = libc::thread_precedence_policy {
            importance: priority - USUAL,
        };
        // SAFETY: each policy has the type and the size that go with its name. A thread that has
        // ended is an error, which does not matter. Nor do others: it would just not be faster.
        unsafe {
            libc::thread_policy_set(
                self.0,
                libc::THREAD_EXTENDED_POLICY as u32,
                (&raw mut kind).cast(),
                libc::THREAD_EXTENDED_POLICY_COUNT,
            );
            libc::thread_policy_set(
                self.0,
                libc::THREAD_PRECEDENCE_POLICY as u32,
                (&raw mut importance).cast(),
                libc::THREAD_PRECEDENCE_POLICY_COUNT,
            );
        }
    }

    /// For how long the thread has been running altogether.
    pub fn used(&self) -> Duration {
        // SAFETY: only numbers, for which zero is fine.
        let mut info: libc::thread_basic_info = unsafe { std::mem::zeroed() };
        let mut count = libc::THREAD_BASIC_INFO_COUNT;
        // SAFETY: `info` has the type and the size that go with the name.
        let status = unsafe {
            libc::thread_info(
                self.0,
                libc::THREAD_BASIC_INFO as u32,
                (&raw mut info).cast(),
                &raw mut count,
            )
        };
        if status != 0 {
            return Duration::ZERO;
        }
        [info.user_time, info.system_time]
            .map(|time| {
                let seconds = Duration::from_secs(time.seconds.try_into().unwrap_or(0));
                seconds + Duration::from_micros(time.microseconds.try_into().unwrap_or(0))
            })
            .iter()
            .sum()
    }
}

impl Drop for Thread {
    fn drop(&mut self) {
        // SAFETY: gives back the name that we got. The first one always means this process.
        unsafe { mach_port_deallocate(mach_task_self_, self.0) };
    }
}

unsafe extern "C" {
    static mach_task_self_: libc::mach_port_t;
    fn mach_port_deallocate(task: libc::mach_port_t, name: libc::mach_port_t) -> i32;
}

/// Has macOS run this thread before others, because a person waits for what it does. Only for
/// threads that never work for long.
pub fn hurry() {
    Thread::current().set_haste(Haste::Hurried);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn a_thread_can_hurry_and_stop_it() {
        let thread = Thread::current();
        let usual = current_priority(&thread);
        hurry();
        // Whoever starts the tests may have made them nicer to others, as shells do in the background.
        // SAFETY: only numbers; 0 is this process.
        let nice = unsafe { libc::getpriority(libc::PRIO_PROCESS, 0) };
        assert_eq!(current_priority(&thread), 63 - nice);
        thread.set_haste(Haste::Steady);
        assert_eq!(current_priority(&thread), 37 - nice);
        thread.set_haste(Haste::Usual);
        assert!(current_priority(&thread) <= usual);
        assert!(fast_processors() > 0);
    }

    fn current_priority(thread: &Thread) -> i32 {
        // SAFETY: only numbers.
        let mut info: libc::thread_extended_info = unsafe { std::mem::zeroed() };
        let mut count = libc::THREAD_EXTENDED_INFO_COUNT;
        // SAFETY: `info` has the type and the size that go with the name.
        let status = unsafe {
            libc::thread_info(
                thread.0,
                libc::THREAD_EXTENDED_INFO as u32,
                (&raw mut info).cast(),
                &raw mut count,
            )
        };
        assert_eq!(status, 0);
        info.pth_priority
    }

    #[test]
    fn work_counts_and_sleep_does_not() {
        let thread = Thread::current();
        let before = thread.used();
        std::thread::sleep(Duration::from_millis(30));
        assert!(thread.used() - before < Duration::from_millis(20));
        let start = Instant::now();
        while start.elapsed() < Duration::from_millis(60) {
            std::hint::spin_loop();
        }
        assert!(thread.used() - before > Duration::from_millis(20));
    }
}
