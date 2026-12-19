use std::path::PathBuf;

use async_trait::async_trait;
use loom_core::{
    ExecutionMode, Tool, ToolAnnotations, ToolContext, ToolResult, parse_tool_args, schema_for,
};
use schemars::JsonSchema;
use serde::Deserialize;

use super::file_lock::with_file_mutation_lock;
use super::resolve_path;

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

/// Apply replacements matched on LF-normalized text back to the original body.
/// Only CRLF changes byte length when normalizing, so mapping a normalized
/// offset to the original adds the number of CRLFs before it. Untouched ranges
/// keep their original bytes and line endings; inserted line breaks take the
/// line ending of the line where the replaced range starts.
fn apply_replacements_to_original(original: &str, replacements: &[(usize, usize, &str)]) -> String {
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
    for &(match_index, match_length, new_text) in replacements {
        let start = to_original(match_index);
        push(&original[position..start], &mut output, &mut ends_with_cr);
        let ending = line_ending_at(original, start);
        let replacement = if ending == "\n" {
            new_text.to_string()
        } else {
            new_text.replace('\n', ending)
        };
        push(&replacement, &mut output, &mut ends_with_cr);
        position = to_original(match_index + match_length);
    }
    push(&original[position..], &mut output, &mut ends_with_cr);
    output
}

#[derive(Debug, Deserialize, JsonSchema)]
struct EditArgs {
    #[schemars(
        description = "Path of the file to edit (relative to the workspace root or absolute)"
    )]
    path: String,
    #[schemars(description = "Exact text to find in the file")]
    old_string: String,
    #[schemars(description = "Text to replace old_string with")]
    new_string: String,
    #[schemars(description = "Replace every occurrence instead of requiring a unique match")]
    replace_all: Option<bool>,
}

pub struct EditTool {
    root: PathBuf,
}

impl EditTool {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }
}

#[async_trait]
impl Tool for EditTool {
    fn name(&self) -> &str {
        "edit"
    }

    fn description(&self) -> &str {
        "Replace an exact string in a file. Fails if the match is ambiguous unless replace_all is set."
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

    async fn execute(&self, args: serde_json::Value, _ctx: ToolContext) -> ToolResult {
        let args = match parse_tool_args::<EditArgs>(args) {
            Ok(args) => args,
            Err(err) => return err,
        };
        let full_path = resolve_path(&self.root, &args.path);
        with_file_mutation_lock(&full_path, async {
        let path = &args.path;
        let content = match std::fs::read_to_string(&full_path) {
            Ok(content) => content,
            Err(err) => return ToolResult::error(format!("failed to read {path}: {err}")),
        };
        if args.old_string.is_empty() {
            return ToolResult::error("old_string must not be empty");
        }
        let (has_bom, body) = match content.strip_prefix(UTF8_BOM) {
            Some(rest) => (true, rest),
            None => (false, content.as_str()),
        };
        let normalized_content = normalize_newlines(body);
        let old_string = normalize_newlines(&args.old_string);
        let new_string = normalize_newlines(&args.new_string);
        if old_string.is_empty() {
            return ToolResult::error("old_string must not be empty");
        }
        if old_string == new_string {
            return ToolResult::error("old_string and new_string are identical");
        }
        let matches: Vec<usize> = normalized_content
            .match_indices(&old_string)
            .map(|(index, _)| index)
            .collect();
        let count = matches.len();
        if count == 0 {
            return ToolResult::error(format!("old_string not found in {path}"));
        }
        let replace_all = args.replace_all == Some(true);
        if count > 1 && !replace_all {
            return ToolResult::error(format!(
                "old_string appears {count} times in {path}; provide more context or set replace_all"
            ));
        }
        let match_offsets: &[usize] = if replace_all { &matches } else { &matches[..1] };
        let replacements: Vec<(usize, usize, &str)> = match_offsets
            .iter()
            .map(|&index| (index, old_string.len(), new_string.as_str()))
            .collect();
        let replacements_count = replacements.len();
        let updated_body = apply_replacements_to_original(body, &replacements);
        let updated = if has_bom {
            format!("{UTF8_BOM}{updated_body}")
        } else {
            updated_body
        };
        if let Err(err) = std::fs::write(&full_path, updated.as_bytes()) {
            return ToolResult::error(format!("failed to write {path}: {err}"));
        }
        ToolResult::text(format!(
            "edited {path} ({replacements_count} replacement(s))"
        ))
        })
        .await
    }
}
