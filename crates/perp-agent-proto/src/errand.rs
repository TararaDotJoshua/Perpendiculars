//! What programs on the Mac ask the process of a VM for, such as the `perp` command.
//!
//! Each connection starts with an [`Errand`]. For [`Errand::Run`], [`run`](crate::run) describes the
//! rest. The others get an [`Answer`].

use crate::run::Launch;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "errand", rename_all = "snake_case")]
pub enum Errand {
    Run(Launch),
    /// Opens one of the programs in the list that the VM keeps, by its ID. Without one, the guest
    /// chooses what it opens the files with.
    Open {
        app: Option<String>,
        /// Full paths of files or folders on the Mac.
        #[serde(default)]
        files: Vec<PathBuf>,
    },
    /// Asks the guest for that list again.
    RefreshApps,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "answer", rename_all = "snake_case")]
pub enum Answer {
    Done,
    /// There is no agent yet, because the guest still starts, or nobody has signed in.
    NotYet,
    Failed {
        reason: String,
    },
}
