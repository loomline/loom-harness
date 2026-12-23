//! Generic permission policy seams: annotation-based "always allow" rules,
//! host overlays on top of a base policy, and immutable snapshots that narrow
//! without widening.

use std::sync::Arc;

use loom_core::{
    PermissionDecision, PermissionMode, PermissionPolicy, PermissionRequest, ToolAnnotations,
};
use loom_policy::{
    NarrowedPolicy, PermissionRule, PolicyEngine, PolicySnapshot, escape_glob, intersect_decisions,
};

/// Builds the allow rule recorded when a user chooses "always allow" for a
/// tool approval: tools annotated with a shell command argument are scoped by
/// that command glob, tools annotated as file edits by the annotated path arg
/// (falling back to `path`), and tools declaring `workdir_arg` additionally
/// bind the working directory glob when present.
pub fn always_allow_rule(
    tool_name: &str,
    arguments: &serde_json::Value,
    annotations: &ToolAnnotations,
) -> PermissionRule {
    let mut rule = PermissionRule::new(tool_name.to_string(), PermissionDecision::allow());
    if let Some(command_key) = annotations.shell_command_arg.as_deref()
        && let Some(command) = arguments.get(command_key).and_then(|value| value.as_str())
    {
        rule = rule.with_command(escape_glob(command));
    } else if annotations.file_edit_hint {
        let path_key = annotations.path_arg.as_deref().unwrap_or("path");
        if let Some(path) = arguments.get(path_key).and_then(|value| value.as_str()) {
            rule = rule.with_path(escape_glob(path));
        }
    }
    if let Some(workdir_key) = annotations.workdir_arg.as_deref()
        && let Some(workdir) = arguments.get(workdir_key).and_then(|value| value.as_str())
        && !workdir.trim().is_empty()
    {
        rule = rule.with_workdir(escape_glob(workdir));
    }
    rule
}

/// Host policy layer evaluated on top of the base policy decision.
///
/// `base_has_matching_rule` says whether an explicit ordered rule matched the
/// request (as opposed to the base mode fallback), letting overlays avoid
/// weakening explicit deny/ask rules.
pub trait PermissionOverlay: Send + Sync {
    fn overlay(
        &self,
        request: &PermissionRequest,
        base: PermissionDecision,
        base_has_matching_rule: bool,
    ) -> PermissionDecision;
}

/// Adapter turning a closure into a [`PermissionOverlay`].
pub struct PermissionOverlayFn<F>(pub F);

impl<F> PermissionOverlayFn<F> {
    pub fn new(overlay: F) -> Self {
        Self(overlay)
    }
}

impl<F> PermissionOverlay for PermissionOverlayFn<F>
where
    F: Fn(&PermissionRequest, PermissionDecision, bool) -> PermissionDecision + Send + Sync,
{
    fn overlay(
        &self,
        request: &PermissionRequest,
        base: PermissionDecision,
        base_has_matching_rule: bool,
    ) -> PermissionDecision {
        (self.0)(request, base, base_has_matching_rule)
    }
}

fn evaluate_with_overlay(
    base: &PolicyEngine,
    overlay: Option<&dyn PermissionOverlay>,
    request: &PermissionRequest,
) -> PermissionDecision {
    let base_decision = base.evaluate(request);
    match overlay {
        Some(overlay) => overlay.overlay(request, base_decision, base.has_matching_rule(request)),
        None => base_decision,
    }
}

/// Live policy wrapping a base [`PolicyEngine`] with an optional host overlay.
pub struct OverlayPermissionPolicy {
    base: PolicyEngine,
    overlay: Option<Arc<dyn PermissionOverlay>>,
}

impl OverlayPermissionPolicy {
    pub fn new(base: PolicyEngine, overlay: Option<Arc<dyn PermissionOverlay>>) -> Self {
        Self { base, overlay }
    }

    pub fn with_overlay(base: PolicyEngine, overlay: Arc<dyn PermissionOverlay>) -> Self {
        Self {
            base,
            overlay: Some(overlay),
        }
    }

    pub fn base(&self) -> &PolicyEngine {
        &self.base
    }

    pub fn overlay(&self) -> Option<&Arc<dyn PermissionOverlay>> {
        self.overlay.as_ref()
    }
}

impl PermissionPolicy for OverlayPermissionPolicy {
    fn evaluate(&self, request: &PermissionRequest) -> PermissionDecision {
        evaluate_with_overlay(&self.base, self.overlay.as_deref(), request)
    }
}

fn mode_restrictiveness(mode: &PermissionMode) -> u8 {
    match mode.as_str() {
        PermissionMode::BYPASS => 0,
        PermissionMode::ACCEPT_EDITS => 1,
        PermissionMode::DEFAULT => 2,
        PermissionMode::DONT_ASK => 3,
        // Unknown modes fail closed when composing effective metadata.
        _ => 3,
    }
}

/// Immutable snapshot of an effective permission policy, suitable for sharing
/// with child/delegated runs. The base snapshot never widens an `Ask` into an
/// `Allow`; an optional overlay and restriction list apply on top. Restrictions
/// are intersected, so a child can only narrow the parent snapshot.
#[derive(Clone)]
pub struct PermissionPolicySnapshot {
    base: PolicySnapshot,
    overlay: Option<Arc<dyn PermissionOverlay>>,
    restrictions: Vec<Arc<dyn PermissionPolicy>>,
    mode: PermissionMode,
}

impl PermissionPolicySnapshot {
    pub fn new(mode: PermissionMode, rules: Vec<PermissionRule>) -> Self {
        let base = PolicySnapshot::new(mode, rules);
        let mode = base.mode().clone();
        Self {
            base,
            overlay: None,
            restrictions: Vec::new(),
            mode,
        }
    }

    pub fn new_with_overlay(
        mode: PermissionMode,
        rules: Vec<PermissionRule>,
        overlay: Option<Arc<dyn PermissionOverlay>>,
    ) -> Self {
        let mut snapshot = Self::new(mode, rules);
        snapshot.overlay = overlay;
        snapshot
    }

    pub fn with_overlay(mut self, overlay: Arc<dyn PermissionOverlay>) -> Self {
        self.overlay = Some(overlay);
        self
    }

    pub fn with_workspace_root(mut self, root: impl Into<std::path::PathBuf>) -> Self {
        self.base = self.base.with_workspace_root(root);
        self
    }

    pub fn mode(&self) -> &PermissionMode {
        &self.mode
    }

    pub fn base(&self) -> &PolicySnapshot {
        &self.base
    }

    /// Narrow this snapshot for a child policy. The restriction can add
    /// further restrictions but can never widen the parent snapshot.
    pub fn narrowed(&self, restriction: Option<Arc<dyn PermissionPolicy>>) -> NarrowedPolicy {
        NarrowedPolicy::new(Arc::new(self.clone()), restriction)
    }

    /// Compose a child permission mode onto this snapshot. The mode
    /// restriction keeps the parent's explicit rules so user-configured rules
    /// survive mode narrowing, while unmatched tools fall back to the child
    /// mode. Intersecting with the parent snapshot still prevents widening.
    pub fn narrowed_by_mode(&self, mode: Option<&PermissionMode>) -> Self {
        let mut narrowed = self.clone();
        let Some(mode) = mode else {
            return narrowed;
        };
        let mut engine = PolicyEngine::with_rules(mode.clone(), self.base.rules().to_vec());
        if let Some(root) = self.base.workspace_root() {
            engine = engine.with_workspace_root(root.to_path_buf());
        }
        narrowed.restrictions.push(Arc::new(engine));
        if mode_restrictiveness(mode) > mode_restrictiveness(&self.mode) {
            narrowed.mode = mode.clone();
        }
        narrowed
    }
}

impl PermissionPolicy for PermissionPolicySnapshot {
    fn evaluate(&self, request: &PermissionRequest) -> PermissionDecision {
        let base = self.base.evaluate(request);
        let overlay = self.overlay.as_deref();
        let mut decision = match overlay {
            Some(overlay) => overlay.overlay(request, base, self.base.has_matching_rule(request)),
            None => base,
        };
        for restriction in &self.restrictions {
            decision = intersect_decisions(decision, restriction.evaluate(request));
        }
        decision
    }
}
