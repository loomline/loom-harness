//! Optional model-call middleware that dereferences `MediaSource::Artifact`
//! blocks into inline `MediaSource::Base64` payloads via an injected
//! [`BlobStore`].
//!
//! Per C5, this middleware performs ONLY artifact dereferencing (with an
//! optional byte limit). Model capability and protocol limit validation live
//! at the `loom-providers` request boundary.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use loom_artifacts::BlobStore;
use loom_core::middleware::ModelCallNext;
use loom_core::{
    ContentBlock, ErrorKind, ErrorPhase, LoomError, MediaSource, Message, Middleware, ModelEvent,
    ModelRequest, ModelStream,
};

/// Default maximum decoded artifact size dereferenced into inline base64
/// (20 MiB, matching the largest built-in adapter image limit).
pub const DEFAULT_MAX_MEDIA_BYTES: usize = 20 * 1024 * 1024;

/// Dereference every `MediaSource::Artifact` block in `messages` (recursively
/// through `ToolResult` content) using `store` and [`DEFAULT_MAX_MEDIA_BYTES`].
pub fn resolve_messages<'a>(
    messages: &'a mut [Message],
    store: &'a dyn BlobStore,
) -> Pin<Box<dyn Future<Output = Result<(), LoomError>> + Send + 'a>> {
    resolve_messages_with_limit(messages, store, Some(DEFAULT_MAX_MEDIA_BYTES))
}

/// Dereference every `MediaSource::Artifact` block in `messages`, failing
/// closed with `ErrorKind::UnsupportedMedia` when an artifact exceeds
/// `max_bytes`.
pub fn resolve_messages_with_limit<'a>(
    messages: &'a mut [Message],
    store: &'a dyn BlobStore,
    max_bytes: Option<usize>,
) -> Pin<Box<dyn Future<Output = Result<(), LoomError>> + Send + 'a>> {
    Box::pin(async move {
        for message in messages.iter_mut() {
            resolve_blocks(&mut message.content, store, max_bytes).await?;
        }
        Ok(())
    })
}

fn resolve_blocks<'a>(
    blocks: &'a mut [ContentBlock],
    store: &'a dyn BlobStore,
    max_bytes: Option<usize>,
) -> Pin<Box<dyn Future<Output = Result<(), LoomError>> + Send + 'a>> {
    Box::pin(async move {
        for block in blocks.iter_mut() {
            match block {
                ContentBlock::Media {
                    media_type, source, ..
                } => {
                    let artifact = match source {
                        MediaSource::Artifact(artifact) => Some(artifact.clone()),
                        _ => None,
                    };
                    if let Some(artifact) = artifact {
                        if let Some(limit) = max_bytes
                            && artifact.bytes > limit
                        {
                            return Err(LoomError::new(
                                ErrorKind::UnsupportedMedia,
                                format!(
                                    "media artifact for {media_type} exceeds maximum size of {limit} bytes"
                                ),
                            )
                            .with_phase(ErrorPhase::Setup));
                        }
                        let read_limit =
                            max_bytes.map_or(usize::MAX, |limit| limit.saturating_add(1));
                        let bytes = store.read(&artifact, 0, read_limit).await?;
                        if let Some(limit) = max_bytes
                            && bytes.len() > limit
                        {
                            return Err(LoomError::new(
                                ErrorKind::UnsupportedMedia,
                                format!(
                                    "media artifact for {media_type} exceeds maximum size of {limit} bytes"
                                ),
                            )
                            .with_phase(ErrorPhase::Setup));
                        }
                        *source = MediaSource::Base64 {
                            data: STANDARD.encode(&bytes),
                        };
                    }
                }
                ContentBlock::ToolResult { content, .. } => {
                    resolve_blocks(content, store, max_bytes).await?;
                }
                _ => {}
            }
        }
        Ok(())
    })
}

/// Optional outermost model-call middleware performing only
/// `MediaSource::Artifact -> MediaSource::Base64` dereferencing.
pub struct MediaMiddleware {
    store: Arc<dyn BlobStore>,
    max_bytes: Option<usize>,
}

impl MediaMiddleware {
    pub fn new(store: Arc<dyn BlobStore>) -> Self {
        Self {
            store,
            max_bytes: Some(DEFAULT_MAX_MEDIA_BYTES),
        }
    }

    pub fn with_max_bytes(mut self, max_bytes: Option<usize>) -> Self {
        self.max_bytes = max_bytes;
        self
    }

    pub fn max_bytes(&self) -> Option<usize> {
        self.max_bytes
    }

    fn error_stream(error: LoomError) -> ModelStream {
        Box::pin(futures::stream::once(
            async move { ModelEvent::Error(error) },
        ))
    }
}

#[async_trait]
impl Middleware for MediaMiddleware {
    fn name(&self) -> &str {
        "media"
    }

    async fn model_call(&self, mut request: ModelRequest, next: ModelCallNext) -> ModelStream {
        if let Err(error) =
            resolve_messages_with_limit(&mut request.messages, self.store.as_ref(), self.max_bytes)
                .await
        {
            return Self::error_stream(error.with_phase(ErrorPhase::Setup));
        }
        if let Err(error) = resolve_messages_with_limit(
            &mut request.ephemeral_tail,
            self.store.as_ref(),
            self.max_bytes,
        )
        .await
        {
            return Self::error_stream(error.with_phase(ErrorPhase::Setup));
        }
        next(request).await
    }
}
