//! Decides which vCPUs macOS runs before other programs.
//!
//! A vCPU that sleeps most of the time should react at once, because somebody waits for it: for
//! sound, for a picture, or for a file. One that calculates for minutes should not get in the way
//! of the Mac. It does not have to: it never sleeps, so it never waits to be woken either.
//!
//! But it should stay on a fast processor. When the parts of a simulation wait for each other, a
//! single one on a slow processor holds up all of them. With two other busy programs on an M1 Pro,
//! a solver with eight threads lost a quarter of its speed that way, and half in Windows.
//!
//! Two other ways were worse. Only the vCPUs that work most got a fast processor: Windows moves its
//! threads around so often that a solver's kept ending up on one of the others. And Windows heard
//! which vCPUs are slow: it put a solver without a window onto those two alone after some seconds.

use crate::awake::Awake;
use crate::power::Power;
use perp_hv::{Haste, Thread};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

const STEP: Duration = Duration::from_millis(8);
/// How long to wait while there is nothing to watch, to save energy.
const REST: Duration = Duration::from_millis(50);
/// Whether a vCPU works hard shows over a time like this, in seconds.
const MEMORY: f64 = 0.1;

/// Work that a vCPU may do in a hurry. It earns more while it sleeps.
const MOST_CREDIT: f64 = 0.060;
/// After it has used all of that up, it hurries again once it has earned this much.
const ENOUGH_CREDIT: f64 = 0.030;
/// How much it earns in each second, so that this share of a processor lasts forever.
const EARNINGS: f64 = 0.5;

/// For how long all vCPUs hurry, whatever they did before, after an interrupt that cannot wait: until
/// the guest has answered it, but not forever,
const ALERT: Duration = Duration::from_millis(100);
/// and then a little longer, for what the guest has to do because of it.
const AFTERWARDS: Duration = Duration::from_millis(5);

/// The vCPUs' threads, in the order in which they started.
pub struct Runners(Mutex<(Vec<Thread>, Pace)>);

impl Default for Runners {
    fn default() -> Self {
        let processors = std::thread::available_parallelism().map_or(1, usize::from);
        // The Mac keeps a third for itself.
        let most = processors as f64 * 2.0 / 3.0;
        let pace = Pace::new(most, perp_hv::fast_processors());
        Self(Mutex::new((Vec::new(), pace)))
    }
}

impl Runners {
    fn lock(&self) -> MutexGuard<'_, (Vec<Thread>, Pace)> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Adds the thread that calls this.
    pub fn join(&self) {
        let thread = Thread::current();
        thread.set_haste(Haste::Hurried);
        let (threads, pace) = &mut *self.lock();
        pace.add(thread.used());
        threads.push(thread);
    }

    /// Has all vCPUs run at once, because the guest has only milliseconds for something. Any of
    /// them may be the one that does it in the end.
    pub fn alert(&self) {
        let (threads, pace) = &mut *self.lock();
        for index in pace.alert(Instant::now() + ALERT) {
            threads[index].set_haste(Haste::Hurried);
        }
    }

    /// The guest has heard of what the alert was for.
    pub fn answered(&self) {
        self.lock().1.answered(Instant::now() + AFTERWARDS);
    }

    /// Watches over the vCPUs until the machine stops.
    pub fn watch(&self, power: &Power) {
        perp_hv::hurry();
        let mut last = Instant::now();
        let mut is_idle = false;
        let mut awake = Awake::default();
        loop {
            if power.is_paused() {
                awake.rest();
            }
            if power.wait_to_run().is_none() {
                return;
            }
            std::thread::sleep(if is_idle { REST } else { STEP });
            let (threads, pace) = &mut *self.lock();
            let used: Vec<Duration> = threads.iter().map(Thread::used).collect();
            let now = Instant::now();
            for (index, haste) in pace.step(&used, now, now - last) {
                threads[index].set_haste(haste);
            }
            is_idle = pace.is_idle();
            awake.step(pace.work(), now - last);
            last = now;
        }
    }
}

struct Pace {
    /// How many may keep a fast processor.
    fast: usize,
    /// How many processors all vCPUs together may use in a hurry.
    most: f64,
    runners: Vec<Runner>,
    /// Until then, nobody stops to hurry.
    alert: Option<Instant>,
}

struct Runner {
    /// Whether it has worked little enough lately to go before others.
    is_eager: bool,
    used: Duration,
    credit: f64,
    haste: Haste,
    /// The share of the time that it worked lately.
    share: f64,
}

impl Pace {
    fn new(most: f64, fast: usize) -> Self {
        Self {
            fast,
            most,
            runners: Vec::new(),
            alert: None,
        }
    }

    fn add(&mut self, used: Duration) {
        self.runners.push(Runner {
            is_eager: true,
            used,
            credit: MOST_CREDIT,
            haste: Haste::Hurried,
            share: 0.0,
        });
    }

    /// Returns who has to start to hurry.
    fn alert(&mut self, until: Instant) -> Vec<usize> {
        self.alert = Some(until);
        let runners = self.runners.iter_mut().enumerate();
        runners
            .filter_map(|(index, runner)| {
                let before = std::mem::replace(&mut runner.haste, Haste::Hurried);
                (before != Haste::Hurried).then_some(index)
            })
            .collect()
    }

    /// The alert ends then, unless it would have ended sooner.
    fn answered(&mut self, until: Instant) {
        self.alert = self.alert.map(|old| old.min(until));
    }

    fn is_idle(&self) -> bool {
        self.runners.iter().all(|runner| runner.share < 0.05)
    }

    /// How many processors all of them together keep busy.
    fn work(&self) -> f64 {
        self.runners.iter().map(|runner| runner.share).sum()
    }

    /// Takes for how long each vCPU has worked altogether, and returns what should change.
    fn step(&mut self, used: &[Duration], now: Instant, passed: Duration) -> Vec<(usize, Haste)> {
        let is_alert = self.alert.is_some_and(|until| now < until);
        let passed = passed.as_secs_f64();
        let mut hurried_work = Vec::new();
        for (index, (runner, &used)) in self.runners.iter_mut().zip(used).enumerate() {
            let work = used.saturating_sub(runner.used).as_secs_f64();
            runner.used = used;
            runner.credit = (runner.credit + passed * EARNINGS - work).clamp(0.0, MOST_CREDIT);
            let share = work / passed.max(1e-6);
            runner.share += (share - runner.share) * (passed / MEMORY).min(1.0);
            if runner.haste == Haste::Hurried {
                hurried_work.push((work, index));
            }
        }
        // If they are too many at once, those that work most have to stop.
        hurried_work.sort_by(|a, b| b.0.total_cmp(&a.0));
        let mut sum: f64 = hurried_work.iter().map(|(work, _)| work).sum();
        for (work, index) in hurried_work {
            if sum <= self.most * passed {
                break;
            }
            sum -= work;
            self.runners[index].credit = 0.0;
        }
        // If there are not enough fast processors for all, macOS had better take turns. The guest
        // moves its work around, so how many vCPUs are busy says less than how busy they all are.
        // One more is all right: something small always runs besides, and the Mac still has a slow
        // processor left.
        let hard_work = if self.work() <= self.fast as f64 + 1.0 {
            Haste::Steady
        } else {
            Haste::Usual
        };
        let mut changes = Vec::new();
        for (index, runner) in self.runners.iter_mut().enumerate() {
            let enough = if runner.is_eager { 0.0 } else { ENOUGH_CREDIT };
            runner.is_eager = runner.credit > enough;
            let is_hurried = runner.is_eager || is_alert && runner.haste == Haste::Hurried;
            let haste = if is_hurried {
                Haste::Hurried
            } else {
                hard_work
            };
            if haste != runner.haste {
                runner.haste = haste;
                changes.push((index, haste));
            }
        }
        changes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Lets vCPUs work for these shares of the time, and returns which ones hurry at the end, and
    /// how often anything changed.
    fn run(
        pace: &mut Pace,
        total: &mut [Duration],
        shares: &[f64],
        steps: u32,
    ) -> (Vec<bool>, usize) {
        let mut changes = 0;
        for _ in 0..steps {
            for (total, share) in total.iter_mut().zip(shares) {
                *total += STEP.mul_f64(*share);
            }
            changes += pace.step(total, Instant::now(), STEP).len();
        }
        (hurried(pace), changes)
    }

    fn hurried(pace: &Pace) -> Vec<bool> {
        let runners = pace.runners.iter();
        runners.map(|r| r.haste == Haste::Hurried).collect()
    }

    fn pace(runners: usize) -> Pace {
        let mut pace = Pace::new(6.0, 8);
        (0..runners).for_each(|_| pace.add(Duration::ZERO));
        pace
    }

    #[test]
    fn everybody_hurries_when_it_matters() {
        let mut pace = pace(2);
        let mut total = [Duration::ZERO; 2];
        let (hurried, _) = run(&mut pace, &mut total, &[1.0, 0.0], 100);
        assert_eq!(hurried, [false, true]);
        let now = Instant::now();
        assert_eq!(pace.alert(now + ALERT), [0]);
        assert!(pace.alert(now + ALERT).is_empty());
        total[0] += STEP;
        assert_eq!(pace.step(&total, now, STEP), []);
        total[0] += STEP;
        assert_eq!(pace.step(&total, now + ALERT, STEP), [(0, Haste::Steady)]);

        // An answer ends it sooner, but never later.
        assert_eq!(pace.alert(now + ALERT), [0]);
        pace.answered(now + AFTERWARDS);
        pace.answered(now + ALERT * 2);
        total[0] += STEP;
        assert_eq!(pace.step(&total, now, STEP), []);
        total[0] += STEP;
        assert_eq!(
            pace.step(&total, now + AFTERWARDS, STEP),
            [(0, Haste::Steady)]
        );
    }

    #[test]
    fn hard_workers_do_not_hurry() {
        let mut pace = pace(3);
        let mut total = [Duration::ZERO; 3];
        let result = run(&mut pace, &mut total, &[1.0, 0.45, 0.0], 100);
        assert_eq!(result, (vec![false, true, true], 1));
        // A short sleep is not enough, but a longer one is.
        assert_eq!(run(&mut pace, &mut total, &[0.0; 3], 7).1, 0);
        assert_eq!(run(&mut pace, &mut total, &[0.0; 3], 1).1, 1);
    }

    #[test]
    fn the_mac_keeps_some_processors() {
        let mut pace = pace(10);
        let mut total = [Duration::ZERO; 10];
        let (hurried, _) = run(&mut pace, &mut total, &[1.0; 10], 1);
        assert_eq!(hurried.iter().filter(|hurried| **hurried).count(), 6);
        let (hurried, _) = run(&mut pace, &mut total, &[1.0; 10], 20);
        assert_eq!(hurried, [false; 10]);
    }

    #[test]
    fn hard_workers_keep_the_fast_processors_if_there_are_enough() {
        let hastes = |pace: &Pace| -> Vec<Haste> { pace.runners.iter().map(|r| r.haste).collect() };
        let mut pace = pace(10);
        let mut total = [Duration::ZERO; 10];
        let mut shares = [1.0; 10];
        shares[8] = 0.02;
        shares[9] = 0.02;
        run(&mut pace, &mut total, &shares, 100);
        assert_eq!(hastes(&pace)[..8], [Haste::Steady; 8]);
        assert_eq!(hastes(&pace)[8..], [Haste::Hurried; 2]);
        // The same work on more of them changes nothing.
        run(&mut pace, &mut total, &[0.85; 10], 100);
        assert_eq!(hastes(&pace), [Haste::Steady; 10]);
        run(&mut pace, &mut total, &[1.0; 10], 100);
        assert_eq!(hastes(&pace), [Haste::Usual; 10]);
        assert!(!pace.is_idle());
        run(&mut pace, &mut total, &[0.01; 10], 100);
        assert!(pace.is_idle());
    }
}
