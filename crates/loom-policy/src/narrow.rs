use std::path::{Path, PathBuf};
use std::sync::Arc;

use loom_core::{ApprovalMode, PermissionDecision, PermissionPolicy, PermissionRequest};

use crate::engine::{PermissionRule, PolicyEngine, evaluate_policy};
use crate::readonly_shell::ReadOnlyShellPolicy;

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
    protected_paths: Vec<String>,
    readonly_shell: Option<ReadOnlyShellPolicy>,
}

impl PolicySnapshot {
    pub fn new(mode: loom_core::PermissionMode, rules: Vec<PermissionRule>) -> Self {
        Self {
            mode,
            rules,
            workspace_root: None,
            protected_paths: Vec::new(),
            readonly_shell: None,
        }
    }

    pub fn with_workspace_root(mut self, root: impl Into<PathBuf>) -> Self {
        self.workspace_root = Some(root.into());
        self
    }

    pub fn with_protected_paths(
        mut self,
        paths: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        self.protected_paths = paths.into_iter().map(Into::into).collect();
        self
    }

    pub fn with_readonly_shell_classifier(mut self, policy: ReadOnlyShellPolicy) -> Self {
        self.readonly_shell = Some(policy);
        self
    }

    pub fn readonly_shell_classifier(&self) -> Option<&ReadOnlyShellPolicy> {
        self.readonly_shell.as_ref()
    }

    pub fn workspace_root(&self) -> Option<&Path> {
        self.workspace_root.as_deref()
    }

    pub fn protected_paths(&self) -> &[String] {
        &self.protected_paths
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
        let narrowed = NarrowedPolicy::new(Arc::new(self.clone()), restriction);
        match &self.workspace_root {
            Some(root) => narrowed.with_workspace_root(root.clone()),
            None => narrowed,
        }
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
            &self.protected_paths,
            self.readonly_shell.as_ref(),
        )
    }
}

impl PolicyEngine {
    /// Capture the current mode, rules, workspace root, protected paths, and
    /// optional read-only shell classifier as an immutable snapshot.
    pub fn snapshot(&self) -> PolicySnapshot {
        let mut snapshot = PolicySnapshot::new(self.mode().clone(), self.rules().to_vec());
        if let Some(root) = self.workspace_root() {
            snapshot = snapshot.with_workspace_root(root.to_path_buf());
        }
        if !self.protected_paths().is_empty() {
            snapshot = snapshot.with_protected_paths(self.protected_paths().iter().cloned());
        }
        if let Some(classifier) = self.readonly_shell_classifier() {
            snapshot = snapshot.with_readonly_shell_classifier(classifier.clone());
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
    workspace_root: Option<PathBuf>,
}

impl NarrowedPolicy {
    pub fn new(
        parent: Arc<dyn PermissionPolicy>,
        restriction: Option<Arc<dyn PermissionPolicy>>,
    ) -> Self {
        Self {
            parent,
            restriction,
            workspace_root: None,
        }
    }

    /// Inherit a parent snapshot without any additional restriction.
    pub fn from_parent(parent: Arc<dyn PermissionPolicy>) -> Self {
        Self::new(parent, None)
    }

    pub fn with_workspace_root(mut self, root: impl Into<PathBuf>) -> Self {
        self.workspace_root = Some(root.into());
        self
    }

    pub fn workspace_root(&self) -> Option<&Path> {
        self.workspace_root.as_deref()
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
        (
            deny @ (PermissionDecision::Deny { .. }
            | PermissionDecision::UserRejected { .. }
            | PermissionDecision::TimedOut { .. }),
            _,
        ) => deny,
        (
            _,
            deny @ (PermissionDecision::Deny { .. }
            | PermissionDecision::UserRejected { .. }
            | PermissionDecision::TimedOut { .. }),
        ) => deny,
        (
            PermissionDecision::Ask {
                reason,
                approval_mode: parent_mode,
                execution_scope: parent_scope,
                execution_scope_label: parent_label,
            },
            PermissionDecision::Ask {
                approval_mode: child_mode,
                execution_scope: child_scope,
                execution_scope_label: child_label,
                ..
            },
        ) => PermissionDecision::Ask {
            reason,
            approval_mode: if parent_mode == ApprovalMode::UserOnce
                || child_mode == ApprovalMode::UserOnce
            {
                ApprovalMode::UserOnce
            } else {
                ApprovalMode::Standard
            },
            execution_scope: parent_scope.or(child_scope),
            execution_scope_label: parent_label.or(child_label),
        },
        (ask @ PermissionDecision::Ask { .. }, _) => ask,
        (_, ask @ PermissionDecision::Ask { .. }) => ask,
        (PermissionDecision::Allow, PermissionDecision::Allow) => PermissionDecision::allow(),
    }
}
