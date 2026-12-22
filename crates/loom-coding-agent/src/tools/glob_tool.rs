use std::path::{Component, Path, PathBuf};

use async_trait::async_trait;
use ignore::WalkBuilder;
use loom_core::{
    CancellationToken, ErrorKind, ExecutionMode, Tool, ToolAnnotations, ToolContext, ToolResult,
    parse_tool_args, schema_for,
};
use regex::Regex;
use schemars::JsonSchema;
use serde::Deserialize;

use super::grep::glob_to_regex;
use super::{display_path, resolve_path};

const MAX_MATCHES: usize = 1000;
const MAX_OUTPUT_BYTES: usize = 50 * 1024;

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

fn is_glob_meta(segment: &str) -> bool {
    segment.contains(['*', '?', '['])
}

/// Extract the deepest literal directory prefix before any glob metacharacter
/// so absolute patterns still walk via `ignore::WalkBuilder`.
fn absolute_walk_root(pattern: &str) -> PathBuf {
    let mut prefix = PathBuf::new();
    for component in Path::new(pattern).components() {
        match component {
            Component::Prefix(p) => prefix.push(p.as_os_str()),
            Component::RootDir => prefix.push(component.as_os_str()),
            Component::Normal(seg) => {
                if is_glob_meta(&seg.to_string_lossy()) {
                    break;
                }
                prefix.push(seg);
            }
            Component::CurDir | Component::ParentDir => prefix.push(component.as_os_str()),
        }
    }
    if prefix.as_os_str().is_empty() {
        PathBuf::from("/")
    } else {
        prefix
    }
}

fn normalize_pattern(raw: &str) -> String {
    let mut pattern = raw.replace('\\', "/");
    while let Some(rest) = pattern.strip_prefix("./") {
        pattern = rest.to_string();
    }
    pattern
}

fn run_glob(
    root: &Path,
    walk_root: &Path,
    matcher: &Regex,
    absolute: bool,
    cancel: &CancellationToken,
) -> ToolResult {
    if cancel.is_cancelled() {
        return ToolResult::error_kind(ErrorKind::Cancelled, "glob cancelled");
    }
    let mut matches: Vec<PathBuf> = Vec::new();
    let walker = WalkBuilder::new(walk_root)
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
            if entry.file_type().is_some_and(|ft| ft.is_dir()) && entry.file_name() == ".git" {
                return false;
            }
            true
        })
        .build();
    for entry in walker {
        if cancel.is_cancelled() {
            return ToolResult::error_kind(ErrorKind::Cancelled, "glob cancelled");
        }
        let Ok(entry) = entry else {
            continue;
        };
        if !entry.file_type().is_some_and(|ft| ft.is_file()) {
            continue;
        }
        let path = entry.into_path();
        let candidate = if absolute {
            path.to_string_lossy().replace('\\', "/")
        } else {
            path.strip_prefix(walk_root)
                .unwrap_or(path.as_path())
                .to_string_lossy()
                .replace('\\', "/")
        };
        if matcher.is_match(&candidate) {
            matches.push(path);
        }
    }
    matches.sort();
    if matches.is_empty() {
        return ToolResult::text("no matches");
    }
    let total = matches.len();
    let max_matches = total.min(MAX_MATCHES);
    let mut output = String::new();
    let mut shown = 0usize;
    let mut byte_truncated = false;
    for path in &matches[..max_matches] {
        let display = display_path(root, path);
        let separator = usize::from(!output.is_empty());
        if output.len() + separator + display.len() > MAX_OUTPUT_BYTES {
            byte_truncated = true;
            if shown == 0 {
                output.push_str(&truncate_to_bytes(&display, MAX_OUTPUT_BYTES));
                shown = 1;
            }
            break;
        }
        if separator == 1 {
            output.push('\n');
        }
        output.push_str(&display);
        shown += 1;
    }
    if total > MAX_MATCHES || byte_truncated {
        let remaining = total - shown;
        output.push_str(&format!(
            "\n... ({remaining} more matches; output truncated)"
        ));
    }
    ToolResult::text(output)
}

#[derive(Debug, Deserialize, JsonSchema)]
struct GlobArgs {
    #[schemars(description = "Glob pattern to match files against, e.g. `**/*.rs`")]
    pattern: String,
    #[schemars(description = "Directory to search in (defaults to the workspace root)")]
    path: Option<String>,
}

pub struct GlobTool {
    root: PathBuf,
}

impl GlobTool {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }
}

#[async_trait]
impl Tool for GlobTool {
    fn name(&self) -> &str {
        "glob"
    }

    fn description(&self) -> &str {
        "Find files matching a glob pattern, returning paths relative to the workspace root."
    }

    fn parameters(&self) -> serde_json::Value {
        schema_for::<GlobArgs>()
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
        let args = match parse_tool_args::<GlobArgs>(args) {
            Ok(args) => args,
            Err(err) => return err,
        };
        if ctx.is_cancelled() {
            return ToolResult::error_kind(ErrorKind::Cancelled, "glob cancelled");
        }
        let root = self.root.clone();
        let base = match &args.path {
            Some(path) => resolve_path(&root, path),
            None => root.clone(),
        };
        let absolute = Path::new(&args.pattern).is_absolute();
        let (walk_root, pattern) = if absolute {
            (
                absolute_walk_root(&args.pattern),
                normalize_pattern(&args.pattern),
            )
        } else {
            (base, normalize_pattern(&args.pattern))
        };
        let regex_source = match glob_to_regex(&pattern) {
            Ok(source) => source,
            Err(err) => return ToolResult::error(err),
        };
        let matcher = match Regex::new(&regex_source) {
            Ok(matcher) => matcher,
            Err(err) => return ToolResult::error(format!("invalid glob pattern: {err}")),
        };
        let cancel = ctx.cancel;
        match tokio::task::spawn_blocking(move || {
            run_glob(&root, &walk_root, &matcher, absolute, &cancel)
        })
        .await
        {
            Ok(result) => result,
            Err(err) => ToolResult::error(format!("glob task failed: {err}")),
        }
    }
}
