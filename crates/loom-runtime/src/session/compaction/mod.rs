//! Session-backed generic compaction handler.
//!
//! The handler projects the session log, asks the configured summarizer to
//! compact when usage or the configured threshold requires it, and returns the
//! replacement messages expected by `CompactionMiddleware`. Hosts needing
//! media materialization or custom policy inject their own
//! `loom_compaction::CompactionHandler` through `RuntimeHooks`.

#[cfg(feature = "extensions")]
mod abi;
mod handler;

#[cfg(feature = "extensions")]
pub use abi::AbiCompactionHandlerAdapter;
#[cfg(feature = "extensions")]
pub(crate) use abi::select_extension_compaction_handler;
pub use handler::RuntimeCompactionHandler;

use std::sync::Arc;

use async_trait::async_trait;
use loom_compaction::{estimate_message_tokens, estimate_messages_tokens};
use loom_core::{
    CancellationToken, ErrorKind, ErrorPhase, HookRegistry, LoomError, Message, MiddlewareRegistry,
    Role, Usage,
};
use loom_session::{CompactionConfig, EntryKind, MiddlewareSummarizer, Session, Summarizer};

use crate::context::pressure::{AnchorState, delta_since_anchor};

/// Default number of consecutive low-gain or limit-re-hitting compactions
/// before tripping [`ErrorKind::CompactionThrashing`].
pub const DEFAULT_COMPACTION_THRASH_THRESHOLD: u32 = 2;

/// Tracks cross-turn and intra-turn compaction effectiveness to stop
/// unproductive compaction loops with [`ErrorKind::CompactionThrashing`].
#[derive(Debug, Clone)]
pub struct CompactionThrashState {
    threshold: u32,
    consecutive_low_gain: u32,
    consecutive_rehit: u32,
    last_compacted_tokens: Option<usize>,
    pending_thrash_reason: Option<String>,
    total_failures: u64,
    total_thrash_trips: u64,
}

impl Default for CompactionThrashState {
    fn default() -> Self {
        Self::new(DEFAULT_COMPACTION_THRASH_THRESHOLD)
    }
}

impl CompactionThrashState {
    pub fn new(threshold: u32) -> Self {
        Self {
            threshold,
            consecutive_low_gain: 0,
            consecutive_rehit: 0,
            last_compacted_tokens: None,
            pending_thrash_reason: None,
            total_failures: 0,
            total_thrash_trips: 0,
        }
    }

    /// Clear active thrash streaks (used on branch switch, fork, or meaningful
    /// forward progress).
    pub fn reset_streaks(&mut self) {
        self.consecutive_low_gain = 0;
        self.consecutive_rehit = 0;
        self.last_compacted_tokens = None;
        self.pending_thrash_reason = None;
    }

    /// Reset all streaks and counters (used on new session, session switch, or
    /// security erasure).
    pub fn reset_all(&mut self) {
        self.reset_streaks();
        self.total_failures = 0;
        self.total_thrash_trips = 0;
    }

    /// Trip [`ErrorKind::CompactionThrashing`] strictly pre-commit when prior
    /// compactions or pressure re-hits already crossed `threshold`.
    pub fn check_pre_commit(&mut self) -> Result<(), LoomError> {
        if self.threshold == 0 {
            return Ok(());
        }
        if let Some(reason) = self.pending_thrash_reason.take() {
            self.total_thrash_trips = self.total_thrash_trips.saturating_add(1);
            return Err(self.thrash_error(reason));
        }
        if self.consecutive_low_gain >= self.threshold {
            self.total_thrash_trips = self.total_thrash_trips.saturating_add(1);
            return Err(self.thrash_error(format!(
                "compaction thrashing detected: low net reduction for {count} consecutive compactions",
                count = self.consecutive_low_gain
            )));
        }
        if self.consecutive_rehit >= self.threshold {
            self.total_thrash_trips = self.total_thrash_trips.saturating_add(1);
            return Err(self.thrash_error(format!(
                "compaction thrashing detected: limit re-hit {count} consecutive times",
                count = self.consecutive_rehit
            )));
        }
        Ok(())
    }

    /// Record that a request re-evaluated compaction pressure after a prior
    /// compaction. Returns `Err(CompactionThrashing)` when repeated
    /// post-compaction re-hits reach `threshold`.
    pub fn record_request_pressure(
        &mut self,
        request_tokens: usize,
        limit: Option<usize>,
    ) -> Result<(), LoomError> {
        if self.threshold > 0
            && (self.pending_thrash_reason.is_some()
                || self.consecutive_low_gain >= self.threshold
                || self.consecutive_rehit >= self.threshold)
        {
            return self.check_pre_commit();
        }
        let Some(lim) = limit.filter(|&l| l > 0) else {
            self.last_compacted_tokens = None;
            return Ok(());
        };
        if self.last_compacted_tokens.is_some() {
            if request_tokens >= lim {
                self.consecutive_rehit = self.consecutive_rehit.saturating_add(1);
                self.last_compacted_tokens = None;
                if self.threshold > 0 && self.consecutive_rehit >= self.threshold {
                    self.total_thrash_trips = self.total_thrash_trips.saturating_add(1);
                    return Err(self.thrash_error(format!(
                        "compaction thrashing detected: request re-hit limit ({request_tokens} >= {lim}) {count} consecutive times",
                        count = self.consecutive_rehit
                    )));
                }
            } else {
                self.consecutive_rehit = 0;
                self.last_compacted_tokens = None;
            }
        }
        Ok(())
    }

    /// Record net token reduction of a committed compaction without returning
    /// an error post-commit. Any threshold breach is armed for pre-commit
    /// rejection on the next compaction attempt.
    pub fn observe_compaction_result(
        &mut self,
        tokens_before: usize,
        tokens_after: usize,
        limit: Option<usize>,
    ) {
        let net_savings = tokens_before.saturating_sub(tokens_after);
        let min_savings = (tokens_before / 20).max(1);
        if tokens_before > 0 && net_savings < min_savings {
            self.consecutive_low_gain = self.consecutive_low_gain.saturating_add(1);
        } else {
            self.consecutive_low_gain = 0;
        }
        if let Some(lim) = limit.filter(|&l| l > 0) {
            if tokens_after >= lim {
                self.consecutive_rehit = self.consecutive_rehit.saturating_add(1);
                // Count this over-limit compaction once here so the immediately
                // following `record_request_pressure` does not double-count it.
                self.last_compacted_tokens = None;
            } else {
                self.consecutive_rehit = 0;
                self.last_compacted_tokens = Some(tokens_after);
            }
        } else {
            self.last_compacted_tokens = None;
        }
        if self.threshold > 0 && self.consecutive_low_gain >= self.threshold {
            self.pending_thrash_reason = Some(format!(
                "compaction thrashing detected: low net reduction ({tokens_before} -> {tokens_after}, saved {net_savings} < {min_savings}) for {count} consecutive compactions",
                count = self.consecutive_low_gain
            ));
        } else if self.threshold > 0 && self.consecutive_rehit >= self.threshold {
            self.pending_thrash_reason = Some(format!(
                "compaction thrashing detected: compacted transcript ({tokens_after} tokens) remains at or above limit {limit:?} for {count} consecutive compactions",
                count = self.consecutive_rehit
            ));
        } else {
            self.pending_thrash_reason = None;
        }
    }

    /// Record net token reduction of a committed compaction and detect
    /// consecutive low-gain or still-over-limit outcomes.
    pub fn record_compaction_result(
        &mut self,
        tokens_before: usize,
        tokens_after: usize,
        limit: Option<usize>,
    ) -> Result<(), LoomError> {
        self.observe_compaction_result(tokens_before, tokens_after, limit);
        self.check_pre_commit()
    }

    pub fn record_failure(&mut self) {
        self.total_failures = self.total_failures.saturating_add(1);
    }

    pub fn stats(&self) -> (u64, u64) {
        (self.total_failures, self.total_thrash_trips)
    }

    fn thrash_error(&self, message: String) -> LoomError {
        LoomError::new(ErrorKind::CompactionThrashing, message)
            .with_phase(ErrorPhase::Compaction)
            .with_retryable(false)
    }
}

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
                usage: o, origin, ..
            } if origin.is_main() => {
                usage = Some(*o);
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
    let mut budget = config.context_budget();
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

/// Terminal [`Summarizer`] wrapper that consults `compact.summary` claim hooks
/// before falling back to `inner`.
///
/// Placed inside [`MiddlewareSummarizer`] by [`wrap_compaction_summarizer`] so
/// the `compaction` middleware onion wraps both claimed summaries and fallback
/// LLM summaries.
pub struct HookSummarizer {
    inner: Arc<dyn Summarizer>,
    hooks: HookRegistry,
}

impl HookSummarizer {
    pub fn new(inner: Arc<dyn Summarizer>, hooks: HookRegistry) -> Self {
        Self { inner, hooks }
    }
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

    async fn summarize_turn_prefix_with_cancel(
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
            || inner.summarize_turn_prefix_with_cancel(messages, instructions, cancel),
        )
        .await
    }
}

/// Compose a base [`Summarizer`] with optional `compact.summary` hooks at the
/// terminal summarizer inside an optional `Middleware::compaction` onion.
pub fn wrap_compaction_summarizer(
    base: Arc<dyn Summarizer>,
    hooks: Option<HookRegistry>,
    middlewares: Option<MiddlewareRegistryResolver>,
) -> Arc<dyn Summarizer> {
    let terminal: Arc<dyn Summarizer> = match hooks {
        Some(hooks) => Arc::new(HookSummarizer::new(base, hooks)),
        None => base,
    };
    match middlewares {
        Some(resolver) => Arc::new(MiddlewareSummarizer::with_resolver(terminal, resolver)),
        None => terminal,
    }
}
