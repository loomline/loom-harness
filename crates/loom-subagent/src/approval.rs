//! Approval cleanup hooks and narrowed-child approval scoping helpers.

use std::sync::Arc;

use async_trait::async_trait;
use loom_core::{
    ConfirmationOutcome, GrantScope, PermissionBroker, PermissionDecision, PermissionRequest,
};

/// Callback invoked whenever a child session is killed, interrupted, times out,
/// fails, or shuts down so stale pending approval interactions are cleared.
pub type ChildApprovalCleanupHook = Arc<dyn Fn(&str) + Send + Sync>;

/// Callback invoked when a child session transitions permanently to `Killed`
/// so hosts can capture diffs and clean up isolated worktrees.
pub type ChildKillCleanupHook = Arc<dyn Fn(&str) + Send + Sync>;

/// Callback invoked to wake an `Idle` or `Paused(QuotaExhausted)` child when
/// an authorized message or model switch arrives outside a spawner-backed run.
pub type ChildWakeCallback =
    Arc<dyn Fn(&str, &str) -> Result<bool, loom_core::LoomError> + Send + Sync>;

/// Callback invoked to wake an `Idle` or `Paused(QuotaExhausted)` child with a
/// full [`loom_core::AgentInput`] (text and validated media blocks).
pub type ChildInputWakeCallback =
    Arc<dyn Fn(&str, &loom_core::AgentInput) -> Result<bool, loom_core::LoomError> + Send + Sync>;

/// Narrowed-child wrapper around a [`PermissionBroker`].
///
/// Enforces that narrowed child sessions can never propagate persistent
/// `approved_always` / rule-amendment grants back to parent or global config
/// stores: callers using [`downgrade_grant_scope`] or [`sanitize_outcome`]
/// clamp persistent scopes to child-session in-memory scope or single-use.
pub struct NarrowedChildApprovalGuard {
    child_session_id: String,
    inner: Arc<dyn PermissionBroker>,
}

impl NarrowedChildApprovalGuard {
    pub fn new(child_session_id: impl Into<String>, inner: Arc<dyn PermissionBroker>) -> Self {
        Self {
            child_session_id: child_session_id.into(),
            inner,
        }
    }

    pub fn child_session_id(&self) -> &str {
        &self.child_session_id
    }

    /// Downgrade any persistent or rule-amendment approval scope to an
    /// in-memory child-session scope (or `Once`) so narrowed children never
    /// widen parent or global persistent stores.
    pub fn downgrade_grant_scope(&self, scope: GrantScope) -> GrantScope {
        match scope {
            GrantScope::Once => GrantScope::Once,
            GrantScope::Session { .. } => GrantScope::Session {
                key: format!("child:{}", self.child_session_id),
            },
            GrantScope::Persistent { .. } | GrantScope::RuleAmendment { .. } => GrantScope::Once,
            GrantScope::Deny { rule } => GrantScope::Deny { rule },
        }
    }

    /// Clamp any [`ConfirmationOutcome::Approved`] grant scope using
    /// [`Self::downgrade_grant_scope`].
    pub fn sanitize_outcome(&self, outcome: ConfirmationOutcome) -> ConfirmationOutcome {
        match outcome {
            ConfirmationOutcome::Approved { grant_id, scope } => ConfirmationOutcome::Approved {
                grant_id,
                scope: self.downgrade_grant_scope(scope),
            },
            other => other,
        }
    }
}

#[async_trait]
impl PermissionBroker for NarrowedChildApprovalGuard {
    async fn request_approval(&self, request: &PermissionRequest) -> PermissionDecision {
        // Always pin the request to the child's own session id when forwarded
        // through this guard so parent approval resolution cannot drift.
        let mut scoped = request.clone();
        if scoped.execution.session_id != self.child_session_id {
            scoped.execution.session_id = self.child_session_id.clone();
        }
        self.inner.request_approval(&scoped).await
    }
}
