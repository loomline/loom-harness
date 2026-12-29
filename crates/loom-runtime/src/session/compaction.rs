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
    CancellationToken, CompactionTrigger, ErrorKind, ErrorPhase, HookEvent, HookRegistry,
    LoomError, Message, MiddlewareRegistry, Role, Usage,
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
#[cfg(feature = "extensions")]
use loom_session::{EntryId, SessionEntry};

use crate::context::pressure::{AnchorState, delta_since_anchor};
use crate::context::projector::RuntimeRequestProjector;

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
const COMPACTION_SUMMARY_PREFIX: &str = "[compaction summary]\n";

#[cfg(feature = "extensions")]
#[derive(Debug, Clone, PartialEq, Eq)]
struct ExtensionCompactionPersistence {
    summary: String,
    replaces_up_to: EntryId,
    first_kept_entry_id: Option<EntryId>,
}

#[cfg(feature = "extensions")]
fn message_matches_kept_entry(compacted: &Message, projected: &Message) -> bool {
    compacted.role == projected.role
        && compacted.content == projected.content
        && compacted.provenance == projected.provenance
        && compacted
            .stop_reason
            .as_ref()
            .is_none_or(|value| projected.stop_reason.as_ref() == Some(value))
        && compacted
            .usage
            .as_ref()
            .is_none_or(|value| projected.usage.as_ref() == Some(value))
        && compacted
            .provider
            .as_ref()
            .is_none_or(|value| projected.provider.as_ref() == Some(value))
        && compacted
            .model
            .as_ref()
            .is_none_or(|value| projected.model.as_ref() == Some(value))
}

#[cfg(feature = "extensions")]
fn is_valid_summary_message(message: &Message) -> bool {
    message.role == Role::User
        && message
            .content
            .iter()
            .all(|block| matches!(block, ContentBlock::Text { .. }))
}

#[cfg(feature = "extensions")]
fn extract_compaction_summary(messages: &[Message]) -> Result<String, LoomError> {
    let mut parts = Vec::new();
    for msg in messages {
        for block in &msg.content {
            if let ContentBlock::Text { text } = block {
                let normalized = if parts.is_empty() {
                    text.strip_prefix(COMPACTION_SUMMARY_PREFIX).unwrap_or(text)
                } else {
                    text.as_str()
                };
                if !normalized.trim().is_empty() {
                    parts.push(normalized);
                }
            }
        }
    }
    if parts.is_empty() {
        return Err(LoomError::session(
            "extension compaction returned an empty or whitespace-only summary",
        ));
    }
    Ok(parts.join("\n\n"))
}

#[cfg(feature = "extensions")]
fn validate_kept_suffix_tool_pairing(
    kept_entries: &[(Option<EntryId>, Message)],
) -> Result<(), LoomError> {
    let Some((_, first_kept)) = kept_entries.first() else {
        return Ok(());
    };
    if first_kept.role == Role::Tool {
        return Err(LoomError::session(
            "extension compaction kept suffix starts with a tool result without its matching tool call",
        ));
    }
    let mut introduced_call_ids = std::collections::HashSet::new();
    for (_, message) in kept_entries {
        for block in &message.content {
            if let ContentBlock::ToolResult { tool_call_id, .. } = block
                && !introduced_call_ids.contains(tool_call_id.as_str())
            {
                return Err(LoomError::session(format!(
                    "extension compaction kept suffix contains tool result `{tool_call_id}` without a matching earlier assistant tool call"
                )));
            }
        }
        if message.role == Role::Assistant {
            for block in &message.content {
                if let ContentBlock::ToolCall { id, .. } = block {
                    introduced_call_ids.insert(id.as_str());
                }
            }
        }
    }
    Ok(())
}

#[cfg(feature = "extensions")]
fn derive_extension_compaction_persistence(
    projected_entries: &[(Option<EntryId>, Message)],
    path: &[&SessionEntry],
    compacted: &[Message],
) -> Result<Option<ExtensionCompactionPersistence>, LoomError> {
    let Some(last_entry_id) = path.last().map(|entry| entry.id.clone()) else {
        return Ok(None);
    };

    // Returning the exact current projected transcript unchanged (including
    // already-compacted transcripts starting with an unbacked summary or
    // PromptSnapshot-only sessions with an empty projection) is a no-op.
    if compacted.len() == projected_entries.len()
        && compacted
            .iter()
            .zip(projected_entries.iter())
            .all(|(comp, (_, proj))| message_matches_kept_entry(comp, proj))
    {
        return Ok(None);
    }

    if compacted.is_empty() {
        return Err(LoomError::session(
            "extension compaction returned an empty message list",
        ));
    }

    // Match the longest backed suffix of `projected_entries` from the tail of
    // `compacted`, stopping before any unbacked synthetic summary entry.
    let mut kept_len = 0usize;
    while kept_len < compacted.len() && kept_len < projected_entries.len() {
        let comp_idx = compacted.len() - 1 - kept_len;
        let proj_idx = projected_entries.len() - 1 - kept_len;
        let (entry_id, projected_msg) = &projected_entries[proj_idx];
        if entry_id.is_none() || !message_matches_kept_entry(&compacted[comp_idx], projected_msg) {
            break;
        }
        kept_len += 1;
    }

    // A single-message User text summary whose text happens to match the last
    // backed message is a full-replacement summary rather than pure truncation.
    if compacted.len() == 1 && kept_len == 1 && is_valid_summary_message(&compacted[0]) {
        kept_len = 0;
    }

    let summary_prefix = &compacted[..compacted.len() - kept_len];

    if summary_prefix.is_empty() {
        return Err(LoomError::session(
            "extension compaction omitted a summary message before the kept suffix",
        ));
    }

    if summary_prefix
        .iter()
        .any(|msg| !is_valid_summary_message(msg))
    {
        return Err(LoomError::session(
            "extension compaction returned structured or non-user content outside the kept session suffix",
        ));
    }

    let summary = extract_compaction_summary(summary_prefix)?;

    if kept_len == 0 {
        return Ok(Some(ExtensionCompactionPersistence {
            summary,
            replaces_up_to: last_entry_id,
            first_kept_entry_id: None,
        }));
    }

    let first_kept_proj_idx = projected_entries.len() - kept_len;
    if first_kept_proj_idx == 0 {
        return Err(LoomError::session(
            "extension compaction prepended a summary without replacing any session entries",
        ));
    }

    validate_kept_suffix_tool_pairing(&projected_entries[first_kept_proj_idx..])?;

    let first_kept_id = projected_entries[first_kept_proj_idx]
        .0
        .clone()
        .expect("matched kept suffix entry must have a backing EntryId");

    let replaces_up_to = projected_entries[..first_kept_proj_idx]
        .iter()
        .rev()
        .find_map(|(entry_id, _)| entry_id.clone())
        .or_else(|| {
            path.iter().rev().find_map(|entry| match &entry.kind {
                EntryKind::Compaction { replaces_up_to, .. } => Some(replaces_up_to.clone()),
                _ => None,
            })
        })
        .or_else(|| {
            path.iter()
                .position(|entry| entry.id == first_kept_id)
                .and_then(|pos| pos.checked_sub(1).map(|prev| path[prev].id.clone()))
        })
        .unwrap_or_else(|| first_kept_id.clone());

    Ok(Some(ExtensionCompactionPersistence {
        summary,
        replaces_up_to,
        first_kept_entry_id: Some(first_kept_id),
    }))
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
        let path = session.current_path()?;
        let projected_entries = session.project_entries()?;
        let messages: Vec<Message> = projected_entries
            .iter()
            .map(|(_, message)| message.clone())
            .collect();
        let tokens_before = estimate_messages_tokens(&messages);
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
        let Some(plan) =
            derive_extension_compaction_persistence(&projected_entries, &path, &compacted)?
        else {
            return Ok(None);
        };
        let boundary = plan
            .first_kept_entry_id
            .as_deref()
            .unwrap_or(plan.replaces_up_to.as_str())
            .to_string();
        self.store.append_transaction(&session_id, &mut |latest| {
            if cancel.is_cancelled() {
                return Err(LoomError::cancel());
            }
            if latest.leaf != expected_leaf {
                return Err(LoomError::session(
                    "session changed during compaction; retry compaction",
                ));
            }
            let boundary_on_path = latest
                .current_path()?
                .iter()
                .any(|entry| entry.id == boundary);
            if !boundary_on_path {
                return Err(LoomError::session(
                    "compaction boundary is no longer on the session path",
                ));
            }
            Ok(Some(EntryKind::Compaction {
                summary: plan.summary.clone(),
                replaces_up_to: plan.replaces_up_to.clone(),
                tokens_before: Some(tokens_before),
                first_kept_entry_id: plan.first_kept_entry_id.clone(),
            }))
        })?;
        // Once the compaction entry is committed to the session store, always
        // complete cache invalidation and canonical re-projection cleanly even
        // if cancellation arrived after commit.
        if let Some(cache) = &self.skill_load_cache {
            cache.clear();
        }
        let projected = self.store.load(&session_id)?.project()?;
        Ok(Some(projected))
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
                        .emit(&HookEvent::CompactFailed {
                            error: thrash_err.message.clone(),
                        })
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
            .and_then(|p| p.soft_limit_tokens().or_else(|| p.input_limit_tokens()))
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
                self.record_compaction_error(&error);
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
            let _ = hooks.emit(&HookEvent::CompactAfter { summary_len }).await;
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
                if let Some(state) = &self.thrash_state {
                    let limit = self
                        .request_projector
                        .as_ref()
                        .and_then(|p| p.soft_limit_tokens().or_else(|| p.input_limit_tokens()))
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
