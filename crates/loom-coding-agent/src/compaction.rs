use std::sync::Arc;

use async_trait::async_trait;
use loom_compaction::CompactionHandler;
use loom_core::{CancellationToken, CompactionTrigger, LoomError, Message, MiddlewareRegistry};
use loom_runtime::session::compaction::has_unattempted_compaction;
use loom_session::compaction::compact_session_with_options_and_cancel;
use loom_session::{
    CompactionConfig, CompactionOptions, MiddlewareSummarizer, SessionStore, Summarizer,
    needs_compaction_with_usage,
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
    config: CompactionConfig,
    summarizer: Arc<dyn Summarizer>,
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
            config,
            summarizer,
            middlewares: None,
        }
    }

    /// Run summarization through the given `Middleware::compaction` chain.
    pub fn with_middlewares(mut self, middlewares: MiddlewareRegistry) -> Self {
        self.middlewares = Some(middlewares);
        self
    }

    pub fn config(&self) -> &CompactionConfig {
        &self.config
    }

    async fn compact_forced(
        &self,
        instructions: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<Option<Vec<Message>>, LoomError> {
        let options = CompactionOptions {
            force: true,
            instructions: instructions.map(str::to_string),
            partial_target_tokens: None,
        };
        let summarizer: Arc<dyn Summarizer> = match &self.middlewares {
            Some(middlewares) => Arc::new(MiddlewareSummarizer::new(
                Arc::clone(&self.summarizer),
                middlewares.clone(),
            )),
            None => Arc::clone(&self.summarizer),
        };
        let entry = compact_session_with_options_and_cancel(
            self.store.as_ref(),
            &self.session_id,
            &self.config,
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
            CompactionTrigger::Threshold { .. } => {
                let session = self.store.load(&self.session_id)?;
                let usage = latest_relevant_usage(&session)?;
                if usage.is_none() && has_unattempted_compaction(&session)? {
                    return Ok(None);
                }
                let projected = session.project()?;
                if !needs_compaction_with_usage(
                    &projected,
                    &self.config,
                    usage.map(|usage| usage.prompt_tokens()),
                ) {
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
