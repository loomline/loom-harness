use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use loom_artifacts::BlobStore;
use loom_core::{
    ContentBlock, ErrorPhase, LoomError, MediaSource, Message, Middleware, ModelEvent,
    ModelRequest, ModelStream,
};
use loom_providers::{ModelCapabilities, validate_request_capabilities};

use loom_core::middleware::ModelCallNext;

/// Materializes `MediaSource::Artifact` blocks into inline base64 using the
/// workspace blob store. Runs before any provider validation so providers only
/// ever see `Base64`/`Url` sources.
pub fn resolve_messages<'a>(
    messages: &'a mut [Message],
    store: &'a dyn BlobStore,
) -> Pin<Box<dyn Future<Output = Result<(), LoomError>> + Send + 'a>> {
    Box::pin(async move {
        for message in messages.iter_mut() {
            resolve_blocks(&mut message.content, store).await?;
        }
        Ok(())
    })
}

fn resolve_blocks<'a>(
    blocks: &'a mut [ContentBlock],
    store: &'a dyn BlobStore,
) -> Pin<Box<dyn Future<Output = Result<(), LoomError>> + Send + 'a>> {
    Box::pin(async move {
        for block in blocks.iter_mut() {
            match block {
                ContentBlock::Media { source, .. } => {
                    let artifact = match source {
                        MediaSource::Artifact(artifact) => Some(artifact.clone()),
                        _ => None,
                    };
                    if let Some(artifact) = artifact {
                        let bytes = store.read(&artifact, 0, usize::MAX).await?;
                        *source = MediaSource::Base64 {
                            data: STANDARD.encode(&bytes),
                        };
                    }
                }
                ContentBlock::ToolResult { content, .. } => {
                    resolve_blocks(content, store).await?;
                }
                _ => {}
            }
        }
        Ok(())
    })
}

/// Outermost model-call middleware: resolves artifact media and rejects media
/// the target model cannot accept before retry/compaction/provider layers run.
/// Both failures are non-retryable and returned as a single terminal error
/// event without calling the provider.
pub struct MediaMiddleware {
    store: Arc<dyn BlobStore>,
    capabilities: ModelCapabilities,
}

impl MediaMiddleware {
    pub fn new(store: Arc<dyn BlobStore>, capabilities: ModelCapabilities) -> Self {
        Self {
            store,
            capabilities,
        }
    }

    fn error_stream(error: LoomError) -> ModelStream {
        Box::pin(futures::stream::once(
            async move { ModelEvent::Error(error) },
        ))
    }
}

#[async_trait]
impl Middleware for MediaMiddleware {
    async fn model_call(&self, mut request: ModelRequest, next: ModelCallNext) -> ModelStream {
        if let Err(error) = resolve_messages(&mut request.messages, self.store.as_ref()).await {
            return Self::error_stream(error.with_phase(ErrorPhase::Setup));
        }
        if let Err(error) = resolve_messages(&mut request.ephemeral_tail, self.store.as_ref()).await
        {
            return Self::error_stream(error.with_phase(ErrorPhase::Setup));
        }
        if let Err(error) = validate_request_capabilities(&request, &self.capabilities) {
            return Self::error_stream(error);
        }
        next(request).await
    }
}
