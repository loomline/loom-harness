//! Storage-agnostic context handles and paginated artifact reading.

use std::collections::HashSet;
use std::fmt;

use loom_core::ArtifactRef;
use loom_core::error::{ErrorKind, LoomError};
use loom_core::message::{ContentBlock, ContextTrust, MediaSource, Role};
use serde::{Deserialize, Serialize};

use crate::{Artifact, BlobStore, sha256_hex};

/// Default byte limit per page when reading externalized artifacts or session entries.
pub const DEFAULT_CONTEXT_READ_PAGE_BYTES: usize = 16 * 1024;

/// Maximum raw blob size loaded into memory for SHA-256 verification and
/// text decoding (16 MiB) so corrupted or huge blobs cannot OOM a host.
pub const MAX_ARTIFACT_READ_BYTES: usize = 16 * 1024 * 1024;

/// Unified, storage-agnostic handle pointing to recoverable context stored in
/// either a [`BlobStore`] or a session log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ContextHandle {
    Artifact {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        location: Option<String>,
        bytes: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        chars: Option<usize>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        lines: Option<usize>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        media_type: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        trust: Option<ContextTrust>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        entry_id: Option<String>,
    },
    SessionEntry {
        entry_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        role: Option<Role>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bytes: Option<usize>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        trust: Option<ContextTrust>,
    },
}

impl ContextHandle {
    /// Canonical handle string: `blob:<sha256>` or `entry:<entry_id>`.
    pub fn canonical_ref(&self) -> String {
        match self {
            Self::Artifact { id, .. } => format!("blob:{}", id.to_ascii_lowercase()),
            Self::SessionEntry { entry_id, .. } => format!("entry:{entry_id}"),
        }
    }
}

/// Parsed canonical reference to a content-addressed blob or a session entry.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", content = "id", rename_all = "snake_case")]
pub enum ContextHandleRef {
    Blob(String),
    SessionEntry(String),
}

impl ContextHandleRef {
    pub fn canonical(&self) -> String {
        match self {
            Self::Blob(id) => format!("blob:{id}"),
            Self::SessionEntry(id) => format!("entry:{id}"),
        }
    }
}

impl fmt::Display for ContextHandleRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Blob(id) => write!(f, "blob:{id}"),
            Self::SessionEntry(id) => write!(f, "entry:{id}"),
        }
    }
}

/// Validate and normalize a 64-character hexadecimal SHA-256 blob identifier.
pub fn normalize_blob_id(blob_id: &str) -> Result<String, LoomError> {
    let trimmed = blob_id.trim();
    if trimmed.len() == 64 && trimmed.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        Ok(trimmed.to_ascii_lowercase())
    } else {
        Err(LoomError::new(
            ErrorKind::InvalidRequest,
            format!("invalid blob id {blob_id:?}: expected 64 hex characters"),
        ))
    }
}

/// Parse a canonical context handle string (`blob:<64-hex>` or `entry:<id>`).
pub fn parse_context_handle_ref(raw: &str) -> Result<ContextHandleRef, LoomError> {
    let trimmed = raw.trim();
    if let Some(id) = trimmed.strip_prefix("blob:") {
        let normalized = normalize_blob_id(id).map_err(|_| {
            LoomError::new(
                ErrorKind::InvalidRequest,
                format!("invalid blob handle {raw:?}: expected blob:<64-hex>"),
            )
        })?;
        return Ok(ContextHandleRef::Blob(normalized));
    }
    if let Some(entry_id) = trimmed.strip_prefix("entry:") {
        if entry_id.is_empty() || entry_id.chars().any(char::is_whitespace) {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                format!(
                    "invalid entry handle {raw:?}: entry id must be non-empty without whitespace"
                ),
            ));
        }
        return Ok(ContextHandleRef::SessionEntry(entry_id.to_string()));
    }
    Err(LoomError::new(
        ErrorKind::InvalidRequest,
        format!("unsupported context handle {raw:?}: expected blob:<sha256> or entry:<id>"),
    ))
}

fn has_prefix_boundary(text: &str, start: usize) -> bool {
    if start == 0 {
        return true;
    }
    let Some(prev) = text[..start].chars().next_back() else {
        return true;
    };
    !(prev.is_ascii_alphanumeric() || prev == '_' || prev == '-')
}

fn is_entry_id_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.')
}

/// Extract all valid `blob:<64-hex>` and `entry:<id>` handles from arbitrary
/// text in first-seen order without duplicates.
pub fn extract_context_handle_refs(text: &str) -> Vec<ContextHandleRef> {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut out = Vec::new();
    let mut seen: HashSet<ContextHandleRef> = HashSet::new();
    let mut idx = 0;

    while idx < len {
        if bytes[idx..].starts_with(b"blob:") && has_prefix_boundary(text, idx) {
            let id_start = idx + 5;
            let id_end = id_start + 64;
            if id_end <= len
                && bytes[id_start..id_end]
                    .iter()
                    .all(|byte| byte.is_ascii_hexdigit())
                && !bytes
                    .get(id_end)
                    .is_some_and(|byte| byte.is_ascii_alphanumeric())
            {
                let id = text[id_start..id_end].to_ascii_lowercase();
                let handle = ContextHandleRef::Blob(id);
                if seen.insert(handle.clone()) {
                    out.push(handle);
                }
                idx = id_end;
                continue;
            }
        } else if bytes[idx..].starts_with(b"entry:") && has_prefix_boundary(text, idx) {
            let id_start = idx + 6;
            let mut id_end = id_start;
            while id_end < len && is_entry_id_byte(bytes[id_end]) {
                id_end += 1;
            }
            let raw_id = text[id_start..id_end].trim_end_matches('.');
            if !raw_id.is_empty() {
                let handle = ContextHandleRef::SessionEntry(raw_id.to_string());
                if seen.insert(handle.clone()) {
                    out.push(handle);
                }
                idx = id_start + raw_id.len();
                continue;
            }
        }
        idx += 1;
    }

    out
}

/// Snap `index` down to the nearest valid UTF-8 character boundary in `text`.
pub fn floor_char_boundary(text: &str, index: usize) -> usize {
    let mut pos = index.min(text.len());
    while pos > 0 && !text.is_char_boundary(pos) {
        pos -= 1;
    }
    pos
}

/// Paginate UTF-8 `text` by byte `(offset, limit)`, snapping safely to UTF-8
/// character boundaries and guaranteeing forward progress even when `limit` is
/// smaller than the next multi-byte character.
///
/// Returns `(slice, snapped_offset, next_offset, total_bytes, has_more)`.
pub fn paginate_utf8(
    text: &str,
    offset: usize,
    limit: usize,
) -> (String, usize, Option<usize>, usize, bool) {
    let effective_limit = if limit == 0 {
        DEFAULT_CONTEXT_READ_PAGE_BYTES
    } else {
        limit
    };
    let total_bytes = text.len();
    let start = floor_char_boundary(text, offset);
    if start >= total_bytes {
        return (String::new(), start, None, total_bytes, false);
    }
    let raw_end = start.saturating_add(effective_limit).min(total_bytes);
    let mut end = floor_char_boundary(text, raw_end);
    if end == start
        && let Some(ch) = text[start..].chars().next()
    {
        end = start + ch.len_utf8();
    }
    let has_more = end < total_bytes;
    let next_offset = has_more.then_some(end);
    (
        text[start..end].to_string(),
        start,
        next_offset,
        total_bytes,
        has_more,
    )
}

/// One UTF-8 page read from a verified content-addressed artifact blob.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactPage {
    pub handle: String,
    pub content: String,
    pub offset: usize,
    pub next_offset: Option<usize>,
    pub total_bytes: usize,
    pub has_more: bool,
    pub verified_sha256: String,
}

fn render_content_blocks(blocks: &[ContentBlock], parts: &mut Vec<String>) {
    for block in blocks {
        match block {
            ContentBlock::Text { text } => {
                if !text.is_empty() {
                    parts.push(text.clone());
                }
            }
            ContentBlock::Hint { hint } => {
                if !hint.is_empty() {
                    parts.push(hint.clone());
                }
            }
            ContentBlock::Thinking { thinking, .. } => {
                if !thinking.is_empty() {
                    parts.push(thinking.clone());
                }
            }
            ContentBlock::ToolCall {
                name, arguments, ..
            } => {
                parts.push(format!("[tool_call:{name}] {arguments}"));
            }
            ContentBlock::ToolResult { content, .. } => {
                render_content_blocks(content, parts);
            }
            ContentBlock::Custom { kind, data } => {
                parts.push(format!("[custom:{kind}] {data}"));
            }
            ContentBlock::Media {
                kind,
                media_type,
                source,
                name,
            } => {
                let source_label = match source {
                    MediaSource::Artifact(reference) => {
                        format!("blob:{}", reference.id.to_ascii_lowercase())
                    }
                    MediaSource::Url { url } => url.clone(),
                    MediaSource::Base64 { data } => format!("base64({} bytes)", data.len()),
                };
                match name.as_deref() {
                    Some(name) if !name.is_empty() => parts.push(format!(
                        "[media:{kind:?} {media_type} name={name} source={source_label}]"
                    )),
                    _ => parts.push(format!(
                        "[media:{kind:?} {media_type} source={source_label}]"
                    )),
                }
            }
        }
    }
}

fn decode_artifact_text(raw_bytes: &[u8], blob_id: &str) -> Result<String, LoomError> {
    if let Ok(artifact) = serde_json::from_slice::<Artifact>(raw_bytes) {
        let mut parts = Vec::new();
        render_content_blocks(&artifact.content, &mut parts);
        return Ok(parts.join("\n"));
    }
    String::from_utf8(raw_bytes.to_vec()).map_err(|_| {
        LoomError::new(
            ErrorKind::InvalidRequest,
            format!("artifact blob:{blob_id} is binary and cannot be read as UTF-8 text"),
        )
    })
}

/// Read a UTF-8 page from `store` for `blob_id`, verifying the full stored
/// payload's SHA-256 digest against `blob_id` before decoding or returning text.
///
/// If the stored payload is a serialized [`Artifact`] JSON envelope, its content
/// blocks are rendered into readable text; otherwise plain UTF-8 text blobs are
/// paginated directly. Non-UTF-8 binary blobs and digest mismatches fail closed.
pub async fn read_artifact_page(
    store: &dyn BlobStore,
    blob_id: &str,
    offset: usize,
    limit: usize,
) -> Result<ArtifactPage, LoomError> {
    let normalized = normalize_blob_id(blob_id)?;
    let artifact_ref = ArtifactRef {
        id: normalized.clone(),
        location: String::new(),
        bytes: 0,
        sha256: Some(normalized.clone()),
    };

    let stored_len = store.len(&artifact_ref).await?;
    if stored_len > MAX_ARTIFACT_READ_BYTES as u64 {
        return Err(LoomError::new(
            ErrorKind::InvalidRequest,
            format!(
                "artifact blob:{normalized} exceeds maximum readable size ({stored_len} > {MAX_ARTIFACT_READ_BYTES} bytes)"
            ),
        ));
    }

    let raw_bytes = store.read(&artifact_ref, 0, stored_len as usize).await?;
    if raw_bytes.len() as u64 != stored_len {
        return Err(LoomError::session(format!(
            "artifact read length mismatch for blob:{normalized}: expected {stored_len} bytes, read {}",
            raw_bytes.len()
        )));
    }

    let actual_sha256 = sha256_hex(&raw_bytes);
    if actual_sha256 != normalized {
        return Err(LoomError::session(format!(
            "artifact digest mismatch for blob:{normalized}: expected {normalized}, got {actual_sha256}"
        )));
    }

    let rendered = decode_artifact_text(&raw_bytes, &normalized)?;
    let (content, snapped_offset, next_offset, total_bytes, has_more) =
        paginate_utf8(&rendered, offset, limit);

    Ok(ArtifactPage {
        handle: format!("blob:{normalized}"),
        content,
        offset: snapped_offset,
        next_offset,
        total_bytes,
        has_more,
        verified_sha256: actual_sha256,
    })
}
