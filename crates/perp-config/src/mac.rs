use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;
use uuid::Uuid;

/// An Ethernet address, written as `02:00:00:12:34:56`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct MacAddress([u8; 6]);

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
#[error("{0:?} is not a unicast MAC address like 02:00:00:12:34:56")]
pub struct ParseMacError(String);

impl MacAddress {
    /// A random address from the range set aside for local use.
    pub fn random_local() -> Self {
        // The first six bytes of a v4 UUID are all random.
        let mut octets = [0; 6];
        octets.copy_from_slice(&Uuid::new_v4().as_bytes()[..6]);
        octets[0] = (octets[0] & !0x01) | 0x02;
        Self(octets)
    }

    pub fn octets(&self) -> [u8; 6] {
        self.0
    }
}

impl fmt::Display for MacAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let [a, b, c, d, e, g] = self.0;
        write!(f, "{a:02x}:{b:02x}:{c:02x}:{d:02x}:{e:02x}:{g:02x}")
    }
}

impl FromStr for MacAddress {
    type Err = ParseMacError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let error = || ParseMacError(text.to_owned());
        let mut octets = [0; 6];
        let mut parts = text.split(':');
        for octet in &mut octets {
            let part = parts.next().ok_or_else(error)?;
            if part.len() != 2 || !part.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(error());
            }
            *octet = u8::from_str_radix(part, 16).map_err(|_| error())?;
        }
        let multicast = octets[0] & 0x01 != 0;
        if parts.next().is_some() || multicast || octets == [0; 6] {
            return Err(error());
        }
        Ok(Self(octets))
    }
}

impl TryFrom<String> for MacAddress {
    type Error = ParseMacError;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        text.parse()
    }
}

impl From<MacAddress> for String {
    fn from(mac: MacAddress) -> Self {
        mac.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_prints() {
        let mac: MacAddress = "02:AB:00:12:34:56".parse().unwrap();
        assert_eq!(mac.to_string(), "02:ab:00:12:34:56");
    }

    #[test]
    fn rejects_malformed_and_multicast() {
        for text in [
            "",
            "02:00:00:12:34",
            "02:00:00:12:34:56:78",
            "2:0:0:12:34:56",
            "02:00:00:12:34:+5",
            "01:00:00:12:34:56",
            "00:00:00:00:00:00",
        ] {
            assert!(text.parse::<MacAddress>().is_err(), "{text:?}");
        }
    }

    #[test]
    fn random_addresses_are_local_unicast() {
        for _ in 0..100 {
            let mac = MacAddress::random_local();
            assert_eq!(mac.0[0] & 0x03, 0x02);
            assert_eq!(mac.to_string().parse(), Ok(mac));
        }
    }
}
