//! How a screen tells the guest which size suits it best (EDID 1.4).

use super::display::Mode;

/// The size of each part.
const BLOCK: usize = 128;

/// How many pictures a second a screen shows if nothing else is known.
pub const USUAL_RATE: u32 = 60;

/// Pixels in a centimetre at 96 dots per inch, at which Windows does not enlarge anything.
const PER_CENTIMETRE: f64 = 96.0 / 2.54;

/// `rate` is how many pictures to show in a second.
pub fn build(mode: Mode, rate: u32) -> Vec<u8> {
    let Mode { width, height, .. } = mode;
    let per_centimetre = PER_CENTIMETRE * mode.density.clamp(0.25, 8.0);
    let mut edid = vec![0; BLOCK];
    let mut set = |at: usize, bytes: &[u8]| edid[at..at + bytes.len()].copy_from_slice(bytes);
    set(0, &[0, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0]);
    // Three letters of five bits for the maker: "PRP".
    let letter = |letter: u8| u16::from(letter - b'A' + 1);
    let maker = letter(b'P') << 10 | letter(b'R') << 5 | letter(b'P');
    set(8, &maker.to_be_bytes());
    set(10, &[1, 0, 1, 0, 0, 0]);
    // The year it was made counts from 1990.
    set(16, &[0, 36, 1, 4]);
    let centimetres = |side: u32| (f64::from(side) / per_centimetre).round().min(255.0) as u8;
    // Digital, 8 bits for each colour. Then the size, gamma 2.2, and sRGB with a best size.
    set(
        20,
        &[0xa0, centimetres(width), centimetres(height), 120, 0x06],
    );
    // Where sRGB's colours are.
    set(
        25,
        &[0xee, 0x91, 0xa3, 0x54, 0x4c, 0x99, 0x26, 0x0f, 0x50, 0x54],
    );
    // No older timings.
    set(38, &[1; 16]);
    // Large pictures at high rates need the longer form in a block of its own.
    let clock = clock(width, height, rate);
    let short = u16::try_from(clock).ok();
    match short {
        Some(clock) => set(54, &timing((width, height), per_centimetre, clock)),
        None => set(54, &text(0x10, b"")),
    }
    set(72, &text(0xfc, b"Perpendiculars"));
    // Refresh and line rates from low to very high, for any size.
    set(
        90,
        &[
            0, 0, 0, 0xfd, 0, 1, 255, 1, 255, 255, 1, 0x0a, 32, 32, 32, 32, 32, 32,
        ],
    );
    set(108, &text(0xff, b"0"));
    if short.is_none() {
        // One more block.
        set(126, &[1]);
    }
    edid[BLOCK - 1] = check(&edid);
    if short.is_none() {
        edid.extend(long_timing(width, height, clock));
    }
    edid
}

/// What makes the sum of all bytes zero.
fn check(bytes: &[u8]) -> u8 {
    let sum = bytes.iter().fold(0u8, |sum, byte| sum.wrapping_add(*byte));
    sum.wrapping_neg()
}

/// Pixels between lines and pictures. A screen that does not exist needs no time for them.
const ACROSS: u32 = 160;
const DOWN: u32 = 32;

/// How many times ten thousand pixels a second there are.
fn clock(width: u32, height: u32, rate: u32) -> u32 {
    let pixels = u64::from(width + ACROSS) * u64::from(height + DOWN) * u64::from(rate);
    // The long form has three bytes for it.
    (pixels / 10_000).clamp(1, 1 << 24) as u32
}

/// A block of DisplayID 1.3 with one timing.
fn long_timing(width: u32, height: u32, clock: u32) -> [u8; BLOCK] {
    let mut block = [0; BLOCK];
    // The kind of block, the version, how much there is, and that this is a screen.
    block[..5].copy_from_slice(&[0x70, 0x13, 23, 3, 0]);
    // A detailed timing, 20 bytes long.
    block[5..8].copy_from_slice(&[3, 0, 20]);
    // Everything is one less than it means.
    block[8..11].copy_from_slice(&(clock - 1).to_le_bytes()[..3]);
    // The best one, for a flat picture of any shape.
    block[11] = 0x88;
    let sides = [width, ACROSS, 48, 32, height, DOWN, 3, 5];
    for (at, side) in (12..).step_by(2).zip(sides) {
        block[at..at + 2].copy_from_slice(&(side as u16 - 1).to_le_bytes());
    }
    block[28] = check(&block[1..28]);
    block[BLOCK - 1] = check(&block);
    block
}

fn timing((width, height): (u32, u32), per_centimetre: f64, clock: u16) -> [u8; 18] {
    let clock = clock.to_le_bytes();
    // The low 8 bits of two numbers, and then the 4 bits above those.
    let pair = |a: u32, b: u32| {
        [
            a as u8,
            b as u8,
            (a >> 4 & 0xf0) as u8 | (b >> 8 & 0xf) as u8,
        ]
    };
    let [w, w_gap, w_high] = pair(width, ACROSS);
    let [h, h_gap, h_high] = pair(height, DOWN);
    let millimetres = |side: u32| ((f64::from(side) / per_centimetre * 10.0) as u32).min(4095);
    let [across, down, size_high] = pair(millimetres(width), millimetres(height));
    #[rustfmt::skip]
    return [
        clock[0], clock[1], w, w_gap, w_high, h, h_gap, h_high,
        // Pulses 48 after the end and 32 long, and 3 after the end and 5 long.
        48, 32, 3 << 4 | 5, 0,
        across, down, size_high, 0, 0,
        // Not interlaced, with separate pulses.
        0b0001_1010,
    ];
}

fn text(kind: u8, text: &[u8]) -> [u8; 18] {
    let mut block = [b' '; 18];
    block[..5].copy_from_slice(&[0, 0, 0, kind, 0]);
    let len = text.len().min(13);
    block[5..5 + len].copy_from_slice(&text[..len]);
    if len < 13 {
        block[5 + len] = b'\n';
    }
    block
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn says_the_size() {
        for (width, height) in [(64, 64), (1280, 800), (2560, 1600)] {
            let edid = build(Mode::plain(width, height), 60);
            assert_eq!(edid.iter().fold(0u8, |s, b| s.wrapping_add(*b)), 0);
            let side =
                |low: usize, high: usize| u32::from(edid[low]) | u32::from(edid[high] >> 4) << 8;
            assert_eq!((side(56, 58), side(59, 61)), (width, height));
        }
        assert_eq!(build(Mode::plain(1280, 800), 60)[8..10], [0x42, 0x50]);
    }

    #[test]
    fn says_how_dense_it_is() {
        let size = |mode| {
            let edid = build(mode, 60);
            (edid[21], edid[22], edid[66])
        };
        let sharp = Mode {
            density: 2.0,
            ..Mode::plain(3200, 2000)
        };
        assert_eq!(size(sharp), size(Mode::plain(1600, 1000)));
        assert_eq!(size(sharp), (42, 26, (423 & 0xff) as u8));
    }

    #[test]
    fn says_the_rate_for_every_size() {
        for (width, height, rate) in [
            (64, 64, 60),
            (1600, 1000, 120),
            (3024, 1964, 120),
            (5120, 2880, 120),
            (8192, 8192, 60),
        ] {
            let edid = build(Mode::plain(width, height), rate);
            assert!(edid.chunks(BLOCK).all(|block| check(block) == 0));
            assert_eq!(usize::from(edid[126]) + 1, edid.len() / BLOCK);
            let number = |at: usize| u32::from(u16::from_le_bytes([edid[at], edid[at + 1]]));
            let short = number(54);
            let clock = if edid.len() == BLOCK {
                short
            } else {
                assert_eq!((short, edid[128], edid[133]), (0, 0x70, 3));
                assert_eq!(check(&edid[129..157]), 0);
                assert_eq!((number(140) + 1, number(148) + 1), (width, height));
                number(136) + (u32::from(edid[138]) << 16) + 1
            };
            let seen = f64::from(clock) * 10_000.0 / f64::from((width + ACROSS) * (height + DOWN));
            assert!(
                (seen - f64::from(rate)).abs() < 0.05,
                "{width} {height} {seen}"
            );
        }
    }
}
