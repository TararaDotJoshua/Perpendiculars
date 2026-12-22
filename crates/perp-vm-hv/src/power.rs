//! Which vCPUs are on, and when the whole machine stops.

use perp_hv::Kick;
use std::sync::{Condvar, Mutex, MutexGuard};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// The guest turned itself off, or we were told to stop.
    Off,
    /// The guest wants to start again.
    Reset,
    /// A vCPU cannot go on.
    Crashed,
}

/// Where a vCPU starts, and the value it gets in its first register.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Entry {
    pub address: u64,
    pub argument: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Cpu {
    Off,
    Starting(Entry),
    On,
}

struct State {
    cpus: Vec<Cpu>,
    kicks: Vec<Kick>,
    outcome: Option<Outcome>,
    /// Since when nothing runs, on the Mac's clock.
    paused: Option<u64>,
    /// How long the guest was paused altogether, which its clock must not show.
    missed: u64,
    /// Which vCPUs should say where they are, one bit each.
    reports: u64,
}

pub struct Power {
    state: Mutex<State>,
    changed: Condvar,
}

#[derive(Debug, PartialEq, Eq)]
pub enum StartError {
    NoSuchCpu,
    AlreadyOn,
}

impl Power {
    pub fn new(cpus: u32) -> Self {
        let state = State {
            cpus: vec![Cpu::Off; cpus as usize],
            kicks: Vec::new(),
            outcome: None,
            paused: None,
            missed: 0,
            reports: 0,
        };
        Self {
            state: Mutex::new(state),
            changed: Condvar::new(),
        }
    }

    pub fn start(&self, cpu: u64, entry: Entry) -> Result<(), StartError> {
        let mut state = self.lock();
        let index = usize::try_from(cpu).map_err(|_| StartError::NoSuchCpu)?;
        let cpu = state.cpus.get_mut(index).ok_or(StartError::NoSuchCpu)?;
        if *cpu != Cpu::Off {
            return Err(StartError::AlreadyOn);
        }
        *cpu = Cpu::Starting(entry);
        self.changed.notify_all();
        Ok(())
    }

    pub fn is_on(&self, cpu: u64) -> Option<bool> {
        let index = usize::try_from(cpu).ok()?;
        self.lock().cpus.get(index).map(|cpu| *cpu != Cpu::Off)
    }

    /// Waits until this vCPU should run. Returns nothing once the machine stops.
    pub fn wait_for_start(&self, cpu: u32) -> Option<Entry> {
        let mut state = self.lock();
        loop {
            if state.outcome.is_some() {
                return None;
            }
            let cpu = &mut state.cpus[cpu as usize];
            if let Cpu::Starting(entry) = *cpu {
                *cpu = Cpu::On;
                return Some(entry);
            }
            state = self
                .changed
                .wait(state)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }

    pub fn turned_off(&self, cpu: u32) {
        self.lock().cpus[cpu as usize] = Cpu::Off;
    }

    /// Lets [`stop`](Self::stop) interrupt a vCPU that is running guest code.
    pub fn register(&self, kick: Kick) {
        let mut state = self.lock();
        state.kicks.push(kick);
        self.changed.notify_all();
    }

    /// Waits until `count` vCPUs are registered. Returns false if the machine stops instead.
    pub fn wait_for_registered(&self, count: usize) -> bool {
        let mut state = self.lock();
        while state.kicks.len() < count && state.outcome.is_none() {
            state = self
                .changed
                .wait(state)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
        state.outcome.is_none()
    }

    /// Stops the machine. Only the first reason counts.
    pub fn stop(&self, outcome: Outcome) {
        let mut state = self.lock();
        state.outcome.get_or_insert(outcome);
        for kick in &state.kicks {
            kick.kick();
        }
        self.changed.notify_all();
    }

    pub fn pause(&self) {
        let mut state = self.lock();
        state.paused.get_or_insert_with(perp_hv::now);
        state.kicks.iter().for_each(|kick| kick.kick());
    }

    pub fn resume(&self) {
        let mut state = self.lock();
        if let Some(since) = state.paused.take() {
            state.missed += perp_hv::now().saturating_sub(since);
        }
        self.changed.notify_all();
    }

    pub fn is_paused(&self) -> bool {
        self.lock().paused.is_some()
    }

    /// Waits until a vCPU that is on may run guest code. Returns how long the guest was paused so
    /// far, or nothing once the machine stops.
    pub fn wait_to_run(&self) -> Option<u64> {
        let mut state = self.lock();
        while state.outcome.is_none() && state.paused.is_some() {
            state = self
                .changed
                .wait(state)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
        state.outcome.is_none().then_some(state.missed)
    }

    /// Makes every vCPU say where it is, for finding out why a guest hangs.
    pub fn report(&self) {
        let mut state = self.lock();
        state.reports = u64::MAX;
        state.kicks.iter().for_each(|kick| kick.kick());
    }

    /// Whether this vCPU should say where it is. Only once for each report.
    pub fn should_report(&self, cpu: u32) -> bool {
        let mut state = self.lock();
        let bit = 1 << (cpu % u64::BITS);
        let is_wanted = state.reports & bit != 0;
        state.reports &= !bit;
        is_wanted
    }

    pub fn outcome(&self) -> Option<Outcome> {
        self.lock().outcome
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pause_holds_vcpus_and_is_not_on_the_clock() {
        let power = Power::new(1);
        assert_eq!(power.wait_to_run(), Some(0));
        power.pause();
        std::thread::scope(|scope| {
            let vcpu = scope.spawn(|| power.wait_to_run());
            std::thread::sleep(std::time::Duration::from_millis(20));
            assert!(!vcpu.is_finished());
            power.resume();
            assert!(vcpu.join().unwrap().unwrap() > 0);
        });
        power.resume();
        power.pause();
        power.stop(Outcome::Off);
        assert_eq!(power.wait_to_run(), None);
    }

    #[test]
    fn each_vcpu_reports_once() {
        let power = Power::new(2);
        assert!(!power.should_report(0));
        power.report();
        assert!(power.should_report(1) && power.should_report(0));
        assert!(!power.should_report(1));
    }

    #[test]
    fn cpus_start_once() {
        let power = Power::new(2);
        let entry = Entry {
            address: 1,
            argument: 2,
        };
        assert_eq!(power.start(2, entry), Err(StartError::NoSuchCpu));
        assert_eq!(power.start(u64::MAX, entry), Err(StartError::NoSuchCpu));
        assert_eq!(power.start(1, entry), Ok(()));
        assert_eq!(power.start(1, entry), Err(StartError::AlreadyOn));
        assert_eq!(power.wait_for_start(1), Some(entry));
        assert_eq!(power.is_on(1), Some(true));
        power.turned_off(1);
        assert_eq!(power.start(1, entry), Ok(()));
        power.stop(Outcome::Reset);
        power.stop(Outcome::Off);
        assert_eq!(power.wait_for_start(1), None);
        assert_eq!(power.outcome(), Some(Outcome::Reset));
    }
}
