use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use loom_core::{
    ErrorKind, ExecutionMode, Tool, ToolAnnotations, ToolContext, ToolResult, parse_tool_args,
    schema_for,
};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::diff::build_edit_diff;
use crate::edit_match::{MatchedReplacement, match_hunk};
use crate::file_lock::with_file_mutation_lock_key;
use crate::fs::{FsBackend, FsWriteOptions, LocalFsBackend};
use crate::path::{display_path, resolve_path};

const UTF8_BOM: char = '\u{feff}';

/// Normalize CRLF and lone CR to LF so `old_string` from the read tool (which
/// strips CR) matches files with non-LF line endings.
fn normalize_newlines(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

/// Line ending of the line containing `offset`: its own LF or CRLF, or that of
/// the line before for an unterminated last line. A lone CR only counts in
/// files without any LF (classic Mac line endings); elsewhere it is more likely
/// a control character inside a line.
fn line_ending_at(content: &str, offset: usize) -> &'static str {
    let line_feed = match content.get(offset..).and_then(|rest| rest.find('\n')) {
        Some(index) => Some(offset + index),
        None => content[..offset].rfind('\n'),
    };
    match line_feed {
        Some(index) => {
            if index > 0 && content.as_bytes()[index - 1] == b'\r' {
                "\r\n"
            } else {
                "\n"
            }
        }
        None => {
            if content.contains('\r') {
                "\r"
            } else {
                "\n"
            }
        }
    }
}

/// Apply sorted, non-overlapping replacements matched on LF-normalized text
/// back to the original body. Untouched ranges keep their original bytes and
/// line endings; inserted line breaks take the line ending of the line where
/// the replaced range starts.
fn apply_replacements_to_original(original: &str, replacements: &[MatchedReplacement]) -> String {
    let mut crlf_before = 0usize;
    let mut next_crlf = original.find("\r\n");
    let mut to_original = |offset: usize| {
        while let Some(position) = next_crlf {
            if position - crlf_before < offset {
                crlf_before += 1;
                next_crlf = original[position + 2..]
                    .find("\r\n")
                    .map(|next| position + 2 + next);
            } else {
                break;
            }
        }
        offset + crlf_before
    };

    fn push(part: &str, output: &mut String, ends_with_cr: &mut bool) {
        if part.is_empty() {
            return;
        }
        // A CR before a seam and an LF after it would merge into one CRLF line
        // break; insert an LF so the written file keeps the same line breaks.
        if *ends_with_cr && part.starts_with('\n') {
            output.push('\n');
        }
        output.push_str(part);
        *ends_with_cr = part.ends_with('\r');
    }

    let mut output = String::with_capacity(original.len());
    let mut ends_with_cr = false;
    let mut position = 0;
    for item in replacements {
        let start = to_original(item.start);
        push(&original[position..start], &mut output, &mut ends_with_cr);
        let ending = line_ending_at(original, start);
        let replacement = if ending == "\n" {
            item.replacement.clone()
        } else {
            item.replacement.replace('\n', ending)
        };
        push(&replacement, &mut output, &mut ends_with_cr);
        position = to_original(item.end);
    }
    push(&original[position..], &mut output, &mut ends_with_cr);
    output
}

fn apply_replacements_to_normalized(
    normalized: &str,
    replacements: &[MatchedReplacement],
) -> String {
    let mut output = String::with_capacity(normalized.len());
    let mut position = 0usize;
    for item in replacements {
        output.push_str(&normalized[position..item.start]);
        output.push_str(&item.replacement);
        position = item.end;
    }
    output.push_str(&normalized[position..]);
    output
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct EditHunk {
    #[schemars(description = "Text to find in the original file")]
    pub old_string: String,
    #[schemars(description = "Text to replace old_string with")]
    pub new_string: String,
    #[schemars(description = "Replace every occurrence instead of requiring a unique match")]
    pub replace_all: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct EditArgs {
    #[schemars(
        description = "Path of the file to edit (relative to the workspace root or absolute)"
    )]
    path: String,
    #[schemars(description = "Text to find in the file (mutually exclusive with edits)")]
    old_string: Option<String>,
    #[schemars(description = "Text to replace old_string with (mutually exclusive with edits)")]
    new_string: Option<String>,
    #[schemars(description = "Replace every occurrence instead of requiring a unique match")]
    replace_all: Option<bool>,
    #[schemars(
        description = "Atomic list of non-overlapping edit hunks matched against the original file (mutually exclusive with old_string/new_string)"
    )]
    edits: Option<Vec<EditHunk>>,
}

struct NormalizedHunk {
    old_string: String,
    new_string: String,
    replace_all: bool,
}

fn resolve_hunks(args: &EditArgs) -> Result<Vec<NormalizedHunk>, String> {
    let has_single = args.old_string.is_some() || args.new_string.is_some();
    let has_edits = args.edits.is_some();
    if has_single && has_edits {
        return Err("provide either old_string/new_string or edits, not both".to_string());
    }
    if !has_single && !has_edits {
        return Err(
            "provide either old_string and new_string, or a non-empty edits list".to_string(),
        );
    }

    let raw_hunks = if let Some(edits) = &args.edits {
        if edits.is_empty() {
            return Err("edits must not be empty".to_string());
        }
        edits
            .iter()
            .map(|hunk| NormalizedHunk {
                old_string: normalize_newlines(&hunk.old_string),
                new_string: normalize_newlines(&hunk.new_string),
                replace_all: hunk.replace_all == Some(true),
            })
            .collect::<Vec<_>>()
    } else {
        let old = args
            .old_string
            .as_deref()
            .ok_or_else(|| "old_string is required when edits is omitted".to_string())?;
        let new = args
            .new_string
            .as_deref()
            .ok_or_else(|| "new_string is required when edits is omitted".to_string())?;
        vec![NormalizedHunk {
            old_string: normalize_newlines(old),
            new_string: normalize_newlines(new),
            replace_all: args.replace_all == Some(true),
        }]
    };

    for hunk in &raw_hunks {
        if hunk.old_string.is_empty() {
            return Err("old_string must not be empty".to_string());
        }
        if hunk.old_string == hunk.new_string {
            return Err("old_string and new_string are identical".to_string());
        }
    }
    Ok(raw_hunks)
}

pub struct EditTool {
    root: PathBuf,
    backend: Arc<dyn FsBackend>,
    confine_to_workspace: bool,
}

impl EditTool {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self::with_backend(root, Arc::new(LocalFsBackend::new()))
    }

    pub fn with_backend(root: impl Into<PathBuf>, backend: Arc<dyn FsBackend>) -> Self {
        Self {
            root: root.into(),
            backend,
            confine_to_workspace: false,
        }
    }

    /// Require every edit target (including explicit absolute paths) to
    /// resolve within the workspace root.
    pub fn with_workspace_confinement(mut self, confine: bool) -> Self {
        self.confine_to_workspace = confine;
        self
    }
}

#[async_trait]
impl Tool for EditTool {
    fn name(&self) -> &str {
        "edit"
    }

    fn description(&self) -> &str {
        "Replace text in a file using either a single old_string/new_string pair or an atomic edits array. Fails if any match is missing, ambiguous (unless replace_all is set), or overlapping."
    }

    fn parameters(&self) -> serde_json::Value {
        schema_for::<EditArgs>()
    }

    fn execution_mode(&self) -> ExecutionMode {
        ExecutionMode::Sequential
    }

    fn annotations(&self) -> ToolAnnotations {
        ToolAnnotations::default().with_file_edit_hint(true)
    }

    fn is_concurrency_safe(&self) -> bool {
        false
    }

    async fn execute(&self, args: serde_json::Value, ctx: ToolContext) -> ToolResult {
        let args = match parse_tool_args::<EditArgs>(args) {
            Ok(args) => args,
            Err(err) => return err,
        };
        if ctx.is_cancelled() {
            return ToolResult::error_kind(ErrorKind::Cancelled, "edit cancelled");
        }
        let hunks = match resolve_hunks(&args) {
            Ok(hunks) => hunks,
            Err(err) => return ToolResult::error(err),
        };
        let full_path = resolve_path(&self.root, &args.path);
        let root = self.root.clone();
        let confine = self.confine_to_workspace;
        let backend = Arc::clone(&self.backend);
        let key = backend.mutation_lock_key(&full_path).await;
        with_file_mutation_lock_key(key, async {
            let path = &args.path;
            let shown_path = display_path(&root, &full_path);
            let options = FsWriteOptions::new(root, path).with_workspace_confinement(confine);
            if let Err(err) = backend
                .verify_write_target(&full_path, &options, ctx.cancel.clone())
                .await
            {
                return ToolResult::error_kind(err.kind, err.message);
            }
            let bytes = match backend.read_bytes(&full_path, ctx.cancel.clone()).await {
                Ok(bytes) => bytes,
                Err(err) if err.kind == ErrorKind::Cancelled => {
                    return ToolResult::error_kind(err.kind, err.message);
                }
                Err(err) => {
                    return ToolResult::error_kind(
                        err.kind,
                        format!("failed to read {path}: {}", err.message),
                    );
                }
            };
            let content = match String::from_utf8(bytes) {
                Ok(content) => content,
                Err(err) => {
                    return ToolResult::error(format!("failed to read {path}: {err}"));
                }
            };
            let (has_bom, body) = match content.strip_prefix(UTF8_BOM) {
                Some(rest) => (true, rest),
                None => (false, content.as_str()),
            };
            let normalized_content = normalize_newlines(body);

            let mut all_replacements: Vec<MatchedReplacement> = Vec::new();
            let mut match_modes: Vec<String> = Vec::new();
            for hunk in &hunks {
                let matched = match match_hunk(
                    &normalized_content,
                    &hunk.old_string,
                    &hunk.new_string,
                    hunk.replace_all,
                    path,
                ) {
                    Ok(matched) => matched,
                    Err(err) => return ToolResult::error(err),
                };
                if let Some(first) = matched.first() {
                    match_modes.push(first.mode.as_str().to_string());
                }
                all_replacements.extend(matched);
            }

            all_replacements.sort_by_key(|item| (item.start, item.end));
            for pair in all_replacements.windows(2) {
                if pair[0].end > pair[1].start {
                    return ToolResult::error(format!(
                        "edit hunks overlap in {path}; aborting without modifying the file"
                    ));
                }
            }

            let replacements_count = all_replacements.len();
            let updated_display =
                apply_replacements_to_normalized(&normalized_content, &all_replacements);
            let updated_body = apply_replacements_to_original(body, &all_replacements);
            let updated = if has_bom {
                format!("{UTF8_BOM}{updated_body}")
            } else {
                updated_body
            };
            if let Err(err) = backend
                .write_atomic(&full_path, updated.as_bytes(), options, ctx.cancel)
                .await
            {
                return ToolResult::error_kind(err.kind, err.message);
            }

            let diff = build_edit_diff(
                &shown_path,
                &normalized_content,
                &updated_display,
                replacements_count,
                match_modes,
            );
            let structured = serde_json::to_value(&diff).ok();
            let mut result = ToolResult::text(format!(
                "edited {path} ({replacements_count} replacement(s))"
            ));
            if let Some(value) = structured {
                result = result.with_structured_output(value);
            }
            result
        })
        .await
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use loom_core::CancellationToken;
    use serde_json::json;
    use std::os::unix::fs::symlink;

    #[tokio::test]
    async fn edit_refuses_direct_symlink_and_symlink_escape() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let secret = outside.join("secret.txt");
        std::fs::write(&secret, "hello world").unwrap();

        symlink(&secret, ws.join("direct.txt")).unwrap();
        symlink(&outside, ws.join("escape_dir")).unwrap();

        let tool = EditTool::new(&ws);
        let ctx = || ToolContext {
            call_id: "c1".into(),
            tool_name: "edit".into(),
            cancel: CancellationToken::new(),
            ..Default::default()
        };

        let r1 = tool
            .execute(
                json!({"path": "direct.txt", "old_string": "hello", "new_string": "bye"}),
                ctx(),
            )
            .await;
        assert!(r1.is_error);
        assert_eq!(r1.error_kind_of(), Some(ErrorKind::Permission));
        assert_eq!(std::fs::read_to_string(&secret).unwrap(), "hello world");

        let r2 = tool
            .execute(
                json!({"path": "escape_dir/secret.txt", "old_string": "hello", "new_string": "bye"}),
                ctx(),
            )
            .await;
        assert!(r2.is_error);
        assert_eq!(r2.error_kind_of(), Some(ErrorKind::Permission));
        assert_eq!(std::fs::read_to_string(&secret).unwrap(), "hello world");
    }
}
