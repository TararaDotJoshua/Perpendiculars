//! The programs that the user of the guest can start.
//!
//! The host asks with [`ToGuest::Apps`](crate::ToGuest::Apps). What the agent brings is one
//! [`content`](crate::content): the length of a list in four bytes, the list of [`App`]s as JSON,
//! and then their icons as PNG, one after the other.

use serde::{Deserialize, Serialize};

/// More than any guest has. The host ignores the rest.
pub const MOST_APPS: usize = 2000;
/// For the list with all icons.
pub const MOST_BYTES: u64 = 256 << 20;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct App {
    /// How the guest calls it. Stays the same when it is updated.
    pub id: String,
    pub name: String,
    /// The length of its icon, or 0 without one.
    #[serde(default)]
    pub icon: u32,
}

/// What came of [`ToGuest::Open`](crate::ToGuest::Open).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Opened {
    /// Why it did not work.
    pub problem: Option<String>,
}
