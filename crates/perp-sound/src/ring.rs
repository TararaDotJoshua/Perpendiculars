//! What is on its way from the guest to the Mac's output, and how fast more should come.
//!
//! The guest's sound arrives a little at a time, and the output takes it in larger pieces, on a
//! thread that must never wait. So a few milliseconds are always kept in between. The two sides
//! have clocks that do not agree exactly. The guest's follows the output's: when too much is in
//! between, the guest gets to play a little slower.

use perp_devices::hda::Frame;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

/// Far more than is ever kept, to survive a slow start of the output. A power of two.
const CAPACITY: u64 = 1 << 15;
/// Kept in addition to what the output takes at once, in seconds. Grows if that is too little.
/// The guest sometimes keeps the card waiting that long.
const FIRST_MARGIN: f64 = 0.020;
const MARGIN_STEP: f64 = 0.005;
const MOST_MARGIN: f64 = 0.100;

/// One side writes, and one side reads.
pub struct Ring {
    frames: Box<[AtomicU64]>,
    written: AtomicU64,
    read: AtomicU64,
    /// Nothing before this is played any more.
    start: AtomicU64,
    /// How many frames should be left after the reader took a piece.
    kept: AtomicU32,
    /// Whether the reader waits until there are enough for that.
    filling: AtomicBool,
    /// The most that was taken at once.
    piece: AtomicU32,
    /// The guest has nothing more to say, so running dry is no accident.
    ending: AtomicBool,
    /// How often that did happen by accident.
    gaps: AtomicU32,
}

impl Default for Ring {
    fn default() -> Self {
        Self {
            frames: (0..CAPACITY).map(|_| AtomicU64::new(0)).collect(),
            written: AtomicU64::new(0),
            read: AtomicU64::new(0),
            start: AtomicU64::new(0),
            kept: AtomicU32::new(0),
            filling: AtomicBool::new(true),
            piece: AtomicU32::new(0),
            ending: AtomicBool::new(false),
            gaps: AtomicU32::new(0),
        }
    }
}

fn pack([left, right]: Frame) -> u64 {
    u64::from(left.to_bits()) << 32 | u64::from(right.to_bits())
}

fn unpack(frame: u64) -> Frame {
    // `as` keeps the lower half.
    [(frame >> 32) as u32, frame as u32].map(f32::from_bits)
}

impl Ring {
    fn slot(&self, index: u64) -> &AtomicU64 {
        &self.frames[(index % CAPACITY) as usize]
    }

    /// Drops what does not fit, which only happens while nobody reads.
    pub fn push(&self, frames: &[Frame]) {
        let mut at = self.written.load(Ordering::Relaxed);
        let end = self.read.load(Ordering::Acquire) + CAPACITY;
        for &frame in frames {
            if at == end {
                break;
            }
            self.slot(at).store(pack(frame), Ordering::Relaxed);
            at += 1;
        }
        self.written.store(at, Ordering::Release);
    }

    /// Fills `out` with left and right in turn, and with silence once there is nothing more. Never
    /// waits. Returns whether there was anything to hear.
    pub fn take(&self, out: &mut [f32]) -> bool {
        let wanted = out.len() as u64 / 2;
        self.piece.fetch_max(wanted as u32, Ordering::Relaxed);
        let written = self.written.load(Ordering::Acquire);
        let mut read = self.read.load(Ordering::Relaxed);
        read = read.max(self.start.load(Ordering::Relaxed)).min(written);
        let mut count = 0;
        let ending = self.ending.load(Ordering::Relaxed);
        if self.filling.load(Ordering::Relaxed) {
            let pieces = [&self.kept, &self.piece].map(|n| u64::from(n.load(Ordering::Relaxed)));
            let enough = pieces[0] + pieces[1];
            if written - read >= enough {
                self.filling.store(false, Ordering::Relaxed);
                // More than that came while the output started. It would stay behind forever.
                read = written - enough;
            } else if ending && written > read {
                self.filling.store(false, Ordering::Relaxed);
            }
        }
        if !self.filling.load(Ordering::Relaxed) {
            count = wanted.min(written - read);
            for (to, at) in out.as_chunks_mut().0.iter_mut().zip(read..read + count) {
                *to = unpack(self.slot(at).load(Ordering::Relaxed));
            }
            if count < wanted {
                self.filling.store(true, Ordering::Relaxed);
                if !ending {
                    self.gaps.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
        self.read.store(read + count, Ordering::Release);
        let (played, rest) = out.split_at_mut(2 * count as usize);
        rest.fill(0.0);
        // The last sound fades out, because a sudden end is a click.
        const FADE: usize = 64;
        if count < wanted {
            let fade = played.len().min(2 * FADE);
            let start = played.len() - fade;
            for (i, sample) in played[start..].iter_mut().enumerate() {
                *sample *= 1.0 - (i / 2 + 1) as f32 / (fade / 2) as f32;
            }
        }
        count > 0
    }

    pub fn gaps(&self) -> u32 {
        self.gaps.load(Ordering::Relaxed)
    }

    /// More comes from now on.
    pub fn begin(&self) {
        self.ending.store(false, Ordering::Relaxed);
    }

    /// What is there is the last.
    pub fn end(&self) {
        self.ending.store(true, Ordering::Relaxed);
    }

    /// Drops what is there, because what comes next has another rate.
    pub fn clear(&self) {
        let written = self.written.load(Ordering::Relaxed);
        self.start.store(written, Ordering::Relaxed);
        self.piece.store(0, Ordering::Relaxed);
    }
}

/// Decides how fast the guest's clock should run.
pub struct Pace {
    rate: f64,
    margin: f64,
    /// How much was in between lately, in seconds. Nothing until the output takes something.
    usual: Option<f64>,
    gaps: u32,
    /// How far the output was, and how long ago it took something, in seconds of sound.
    read: u64,
    waited: f64,
    pub speed: f64,
}

impl Pace {
    pub fn new(rate: u32, ring: &Ring) -> Self {
        let pace = Self {
            rate: rate.into(),
            margin: FIRST_MARGIN,
            usual: None,
            gaps: ring.gaps(),
            read: ring.read.load(Ordering::Relaxed),
            waited: 0.0,
            speed: 1.0,
        };
        pace.keep_margin(ring);
        pace
    }

    pub fn margin(&self) -> f64 {
        self.margin
    }

    fn piece(&self, ring: &Ring) -> f64 {
        f64::from(ring.piece.load(Ordering::Relaxed)) / self.rate
    }

    fn keep_margin(&self, ring: &Ring) {
        let frames = self.margin * self.rate;
        ring.kept.store(frames as u32, Ordering::Relaxed);
    }

    /// Called after `count` new frames.
    pub fn next(&mut self, ring: &Ring, count: usize) -> f64 {
        /// How long it takes to believe a new level, and to do something about it.
        const MEMORY: f64 = 0.5;
        const PATIENCE: f64 = 4.0;
        const MOST: f64 = 0.01;
        const STUCK: f64 = 0.2;
        let gaps = ring.gaps();
        if gaps != self.gaps {
            self.gaps = gaps;
            self.margin = (self.margin + MARGIN_STEP).min(MOST_MARGIN);
            self.usual = None;
            self.keep_margin(ring);
        }
        let passed = count as f64 / self.rate;
        let read = ring.read.load(Ordering::Relaxed);
        self.waited = if read == self.read {
            self.waited + passed
        } else {
            0.0
        };
        self.read = read;
        if self.waited > STUCK || ring.filling.load(Ordering::Relaxed) {
            // The output does not run, or not yet.
            self.usual = None;
            self.speed = 1.0;
            return self.speed;
        }
        let level = ring.written.load(Ordering::Relaxed).saturating_sub(read) as f64 / self.rate;
        // Right after the output took a piece, only the margin is left. It averages out.
        let wanted = self.margin + self.piece(ring) / 2.0;
        let usual = self.usual.get_or_insert(wanted);
        *usual += (level - *usual) * (passed / MEMORY).min(1.0);
        self.speed = 1.0 - ((*usual - wanted) / PATIENCE).clamp(-MOST, MOST);
        self.speed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Numbers that tell whether anything is missing.
    fn frame(index: u64) -> Frame {
        [(index % 8192) as f32 + 1.0, -1.0]
    }

    #[test]
    fn keeps_the_order() {
        let ring = Ring::default();
        let pace = Pace::new(48_000, &ring);
        assert!(pace.margin() > 0.0);
        let mut out = [9.0; 200];
        ring.push(&[frame(0); 100]);
        assert!(!ring.take(&mut out), "waits until there is enough");
        assert_eq!(out, [0.0; 200]);
        let frames: Vec<_> = (0..2000).map(frame).collect();
        ring.push(&frames);
        assert!(ring.take(&mut out));
        // The newest that are enough: 960 of them, and those that it takes.
        assert_eq!(out[0], frame(940)[0]);
        assert_eq!(out[1], -1.0);
        assert!(ring.take(&mut out));
        assert_eq!(out[0], frame(1040)[0]);
    }

    #[test]
    fn ends_softly() {
        let ring = Ring::default();
        Pace::new(48_000, &ring);
        let mut out = [9.0; 2000];
        ring.push(&[[1.0, 1.0]; 900]);
        assert!(!ring.take(&mut out), "waits for more");
        ring.end();
        assert!(ring.take(&mut out), "this was all");
        assert_eq!((out[0], out[1801]), (1.0, 0.0));
        assert!(out.windows(4).all(|w| (w[0] - w[2]).abs() < 0.1));
        assert_eq!(ring.gaps(), 0);
        ring.begin();
        ring.push(&[[1.0, 1.0]; 2000]);
        assert!(ring.take(&mut out));
        assert!(ring.take(&mut out));
        assert_eq!(ring.gaps(), 1, "somebody was too slow");
    }

    #[test]
    fn a_full_ring_drops_the_newest() {
        let ring = Ring::default();
        for i in 0..CAPACITY + 500 {
            ring.push(&[frame(i)]);
        }
        assert_eq!(ring.written.load(Ordering::Relaxed), CAPACITY);
    }

    /// Ten minutes, with an output whose clock is off by `drift`. Returns the gaps, and
    /// the longest delay in seconds.
    fn play(rate: f64, piece: usize, drift: f64, jitter: f64) -> (u32, f64) {
        const TICK: f64 = 0.002;
        let ring = Ring::default();
        let mut pace = Pace::new(rate as u32, &ring);
        let mut out = vec![0.0; 2 * piece];
        let (mut now, mut due, mut sent) = (0.0, 0.0, 0);
        let (mut next_piece, mut next_tick) = (0.1, 0.0);
        let (mut longest, mut random) = (0.0_f64, 12345_u32);
        while now < 600.0 {
            if next_tick < next_piece {
                now = next_tick;
                random = random.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                let late = f64::from(random >> 16 & 0x7fff) / 32_768.0 * jitter;
                let passed = TICK + late;
                due += passed * rate * pace.speed;
                let frames: Vec<_> = (sent..due as u64).map(frame).collect();
                sent = due as u64;
                ring.push(&frames);
                pace.next(&ring, frames.len());
                next_tick = now + passed;
            } else {
                now = next_piece;
                ring.take(&mut out);
                next_piece += piece as f64 / (rate * (1.0 + drift));
            }
            if now >= 1.0 {
                let level =
                    ring.written.load(Ordering::Relaxed) - ring.read.load(Ordering::Relaxed);
                longest = longest.max(level as f64 / rate);
            }
        }
        (ring.gaps(), longest)
    }

    #[test]
    fn plays_for_ten_minutes_whatever_the_clocks_say() {
        std::thread::scope(|scope| {
            for (rate, piece) in [(48_000.0, 512), (44_100.0, 471), (48_000.0, 4096)] {
                for drift in [0.0, 5e-4, -5e-4] {
                    scope.spawn(move || {
                        let (gaps, longest) = play(rate, piece, drift, 0.003);
                        assert_eq!(gaps, 0, "{rate} {piece} {drift}");
                        let most = 2.0 * piece as f64 / rate + 0.04;
                        assert!(longest < most, "{rate} {piece} {drift}: {longest}");
                    });
                }
            }
        });
    }
}
