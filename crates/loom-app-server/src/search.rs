//! Bounded, cancellable workspace file search.
//!
//! Traversal is on demand (no persistent index), never follows symlinks, reads
//! only `.gitignore` metadata files, and honors nested gitignore rules. The
//! caller validates the query/limit and supplies the workspace root plus any
//! host-configured ignored directory names; this module emits only
//! workspace-relative paths with `/` separators.

use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

use loom_core::{CancellationToken, ErrorKind, LoomError};
use loom_protocol::results::FileSearchMatch;

/// Hard cap on directory entries examined by one search.
pub const DEFAULT_MAX_ENTRIES: usize = 50_000;
/// Maximum directory recursion depth (root is depth 0).
pub const DEFAULT_MAX_DEPTH: usize = 32;
/// Wall-clock bound for one traversal.
pub const DEFAULT_MAX_DURATION: Duration = Duration::from_secs(2);

/// Directory/file names skipped regardless of the query.
const SKIPPED_NAMES: &[&str] = &[".git", "node_modules", "target"];
/// `.gitignore` files larger than this are ignored instead of read.
const MAX_GITIGNORE_BYTES: u64 = 256 * 1024;

/// Traversal bounds and host-configured skips; tests may lower the bounds to
/// exercise truncation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchLimits {
    pub max_entries: usize,
    pub max_depth: usize,
    pub max_duration: Duration,
    /// Additional directory/file names skipped regardless of the query. The
    /// app-server host sets this from its configured workspace state directory
    /// name so application state never appears in search results.
    pub ignored_names: Vec<String>,
}

impl Default for SearchLimits {
    fn default() -> Self {
        Self {
            max_entries: DEFAULT_MAX_ENTRIES,
            max_depth: DEFAULT_MAX_DEPTH,
            max_duration: DEFAULT_MAX_DURATION,
            ignored_names: Vec::new(),
        }
    }
}

/// Ranked matches and whether the result was bounded by the limit or by
/// traversal limits (entries, depth, or time).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchOutcome {
    pub matches: Vec<FileSearchMatch>,
    pub truncated: bool,
}

/// Searches `root` for workspace-relative file paths matching `query`.
///
/// An empty or whitespace-only query returns an empty outcome without touching
/// the filesystem. A cancelled token returns a structured `Cancelled` error
/// checked throughout traversal.
pub fn search_workspace(
    root: &Path,
    query: &str,
    limit: usize,
    cancel: &CancellationToken,
    limits: &SearchLimits,
) -> Result<SearchOutcome, LoomError> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return Ok(SearchOutcome {
            matches: Vec::new(),
            truncated: false,
        });
    }
    let query_chars = lowercase_chars(trimmed);
    let mut state = SearchState {
        query: &query_chars,
        cancel,
        limits,
        start: Instant::now(),
        visited: 0,
        hide_hidden: !trimmed.starts_with('.'),
        truncated: false,
        stopped: false,
        matches: Vec::new(),
    };
    let mut rules = Vec::new();
    state.walk_dir(root, "", 0, &mut rules)?;
    let mut matches = state.matches;
    matches.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.path.cmp(&b.path)));
    let truncated = state.truncated || matches.len() > limit;
    matches.truncate(limit);
    Ok(SearchOutcome { matches, truncated })
}

struct SearchState<'a> {
    query: &'a [char],
    cancel: &'a CancellationToken,
    limits: &'a SearchLimits,
    start: Instant,
    visited: usize,
    hide_hidden: bool,
    truncated: bool,
    stopped: bool,
    matches: Vec<FileSearchMatch>,
}

impl SearchState<'_> {
    fn walk_dir(
        &mut self,
        abs_dir: &Path,
        dir_rel: &str,
        depth: usize,
        rules: &mut Vec<IgnoreRule>,
    ) -> Result<(), LoomError> {
        if self.stopped {
            return Ok(());
        }
        if self.cancel.is_cancelled() {
            return Err(LoomError::cancel());
        }
        let rules_len = rules.len();
        rules.extend(load_gitignore(abs_dir, dir_rel));
        let entries = match fs::read_dir(abs_dir) {
            Ok(entries) => entries,
            Err(error) => {
                rules.truncate(rules_len);
                if dir_rel.is_empty() {
                    return Err(LoomError::new(
                        ErrorKind::Internal,
                        format!("failed to read workspace root: {error}"),
                    ));
                }
                return Ok(());
            }
        };
        for entry_result in entries {
            if self.stopped {
                break;
            }
            if self.cancel.is_cancelled() {
                rules.truncate(rules_len);
                return Err(LoomError::cancel());
            }
            if self.start.elapsed() >= self.limits.max_duration {
                self.truncated = true;
                self.stopped = true;
                break;
            }
            if self.visited >= self.limits.max_entries {
                self.truncated = true;
                self.stopped = true;
                break;
            }
            self.visited += 1;
            let Ok(entry) = entry_result else {
                continue;
            };
            // `file_type` does not follow symlinks, so symlinked directories
            // and files are skipped before any metadata or read occurs.
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_symlink() {
                continue;
            }
            let name_os = entry.file_name();
            let Some(name) = name_os.to_str() else {
                continue;
            };
            if SKIPPED_NAMES.contains(&name)
                || self
                    .limits
                    .ignored_names
                    .iter()
                    .any(|ignored| ignored == name)
            {
                continue;
            }
            if self.hide_hidden && name.starts_with('.') {
                continue;
            }
            let is_dir = file_type.is_dir();
            let is_file = file_type.is_file();
            if !is_dir && !is_file {
                continue;
            }
            let rel = if dir_rel.is_empty() {
                name.to_string()
            } else {
                format!("{dir_rel}/{name}")
            };
            if is_ignored(rules, &rel, name, is_dir) {
                continue;
            }
            if is_dir {
                if depth >= self.limits.max_depth {
                    self.truncated = true;
                    continue;
                }
                self.walk_dir(&abs_dir.join(name), &rel, depth + 1, rules)?;
            } else if let Some((score, indices)) = fuzzy_match(&rel, self.query) {
                self.matches.push(FileSearchMatch {
                    path: rel,
                    score,
                    indices,
                });
            }
        }
        rules.truncate(rules_len);
        Ok(())
    }
}

/// One parsed `.gitignore` rule. `base` is the directory prefix of the
/// `.gitignore` that owns the rule (empty for the workspace root, otherwise
/// ending in `/`).
#[derive(Debug, Clone)]
struct IgnoreRule {
    base: String,
    pattern: String,
    negated: bool,
    dir_only: bool,
    anchored: bool,
}

impl IgnoreRule {
    fn matches(&self, rel: &str, name: &str, is_dir: bool) -> bool {
        if self.dir_only && !is_dir {
            return false;
        }
        if !self.base.is_empty() && !rel.starts_with(&self.base) {
            return false;
        }
        let subject = rel.strip_prefix(&self.base).unwrap_or(rel);
        let target = if self.anchored { subject } else { name };
        glob_match(&self.pattern, target)
    }
}

fn load_gitignore(dir: &Path, dir_rel: &str) -> Vec<IgnoreRule> {
    let path = dir.join(".gitignore");
    let Ok(metadata) = fs::symlink_metadata(&path) else {
        return Vec::new();
    };
    // Symlinked `.gitignore` files are ignored so rules cannot escape the
    // workspace or follow links; oversized files are skipped.
    if !metadata.is_file() || metadata.len() > MAX_GITIGNORE_BYTES {
        return Vec::new();
    }
    let Ok(content) = fs::read_to_string(&path) else {
        return Vec::new();
    };
    let base = if dir_rel.is_empty() {
        String::new()
    } else {
        format!("{dir_rel}/")
    };
    parse_gitignore(&content, &base)
}

fn parse_gitignore(content: &str, base: &str) -> Vec<IgnoreRule> {
    let mut rules = Vec::new();
    for raw in content.lines() {
        let line = raw.trim_end();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (negated, mut pattern) = if let Some(rest) = line.strip_prefix('!') {
            (true, rest.to_string())
        } else if let Some(rest) = line.strip_prefix("\\!") {
            (false, format!("!{rest}"))
        } else if let Some(rest) = line.strip_prefix("\\#") {
            (false, format!("#{rest}"))
        } else {
            (false, line.to_string())
        };
        let mut dir_only = false;
        while pattern.ends_with('/') {
            dir_only = true;
            pattern.pop();
        }
        if pattern.is_empty() {
            continue;
        }
        let anchored = pattern.starts_with('/') || pattern.contains('/');
        if pattern.starts_with('/') {
            pattern.remove(0);
        }
        if pattern.is_empty() {
            continue;
        }
        rules.push(IgnoreRule {
            base: base.to_string(),
            pattern,
            negated,
            dir_only,
            anchored,
        });
    }
    rules
}

/// Evaluates all rules in order; the last matching rule decides. Parent
/// `.gitignore` rules precede nested ones, so a nested rule can re-include a
/// path its parent ignored.
fn is_ignored(rules: &[IgnoreRule], rel: &str, name: &str, is_dir: bool) -> bool {
    let mut ignored = false;
    for rule in rules {
        if rule.matches(rel, name, is_dir) {
            ignored = !rule.negated;
        }
    }
    ignored
}

/// Path-aware glob matching: `*` and `?` do not cross `/`, while `**` crosses
/// segments and `**/` also matches zero segments.
fn glob_match(pattern: &str, text: &str) -> bool {
    if !pattern.contains(['*', '?', '\\']) {
        return pattern == text;
    }
    if pattern.is_ascii() && text.is_ascii() {
        return glob_match_slice(pattern.as_bytes(), text.as_bytes(), b'*', b'?', b'/', b'\\');
    }
    let pattern: Vec<char> = pattern.chars().collect();
    let text: Vec<char> = text.chars().collect();
    glob_match_slice(&pattern, &text, '*', '?', '/', '\\')
}

fn glob_match_slice<T: Copy + PartialEq>(
    pattern: &[T],
    text: &[T],
    star: T,
    qmark: T,
    slash: T,
    backslash: T,
) -> bool {
    let tlen = text.len();
    let mut dp = vec![false; tlen + 1];
    let mut next_dp = Vec::new();
    dp[0] = true;

    let mut pi = 0;
    while pi < pattern.len() {
        let token = pattern[pi];
        if token == star {
            if pi + 1 < pattern.len() && pattern[pi + 1] == star {
                let mut after_stars = pi + 2;
                while after_stars < pattern.len() && pattern[after_stars] == star {
                    after_stars += 1;
                }
                if after_stars < pattern.len() && pattern[after_stars] == slash {
                    next_dp.clear();
                    next_dp.resize(tlen + 1, false);
                    let mut seen_true = false;
                    let mut any = false;
                    for i in 0..=tlen {
                        if dp[i] {
                            seen_true = true;
                            next_dp[i] = true;
                            any = true;
                        }
                        if seen_true && i < tlen && text[i] == slash {
                            next_dp[i + 1] = true;
                            any = true;
                        }
                    }
                    if !any {
                        return false;
                    }
                    std::mem::swap(&mut dp, &mut next_dp);
                    pi = after_stars + 1;
                } else {
                    let mut seen_true = false;
                    for flag in &mut dp {
                        if *flag {
                            seen_true = true;
                        } else if seen_true {
                            *flag = true;
                        }
                    }
                    if !seen_true {
                        return false;
                    }
                    pi = after_stars;
                }
            } else {
                let mut any = dp[0];
                for i in 1..=tlen {
                    if text[i - 1] != slash && dp[i - 1] {
                        dp[i] = true;
                    }
                    any |= dp[i];
                }
                if !any {
                    return false;
                }
                pi += 1;
            }
        } else if token == qmark {
            let mut any = false;
            for i in (1..=tlen).rev() {
                let matched = dp[i - 1] && text[i - 1] != slash;
                dp[i] = matched;
                any |= matched;
            }
            dp[0] = false;
            if !any {
                return false;
            }
            pi += 1;
        } else {
            let (literal, next_pi) = if token == backslash && pi + 1 < pattern.len() {
                (pattern[pi + 1], pi + 2)
            } else {
                (token, pi + 1)
            };
            let mut any = false;
            for i in (1..=tlen).rev() {
                let matched = dp[i - 1] && text[i - 1] == literal;
                dp[i] = matched;
                any |= matched;
            }
            dp[0] = false;
            if !any {
                return false;
            }
            pi = next_pi;
        }
    }

    dp[tlen]
}

fn lowercase_chars(text: &str) -> Vec<char> {
    text.chars()
        .map(|ch| ch.to_lowercase().next().unwrap_or(ch))
        .collect()
}

fn subsequence_indices(haystack: &[char], needle: &[char]) -> Option<Vec<usize>> {
    if needle.is_empty() {
        return Some(Vec::new());
    }
    let mut indices = Vec::with_capacity(needle.len());
    let mut next = 0;
    for (index, ch) in haystack.iter().enumerate() {
        if *ch == needle[next] {
            indices.push(index);
            next += 1;
            if next == needle.len() {
                return Some(indices);
            }
        }
    }
    None
}

/// Case-insensitive subsequence match with basename and prefix preference.
/// Returns the score and character indices into `path` for highlighting.
fn fuzzy_match(path: &str, query: &[char]) -> Option<(i64, Vec<usize>)> {
    if query.is_empty() {
        return None;
    }
    let path_chars: Vec<char> = path.chars().collect();
    let path_lower = lowercase_chars(path);
    let basename_start = path_lower
        .iter()
        .rposition(|ch| *ch == '/')
        .map(|index| index + 1)
        .unwrap_or(0);
    let basename_lower = &path_lower[basename_start..];
    let (indices, in_basename) = match subsequence_indices(basename_lower, query) {
        Some(relative) => (
            relative
                .into_iter()
                .map(|index| index + basename_start)
                .collect::<Vec<_>>(),
            true,
        ),
        None => (subsequence_indices(&path_lower, query)?, false),
    };
    let mut score = query.len() as i64 * 10;
    for pair in indices.windows(2) {
        if pair[1] == pair[0] + 1 {
            score += 8;
        }
    }
    if let Some(&first) = indices.first()
        && (first == 0 || first > 0 && matches!(path_chars[first - 1], '/' | '_' | '-' | '.'))
    {
        score += 12;
    }
    if in_basename {
        score += 40;
    }
    if basename_lower.starts_with(query) {
        score += 60;
    }
    if path_lower.starts_with(query) {
        score += 100;
    }
    if basename_lower == query {
        score += 200;
    }
    Some((score, indices))
}

#[cfg(test)]
mod tests {
    use super::glob_match;

    fn glob_match_reference(pattern: &str, text: &str) -> bool {
        fn rec(p: &[char], t: &[char], pi: usize, ti: usize) -> bool {
            if pi == p.len() {
                return ti == t.len();
            }
            if p[pi] == '*' {
                if pi + 1 < p.len() && p[pi + 1] == '*' {
                    let mut next = pi + 2;
                    while next < p.len() && p[next] == '*' {
                        next += 1;
                    }
                    if next < p.len() && p[next] == '/' {
                        let after = next + 1;
                        if rec(p, t, after, ti) {
                            return true;
                        }
                        for k in ti..t.len() {
                            if t[k] == '/' && rec(p, t, after, k + 1) {
                                return true;
                            }
                        }
                        return false;
                    }
                    return (ti..=t.len()).any(|k| rec(p, t, next, k));
                }
                if rec(p, t, pi + 1, ti) {
                    return true;
                }
                for k in ti..t.len() {
                    if t[k] == '/' {
                        break;
                    }
                    if rec(p, t, pi + 1, k + 1) {
                        return true;
                    }
                }
                false
            } else if p[pi] == '?' {
                ti < t.len() && t[ti] != '/' && rec(p, t, pi + 1, ti + 1)
            } else if p[pi] == '\\' && pi + 1 < p.len() {
                ti < t.len() && t[ti] == p[pi + 1] && rec(p, t, pi + 2, ti + 1)
            } else {
                ti < t.len() && t[ti] == p[pi] && rec(p, t, pi + 1, ti + 1)
            }
        }
        let p: Vec<char> = pattern.chars().collect();
        let t: Vec<char> = text.chars().collect();
        rec(&p, &t, 0, 0)
    }

    #[test]
    fn glob_match_matches_reference_semantics() {
        let patterns = [
            "",
            "foo.rs",
            "*.rs",
            "src/*.rs",
            "**/*.rs",
            "a/**/b/**/c",
            "a/***/b",
            "a/**b",
            "a/b?",
            "a/\\*b",
            "trailing\\",
            "src/**/tests/*.rs",
            "café/*",
            "**/é?.txt",
            "***",
            "a/**/",
        ];
        let texts = [
            "",
            "foo.rs",
            "src/foo.rs",
            "src/sub/foo.rs",
            "a/b/c",
            "a/x/b/y/b/z/c",
            "a/b",
            "a/xb",
            "a/x/yb",
            "a/b1",
            "a/b/",
            "a/*b",
            "trailing\\",
            "src/tests/one.rs",
            "src/mod/sub/tests/two.rs",
            "src/mod/tests/sub/two.rs",
            "café/latte",
            "café/a/b",
            "dir/éx.txt",
            "é1.txt",
            "a/",
            "a/x/",
            "a/x/y",
        ];
        for pattern in patterns {
            for text in texts {
                assert_eq!(
                    glob_match(pattern, text),
                    glob_match_reference(pattern, text),
                    "mismatch for pattern={pattern:?} text={text:?}"
                );
            }
        }
    }

    #[test]
    fn glob_match_handles_repeated_star_backtracking_without_exponential_blowup() {
        let pattern = "a**a**a**a**a**a**a**b";
        let text = "a".repeat(40);
        assert!(!glob_match(pattern, &text));
        assert!(glob_match("**/end.txt", "a/b/c/d/end.txt"));
        assert!(!glob_match("*.txt", "a/end.txt"));
    }
}
