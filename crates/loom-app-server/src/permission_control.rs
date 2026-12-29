//! Generic approval scope planning and lock-free mid-turn permission mode
//! switch contracts exposed by app-server backends.

use loom_core::{GrantScope, LoomError};

/// Pre-computed scope options, human-readable rule previews, and optional
/// unavailability reason attached to a pending tool-approval interaction.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ApprovalScopePlan {
    pub scope_options: Vec<GrantScope>,
    pub suggestions: Vec<String>,
    pub always_allow_unavailable_reason: Option<String>,
}

impl ApprovalScopePlan {
    pub fn once_only(reason: Option<String>) -> Self {
        Self {
            scope_options: vec![GrantScope::Once],
            suggestions: Vec::new(),
            always_allow_unavailable_reason: reason,
        }
    }

    pub fn with_scopes(scope_options: Vec<GrantScope>, suggestions: Vec<String>) -> Self {
        Self {
            scope_options,
            suggestions,
            always_allow_unavailable_reason: None,
        }
    }
}

/// Lock-free handle allowing `session/set_permission_mode` to update the
/// active permission mode while a turn or approval holds the backend lock.
pub trait PermissionModeSwitchHandle: Send + Sync {
    /// Atomically apply `mode` on the live policy, persist it on the active
    /// branch, and return the canonical mode identifier.
    fn set_permission_mode(&self, mode: &str) -> Result<String, LoomError>;
}
