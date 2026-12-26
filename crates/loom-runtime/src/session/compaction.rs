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
#[cfg(feature = "extensions")]
use loom_core::ContentBlock;
use loom_core::{
    CancellationToken, CompactionTrigger, HookEvent, HookRegistry, LoomError, Message,
    MiddlewareRegistry, Role, Usage,
};
#[cfg(feature = "extensions")]
use loom_ext::abi::{
    AbiCompactionHandler, AbiCompactionRequest, AbiExecutionScope, COMPACTION_REGISTER,
    ExtensionContributionSet, ExtensionOrigin,
};
use loom_resources::SkillLoadCache;
use loom_session::compaction::compact_session_with_options_and_cancel;
use loom_session::{
    CompactionConfig, CompactionOptions, EntryKind, MiddlewareSummarizer, Session, SessionStore,
    Summarizer,
};

use crate::context::pressure::{AnchorState, delta_since_anchor};
use crate::context::projector::RuntimeRequestProjector;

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
    should_compact_for_threshold_with_anchor(
        session,
        config,
        estimated_tokens,
        &AnchorState::SeedFromSession,
        None,
    )
}

/// Like [`should_compact_for_threshold`], honoring an epoch-scoped
/// [`AnchorState`] so a microcompact / security-erasure / branch-switch epoch
/// bump clears stale pre-transition provider usage anchors instead of falsely
/// triggering durable compaction.
pub fn should_compact_for_threshold_with_anchor(
    session: &Session,
    config: &CompactionConfig,
    estimated_tokens: usize,
    anchor_state: &AnchorState,
    max_output_tokens: Option<usize>,
) -> Result<bool, LoomError> {
    let mut budget =
        ContextBudget::new(config.context_window).with_reserve_ratio(config.reserve_ratio);
    if let Some(max_out) = max_output_tokens {
        budget = budget.with_max_output_tokens(Some(max_out));
    }

    let (anchor_prompt_tokens, delta_tokens, has_usage) = match anchor_state {
        AnchorState::Cleared => (None, 0, false),
        AnchorState::Anchored(anchor) => {
            let projected = session.project()?;
            let delta = delta_since_anchor(
                anchor,
                anchor.anchor_s0_tokens,
                &projected,
                anchor.anchor_s3_tokens,
            );
            (Some(anchor.prompt_tokens), delta, true)
        }
        AnchorState::SeedFromSession => {
            let (usage, delta) = latest_relevant_usage_and_delta(session)?;
            let prompt_tokens =
                usage.map(|u| usize::try_from(u.prompt_tokens()).unwrap_or(usize::MAX));
            (prompt_tokens, delta, usage.is_some())
        }
    };

    if !has_usage && has_unattempted_compaction(session)? {
        return Ok(false);
    }

    // Prefer `estimated_tokens` supplied by `CompactionMiddleware` over the
    // actual projected `ModelRequest` (`S0 + tools + S1 + S2 + S3`, after
    // microcompaction and S3 budgeting); fall back to `session.project()` only
    // when a direct caller passes `0`.
    let full_request_estimate = if estimated_tokens > 0 {
        estimated_tokens
    } else {
        let projected = session.project()?;
        estimate_messages_tokens(&projected)
    };

    let effective_tokens =
        budget.effective_input_tokens(full_request_estimate, anchor_prompt_tokens, delta_tokens);
    Ok(budget.needs_compaction(effective_tokens))
}

struct HookSummarizer {
    inner: Arc<dyn Summarizer>,
    hooks: HookRegistry,
}

#[async_trait]
impl Summarizer for HookSummarizer {
    async fn summarize(&self, messages: &[Message]) -> Result<String, LoomError> {
        self.summarize_with_instructions_and_cancel(messages, None, &CancellationToken::new())
            .await
    }

    async fn summarize_with_instructions(
        &self,
        messages: &[Message],
        instructions: Option<&str>,
    ) -> Result<String, LoomError> {
        self.summarize_with_instructions_and_cancel(
            messages,
            instructions,
            &CancellationToken::new(),
        )
        .await
    }

    async fn summarize_with_cancel(
        &self,
        messages: &[Message],
        cancel: &CancellationToken,
    ) -> Result<String, LoomError> {
        self.summarize_with_instructions_and_cancel(messages, None, cancel)
            .await
    }

    async fn summarize_with_instructions_and_cancel(
        &self,
        messages: &[Message],
        instructions: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<String, LoomError> {
        let inner = Arc::clone(&self.inner);
        loom_compaction::resolve_compact_summary_with_fallback(
            &self.hooks,
            messages,
            cancel,
            || inner.summarize_with_instructions_and_cancel(messages, instructions, cancel),
        )
        .await
    }
}

#[cfg(feature = "extensions")]
fn origin_trust_rank(origin: &ExtensionOrigin) -> u8 {
    match origin {
        ExtensionOrigin::Builtin => 3,
        ExtensionOrigin::Extension(_)
        | ExtensionOrigin::Package(_)
        | ExtensionOrigin::Custom(_) => 2,
        ExtensionOrigin::ProjectExtension(_)
        | ExtensionOrigin::ProjectPackage(_)
        | ExtensionOrigin::ProjectCustom(_) => 1,
    }
}

/// Select the highest-trust eligible extension compaction handler.
///
/// Rejects untrusted project-scoped origins and, when `effective_grants` is
/// supplied, rejects any extension missing [`COMPACTION_REGISTER`]. On equal
/// trust rank, the last registered entry wins (overlay semantics).
#[cfg(feature = "extensions")]
pub(crate) fn select_extension_compaction_handler(
    contributions: &ExtensionContributionSet,
    effective_grants: Option<
        &std::collections::BTreeMap<String, loom_ext_host::GrantedCapabilities>,
    >,
    project_trusted: bool,
) -> Option<Arc<dyn AbiCompactionHandler>> {
    let mut best: Option<(u8, &Arc<dyn AbiCompactionHandler>)> = None;
    for entry in &contributions.entries {
        let Some(handler) = &entry.compaction_handler else {
            continue;
        };
        if entry.origin.is_untrusted_project(project_trusted) {
            continue;
        }
        if let Some(grants) = effective_grants
            && !grants
                .get(&entry.extension_id)
                .is_some_and(|g| g.contains(COMPACTION_REGISTER))
        {
            continue;
        }
        let rank = origin_trust_rank(&entry.origin);
        if best.is_none_or(|(best_rank, _)| rank >= best_rank) {
            best = Some((rank, handler));
        }
    }
    best.map(|(_, handler)| Arc::clone(handler))
}

/// Adapts an extension-contributed [`AbiCompactionHandler`] into
/// [`CompactionHandler`], persisting an `EntryKind::Compaction` entry when the
/// handler produces compacted messages.
#[cfg(feature = "extensions")]
pub struct AbiCompactionHandlerAdapter {
    handler: Arc<dyn AbiCompactionHandler>,
    store: Arc<dyn SessionStore>,
    scope_provider: Arc<dyn Fn() -> AbiExecutionScope + Send + Sync>,
    skill_load_cache: Option<Arc<dyn SkillLoadCache>>,
}

#[cfg(feature = "extensions")]
impl AbiCompactionHandlerAdapter {
    pub fn new(
        handler: Arc<dyn AbiCompactionHandler>,
        store: Arc<dyn SessionStore>,
        scope_provider: Arc<dyn Fn() -> AbiExecutionScope + Send + Sync>,
    ) -> Self {
        Self {
            handler,
            store,
            scope_provider,
            skill_load_cache: None,
        }
    }

    pub fn with_skill_cache(mut self, cache: Arc<dyn SkillLoadCache>) -> Self {
        self.skill_load_cache = Some(cache);
        self
    }
}

#[cfg(feature = "extensions")]
fn extract_compaction_summary(messages: &[Message]) -> String {
    let joined = messages
        .iter()
        .flat_map(|msg| msg.content.iter())
        .filter_map(|block| match block {
            ContentBlock::Text { text } if !text.trim().is_empty() => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n\n");
    if joined.is_empty() {
        "[extension compaction]".to_string()
    } else {
        joined
    }
}

#[cfg(feature = "extensions")]
#[async_trait]
impl CompactionHandler for AbiCompactionHandlerAdapter {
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
        let scope = (self.scope_provider)();
        let session_id = scope.session_id.clone();
        let session = self.store.load(&session_id)?;
        let expected_leaf = session.leaf.clone();
        let messages = session.project()?;
        let tokens_before = estimate_messages_tokens(&messages);
        let boundary_id = session.current_path()?.last().map(|entry| entry.id.clone());
        let request = AbiCompactionRequest {
            trigger,
            instructions: instructions.map(str::to_string),
            messages,
        };
        let result = self.handler.compact(request, &scope, cancel).await?;
        if cancel.is_cancelled() {
            return Err(LoomError::cancel());
        }
        let Some(compacted) = result.messages else {
            return Ok(None);
        };
        if let Some(boundary_id) = boundary_id {
            let summary = extract_compaction_summary(&compacted);
            self.store.append_transaction(&session_id, &mut |latest| {
                if cancel.is_cancelled() {
                    return Err(LoomError::cancel());
                }
                if latest.leaf != expected_leaf {
                    return Err(LoomError::session(
                        "session changed during compaction; retry compaction",
                    ));
                }
                Ok(Some(EntryKind::Compaction {
                    summary: summary.clone(),
                    replaces_up_to: boundary_id.clone(),
                    tokens_before: Some(tokens_before),
                    first_kept_entry_id: None,
                }))
            })?;
            if let Some(cache) = &self.skill_load_cache {
                cache.clear();
            }
        }
        Ok(Some(compacted))
    }
}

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
            max_output_tokens: None,
            run_before_hook: true,
        }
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
        if let Some(hooks) = &self.hooks
            && self.run_before_hook
        {
            let messages = self.store.load(&self.session_id)?.project()?;
            match loom_compaction::run_compact_before(hooks, &messages, cancel).await {
                Ok(true) => {}
                Ok(false) => return Ok(None),
                Err(error) => {
                    let _ = hooks
                        .emit(&HookEvent::CompactFailed {
                            error: error.message.clone(),
                        })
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
        let base_summarizer: Arc<dyn Summarizer> = match &self.middlewares {
            Some(resolver) => Arc::new(MiddlewareSummarizer::with_resolver(
                Arc::clone(&self.summarizer),
                Arc::clone(resolver),
            )),
            None => Arc::clone(&self.summarizer),
        };
        let summarizer: Arc<dyn Summarizer> = match &self.hooks {
            Some(hooks) => Arc::new(HookSummarizer {
                inner: base_summarizer,
                hooks: hooks.clone(),
            }),
            None => base_summarizer,
        };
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
                if self.run_before_hook
                    && let Some(hooks) = &self.hooks
                {
                    let _ = hooks
                        .emit(&HookEvent::CompactFailed {
                            error: error.message.clone(),
                        })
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
                if self.run_before_hook
                    && let Some(hooks) = &self.hooks
                {
                    let _ = hooks
                        .emit(&HookEvent::CompactFailed {
                            error: error.message.clone(),
                        })
                        .await;
                }
                return Err(error);
            }
        };
        if self.run_before_hook
            && let Some(hooks) = &self.hooks
        {
            let summary_len = match &entry.kind {
                EntryKind::Compaction { summary, .. } => summary.len(),
                _ => 0,
            };
            let _ = hooks.emit(&HookEvent::CompactAfter { summary_len }).await;
        }
        Ok(Some(projected))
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
                self.compact_forced(instructions, cancel).await
            }
            CompactionTrigger::Overflow { .. } | CompactionTrigger::Manual => {
                self.compact_forced(instructions, cancel).await
            }
        }
    }
}
