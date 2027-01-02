use std::path::Path;

use crate::danger::basename;
use crate::engine::PermissionRule;
use crate::glob::{GlobMode, glob_match};
use crate::readonly_shell::{
    ReadOnlyShellPolicy, is_env_assignment_syntax, is_safe_env_assignment,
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
pub(crate) const SUBCOMMAND_CLIS: &[&str] = &[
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

pub(crate) fn command_basename(token: &str) -> &str {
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
pub(crate) fn strip_safe_env_then_wrappers<'a>(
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

/// Which candidate `Allow` rules matched each non-read-only subcommand of a
/// compound command. Used to prevent unmatched candidates from escalating
/// `Managed` authority or `workdir` scoping.
#[derive(Debug, Clone)]
pub(crate) struct CompoundAllowMatch {
    pub(crate) matched_per_segment: Vec<Vec<usize>>,
}

impl CompoundAllowMatch {
    pub(crate) fn highest_source_rule<'a>(
        &self,
        candidates: &[&'a PermissionRule],
    ) -> Option<&'a PermissionRule> {
        let mut best: Option<&'a PermissionRule> = None;
        for indices in &self.matched_per_segment {
            for &idx in indices {
                if let Some(&rule) = candidates.get(idx) {
                    match best {
                        None => best = Some(rule),
                        Some(current) if rule.source > current.source => best = Some(rule),
                        Some(_) => {}
                    }
                }
            }
        }
        best
    }

    pub(crate) fn all_non_readonly_matched_by<F>(
        &self,
        candidates: &[&PermissionRule],
        pred: F,
    ) -> bool
    where
        F: Fn(&PermissionRule) -> bool,
    {
        !self.matched_per_segment.is_empty()
            && self.matched_per_segment.iter().all(|indices| {
                indices
                    .iter()
                    .any(|&idx| candidates.get(idx).is_some_and(|rule| pred(rule)))
            })
    }
}

/// Match every subcommand of a parseable compound command against
/// `allow_patterns` (or accept segments classified read-only by the opt-in
/// `readonly_shell` policy when enabled), returning which pattern indices
/// matched each non-read-only subcommand.
pub(crate) fn match_compound_subcommands_or_readonly(
    command: &str,
    allow_patterns: &[&str],
    readonly_shell: Option<&ReadOnlyShellPolicy>,
    workspace_root: Option<&Path>,
    extra_safe_env: &[String],
) -> Option<CompoundAllowMatch> {
    if allow_patterns.is_empty() {
        return None;
    }
    let segments = split_compound_segments_with_raw(command).ok()?;
    let mut matched_per_segment: Vec<Vec<usize>> = Vec::new();
    for (raw_seg, seg) in segments {
        if readonly_shell.is_some_and(|classifier| classifier.is_read_only(raw_seg, workspace_root))
        {
            continue;
        }
        let stripped = strip_safe_env_then_wrappers(&seg, extra_safe_env).ok()?;
        if stripped.is_empty() {
            return None;
        }
        let text = stripped.join(" ");
        let matched: Vec<usize> = allow_patterns
            .iter()
            .enumerate()
            .filter_map(|(idx, pattern)| command_matches_pattern(pattern, &text).then_some(idx))
            .collect();
        if matched.is_empty() {
            return None;
        }
        matched_per_segment.push(matched);
    }
    Some(CompoundAllowMatch {
        matched_per_segment,
    })
}
