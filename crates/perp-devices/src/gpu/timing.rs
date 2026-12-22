//! How long the parts of a request take, to find out what is worth making faster.

use std::fmt;
use std::time::{Duration, Instant};

#[derive(Default)]
struct Span {
    count: u32,
    total: Duration,
    longest: Duration,
}

impl Span {
    fn add(&mut self, time: Duration) {
        self.count = self.count.saturating_add(1);
        self.total += time;
        self.longest = self.longest.max(time);
    }
}

impl fmt::Display for Span {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let micros = |time: Duration| time.as_secs_f64() * 1e6;
        let middle = micros(self.total) / f64::from(self.count.max(1));
        let longest = micros(self.longest);
        write!(f, "{} × {middle:.1} µs (at most {longest:.0})", self.count)
    }
}

/// Everything since the last report.
#[derive(Default)]
pub struct Timing {
    /// From the driver's call until the graphics thread is awake.
    wake: Span,
    /// Requests, until they are answered or have to wait.
    execute: Span,
    /// From a request until what it waits for is finished.
    finish: Span,
    /// From then until the driver has the answer.
    answer: Span,
}

impl Timing {
    pub fn woke(&mut self, called: Instant) {
        self.wake.add(called.elapsed());
    }

    pub fn executed(&mut self, since: Instant) {
        self.execute.add(since.elapsed());
    }

    pub fn answered(&mut self, asked: Instant, finished: Instant) {
        self.finish.add(finished.saturating_duration_since(asked));
        self.answer.add(finished.elapsed());
    }

    /// Prints it and starts again.
    pub fn report(&mut self) {
        let Self {
            wake,
            execute,
            finish,
            answer,
        } = std::mem::take(self);
        eprintln!(
            "graphics: waking up {wake}, requests {execute}, drawing {finish}, answering {answer}"
        );
    }
}
