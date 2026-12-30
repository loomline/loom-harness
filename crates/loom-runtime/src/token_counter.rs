//! Injectable async token-counting seam for runtime sessions.

use std::sync::Arc;

use async_trait::async_trait;
use loom_core::{LoomError, ModelRequest};
use loom_providers::{
    AnthropicMessagesProvider, ModelInfo, TokenEstimate, estimate_request_tokens,
};

/// Async token counter injected into [`crate::SessionOptions`] and exposed via
/// [`crate::RuntimeSession::count_tokens`].
#[async_trait]
pub trait TokenCounter: Send + Sync {
    async fn count_tokens(
        &self,
        model: &ModelInfo,
        request: &ModelRequest,
    ) -> Result<TokenEstimate, LoomError>;
}

/// Default deterministic offline token counter backed by `loom-compaction`
/// estimation constants via [`estimate_request_tokens`].
#[derive(Debug, Clone, Copy, Default)]
pub struct HeuristicTokenCounter;

impl HeuristicTokenCounter {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl TokenCounter for HeuristicTokenCounter {
    async fn count_tokens(
        &self,
        model: &ModelInfo,
        request: &ModelRequest,
    ) -> Result<TokenEstimate, LoomError> {
        Ok(TokenEstimate {
            input_tokens: estimate_request_tokens(model, request),
        })
    }
}

/// Provider-backed token counter wrapping
/// [`AnthropicMessagesProvider::count_tokens`].
pub struct AnthropicTokenCounter {
    provider: Arc<AnthropicMessagesProvider>,
}

impl AnthropicTokenCounter {
    pub fn new(provider: Arc<AnthropicMessagesProvider>) -> Self {
        Self { provider }
    }

    pub fn provider(&self) -> &Arc<AnthropicMessagesProvider> {
        &self.provider
    }
}

#[async_trait]
impl TokenCounter for AnthropicTokenCounter {
    async fn count_tokens(
        &self,
        _model: &ModelInfo,
        request: &ModelRequest,
    ) -> Result<TokenEstimate, LoomError> {
        self.provider.count_tokens(request).await
    }
}
