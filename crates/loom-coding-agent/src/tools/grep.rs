use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use ignore::WalkBuilder;
use loom_core::{
    CancellationToken, ErrorKind, ExecutionMode, Tool, ToolAnnotations, ToolContext, ToolResult,
    parse_tool_args, schema_for,
};
use regex::Regex;
use schemars::JsonSchema;
use serde::Deserialize;

use super::{display_path, resolve_path};

const MAX_MATCHES: usize = 200;
const MAX_OUTPUT_BYTES: usize = 50 * 1024;
const MAX_LINE_CHARS: usize = 500;
const MAX_FILE_BYTES: u64 = 4 * 1024 * 1024;
const MAX_LINE_READ_BYTES: usize = 64 * 1024;
const SKIPPED_DIRS: [&str; 3] = [".git", "target", "node_modules"];

fn truncate_line(line: &str) -> (String, bool) {
    if line.chars().count() <= MAX_LINE_CHARS {
        return (line.to_string(), false);
    }
    let mut truncated: String = line.chars().take(MAX_LINE_CHARS).collect();
    truncated.push_str("... [truncated]");
    (truncated, true)
}

fn truncate_to_bytes(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let mut end = 0;
    for (index, ch) in text.char_indices() {
        let next = index + ch.len_utf8();
        if next > max_bytes {
            break;
        }
        end = next;
    }
    text[..end].to_string()
}

#[derive(Debug, Deserialize, JsonSchema)]
struct GrepArgs {
    #[schemars(description = "Regular expression to search for")]
    pattern: String,
    #[schemars(description = "File or directory to search (defaults to the workspace root)")]
    path: Option<String>,
    #[schemars(description = "Optional glob pattern to filter which files are searched")]
    glob: Option<String>,
}

pub struct GrepTool {
    root: PathBuf,
}

impl GrepTool {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }
}

fn collect_files(dir: &Path, cancel: &CancellationToken) -> Option<Vec<PathBuf>> {
    let mut out = Vec::new();
    let walker = WalkBuilder::new(dir)
        .hidden(false)
        .follow_links(false)
        .require_git(false)
        .git_ignore(true)
        .git_exclude(true)
        .ignore(true)
        .filter_entry(|entry| {
            if entry.depth() == 0 {
                return true;
            }
            if entry.file_type().is_some_and(|ft| ft.is_dir()) {
                let name = entry.file_name().to_string_lossy();
                if SKIPPED_DIRS.contains(&name.as_ref()) {
                    return false;
                }
            }
            true
        })
        .build();
    for entry in walker {
        if cancel.is_cancelled() {
            return None;
        }
        let Ok(entry) = entry else {
            continue;
        };
        if entry.file_type().is_some_and(|ft| ft.is_file()) {
            out.push(entry.into_path());
        }
    }
    Some(out)
}

enum GrepLine {
    Eof,
    Cancelled,
    Binary,
    LimitExceeded,
    Line { text: String, truncated: bool },
}

fn read_grep_line(
    reader: &mut BufReader<File>,
    buf: &mut Vec<u8>,
    remaining_budget: &mut u64,
    cancel: &CancellationToken,
) -> std::io::Result<GrepLine> {
    buf.clear();
    let mut saw_any = false;
    let mut truncated = false;
    loop {
        if cancel.is_cancelled() {
            return Ok(GrepLine::Cancelled);
        }
        let available = match reader.fill_buf() {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        };
        if available.is_empty() {
            break;
        }
        saw_any = true;
        let newline = available.iter().position(|b| *b == b'\n');
        let slice = match newline {
            Some(pos) => &available[..pos],
            None => available,
        };
        let consume = match newline {
            Some(pos) => pos + 1,
            None => available.len(),
        };
        if slice.contains(&0) {
            return Ok(GrepLine::Binary);
        }
        if consume as u64 > *remaining_budget {
            return Ok(GrepLine::LimitExceeded);
        }
        *remaining_budget -= consume as u64;
        if buf.len() < MAX_LINE_READ_BYTES {
            let take = (MAX_LINE_READ_BYTES - buf.len()).min(slice.len());
            buf.extend_from_slice(&slice[..take]);
            if take < slice.len() {
                truncated = true;
            }
        } else if !slice.is_empty() {
            truncated = true;
        }
        reader.consume(consume);
        if newline.is_some() {
            break;
        }
    }
    if !saw_any {
        return Ok(GrepLine::Eof);
    }
    if !truncated && buf.last() == Some(&b'\r') {
        buf.pop();
    }
    let text = match std::str::from_utf8(buf) {
        Ok(text) => text.to_string(),
        Err(err) if truncated && err.error_len().is_none() => {
            std::str::from_utf8(&buf[..err.valid_up_to()])
                .expect("valid_up_to prefix is valid UTF-8")
                .to_string()
        }
        Err(_) => return Ok(GrepLine::Binary),
    };
    Ok(GrepLine::Line { text, truncated })
}

/// Glob filter matching ripgrep-style semantics:
/// - a pattern without `/` matches the file name at any depth;
/// - a pattern with `/` is anchored at the search root and `*` never crosses
///   a directory separator; `**/` matches zero or more directories;
/// - a leading `!` negates the filter (excludes matching files);
/// - leading `./` segments are ignored.
struct GlobFilter {
    regex: Regex,
    basename_only: bool,
    negated: bool,
}

impl GlobFilter {
    fn new(raw: &str) -> Result<Self, String> {
        let (negated, mut pattern) = match raw.strip_prefix('!') {
            Some(rest) => (true, rest),
            None => (false, raw),
        };
        while let Some(rest) = pattern.strip_prefix("./") {
            pattern = rest;
        }
        if pattern.is_empty() {
            return Err(format!("invalid glob pattern `{raw}`: pattern is empty"));
        }
        let basename_only = !pattern.contains('/');
        let source = glob_to_regex(pattern)?;
        let regex =
            Regex::new(&source).map_err(|err| format!("invalid glob pattern `{raw}`: {err}"))?;
        Ok(Self {
            regex,
            basename_only,
            negated,
        })
    }

    fn allows(&self, relative: &Path, file_name: &str) -> bool {
        let matched = if self.basename_only {
            self.regex.is_match(file_name)
        } else {
            let relative = relative.to_string_lossy().replace('\\', "/");
            self.regex.is_match(&relative)
        };
        matched != self.negated
    }
}

pub(crate) fn glob_to_regex(pattern: &str) -> Result<String, String> {
    let chars: Vec<char> = pattern.chars().collect();
    let mut out = String::from("^");
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '*' => {
                if i + 1 < chars.len() && chars[i + 1] == '*' {
                    while i < chars.len() && chars[i] == '*' {
                        i += 1;
                    }
                    let at_segment_start = out == "^" || out.ends_with('/');
                    if at_segment_start && i < chars.len() && chars[i] == '/' {
                        out.push_str("(?:[^/]+/)*");
                        i += 1;
                    } else {
                        out.push_str(".*");
                    }
                } else {
                    out.push_str("[^/]*");
                    i += 1;
                }
            }
            '?' => {
                out.push_str("[^/]");
                i += 1;
            }
            '[' => {
                i += 1;
                let mut class = String::from("[");
                if i < chars.len() && chars[i] == '!' {
                    class.push('^');
                    i += 1;
                }
                let mut closed = false;
                let mut first = true;
                while i < chars.len() {
                    let c = chars[i];
                    if c == ']' && !first {
                        closed = true;
                        i += 1;
                        break;
                    }
                    match c {
                        '\\' => class.push_str("\\\\"),
                        '[' => class.push_str("\\["),
                        '^' => class.push_str("\\^"),
                        ']' => class.push_str("\\]"),
                        other => class.push(other),
                    }
                    first = false;
                    i += 1;
                }
                if !closed {
                    return Err(format!(
                        "invalid glob pattern `{pattern}`: unclosed character class"
                    ));
                }
                class.push(']');
                out.push_str(&class);
            }
            '\\' => {
                i += 1;
                if i < chars.len() {
                    out.push_str(&regex::escape(&chars[i].to_string()));
                    i += 1;
                } else {
                    out.push_str("\\\\");
                }
            }
            c => {
                out.push_str(&regex::escape(&c.to_string()));
                i += 1;
            }
        }
    }
    out.push('$');
    Ok(out)
}

fn run_grep(
    root: &Path,
    target: &Path,
    path_label: Option<&str>,
    regex: &Regex,
    glob_filter: Option<&GlobFilter>,
    cancel: &CancellationToken,
) -> ToolResult {
    if cancel.is_cancelled() {
        return ToolResult::error_kind(ErrorKind::Cancelled, "grep cancelled");
    }
    let metadata = match std::fs::metadata(target) {
        Ok(metadata) => metadata,
        Err(err) => {
            let label = path_label
                .map(str::to_string)
                .unwrap_or_else(|| root.display().to_string());
            return ToolResult::error(format!("failed to access {label}: {err}"));
        }
    };
    let (base_dir, files) = if metadata.is_dir() {
        let Some(files) = collect_files(target, cancel) else {
            return ToolResult::error_kind(ErrorKind::Cancelled, "grep cancelled");
        };
        (target.to_path_buf(), files)
    } else if metadata.is_file() {
        let base_dir = target
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| root.to_path_buf());
        (base_dir, vec![target.to_path_buf()])
    } else {
        let label = display_path(root, target);
        return ToolResult::error(format!("path is neither a file nor a directory: {label}"));
    };

    let mut files: Vec<PathBuf> = files
        .into_iter()
        .filter(|file| match glob_filter {
            Some(filter) => {
                let relative = file.strip_prefix(&base_dir).unwrap_or(file.as_path());
                let file_name = file
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default();
                filter.allows(relative, &file_name)
            }
            None => true,
        })
        .collect();
    files.sort();

    let mut matches: Vec<String> = Vec::new();
    let mut used_bytes = 0usize;
    let mut match_truncated = false;
    let mut byte_truncated = false;
    let mut line_truncated = false;
    let mut line_buf = Vec::new();

    'search: for file in &files {
        if cancel.is_cancelled() {
            return ToolResult::error_kind(ErrorKind::Cancelled, "grep cancelled");
        }
        let Ok(file_meta) = std::fs::metadata(file) else {
            continue;
        };
        if file_meta.len() > MAX_FILE_BYTES {
            continue;
        }
        let Ok(handle) = File::open(file) else {
            continue;
        };
        let mut reader = BufReader::with_capacity(64 * 1024, handle);
        let mut remaining_budget = MAX_FILE_BYTES;
        let display = display_path(root, file);
        let mut line_no = 0usize;
        let mut file_matches = Vec::new();
        let mut skip_file = false;
        loop {
            match read_grep_line(&mut reader, &mut line_buf, &mut remaining_budget, cancel) {
                Ok(GrepLine::Cancelled) => {
                    return ToolResult::error_kind(ErrorKind::Cancelled, "grep cancelled");
                }
                Ok(GrepLine::Eof) => break,
                Ok(GrepLine::Binary) | Ok(GrepLine::LimitExceeded) | Err(_) => {
                    skip_file = true;
                    break;
                }
                Ok(GrepLine::Line { text, truncated }) => {
                    line_no += 1;
                    if !regex.is_match(&text) {
                        continue;
                    }
                    let (mut line, was_line_truncated) = truncate_line(&text);
                    if truncated && !was_line_truncated {
                        line.push_str("... [truncated]");
                    }
                    file_matches.push((line_no, line, was_line_truncated || truncated));
                    if matches.len() + file_matches.len() > MAX_MATCHES {
                        break;
                    }
                }
            }
        }
        if skip_file {
            continue;
        }
        for (line_no, line, was_line_truncated) in file_matches {
            if matches.len() >= MAX_MATCHES {
                match_truncated = true;
                break 'search;
            }
            line_truncated |= was_line_truncated;
            let formatted = format!("{display}:{line_no}: {line}");
            let separator = usize::from(!matches.is_empty());
            if used_bytes + separator + formatted.len() > MAX_OUTPUT_BYTES {
                byte_truncated = true;
                if matches.is_empty() {
                    matches.push(truncate_to_bytes(&formatted, MAX_OUTPUT_BYTES));
                }
                break 'search;
            }
            used_bytes += separator + formatted.len();
            matches.push(formatted);
        }
    }
    if matches.is_empty() {
        return ToolResult::text("no matches");
    }
    let mut output = matches.join("\n");
    let mut notices: Vec<String> = Vec::new();
    if match_truncated {
        notices.push(format!(
            "{MAX_MATCHES} matches limit reached; refine the pattern or narrow the path"
        ));
    }
    if byte_truncated {
        notices.push(format!("output truncated at {MAX_OUTPUT_BYTES} bytes"));
    }
    if line_truncated {
        notices.push(format!(
            "some lines truncated to {MAX_LINE_CHARS} chars; use read to see full lines"
        ));
    }
    if !notices.is_empty() {
        output.push_str(&format!("\n\n[{}]", notices.join(". ")));
    }
    ToolResult::text(output)
}

#[async_trait]
impl Tool for GrepTool {
    fn name(&self) -> &str {
        "grep"
    }

    fn description(&self) -> &str {
        "Search file contents for a regular expression, returning matching lines with line numbers."
    }

    fn parameters(&self) -> serde_json::Value {
        schema_for::<GrepArgs>()
    }

    fn execution_mode(&self) -> ExecutionMode {
        ExecutionMode::Parallel
    }

    fn annotations(&self) -> ToolAnnotations {
        ToolAnnotations {
            read_only_hint: true,
            ..ToolAnnotations::default()
        }
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn is_concurrency_safe(&self) -> bool {
        true
    }

    async fn execute(&self, args: serde_json::Value, ctx: ToolContext) -> ToolResult {
        let args = match parse_tool_args::<GrepArgs>(args) {
            Ok(args) => args,
            Err(err) => return err,
        };
        if ctx.is_cancelled() {
            return ToolResult::error_kind(ErrorKind::Cancelled, "grep cancelled");
        }
        let regex = match Regex::new(&args.pattern) {
            Ok(regex) => regex,
            Err(err) => {
                let pattern = &args.pattern;
                return ToolResult::error(format!("invalid regex {pattern}: {err}"));
            }
        };
        let glob_filter = match &args.glob {
            Some(glob) => match GlobFilter::new(glob) {
                Ok(filter) => Some(filter),
                Err(err) => return ToolResult::error(err),
            },
            None => None,
        };
        let root = self.root.clone();
        let target = match &args.path {
            Some(path) => resolve_path(&root, path),
            None => root.clone(),
        };
        let path_label = args.path;
        let cancel = ctx.cancel;
        match tokio::task::spawn_blocking(move || {
            run_grep(
                &root,
                &target,
                path_label.as_deref(),
                &regex,
                glob_filter.as_ref(),
                &cancel,
            )
        })
        .await
        {
            Ok(result) => result,
            Err(err) => ToolResult::error(format!("grep task failed: {err}")),
        }
    }
}
