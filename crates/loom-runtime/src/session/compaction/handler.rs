//! Session-backed [`CompactionHandler`] implementation.

use std::sync::Arc;

use async_trait::async_trait;
use loom_compaction::{CompactionHandler, CompactionRequest, estimate_messages_tokens};
use loom_core::{
    CancellationToken, CompactionTrigger, ErrorKind, HookEvent, HookRegistry, LoomError, Message,
};
use loom_resources::SkillLoadCache;
use loom_session::compaction::compact_session_with_options_and_cancel;
use loom_session::{CompactionConfig, CompactionOptions, EntryKind, SessionStore, Summarizer};

use crate::context::pressure::AnchorState;
use crate::context::projector::RuntimeRequestProjector;

use super::{
    CompactionThrashState, MiddlewareRegistryResolver, should_compact_for_threshold_with_anchor,
    wrap_compaction_summarizer,
};

/// Session-backed compaction handler for `CompactionMiddleware` and manual
/// `RuntimeSession::compact` helpers.
pub struct RuntimeCompactionHandler {
    store: Arc<dyn SessionStore>,
    session_id: String,
    config: CompactionConfig,
    summarizer: Arc<dyn Summarizer>,
    middlewares: Option<MiddlewareRegistryResolver>,
    hooks: Option<HookRegistry>,
    skill_load_cache: Option<Arc<dyn SkillLoadCache>>,
    request_projector: Option<Arc<RuntimeRequestProjector>>,
    thrash_state: Option<Arc<std::sync::Mutex<CompactionThrashState>>>,
    max_output_tokens: Option<usize>,
    run_before_hook: bool,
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
            hooks: None,
            skill_load_cache: None,
            request_projector: None,
            thrash_state: None,
            max_output_tokens: None,
            run_before_hook: true,
        }
    }

    /// Attach a shared [`CompactionThrashState`] to detect cross-turn and
    /// intra-turn low-gain or limit-re-hitting compaction loops.
    pub fn with_thrash_state(
        mut self,
        state: Arc<std::sync::Mutex<CompactionThrashState>>,
    ) -> Self {
        self.thrash_state = Some(state);
        self
    }

    /// Attach the session's [`RuntimeRequestProjector`] so threshold checks
    /// read epoch-scoped usage anchors that reset on microcompact and other
    /// epoch transitions.
    pub fn with_request_projector(mut self, projector: Arc<RuntimeRequestProjector>) -> Self {
        self.request_projector = Some(projector);
        self
    }

    /// Optional explicit output token reserve passed into [`ContextBudget`].
    pub fn with_max_output_tokens(mut self, max_output_tokens: Option<usize>) -> Self {
        self.max_output_tokens = max_output_tokens;
        self
    }

    /// Clear `cache` immediately after an `EntryKind::Compaction` entry is
    /// persisted, even if a subsequent cancel check or `store.load` fails.
    pub fn with_skill_cache(mut self, cache: Arc<dyn SkillLoadCache>) -> Self {
        self.skill_load_cache = Some(cache);
        self
    }

    /// Run summarization through the resolved `Middleware::compaction` chain.
    pub fn with_middlewares(mut self, resolver: MiddlewareRegistryResolver) -> Self {
        self.middlewares = Some(resolver);
        self
    }

    /// Attach a [`HookRegistry`] so `compact.before`, `compact.summary`,
    /// `compact.after`, and `compact.failed` run around compaction.
    pub fn with_hooks(mut self, hooks: HookRegistry) -> Self {
        self.hooks = Some(hooks);
        self
    }

    /// Controls whether `compact_forced` evaluates `compact.before`. Callers
    /// that already ran `compact.before` (such as `CompactionMiddleware` or
    /// `RuntimeSession::compact_with_options_and_cancel`) disable this to avoid
    /// invoking gate hooks twice.
    pub fn with_before_hook(mut self, enabled: bool) -> Self {
        self.run_before_hook = enabled;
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
        if let Some(state) = &self.thrash_state {
            let check = state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .check_pre_commit();
            if let Err(thrash_err) = check {
                self.record_compaction_error(&thrash_err);
                if self.run_before_hook
                    && let Some(hooks) = &self.hooks
                {
                    let _ = hooks
                        .emit(
                            &loom_core::ReadonlyContext::default(),
                            &HookEvent::CompactFailed {
                                error: thrash_err.message.clone(),
                            },
                        )
                        .await;
                }
                return Err(thrash_err);
            }
        }
        let pre_tokens = self
            .store
            .load(&self.session_id)
            .and_then(|s| s.project())
            .map(|msgs| estimate_messages_tokens(&msgs))
            .unwrap_or(0);
        let limit = self
            .request_projector
            .as_ref()
            .and_then(|p| p.input_limit_tokens())
            .or_else(|| (self.config.context_window > 0).then(|| self.config.input_budget()));
        if let Some(hooks) = &self.hooks
            && self.run_before_hook
        {
            let messages = self.store.load(&self.session_id)?.project()?;
            match loom_compaction::run_compact_before(hooks, &messages, cancel).await {
                Ok(true) => {}
                Ok(false) => return Ok(None),
                Err(error) => {
                    self.record_compaction_error(&error);
                    let _ = hooks
                        .emit(
                            &loom_core::ReadonlyContext::default(),
                            &HookEvent::CompactFailed {
                                error: error.message.clone(),
                            },
                        )
                        .await;
                    return Err(error);
                }
            }
        }
        let options = CompactionOptions {
            force: true,
            instructions: instructions.map(str::to_string),
            ..CompactionOptions::default()
        };
        let summarizer = wrap_compaction_summarizer(
            Arc::clone(&self.summarizer),
            self.hooks.clone(),
            self.middlewares.clone(),
        );
        let entry = match compact_session_with_options_and_cancel(
            self.store.as_ref(),
            &self.session_id,
            &self.config,
            summarizer.as_ref(),
            &options,
            cancel,
        )
        .await
        {
            Ok(entry) => entry,
            Err(error) => {
                self.record_compaction_error(&error);
                if self.run_before_hook
                    && let Some(hooks) = &self.hooks
                {
                    let _ = hooks
                        .emit(
                            &loom_core::ReadonlyContext::default(),
                            &HookEvent::CompactFailed {
                                error: error.message.clone(),
                            },
                        )
                        .await;
                }
                return Err(error);
            }
        };
        let Some(entry) = entry else {
            return Ok(None);
        };
        // Once the compaction entry is committed to the session store, always
        // complete cache invalidation, re-projection, and completion hooks
        // cleanly even if cancellation arrived after commit.
        if let Some(cache) = &self.skill_load_cache {
            cache.clear();
        }
        let projected = match self.store.load(&self.session_id).and_then(|s| s.project()) {
            Ok(projected) => projected,
            Err(error) => {
                self.record_compaction_error(&error);
                if self.run_before_hook
                    && let Some(hooks) = &self.hooks
                {
                    let _ = hooks
                        .emit(
                            &loom_core::ReadonlyContext::default(),
                            &HookEvent::CompactFailed {
                                error: error.message.clone(),
                            },
                        )
                        .await;
                }
                return Err(error);
            }
        };
        let post_tokens = estimate_messages_tokens(&projected);
        if let Some(state) = &self.thrash_state {
            // Never return Err(CompactionThrashing) after EntryKind::Compaction
            // is committed on disk; arm any breach for pre-commit rejection on
            // the next attempt.
            state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .observe_compaction_result(pre_tokens, post_tokens, limit);
        }
        if self.run_before_hook
            && let Some(hooks) = &self.hooks
        {
            let summary_len = match &entry.kind {
                EntryKind::Compaction { summary, .. } => summary.len(),
                _ => 0,
            };
            let _ = hooks
                .emit(
                    &loom_core::ReadonlyContext::default(),
                    &HookEvent::CompactAfter { summary_len },
                )
                .await;
        }
        Ok(Some(projected))
    }

    fn record_compaction_error(&self, error: &LoomError) {
        if error.kind == ErrorKind::Cancelled {
            return;
        }
        let is_thrash = error.kind == ErrorKind::CompactionThrashing;
        if let Some(state) = &self.thrash_state
            && !is_thrash
        {
            state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .record_failure();
        }
        if let Some(projector) = &self.request_projector {
            projector.record_compaction_failure(error.kind, is_thrash);
        }
    }
}

#[async_trait]
impl CompactionHandler for RuntimeCompactionHandler {
    async fn compact(
        &self,
        request: CompactionRequest<'_>,
    ) -> Result<Option<Vec<Message>>, LoomError> {
        let CompactionRequest {
            trigger,
            instructions,
            cancel,
        } = request;
        if cancel.is_cancelled() {
            return Err(LoomError::cancel());
        }
        match trigger {
            CompactionTrigger::Threshold { estimated_tokens } => {
                let session = self.store.load(&self.session_id)?;
                let anchor_state = self
                    .request_projector
                    .as_ref()
                    .map(|projector| projector.anchor_state_for_pressure())
                    .unwrap_or(AnchorState::SeedFromSession);
                if !should_compact_for_threshold_with_anchor(
                    &session,
                    &self.config,
                    estimated_tokens,
                    &anchor_state,
                    self.max_output_tokens,
                )? {
                    return Ok(None);
                }
                if let Some(state) = &self.thrash_state {
                    let limit = self
                        .request_projector
                        .as_ref()
                        .and_then(|p| p.input_limit_tokens())
                        .or_else(|| {
                            (self.config.context_window > 0).then(|| self.config.input_budget())
                        });
                    if let Err(thrash_err) = state
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .record_request_pressure(estimated_tokens, limit)
                    {
                        self.record_compaction_error(&thrash_err);
                        return Err(thrash_err);
                    }
                }
                self.compact_forced(instructions, cancel).await
            }
            CompactionTrigger::Overflow { .. } | CompactionTrigger::Manual => {
                self.compact_forced(instructions, cancel).await
            }
        }
    }

    fn should_compact_threshold(&self, estimated_tokens: usize) -> bool {
        let Ok(session) = self.store.load(&self.session_id) else {
            return true;
        };
        let anchor_state = self
            .request_projector
            .as_ref()
            .map(|projector| projector.anchor_state_for_pressure())
            .unwrap_or(AnchorState::SeedFromSession);
        should_compact_for_threshold_with_anchor(
            &session,
            &self.config,
            estimated_tokens,
            &anchor_state,
            self.max_output_tokens,
        )
        .unwrap_or(true)
    }
}
