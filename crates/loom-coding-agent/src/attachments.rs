use std::path::Path;

use loom_artifacts::BlobStore;
use loom_core::{AgentInput, ContentBlock, MediaKind, MediaSource};

/// Attachments are buffered fully before hashing into the blob store, so cap
/// each file to bound memory use from a single `@path` token.
pub const MAX_ATTACHMENT_BYTES: usize = 20 * 1024 * 1024;

fn attachment_media_type(path: &Path) -> Option<(MediaKind, &'static str)> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    match ext.as_str() {
        "png" => Some((MediaKind::Image, "image/png")),
        "jpg" | "jpeg" => Some((MediaKind::Image, "image/jpeg")),
        "gif" => Some((MediaKind::Image, "image/gif")),
        "webp" => Some((MediaKind::Image, "image/webp")),
        "pdf" => Some((MediaKind::File, "application/pdf")),
        _ => None,
    }
}

fn resolve_attachment_path(workspace: &Path, raw: &str) -> std::path::PathBuf {
    let candidate = Path::new(raw);
    if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        workspace.join(candidate)
    }
}

/// Byte ranges of whitespace-delimited tokens in `line`.
fn token_spans(line: &str) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    let mut start: Option<usize> = None;
    for (index, ch) in line.char_indices() {
        if ch.is_whitespace() {
            if let Some(token_start) = start.take() {
                spans.push((token_start, index));
            }
        } else if start.is_none() {
            start = Some(index);
        }
    }
    if let Some(token_start) = start {
        spans.push((token_start, line.len()));
    }
    spans
}

/// Read at most `max_bytes`, reporting an oversized file as `InvalidData` so
/// callers can distinguish it from an unreadable file.
fn read_bounded(path: &Path, max_bytes: usize) -> std::io::Result<Vec<u8>> {
    use std::io::Read as _;
    let mut file = std::fs::File::open(path)?;
    let mut bytes = Vec::new();
    file.by_ref()
        .take(
            u64::try_from(max_bytes)
                .unwrap_or(u64::MAX)
                .saturating_add(1),
        )
        .read_to_end(&mut bytes)?;
    if bytes.len() > max_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "file exceeds maximum attachment size",
        ));
    }
    Ok(bytes)
}

/// Builds a user turn from one REPL line, recognizing whitespace-delimited
/// `@<path>` tokens whose target exists and has a supported attachment type
/// (images and PDF). Attachments are stored in the content-addressed blob store
/// and referenced as `MediaSource::Artifact` blocks; the model-visible request
/// materializes them later in the media middleware. Unsupported or unreadable
/// tokens stay literal text. A line with no attachments yields the same single
/// text block as before. Successful attachment tokens are removed in place
/// while the remaining prompt text keeps its original whitespace.
pub async fn try_build_input(
    line: &str,
    workspace: &Path,
    store: &dyn BlobStore,
) -> Result<AgentInput, String> {
    let mut removals: Vec<(usize, usize)> = Vec::new();
    let mut media_blocks: Vec<ContentBlock> = Vec::new();

    for (start, end) in token_spans(line) {
        let token = &line[start..end];
        let Some(raw_path) = token.strip_prefix('@') else {
            continue;
        };
        if raw_path.is_empty() {
            continue;
        }
        let path = resolve_attachment_path(workspace, raw_path);
        let Some((kind, media_type)) = attachment_media_type(&path) else {
            continue;
        };
        let metadata = match std::fs::metadata(&path) {
            Ok(metadata) if metadata.is_file() => metadata,
            _ => continue,
        };
        if metadata.len() > MAX_ATTACHMENT_BYTES as u64 {
            return Err(format!(
                "attachment `{raw_path}` exceeds maximum size of {MAX_ATTACHMENT_BYTES} bytes ({} bytes)",
                metadata.len()
            ));
        }
        let bytes = match read_bounded(&path, MAX_ATTACHMENT_BYTES) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::InvalidData => {
                return Err(format!(
                    "attachment `{raw_path}` exceeds maximum size of {MAX_ATTACHMENT_BYTES} bytes"
                ));
            }
            Err(_) => continue,
        };
        let (bytes, media_type) = if kind == MediaKind::Image {
            let processed = loom_tools::image::process_image_bytes(
                &bytes,
                None,
                &loom_tools::image::ImageProcessingConfig::default(),
            )
            .map_err(|err| format!("attachment `{raw_path}`: {err}"))?;
            (processed.bytes, processed.media_type)
        } else {
            (bytes, media_type.to_string())
        };
        let artifact = match store.put(bytes).await {
            Ok(artifact) => artifact,
            Err(_) => continue,
        };
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned());
        media_blocks.push(ContentBlock::Media {
            kind,
            media_type,
            source: MediaSource::Artifact(artifact),
            name,
        });
        let mut removal_end = end;
        if let Some(ch) = line[end..].chars().next()
            && ch.is_whitespace()
        {
            removal_end += ch.len_utf8();
        }
        removals.push((start, removal_end));
    }

    if media_blocks.is_empty() {
        return Ok(AgentInput::text(line.trim()));
    }
    let mut text = String::with_capacity(line.len());
    let mut cursor = 0;
    for (start, end) in removals {
        text.push_str(&line[cursor..start]);
        cursor = end;
    }
    text.push_str(&line[cursor..]);
    let mut content = Vec::new();
    let text = text.trim();
    if !text.is_empty() {
        content.push(ContentBlock::text(text));
    }
    content.extend(media_blocks);
    Ok(AgentInput::new(content))
}

pub async fn build_input(line: &str, workspace: &Path, store: &dyn BlobStore) -> AgentInput {
    match try_build_input(line, workspace, store).await {
        Ok(input) => input,
        Err(error) => AgentInput::text(format!("error: {error}")),
    }
}

/// App-server attachment processor for `loom-coding-agent`.
///
/// Normalizes uploaded images (magic-byte sniffing, corrupt/spoof rejection,
/// `<=2048px` downscaling, `<=5 MiB` re-encoding) via
/// [`loom_tools::image::process_image_bytes`] and validates PDF headers while
/// rejecting unsupported MIME types before blobs reach the store.
#[derive(Debug, Clone, Default)]
pub struct CodingAttachmentProcessor;

impl CodingAttachmentProcessor {
    pub fn new() -> Self {
        Self
    }
}

impl loom_app_server::AttachmentProcessor for CodingAttachmentProcessor {
    fn process(
        &self,
        mime: &str,
        bytes: Vec<u8>,
    ) -> Result<loom_app_server::ProcessedAttachment, loom_protocol::jsonrpc::RpcError> {
        use loom_protocol::jsonrpc::RpcError;

        if bytes.is_empty() {
            return Err(RpcError::attachment_error("attachment must not be empty"));
        }
        let normalized = mime.trim().to_ascii_lowercase();
        match normalized.as_str() {
            "image/png" | "image/jpeg" | "image/gif" | "image/webp" => {
                let processed = loom_tools::image::process_image_bytes(
                    &bytes,
                    None,
                    &loom_tools::image::ImageProcessingConfig::default(),
                )
                .map_err(|err| RpcError::attachment_error(format!("invalid image: {err}")))?;
                Ok(loom_app_server::ProcessedAttachment {
                    mime: processed.media_type,
                    bytes: processed.bytes,
                })
            }
            "application/pdf" => {
                if !bytes.starts_with(b"%PDF-") {
                    return Err(RpcError::attachment_error(
                        "attachment content does not match declared media type application/pdf",
                    ));
                }
                Ok(loom_app_server::ProcessedAttachment {
                    mime: normalized,
                    bytes,
                })
            }
            _ => Err(RpcError::attachment_error(format!(
                "unsupported attachment media type: {mime}"
            ))),
        }
    }
}
