//! The firmware calls with which a guest controls its own power: Arm's PSCI 1.1.

use crate::power::{Entry, Outcome, Power, StartError};

const NOT_SUPPORTED: u64 = -1i64 as u64;
const INVALID_PARAMETERS: u64 = -2i64 as u64;
const ALREADY_ON: u64 = -4i64 as u64;

const CALLING_CONVENTION_VERSION: u32 = 0x8000_0000;
const VERSION: u32 = 0x8400_0000;
const CPU_OFF: u32 = 0x8400_0002;
const CPU_ON: u32 = 0x8400_0003;
const CPU_ON_64: u32 = 0xc400_0003;
const AFFINITY_INFO: u32 = 0x8400_0004;
const AFFINITY_INFO_64: u32 = 0xc400_0004;
const MIGRATE_INFO_TYPE: u32 = 0x8400_0006;
const SYSTEM_OFF: u32 = 0x8400_0008;
const SYSTEM_RESET: u32 = 0x8400_0009;
const FEATURES: u32 = 0x8400_000a;

const SUPPORTED: [u32; 11] = [
    CALLING_CONVENTION_VERSION,
    VERSION,
    CPU_OFF,
    CPU_ON,
    CPU_ON_64,
    AFFINITY_INFO,
    AFFINITY_INFO_64,
    MIGRATE_INFO_TYPE,
    SYSTEM_OFF,
    SYSTEM_RESET,
    FEATURES,
];

#[derive(Debug, PartialEq, Eq)]
pub enum Answer {
    /// Continue with this in the first register.
    Return(u64),
    /// This vCPU turned itself off, or the machine stopped.
    Leave,
}

/// Handles a call with the guest's first four registers.
pub fn call(power: &Power, [function, a, b, c]: [u64; 4]) -> Answer {
    Answer::Return(match function as u32 {
        CALLING_CONVENTION_VERSION | VERSION => 1 << 16 | 1,
        CPU_OFF => return Answer::Leave,
        CPU_ON | CPU_ON_64 => match power.start(
            a,
            Entry {
                address: b,
                argument: c,
            },
        ) {
            Ok(()) => 0,
            Err(StartError::NoSuchCpu) => INVALID_PARAMETERS,
            Err(StartError::AlreadyOn) => ALREADY_ON,
        },
        AFFINITY_INFO | AFFINITY_INFO_64 => match power.is_on(a) {
            Some(on) => u64::from(!on),
            None => INVALID_PARAMETERS,
        },
        // There is no trusted OS to move around.
        MIGRATE_INFO_TYPE => 2,
        SYSTEM_OFF | SYSTEM_RESET => {
            let off = function as u32 == SYSTEM_OFF;
            power.stop(if off { Outcome::Off } else { Outcome::Reset });
            return Answer::Leave;
        }
        FEATURES if SUPPORTED.contains(&(a as u32)) => 0,
        _ => NOT_SUPPORTED,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answers_like_the_standard_says() {
        let power = Power::new(2);
        let call = |function: u32, a| call(&power, [function.into(), a, 7, 8]);
        assert_eq!(call(VERSION, 0), Answer::Return(0x1_0001));
        assert_eq!(call(AFFINITY_INFO_64, 1), Answer::Return(1));
        assert_eq!(call(CPU_ON_64, 1), Answer::Return(0));
        assert_eq!(call(CPU_ON_64, 1), Answer::Return(ALREADY_ON));
        assert_eq!(call(CPU_ON_64, 5), Answer::Return(INVALID_PARAMETERS));
        assert_eq!(call(AFFINITY_INFO_64, 1), Answer::Return(0));
        assert_eq!(call(FEATURES, SYSTEM_OFF.into()), Answer::Return(0));
        assert_eq!(call(FEATURES, 0x8400_0001), Answer::Return(NOT_SUPPORTED));
        assert_eq!(call(0x1234, 0), Answer::Return(NOT_SUPPORTED));
        assert_eq!(call(SYSTEM_RESET, 0), Answer::Leave);
        assert_eq!(power.outcome(), Some(Outcome::Reset));
    }
}
