//! Windows counts time in tenths of microseconds since 1601.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

const PER_SECOND: i64 = 10_000_000;
const SECONDS_TO_1970: i64 = 11_644_473_600;

pub fn from_unix(seconds: i64, nanoseconds: i64) -> u64 {
    let time = seconds
        .checked_add(SECONDS_TO_1970)
        .and_then(|seconds| seconds.checked_mul(PER_SECOND))
        .and_then(|time| time.checked_add(nanoseconds / 100));
    time.map_or(0, |time| time.max(0) as u64)
}

pub fn now() -> u64 {
    let since = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    from_unix(since.as_secs() as i64, since.subsec_nanos().into())
}

/// The time that a client wants something to have. Zero and the highest numbers mean that it
/// should stay as it is.
pub fn to_system(time: u64) -> Option<SystemTime> {
    let time = i64::try_from(time).ok().filter(|time| *time > 0)?;
    let since_1970 = time - SECONDS_TO_1970 * PER_SECOND;
    let distance = since_1970.unsigned_abs();
    let distance = Duration::new(
        distance / PER_SECOND as u64,
        (distance % PER_SECOND as u64) as u32 * 100,
    );
    if since_1970 < 0 {
        UNIX_EPOCH.checked_sub(distance)
    } else {
        UNIX_EPOCH.checked_add(distance)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_convert_both_ways() {
        assert_eq!(from_unix(0, 0), 116_444_736_000_000_000);
        for (seconds, nanoseconds) in [(0, 0), (1_700_000_000, 123_456_700), (-5, 0)] {
            let time = to_system(from_unix(seconds, nanoseconds)).unwrap();
            let expected = if seconds < 0 {
                UNIX_EPOCH - Duration::from_secs(5)
            } else {
                UNIX_EPOCH + Duration::new(seconds as u64, nanoseconds as u32)
            };
            assert_eq!(time, expected);
        }
        assert_eq!(from_unix(i64::MAX, 0), 0);
        assert_eq!(from_unix(-20_000_000_000, 0), 0);
        for unchanged in [0, u64::MAX, u64::MAX - 1] {
            assert_eq!(to_system(unchanged), None);
        }
    }
}
