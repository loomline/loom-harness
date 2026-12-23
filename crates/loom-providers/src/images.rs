use loom_core::{
    ContentBlock, ErrorKind, ErrorPhase, LoomError, MediaKind, MediaSource, ModelRequest,
};

pub const ANTHROPIC_MAX_IMAGE_BYTES: usize = 5 * 1024 * 1024;
pub const OPENAI_MAX_IMAGE_BYTES: usize = 20 * 1024 * 1024;

const SUPPORTED_MEDIA_TYPES: &[&str] = &["image/png", "image/jpeg", "image/gif", "image/webp"];
const PDF_MEDIA_TYPE: &str = "application/pdf";

/// Per-adapter media constraints checked before any provider HTTP call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MediaLimits {
    pub max_image_bytes: usize,
    /// Anthropic accepts base64 PDF documents; the OpenAI chat-completions
    /// adapter does not accept file media.
    pub pdf_supported: bool,
}

pub const ANTHROPIC_MEDIA_LIMITS: MediaLimits = MediaLimits {
    max_image_bytes: ANTHROPIC_MAX_IMAGE_BYTES,
    pdf_supported: true,
};

pub const OPENAI_MEDIA_LIMITS: MediaLimits = MediaLimits {
    max_image_bytes: OPENAI_MAX_IMAGE_BYTES,
    pdf_supported: false,
};

fn unsupported(message: impl Into<String>) -> LoomError {
    LoomError::new(ErrorKind::UnsupportedMedia, message).with_phase(ErrorPhase::Setup)
}

/// Validate every media block in the request before any provider HTTP call,
/// using only an image byte limit (no PDF support).
pub fn validate_request_images(
    request: &ModelRequest,
    max_image_bytes: usize,
) -> Result<(), LoomError> {
    validate_request_media(
        request,
        MediaLimits {
            max_image_bytes,
            pdf_supported: false,
        },
    )
}

/// Validate every media block in the request: recursive through `ToolResult`
/// content because tools can surface screenshots inside nested results.
/// Rejects unsupported kinds/sources, unsupported image MIME types, malformed
/// base64, oversized images, invalid URLs, and unresolved `Artifact` sources
/// (which the app layer must resolve via a `BlobStore` first).
pub fn validate_request_media(
    request: &ModelRequest,
    limits: MediaLimits,
) -> Result<(), LoomError> {
    for message in request.all_messages() {
        validate_blocks(&message.content, limits)?;
    }
    Ok(())
}

fn validate_blocks(blocks: &[ContentBlock], limits: MediaLimits) -> Result<(), LoomError> {
    for block in blocks {
        match block {
            ContentBlock::Media {
                kind,
                media_type,
                source,
                ..
            } => validate_media(*kind, media_type, source, limits)?,
            ContentBlock::ToolResult { content, .. } => validate_blocks(content, limits)?,
            _ => {}
        }
    }
    Ok(())
}

fn validate_media(
    kind: MediaKind,
    media_type: &str,
    source: &MediaSource,
    limits: MediaLimits,
) -> Result<(), LoomError> {
    match source {
        MediaSource::Artifact(_) => Err(unsupported(format!(
            "unresolved media artifact for {media_type}; resolve artifacts before building a provider request"
        ))),
        MediaSource::Url { url } => {
            validate_kind(kind, media_type, limits)?;
            if kind == MediaKind::File {
                return Err(unsupported(format!(
                    "url-sourced file media is not supported ({media_type})"
                )));
            }
            if !is_valid_http_url(url) {
                return Err(unsupported(format!("invalid media url: {url}")));
            }
            Ok(())
        }
        MediaSource::Base64 { data } => {
            validate_kind(kind, media_type, limits)?;
            match kind {
                MediaKind::Image => validate_base64(data, Some(limits.max_image_bytes), "image"),
                _ => validate_base64(data, None, "media"),
            }
        }
    }
}

fn validate_kind(kind: MediaKind, media_type: &str, limits: MediaLimits) -> Result<(), LoomError> {
    match kind {
        MediaKind::Image => {
            if !SUPPORTED_MEDIA_TYPES.contains(&media_type) {
                return Err(unsupported(format!(
                    "unsupported image media type: {media_type}"
                )));
            }
        }
        MediaKind::File => {
            if !limits.pdf_supported || media_type != PDF_MEDIA_TYPE {
                return Err(unsupported(format!(
                    "unsupported file media type: {media_type}"
                )));
            }
        }
        MediaKind::Audio => {
            return Err(unsupported(format!(
                "unsupported audio media type: {media_type}"
            )));
        }
        MediaKind::Video => {
            return Err(unsupported(format!(
                "unsupported video media type: {media_type}"
            )));
        }
    }
    Ok(())
}

fn is_valid_http_url(url: &str) -> bool {
    let Some(rest) = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
    else {
        return false;
    };
    !rest.is_empty() && !url.chars().any(char::is_whitespace)
}

/// Strip ASCII whitespace from base64 payloads so validation and wire encoding
/// agree on the same normalized data.
pub(crate) fn trimmed_base64(data: &str) -> &str {
    data.trim_matches(|c: char| c.is_ascii_whitespace())
}

fn validate_base64(data: &str, max_bytes: Option<usize>, label: &str) -> Result<(), LoomError> {
    let trimmed = trimmed_base64(data);
    if trimmed.is_empty() {
        return Err(unsupported(format!("invalid {label} data: empty")));
    }
    if !trimmed.len().is_multiple_of(4) {
        return Err(unsupported(format!(
            "invalid {label} data: length is not a multiple of 4"
        )));
    }

    let mut padding = 0usize;
    for &byte in trimmed.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'+' | b'/' => {
                if padding > 0 {
                    return Err(unsupported(format!(
                        "invalid {label} data: characters after padding"
                    )));
                }
            }
            b'=' => {
                padding += 1;
                if padding > 2 {
                    return Err(unsupported(format!(
                        "invalid {label} data: too much padding"
                    )));
                }
            }
            _ => {
                return Err(unsupported(format!(
                    "invalid {label} data: invalid base64 character"
                )));
            }
        }
    }

    let decoded_len = trimmed.len() / 4 * 3 - padding;
    if let Some(max_bytes) = max_bytes
        && decoded_len > max_bytes
    {
        return Err(unsupported(format!(
            "{label} exceeds maximum size of {max_bytes} bytes"
        )));
    }
    Ok(())
}
