//! Coding-agent wrapper around `loom_runtime::MediaMiddleware`.
//!
//! Artifact dereferencing lives solely in `loom_runtime::media`; this wrapper
//! keeps coding-agent callers that also enforce capability checks before
//! downstream middleware runs working without duplicating deref logic.

use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use loom_artifacts::BlobStore;
use loom_core::middleware::{MiddlewareContext, MiddlewarePoint, Next};
use loom_core::{LoomError, Middleware, ModelEvent, ModelRequest, ModelStream};
use loom_providers::{ModelCapabilities, validate_request_capabilities};
pub use loom_runtime::media::{resolve_messages, resolve_messages_with_limit};

/// Outermost model-call middleware: delegates `Artifact -> Base64`
/// dereferencing to [`loom_runtime::MediaMiddleware`] and validates effective
/// model capabilities before retry/compaction/provider layers run.
///
/// Capabilities live behind a shared `Arc<RwLock<...>>` so turn-boundary model
/// switches can refresh validation without rebuilding the middleware stack.
pub struct MediaMiddleware {
    inner: loom_runtime::MediaMiddleware,
    capabilities: Arc<RwLock<ModelCapabilities>>,
}

impl MediaMiddleware {
    pub fn new(store: Arc<dyn BlobStore>, capabilities: ModelCapabilities) -> Self {
        Self {
            inner: loom_runtime::MediaMiddleware::new(store),
            capabilities: Arc::new(RwLock::new(capabilities)),
        }
    }

    pub fn with_shared_capabilities(
        store: Arc<dyn BlobStore>,
        capabilities: Arc<RwLock<ModelCapabilities>>,
    ) -> Self {
        Self {
            inner: loom_runtime::MediaMiddleware::new(store),
            capabilities,
        }
    }

    pub fn capabilities_handle(&self) -> Arc<RwLock<ModelCapabilities>> {
        Arc::clone(&self.capabilities)
    }

    pub fn set_capabilities(&self, capabilities: ModelCapabilities) {
        *self.capabilities.write().unwrap_or_else(|e| e.into_inner()) = capabilities;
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
        ctx: &MiddlewareContext<'_>,
        request: ModelRequest,
        next: Next<ModelRequest, ModelStream>,
    ) -> ModelStream {
        let capabilities = self
            .capabilities
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let cap_check = Next::new(
            MiddlewarePoint::ModelCall,
            "media",
            next.limit(),
            move |req| {
                let capabilities = capabilities.clone();
                let next = next.clone();
                Box::pin(async move {
                    if let Err(error) = validate_request_capabilities(&req, &capabilities) {
                        return Self::error_stream(error);
                    }
                    match next.call(req).await {
                        Ok(stream) => stream,
                        Err(error) => Self::error_stream(error),
                    }
                })
            },
        );
        self.inner.model_call(ctx, request, cap_check).await
    }
}
