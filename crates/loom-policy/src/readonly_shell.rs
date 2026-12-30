//! Opt-in fail-closed read-only shell command classifier.
//!
//! Disabled by default on [`crate::PolicyEngine`]. Hosts opt in via
//! [`crate::PolicyEngine::with_readonly_shell_classifier`] and may configure or
//! disable it per session. Classification is triggered exclusively through
//! [`loom_core::ToolAnnotations::shell_command_arg`] (never hardcoded tool
//! names) and fails closed on any ambiguous syntax, redirection, expansion, or
//! unknown command.

use std::path::Path;

use loom_core::PermissionRequest;

use crate::danger::{annotated_command, annotated_workdir, basename};
use crate::path_match::{is_outside_workspace, resolve_path_with_symlinks};

/// Default upper bound on shell command length accepted for classification.
pub const DEFAULT_MAX_READONLY_COMMAND_LEN: usize = 10_000;

/// Diagnostic environment variables that are safe to strip before classifying
/// a command or deriving a prefix rule. Execution-hijacking variables (`PATH`,
/// `LD_PRELOAD`, `LD_LIBRARY_PATH`, `DYLD_*`, `PYTHONPATH`, `NODE_OPTIONS`,
/// `RUSTFLAGS`, `GIT_CONFIG*`, `GIT_SSH_COMMAND`, `BASH_ENV`, `ENV`, `IFS`)
/// are deliberately excluded.
pub(crate) const SAFE_DIAGNOSTIC_ENV_VARS: &[&str] = &[
    "RUST_BACKTRACE",
    "RUST_LOG",
    "NO_COLOR",
    "CLICOLOR",
    "CLICOLOR_FORCE",
    "FORCE_COLOR",
    "TERM",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "CI",
    "CARGO_TERM_COLOR",
    "CARGO_TERM_PROGRESS_WHEN",
    "TZ",
    "COLUMNS",
    "LINES",
];

/// Configuration for the opt-in fail-closed read-only shell classifier.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadOnlyShellPolicy {
    pub max_command_len: usize,
    pub allow_build_checks: bool,
    pub extra_safe_env_vars: Vec<String>,
    pub extra_commands: Vec<String>,
}

impl Default for ReadOnlyShellPolicy {
    fn default() -> Self {
        Self {
            max_command_len: DEFAULT_MAX_READONLY_COMMAND_LEN,
            allow_build_checks: true,
            extra_safe_env_vars: Vec::new(),
            extra_commands: Vec::new(),
        }
    }
}

impl ReadOnlyShellPolicy {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_max_command_len(mut self, max_len: usize) -> Self {
        self.max_command_len = max_len;
        self
    }

    pub fn with_build_checks(mut self, enabled: bool) -> Self {
        self.allow_build_checks = enabled;
        self
    }

    pub fn without_build_checks(mut self) -> Self {
        self.allow_build_checks = false;
        self
    }

    pub fn with_extra_safe_env_vars(
        mut self,
        vars: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        self.extra_safe_env_vars = vars.into_iter().map(Into::into).collect();
        self
    }

    pub fn with_extra_commands(
        mut self,
        commands: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        self.extra_commands = commands.into_iter().map(Into::into).collect();
        self
    }

    /// Classify a [`PermissionRequest`] as read-only using
    /// `annotations.shell_command_arg`. Requests without that annotation or
    /// with a working directory outside `workspace_root` return `false`.
    pub fn is_request_read_only(
        &self,
        request: &PermissionRequest,
        workspace_root: Option<&Path>,
    ) -> bool {
        let Some(cmd_arg) = request.annotations.shell_command_arg.as_deref() else {
            return false;
        };
        let Some(command) = annotated_command(&request.arguments, Some(cmd_arg)) else {
            return false;
        };
        if let Some(ws_root) = workspace_root
            && let Some(workdir) = annotated_workdir(
                &request.arguments,
                request.annotations.workdir_arg.as_deref(),
            )
            && is_outside_workspace(workdir, ws_root)
        {
            return false;
        }
        self.is_read_only(command, workspace_root)
    }

    /// Returns `true` only when every segment of `command` parses cleanly and
    /// is positively proven read-only.
    pub fn is_read_only(&self, command: &str, workspace_root: Option<&Path>) -> bool {
        if command.trim().is_empty() || command.len() > self.max_command_len {
            return false;
        }
        if has_forbidden_control_chars(command) {
            return false;
        }
        let Ok(segments) = parse_readonly_segments(command) else {
            return false;
        };
        if segments.is_empty() {
            return false;
        }
        let mut saw_dir_change = false;
        for (idx, seg) in segments.iter().enumerate() {
            // Allow benign `|| true` / `|| :` suffix.
            if seg.preceded_by == SegmentJoin::Or
                && seg.tokens.len() == 1
                && matches!(seg.tokens[0].text.as_str(), "true" | ":")
                && seg.redirs_ok
            {
                continue;
            }
            if !seg.redirs_ok {
                return false;
            }
            let Some(stripped) =
                strip_safe_env_and_wrappers(&seg.tokens, &self.extra_safe_env_vars)
            else {
                return false;
            };
            let Some((first, rest)) = stripped.split_first() else {
                return false;
            };
            let cmd_name = command_basename(&first.text);
            if cmd_name == "pushd" || cmd_name == "popd" {
                return false;
            }
            if cmd_name == "cd" {
                // Only allow `cd <dir> && <next>` inside workspace_root.
                let next_is_and = segments
                    .get(idx + 1)
                    .is_some_and(|next| next.preceded_by == SegmentJoin::And);
                if !next_is_and || rest.len() != 1 || rest[0].has_unquoted_glob {
                    return false;
                }
                let Some(ws_root) = workspace_root else {
                    return false;
                };
                if !is_safe_workspace_dir(&rest[0].text, ws_root) {
                    return false;
                }
                saw_dir_change = true;
                continue;
            }
            // Reject git after any `cd` so untrusted repos cannot load `.git/config` hooks.
            if saw_dir_change && cmd_name == "git" {
                return false;
            }
            if !self.is_parsed_segment_read_only(stripped, workspace_root) {
                return false;
            }
        }
        true
    }

    /// Classify a single already-tokenized segment as read-only.
    pub fn is_segment_read_only(&self, tokens: &[String], workspace_root: Option<&Path>) -> bool {
        if tokens.is_empty() {
            return false;
        }
        let parsed: Vec<ParsedToken> = tokens
            .iter()
            .map(|tok| ParsedToken {
                text: tok.clone(),
                has_unquoted_glob: false,
            })
            .collect();
        let Some(stripped) = strip_safe_env_and_wrappers(&parsed, &self.extra_safe_env_vars) else {
            return false;
        };
        if stripped.is_empty() {
            return false;
        }
        self.is_parsed_segment_read_only(stripped, workspace_root)
    }

    fn is_parsed_segment_read_only(
        &self,
        tokens: &[ParsedToken],
        workspace_root: Option<&Path>,
    ) -> bool {
        let Some((first, rest)) = tokens.split_first() else {
            return false;
        };
        let name = command_basename(&first.text);
        if name.is_empty() || is_shell_keyword(name) {
            return false;
        }
        if is_glob_sensitive(name) && rest.iter().any(|t| t.has_unquoted_glob) {
            return false;
        }
        let args: Vec<&str> = rest.iter().map(|t| t.text.as_str()).collect();
        if self
            .extra_commands
            .iter()
            .any(|extra| extra == name || command_basename(extra) == name)
        {
            return true;
        }
        match name {
            "ls" | "pwd" | "cat" | "head" | "tail" | "wc" | "stat" | "file" | "which" | "type"
            | "date" | "uname" | "whoami" | "id" | "basename" | "dirname" | "realpath"
            | "readlink" | "du" | "df" | "true" | "false" | "diff" | "cmp" | "cut" | "tr"
            | "jq" | "echo" | "grep" | "egrep" | "fgrep" | "nl" | "tac" | "rev" | "fold"
            | "fmt" | "column" | "expand" | "unexpand" | "md5sum" | "sha256sum" | "shasum"
            | "cksum" | "hexdump" | "od" | "strings" | "comm" | "join" | "paste" => true,
            "env" => args.is_empty(),
            "printf" => is_safe_printf(&args),
            "tree" => is_safe_tree(&args),
            "rg" => is_safe_rg(&args),
            "sort" => is_safe_sort(&args),
            "uniq" => is_safe_uniq(&args),
            "find" => is_safe_find(&args),
            "sed" => is_safe_sed(&args),
            "git" => is_safe_git(&args, workspace_root, self.allow_build_checks),
            "cargo" if self.allow_build_checks => is_safe_cargo(&args),
            "rustc" if self.allow_build_checks => {
                args.len() == 1 && matches!(args[0], "--version" | "-V")
            }
            _ => false,
        }
    }
}

pub(crate) fn has_forbidden_control_chars(text: &str) -> bool {
    text.chars()
        .any(|ch| ch == '\n' || ch == '\r' || ch == '\x1b' || (ch.is_ascii_control() && ch != '\t'))
}

pub(crate) fn is_safe_env_assignment(token: &str, extra_safe_env_vars: &[String]) -> bool {
    let Some((key, value)) = token.split_once('=') else {
        return false;
    };
    if key.is_empty()
        || !key
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        || !key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        return false;
    }
    if matches!(key, "PAGER" | "GIT_PAGER") {
        return value == "cat";
    }
    SAFE_DIAGNOSTIC_ENV_VARS.contains(&key)
        || extra_safe_env_vars.iter().any(|allowed| allowed == key)
}

pub(crate) fn is_env_assignment_syntax(token: &str) -> bool {
    let Some((key, _)) = token.split_once('=') else {
        return false;
    };
    !key.is_empty()
        && key
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Strip whitelisted diagnostic env vars and benign wrappers (`time`,
/// `timeout <duration>`) from a tokenized command. Returns `None` if a
/// non-whitelisted env var or unsupported wrapper option is encountered.
pub(crate) fn strip_safe_env_and_wrappers<'a>(
    tokens: &'a [ParsedToken],
    extra_safe_env_vars: &[String],
) -> Option<&'a [ParsedToken]> {
    let mut index = 0;
    while index < tokens.len() {
        let tok = tokens[index].text.as_str();
        if is_env_assignment_syntax(tok) {
            if !is_safe_env_assignment(tok, extra_safe_env_vars) {
                return None;
            }
            index += 1;
            continue;
        }
        let name = command_basename(tok);
        match name {
            "time" => {
                index += 1;
                while index < tokens.len() && tokens[index].text.starts_with('-') {
                    let flag = tokens[index].text.as_str();
                    if flag == "--" {
                        index += 1;
                        break;
                    }
                    if matches!(flag, "-o" | "--output" | "-f" | "--format")
                        || flag.starts_with("--output=")
                        || flag.starts_with("-o")
                    {
                        return None;
                    }
                    if matches!(flag, "-p" | "--portability" | "-v" | "--verbose") {
                        index += 1;
                    } else {
                        return None;
                    }
                }
            }
            "timeout" => {
                index += 1;
                while index < tokens.len() && tokens[index].text.starts_with('-') {
                    let flag = tokens[index].text.as_str();
                    if flag == "--" {
                        index += 1;
                        break;
                    }
                    if matches!(
                        flag,
                        "--preserve-status" | "--foreground" | "-v" | "--verbose"
                    ) {
                        index += 1;
                    } else if matches!(flag, "-s" | "--signal" | "-k" | "--kill-after") {
                        index += 2;
                        if index > tokens.len() {
                            return None;
                        }
                    } else if flag.starts_with("--signal=") || flag.starts_with("--kill-after=") {
                        index += 1;
                    } else {
                        return None;
                    }
                }
                let duration = tokens.get(index)?.text.as_str();
                if !is_valid_timeout_duration(duration) {
                    return None;
                }
                index += 1;
            }
            _ => return Some(&tokens[index..]),
        }
    }
    None
}

fn is_valid_timeout_duration(token: &str) -> bool {
    let digits = token.trim_end_matches(['s', 'm', 'h', 'd']);
    !digits.is_empty() && digits.chars().all(|ch| ch.is_ascii_digit() || ch == '.')
}

#[derive(Debug, Clone)]
pub(crate) struct ParsedToken {
    pub(crate) text: String,
    pub(crate) has_unquoted_glob: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SegmentJoin {
    Start,
    And,
    Or,
    Semi,
    Pipe,
}

struct ParsedSegment {
    tokens: Vec<ParsedToken>,
    preceded_by: SegmentJoin,
    redirs_ok: bool,
}

fn is_sink_target(target: &str) -> bool {
    target == "/dev/null"
}

fn parse_readonly_segments(command: &str) -> Result<Vec<ParsedSegment>, &'static str> {
    let mut segments: Vec<ParsedSegment> = Vec::new();
    let mut current: Vec<ParsedToken> = Vec::new();
    let mut word = String::new();
    let mut has_word = false;
    let mut has_unquoted_glob = false;
    let mut quote: Option<char> = None;
    let mut preceded_by = SegmentJoin::Start;
    let mut redirs_ok = true;
    let mut chars = command.chars().peekable();

    let flush_word = |current: &mut Vec<ParsedToken>,
                      word: &mut String,
                      has_word: &mut bool,
                      has_glob: &mut bool| {
        if *has_word {
            current.push(ParsedToken {
                text: std::mem::take(word),
                has_unquoted_glob: *has_glob,
            });
            *has_word = false;
            *has_glob = false;
        }
    };
    let flush_segment = |segments: &mut Vec<ParsedSegment>,
                         current: &mut Vec<ParsedToken>,
                         preceded_by: SegmentJoin,
                         redirs_ok: &mut bool| {
        if current.is_empty() {
            return Err("empty segment");
        }
        segments.push(ParsedSegment {
            tokens: std::mem::take(current),
            preceded_by,
            redirs_ok: *redirs_ok,
        });
        *redirs_ok = true;
        Ok(())
    };

    let consume_sink_redirect = |chars: &mut std::iter::Peekable<std::str::Chars<'_>>| -> bool {
        // Already consumed the first `>`.
        if chars.peek() == Some(&'&') {
            chars.next();
            let target = read_bare_target(chars);
            return matches!(target.as_str(), "1" | "2");
        }
        if chars.peek() == Some(&'>') {
            chars.next();
        }
        while chars.peek().is_some_and(|c| c.is_whitespace()) {
            chars.next();
        }
        let target = read_bare_target(chars);
        is_sink_target(&target)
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
                '`' => return Err("backtick command substitution"),
                '$' => return Err("variable or command expansion in double quotes"),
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
                '$' => return Err("variable, arithmetic, or command expansion"),
                '(' | ')' => return Err("subshell or process substitution"),
                '{' | '}' => return Err("brace group or brace expansion"),
                '<' => return Err("input or process redirection"),
                '>' => {
                    let is_fd_prefix = has_word && matches!(word.as_str(), "1" | "2");
                    if is_fd_prefix {
                        word.clear();
                        has_word = false;
                        has_unquoted_glob = false;
                    } else {
                        flush_word(
                            &mut current,
                            &mut word,
                            &mut has_word,
                            &mut has_unquoted_glob,
                        );
                    }
                    if !consume_sink_redirect(&mut chars) {
                        return Err("file-writing redirection");
                    }
                }
                ';' => {
                    flush_word(
                        &mut current,
                        &mut word,
                        &mut has_word,
                        &mut has_unquoted_glob,
                    );
                    flush_segment(&mut segments, &mut current, preceded_by, &mut redirs_ok)?;
                    preceded_by = SegmentJoin::Semi;
                }
                '&' => {
                    if chars.peek() == Some(&'&') {
                        chars.next();
                        flush_word(
                            &mut current,
                            &mut word,
                            &mut has_word,
                            &mut has_unquoted_glob,
                        );
                        flush_segment(&mut segments, &mut current, preceded_by, &mut redirs_ok)?;
                        preceded_by = SegmentJoin::And;
                    } else {
                        return Err("background operator or combined redirection");
                    }
                }
                '|' => {
                    flush_word(
                        &mut current,
                        &mut word,
                        &mut has_word,
                        &mut has_unquoted_glob,
                    );
                    if chars.peek() == Some(&'|') {
                        chars.next();
                        flush_segment(&mut segments, &mut current, preceded_by, &mut redirs_ok)?;
                        preceded_by = SegmentJoin::Or;
                    } else if chars.peek() == Some(&'&') {
                        return Err("combined pipe redirection");
                    } else {
                        flush_segment(&mut segments, &mut current, preceded_by, &mut redirs_ok)?;
                        preceded_by = SegmentJoin::Pipe;
                    }
                }
                '*' | '?' | '[' | ']' => {
                    has_unquoted_glob = true;
                    word.push(ch);
                    has_word = true;
                }
                c if c.is_whitespace() => {
                    flush_word(
                        &mut current,
                        &mut word,
                        &mut has_word,
                        &mut has_unquoted_glob,
                    );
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
    flush_word(
        &mut current,
        &mut word,
        &mut has_word,
        &mut has_unquoted_glob,
    );
    if !current.is_empty() || preceded_by != SegmentJoin::Start {
        flush_segment(&mut segments, &mut current, preceded_by, &mut redirs_ok)?;
    }
    Ok(segments)
}

fn read_bare_target(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) -> String {
    let mut target = String::new();
    while let Some(&ch) = chars.peek() {
        if ch.is_whitespace() || matches!(ch, ';' | '&' | '|' | '<' | '>' | '(' | ')' | '{' | '}') {
            break;
        }
        target.push(ch);
        chars.next();
    }
    target
}

fn command_basename(token: &str) -> &str {
    let after = basename(token);
    after.rsplit('\\').next().unwrap_or(after)
}

fn is_shell_keyword(name: &str) -> bool {
    matches!(
        name,
        "if" | "then"
            | "elif"
            | "else"
            | "fi"
            | "for"
            | "while"
            | "until"
            | "do"
            | "done"
            | "case"
            | "esac"
            | "select"
            | "function"
            | "coproc"
    )
}

fn is_glob_sensitive(name: &str) -> bool {
    matches!(
        name,
        "find"
            | "sed"
            | "git"
            | "rg"
            | "grep"
            | "egrep"
            | "fgrep"
            | "sort"
            | "tree"
            | "jq"
            | "cargo"
    )
}

fn is_safe_workspace_dir(raw_dir: &str, workspace_root: &Path) -> bool {
    if raw_dir.is_empty() || raw_dir == "-" || raw_dir.starts_with('~') {
        return false;
    }
    if is_outside_workspace(raw_dir, workspace_root) {
        return false;
    }
    let joined = if Path::new(raw_dir).is_absolute() {
        Path::new(raw_dir).to_path_buf()
    } else {
        workspace_root.join(raw_dir)
    };
    let canon_ws = resolve_path_with_symlinks(workspace_root);
    let canon_dir = resolve_path_with_symlinks(&joined);
    canon_dir.starts_with(&canon_ws)
}

fn is_safe_printf(args: &[&str]) -> bool {
    let mut index = 0;
    while index < args.len() {
        let arg = args[index];
        if arg == "--" {
            break;
        }
        if arg == "-v" || arg.starts_with("-v") {
            return false;
        }
        if !arg.starts_with('-') {
            break;
        }
        index += 1;
    }
    true
}

fn is_safe_tree(args: &[&str]) -> bool {
    !args.iter().any(|a| {
        *a == "-o" || *a == "--output" || a.starts_with("-o") || a.starts_with("--output=")
    })
}

fn is_safe_rg(args: &[&str]) -> bool {
    for arg in args {
        if *arg == "--" {
            break;
        }
        if matches!(*arg, "--pre" | "--pre-glob" | "--hostname-bin")
            || arg.starts_with("--pre=")
            || arg.starts_with("--pre-glob=")
            || arg.starts_with("--hostname-bin=")
        {
            return false;
        }
    }
    true
}

fn is_safe_sort(args: &[&str]) -> bool {
    for arg in args {
        if *arg == "--" {
            break;
        }
        if matches!(*arg, "-o" | "--output" | "--compress-program")
            || arg.starts_with("--out")
            || arg.starts_with("--compress")
            || (arg.starts_with('-') && !arg.starts_with("--") && arg[1..].contains('o'))
        {
            return false;
        }
    }
    true
}

fn is_safe_uniq(args: &[&str]) -> bool {
    let mut positionals = 0usize;
    let mut after_double_dash = false;
    let mut index = 0;
    while index < args.len() {
        let arg = args[index];
        if !after_double_dash && arg == "--" {
            after_double_dash = true;
            index += 1;
            continue;
        }
        if !after_double_dash && arg.starts_with('-') && arg != "-" {
            if matches!(
                arg,
                "-f" | "-s" | "-w" | "--skip-fields" | "--skip-chars" | "--check-chars"
            ) {
                index += 2;
                continue;
            }
            index += 1;
            continue;
        }
        positionals += 1;
        if positionals > 1 {
            return false;
        }
        index += 1;
    }
    true
}

fn is_safe_find(args: &[&str]) -> bool {
    let mut index = 0;
    // Consume starting-point paths before the first predicate/option.
    while index < args.len() {
        let arg = args[index];
        if arg.starts_with('-') || arg == "!" || arg == "(" || arg == ")" {
            break;
        }
        index += 1;
    }
    while index < args.len() {
        let arg = args[index];
        match arg {
            "-name" | "-iname" | "-path" | "-ipath" | "-regex" | "-iregex" | "-type"
            | "-maxdepth" | "-mindepth" | "-size" | "-mtime" | "-mmin" | "-ctime" | "-atime"
            | "-newer" | "-links" | "-perm" => {
                if index + 1 >= args.len() {
                    return false;
                }
                index += 2;
            }
            "-not" | "-a" | "-and" | "-o" | "-or" | "-print" | "-print0" | "-prune" | "-depth"
            | "-empty" | "-readable" | "-writable" | "-executable" | "-true" | "-false" => {
                index += 1;
            }
            _ => return false,
        }
    }
    true
}

fn is_safe_sed(args: &[&str]) -> bool {
    let mut quiet = false;
    let mut saw_double_dash = false;
    let mut exprs: Vec<&str> = Vec::new();
    let mut index = 0;
    while index < args.len() {
        let arg = args[index];
        if arg == "--" {
            saw_double_dash = true;
            index += 1;
            break;
        }
        if matches!(arg, "-n" | "--quiet" | "--silent") {
            quiet = true;
            index += 1;
        } else if matches!(arg, "-e" | "--expression") {
            let Some(expr) = args.get(index + 1) else {
                return false;
            };
            exprs.push(expr);
            index += 2;
        } else if let Some(expr) = arg.strip_prefix("--expression=") {
            exprs.push(expr);
            index += 1;
        } else if arg.starts_with('-') {
            // Reject -i, -f, and any unknown or combined mutating flag.
            return false;
        } else {
            break;
        }
    }
    if !quiet {
        return false;
    }
    if !saw_double_dash && args[index..].iter().any(|a| a.starts_with('-')) {
        return false;
    }
    if exprs.is_empty() {
        let Some(script) = args.get(index) else {
            return false;
        };
        exprs.push(script);
    }
    !exprs.is_empty() && exprs.iter().all(|expr| is_quiet_print_sed_expr(expr))
}

fn is_quiet_print_sed_expr(expr: &str) -> bool {
    let Some(addr) = expr.strip_suffix('p') else {
        return false;
    };
    if addr.is_empty() {
        return false;
    }
    if addr == "$" {
        return true;
    }
    if let Some((start, end)) = addr.split_once(',') {
        let start_ok = !start.is_empty() && start.chars().all(|c| c.is_ascii_digit());
        let end_ok = end == "$" || (!end.is_empty() && end.chars().all(|c| c.is_ascii_digit()));
        return start_ok && end_ok;
    }
    addr.chars().all(|c| c.is_ascii_digit())
}

fn is_safe_git(args: &[&str], workspace_root: Option<&Path>, allow_version: bool) -> bool {
    let mut index = 0;
    while index < args.len() {
        let arg = args[index];
        match arg {
            "-c" | "--exec-path" | "--work-tree" | "--git-dir" | "--config-env" => return false,
            _ if arg.starts_with("--config-env=")
                || arg.starts_with("--exec-path=")
                || arg.starts_with("--work-tree=")
                || arg.starts_with("--git-dir=")
                || (arg.starts_with("-c") && arg.len() > 2) =>
            {
                return false;
            }
            "--no-pager" | "--literal-pathspecs" | "--no-optional-locks" => index += 1,
            "-C" => {
                let Some(dir) = args.get(index + 1) else {
                    return false;
                };
                let Some(ws_root) = workspace_root else {
                    return false;
                };
                if !is_safe_workspace_dir(dir, ws_root) {
                    return false;
                }
                index += 2;
            }
            "--version" | "-v" if allow_version && args.len() == index + 1 => return true,
            _ if arg.starts_with('-') => return false,
            _ => break,
        }
    }
    let Some(sub) = args.get(index).copied() else {
        return false;
    };
    let rest = &args[index + 1..];
    match sub {
        "version" => allow_version && rest.is_empty(),
        "status" | "rev-parse" | "ls-files" | "ls-tree" | "describe" | "blame" | "shortlog"
        | "name-rev" | "merge-base" | "rev-list" | "show-ref" | "check-ignore" => true,
        "cat-file" => !rest.iter().any(|a| {
            matches!(*a, "--filters" | "--textconv")
                || a.starts_with("--filters=")
                || a.starts_with("--textconv=")
        }),
        "diff" | "log" | "show" | "diff-tree" | "diff-index" | "diff-files" => {
            !rest.iter().any(|a| {
                matches!(*a, "--ext-diff" | "--output" | "-O" | "--textconv")
                    || a.starts_with("--output=")
                    || a.starts_with("--textconv=")
                    || a.starts_with("-O")
            })
        }
        "grep" => !rest.iter().any(|a| {
            (a.starts_with('-') && !a.starts_with("--") && a[1..].contains('O'))
                || a.starts_with("--op")
        }),
        "branch" => is_safe_git_branch(rest),
        "tag" => is_safe_git_tag(rest),
        "remote" => is_safe_git_remote(rest),
        _ => false,
    }
}

fn is_safe_git_branch(args: &[&str]) -> bool {
    let mut list_mode = false;
    let mut index = 0;
    while index < args.len() {
        let arg = args[index];
        match arg {
            "-l" | "--list" | "--contains" | "--no-contains" | "--merged" | "--no-merged"
            | "--points-at" => {
                list_mode = true;
                if matches!(
                    arg,
                    "--contains" | "--no-contains" | "--merged" | "--no-merged" | "--points-at"
                ) {
                    index += 2;
                    continue;
                }
                index += 1;
            }
            "-a" | "--all" | "-r" | "--remotes" | "-v" | "-vv" | "--verbose" | "--show-current"
            | "--color" | "--no-color" | "--abbrev" | "--no-abbrev" | "--column"
            | "--no-column" | "-q" | "--quiet" => {
                index += 1;
            }
            _ if arg.starts_with("--sort=")
                || arg.starts_with("--format=")
                || arg.starts_with("--color=")
                || arg.starts_with("--abbrev=")
                || arg.starts_with("--contains=")
                || arg.starts_with("--merged=")
                || arg.starts_with("--no-merged=")
                || arg.starts_with("--points-at=") =>
            {
                if arg.starts_with("--contains=")
                    || arg.starts_with("--merged=")
                    || arg.starts_with("--no-merged=")
                    || arg.starts_with("--points-at=")
                {
                    list_mode = true;
                }
                index += 1;
            }
            _ if arg.starts_with('-') => return false,
            _ => {
                if !list_mode {
                    return false;
                }
                index += 1;
            }
        }
    }
    true
}

fn is_safe_git_tag(args: &[&str]) -> bool {
    if args.is_empty() {
        return true;
    }
    let mut list_or_verify = false;
    for arg in args {
        match *arg {
            "-l" | "--list" | "-v" | "--verify" | "--contains" | "--merged" | "--no-merged"
            | "--points-at" => list_or_verify = true,
            "-a" | "-s" | "-u" | "-d" | "--delete" | "-f" | "--force" | "-m" | "-F"
            | "--annotate" | "--sign" | "--local-user" | "--message" | "--file" => return false,
            _ if arg.starts_with('-') => {}
            _ if !list_or_verify => return false,
            _ => {}
        }
    }
    list_or_verify
}

fn is_safe_git_remote(args: &[&str]) -> bool {
    matches!(
        args,
        [] | ["-v"] | ["--verbose"] | ["show", ..] | ["get-url", ..]
    )
}

fn is_safe_cargo(args: &[&str]) -> bool {
    if args.len() == 1 && matches!(args[0], "--version" | "-V") {
        return true;
    }
    let Some(sub) = args.first().copied() else {
        return false;
    };
    let rest = &args[1..];
    if rest
        .iter()
        .any(|a| *a == "--config" || a.starts_with("--config="))
    {
        return false;
    }
    matches!(sub, "check" | "metadata" | "tree")
}
