use std::path::Path;

use loom_core::{PermissionDecision, PermissionRequest};

use crate::danger::{annotated_command, annotated_workdir, basename};
use crate::engine::{PermissionRule, RuleSource};
use crate::glob::{GlobMode, escape_glob, glob_match};
use crate::path_match::{
    is_outside_workspace, is_protected_path, is_target_symlink, normalize_workdir_path,
    resolve_request_paths,
};

/// Maximum number of per-subcommand rules emitted by [`suggest_scoped_rules`].
pub const MAX_SUGGESTED_SUBRULES: usize = 8;

/// Shell launchers, interpreters, and privilege/dispatch wrappers that must
/// never be suggested as persistent "always allow" command prefixes.
pub const BANNED_LAUNCHER_PREFIXES: &[&str] = &[
    "sh",
    "bash",
    "zsh",
    "dash",
    "fish",
    "ksh",
    "ash",
    "cmd",
    "cmd.exe",
    "powershell",
    "pwsh",
    "python",
    "python3",
    "node",
    "ruby",
    "perl",
    "sudo",
    "env",
    "xargs",
    "find",
];

/// True when `command` contains compound shell separators, newlines,
/// subshells, brace groups, or command/process substitutions.
pub(crate) fn has_compound_syntax(command: &str) -> bool {
    let mut quote: Option<char> = None;
    let mut chars = command.chars().peekable();
    while let Some(ch) = chars.next() {
        match quote {
            Some('\'') => {
                if ch == '\'' {
                    quote = None;
                }
            }
            Some('"') => {
                if ch == '\\' {
                    chars.next();
                } else if ch == '"' {
                    quote = None;
                } else if ch == '`' || (ch == '$' && chars.peek() == Some(&'(')) {
                    return true;
                }
            }
            None => match ch {
                '\\' => {
                    chars.next();
                }
                '\'' | '"' => quote = Some(ch),
                ';' | '&' | '|' | '\n' | '\r' | '(' | ')' | '`' => return true,
                '$' if chars.peek() == Some(&'(') => return true,
                '<' | '>' if chars.peek() == Some(&'(') => return true,
                _ => {}
            },
            _ => {}
        }
    }
    quote.is_some()
}

/// Conservatively split a shell command into individual subcommands on `&&`,
/// `||`, `;`, `|`, `|&`, `&`, and newlines.
///
/// Fails closed (`Err`) on unclosed quotes, trailing backslashes, subshells,
/// command/process substitutions, or command-position brace groups.
pub fn split_compound_commands(command: &str) -> Result<Vec<Vec<String>>, &'static str> {
    let mut segments: Vec<Vec<String>> = Vec::new();
    let mut current: Vec<String> = Vec::new();
    let mut word = String::new();
    let mut has_word = false;
    let mut quote: Option<char> = None;
    let mut chars = command.chars().peekable();

    let flush_word = |current: &mut Vec<String>, word: &mut String, has_word: &mut bool| {
        if *has_word {
            current.push(std::mem::take(word));
            *has_word = false;
        }
    };
    let flush_segment = |segments: &mut Vec<Vec<String>>, current: &mut Vec<String>| {
        if !current.is_empty() {
            segments.push(std::mem::take(current));
        }
    };

    while let Some(ch) = chars.next() {
        match quote {
            Some('\'') => {
                if ch == '\'' {
                    quote = None;
                } else {
                    word.push(ch);
                }
            }
            Some('"') => match ch {
                '"' => quote = None,
                '\\' => {
                    let Some(escaped) = chars.next() else {
                        return Err("trailing backslash in double quotes");
                    };
                    word.push(escaped);
                }
                '`' => return Err("backtick command substitution inside double quotes"),
                '$' if chars.peek() == Some(&'(') => {
                    return Err("command substitution inside double quotes");
                }
                other => word.push(other),
            },
            None => match ch {
                '\'' | '"' => {
                    quote = Some(ch);
                    has_word = true;
                }
                '\\' => {
                    let Some(escaped) = chars.next() else {
                        return Err("trailing backslash");
                    };
                    word.push(escaped);
                    has_word = true;
                }
                '`' => return Err("backtick command substitution"),
                '$' if chars.peek() == Some(&'(') => return Err("command substitution"),
                '<' | '>' if chars.peek() == Some(&'(') => return Err("process substitution"),
                '(' | ')' => return Err("subshell grouping"),
                '{' | '}' if !has_word && current.is_empty() => return Err("brace grouping"),
                ';' | '\n' | '\r' => {
                    flush_word(&mut current, &mut word, &mut has_word);
                    flush_segment(&mut segments, &mut current);
                }
                '&' => {
                    flush_word(&mut current, &mut word, &mut has_word);
                    if chars.peek() == Some(&'&') {
                        chars.next();
                    }
                    flush_segment(&mut segments, &mut current);
                }
                '|' => {
                    flush_word(&mut current, &mut word, &mut has_word);
                    if matches!(chars.peek(), Some(&'|') | Some(&'&')) {
                        chars.next();
                    }
                    flush_segment(&mut segments, &mut current);
                }
                c if c.is_whitespace() => {
                    flush_word(&mut current, &mut word, &mut has_word);
                }
                other => {
                    word.push(other);
                    has_word = true;
                }
            },
            _ => {}
        }
    }
    if quote.is_some() {
        return Err("unclosed quote");
    }
    flush_word(&mut current, &mut word, &mut has_word);
    flush_segment(&mut segments, &mut current);
    if segments.is_empty() {
        return Err("empty command");
    }
    Ok(segments)
}

/// Strip known safe prefix wrappers (`timeout`, `time`, `nice`, `nohup`,
/// `stdbuf`, `command`, `builtin`) and their options. Dangerous wrappers such
/// as `sudo`, `env`, `xargs`, `eval`, `exec`, and `setsid` are NOT stripped.
pub(crate) fn strip_safe_wrappers(tokens: &[String]) -> &[String] {
    let mut index = 0;
    while index < tokens.len() {
        let name = command_basename(&tokens[index]).to_ascii_lowercase();
        match name.as_str() {
            "command" | "builtin" | "nohup" => {
                index = skip_flags(tokens, index + 1, &[]);
            }
            "nice" => {
                index = skip_flags(tokens, index + 1, &["-n", "--adjustment"]);
            }
            "time" => {
                index = skip_flags(tokens, index + 1, &["-o", "-f", "--output", "--format"]);
            }
            "stdbuf" => {
                index = skip_flags(
                    tokens,
                    index + 1,
                    &["-i", "-o", "-e", "--input", "--output", "--error"],
                );
            }
            "timeout" => {
                let mut next =
                    skip_flags(tokens, index + 1, &["-s", "--signal", "-k", "--kill-after"]);
                if next < tokens.len() {
                    next += 1;
                }
                index = next;
            }
            _ => return &tokens[index..],
        }
    }
    &[]
}

fn skip_flags(tokens: &[String], mut index: usize, with_value: &[&str]) -> usize {
    while index < tokens.len() && tokens[index].starts_with('-') {
        let flag = tokens[index].as_str();
        index += 1;
        if flag == "--" {
            break;
        }
        if with_value.contains(&flag) && index < tokens.len() {
            index += 1;
        }
    }
    index
}

fn command_basename(token: &str) -> &str {
    let after_slash = basename(token);
    after_slash.rsplit('\\').next().unwrap_or(after_slash)
}

/// True when `token` resolves to one of [`BANNED_LAUNCHER_PREFIXES`].
pub fn is_banned_launcher(token: &str) -> bool {
    let name = command_basename(token).to_ascii_lowercase();
    BANNED_LAUNCHER_PREFIXES.contains(&name.as_str())
}

/// Match a command glob rule for an `Allow` decision.
///
/// Compound commands require EVERY subcommand (after stripping safe wrappers)
/// to match `pattern`; unparseable commands, subshells, and substitutions
/// never match.
pub(crate) fn command_matches_for_allow(pattern: &str, command: &str) -> bool {
    if !has_compound_syntax(command) {
        if glob_match(pattern, command, GlobMode::Command) {
            return true;
        }
        if let Ok(segments) = split_compound_commands(command)
            && segments.len() == 1
        {
            let stripped = strip_safe_wrappers(&segments[0]);
            if !stripped.is_empty() {
                return glob_match(pattern, &stripped.join(" "), GlobMode::Command);
            }
        }
        return false;
    }
    let Ok(segments) = split_compound_commands(command) else {
        return false;
    };
    segments.iter().all(|seg| {
        let stripped = strip_safe_wrappers(seg);
        !stripped.is_empty() && glob_match(pattern, &stripped.join(" "), GlobMode::Command)
    })
}

/// Match a command glob rule for a restrictive (`Deny` or `Ask`) decision.
///
/// Matches if the full command string matches OR if ANY individual subcommand
/// (raw or wrapper-stripped) matches.
pub(crate) fn command_matches_for_restrict(pattern: &str, command: &str) -> bool {
    if glob_match(pattern, command, GlobMode::Command) {
        return true;
    }
    if let Ok(segments) = split_compound_commands(command) {
        return segments.iter().any(|seg| {
            let raw = seg.join(" ");
            if glob_match(pattern, &raw, GlobMode::Command) {
                return true;
            }
            let stripped = strip_safe_wrappers(seg);
            !stripped.is_empty() && glob_match(pattern, &stripped.join(" "), GlobMode::Command)
        });
    }
    false
}

/// Check whether every subcommand of a parseable compound command matches at
/// least one pattern in `allow_patterns`.
pub(crate) fn all_subcommands_match(command: &str, allow_patterns: &[&str]) -> bool {
    if allow_patterns.is_empty() {
        return false;
    }
    let Ok(segments) = split_compound_commands(command) else {
        return false;
    };
    segments.iter().all(|seg| {
        let stripped = strip_safe_wrappers(seg);
        if stripped.is_empty() {
            return false;
        }
        let text = stripped.join(" ");
        allow_patterns
            .iter()
            .any(|pattern| glob_match(pattern, &text, GlobMode::Command))
    })
}

/// Specific reason why [`suggest_scoped_rules_checked`] refused to emit a
/// persistent "always allow" rule for a permission request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScopedRuleRejectReason {
    UnannotatedTool,
    MissingCommand,
    UnparseableCommand(&'static str),
    EmptyCommand,
    TooManySubcommands { count: usize, max: usize },
    EmptySegment,
    BannedLauncher(String),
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
            Self::MissingPath => write!(f, "missing path argument"),
            Self::ProtectedPath => write!(f, "path targets a protected location"),
            Self::SymlinkTarget => write!(f, "mutating path targets a symlink"),
            Self::OutsideWorkspace => write!(f, "path escapes the workspace"),
        }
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
        let stripped = strip_safe_wrappers(seg);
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
    let (_, resolved) = resolve_request_paths(raw_path, workspace_root);
    Ok(vec![
        PermissionRule::new(&request.tool_name, PermissionDecision::allow())
            .with_path(escape_glob(&resolved))
            .with_source(RuleSource::Grant),
    ])
}
