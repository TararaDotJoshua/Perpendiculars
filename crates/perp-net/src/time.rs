//! Tells the guest what time it is, as a time server (RFC 5905). The clock of a guest stands still
//! while the Mac sleeps, and Windows on a PC at home may take a week to notice.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const PORT: u16 = 123;

const LEN: usize = 48;
/// Seconds from the beginning of 1900, where this standard begins.
const TO_1970: u64 = 2_208_988_800;

/// The answer to a question. Everything else gets none.
pub fn answer(question: &[u8], now: SystemTime) -> Option<[u8; LEN]> {
    const CLIENT: u8 = 3;
    const SERVER: u8 = 4;

    let question = question.first_chunk::<LEN>()?;
    let version = question[0] >> 3 & 7;
    if question[0] & 7 != CLIENT || !(1..=4).contains(&version) {
        return None;
    }
    let mut answer = [0; LEN];
    answer[0] = version << 3 | SERVER;
    // The Mac has its time from a server that is next to a clock.
    answer[1] = 3;
    answer[2] = question[2];
    // Exact to a microsecond, and at most some milliseconds wrong.
    answer[3] = (-20_i8).cast_unsigned();
    answer[4..8].copy_from_slice(&seconds(Duration::from_millis(10)));
    answer[8..12].copy_from_slice(&seconds(Duration::from_millis(10)));
    // Who the Mac asks is not known here. It must not be the guest.
    answer[12..16].copy_from_slice(&crate::GATEWAY.octets());
    let now = timestamp(now.duration_since(UNIX_EPOCH).ok()?);
    answer[16..24].copy_from_slice(&now);
    // So that the guest knows which question this is for.
    answer[24..32].copy_from_slice(&question[40..48]);
    answer[32..40].copy_from_slice(&now);
    answer[40..48].copy_from_slice(&now);
    Some(answer)
}

fn seconds(time: Duration) -> [u8; 4] {
    ((time.as_secs_f64() * 65536.0) as u32).to_be_bytes()
}

/// Only the last 32 bits of the seconds count, and the guest knows in which century it is.
fn timestamp(since_1970: Duration) -> [u8; 8] {
    let seconds = since_1970.as_secs() + TO_1970;
    let fraction = (u64::from(since_1970.subsec_nanos()) << 32) / 1_000_000_000;
    (seconds << 32 | fraction).to_be_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answers_like_a_time_server() {
        let mut question = [0; LEN];
        // Version 3, as Windows asks.
        question[0] = 0x1b;
        question[40..].copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
        // One and a half seconds into the year 2000.
        let now = UNIX_EPOCH + Duration::from_millis(946_684_801_500);
        let answer = super::answer(&question, now).unwrap();
        assert_eq!(answer[0], 0x1c);
        assert_eq!(answer[24..32], question[40..]);
        assert_eq!(answer[40..48], [0xbc, 0x17, 0xc2, 1, 0x80, 0, 0, 0]);

        assert_eq!(super::answer(&question[..47], now), None);
        // An answer is not a question.
        assert_eq!(super::answer(&answer, now), None);
    }
}
