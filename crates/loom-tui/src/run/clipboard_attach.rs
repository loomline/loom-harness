//! Asynchronous clipboard image upload helper for [`crate::app::Effect::PasteClipboardImage`].

use std::sync::Arc;

use loom_app_client::{AppClient, ClientError, MAX_ATTACHMENT_BYTES, MediaKind};

use crate::app::RpcOutcome;
use crate::clipboard::ClipboardProvider;

/// Read an image from `provider` on a blocking thread and upload it via `client`.
pub(crate) async fn attach_clipboard_image(
    client: &AppClient,
    session_id: &str,
    provider: Arc<dyn ClipboardProvider>,
) -> RpcOutcome {
    if let Some(caps) = client.server_capabilities()
        && (!caps.attachments || !caps.media.contains(&MediaKind::Image))
    {
        return RpcOutcome::Attachment {
            session_id: session_id.to_string(),
            name: "clipboard.png".to_string(),
            result: Err(ClientError::Transport(
                "image attachments are not supported by this server".to_string(),
            )),
        };
    }
    let read = tokio::task::spawn_blocking(move || provider.read_image()).await;
    let image = match read {
        Ok(Ok(Some(image))) => image,
        Ok(Ok(None)) => {
            return RpcOutcome::StatusHint {
                session_id: session_id.to_string(),
                hint: "no image in clipboard".to_string(),
            };
        }
        Ok(Err(message)) => {
            return RpcOutcome::Attachment {
                session_id: session_id.to_string(),
                name: "clipboard.png".to_string(),
                result: Err(ClientError::Transport(message)),
            };
        }
        Err(join_error) => {
            return RpcOutcome::Attachment {
                session_id: session_id.to_string(),
                name: "clipboard.png".to_string(),
                result: Err(ClientError::Transport(format!(
                    "clipboard read task failed: {join_error}"
                ))),
            };
        }
    };
    if image.bytes.is_empty() {
        return RpcOutcome::Attachment {
            session_id: session_id.to_string(),
            name: image.name,
            result: Err(ClientError::Transport(
                "clipboard image is empty (0 bytes)".to_string(),
            )),
        };
    }
    if image.bytes.len() > MAX_ATTACHMENT_BYTES {
        return RpcOutcome::Attachment {
            session_id: session_id.to_string(),
            name: image.name,
            result: Err(ClientError::Transport(format!(
                "attachment exceeds maximum size of {MAX_ATTACHMENT_BYTES} bytes ({} bytes)",
                image.bytes.len()
            ))),
        };
    }
    let result = client
        .upload_attachment(session_id, &image.name, &image.media_type, &image.bytes)
        .await;
    RpcOutcome::Attachment {
        session_id: session_id.to_string(),
        name: image.name,
        result,
    }
}
