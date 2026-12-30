//! Generic permission policy seams: annotation-based "always allow" rules,
//! host overlays on top of a base policy, and immutable snapshots that narrow
//! without widening.

use std::path::Path;
use std::sync::Arc;

use loom_core::{
    PermissionDecision, PermissionMode, PermissionPolicy, PermissionRequest, ToolAnnotations,
};
use loom_policy::{
    NarrowedPolicy, PermissionRule, PolicyEngine, PolicySnapshot, ScopedRuleRejectReason,
    intersect_decisions, suggest_scoped_rules_checked, suggest_scoped_rules_with_protected,
};

/// Derives precise, scoped `Allow` rules for an "always allow" approval choice,
/// returning a specific [`ScopedRuleRejectReason`] when no safe scoped rule
/// can be derived.
pub fn scoped_always_allow_rules_checked(
    request: &PermissionRequest,
    workspace_root: Option<&Path>,
    protected_paths: &[String],
) -> Result<Vec<PermissionRule>, ScopedRuleRejectReason> {
    suggest_scoped_rules_checked(request, workspace_root, protected_paths)
}

/// Derives precise, scoped `Allow` rules for an "always allow" approval choice.
///
/// Delegates to [`loom_policy::suggest_scoped_rules_with_protected`] and NEVER
/// falls back to a tool-wide `Allow` rule.
pub fn scoped_always_allow_rules(
    request: &PermissionRequest,
    workspace_root: Option<&Path>,
    protected_paths: &[String],
) -> Vec<PermissionRule> {
    suggest_scoped_rules_with_protected(request, workspace_root, protected_paths)
}

/// Builds a single scoped allow rule when a user chooses "always allow" for a
/// tool approval, returning `None` when no single precise scoped rule can be
/// derived (unannotated tools, banned launchers, protected paths, symlinks,
/// or compound commands producing multiple sub-rules).
pub fn always_allow_rule(
    tool_name: &str,
    arguments: &serde_json::Value,
    annotations: &ToolAnnotations,
) -> Option<PermissionRule> {
    let request = PermissionRequest::new(
        "",
        tool_name,
        arguments.clone(),
        PermissionMode::new(PermissionMode::DEFAULT),
        false,
    )
    .with_annotations(annotations.clone());
    let rules = scoped_always_allow_rules(&request, None, &[]);
    if rules.len() == 1 {
        rules.into_iter().next()
    } else {
        None
    }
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

/// Ordered composition of [`PermissionOverlay`] layers.
///
/// Overlays execute in registration order (host built-in overlay first, then
/// additive contributor overlays). Once any overlay returns a denial
/// ([`PermissionDecision::is_denied`]), evaluation short-circuits immediately
/// so later overlays cannot weaken a `Deny`, `UserRejected`, or `TimedOut`
/// decision into `Allow` or `Ask`.
#[derive(Clone, Default)]
pub struct PermissionOverlayChain {
    overlays: Vec<Arc<dyn PermissionOverlay>>,
}

impl PermissionOverlayChain {
    pub fn new(overlays: Vec<Arc<dyn PermissionOverlay>>) -> Self {
        Self { overlays }
    }

    /// Composes an optional host built-in overlay with additive contributor
    /// overlays. Returns `None` when empty and the single overlay directly when
    /// only one layer is registered.
    pub fn from_host_and_extras(
        host: Option<&Arc<dyn PermissionOverlay>>,
        extras: &[Arc<dyn PermissionOverlay>],
    ) -> Option<Arc<dyn PermissionOverlay>> {
        let mut all = Vec::with_capacity(usize::from(host.is_some()) + extras.len());
        if let Some(host) = host {
            all.push(Arc::clone(host));
        }
        all.extend(extras.iter().cloned());
        match all.len() {
            0 => None,
            1 => all.into_iter().next(),
            _ => Some(Arc::new(Self { overlays: all })),
        }
    }

    pub fn overlays(&self) -> &[Arc<dyn PermissionOverlay>] {
        &self.overlays
    }
}

impl PermissionOverlay for PermissionOverlayChain {
    fn overlay(
        &self,
        request: &PermissionRequest,
        base: PermissionDecision,
        base_has_matching_rule: bool,
    ) -> PermissionDecision {
        // The first overlay (host built-in) always sees `base` so mode-level
        // exemptions (such as `dont-ask` with no matching rule) stay intact.
        // Once any overlay returns a denial variant, stop immediately so no
        // subsequent overlay can weaken it.
        let mut decision = base;
        for overlay in &self.overlays {
            decision = overlay.overlay(request, decision, base_has_matching_rule);
            if decision.is_denied() {
                return decision;
            }
        }
        decision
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
        PermissionMode::GUARDED => 1,
        PermissionMode::ACCEPT_EDITS => 2,
        PermissionMode::DEFAULT => 3,
        PermissionMode::DONT_ASK => 4,
        // Unknown modes fail closed when composing effective metadata.
        _ => 4,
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

    pub fn with_protected_paths(
        mut self,
        paths: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        self.base = self.base.with_protected_paths(paths);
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
        let narrowed = NarrowedPolicy::new(Arc::new(self.clone()), restriction);
        match self.base.workspace_root() {
            Some(root) => narrowed.with_workspace_root(root.to_path_buf()),
            None => narrowed,
        }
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
        if !self.base.protected_paths().is_empty() {
            engine = engine.with_protected_paths(self.base.protected_paths().iter().cloned());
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
