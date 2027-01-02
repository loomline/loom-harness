use std::path::{Path, PathBuf};

use loom_core::{
    ApprovalMode, PermissionDecision, PermissionMode, PermissionPolicy, PermissionRequest,
};
use serde::{Deserialize, Serialize};

use crate::command_rules::{
    CompoundAllowMatch, command_matches_for_allow_with_env, command_matches_for_restrict,
    has_compound_syntax, match_compound_subcommands_or_readonly,
};
use crate::danger::{
    annotated_command, annotated_workdir, dangerous_command_reason_for_with_workdir,
};
use crate::path_match::{
    is_outside_workspace, is_protected_path, is_target_symlink, path_matches_rule,
    workdir_matches_rule,
};
use crate::readonly_shell::ReadOnlyShellPolicy;

/// Authority source of a [`PermissionRule`].
///
/// Ordered from lowest to highest precedence:
/// `Grant < Session < Project < User < Cli < Managed`.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum RuleSource {
    Grant,
    Session,
    Project,
    #[default]
    User,
    Cli,
    Managed,
}

impl RuleSource {
    fn is_default(source: &Self) -> bool {
        *source == Self::User
    }
}

/// Explicit policy rule. All matching rules are evaluated with `deny > ask > allow`
/// precedence across sources; within one decision, higher [`RuleSource`]
/// priority wins (first rule on ties).
///
/// Unknown fields are rejected on deserialization so typos such as `commandn`
/// fail load instead of widening a rule to the whole tool.
///
/// A rule matches a request when `tool` is `"*"` or equals the request's tool
/// name and *every* specified matcher (`argument_contains`, `command`, `path`,
/// `workdir`) also matches; unspecified matchers do not constrain the rule.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PermissionRule {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "RuleSource::is_default")]
    pub source: RuleSource,
    pub tool: String,
    /// Substring match against the JSON-serialized request arguments. Kept for
    /// backward compatibility with rules written before typed matchers existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub argument_contains: Option<String>,
    /// Glob over the shell command argument: the key named by
    /// `annotations.shell_command_arg` when present, else `command`. `*`
    /// matches any sequence including `/` because commands are free-form text,
    /// and `?` matches one character. Compound commands require every
    /// subcommand to match for `Allow`, and match if any subcommand matches
    /// for `Deny`/`Ask`. A request without a string argument at that key never
    /// matches a rule that specifies this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    /// Glob over the `path` argument of a file tool, after stripping a leading
    /// `./` from both the pattern and the request path. `*` and `?` stay within
    /// one path segment (never crossing `/`); `**` matches across segments, and
    /// `**/` may match zero segments, so `src/**` covers `src/a.rs` and
    /// `**/*.lock` covers `Cargo.lock`. Both requested and symlink-resolved
    /// paths must match for `Allow`; either matching triggers `Deny`/`Ask`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Glob over the working directory argument named by
    /// `annotations.workdir_arg`, normalized lexically (and resolved relative
    /// to the engine's `workspace_root` when configured). A request without a
    /// non-empty string argument at that key never matches a rule specifying
    /// this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workdir: Option<String>,
    pub decision: PermissionDecision,
}

impl PermissionRule {
    pub fn new(tool: impl Into<String>, decision: PermissionDecision) -> Self {
        Self {
            id: None,
            source: RuleSource::default(),
            tool: tool.into(),
            argument_contains: None,
            command: None,
            path: None,
            workdir: None,
            decision,
        }
    }

    pub fn with_id(mut self, id: impl Into<String>) -> Self {
        self.id = Some(id.into());
        self
    }

    pub fn with_source(mut self, source: RuleSource) -> Self {
        self.source = source;
        self
    }

    pub fn with_argument_contains(mut self, pattern: impl Into<String>) -> Self {
        self.argument_contains = Some(pattern.into());
        self
    }

    pub fn with_command(mut self, pattern: impl Into<String>) -> Self {
        self.command = Some(pattern.into());
        self
    }

    pub fn with_path(mut self, pattern: impl Into<String>) -> Self {
        self.path = Some(pattern.into());
        self
    }

    pub fn with_workdir(mut self, pattern: impl Into<String>) -> Self {
        self.workdir = Some(pattern.into());
        self
    }

    pub fn matches(&self, request: &PermissionRequest) -> bool {
        self.matches_in_workspace(request, None)
    }

    pub fn matches_in_workspace(
        &self,
        request: &PermissionRequest,
        workspace_root: Option<&Path>,
    ) -> bool {
        self.matches_in_workspace_with_env(request, workspace_root, &[])
    }

    pub(crate) fn matches_in_workspace_with_env(
        &self,
        request: &PermissionRequest,
        workspace_root: Option<&Path>,
        extra_safe_env: &[String],
    ) -> bool {
        let is_allow = matches!(self.decision, PermissionDecision::Allow);
        if !self.matches_non_command(request, workspace_root, is_allow) {
            return false;
        }
        if let Some(pattern) = &self.command {
            let Some(command) = annotated_command(
                &request.arguments,
                request.annotations.shell_command_arg.as_deref(),
            ) else {
                return false;
            };
            if is_allow {
                if !command_matches_for_allow_with_env(pattern, command, extra_safe_env) {
                    return false;
                }
            } else if !command_matches_for_restrict(pattern, command, extra_safe_env) {
                return false;
            }
        }
        true
    }

    fn matches_non_command(
        &self,
        request: &PermissionRequest,
        workspace_root: Option<&Path>,
        match_all_paths: bool,
    ) -> bool {
        if self.tool != "*" && self.tool != request.tool_name {
            return false;
        }
        if let Some(pattern) = &self.argument_contains {
            let serialized = serde_json::to_string(&request.arguments).unwrap_or_default();
            if !serialized.contains(pattern.as_str()) {
                return false;
            }
        }
        if let Some(pattern) = &self.path {
            let path_key = request.annotations.path_arg.as_deref().unwrap_or("path");
            let Some(path) = request.arguments.get(path_key).and_then(|v| v.as_str()) else {
                return false;
            };
            if !path_matches_rule(pattern, path, workspace_root, match_all_paths) {
                return false;
            }
        }
        if let Some(pattern) = &self.workdir {
            let Some(workdir) = annotated_workdir(
                &request.arguments,
                request.annotations.workdir_arg.as_deref(),
            ) else {
                return false;
            };
            if !workdir_matches_rule(pattern, workdir, workspace_root, match_all_paths) {
                return false;
            }
        }
        true
    }
}

#[derive(Debug, Clone)]
pub struct PolicyEngine {
    mode: PermissionMode,
    rules: Vec<PermissionRule>,
    workspace_root: Option<PathBuf>,
    protected_paths: Vec<String>,
    readonly_shell: Option<ReadOnlyShellPolicy>,
}

impl PolicyEngine {
    pub fn new(mode: PermissionMode) -> Self {
        Self {
            mode,
            rules: Vec::new(),
            workspace_root: None,
            protected_paths: Vec::new(),
            readonly_shell: None,
        }
    }

    pub fn with_rules(mode: PermissionMode, rules: Vec<PermissionRule>) -> Self {
        Self {
            mode,
            rules,
            workspace_root: None,
            protected_paths: Vec::new(),
            readonly_shell: None,
        }
    }

    pub fn with_rule(mut self, rule: PermissionRule) -> Self {
        self.rules.push(rule);
        self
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

    /// Enable the opt-in fail-closed read-only shell classifier. Disabled by
    /// default in [`PolicyEngine::new`] and [`PolicyEngine::with_rules`].
    pub fn with_readonly_shell_classifier(mut self, policy: ReadOnlyShellPolicy) -> Self {
        self.readonly_shell = Some(policy);
        self
    }

    /// Disable the read-only shell classifier on this engine.
    pub fn without_readonly_shell_classifier(mut self) -> Self {
        self.readonly_shell = None;
        self
    }

    pub fn readonly_shell_classifier(&self) -> Option<&ReadOnlyShellPolicy> {
        self.readonly_shell.as_ref()
    }

    pub fn protected_paths(&self) -> &[String] {
        &self.protected_paths
    }

    pub fn workspace_root(&self) -> Option<&Path> {
        self.workspace_root.as_deref()
    }

    pub fn mode(&self) -> &PermissionMode {
        &self.mode
    }

    pub fn set_mode(&mut self, mode: PermissionMode) {
        self.mode = mode;
    }

    pub fn rules(&self) -> &[PermissionRule] {
        &self.rules
    }

    /// True when an explicit rule matches the request, as opposed to the
    /// mode-based fallback. Hosts that layer extra restrictions (plan mode)
    /// use this to keep explicit rules authoritative without re-applying their
    /// mode fallback.
    pub fn has_matching_rule(&self, request: &PermissionRequest) -> bool {
        self.rules
            .iter()
            .any(|rule| rule.matches_in_workspace(request, self.workspace_root.as_deref()))
    }
}

fn fallback_for(
    mode: &PermissionMode,
    request: &PermissionRequest,
    workspace_root: Option<&Path>,
    readonly_shell: Option<&ReadOnlyShellPolicy>,
) -> PermissionDecision {
    let mode_name = mode.as_str();
    if mode_name == PermissionMode::BYPASS {
        return PermissionDecision::allow();
    }
    if let Some(reason) = dangerous_command_reason_for_with_workdir(
        &request.arguments,
        request.annotations.shell_command_arg.as_deref(),
        request.annotations.workdir_arg.as_deref(),
        workspace_root,
    ) {
        return PermissionDecision::ask_user_once(format!("dangerous command: {reason}"));
    }
    if request.is_read_only || request.annotations.read_only_hint {
        return PermissionDecision::allow();
    }
    let is_readonly_shell = readonly_shell
        .is_some_and(|classifier| classifier.is_request_read_only(request, workspace_root));
    if mode_name == PermissionMode::DONT_ASK {
        return PermissionDecision::deny(format!(
            "tool `{}` requires approval (dont-ask mode)",
            request.tool_name
        ));
    }
    if is_readonly_shell
        && matches!(
            mode_name,
            PermissionMode::DEFAULT | PermissionMode::ACCEPT_EDITS | PermissionMode::GUARDED
        )
    {
        return PermissionDecision::allow();
    }
    if mode_name == PermissionMode::GUARDED {
        return PermissionDecision::allow();
    }
    if mode_name == PermissionMode::ACCEPT_EDITS && request.annotations.file_edit_hint {
        return PermissionDecision::allow();
    }
    PermissionDecision::ask(format!("tool `{}` requires approval", request.tool_name))
}

fn apply_mode(
    mode: &PermissionMode,
    decision: PermissionDecision,
    widen_ask: bool,
) -> PermissionDecision {
    match decision {
        PermissionDecision::Ask {
            reason,
            approval_mode,
            execution_scope,
            execution_scope_label,
        } => match mode.as_str() {
            PermissionMode::BYPASS if widen_ask => PermissionDecision::allow(),
            PermissionMode::DONT_ASK => PermissionDecision::deny(reason),
            _ => PermissionDecision::Ask {
                reason,
                approval_mode,
                execution_scope,
                execution_scope_label,
            },
        },
        other => other,
    }
}

fn pick_higher<'a>(slot: &mut Option<&'a PermissionRule>, candidate: &'a PermissionRule) {
    match slot {
        None => *slot = Some(candidate),
        Some(current) if candidate.source > current.source => *slot = Some(candidate),
        Some(_) => {}
    }
}

fn request_path_arg(request: &PermissionRequest) -> Option<&str> {
    let path_key = request.annotations.path_arg.as_deref().unwrap_or("path");
    request
        .arguments
        .get(path_key)
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
}

fn escalate_to_ask(
    decision: PermissionDecision,
    reason: String,
    approval_mode: ApprovalMode,
) -> PermissionDecision {
    match decision {
        PermissionDecision::Allow => PermissionDecision::ask_with_mode(reason, approval_mode),
        PermissionDecision::Ask {
            reason: existing_reason,
            approval_mode: existing_mode,
            execution_scope,
            execution_scope_label,
        } if approval_mode == ApprovalMode::UserOnce && existing_mode != ApprovalMode::UserOnce => {
            PermissionDecision::Ask {
                reason: existing_reason,
                approval_mode: ApprovalMode::UserOnce,
                execution_scope,
                execution_scope_label,
            }
        }
        other => other,
    }
}

/// Evaluate a rule list and mode fallback using strict precedence:
/// `Deny > (protected/symlink/outside-workspace/dangerous) > Ask > Allow > mode fallback`.
///
/// `widen_ask` is true for live engine evaluation (bypass turns an explicit
/// `Ask` into `Allow`) and false for snapshots used as parent policies, where
/// an ask must never widen.
pub(crate) fn evaluate_policy(
    mode: &PermissionMode,
    rules: &[PermissionRule],
    request: &PermissionRequest,
    widen_ask: bool,
    workspace_root: Option<&Path>,
    protected_paths: &[String],
    readonly_shell: Option<&ReadOnlyShellPolicy>,
) -> PermissionDecision {
    let mut best_deny: Option<&PermissionRule> = None;
    let mut best_ask: Option<&PermissionRule> = None;
    let mut best_allow: Option<&PermissionRule> = None;
    let mut compound_allow_candidates: Vec<&PermissionRule> = Vec::new();
    let extra_safe_env = readonly_shell
        .map(|classifier| classifier.extra_safe_env_vars.as_slice())
        .unwrap_or(&[]);
    let command = annotated_command(
        &request.arguments,
        request.annotations.shell_command_arg.as_deref(),
    );
    let is_compound = command.is_some_and(has_compound_syntax);

    for rule in rules {
        match &rule.decision {
            PermissionDecision::Deny { .. }
            | PermissionDecision::UserRejected { .. }
            | PermissionDecision::TimedOut { .. } => {
                if rule.matches_in_workspace_with_env(request, workspace_root, extra_safe_env) {
                    pick_higher(&mut best_deny, rule);
                }
            }
            PermissionDecision::Ask { .. } => {
                if rule.matches_in_workspace_with_env(request, workspace_root, extra_safe_env) {
                    pick_higher(&mut best_ask, rule);
                }
            }
            PermissionDecision::Allow => {
                if rule.matches_in_workspace_with_env(request, workspace_root, extra_safe_env) {
                    pick_higher(&mut best_allow, rule);
                } else if is_compound
                    && rule.command.is_some()
                    && rule.matches_non_command(request, workspace_root, true)
                {
                    compound_allow_candidates.push(rule);
                }
            }
        }
    }

    // Any matching Deny wins unconditionally, even in guarded and bypass modes.
    if let Some(deny) = best_deny {
        return deny.decision.clone();
    }

    // Compound commands may be allowed only if every subcommand matches at
    // least one applicable Allow rule (or is proven read-only when the opt-in
    // classifier is enabled for this mode and workdir does not escape the
    // workspace root, preventing read-only segments from piggybacking on an
    // unrelated outside-workspace workdir-scoped Allow rule).
    let workdir_outside_workspace = workspace_root.is_some_and(|ws| {
        annotated_workdir(
            &request.arguments,
            request.annotations.workdir_arg.as_deref(),
        )
        .is_some_and(|wd| is_outside_workspace(wd, ws))
    });
    let readonly_for_compound = readonly_shell.filter(|_| {
        !workdir_outside_workspace
            && matches!(
                mode.as_str(),
                PermissionMode::DEFAULT | PermissionMode::ACCEPT_EDITS | PermissionMode::GUARDED
            )
    });
    let mut compound_allow_match: Option<CompoundAllowMatch> = None;
    if best_allow.is_none()
        && let Some(cmd) = command
        && is_compound
        && !compound_allow_candidates.is_empty()
    {
        let patterns: Vec<&str> = compound_allow_candidates
            .iter()
            .filter_map(|r| r.command.as_deref())
            .collect();
        if let Some(matched) = match_compound_subcommands_or_readonly(
            cmd,
            &patterns,
            readonly_for_compound,
            workspace_root,
            extra_safe_env,
        ) {
            best_allow = matched.highest_source_rule(&compound_allow_candidates);
            compound_allow_match = Some(matched);
        }
    }

    let matched_rule = best_ask.or(best_allow);
    let decision = matched_rule
        .map(|rule| rule.decision.clone())
        .unwrap_or_else(|| fallback_for(mode, request, workspace_root, readonly_shell));

    let is_bypass = mode.as_str() == PermissionMode::BYPASS;
    let is_guarded = mode.as_str() == PermissionMode::GUARDED;
    let is_mutating = !request.is_read_only && !request.annotations.read_only_hint;
    let matched_managed_allow = best_ask.is_none()
        && if let Some(ref compound_match) = compound_allow_match {
            compound_match.all_non_readonly_matched_by(&compound_allow_candidates, |rule| {
                rule.source == RuleSource::Managed
            })
        } else {
            best_allow.is_some_and(|rule| rule.source == RuleSource::Managed)
        };
    let has_explicit_workdir_scope = if let Some(ask) = best_ask {
        ask.workdir.is_some()
    } else if let Some(ref compound_match) = compound_allow_match {
        compound_match
            .all_non_readonly_matched_by(&compound_allow_candidates, |rule| rule.workdir.is_some())
    } else {
        best_allow.is_some_and(|rule| rule.workdir.is_some())
    };
    let boundary_mode = if is_guarded {
        ApprovalMode::UserOnce
    } else {
        ApprovalMode::Standard
    };

    // A broad allow rule must not wave through a dangerous command: the
    // heuristic escalates to UserOnce Ask unless a rule explicitly denies.
    // Bypass mode deliberately skips the heuristic.
    let decision = if !is_bypass
        && let Some(reason) = dangerous_command_reason_for_with_workdir(
            &request.arguments,
            request.annotations.shell_command_arg.as_deref(),
            request.annotations.workdir_arg.as_deref(),
            workspace_root,
        ) {
        escalate_to_ask(
            decision,
            format!("dangerous command: {reason}"),
            ApprovalMode::UserOnce,
        )
    } else {
        decision
    };

    // Protected authority-bearing paths and mutating calls targeting symlinks
    // escalate to Ask (UserOnce in guarded mode) unless a Managed allow rule
    // or bypass applies.
    let decision = if !is_bypass
        && is_mutating
        && let Some(raw_path) = request_path_arg(request)
    {
        if !matched_managed_allow && is_protected_path(raw_path, workspace_root, protected_paths) {
            escalate_to_ask(
                decision,
                format!("protected path `{raw_path}` requires approval"),
                boundary_mode,
            )
        } else if is_target_symlink(raw_path, workspace_root) {
            escalate_to_ask(
                decision,
                format!("target path `{raw_path}` is a symlink"),
                boundary_mode,
            )
        } else {
            decision
        }
    } else {
        decision
    };

    // In non-bypass modes, a path escaping `workspace_root` escalates Allow
    // to Ask (UserOnce in guarded mode).
    let decision = if !is_bypass
        && let Some(ws_root) = workspace_root
        && let Some(raw_path) = request_path_arg(request)
        && is_outside_workspace(raw_path, ws_root)
    {
        escalate_to_ask(
            decision,
            format!("path `{raw_path}` is outside workspace root"),
            boundary_mode,
        )
    } else {
        decision
    };

    // In non-bypass modes, a workdir outside `workspace_root` escalates to Ask
    // (UserOnce in guarded mode) unless the matching rule explicitly scoped
    // `workdir`.
    let decision = if !is_bypass
        && let Some(ws_root) = workspace_root
        && let Some(raw_workdir) = annotated_workdir(
            &request.arguments,
            request.annotations.workdir_arg.as_deref(),
        )
        && is_outside_workspace(raw_workdir, ws_root)
        && (is_guarded || !has_explicit_workdir_scope)
    {
        escalate_to_ask(
            decision,
            format!("working directory `{raw_workdir}` is outside workspace root"),
            boundary_mode,
        )
    } else {
        decision
    };

    apply_mode(mode, decision, widen_ask)
}

impl PermissionPolicy for PolicyEngine {
    fn evaluate(&self, request: &PermissionRequest) -> PermissionDecision {
        evaluate_policy(
            &self.mode,
            &self.rules,
            request,
            true,
            self.workspace_root.as_deref(),
            &self.protected_paths,
            self.readonly_shell.as_ref(),
        )
    }
}
