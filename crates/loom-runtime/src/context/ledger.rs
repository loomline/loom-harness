//! Lightweight in-memory projection ledger tracking context epochs, S0
//! stability, frozen intra-epoch microcompact overrides, and prefix continuity.

use std::collections::HashMap;
use std::time::Instant;

use loom_core::ContentBlock;
use loom_session::EntryId;

use super::epoch::EpochSwitchReason;
use super::pressure::AnchorState;

/// Stable identity key for a frozen microcompact override, scoped to a
/// specific backing entry (or standalone message index) and nested block path
/// so reused `tool_call_id`s across distinct batches never collide.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct FrozenOverrideKey {
    pub entry_id: String,
    pub block_path: String,
}

impl FrozenOverrideKey {
    pub fn for_entry(entry_id: &str, block_path: impl Into<String>) -> Self {
        Self {
            entry_id: format!("entry:{entry_id}"),
            block_path: block_path.into(),
        }
    }

    pub fn for_message_index(msg_idx: usize, block_path: impl Into<String>) -> Self {
        Self {
            entry_id: format!("msg:{msg_idx}"),
            block_path: block_path.into(),
        }
    }
}

/// Frozen request-time tool result content preserved unchanged for the rest of
/// the active context epoch.
#[derive(Debug, Clone, PartialEq)]
pub struct CompactedView {
    pub content: Vec<ContentBlock>,
}

/// Result of comparing incoming S0 digests and exposed tool definitions against
/// the ledger's active epoch baseline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct S0Evaluation {
    pub epoch_bumped: bool,
    pub reason: Option<EpochSwitchReason>,
    pub tool_activation_extended: bool,
}

/// In-memory per-session state backing [`super::RuntimeRequestProjector`].
#[derive(Debug, Clone)]
pub struct ProjectionLedger {
    pub epoch_id: u64,
    pub epoch_reason: EpochSwitchReason,
    pub system_digest: String,
    pub tool_schema_digest: String,
    pub exposed_tool_defs: Vec<(String, String)>,
    pub s1_compaction_entry_id: Option<EntryId>,
    pub last_leaf_id: Option<EntryId>,
    /// Last observed monotonic `Toolkit::catalog_generation()` (C9).
    pub catalog_generation: Option<u64>,
    /// Last observed monotonic `Toolkit::revocation_generation()`.
    pub revocation_generation: Option<u64>,
    pub frozen_overrides: HashMap<FrozenOverrideKey, CompactedView>,
    pub last_stable_prefix_bytes: Vec<u8>,
    pub(crate) last_messages_prefix_bytes: Vec<u8>,
    pub last_request_at: Option<Instant>,
    pub(crate) epoch_anchor: AnchorState,
    pub(crate) initialized: bool,
    pub(crate) pending_switch_reason: Option<EpochSwitchReason>,
    pub(crate) last_omitted_media_count: usize,
    pub(crate) last_max_context_images: Option<usize>,
    pub(crate) last_committed_message_count: usize,
    pub(crate) last_microcompact_batch_count: Option<usize>,
    pub(crate) microcompact_cooldown_active: bool,
    pub(crate) last_model: Option<String>,
    /// Last committed S0+S1+S2 token estimate, preserved across
    /// `reset`/`bump_epoch` so durable/branch/reset epoch reports can quantify
    /// before/after savings instead of reporting zero.
    pub(crate) last_stable_estimated_tokens: usize,
    /// Last committed stable-prefix byte length, preserved across `reset` so
    /// invalidation estimates survive prefix-buffer clearing.
    pub(crate) last_stable_prefix_len: usize,
}

impl Default for ProjectionLedger {
    fn default() -> Self {
        Self::new()
    }
}

impl ProjectionLedger {
    pub fn new() -> Self {
        Self {
            epoch_id: 0,
            epoch_reason: EpochSwitchReason::Initial,
            system_digest: String::new(),
            tool_schema_digest: String::new(),
            exposed_tool_defs: Vec::new(),
            s1_compaction_entry_id: None,
            last_leaf_id: None,
            catalog_generation: None,
            revocation_generation: None,
            frozen_overrides: HashMap::new(),
            last_stable_prefix_bytes: Vec::new(),
            last_messages_prefix_bytes: Vec::new(),
            last_request_at: None,
            epoch_anchor: AnchorState::SeedFromSession,
            initialized: false,
            pending_switch_reason: None,
            last_omitted_media_count: 0,
            last_max_context_images: None,
            last_committed_message_count: 0,
            last_microcompact_batch_count: None,
            microcompact_cooldown_active: false,
            last_model: None,
            last_stable_estimated_tokens: 0,
            last_stable_prefix_len: 0,
        }
    }

    /// Explicitly start a new epoch for `reason`, clearing intra-epoch frozen
    /// overrides and recording the pending switch reason for the next report.
    pub fn reset(&mut self, reason: EpochSwitchReason) {
        self.epoch_id = self.epoch_id.saturating_add(1);
        self.epoch_reason = reason;
        self.pending_switch_reason = Some(reason);
        self.frozen_overrides.clear();
        self.last_stable_prefix_bytes.clear();
        self.last_messages_prefix_bytes.clear();
        self.last_leaf_id = None;
        self.s1_compaction_entry_id = None;
        self.catalog_generation = None;
        self.revocation_generation = None;
        self.last_omitted_media_count = 0;
        self.last_max_context_images = None;
        self.last_committed_message_count = 0;
        self.last_microcompact_batch_count = None;
        self.microcompact_cooldown_active = false;
        self.last_model = None;
        self.last_request_at = None;
        self.epoch_anchor = AnchorState::Cleared;
        self.initialized = false;
    }

    /// Advance the tracked session leaf without bumping the epoch (used when a
    /// turn finishes persisting entries on the same branch).
    pub fn sync_leaf(&mut self, leaf_id: Option<EntryId>) {
        if self.initialized {
            self.last_leaf_id = leaf_id;
        }
    }

    /// Detect whether the active session leaf diverged from the previously
    /// projected leaf (i.e. `last_leaf_id` is no longer an ancestor of
    /// `current_leaf_id`). Returns `true` when the ledger transitioned to a new
    /// `BranchSwitch` epoch.
    pub fn invalidate_if_leaf_diverged(
        &mut self,
        current_leaf_id: Option<&EntryId>,
        current_path_ids: &[EntryId],
    ) -> bool {
        if !self.initialized {
            return false;
        }
        let Some(prev_leaf) = self.last_leaf_id.as_ref() else {
            return false;
        };
        let diverged = match current_leaf_id {
            None => true,
            Some(current) if current == prev_leaf => false,
            Some(_) => !current_path_ids.iter().any(|id| id == prev_leaf),
        };
        if diverged {
            self.bump_epoch(EpochSwitchReason::BranchSwitch);
            self.last_leaf_id = current_leaf_id.cloned();
            return true;
        }
        false
    }

    /// Check whether `Toolkit::catalog_generation()` advanced since the last
    /// projection (C9). Returns `true` when the ledger opened a new
    /// `ToolSchemaChanged` epoch.
    pub fn evaluate_catalog_generation(&mut self, current: Option<u64>) -> bool {
        self.evaluate_catalog_and_revocation(current, None)
            .is_some()
    }

    /// Check whether `Toolkit::revocation_generation()` or
    /// `Toolkit::catalog_generation()` advanced since the last projection.
    ///
    /// Security revocations take precedence over routine catalog changes so
    /// the epoch switch records [`EpochSwitchReason::SecurityRevocation`].
    pub fn evaluate_catalog_and_revocation(
        &mut self,
        current_catalog: Option<u64>,
        current_revocation: Option<u64>,
    ) -> Option<EpochSwitchReason> {
        if !self.initialized {
            if let Some(next) = current_catalog {
                self.catalog_generation = Some(next);
            }
            if let Some(rev) = current_revocation {
                self.revocation_generation = Some(rev);
            }
            return None;
        }
        let revoked = matches!(
            (self.revocation_generation, current_revocation),
            (Some(prev), Some(next)) if next != prev
        ) || matches!((self.revocation_generation, current_revocation), (None, Some(next)) if next > 0);
        let catalog_changed = matches!(
            (self.catalog_generation, current_catalog),
            (Some(prev), Some(next)) if next != prev
        );
        if let Some(next) = current_catalog {
            self.catalog_generation = Some(next);
        }
        if let Some(rev) = current_revocation {
            self.revocation_generation = Some(rev);
        }
        if revoked {
            self.bump_epoch(EpochSwitchReason::SecurityRevocation);
            Some(EpochSwitchReason::SecurityRevocation)
        } else if catalog_changed {
            self.bump_epoch(EpochSwitchReason::ToolSchemaChanged);
            Some(EpochSwitchReason::ToolSchemaChanged)
        } else {
            None
        }
    }

    /// Compare incoming `S0` digests and exposed tool definitions against the
    /// active epoch baseline.
    ///
    /// - Changing `system_digest` starts a new `SystemPromptChanged` epoch.
    /// - Tail-only appending of new tool definitions keeps the active epoch and
    ///   reports `tool_activation_extended = true`.
    /// - Removing, replacing, inserting mid-list, or reordering tool
    ///   definitions starts a new `ToolSchemaChanged` epoch.
    pub fn evaluate_s0(
        &mut self,
        system_digest: String,
        tool_schema_digest: String,
        tool_defs: Vec<(String, String)>,
    ) -> S0Evaluation {
        if !self.initialized {
            self.system_digest = system_digest;
            self.tool_schema_digest = tool_schema_digest;
            self.exposed_tool_defs = tool_defs;
            return S0Evaluation {
                epoch_bumped: false,
                reason: None,
                tool_activation_extended: false,
            };
        }

        if system_digest != self.system_digest {
            self.bump_epoch(EpochSwitchReason::SystemPromptChanged);
            self.system_digest = system_digest;
            self.tool_schema_digest = tool_schema_digest;
            self.exposed_tool_defs = tool_defs;
            return S0Evaluation {
                epoch_bumped: true,
                reason: Some(EpochSwitchReason::SystemPromptChanged),
                tool_activation_extended: false,
            };
        }

        if tool_defs == self.exposed_tool_defs {
            self.tool_schema_digest = tool_schema_digest;
            return S0Evaluation {
                epoch_bumped: false,
                reason: None,
                tool_activation_extended: false,
            };
        }

        let prev_len = self.exposed_tool_defs.len();
        if tool_defs.len() > prev_len && tool_defs[..prev_len] == self.exposed_tool_defs[..] {
            self.exposed_tool_defs = tool_defs;
            self.tool_schema_digest = tool_schema_digest;
            return S0Evaluation {
                epoch_bumped: false,
                reason: None,
                tool_activation_extended: true,
            };
        }

        self.bump_epoch(EpochSwitchReason::ToolSchemaChanged);
        self.exposed_tool_defs = tool_defs;
        self.tool_schema_digest = tool_schema_digest;
        S0Evaluation {
            epoch_bumped: true,
            reason: Some(EpochSwitchReason::ToolSchemaChanged),
            tool_activation_extended: false,
        }
    }

    pub(crate) fn bump_epoch(&mut self, reason: EpochSwitchReason) {
        self.epoch_id = self.epoch_id.saturating_add(1);
        self.epoch_reason = reason;
        self.frozen_overrides.clear();
        self.last_omitted_media_count = 0;
        self.epoch_anchor = AnchorState::Cleared;
        if matches!(
            reason,
            EpochSwitchReason::DurableCompaction
                | EpochSwitchReason::BranchSwitch
                | EpochSwitchReason::ExplicitReset
        ) {
            self.last_max_context_images = None;
            self.last_committed_message_count = 0;
            self.last_microcompact_batch_count = None;
            self.microcompact_cooldown_active = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn defs(items: &[(&str, &str)]) -> Vec<(String, String)> {
        items
            .iter()
            .map(|(name, digest)| ((*name).to_string(), (*digest).to_string()))
            .collect()
    }

    #[test]
    fn evaluate_s0_distinguishes_tail_append_from_remove_and_reorder() {
        let mut ledger = ProjectionLedger::new();
        ledger.epoch_id = 1;
        ledger.initialized = true;
        ledger.system_digest = "sys-1".to_string();
        ledger.tool_schema_digest = "tools-1".to_string();
        ledger.exposed_tool_defs = defs(&[("a", "d1"), ("b", "d2")]);

        // Unchanged
        let same = ledger.evaluate_s0(
            "sys-1".to_string(),
            "tools-1".to_string(),
            defs(&[("a", "d1"), ("b", "d2")]),
        );
        assert_eq!(
            same,
            S0Evaluation {
                epoch_bumped: false,
                reason: None,
                tool_activation_extended: false,
            }
        );
        assert_eq!(ledger.epoch_id, 1);

        // Tail append -> no epoch bump, tool_activation_extended = true
        let appended = ledger.evaluate_s0(
            "sys-1".to_string(),
            "tools-2".to_string(),
            defs(&[("a", "d1"), ("b", "d2"), ("c", "d3")]),
        );
        assert_eq!(
            appended,
            S0Evaluation {
                epoch_bumped: false,
                reason: None,
                tool_activation_extended: true,
            }
        );
        assert_eq!(ledger.epoch_id, 1);

        // Removal -> epoch bump ToolSchemaChanged
        let removed = ledger.evaluate_s0(
            "sys-1".to_string(),
            "tools-3".to_string(),
            defs(&[("a", "d1"), ("c", "d3")]),
        );
        assert_eq!(
            removed,
            S0Evaluation {
                epoch_bumped: true,
                reason: Some(EpochSwitchReason::ToolSchemaChanged),
                tool_activation_extended: false,
            }
        );
        assert_eq!(ledger.epoch_id, 2);

        // Reorder -> epoch bump ToolSchemaChanged
        let reordered = ledger.evaluate_s0(
            "sys-1".to_string(),
            "tools-4".to_string(),
            defs(&[("c", "d3"), ("a", "d1")]),
        );
        assert_eq!(
            reordered,
            S0Evaluation {
                epoch_bumped: true,
                reason: Some(EpochSwitchReason::ToolSchemaChanged),
                tool_activation_extended: false,
            }
        );
        assert_eq!(ledger.epoch_id, 3);

        // System prompt change -> epoch bump SystemPromptChanged
        let sys_changed = ledger.evaluate_s0(
            "sys-2".to_string(),
            "tools-4".to_string(),
            defs(&[("c", "d3"), ("a", "d1")]),
        );
        assert_eq!(
            sys_changed,
            S0Evaluation {
                epoch_bumped: true,
                reason: Some(EpochSwitchReason::SystemPromptChanged),
                tool_activation_extended: false,
            }
        );
        assert_eq!(ledger.epoch_id, 4);
    }

    #[test]
    fn leaf_divergence_allows_descendant_and_catches_branch_switch() {
        let mut ledger = ProjectionLedger::new();
        ledger.epoch_id = 1;
        ledger.initialized = true;
        ledger.last_leaf_id = Some("e2".to_string());

        // Advancing along the same branch: e2 is in current path [e1, e2, e3]
        assert!(!ledger.invalidate_if_leaf_diverged(
            Some(&"e3".to_string()),
            &["e1".to_string(), "e2".to_string(), "e3".to_string()],
        ));
        assert_eq!(ledger.epoch_id, 1);

        // Switching back to e1 or sibling e4: e2 is NOT in current path
        assert!(ledger.invalidate_if_leaf_diverged(
            Some(&"e4".to_string()),
            &["e1".to_string(), "e4".to_string()],
        ));
        assert_eq!(ledger.epoch_id, 2);
        assert_eq!(ledger.epoch_reason, EpochSwitchReason::BranchSwitch);
    }
}
