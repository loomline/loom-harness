use std::path::Path;

use loom_core::{PermissionDecision, PermissionPolicy, PermissionRequest};

use crate::command_rules::{
    MAX_PREFIX_SEGMENTS, MAX_SUGGESTED_SUBRULES, SUBCOMMAND_CLIS, command_basename,
    has_compound_syntax, is_banned_launcher, is_banned_prefix_root, split_compound_commands,
    strip_safe_env_then_wrappers,
};
use crate::danger::{annotated_command, annotated_workdir};
use crate::engine::{PermissionRule, PolicyEngine, RuleSource};
use crate::glob::escape_glob;
use crate::path_match::{
    is_outside_workspace, is_protected_path, is_target_symlink, normalize_workdir_path,
    resolve_request_paths,
};
use crate::readonly_shell::has_forbidden_control_chars;

/// Specific reason why [`suggest_scoped_rules_checked`] or
/// [`suggest_prefix_rules_checked`] refused to emit a persistent "always allow"
/// rule for a permission request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScopedRuleRejectReason {
    UnannotatedTool,
    MissingCommand,
    UnparseableCommand(&'static str),
    EmptyCommand,
    TooManySubcommands { count: usize, max: usize },
    EmptySegment,
    BannedLauncher(String),
    ControlChars,
    UnsafeEnvVar(String),
    RedirectOrExpansion,
    FlagFirstSubcommand(String),
    AlreadyAllowed,
    SimulationFailed,
    MissingPath,
    ProtectedPath,
    SymlinkTarget,
    OutsideWorkspace,
}

impl std::fmt::Display for ScopedRuleRejectReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnannotatedTool => write!(f, "tool declares no command or path annotation"),
            Self::MissingCommand => write!(f, "missing shell command argument"),
            Self::UnparseableCommand(detail) => {
                write!(f, "command cannot be safely scoped: {detail}")
            }
            Self::EmptyCommand => write!(f, "shell command is empty"),
            Self::TooManySubcommands { count, max } => {
                write!(f, "command has {count} subcommands (max {max})")
            }
            Self::EmptySegment => write!(f, "command contains an empty segment"),
            Self::BannedLauncher(prefix) => {
                write!(
                    f,
                    "command uses banned launcher or interpreter prefix `{prefix}`"
                )
            }
            Self::ControlChars => {
                write!(f, "command contains newlines or control characters")
            }
            Self::UnsafeEnvVar(name) => {
                write!(
                    f,
                    "command sets non-diagnostic environment variable `{name}`"
                )
            }
            Self::RedirectOrExpansion => {
                write!(
                    f,
                    "command uses redirection or shell expansion; prefix rule refused"
                )
            }
            Self::FlagFirstSubcommand(cli) => {
                write!(
                    f,
                    "subcommand CLI `{cli}` starts with a flag before its subcommand"
                )
            }
            Self::AlreadyAllowed => {
                write!(f, "command is already allowed by existing policy")
            }
            Self::SimulationFailed => {
                write!(f, "candidate rule did not satisfy active policy simulation")
            }
            Self::MissingPath => write!(f, "missing path argument"),
            Self::ProtectedPath => write!(f, "path targets a protected location"),
            Self::SymlinkTarget => write!(f, "mutating path targets a symlink"),
            Self::OutsideWorkspace => write!(f, "path escapes the workspace"),
        }
    }
}

/// Result of deriving reusable approval rules with human-readable previews.
#[derive(Debug, Clone, PartialEq)]
pub struct PrefixSuggestion {
    pub rules: Vec<PermissionRule>,
    pub labels: Vec<String>,
    pub is_prefix: bool,
}

fn has_unquoted_redirect_or_expansion(command: &str) -> bool {
    let mut quote: Option<char> = None;
    let mut chars = command.chars().peekable();
    while let Some(ch) = chars.next() {
        match quote {
            Some('\'') => {
                if ch == '\'' {
                    quote = None;
                }
            }
            Some('"') => match ch {
                '"' => quote = None,
                '\\' => {
                    chars.next();
                }
                '$' | '`' => return true,
                _ => {}
            },
            None => match ch {
                '\'' | '"' => quote = Some(ch),
                '\\' => {
                    chars.next();
                }
                '$' | '`' | '>' | '<' | '{' | '}' => return true,
                _ => {}
            },
            _ => {}
        }
    }
    false
}

fn segment_prefix_depth(tokens: &[String]) -> Result<usize, ScopedRuleRejectReason> {
    let first = command_basename(&tokens[0]).to_ascii_lowercase();
    if !SUBCOMMAND_CLIS.contains(&first.as_str()) {
        return Ok(1);
    }
    let Some(second) = tokens.get(1) else {
        return Err(ScopedRuleRejectReason::FlagFirstSubcommand(first));
    };
    if second.starts_with('-') {
        return Err(ScopedRuleRejectReason::FlagFirstSubcommand(first));
    }
    let second_lc = second.to_ascii_lowercase();
    let needs_three = matches!(
        (first.as_str(), second_lc.as_str()),
        ("npm" | "pnpm" | "yarn" | "bun", "run")
            | ("docker", "compose")
            | ("git", "worktree" | "stash" | "submodule")
    );
    if needs_three
        && let Some(third) = tokens.get(2)
        && !third.starts_with('-')
    {
        return Ok(3);
    }
    Ok(2)
}

fn segment_request(request: &PermissionRequest, command_text: String) -> PermissionRequest {
    let mut seg_req = request.clone();
    let cmd_key = request
        .annotations
        .shell_command_arg
        .as_deref()
        .unwrap_or("command");
    if let Some(obj) = seg_req.arguments.as_object_mut() {
        obj.insert(cmd_key.to_string(), serde_json::Value::String(command_text));
    }
    seg_req
}

/// Exact-policy simulation: clones `engine`, inserts `candidates`, and verifies
/// that `request` (and every segment of a compound command) evaluates to
/// [`PermissionDecision::Allow`].
pub fn simulate_allow_rules(
    engine: &PolicyEngine,
    candidates: &[PermissionRule],
    request: &PermissionRequest,
) -> bool {
    let mut sim = engine.clone();
    for rule in candidates {
        sim = sim.with_rule(rule.clone());
    }
    if !matches!(sim.evaluate(request), PermissionDecision::Allow) {
        return false;
    }
    if let Some(cmd_key) = request.annotations.shell_command_arg.as_deref()
        && let Some(command) = annotated_command(&request.arguments, Some(cmd_key))
        && has_compound_syntax(command)
    {
        let Ok(segments) = split_compound_commands(command) else {
            return false;
        };
        for seg in &segments {
            let seg_req = segment_request(request, seg.join(" "));
            if !matches!(sim.evaluate(&seg_req), PermissionDecision::Allow) {
                return false;
            }
        }
    }
    true
}

/// Derive subcommand-aware trailing-`*` prefix rules for a prompting shell
/// command, skipping segments that are already read-only or already allowed by
/// `engine`, guarding against control-char spoofing, and verifying via
/// exact-policy simulation.
pub fn suggest_prefix_rules_checked(
    request: &PermissionRequest,
    engine: &PolicyEngine,
    extra_banned_roots: &[String],
) -> Result<PrefixSuggestion, ScopedRuleRejectReason> {
    if request.annotations.shell_command_arg.is_none() {
        let rules = suggest_scoped_rules_checked(
            request,
            engine.workspace_root(),
            engine.protected_paths(),
        )?;
        let labels = rules
            .iter()
            .filter_map(|r| r.path.as_ref().map(|p| format!("Path: {p}")))
            .collect();
        if !simulate_allow_rules(engine, &rules, request) {
            return Err(ScopedRuleRejectReason::SimulationFailed);
        }
        return Ok(PrefixSuggestion {
            rules,
            labels,
            is_prefix: false,
        });
    }
    let Some(command) = annotated_command(
        &request.arguments,
        request.annotations.shell_command_arg.as_deref(),
    ) else {
        return Err(ScopedRuleRejectReason::MissingCommand);
    };
    if has_forbidden_control_chars(command) {
        return Err(ScopedRuleRejectReason::ControlChars);
    }
    if has_unquoted_redirect_or_expansion(command) {
        return Err(ScopedRuleRejectReason::RedirectOrExpansion);
    }
    let segments =
        split_compound_commands(command).map_err(ScopedRuleRejectReason::UnparseableCommand)?;
    if segments.is_empty() {
        return Err(ScopedRuleRejectReason::EmptyCommand);
    }
    if segments.len() > MAX_PREFIX_SEGMENTS {
        return Err(ScopedRuleRejectReason::TooManySubcommands {
            count: segments.len(),
            max: MAX_PREFIX_SEGMENTS,
        });
    }
    let extra_safe_env = engine
        .readonly_shell_classifier()
        .map(|c| c.extra_safe_env_vars.as_slice())
        .unwrap_or(&[]);
    let workdir_pattern = annotated_workdir(
        &request.arguments,
        request.annotations.workdir_arg.as_deref(),
    )
    .map(|wd| escape_glob(&normalize_workdir_path(wd, engine.workspace_root())));

    let mut rules: Vec<PermissionRule> = Vec::new();
    let mut labels: Vec<String> = Vec::new();
    for seg in &segments {
        let seg_raw = seg.join(" ");
        let seg_req = segment_request(request, seg_raw);
        if engine
            .readonly_shell_classifier()
            .is_some_and(|c| c.is_request_read_only(&seg_req, engine.workspace_root()))
        {
            continue;
        }
        if matches!(engine.evaluate(&seg_req), PermissionDecision::Allow) {
            continue;
        }
        let stripped = strip_safe_env_then_wrappers(seg, extra_safe_env)
            .map_err(ScopedRuleRejectReason::UnsafeEnvVar)?;
        let Some(first) = stripped.first() else {
            return Err(ScopedRuleRejectReason::EmptySegment);
        };
        if is_banned_prefix_root(first, extra_banned_roots) {
            return Err(ScopedRuleRejectReason::BannedLauncher(first.clone()));
        }
        let depth = segment_prefix_depth(stripped)?;
        let prefix_tokens = &stripped[..depth.min(stripped.len())];
        let pattern = format!(
            "{} *",
            prefix_tokens
                .iter()
                .map(|tok| escape_glob(tok))
                .collect::<Vec<_>>()
                .join(" ")
        );
        if has_forbidden_control_chars(&pattern) {
            return Err(ScopedRuleRejectReason::ControlChars);
        }
        let mut rule = PermissionRule::new(&request.tool_name, PermissionDecision::allow())
            .with_command(pattern.clone())
            .with_source(RuleSource::Grant);
        if let Some(wd) = &workdir_pattern {
            rule = rule.with_workdir(wd.clone());
        }
        if !rules.contains(&rule) {
            labels.push(format!("Command prefix: {pattern}"));
            rules.push(rule);
        }
    }
    if rules.is_empty() {
        return Err(ScopedRuleRejectReason::AlreadyAllowed);
    }
    if !simulate_allow_rules(engine, &rules, request) {
        return Err(ScopedRuleRejectReason::SimulationFailed);
    }
    Ok(PrefixSuggestion {
        rules,
        labels,
        is_prefix: true,
    })
}

/// Like [`suggest_prefix_rules_checked`], falling back to exact command rules
/// when prefixing is refused for banned roots, flag-first subcommands,
/// redirects/expansions, or excess segments. Control-char spoofing and failed
/// policy simulations remain hard rejections.
pub fn suggest_prefix_rules_or_exact(
    request: &PermissionRequest,
    engine: &PolicyEngine,
    extra_banned_roots: &[String],
) -> Result<PrefixSuggestion, ScopedRuleRejectReason> {
    match suggest_prefix_rules_checked(request, engine, extra_banned_roots) {
        Ok(suggestion) => Ok(suggestion),
        Err(
            ScopedRuleRejectReason::BannedLauncher(_)
            | ScopedRuleRejectReason::FlagFirstSubcommand(_)
            | ScopedRuleRejectReason::RedirectOrExpansion
            | ScopedRuleRejectReason::TooManySubcommands { .. },
        ) => {
            if let Some(command) = annotated_command(
                &request.arguments,
                request.annotations.shell_command_arg.as_deref(),
            ) && has_forbidden_control_chars(command)
            {
                return Err(ScopedRuleRejectReason::ControlChars);
            }
            let exact = suggest_scoped_rules_checked(
                request,
                engine.workspace_root(),
                engine.protected_paths(),
            )?;
            if !simulate_allow_rules(engine, &exact, request) {
                return Err(ScopedRuleRejectReason::SimulationFailed);
            }
            let labels = exact
                .iter()
                .filter_map(|r| r.command.as_ref().map(|c| format!("Exact command: {c}")))
                .collect();
            Ok(PrefixSuggestion {
                rules: exact,
                labels,
                is_prefix: false,
            })
        }
        Err(err) => Err(err),
    }
}

/// Derive precise, scoped `Allow` rules suitable for an "always allow" prompt
/// suggestion, returning a specific [`ScopedRuleRejectReason`] when no safe
/// scoped rule can be derived.
pub fn suggest_scoped_rules_checked(
    request: &PermissionRequest,
    workspace_root: Option<&Path>,
    protected_paths: &[String],
) -> Result<Vec<PermissionRule>, ScopedRuleRejectReason> {
    if request.annotations.shell_command_arg.is_some() {
        return suggest_command_rules(request, workspace_root);
    }
    let path_key = request.annotations.path_arg.as_deref().unwrap_or("path");
    let has_path = request.annotations.path_arg.is_some()
        || request
            .arguments
            .get(path_key)
            .is_some_and(|v| v.is_string());
    if has_path {
        return suggest_path_rule(request, path_key, workspace_root, protected_paths);
    }
    Err(ScopedRuleRejectReason::UnannotatedTool)
}

/// Derive precise, scoped `Allow` rules suitable for an "always allow" prompt
/// suggestion, using default protected paths.
///
/// Never falls back to a tool-wide `Allow` rule: returns an empty `Vec` when
/// no precise scoped rule can be derived (unannotated tools, banned launcher
/// prefixes, unparseable commands, excessive subcommands, symlink targets,
/// protected paths, or workspace escapes).
pub fn suggest_scoped_rules(
    request: &PermissionRequest,
    workspace_root: Option<&Path>,
) -> Vec<PermissionRule> {
    suggest_scoped_rules_with_protected(request, workspace_root, &[])
}

/// Same as [`suggest_scoped_rules`], additionally rejecting host-supplied
/// protected path patterns.
pub fn suggest_scoped_rules_with_protected(
    request: &PermissionRequest,
    workspace_root: Option<&Path>,
    protected_paths: &[String],
) -> Vec<PermissionRule> {
    suggest_scoped_rules_checked(request, workspace_root, protected_paths).unwrap_or_default()
}

fn suggest_command_rules(
    request: &PermissionRequest,
    workspace_root: Option<&Path>,
) -> Result<Vec<PermissionRule>, ScopedRuleRejectReason> {
    let Some(command) = annotated_command(
        &request.arguments,
        request.annotations.shell_command_arg.as_deref(),
    ) else {
        return Err(ScopedRuleRejectReason::MissingCommand);
    };
    if has_forbidden_control_chars(command) {
        return Err(ScopedRuleRejectReason::ControlChars);
    }
    let segments =
        split_compound_commands(command).map_err(ScopedRuleRejectReason::UnparseableCommand)?;
    if segments.is_empty() {
        return Err(ScopedRuleRejectReason::EmptyCommand);
    }
    if segments.len() > MAX_SUGGESTED_SUBRULES {
        return Err(ScopedRuleRejectReason::TooManySubcommands {
            count: segments.len(),
            max: MAX_SUGGESTED_SUBRULES,
        });
    }
    let workdir_pattern = annotated_workdir(
        &request.arguments,
        request.annotations.workdir_arg.as_deref(),
    )
    .map(|wd| escape_glob(&normalize_workdir_path(wd, workspace_root)));

    let mut rules: Vec<PermissionRule> = Vec::with_capacity(segments.len());
    for seg in &segments {
        let stripped =
            strip_safe_env_then_wrappers(seg, &[]).map_err(ScopedRuleRejectReason::UnsafeEnvVar)?;
        let Some(first) = stripped.first() else {
            return Err(ScopedRuleRejectReason::EmptySegment);
        };
        if is_banned_launcher(first) {
            return Err(ScopedRuleRejectReason::BannedLauncher(first.clone()));
        }
        let pattern = stripped
            .iter()
            .map(|tok| escape_glob(tok))
            .collect::<Vec<_>>()
            .join(" ");
        let mut rule = PermissionRule::new(&request.tool_name, PermissionDecision::allow())
            .with_command(pattern)
            .with_source(RuleSource::Grant);
        if let Some(wd) = &workdir_pattern {
            rule = rule.with_workdir(wd.clone());
        }
        if !rules.contains(&rule) {
            rules.push(rule);
        }
    }
    Ok(rules)
}

fn suggest_path_rule(
    request: &PermissionRequest,
    path_key: &str,
    workspace_root: Option<&Path>,
    protected_paths: &[String],
) -> Result<Vec<PermissionRule>, ScopedRuleRejectReason> {
    let Some(raw_path) = request
        .arguments
        .get(path_key)
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
    else {
        return Err(ScopedRuleRejectReason::MissingPath);
    };
    if is_protected_path(raw_path, workspace_root, protected_paths) {
        return Err(ScopedRuleRejectReason::ProtectedPath);
    }
    let is_mutating = !request.is_read_only && !request.annotations.read_only_hint;
    if is_mutating && is_target_symlink(raw_path, workspace_root) {
        return Err(ScopedRuleRejectReason::SymlinkTarget);
    }
    if let Some(ws) = workspace_root
        && is_outside_workspace(raw_path, ws)
    {
        return Err(ScopedRuleRejectReason::OutsideWorkspace);
    }
    let (_, resolved) = resolve_request_paths(raw_path, workspace_root)
        .map_err(|_| ScopedRuleRejectReason::OutsideWorkspace)?;
    Ok(vec![
        PermissionRule::new(&request.tool_name, PermissionDecision::allow())
            .with_path(escape_glob(&resolved))
            .with_source(RuleSource::Grant),
    ])
}
