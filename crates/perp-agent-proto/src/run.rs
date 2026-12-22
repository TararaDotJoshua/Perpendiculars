//! Running a program in the guest from the Mac.
//!
//! The host asks with [`ToGuest::Run`](crate::ToGuest::Run), and the agent opens a connection for
//! it. What the program should read goes to the guest as [`content`](crate::content), and what it
//! writes comes back as [`Part`]s. The last one says how it ended. If the host hangs up earlier,
//! the agent ends the program.

use serde::{Deserialize, Serialize};
use std::io::{self, Read, Write};

/// More than the agent ever sends at once.
const LARGEST_PART: u32 = 256 << 10;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Launch {
    /// A path in the guest, or a name that the guest knows where to find.
    pub program: String,
    pub arguments: Vec<String>,
    /// Where it starts. Otherwise in the user's own folder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Part {
    Output(Vec<u8>),
    /// What it wrote about errors.
    Errors(Vec<u8>),
    /// It ended with this code.
    Ended(i32),
    /// It never ran, for this reason.
    Failed(String),
}

impl Part {
    pub fn write(&self, to: &mut impl Write) -> io::Result<()> {
        let (kind, data) = match self {
            Self::Output(data) => (1, data.clone()),
            Self::Errors(data) => (2, data.clone()),
            Self::Ended(code) => (3, code.to_le_bytes().to_vec()),
            Self::Failed(reason) => (4, reason.clone().into_bytes()),
        };
        let mut part = vec![kind];
        part.extend((data.len() as u32).to_le_bytes());
        part.extend(data);
        to.write_all(&part)?;
        to.flush()
    }

    pub fn read(from: &mut impl Read) -> io::Result<Self> {
        let nonsense = || io::Error::new(io::ErrorKind::InvalidData, "the guest sends nonsense");
        let mut head = [0; 5];
        from.read_exact(&mut head)?;
        let [kind, length @ ..] = head;
        let length = u32::from_le_bytes(length);
        if length > LARGEST_PART {
            return Err(nonsense());
        }
        let mut data = vec![0; length as usize];
        from.read_exact(&mut data)?;
        Ok(match kind {
            1 => Self::Output(data),
            2 => Self::Errors(data),
            3 => Self::Ended(i32::from_le_bytes(data.try_into().map_err(|_| nonsense())?)),
            4 => Self::Failed(String::from_utf8_lossy(&data).into_owned()),
            _ => return Err(nonsense()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parts_survive_the_way() {
        let parts = [
            Part::Output(b"some \xff text".into()),
            Part::Errors(Vec::new()),
            Part::Failed("not found".into()),
            Part::Ended(-5),
        ];
        let mut bytes = Vec::new();
        for part in &parts {
            part.write(&mut bytes).unwrap();
        }
        let mut from = bytes.as_slice();
        for part in parts {
            assert_eq!(Part::read(&mut from).unwrap(), part);
        }
        assert!(Part::read(&mut from).is_err());
    }

    #[test]
    fn a_guest_cannot_make_us_reserve_much() {
        assert!(Part::read(&mut [1, 255, 255, 255, 255].as_slice()).is_err());
        assert!(Part::read(&mut [3, 1, 0, 0, 0, 7].as_slice()).is_err());
        assert!(Part::read(&mut [9, 0, 0, 0, 0].as_slice()).is_err());
    }
}
