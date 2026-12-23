use std::path::{Path, PathBuf};
use std::sync::Arc;

use loom_core::{PermissionDecision, PermissionPolicy, PermissionRequest};

use crate::engine::{PermissionRule, PolicyEngine, evaluate_policy};

/// Immutable snapshot of a [`PolicyEngine`]'s mode and rules used as the
/// parent side of a narrowed child policy.
///
/// Snapshot evaluation matches the live engine except that mode transforms
/// never widen an `Ask` into an `Allow`: an explicit `Ask` rule stays `Ask`
/// even under bypass mode, while `dont-ask` still narrows `Ask` to `Deny`.
/// A child derived from a snapshot can therefore only be at most as permissive
/// as its parent.
#[derive(Debug, Clone, PartialEq)]
pub struct PolicySnapshot {
    mode: loom_core::PermissionMode,
    rules: Vec<PermissionRule>,
    workspace_root: Option<PathBuf>,
}

impl PolicySnapshot {
    pub fn new(mode: loom_core::PermissionMode, rules: Vec<PermissionRule>) -> Self {
        Self {
            mode,
            rules,
            workspace_root: None,
        }
    }

    pub fn with_workspace_root(mut self, root: impl Into<PathBuf>) -> Self {
        self.workspace_root = Some(root.into());
        self
    }

    pub fn workspace_root(&self) -> Option<&Path> {
        self.workspace_root.as_deref()
    }

    pub fn mode(&self) -> &loom_core::PermissionMode {
        &self.mode
    }

    pub fn rules(&self) -> &[PermissionRule] {
        &self.rules
    }

    pub fn has_matching_rule(&self, request: &PermissionRequest) -> bool {
        self.rules
            .iter()
            .any(|rule| rule.matches_in_workspace(request, self.workspace_root.as_deref()))
    }

    /// Derive a child policy from this snapshot. The optional restriction can
    /// only add further restrictions; it can never widen the snapshot.
    pub fn narrowed(&self, restriction: Option<Arc<dyn PermissionPolicy>>) -> NarrowedPolicy {
        NarrowedPolicy::new(Arc::new(self.clone()), restriction)
    }
}

impl PermissionPolicy for PolicySnapshot {
    fn evaluate(&self, request: &PermissionRequest) -> PermissionDecision {
        evaluate_policy(
            &self.mode,
            &self.rules,
            request,
            false,
            self.workspace_root.as_deref(),
        )
    }
}

impl PolicyEngine {
    /// Capture the current mode and rules as an immutable snapshot.
    pub fn snapshot(&self) -> PolicySnapshot {
        let mut snapshot = PolicySnapshot::new(self.mode().clone(), self.rules().to_vec());
        if let Some(root) = self.workspace_root() {
            snapshot = snapshot.with_workspace_root(root.to_path_buf());
        }
        snapshot
    }

    /// Derive a child policy from this engine's snapshot.
    pub fn narrowed_child(&self, restriction: Option<Arc<dyn PermissionPolicy>>) -> NarrowedPolicy {
        self.snapshot().narrowed(restriction)
    }
}

/// Intersection of a parent policy snapshot with a child restriction.
///
/// Evaluation returns the most restrictive decision of the parent snapshot
/// and the child restriction (`Deny` > `Ask` > `Allow`), treating `Ask` as
/// non-allow. A child can never allow a request the parent does not allow.
#[derive(Clone)]
pub struct NarrowedPolicy {
    parent: Arc<dyn PermissionPolicy>,
    restriction: Option<Arc<dyn PermissionPolicy>>,
}

impl NarrowedPolicy {
    pub fn new(
        parent: Arc<dyn PermissionPolicy>,
        restriction: Option<Arc<dyn PermissionPolicy>>,
    ) -> Self {
        Self {
            parent,
            restriction,
        }
    }

    /// Inherit a parent snapshot without any additional restriction.
    pub fn from_parent(parent: Arc<dyn PermissionPolicy>) -> Self {
        Self::new(parent, None)
    }
}

impl PermissionPolicy for NarrowedPolicy {
    fn evaluate(&self, request: &PermissionRequest) -> PermissionDecision {
        let parent = self.parent.evaluate(request);
        match &self.restriction {
            Some(restriction) => intersect_decisions(parent, restriction.evaluate(request)),
            None => parent,
        }
    }
}

/// Combine two decisions, keeping the more restrictive one. `Deny` and `Ask`
/// both win over `Allow`; on ties the parent decision (and its reason) wins.
pub fn intersect_decisions(
    parent: PermissionDecision,
    restriction: PermissionDecision,
) -> PermissionDecision {
    match (parent, restriction) {
        (deny @ PermissionDecision::Deny { .. }, _) => deny,
        (_, deny @ PermissionDecision::Deny { .. }) => deny,
        (ask @ PermissionDecision::Ask { .. }, _) => ask,
        (_, ask @ PermissionDecision::Ask { .. }) => ask,
        (PermissionDecision::Allow, PermissionDecision::Allow) => PermissionDecision::allow(),
    }
}
