//! Session-backed generic compaction handler.
//!
//! The handler projects the session log, asks the configured summarizer to
//! compact when usage or the configured threshold requires it, and returns the
//! replacement messages expected by `CompactionMiddleware`. Hosts needing
//! media materialization or custom policy inject their own
//! `loom_compaction::CompactionHandler` through `RuntimeHooks`.

use std::sync::Arc;

use async_trait::async_trait;
use loom_compaction::{
    CompactionHandler, ContextBudget, estimate_message_tokens, estimate_messages_tokens,
};
use loom_core::{
    CancellationToken, CompactionTrigger, LoomError, Message, MiddlewareRegistry, Role, Usage,
};
use loom_session::compaction::compact_session_with_options_and_cancel;
use loom_session::{
    CompactionConfig, CompactionOptions, EntryKind, MiddlewareSummarizer, Session, SessionStore,
    Summarizer,
};

/// Resolves the live middleware registry applied to compaction summarization.
pub type MiddlewareRegistryResolver = Arc<dyn Fn() -> MiddlewareRegistry + Send + Sync>;

/// Usage reported after the last compaction on the current path, paired with
/// the local token estimate of canonical message entries appended after that
/// usage anchor (for example newly produced tool results or user messages).
/// Usage entries older than the last compaction describe a pre-compaction
/// epoch and must not retrigger compaction.
pub fn latest_relevant_usage_and_delta(
    session: &Session,
) -> Result<(Option<Usage>, usize), LoomError> {
    let path = session.current_path()?;
    let mut usage = None;
    let mut delta_tokens = 0usize;
    for entry in path {
        match &entry.kind {
            EntryKind::Usage {
                usage: observed, ..
            } => {
                usage = Some(*observed);
                delta_tokens = 0;
            }
            EntryKind::Compaction { .. } => {
                usage = None;
                delta_tokens = 0;
            }
            EntryKind::Message { message } if usage.is_some() => {
                delta_tokens = delta_tokens.saturating_add(estimate_message_tokens(message));
            }
            _ => {}
        }
    }
    Ok((usage, delta_tokens))
}

/// Usage reported after the last compaction on the current path. Usage entries
/// older than the last compaction describe a pre-compaction transcript and must
/// not retrigger compaction.
pub fn latest_relevant_usage(session: &Session) -> Result<Option<Usage>, LoomError> {
    latest_relevant_usage_and_delta(session).map(|(usage, _)| usage)
}

/// True when the most recent transcript boundary on the current path is a
/// compaction with no assistant reply yet.
pub fn has_unattempted_compaction(session: &Session) -> Result<bool, LoomError> {
    for entry in session.current_path()?.iter().rev() {
        match &entry.kind {
            EntryKind::Message { message } if message.role == Role::Assistant => return Ok(false),
            EntryKind::Compaction { .. } => return Ok(true),
            _ => {}
        }
    }
    Ok(false)
}

/// Decide whether a proactive [`CompactionTrigger::Threshold`] should compact
/// `session`.
///
/// Combines the full-request local estimate (`S0 + tools + S1 + S2 + S3`)
/// reported by `CompactionMiddleware`, the persisted projection estimate, and
/// the epoch-scoped provider usage anchor plus post-anchor delta via
/// [`ContextBudget::effective_input_tokens`]. Skips when a compaction just
/// occurred without any assistant response yet (`usage.is_none() &&
/// has_unattempted_compaction`) to prevent double-compaction loops.
pub fn should_compact_for_threshold(
    session: &Session,
    config: &CompactionConfig,
    estimated_tokens: usize,
) -> Result<bool, LoomError> {
    let (usage, delta_tokens) = latest_relevant_usage_and_delta(session)?;
    if usage.is_none() && has_unattempted_compaction(session)? {
        return Ok(false);
    }
    let projected = session.project()?;
    let projected_estimate = estimate_messages_tokens(&projected);
    let full_request_estimate = estimated_tokens.max(projected_estimate);
    let anchor_prompt_tokens =
        usage.map(|u| usize::try_from(u.prompt_tokens()).unwrap_or(usize::MAX));
    let budget = ContextBudget::new(config.context_window).with_reserve_ratio(config.reserve_ratio);
    let effective_tokens =
        budget.effective_input_tokens(full_request_estimate, anchor_prompt_tokens, delta_tokens);
    Ok(budget.needs_compaction(effective_tokens))
}

/// Session-backed compaction handler for `CompactionMiddleware` and manual
/// `RuntimeSession::compact` helpers.
pub struct RuntimeCompactionHandler {
    store: Arc<dyn SessionStore>,
    session_id: String,
    config: CompactionConfig,
    summarizer: Arc<dyn Summarizer>,
    middlewares: Option<MiddlewareRegistryResolver>,
}

impl RuntimeCompactionHandler {
    pub fn new(
        store: Arc<dyn SessionStore>,
        session_id: impl Into<String>,
        config: CompactionConfig,
        summarizer: Arc<dyn Summarizer>,
    ) -> Self {
        Self {
            store,
            session_id: session_id.into(),
            config,
            summarizer,
            middlewares: None,
        }
    }

    /// Run summarization through the resolved `Middleware::compaction` chain.
    pub fn with_middlewares(mut self, resolver: MiddlewareRegistryResolver) -> Self {
        self.middlewares = Some(resolver);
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
            ..CompactionOptions::default()
        };
        let summarizer: Arc<dyn Summarizer> = match &self.middlewares {
            Some(resolver) => Arc::new(MiddlewareSummarizer::with_resolver(
                Arc::clone(&self.summarizer),
                Arc::clone(resolver),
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
impl CompactionHandler for RuntimeCompactionHandler {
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
                let session = self.store.load(&self.session_id)?;
                if !should_compact_for_threshold(&session, &self.config, estimated_tokens)? {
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
