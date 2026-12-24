//! Authorization and capability-dominance checks for inter-agent messaging.

use loom_core::PermissionMode;

use crate::definition::SubagentDefinition;
use crate::host::mode_restrictiveness;

/// Capability summary used to enforce confused-deputy defense on peer
/// messaging: a read-only or more-restricted peer cannot wake or dispatch
/// messages to a writable or less-restricted peer.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChildCapabilityProfile {
    pub read_only: bool,
    pub permission_mode: PermissionMode,
}

impl ChildCapabilityProfile {
    pub fn new(read_only: bool, permission_mode: PermissionMode) -> Self {
        Self {
            read_only,
            permission_mode,
        }
    }

    /// Derive a capability profile from a child definition. When the
    /// definition omits `permission_mode`, falls back to `DEFAULT` (fail-closed
    /// relative to `BYPASS`).
    pub fn from_definition(definition: &SubagentDefinition) -> Self {
        let mode = definition
            .permission_mode
            .clone()
            .unwrap_or_else(|| PermissionMode::new(PermissionMode::DEFAULT));
        Self {
            read_only: definition.read_only,
            permission_mode: mode,
        }
    }

    /// Returns `true` when `self` holds at least as much authority as
    /// `target`, so messaging/waking `target` cannot escalate privileges.
    pub fn can_dominate(&self, target: &Self) -> bool {
        if self.read_only && !target.read_only {
            return false;
        }
        mode_restrictiveness(&self.permission_mode) <= mode_restrictiveness(&target.permission_mode)
    }
}
