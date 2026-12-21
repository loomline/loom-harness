//! Shared extension state status types used across session storage,
//! extension runtime contracts, and wire protocol events.

use serde::{Deserialize, Serialize};

/// Severity of a replayable extension state status line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ExtensionStateLevel {
    Info,
    Warning,
    Error,
    Success,
}

impl ExtensionStateLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Info => "info",
            Self::Warning => "warning",
            Self::Error => "error",
            Self::Success => "success",
        }
    }
}

/// Display status attached to a replayable extension state entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtensionStateStatus {
    pub text: String,
    pub level: ExtensionStateLevel,
}
