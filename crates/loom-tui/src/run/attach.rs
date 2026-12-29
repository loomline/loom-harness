//! Local file attachment reading, upfront capability/size/MIME validation,
//! and upload execution for [`crate::app::Effect::AttachFile`].

use std::path::{Path, PathBuf};

use loom_app_client::{AppClient, ClientError, MAX_ATTACHMENT_BYTES, MediaKind};

use crate::app::RpcOutcome;

/// Resolve an attachment path against `workspace` when `path` is relative.
pub fn resolve_attachment_path(path: &Path, workspace: Option<&Path>) -> PathBuf {
    if path.is_relative()
        && let Some(workspace) = workspace
        && !workspace.as_os_str().is_empty()
    {
        return workspace.join(path);
    }
    path.to_path_buf()
}

pub(crate) fn attachment_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "attachment".to_string())
}

/// Infer a media type from a file path's extension.
///
/// Unknown or missing extensions map to `application/octet-stream`. Matching
/// is case-insensitive.
pub fn mime_for_path(path: &Path) -> &'static str {
    let extension = path
        .extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase);
    match extension.as_deref() {
        Some("png") => "image/png",
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("mp3") => "audio/mpeg",
        Some("wav") => "audio/wav",
        Some("ogg") => "audio/ogg",
        Some("m4a") => "audio/mp4",
        Some("flac") => "audio/flac",
        Some("aac") => "audio/aac",
        Some("opus") => "audio/opus",
        Some("mp4") => "video/mp4",
        Some("webm") => "video/webm",
        Some("mov") => "video/quicktime",
        Some("mkv") => "video/x-matroska",
        Some("avi") => "video/x-msvideo",
        Some("pdf") => "application/pdf",
        Some("txt") => "text/plain",
        Some("md") => "text/markdown",
        Some("json") => "application/json",
        _ => "application/octet-stream",
    }
}

/// Map a MIME type to its protocol [`MediaKind`].
pub(crate) fn media_kind_for_mime(mime: &str) -> MediaKind {
    let lower = mime.to_ascii_lowercase();
    if lower.starts_with("image/") {
        MediaKind::Image
    } else if lower.starts_with("audio/") {
        MediaKind::Audio
    } else if lower.starts_with("video/") {
        MediaKind::Video
    } else {
        MediaKind::File
    }
}

fn validate_mime_against_capabilities(
    client: &AppClient,
    name: &str,
    mime: &str,
) -> Result<(), ClientError> {
    let Some(caps) = client.server_capabilities() else {
        return Ok(());
    };
    if !caps.attachments {
        return Err(ClientError::Transport(
            "attachments are not supported by this server".to_string(),
        ));
    }
    let kind = media_kind_for_mime(mime);
    let supported_file = kind != MediaKind::File || mime == "application/pdf";
    if mime == "application/octet-stream" || !supported_file || !caps.media.contains(&kind) {
        return Err(ClientError::Transport(format!(
            "unsupported attachment type for {name} ({mime}); reference text or code files directly with @path"
        )));
    }
    Ok(())
}

async fn open_attachment_file(path: &Path) -> std::io::Result<tokio::fs::File> {
    let mut opts = tokio::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    opts.custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC);
    opts.open(path).await
}

fn attachment_err(session_id: &str, name: String, message: String) -> RpcOutcome {
    RpcOutcome::Attachment {
        session_id: session_id.to_string(),
        name,
        result: Err(ClientError::Transport(message)),
    }
}

pub(crate) async fn attach_file(
    client: &AppClient,
    session_id: &str,
    path: PathBuf,
    workspace: Option<&Path>,
) -> RpcOutcome {
    use tokio::io::AsyncReadExt as _;

    let resolved = resolve_attachment_path(&path, workspace);
    let name = attachment_name(&resolved);
    let mime = mime_for_path(&resolved);
    if let Err(error) = validate_mime_against_capabilities(client, &name, mime) {
        return RpcOutcome::Attachment {
            session_id: session_id.to_string(),
            name,
            result: Err(error),
        };
    }
    // Open first (non-blocking on Unix so a FIFO/device never hangs open) and
    // inspect metadata on the opened handle to eliminate metadata-to-open TOCTOU.
    let file = match open_attachment_file(&resolved).await {
        Ok(file) => file,
        Err(error) => {
            return attachment_err(
                session_id,
                name,
                format!("read {}: {error}", resolved.display()),
            );
        }
    };
    let metadata = match file.metadata().await {
        Ok(metadata) => metadata,
        Err(error) => {
            return attachment_err(
                session_id,
                name,
                format!("read {}: {error}", resolved.display()),
            );
        }
    };
    if !metadata.is_file() {
        return attachment_err(
            session_id,
            name,
            format!("read {}: not a regular file", resolved.display()),
        );
    }
    if metadata.len() == 0 {
        return attachment_err(
            session_id,
            name,
            format!("attachment {} is empty (0 bytes)", resolved.display()),
        );
    }
    if metadata.len() > MAX_ATTACHMENT_BYTES as u64 {
        return attachment_err(
            session_id,
            name,
            format!(
                "attachment {} exceeds maximum size of {MAX_ATTACHMENT_BYTES} bytes ({} bytes)",
                resolved.display(),
                metadata.len()
            ),
        );
    }
    let mut bytes = Vec::new();
    let max_read = (MAX_ATTACHMENT_BYTES as u64).saturating_add(1);
    if let Err(error) = file.take(max_read).read_to_end(&mut bytes).await {
        return attachment_err(
            session_id,
            name,
            format!("read {}: {error}", resolved.display()),
        );
    }
    if bytes.is_empty() {
        return attachment_err(
            session_id,
            name,
            format!("attachment {} is empty (0 bytes)", resolved.display()),
        );
    }
    if bytes.len() > MAX_ATTACHMENT_BYTES {
        return attachment_err(
            session_id,
            name,
            format!(
                "attachment {} exceeds maximum size of {MAX_ATTACHMENT_BYTES} bytes",
                resolved.display()
            ),
        );
    }
    let result = client
        .upload_attachment(session_id, &name, mime, &bytes)
        .await;
    RpcOutcome::Attachment {
        session_id: session_id.to_string(),
        name,
        result,
    }
}
