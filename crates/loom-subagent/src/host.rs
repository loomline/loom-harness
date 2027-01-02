//! Host-side child-context derivation helpers.
//!
//! Hosts compose these helpers to build a delegated child's permission
//! snapshot, toolset, hooks, and middleware stack from the immediate parent's
//! effective state without depending on an application-specific subagent host.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use serde_json::Value;

use loom_core::{
    ErrorKind, HookRegistry, LoomError, Middleware, PermissionDecision, PermissionMode,
    PermissionPolicy, PermissionRequest, Tool, ToolExposure, ToolOrigin, ToolScope, Toolkit,
};
use loom_policy::{
    NarrowedPolicy, PermissionRule, PolicyEngine, PolicySnapshot, intersect_decisions,
};

use crate::definition::SubagentDefinition;
use crate::delegation_tools::SEND_MESSAGE_TOOL_NAME;
use crate::tools::{
    DELEGATE_TOOL_NAME, McpToolMetadataResolver, apply_tool_filter_with_options,
    ensure_toolset_non_empty,
};

const DEFAULT_DELEGATION_TOOL_NAMES: [&str; 1] = [DELEGATE_TOOL_NAME];

pub fn mode_restrictiveness(mode: &PermissionMode) -> u8 {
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

/// Host-supplied predicate marking specific requests as requiring approval
/// while plan mode is active. Cannot widen any decision to `Allow`.
pub type PlanAskPredicate = Arc<dyn Fn(&PermissionRequest) -> bool + Send + Sync>;

fn apply_plan_overlay(
    base: PermissionDecision,
    base_has_matching_rule: bool,
    plan_mode: bool,
    plan_ask: Option<&(PlanAskPredicate, String)>,
    request: &PermissionRequest,
) -> PermissionDecision {
    if !plan_mode {
        return base;
    }
    // Explicit ordered rules always win for non-allow decisions (keeping their
    // reason intact). Without an explicit non-allow rule, intersect `base` with
    // the plan overlay so Ask/Deny can never widen to Allow or Ask.
    if base_has_matching_rule && !matches!(base, PermissionDecision::Allow) {
        return base;
    }
    let plan_decision = if let Some((predicate, reason)) = plan_ask
        && predicate(request)
    {
        PermissionDecision::ask(reason.clone())
    } else if request.is_read_only || request.annotations.read_only_hint {
        PermissionDecision::allow()
    } else {
        PermissionDecision::deny(format!(
            "plan mode is read-only; tool `{}` is unavailable until the plan is approved",
            request.tool_name
        ))
    };
    intersect_decisions(base, plan_decision)
}

/// Immutable parent permission snapshot that children narrow from.
///
/// The base snapshot never widens an explicit `Ask` into `Allow`; plan mode
/// is a restriction overlay that propagates to every descendant.
#[derive(Clone)]
pub struct SubagentPermissionSnapshot {
    base: PolicySnapshot,
    mode: PermissionMode,
    plan_mode: bool,
    plan_ask: Option<(PlanAskPredicate, String)>,
    restrictions: Vec<Arc<dyn PermissionPolicy>>,
}

impl SubagentPermissionSnapshot {
    pub fn new(mode: PermissionMode, rules: Vec<PermissionRule>, plan_mode: bool) -> Self {
        let base = PolicySnapshot::new(mode, rules);
        let mode = base.mode().clone();
        Self {
            base,
            mode,
            plan_mode,
            plan_ask: None,
            restrictions: Vec::new(),
        }
    }

    /// Install a host-supplied predicate that converts matching requests to
    /// `Ask(reason)` while plan mode is active. This hook can never widen a
    /// decision to `Allow`, keeping host-specific tool names out of
    /// `loom-subagent`.
    pub fn with_plan_ask_predicate(
        mut self,
        predicate: impl Fn(&PermissionRequest) -> bool + Send + Sync + 'static,
        reason: impl Into<String>,
    ) -> Self {
        self.plan_ask = Some((Arc::new(predicate), reason.into()));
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

    pub fn workspace_root(&self) -> Option<&std::path::Path> {
        self.base.workspace_root()
    }

    pub fn protected_paths(&self) -> &[String] {
        self.base.protected_paths()
    }

    pub fn mode(&self) -> &PermissionMode {
        &self.mode
    }

    pub fn is_plan_mode(&self) -> bool {
        self.plan_mode
    }

    /// Narrow this snapshot for a child definition's permission mode. The
    /// restriction keeps the parent's explicit rules so user allow rules
    /// survive, while intersecting with the parent snapshot prevents widening.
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

    /// Derive a child policy intersectable with an extra restriction.
    pub fn narrowed(&self, restriction: Option<Arc<dyn PermissionPolicy>>) -> NarrowedPolicy {
        let narrowed = NarrowedPolicy::new(Arc::new(self.clone()), restriction);
        match self.base.workspace_root() {
            Some(root) => narrowed.with_workspace_root(root.to_path_buf()),
            None => narrowed,
        }
    }

    pub fn policy(&self) -> Arc<dyn PermissionPolicy> {
        Arc::new(self.clone())
    }

    /// Host metadata keys for scoped extension execution contexts.
    pub fn metadata(&self) -> BTreeMap<String, Value> {
        BTreeMap::from([
            (
                "permission_mode".to_string(),
                Value::String(self.mode.as_str().to_string()),
            ),
            ("plan_mode".to_string(), Value::Bool(self.plan_mode)),
        ])
    }
}

impl PermissionPolicy for SubagentPermissionSnapshot {
    fn evaluate(&self, request: &PermissionRequest) -> PermissionDecision {
        let base = self.base.evaluate(request);
        let mut decision = apply_plan_overlay(
            base,
            self.base.has_matching_rule(request),
            self.plan_mode,
            self.plan_ask.as_ref(),
            request,
        );
        for restriction in &self.restrictions {
            decision = intersect_decisions(decision, restriction.evaluate(request));
        }
        decision
    }
}

/// Parent state a child is derived from.
pub struct ParentContext {
    pub session_id: String,
    pub permission_snapshot: SubagentPermissionSnapshot,
    pub toolkit: Toolkit,
    pub hooks: HookRegistry,
    pub middlewares: Vec<Arc<dyn Middleware>>,
}

impl ParentContext {
    pub fn new(
        session_id: impl Into<String>,
        permission_snapshot: SubagentPermissionSnapshot,
    ) -> Self {
        Self {
            session_id: session_id.into(),
            permission_snapshot,
            toolkit: Toolkit::new(Vec::new(), Vec::new()),
            hooks: HookRegistry::new(),
            middlewares: Vec::new(),
        }
    }
}

/// Host-supplied callback for rebinding or wrapping inherited child tools
/// (for example, rebinding a stateful per-session tool to a fresh child cache
/// or snapshot) without coupling `loom-subagent` to any specific tool or
/// resource crate.
pub type ToolRewriter<'a> = dyn Fn(&str, &ToolOrigin, Arc<dyn Tool>) -> Arc<dyn Tool> + Sync + 'a;

/// Depth and tool-filter policy applied when deriving a child context.
pub struct ChildDerivationOptions<'a> {
    pub depth: usize,
    pub max_depth: usize,
    pub framework_excluded: &'a [&'a str],
    pub delegation_tool_names: &'a [&'a str],
    pub mcp_metadata: Option<&'a McpToolMetadataResolver<'a>>,
    pub tool_rewriter: Option<&'a ToolRewriter<'a>>,
}

impl Default for ChildDerivationOptions<'_> {
    fn default() -> Self {
        Self {
            depth: 1,
            max_depth: 1,
            framework_excluded: &[],
            delegation_tool_names: DEFAULT_DELEGATION_TOOL_NAMES.as_slice(),
            mcp_metadata: None,
            tool_rewriter: None,
        }
    }
}

impl<'a> ChildDerivationOptions<'a> {
    pub fn with_depth(mut self, depth: usize) -> Self {
        self.depth = depth;
        self
    }

    pub fn with_max_depth(mut self, max_depth: usize) -> Self {
        self.max_depth = max_depth;
        self
    }

    pub fn with_framework_excluded(mut self, names: &'a [&'a str]) -> Self {
        self.framework_excluded = names;
        self
    }

    pub fn with_delegation_tool_names(mut self, names: &'a [&'a str]) -> Self {
        self.delegation_tool_names = names;
        self
    }

    pub fn with_mcp_metadata(mut self, resolver: &'a McpToolMetadataResolver<'a>) -> Self {
        self.mcp_metadata = Some(resolver);
        self
    }

    pub fn with_tool_rewriter(mut self, rewriter: &'a ToolRewriter<'a>) -> Self {
        self.tool_rewriter = Some(rewriter);
        self
    }
}

/// Effective child context produced by derivation.
pub struct DerivedChildContext {
    pub session_id: String,
    pub parent_session_id: String,
    pub permission_snapshot: SubagentPermissionSnapshot,
    pub toolkit: Toolkit,
    pub hooks: HookRegistry,
    pub middlewares: Vec<Arc<dyn Middleware>>,
}

impl DerivedChildContext {
    pub fn permission_policy(&self) -> Arc<dyn PermissionPolicy> {
        self.permission_snapshot.policy()
    }
}

/// Derive a child's effective context from the immediate parent's effective
/// state. Main-scoped tools and any existing `send_message` tool are dropped,
/// the definition filter is applied with host-supplied delegation tool names
/// (never stripping `send_message`), and the child's bound `send_message` tool
/// is injected last so allowlists cannot remove it.
pub fn derive_child_context(
    parent: &ParentContext,
    child_session_id: &str,
    definition: &SubagentDefinition,
    options: &ChildDerivationOptions<'_>,
    messenger: Arc<dyn Tool>,
) -> Result<DerivedChildContext, LoomError> {
    if messenger.name() != SEND_MESSAGE_TOOL_NAME {
        return Err(LoomError::new(
            ErrorKind::InvalidRequest,
            format!(
                "child messenger must be named `{SEND_MESSAGE_TOOL_NAME}`; got `{}`",
                messenger.name()
            ),
        ));
    }
    let permission_snapshot = parent
        .permission_snapshot
        .narrowed_by_mode(definition.permission_mode.as_ref());
    let parent_active = parent.toolkit.active_tools_with_origins();
    let mut origin_by_name: HashMap<String, ToolOrigin> = HashMap::new();
    let mut seen_names: HashSet<String> = HashSet::with_capacity(parent_active.len());
    let mut candidate_tools: Vec<Arc<dyn Tool>> = Vec::with_capacity(parent_active.len());
    for (tool, origin) in parent_active {
        let name = tool.name();
        if tool.scope() == ToolScope::Main || name == SEND_MESSAGE_TOOL_NAME {
            continue;
        }
        if seen_names.insert(name.to_string()) {
            origin_by_name.insert(name.to_string(), origin);
            candidate_tools.push(tool);
        }
    }
    // Carry eligible deferred tools from the parent catalog into the child
    // toolkit so explicitly allowlisted deferred tools activate immediately
    // while unselected deferred tools remain discoverable via `tool_search`.
    for (tool, origin) in parent.toolkit.nested_tools_with_origins() {
        let name = tool.name();
        if tool.exposure() != ToolExposure::Deferred
            || tool.scope() == ToolScope::Main
            || name == SEND_MESSAGE_TOOL_NAME
        {
            continue;
        }
        if seen_names.insert(name.to_string()) {
            origin_by_name.insert(name.to_string(), origin);
            candidate_tools.push(tool);
        }
    }
    let effective_delegation: Vec<&str> = options
        .delegation_tool_names
        .iter()
        .copied()
        .filter(|name| *name != SEND_MESSAGE_TOOL_NAME)
        .collect();
    let filtered = apply_tool_filter_with_options(
        candidate_tools,
        definition,
        options.depth,
        options.max_depth,
        options.framework_excluded,
        &effective_delegation,
        options.mcp_metadata,
    );
    ensure_toolset_non_empty(definition, &filtered)?;
    let mut child_pairs: Vec<(Arc<dyn Tool>, ToolOrigin)> = filtered
        .into_iter()
        .map(|tool| {
            let name = tool.name().to_string();
            let origin = origin_by_name.remove(&name).unwrap_or(ToolOrigin::Builtin);
            let tool = match options.tool_rewriter {
                Some(rewrite) => rewrite(&name, &origin, tool),
                None => tool,
            };
            (tool, origin)
        })
        .collect();
    // Injected after the definition filter so allowlists cannot remove the
    // child's unified messaging tool.
    child_pairs.push((messenger, ToolOrigin::Builtin));
    let toolkit = Toolkit::new_with_origins(child_pairs, Vec::new());
    for (tool, _) in toolkit.all_tools_with_origins() {
        if tool.exposure() == ToolExposure::Deferred {
            let meta = options
                .mcp_metadata
                .and_then(|resolve| resolve(tool.as_ref()));
            let explicitly_allowed = definition.tools.as_ref().is_some_and(|allowlist| {
                allowlist.iter().any(|selector| {
                    selector == tool.name()
                        || meta.as_ref().is_some_and(|m| m.selector() == *selector)
                })
            });
            if explicitly_allowed || tool.default_active() {
                let _ = toolkit.activate_tool(tool.name());
            }
        }
    }
    let mut hooks = HookRegistry::new();
    for hook in parent.hooks.hooks() {
        hooks.add(hook.clone());
    }
    Ok(DerivedChildContext {
        session_id: child_session_id.to_string(),
        parent_session_id: parent.session_id.clone(),
        permission_snapshot,
        toolkit,
        hooks,
        middlewares: parent.middlewares.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use loom_core::{ApprovalMode, ToolAnnotations};
    use serde_json::json;

    #[test]
    fn plan_overlay_never_widens_workspace_escape_for_read_only_tool() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let outside_file = outside.join("secret.txt");
        let snapshot = SubagentPermissionSnapshot::new(
            PermissionMode::new(PermissionMode::DEFAULT),
            vec![],
            true,
        )
        .with_workspace_root(&ws);

        let request = PermissionRequest::new(
            "c1",
            "read_file",
            json!({"path": outside_file.to_string_lossy()}),
            PermissionMode::new(PermissionMode::DEFAULT),
            true,
        )
        .with_annotations(ToolAnnotations {
            read_only_hint: true,
            ..Default::default()
        });

        let decision = snapshot.evaluate(&request);
        assert!(
            matches!(decision, PermissionDecision::Ask { ref reason, .. } if reason.contains("outside workspace")),
            "plan mode must preserve workspace-escape Ask, got {decision:?}"
        );
    }

    #[test]
    fn plan_overlay_never_widens_dangerous_command_on_read_only_tool() {
        let snapshot = SubagentPermissionSnapshot::new(
            PermissionMode::new(PermissionMode::DEFAULT),
            vec![],
            true,
        );
        let request = PermissionRequest::new(
            "c1",
            "inspect",
            json!({"command": "rm -rf /"}),
            PermissionMode::new(PermissionMode::DEFAULT),
            true,
        )
        .with_annotations(
            ToolAnnotations {
                read_only_hint: true,
                ..Default::default()
            }
            .with_shell_command_arg("command"),
        );

        let decision = snapshot.evaluate(&request);
        assert!(
            matches!(
                decision,
                PermissionDecision::Ask {
                    approval_mode: ApprovalMode::UserOnce,
                    ..
                }
            ),
            "plan mode must preserve UserOnce Ask on dangerous command, got {decision:?}"
        );
    }

    #[test]
    fn plan_overlay_never_widens_dont_ask_deny_to_plan_ask() {
        let snapshot = SubagentPermissionSnapshot::new(
            PermissionMode::new(PermissionMode::DONT_ASK),
            vec![],
            true,
        )
        .with_plan_ask_predicate(|req| req.tool_name == "special", "confirm special");

        let request = PermissionRequest::new(
            "c1",
            "special",
            json!({}),
            PermissionMode::new(PermissionMode::DONT_ASK),
            false,
        );

        let decision = snapshot.evaluate(&request);
        assert!(
            matches!(decision, PermissionDecision::Deny { .. }),
            "plan_ask must not widen dont-ask Deny to Ask, got {decision:?}"
        );
    }

    #[test]
    fn plan_overlay_preserves_explicit_non_allow_rule_reason() {
        let rule = PermissionRule::new("read_file", PermissionDecision::ask("explicit reason"))
            .with_path("secrets/**");
        let snapshot = SubagentPermissionSnapshot::new(
            PermissionMode::new(PermissionMode::DEFAULT),
            vec![rule],
            true,
        );
        let request = PermissionRequest::new(
            "c1",
            "read_file",
            json!({"path": "secrets/key"}),
            PermissionMode::new(PermissionMode::DEFAULT),
            true,
        )
        .with_annotations(ToolAnnotations {
            read_only_hint: true,
            ..Default::default()
        });

        assert_eq!(
            snapshot.evaluate(&request),
            PermissionDecision::ask("explicit reason")
        );
    }
}
