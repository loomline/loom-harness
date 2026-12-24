use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use loom_compaction::CompactionHandler;
use loom_core::{CancellationToken, CompactionTrigger, LoomError, Message, MiddlewareRegistry};
use loom_runtime::session::compaction::should_compact_for_threshold;
use loom_session::compaction::compact_session_with_options_and_cancel;
use loom_session::{
    CompactionConfig, CompactionOptions, MiddlewareSummarizer, SessionStore, Summarizer,
};

pub use loom_runtime::{ProviderSummarizer, latest_relevant_usage, render_transcript};

/// Session-backed compaction handler for the core compaction middleware.
/// Returns canonical `session.project()?` messages with `MediaSource::Artifact`
/// intact so `Agent`'s post-compaction re-projection runs
/// `RuntimeRequestProjector` (`limit_context_media`, preserving artifact
/// `ref_id`s) and `MediaMiddleware` (`resolve_messages` + capability checks).
pub struct CodingCompactionHandler {
    store: Arc<dyn SessionStore>,
    session_id: String,
    config: Arc<RwLock<CompactionConfig>>,
    summarizer: Arc<RwLock<Arc<dyn Summarizer>>>,
    middlewares: Option<MiddlewareRegistry>,
}

impl CodingCompactionHandler {
    pub fn new(
        store: Arc<dyn SessionStore>,
        session_id: String,
        config: CompactionConfig,
        summarizer: Arc<dyn Summarizer>,
    ) -> Self {
        Self {
            store,
            session_id,
            config: Arc::new(RwLock::new(config)),
            summarizer: Arc::new(RwLock::new(summarizer)),
            middlewares: None,
        }
    }

    pub fn with_shared_config(mut self, config: Arc<RwLock<CompactionConfig>>) -> Self {
        self.config = config;
        self
    }

    pub fn with_shared_summarizer(mut self, summarizer: Arc<RwLock<Arc<dyn Summarizer>>>) -> Self {
        self.summarizer = summarizer;
        self
    }

    /// Run summarization through the given `Middleware::compaction` chain.
    pub fn with_middlewares(mut self, middlewares: MiddlewareRegistry) -> Self {
        self.middlewares = Some(middlewares);
        self
    }

    pub fn config(&self) -> CompactionConfig {
        self.config
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    async fn compact_forced(
        &self,
        instructions: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<Option<Vec<Message>>, LoomError> {
        let config = self.config();
        let base_summarizer = self
            .summarizer
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let options = CompactionOptions {
            force: true,
            instructions: instructions.map(str::to_string),
            partial_target_tokens: None,
        };
        let summarizer: Arc<dyn Summarizer> = match &self.middlewares {
            Some(middlewares) => Arc::new(MiddlewareSummarizer::new(
                base_summarizer,
                middlewares.clone(),
            )),
            None => base_summarizer,
        };
        let entry = compact_session_with_options_and_cancel(
            self.store.as_ref(),
            &self.session_id,
            &config,
            summarizer.as_ref(),
            &options,
            cancel,
        )
        .await?;
        if entry.is_none() {
            return Ok(None);
        }
        if cancel.is_cancelled() {
            return Err(LoomError::cancel());
        }
        let session = self.store.load(&self.session_id)?;
        Ok(Some(session.project()?))
    }
}

#[async_trait]
impl CompactionHandler for CodingCompactionHandler {
    async fn compact(&self, trigger: CompactionTrigger) -> Result<Option<Vec<Message>>, LoomError> {
        self.compact_with_options_and_cancel(trigger, None, &CancellationToken::new())
            .await
    }

    async fn compact_with_cancel(
        &self,
        trigger: CompactionTrigger,
        cancel: &CancellationToken,
    ) -> Result<Option<Vec<Message>>, LoomError> {
        self.compact_with_options_and_cancel(trigger, None, cancel)
            .await
    }

    async fn compact_with_options_and_cancel(
        &self,
        trigger: CompactionTrigger,
        instructions: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<Option<Vec<Message>>, LoomError> {
        if cancel.is_cancelled() {
            return Err(LoomError::cancel());
        }
        match trigger {
            CompactionTrigger::Threshold { estimated_tokens } => {
                let config = self.config();
                let session = self.store.load(&self.session_id)?;
                if !should_compact_for_threshold(&session, &config, estimated_tokens)? {
                    return Ok(None);
                }
                self.compact_forced(instructions, cancel).await
            }
            CompactionTrigger::Overflow { .. } | CompactionTrigger::Manual => {
                self.compact_forced(instructions, cancel).await
            }
        }
    }
}
