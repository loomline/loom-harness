use std::path::{Path, PathBuf};

use loom_core::{PermissionDecision, PermissionMode, PermissionPolicy, PermissionRequest};
use serde::{Deserialize, Serialize};

use crate::danger::{
    annotated_command, annotated_workdir, dangerous_command_reason_for_with_workdir,
};
use crate::glob::{GlobMode, glob_match};

/// Explicit policy rule. Rules are evaluated in order before mode-based
/// fallback so hosts can carve out exceptions (for example allow a known-safe
/// shell command without prompting).
///
/// A rule matches a request when `tool` is `"*"` or equals the request's tool
/// name and *every* specified matcher (`argument_contains`, `command`, `path`,
/// `workdir`) also matches; unspecified matchers do not constrain the rule.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PermissionRule {
    pub tool: String,
    /// Substring match against the JSON-serialized request arguments. Kept for
    /// backward compatibility with rules written before typed matchers existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub argument_contains: Option<String>,
    /// Glob over the shell command argument: the key named by
    /// `annotations.shell_command_arg` when present, else `command`. `*`
    /// matches any sequence including `/` because commands are free-form text,
    /// and `?` matches one character. A request without a string argument at
    /// that key never matches a rule that specifies this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    /// Glob over the `path` argument of a file tool, after stripping a leading
    /// `./` from both the pattern and the request path. `*` and `?` stay within
    /// one path segment (never crossing `/`); `**` matches across segments, and
    /// `**/` may match zero segments, so `src/**` covers `src/a.rs` and
    /// `**/*.lock` covers `Cargo.lock`. A request without a string `path`
    /// argument never matches a rule that specifies this field.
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
            tool: tool.into(),
            argument_contains: None,
            command: None,
            path: None,
            workdir: None,
            decision,
        }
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
        if self.tool != "*" && self.tool != request.tool_name {
            return false;
        }
        if let Some(pattern) = &self.argument_contains {
            let serialized = serde_json::to_string(&request.arguments).unwrap_or_default();
            if !serialized.contains(pattern.as_str()) {
                return false;
            }
        }
        if let Some(pattern) = &self.command {
            let Some(command) = annotated_command(
                &request.arguments,
                request.annotations.shell_command_arg.as_deref(),
            ) else {
                return false;
            };
            if !glob_match(pattern, command, GlobMode::Command) {
                return false;
            }
        }
        if let Some(pattern) = &self.path {
            let path_key = request.annotations.path_arg.as_deref().unwrap_or("path");
            let Some(path) = request.arguments.get(path_key).and_then(|v| v.as_str()) else {
                return false;
            };
            let path = normalize_path(path);
            let pattern = normalize_path(strip_leading_escaped_dot_slash(pattern));
            if !glob_match(&pattern, &path, GlobMode::Path) {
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
            let normalized_workdir = normalize_workdir_path(workdir, workspace_root);
            let stripped_pattern = strip_leading_escaped_dot_slash(pattern);
            let normalized_pattern = normalize_workdir_pattern(stripped_pattern, workspace_root);
            if !glob_match(&normalized_pattern, &normalized_workdir, GlobMode::Path) {
                return false;
            }
        }
        true
    }
}

fn is_absolute_normalized_path(raw: &str) -> bool {
    raw.starts_with('/')
        || (raw.len() >= 2 && raw.as_bytes()[0].is_ascii_alphabetic() && raw.as_bytes()[1] == b':')
}

/// Normalize a working directory path lexically, resolving relative paths
/// against `workspace_root` when supplied.
fn normalize_workdir_path(raw: &str, workspace_root: Option<&Path>) -> String {
    let raw = raw.replace('\\', "/");
    let raw = raw.as_str();
    if let Some(root) = workspace_root
        && !is_absolute_normalized_path(raw)
    {
        let root_str = root.to_string_lossy().replace('\\', "/");
        let joined = format!("{}/{}", root_str.trim_end_matches('/'), raw);
        return normalize_path(&joined);
    }
    normalize_path(raw)
}

/// Normalize a `PermissionRule.workdir` glob pattern without rooting
/// unanchored wildcards (such as `*` or `**/*`) under `workspace_root`.
fn normalize_workdir_pattern(raw: &str, workspace_root: Option<&Path>) -> String {
    let normalized = raw.replace('\\', "/");
    if normalized == "*" || normalized == "**" || normalized.starts_with("**/") {
        return normalized;
    }
    normalize_workdir_path(&normalized, workspace_root)
}

/// True when `raw_workdir` resolves outside `workspace_root` lexically or
/// (when both paths exist on disk) canonically.
fn is_outside_workspace(raw_workdir: &str, workspace_root: &Path) -> bool {
    let raw_normalized = raw_workdir.replace('\\', "/");
    let ws_str = workspace_root.to_string_lossy().replace('\\', "/");
    let lexical_ws = normalize_path(&ws_str);
    let lexical_target = normalize_workdir_path(&raw_normalized, Some(workspace_root));
    if !lexical_within(&lexical_target, &lexical_ws) {
        return true;
    }
    let target_path = Path::new(raw_workdir);
    let joined = if target_path.is_absolute() {
        target_path.to_path_buf()
    } else {
        workspace_root.join(target_path)
    };
    if let (Ok(canon_ws), Ok(canon_target)) = (
        std::fs::canonicalize(workspace_root),
        std::fs::canonicalize(&joined),
    ) && !canon_target.starts_with(&canon_ws)
    {
        return true;
    }
    false
}

fn lexical_within(target: &str, root: &str) -> bool {
    if target == root {
        return true;
    }
    if root == "/" {
        return target.starts_with('/');
    }
    target
        .strip_prefix(root)
        .is_some_and(|rest| rest.starts_with('/'))
}

/// Lexically normalize a path before glob matching so duplicate separators,
/// `.` segments, and `..` segments cannot dodge deny rules or escape allow
/// globs (`src/../secrets/key` normalizes to `secrets/key`).
fn normalize_path(path: &str) -> String {
    let absolute = path.starts_with('/');
    let mut segments: Vec<&str> = Vec::new();
    for segment in path.split('/') {
        match segment {
            "" | "." => {}
            ".." => match segments.last() {
                Some(last) if *last != ".." => {
                    segments.pop();
                }
                _ if absolute => {}
                _ => segments.push(".."),
            },
            other => segments.push(other),
        }
    }
    if absolute {
        format!("/{}", segments.join("/"))
    } else if segments.is_empty() {
        ".".to_string()
    } else {
        segments.join("/")
    }
}

/// Hand-written glob patterns may escape the literal dot as `\./`; normalize it
/// the same way as an unescaped leading `./` so the rule still round-trips.
fn strip_leading_escaped_dot_slash(pattern: &str) -> &str {
    pattern.strip_prefix("\\./").unwrap_or(pattern)
}

#[derive(Debug, Clone)]
pub struct PolicyEngine {
    mode: PermissionMode,
    rules: Vec<PermissionRule>,
    workspace_root: Option<PathBuf>,
}

impl PolicyEngine {
    pub fn new(mode: PermissionMode) -> Self {
        Self {
            mode,
            rules: Vec::new(),
            workspace_root: None,
        }
    }

    pub fn with_rules(mode: PermissionMode, rules: Vec<PermissionRule>) -> Self {
        Self {
            mode,
            rules,
            workspace_root: None,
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

    /// True when an explicit ordered rule matches the request, as opposed to
    /// the mode-based fallback. Hosts that layer extra restrictions (plan mode)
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
        return PermissionDecision::ask(format!("dangerous command: {reason}"));
    }
    if request.is_read_only || request.annotations.read_only_hint {
        return PermissionDecision::allow();
    }
    let ask_reason = format!("tool `{}` requires approval", request.tool_name);
    if mode_name == PermissionMode::DONT_ASK {
        return PermissionDecision::deny(format!(
            "tool `{}` requires approval (dont-ask mode)",
            request.tool_name
        ));
    }
    if mode_name == PermissionMode::ACCEPT_EDITS && request.annotations.file_edit_hint {
        return PermissionDecision::allow();
    }
    PermissionDecision::ask(ask_reason)
}

fn apply_mode(
    mode: &PermissionMode,
    decision: PermissionDecision,
    widen_ask: bool,
) -> PermissionDecision {
    match decision {
        PermissionDecision::Ask { reason } => match mode.as_str() {
            PermissionMode::BYPASS if widen_ask => PermissionDecision::allow(),
            PermissionMode::DONT_ASK => PermissionDecision::deny(reason),
            _ => PermissionDecision::ask(reason),
        },
        other => other,
    }
}

/// Evaluate a rule list and mode fallback. `widen_ask` is true for live engine
/// evaluation (bypass turns an explicit `Ask` into `Allow`) and false for
/// snapshots used as parent policies, where an ask must never widen.
pub(crate) fn evaluate_policy(
    mode: &PermissionMode,
    rules: &[PermissionRule],
    request: &PermissionRequest,
    widen_ask: bool,
    workspace_root: Option<&Path>,
) -> PermissionDecision {
    let matched_rule = rules
        .iter()
        .find(|rule| rule.matches_in_workspace(request, workspace_root));
    let decision = matched_rule
        .map(|rule| rule.decision.clone())
        .unwrap_or_else(|| fallback_for(mode, request, workspace_root));
    // A broad allow rule must not wave through a dangerous command: the
    // heuristic escalates any remaining Allow/Ask unless a rule explicitly
    // denies. Bypass mode deliberately skips the heuristic.
    let decision = if mode.as_str() != PermissionMode::BYPASS
        && let Some(reason) = dangerous_command_reason_for_with_workdir(
            &request.arguments,
            request.annotations.shell_command_arg.as_deref(),
            request.annotations.workdir_arg.as_deref(),
            workspace_root,
        ) {
        match decision {
            PermissionDecision::Allow => {
                PermissionDecision::ask(format!("dangerous command: {reason}"))
            }
            other => other,
        }
    } else {
        decision
    };
    // In non-bypass modes, a workdir outside `workspace_root` escalates an
    // Allow to Ask unless the matching allow rule explicitly scoped `workdir`.
    let decision = if mode.as_str() != PermissionMode::BYPASS
        && let Some(ws_root) = workspace_root
        && let Some(raw_workdir) = annotated_workdir(
            &request.arguments,
            request.annotations.workdir_arg.as_deref(),
        )
        && is_outside_workspace(raw_workdir, ws_root)
        && matched_rule.is_none_or(|rule| rule.workdir.is_none())
    {
        match decision {
            PermissionDecision::Allow => PermissionDecision::ask(format!(
                "working directory `{raw_workdir}` is outside workspace root"
            )),
            other => other,
        }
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
        )
    }
}
