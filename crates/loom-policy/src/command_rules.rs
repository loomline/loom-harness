use std::path::Path;

use loom_core::{PermissionDecision, PermissionPolicy, PermissionRequest};

use crate::danger::{annotated_command, annotated_workdir, basename};
use crate::engine::{PermissionRule, PolicyEngine, RuleSource};
use crate::glob::{GlobMode, escape_glob, glob_match};
use crate::path_match::{
    is_outside_workspace, is_protected_path, is_target_symlink, normalize_workdir_path,
    resolve_request_paths,
};
use crate::readonly_shell::{
    ReadOnlyShellPolicy, has_forbidden_control_chars, is_env_assignment_syntax,
    is_safe_env_assignment,
};

/// Maximum number of per-subcommand rules emitted by [`suggest_scoped_rules`].
pub const MAX_SUGGESTED_SUBRULES: usize = 8;

/// Maximum number of compound command segments allowed for prefix rule
/// derivation.
pub const MAX_PREFIX_SEGMENTS: usize = 5;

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

/// Command roots that must never receive broad trailing-`*` prefix rules.
pub const BANNED_PREFIX_ROOTS: &[&str] = &[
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
    "rm",
    "rmdir",
    "chmod",
    "chown",
    "dd",
    "mkfs",
    "mount",
    "umount",
    "eval",
    "exec",
    "source",
];

/// Known CLIs whose meaningful permission boundary is `<cli> <subcommand> *`.
const SUBCOMMAND_CLIS: &[&str] = &[
    "git", "cargo", "npm", "pnpm", "yarn", "bun", "deno", "docker", "kubectl", "gh", "uv",
    "pytest", "make", "just", "go", "rustup",
];

const MAX_ALT_EXPANSIONS: usize = 64;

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

/// Conservatively split a shell command into `(raw_slice, tokens)` subcommand
/// pairs on `&&`, `||`, `;`, `|`, `|&`, `&`, and newlines.
///
/// Fails closed (`Err`) on unclosed quotes, trailing backslashes, subshells,
/// command/process substitutions, or command-position brace groups.
pub(crate) fn split_compound_segments_with_raw(
    command: &str,
) -> Result<Vec<(&str, Vec<String>)>, &'static str> {
    let mut segments: Vec<(&str, Vec<String>)> = Vec::new();
    let mut current: Vec<String> = Vec::new();
    let mut word = String::new();
    let mut has_word = false;
    let mut quote: Option<char> = None;
    let mut seg_start = 0usize;
    let mut chars = command.char_indices().peekable();

    let flush_word = |current: &mut Vec<String>, word: &mut String, has_word: &mut bool| {
        if *has_word {
            current.push(std::mem::take(word));
            *has_word = false;
        }
    };

    while let Some((idx, ch)) = chars.next() {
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
                    let Some((_, escaped)) = chars.next() else {
                        return Err("trailing backslash in double quotes");
                    };
                    word.push(escaped);
                }
                '`' => return Err("backtick command substitution inside double quotes"),
                '$' if chars.peek().is_some_and(|(_, c)| *c == '(') => {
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
                    let Some((_, escaped)) = chars.next() else {
                        return Err("trailing backslash");
                    };
                    word.push(escaped);
                    has_word = true;
                }
                '`' => return Err("backtick command substitution"),
                '$' if chars.peek().is_some_and(|(_, c)| *c == '(') => {
                    return Err("command substitution");
                }
                '<' | '>' if chars.peek().is_some_and(|(_, c)| *c == '(') => {
                    return Err("process substitution");
                }
                '(' | ')' => return Err("subshell grouping"),
                '{' | '}' if !has_word && current.is_empty() => return Err("brace grouping"),
                ';' | '\n' | '\r' => {
                    flush_word(&mut current, &mut word, &mut has_word);
                    if !current.is_empty() {
                        segments
                            .push((command[seg_start..idx].trim(), std::mem::take(&mut current)));
                    }
                    seg_start = chars.peek().map_or(command.len(), |(next, _)| *next);
                }
                '&' => {
                    flush_word(&mut current, &mut word, &mut has_word);
                    if chars.peek().is_some_and(|(_, c)| *c == '&') {
                        chars.next();
                    }
                    if !current.is_empty() {
                        segments
                            .push((command[seg_start..idx].trim(), std::mem::take(&mut current)));
                    }
                    seg_start = chars.peek().map_or(command.len(), |(next, _)| *next);
                }
                '|' => {
                    flush_word(&mut current, &mut word, &mut has_word);
                    if chars.peek().is_some_and(|(_, c)| matches!(*c, '|' | '&')) {
                        chars.next();
                    }
                    if !current.is_empty() {
                        segments
                            .push((command[seg_start..idx].trim(), std::mem::take(&mut current)));
                    }
                    seg_start = chars.peek().map_or(command.len(), |(next, _)| *next);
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
    if !current.is_empty() {
        segments.push((command[seg_start..].trim(), current));
    }
    if segments.is_empty() {
        return Err("empty command");
    }
    Ok(segments)
}

/// Conservatively split a shell command into individual subcommands on `&&`,
/// `||`, `;`, `|`, `|&`, `&`, and newlines.
///
/// Fails closed (`Err`) on unclosed quotes, trailing backslashes, subshells,
/// command/process substitutions, or command-position brace groups.
pub fn split_compound_commands(command: &str) -> Result<Vec<Vec<String>>, &'static str> {
    split_compound_segments_with_raw(command)
        .map(|segments| segments.into_iter().map(|(_, tokens)| tokens).collect())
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
                let mut next = index + 1;
                let mut safe = true;
                while next < tokens.len() && tokens[next].starts_with('-') {
                    let flag = tokens[next].as_str();
                    if flag == "--" {
                        next += 1;
                        break;
                    }
                    if matches!(flag, "-p" | "--portability" | "-v" | "--verbose")
                        || flag.starts_with("--format=")
                        || (flag.starts_with("-f") && flag.len() > 2)
                    {
                        next += 1;
                    } else if matches!(flag, "-f" | "--format") && next + 1 < tokens.len() {
                        next += 2;
                    } else {
                        safe = false;
                        break;
                    }
                }
                if !safe {
                    return &tokens[index..];
                }
                index = next;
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

/// True when `token` resolves to one of [`BANNED_PREFIX_ROOTS`] or a
/// host-supplied extra banned root.
pub fn is_banned_prefix_root(token: &str, extra_banned: &[String]) -> bool {
    let name = command_basename(token).to_ascii_lowercase();
    BANNED_PREFIX_ROOTS.contains(&name.as_str())
        || extra_banned
            .iter()
            .any(|extra| command_basename(extra).eq_ignore_ascii_case(&name))
}

/// Strip leading whitelisted diagnostic env vars (returning `Err(key)` on any
/// non-whitelisted assignment), then strip known safe wrappers.
fn strip_safe_env_then_wrappers<'a>(
    tokens: &'a [String],
    extra_safe_env: &[String],
) -> Result<&'a [String], String> {
    let mut index = 0;
    while index < tokens.len() && is_env_assignment_syntax(&tokens[index]) {
        if !is_safe_env_assignment(&tokens[index], extra_safe_env) {
            let key = tokens[index]
                .split_once('=')
                .map(|(k, _)| k.to_string())
                .unwrap_or_else(|| tokens[index].clone());
            return Err(key);
        }
        index += 1;
    }
    Ok(strip_safe_wrappers(&tokens[index..]))
}

/// Expand compact `[a|b|c]` alternation groups in a command rule pattern.
/// Returns `None` on unbalanced brackets or excessive branch counts.
fn expand_command_alts(pattern: &str) -> Option<Vec<String>> {
    if !pattern.contains('[') {
        return Some(vec![pattern.to_string()]);
    }
    let mut expanded = vec![String::new()];
    let mut chars = pattern.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            let next = chars.next();
            for item in &mut expanded {
                item.push('\\');
                if let Some(n) = next {
                    item.push(n);
                }
            }
            continue;
        }
        if ch == '[' {
            let mut group = String::new();
            let mut closed = false;
            for inner in chars.by_ref() {
                if inner == ']' {
                    closed = true;
                    break;
                }
                group.push(inner);
            }
            if !closed || group.is_empty() {
                return None;
            }
            let alts: Vec<&str> = group.split('|').collect();
            if alts.iter().any(|a| a.is_empty()) {
                return None;
            }
            if expanded.len().saturating_mul(alts.len()) > MAX_ALT_EXPANSIONS {
                return None;
            }
            let mut next_expanded = Vec::with_capacity(expanded.len() * alts.len());
            for base in &expanded {
                for alt in &alts {
                    let mut combined = String::with_capacity(base.len() + alt.len());
                    combined.push_str(base);
                    combined.push_str(alt);
                    next_expanded.push(combined);
                }
            }
            expanded = next_expanded;
            continue;
        }
        for item in &mut expanded {
            item.push(ch);
        }
    }
    Some(expanded)
}

/// Match a single command pattern against `text`, supporting:
/// - compact `[a|b|c]` alternation groups (e.g. `cargo [check|test] *`)
/// - trailing ` *` zero-arg token-boundary semantics (`cargo test *` matches
///   `cargo test`, `cargo test -p foo`, and `cargo test\t-p foo`, never
///   `cargo testing`).
fn command_matches_single_pattern(pattern: &str, text: &str) -> bool {
    if let Some(prefix) = pattern.strip_suffix(" *")
        && !prefix.is_empty()
        && !prefix.ends_with('\\')
    {
        if glob_match(prefix, text, GlobMode::Command) {
            return true;
        }
        let space_pat = format!("{prefix} *");
        if glob_match(&space_pat, text, GlobMode::Command) {
            return true;
        }
        let tab_pat = format!("{prefix}\t*");
        return glob_match(&tab_pat, text, GlobMode::Command);
    }
    glob_match(pattern, text, GlobMode::Command)
}

pub(crate) fn command_matches_pattern(pattern: &str, text: &str) -> bool {
    let Some(expanded) = expand_command_alts(pattern) else {
        return false;
    };
    expanded
        .iter()
        .any(|pat| command_matches_single_pattern(pat, text))
}

/// Match a command glob rule for an `Allow` decision.
///
/// Compound commands require EVERY subcommand (after stripping safe diagnostic
/// env vars and safe wrappers) to match `pattern`; unparseable commands,
/// unsafe env vars, subshells, and substitutions never match.
pub(crate) fn command_matches_for_allow_with_env(
    pattern: &str,
    command: &str,
    extra_safe_env: &[String],
) -> bool {
    if !has_compound_syntax(command) {
        if command_matches_pattern(pattern, command) {
            return true;
        }
        if let Ok(segments) = split_compound_commands(command)
            && segments.len() == 1
            && let Ok(stripped) = strip_safe_env_then_wrappers(&segments[0], extra_safe_env)
            && !stripped.is_empty()
        {
            return command_matches_pattern(pattern, &stripped.join(" "));
        }
        return false;
    }
    let Ok(segments) = split_compound_commands(command) else {
        return false;
    };
    segments.iter().all(|seg| {
        let Ok(stripped) = strip_safe_env_then_wrappers(seg, extra_safe_env) else {
            return false;
        };
        !stripped.is_empty() && command_matches_pattern(pattern, &stripped.join(" "))
    })
}

/// Strip all leading valid `KEY=VAL` environment assignments (regardless of
/// whether the variable is on the safe diagnostic allowlist). Used only for
/// restrictive (`Deny`/`Ask`) matching so arbitrary env prefixes cannot evade
/// a deny/ask rule.
fn strip_leading_env_assignments(tokens: &[String]) -> &[String] {
    let mut index = 0;
    while index < tokens.len() && is_env_assignment_syntax(&tokens[index]) {
        index += 1;
    }
    &tokens[index..]
}

/// Match a command glob rule for a restrictive (`Deny` or `Ask`) decision.
///
/// Matches if the full command string matches OR if ANY individual subcommand
/// (raw, safe-env/wrapper-stripped, or arbitrary-leading-env/wrapper-stripped)
/// matches.
pub(crate) fn command_matches_for_restrict(
    pattern: &str,
    command: &str,
    extra_safe_env: &[String],
) -> bool {
    if command_matches_pattern(pattern, command) {
        return true;
    }
    if let Ok(segments) = split_compound_commands(command) {
        return segments.iter().any(|seg| {
            let raw = seg.join(" ");
            if command_matches_pattern(pattern, &raw) {
                return true;
            }
            if let Ok(stripped) = strip_safe_env_then_wrappers(seg, extra_safe_env)
                && !stripped.is_empty()
                && command_matches_pattern(pattern, &stripped.join(" "))
            {
                return true;
            }
            let env_stripped = strip_leading_env_assignments(seg);
            if !env_stripped.is_empty()
                && env_stripped.len() != seg.len()
                && command_matches_pattern(pattern, &env_stripped.join(" "))
            {
                return true;
            }
            let env_and_wrapped = strip_safe_wrappers(env_stripped);
            !env_and_wrapped.is_empty()
                && command_matches_pattern(pattern, &env_and_wrapped.join(" "))
        });
    }
    false
}

/// Check whether every subcommand of a parseable compound command matches at
/// least one pattern in `allow_patterns`, or is classified read-only by the
/// opt-in `readonly_shell` policy when enabled.
pub(crate) fn all_subcommands_match_or_readonly(
    command: &str,
    allow_patterns: &[&str],
    readonly_shell: Option<&ReadOnlyShellPolicy>,
    workspace_root: Option<&Path>,
    extra_safe_env: &[String],
) -> bool {
    if allow_patterns.is_empty() {
        return false;
    }
    let Ok(segments) = split_compound_segments_with_raw(command) else {
        return false;
    };
    segments.iter().all(|(raw_seg, seg)| {
        if readonly_shell.is_some_and(|classifier| classifier.is_read_only(raw_seg, workspace_root))
        {
            return true;
        }
        let Ok(stripped) = strip_safe_env_then_wrappers(seg, extra_safe_env) else {
            return false;
        };
        if stripped.is_empty() {
            return false;
        }
        let text = stripped.join(" ");
        allow_patterns
            .iter()
            .any(|pattern| command_matches_pattern(pattern, &text))
    })
}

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
