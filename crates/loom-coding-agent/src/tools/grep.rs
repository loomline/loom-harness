use std::path::{Path, PathBuf};

use async_trait::async_trait;
use loom_core::{
    ExecutionMode, Tool, ToolAnnotations, ToolContext, ToolResult, parse_tool_args, schema_for,
};
use regex::Regex;
use schemars::JsonSchema;
use serde::Deserialize;

use super::{display_path, resolve_path};

const MAX_MATCHES: usize = 200;
const MAX_OUTPUT_BYTES: usize = 50 * 1024;
const MAX_LINE_CHARS: usize = 500;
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

fn collect_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(_) => return,
    };
    for entry in entries.flatten() {
        let file_type = match entry.file_type() {
            Ok(file_type) => file_type,
            Err(_) => continue,
        };
        let path = entry.path();
        if file_type.is_dir() {
            let file_name = entry.file_name();
            let file_name = file_name.to_string_lossy();
            if SKIPPED_DIRS.contains(&file_name.as_ref()) {
                continue;
            }
            collect_files(&path, out);
        } else if file_type.is_file() {
            out.push(path);
        }
    }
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

fn glob_to_regex(pattern: &str) -> Result<String, String> {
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

    async fn execute(&self, args: serde_json::Value, _ctx: ToolContext) -> ToolResult {
        let args = match parse_tool_args::<GrepArgs>(args) {
            Ok(args) => args,
            Err(err) => return err,
        };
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
        let target = match &args.path {
            Some(path) => resolve_path(&self.root, path),
            None => self.root.clone(),
        };
        let metadata = match std::fs::metadata(&target) {
            Ok(metadata) => metadata,
            Err(err) => {
                let label = args
                    .path
                    .as_deref()
                    .map(str::to_string)
                    .unwrap_or_else(|| self.root.display().to_string());
                return ToolResult::error(format!("failed to access {label}: {err}"));
            }
        };
        let (base_dir, files) = if metadata.is_dir() {
            let mut files = Vec::new();
            collect_files(&target, &mut files);
            (target.clone(), files)
        } else if metadata.is_file() {
            let base_dir = target
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| self.root.clone());
            (base_dir, vec![target.clone()])
        } else {
            let label = display_path(&self.root, &target);
            return ToolResult::error(format!("path is neither a file nor a directory: {label}"));
        };

        let mut files: Vec<PathBuf> = files
            .into_iter()
            .filter(|file| match &glob_filter {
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
        'search: for file in &files {
            let bytes = match std::fs::read(file) {
                Ok(bytes) => bytes,
                Err(_) => continue,
            };
            if bytes.contains(&0) {
                continue;
            }
            let content = match String::from_utf8(bytes) {
                Ok(content) => content,
                Err(_) => continue,
            };
            let display = display_path(&self.root, file);
            for (index, line) in content.lines().enumerate() {
                if !regex.is_match(line) {
                    continue;
                }
                if matches.len() >= MAX_MATCHES {
                    match_truncated = true;
                    break 'search;
                }
                let (line, was_line_truncated) = truncate_line(line);
                line_truncated |= was_line_truncated;
                let formatted = format!("{display}:{}: {line}", index + 1);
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
}
