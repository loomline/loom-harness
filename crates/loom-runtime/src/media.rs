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
use loom_core::middleware::{MiddlewareContext, Next};
use loom_core::{
    AgentInput, ContentBlock, ErrorKind, ErrorPhase, LoomError, MediaKind, MediaSource, Message,
    Middleware, ModelEvent, ModelRequest, ModelStream, Role,
};
use loom_providers::{
    ANTHROPIC_MEDIA_LIMITS, MediaLimits, OPENAI_MEDIA_LIMITS, WireApi, validate_request_media,
};

use crate::catalog::{ResolvedModel, effective_provider_api};
use crate::config::RuntimeConfig;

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

/// Resolve the media constraints matching the active provider wire protocol.
pub fn media_limits_for_provider(config: &RuntimeConfig, resolved: &ResolvedModel) -> MediaLimits {
    match effective_provider_api(config, &resolved.provider) {
        WireApi::AnthropicMessages => ANTHROPIC_MEDIA_LIMITS,
        WireApi::OpenAiChat | WireApi::OpenAiResponses => OPENAI_MEDIA_LIMITS,
        WireApi::Custom(_) => MediaLimits {
            max_image_bytes: DEFAULT_MAX_MEDIA_BYTES,
            pdf_supported: true,
        },
    }
}

/// Validate incoming prompt media BEFORE committing `EntryKind::Message` to
/// the session log so unreadable, empty, oversized, or unsupported media can
/// never poison the session history.
///
/// Reuses [`loom_providers::validate_request_media`] for kind/MIME/source
/// checks without base64-encoding full artifact payloads into memory.
pub async fn preflight_validate_input_media(
    input: &AgentInput,
    store: &dyn BlobStore,
    limits: MediaLimits,
) -> Result<(), LoomError> {
    if input.is_empty() {
        return Ok(());
    }
    preflight_validate_blocks(&input.content, store, limits).await
}

fn preflight_validate_blocks<'a>(
    blocks: &'a [ContentBlock],
    store: &'a dyn BlobStore,
    limits: MediaLimits,
) -> Pin<Box<dyn Future<Output = Result<(), LoomError>> + Send + 'a>> {
    Box::pin(async move {
        for block in blocks {
            match block {
                ContentBlock::Media {
                    kind,
                    media_type,
                    source,
                    name,
                } => match source {
                    MediaSource::Artifact(artifact) => {
                        let stub = ModelRequest {
                            messages: vec![Message::new(
                                Role::User,
                                vec![ContentBlock::Media {
                                    kind: *kind,
                                    media_type: media_type.clone(),
                                    source: MediaSource::Base64 {
                                        data: "AA==".to_string(),
                                    },
                                    name: name.clone(),
                                }],
                            )],
                            ..ModelRequest::default()
                        };
                        validate_request_media(&stub, limits)?;
                        let max_bytes = match kind {
                            MediaKind::Image => limits.max_image_bytes,
                            _ => DEFAULT_MAX_MEDIA_BYTES,
                        };
                        if artifact.bytes == 0 {
                            return Err(LoomError::new(
                                ErrorKind::UnsupportedMedia,
                                format!("media artifact for {media_type} is empty (0 bytes)"),
                            )
                            .with_phase(ErrorPhase::Setup));
                        }
                        if artifact.bytes > max_bytes {
                            return Err(LoomError::new(
                                ErrorKind::UnsupportedMedia,
                                format!(
                                    "media artifact for {media_type} exceeds maximum size of {max_bytes} bytes"
                                ),
                            )
                            .with_phase(ErrorPhase::Setup));
                        }
                        let read_limit = max_bytes.saturating_add(1);
                        let bytes = store.read(artifact, 0, read_limit).await.map_err(|err| {
                            LoomError::new(
                                ErrorKind::UnsupportedMedia,
                                format!(
                                    "media artifact {} for {media_type} could not be read: {}",
                                    artifact.id, err.message
                                ),
                            )
                            .with_phase(ErrorPhase::Setup)
                        })?;
                        if bytes.is_empty() {
                            return Err(LoomError::new(
                                ErrorKind::UnsupportedMedia,
                                format!("media artifact for {media_type} is empty (0 bytes)"),
                            )
                            .with_phase(ErrorPhase::Setup));
                        }
                        if bytes.len() > max_bytes {
                            return Err(LoomError::new(
                                ErrorKind::UnsupportedMedia,
                                format!(
                                    "media artifact for {media_type} exceeds maximum size of {max_bytes} bytes"
                                ),
                            )
                            .with_phase(ErrorPhase::Setup));
                        }
                    }
                    MediaSource::Base64 { .. } | MediaSource::Url { .. } => {
                        let req = ModelRequest {
                            messages: vec![Message::new(Role::User, vec![block.clone()])],
                            ..ModelRequest::default()
                        };
                        validate_request_media(&req, limits)?;
                    }
                },
                ContentBlock::ToolResult { content, .. } => {
                    preflight_validate_blocks(content, store, limits).await?;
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

    async fn model_call(
        &self,
        _ctx: &MiddlewareContext<'_>,
        mut request: ModelRequest,
        next: Next<ModelRequest, ModelStream>,
    ) -> ModelStream {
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
        match next.call(request).await {
            Ok(stream) => stream,
            Err(error) => Self::error_stream(error),
        }
    }
}
