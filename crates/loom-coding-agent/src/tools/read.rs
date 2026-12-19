use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use loom_core::{
    ContentBlock, ErrorKind, ExecutionMode, MediaKind, MediaSource, Tool, ToolAnnotations,
    ToolContext, ToolResult, parse_tool_args, schema_for,
};
use schemars::JsonSchema;
use serde::Deserialize;

use super::resolve_path;
use crate::config::DEFAULT_READ_MAX_IMAGE_BYTES;

const DEFAULT_LIMIT: u64 = 2000;
pub const DEFAULT_MAX_BYTES: usize = 50 * 1024;

#[derive(Debug, Deserialize, JsonSchema)]
struct ReadArgs {
    #[schemars(
        description = "Path of the file to read (relative to the workspace root or absolute)"
    )]
    path: String,
    #[schemars(description = "1-based line number to start reading from (default 1)")]
    offset: Option<u64>,
    #[schemars(description = "Maximum number of lines to read (default 2000)")]
    limit: Option<u64>,
}

pub struct ReadTool {
    root: PathBuf,
    max_image_bytes: usize,
}

impl ReadTool {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self::with_max_image_bytes(root, DEFAULT_READ_MAX_IMAGE_BYTES)
    }

    pub fn with_max_image_bytes(root: impl Into<PathBuf>, max_image_bytes: usize) -> Self {
        Self {
            root: root.into(),
            max_image_bytes,
        }
    }
}

fn magic_media_type(path: &Path) -> Option<&'static str> {
    let mut file = File::open(path).ok()?;
    let mut header = [0u8; 12];
    let read = file.read(&mut header).ok()?;
    let header = &header[..read];
    if header.starts_with(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]) {
        return Some("image/png");
    }
    if header.starts_with(&[0xff, 0xd8, 0xff]) {
        return Some("image/jpeg");
    }
    if header.starts_with(b"GIF87a") || header.starts_with(b"GIF89a") {
        return Some("image/gif");
    }
    if header.len() >= 12 && &header[0..4] == b"RIFF" && &header[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    None
}

/// Image media type for a path: only a recognised content signature counts as
/// an image, so empty or bogus files with an image extension are read as text
/// instead of being sent to the provider as invalid media.
fn detect_image_media_type(path: &Path) -> Option<&'static str> {
    magic_media_type(path)
}

fn read_image(full_path: &Path, args_path: &str, max_image_bytes: usize) -> Option<ToolResult> {
    let media_type = detect_image_media_type(full_path)?;
    let metadata = match std::fs::metadata(full_path) {
        Ok(metadata) => metadata,
        Err(err) => {
            return Some(ToolResult::error(format!(
                "failed to read {args_path}: {err}"
            )));
        }
    };
    if metadata.len() > max_image_bytes as u64 {
        return Some(ToolResult::error_kind(
            ErrorKind::ToolError,
            format!(
                "image {args_path} exceeds maximum size of {max_image_bytes} bytes ({} bytes)",
                metadata.len()
            ),
        ));
    }
    let bytes = match std::fs::read(full_path) {
        Ok(bytes) => bytes,
        Err(err) => {
            return Some(ToolResult::error(format!(
                "failed to read {args_path}: {err}"
            )));
        }
    };
    let name = full_path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned());
    Some(ToolResult {
        content: vec![ContentBlock::Media {
            kind: MediaKind::Image,
            media_type: media_type.to_string(),
            source: MediaSource::Base64 {
                data: STANDARD.encode(&bytes),
            },
            name,
        }],
        is_error: false,
        error: None,
        structured_output: None,
    })
}

#[async_trait]
impl Tool for ReadTool {
    fn name(&self) -> &str {
        "read"
    }

    fn description(&self) -> &str {
        "Read a file and return its contents with 1-based line numbers. Supports offset and limit for pagination. Image files are returned as image attachments."
    }

    fn parameters(&self) -> serde_json::Value {
        schema_for::<ReadArgs>()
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
        let args = match parse_tool_args::<ReadArgs>(args) {
            Ok(args) => args,
            Err(err) => return err,
        };
        let full_path = resolve_path(&self.root, &args.path);
        if let Some(result) = read_image(&full_path, &args.path, self.max_image_bytes) {
            return result;
        }
        let content = match std::fs::read_to_string(&full_path) {
            Ok(content) => content,
            Err(err) => {
                let path = &args.path;
                return ToolResult::error(format!("failed to read {path}: {err}"));
            }
        };

        // Keep displayed line 1 identical to the text edit matches against:
        // edit strips a UTF-8 BOM before matching and restores it on write.
        let content = content.strip_prefix('\u{feff}').unwrap_or(&content);
        let lines: Vec<&str> = content.lines().collect();
        let total = lines.len();
        let offset = args.offset.unwrap_or(1).max(1) as usize;
        if offset > total && !(total == 0 && offset == 1) {
            return ToolResult::error(format!(
                "offset {offset} is beyond end of file ({total} lines total)"
            ));
        }
        let limit = args.limit.unwrap_or(DEFAULT_LIMIT).min(DEFAULT_LIMIT) as usize;
        let start = offset.saturating_sub(1).min(total);
        let end = start.saturating_add(limit).min(total);
        let mut output_lines: Vec<String> = Vec::new();
        let mut used_bytes = 0usize;
        let mut byte_truncated = false;
        let mut first_line_truncated = false;
        for (index, line) in lines[start..end].iter().enumerate() {
            let line_no = start + index + 1;
            let numbered = format!("{line_no}: {line}");
            let separator = usize::from(!output_lines.is_empty());
            if used_bytes + separator + numbered.len() > DEFAULT_MAX_BYTES {
                if output_lines.is_empty() {
                    output_lines.push(truncate_to_bytes(&numbered, DEFAULT_MAX_BYTES));
                    first_line_truncated = true;
                }
                byte_truncated = true;
                break;
            }
            used_bytes += separator + numbered.len();
            output_lines.push(numbered);
        }
        let shown = output_lines.len();
        let consumed_lines = if first_line_truncated {
            shown.saturating_sub(1)
        } else {
            shown
        };
        let remaining = total - (start + consumed_lines);
        let mut output = output_lines.join("\n");
        if byte_truncated {
            if first_line_truncated {
                output.push_str(&format!(
                    "\n... (truncated: line {offset} exceeds the {DEFAULT_MAX_BYTES} byte limit; use bash or grep to view the rest)"
                ));
            } else {
                let next_offset = start + shown + 1;
                output.push_str(&format!(
                    "\n... ({remaining} more lines; output truncated at {DEFAULT_MAX_BYTES} bytes, continue with offset={next_offset})"
                ));
            }
        } else if remaining > 0 {
            let next_offset = start + consumed_lines + 1;
            output.push_str(&format!(
                "\n... ({remaining} more lines; continue with offset={next_offset})"
            ));
        }
        ToolResult::text(output)
    }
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
