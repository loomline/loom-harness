use std::io::{BufRead, BufReader, Cursor, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use loom_core::{
    CancellationToken, ContentBlock, ErrorKind, ExecutionMode, MediaKind, MediaSource, Tool,
    ToolAnnotations, ToolContext, ToolResult, parse_tool_args, schema_for,
};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::fs::{FsBackend, LocalFsBackend};
use crate::image::{
    DEFAULT_READ_MAX_IMAGE_BASE64_BYTES, ImageProcessingConfig, detect_image_media_type,
    process_image_bytes,
};
use crate::path::{resolve_path, truncate_to_bytes};

const DEFAULT_LIMIT: u64 = 2000;
pub const DEFAULT_MAX_BYTES: usize = 50 * 1024;
const MAX_LINE_READ_BYTES: usize = DEFAULT_MAX_BYTES + 16;
const REMAINING_SCAN_BUDGET: usize = 1024 * 1024;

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
    backend: Arc<dyn FsBackend>,
    image_config: ImageProcessingConfig,
    confine_to_workspace: bool,
}

impl ReadTool {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self::with_backend_and_image_config(
            root,
            Arc::new(LocalFsBackend::new()),
            ImageProcessingConfig::default(),
        )
    }

    pub fn with_backend(root: impl Into<PathBuf>, backend: Arc<dyn FsBackend>) -> Self {
        Self::with_backend_and_image_config(root, backend, ImageProcessingConfig::default())
    }

    pub fn with_max_image_bytes(root: impl Into<PathBuf>, max_image_bytes: usize) -> Self {
        let default = ImageProcessingConfig::default();
        let config = ImageProcessingConfig {
            max_file_bytes: default.max_file_bytes.min(max_image_bytes),
            max_base64_bytes: max_image_bytes,
            ..default
        };
        Self::with_image_config(root, config)
    }

    pub fn with_image_config(
        root: impl Into<PathBuf>,
        image_config: ImageProcessingConfig,
    ) -> Self {
        Self::with_backend_and_image_config(root, Arc::new(LocalFsBackend::new()), image_config)
    }

    pub fn with_backend_and_image_config(
        root: impl Into<PathBuf>,
        backend: Arc<dyn FsBackend>,
        image_config: ImageProcessingConfig,
    ) -> Self {
        Self {
            root: root.into(),
            backend,
            image_config,
            confine_to_workspace: false,
        }
    }

    /// Require every read target (including explicit absolute paths) to
    /// resolve within the workspace root.
    pub fn with_workspace_confinement(mut self, confine: bool) -> Self {
        self.confine_to_workspace = confine;
        self
    }

    pub fn default_max_image_base64_bytes() -> usize {
        DEFAULT_READ_MAX_IMAGE_BASE64_BYTES
    }
}

fn process_image_result(
    bytes: &[u8],
    sniffed: &str,
    full_path: &Path,
    args_path: &str,
    image_config: &ImageProcessingConfig,
) -> ToolResult {
    if bytes.len() > image_config.max_file_bytes {
        return ToolResult::error_kind(
            ErrorKind::ToolError,
            format!(
                "image {args_path} exceeds maximum size of {} bytes ({} bytes)",
                image_config.max_file_bytes,
                bytes.len()
            ),
        );
    }
    let processed = match process_image_bytes(bytes, Some(sniffed), image_config) {
        Ok(processed) => processed,
        Err(err) => {
            return ToolResult::error_kind(
                ErrorKind::ToolError,
                format!("image {args_path}: {err}"),
            );
        }
    };
    let name = full_path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned());
    ToolResult {
        content: vec![ContentBlock::Media {
            kind: MediaKind::Image,
            media_type: processed.media_type,
            source: MediaSource::Base64 {
                data: STANDARD.encode(&processed.bytes),
            },
            name,
        }],
        is_error: false,
        synthetic: false,
        error: None,
        failure: None,
        structured_output: None,
    }
}

enum LineRead {
    Eof,
    Cancelled,
    Line { truncated: bool, raw_bytes: usize },
}

fn read_bounded_line<R: Read>(
    reader: &mut BufReader<R>,
    out: Option<&mut Vec<u8>>,
    max_keep: usize,
    cancel: &CancellationToken,
) -> std::io::Result<LineRead> {
    let mut out = out;
    if let Some(buf) = out.as_deref_mut() {
        buf.clear();
    }
    let mut saw_any = false;
    let mut truncated = false;
    let mut raw_bytes = 0usize;
    loop {
        if cancel.is_cancelled() {
            return Ok(LineRead::Cancelled);
        }
        let available = match reader.fill_buf() {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        };
        if available.is_empty() {
            return if saw_any {
                if let Some(buf) = out.as_deref_mut()
                    && !truncated
                    && buf.last() == Some(&b'\r')
                {
                    buf.pop();
                }
                Ok(LineRead::Line {
                    truncated,
                    raw_bytes,
                })
            } else {
                Ok(LineRead::Eof)
            };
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
        raw_bytes = raw_bytes.saturating_add(consume);
        if let Some(buf) = out.as_deref_mut() {
            if buf.len() < max_keep {
                let take = (max_keep - buf.len()).min(slice.len());
                buf.extend_from_slice(&slice[..take]);
                if take < slice.len() {
                    truncated = true;
                }
            } else if !slice.is_empty() {
                truncated = true;
            }
        }
        reader.consume(consume);
        if newline.is_some() {
            if let Some(buf) = out.as_deref_mut()
                && !truncated
                && buf.last() == Some(&b'\r')
            {
                buf.pop();
            }
            return Ok(LineRead::Line {
                truncated,
                raw_bytes,
            });
        }
    }
}

fn decode_line(bytes: &[u8], truncated: bool) -> Result<String, std::io::Error> {
    match std::str::from_utf8(bytes) {
        Ok(text) => Ok(text.to_string()),
        Err(err) if truncated && err.error_len().is_none() => {
            let valid = std::str::from_utf8(&bytes[..err.valid_up_to()])
                .expect("valid_up_to prefix is valid UTF-8");
            Ok(valid.to_string())
        }
        Err(err) => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("stream did not contain valid UTF-8: {err}"),
        )),
    }
}

fn scan_remaining_lines<R: Read>(
    reader: &mut BufReader<R>,
    initial_remaining: usize,
    cancel: &CancellationToken,
) -> std::io::Result<Option<Option<usize>>> {
    let mut remaining = initial_remaining;
    let mut scanned_bytes = 0usize;
    loop {
        if scanned_bytes >= REMAINING_SCAN_BUDGET {
            return Ok(Some(None));
        }
        match read_bounded_line(reader, None, 0, cancel)? {
            LineRead::Cancelled => return Ok(None),
            LineRead::Eof => return Ok(Some(Some(remaining))),
            LineRead::Line { raw_bytes, .. } => {
                remaining = remaining.saturating_add(1);
                scanned_bytes = scanned_bytes.saturating_add(raw_bytes);
            }
        }
    }
}

fn read_text_streaming<R: Read>(
    source: R,
    args_path: &str,
    offset: usize,
    limit: usize,
    cancel: &CancellationToken,
) -> ToolResult {
    if cancel.is_cancelled() {
        return ToolResult::error_kind(ErrorKind::Cancelled, "read cancelled");
    }
    let mut reader = BufReader::with_capacity(64 * 1024, source);
    let mut line_buf = Vec::new();
    let mut line_no = 0usize;

    // Skip lines before `offset` without retaining them in memory.
    while line_no + 1 < offset {
        match read_bounded_line(&mut reader, None, 0, cancel) {
            Ok(LineRead::Cancelled) => {
                return ToolResult::error_kind(ErrorKind::Cancelled, "read cancelled");
            }
            Ok(LineRead::Eof) => {
                return ToolResult::error(format!(
                    "offset {offset} is beyond end of file ({line_no} lines total)"
                ));
            }
            Ok(LineRead::Line { .. }) => {
                line_no += 1;
            }
            Err(err) => return ToolResult::error(format!("failed to read {args_path}: {err}")),
        }
    }

    let mut output_lines: Vec<String> = Vec::new();
    let mut used_bytes = 0usize;
    let mut byte_truncated = false;
    let mut first_line_truncated = false;
    let mut hit_eof = false;
    let mut already_read_beyond = false;

    while output_lines.len() < limit {
        match read_bounded_line(
            &mut reader,
            Some(&mut line_buf),
            MAX_LINE_READ_BYTES,
            cancel,
        ) {
            Ok(LineRead::Cancelled) => {
                return ToolResult::error_kind(ErrorKind::Cancelled, "read cancelled");
            }
            Ok(LineRead::Eof) => {
                hit_eof = true;
                break;
            }
            Ok(LineRead::Line { truncated, .. }) => {
                line_no += 1;
                // Keep displayed line 1 identical to the text edit matches
                // against: edit strips a UTF-8 BOM before matching.
                let slice = if line_no == 1 && line_buf.starts_with(&[0xef, 0xbb, 0xbf]) {
                    &line_buf[3..]
                } else {
                    line_buf.as_slice()
                };
                let line = match decode_line(slice, truncated) {
                    Ok(line) => line,
                    Err(err) => {
                        return ToolResult::error(format!("failed to read {args_path}: {err}"));
                    }
                };
                let numbered = format!("{line_no}: {line}");
                let separator = usize::from(!output_lines.is_empty());
                if truncated || used_bytes + separator + numbered.len() > DEFAULT_MAX_BYTES {
                    if output_lines.is_empty() {
                        output_lines.push(truncate_to_bytes(&numbered, DEFAULT_MAX_BYTES));
                        first_line_truncated = true;
                        byte_truncated = true;
                        break;
                    }
                    already_read_beyond = true;
                    byte_truncated = true;
                    break;
                }
                used_bytes += separator + numbered.len();
                output_lines.push(numbered);
            }
            Err(err) => return ToolResult::error(format!("failed to read {args_path}: {err}")),
        }
    }

    if output_lines.is_empty() && hit_eof && !(line_no == 0 && offset == 1) {
        return ToolResult::error(format!(
            "offset {offset} is beyond end of file ({line_no} lines total)"
        ));
    }

    let mut output = output_lines.join("\n");
    if first_line_truncated {
        output.push_str(&format!(
            "\n... (truncated: line {offset} exceeds the {DEFAULT_MAX_BYTES} byte limit; use bash or grep to view the rest)"
        ));
        return ToolResult::text(output);
    }

    if hit_eof {
        return ToolResult::text(output);
    }

    let initial_remaining = usize::from(already_read_beyond);
    let exact_remaining = match scan_remaining_lines(&mut reader, initial_remaining, cancel) {
        Ok(Some(count)) => count,
        Ok(None) => return ToolResult::error_kind(ErrorKind::Cancelled, "read cancelled"),
        Err(err) => return ToolResult::error(format!("failed to read {args_path}: {err}")),
    };
    let next_offset = offset + output_lines.len();
    if byte_truncated {
        match exact_remaining {
            Some(remaining) => output.push_str(&format!(
                "\n... ({remaining} more lines; output truncated at {DEFAULT_MAX_BYTES} bytes, continue with offset={next_offset})"
            )),
            None => output.push_str(&format!(
                "\n... (more lines; output truncated at {DEFAULT_MAX_BYTES} bytes, continue with offset={next_offset})"
            )),
        }
    } else if matches!(exact_remaining, Some(r) if r > 0) || exact_remaining.is_none() {
        match exact_remaining {
            Some(remaining) => output.push_str(&format!(
                "\n... ({remaining} more lines; continue with offset={next_offset})"
            )),
            None => output.push_str(&format!(
                "\n... (more lines; continue with offset={next_offset})"
            )),
        }
    }
    ToolResult::text(output)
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

    async fn execute(&self, args: serde_json::Value, ctx: ToolContext) -> ToolResult {
        let args = match parse_tool_args::<ReadArgs>(args) {
            Ok(args) => args,
            Err(err) => return err,
        };
        if ctx.is_cancelled() {
            return ToolResult::error_kind(ErrorKind::Cancelled, "read cancelled");
        }
        let full_path = resolve_path(&self.root, &args.path);
        let args_path = args.path;
        let image_config = self.image_config;
        let offset = args.offset.unwrap_or(1).max(1) as usize;
        let limit = args.limit.unwrap_or(DEFAULT_LIMIT).min(DEFAULT_LIMIT) as usize;
        let cancel = ctx.cancel;
        if self.confine_to_workspace
            && let Err(err) = self
                .backend
                .verify_read_target(&full_path, &self.root, &args_path, cancel.clone())
                .await
        {
            return ToolResult::error_kind(err.kind, err.message);
        }

        enum StreamReadResult {
            Image(&'static str),
            Done(Box<ToolResult>),
        }

        match self
            .backend
            .open_read_stream(&full_path, cancel.clone())
            .await
        {
            Ok(Some(mut reader)) => {
                let args_path_for_task = args_path.clone();
                let cancel_for_task = cancel.clone();
                let outcome = match tokio::task::spawn_blocking(move || {
                    if cancel_for_task.is_cancelled() {
                        return StreamReadResult::Done(Box::new(ToolResult::error_kind(
                            ErrorKind::Cancelled,
                            "read cancelled",
                        )));
                    }
                    let mut header = [0u8; 12];
                    let read = match reader.read(&mut header) {
                        Ok(n) => n,
                        Err(err) => {
                            return StreamReadResult::Done(Box::new(ToolResult::error(format!(
                                "failed to read {args_path_for_task}: {err}"
                            ))));
                        }
                    };
                    if let Some(sniffed) = detect_image_media_type(&header[..read]) {
                        return StreamReadResult::Image(sniffed);
                    }
                    let chained = Cursor::new(header[..read].to_vec()).chain(reader);
                    StreamReadResult::Done(Box::new(read_text_streaming(
                        chained,
                        &args_path_for_task,
                        offset,
                        limit,
                        &cancel_for_task,
                    )))
                })
                .await
                {
                    Ok(outcome) => outcome,
                    Err(err) => return ToolResult::error(format!("read task failed: {err}")),
                };
                match outcome {
                    StreamReadResult::Done(result) => *result,
                    StreamReadResult::Image(sniffed) => {
                        let metadata = match self.backend.metadata(&full_path, cancel.clone()).await
                        {
                            Ok(meta) => meta,
                            Err(err) if err.kind == ErrorKind::Cancelled => {
                                return ToolResult::error_kind(err.kind, err.message);
                            }
                            Err(err) => {
                                return ToolResult::error_kind(
                                    err.kind,
                                    format!("failed to read {args_path}: {}", err.message),
                                );
                            }
                        };
                        if metadata.len > image_config.max_file_bytes as u64 {
                            return ToolResult::error_kind(
                                ErrorKind::ToolError,
                                format!(
                                    "image {args_path} exceeds maximum size of {} bytes ({} bytes)",
                                    image_config.max_file_bytes, metadata.len
                                ),
                            );
                        }
                        let bytes = match self.backend.read_bytes(&full_path, cancel).await {
                            Ok(bytes) => bytes,
                            Err(err) if err.kind == ErrorKind::Cancelled => {
                                return ToolResult::error_kind(err.kind, err.message);
                            }
                            Err(err) => {
                                return ToolResult::error_kind(
                                    err.kind,
                                    format!("failed to read {args_path}: {}", err.message),
                                );
                            }
                        };
                        process_image_result(&bytes, sniffed, &full_path, &args_path, &image_config)
                    }
                }
            }
            Ok(None) => {
                let bytes = match self.backend.read_bytes(&full_path, cancel.clone()).await {
                    Ok(bytes) => bytes,
                    Err(err) if err.kind == ErrorKind::Cancelled => {
                        return ToolResult::error_kind(err.kind, err.message);
                    }
                    Err(err) => {
                        return ToolResult::error_kind(
                            err.kind,
                            format!("failed to read {args_path}: {}", err.message),
                        );
                    }
                };
                let sniff_len = bytes.len().min(12);
                if let Some(sniffed) = detect_image_media_type(&bytes[..sniff_len]) {
                    return process_image_result(
                        &bytes,
                        sniffed,
                        &full_path,
                        &args_path,
                        &image_config,
                    );
                }
                read_text_streaming(Cursor::new(bytes), &args_path, offset, limit, &cancel)
            }
            Err(err) if err.kind == ErrorKind::Cancelled => {
                ToolResult::error_kind(err.kind, err.message)
            }
            Err(err) => ToolResult::error_kind(
                err.kind,
                format!("failed to read {args_path}: {}", err.message),
            ),
        }
    }
}
