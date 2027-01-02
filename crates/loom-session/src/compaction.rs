use std::collections::HashSet;
use std::future::Future;
use std::sync::Arc;
use std::task::Poll;

use async_trait::async_trait;
use loom_compaction::{
    CHARS_PER_TOKEN_ESTIMATE, ContextBudget, DEFAULT_RESERVE_RATIO, DEFAULT_SAFETY_MARGIN_TOKENS,
    media_token_estimate,
};
use loom_core::{CancellationToken, ContentBlock, LoomError, Message, MiddlewareRegistry, Role};

use crate::entry::{EntryId, EntryKind, SessionEntry};
use crate::session::{
    Session, effective_messages, is_subagent_notification_message, is_synthetic_summary_message,
    is_task_notification_message,
};
use crate::store::SessionStore;

#[derive(Debug, Clone)]
pub struct CompactionConfig {
    /// Context window size in tokens.
    pub context_window: usize,
    /// Fraction of the context reserved (unused for input) when
    /// `max_output_tokens` is unset, default 0.2.
    pub reserve_ratio: f64,
    /// Recent user turns to keep verbatim when the transcript fits within
    /// `keep_recent_tokens`, default 2.
    pub keep_turns: usize,
    /// Approximate token budget for the kept suffix, default 20000. When the
    /// transcript exceeds this budget the cut point is chosen by tokens and may
    /// split the newest user turn at an assistant message so an over-budget
    /// single turn can still compact. Zero disables the budget fallback.
    pub keep_recent_tokens: usize,
    /// Optional explicit output token cap passed into [`ContextBudget`].
    /// When set, `reserve_tokens()` uses `max_output_tokens +
    /// safety_margin_tokens` instead of `reserve_ratio`.
    pub max_output_tokens: Option<usize>,
    /// Safety margin added on top of explicit `max_output_tokens`, matching
    /// [`ContextBudget`].
    pub safety_margin_tokens: usize,
}

impl CompactionConfig {
    pub fn new(context_window: usize) -> Self {
        Self {
            context_window,
            reserve_ratio: DEFAULT_RESERVE_RATIO,
            keep_turns: 2,
            keep_recent_tokens: 20_000,
            max_output_tokens: None,
            safety_margin_tokens: DEFAULT_SAFETY_MARGIN_TOKENS,
        }
    }

    pub fn with_max_output_tokens(mut self, max_output_tokens: Option<usize>) -> Self {
        self.max_output_tokens = max_output_tokens;
        self
    }

    pub fn with_safety_margin_tokens(mut self, safety_margin_tokens: usize) -> Self {
        self.safety_margin_tokens = safety_margin_tokens;
        self
    }

    /// Unified [`ContextBudget`] mirroring this compaction configuration.
    pub fn context_budget(&self) -> ContextBudget {
        ContextBudget::new(self.context_window)
            .with_reserve_ratio(self.reserve_ratio)
            .with_max_output_tokens(self.max_output_tokens)
            .with_safety_margin_tokens(self.safety_margin_tokens)
    }

    /// Tokens reserved for model output plus safety margin.
    pub fn reserve_tokens(&self) -> usize {
        self.context_budget().output_reserve()
    }

    /// Input token budget available before the reserved output space.
    pub fn input_budget(&self) -> usize {
        self.context_budget().input_limit()
    }
}

fn count_block_chars(blocks: &[ContentBlock]) -> usize {
    blocks
        .iter()
        .map(|block| match block {
            ContentBlock::Text { text } => text.chars().count(),
            ContentBlock::Thinking { thinking, .. } => thinking.chars().count(),
            ContentBlock::ToolCall {
                name, arguments, ..
            } => {
                let args = serde_json::to_string(arguments).unwrap_or_default();
                name.chars().count() + args.chars().count()
            }
            ContentBlock::ToolResult { content, .. } => count_block_chars(content),
            // Media payloads are base64 and wildly overstate token usage; use
            // the same flat per-kind token budget as core's request estimator.
            ContentBlock::Media { kind, .. } => {
                media_token_estimate(kind).saturating_mul(CHARS_PER_TOKEN_ESTIMATE)
            }
            ContentBlock::Hint { hint } => hint.chars().count(),
            ContentBlock::Custom { kind, data } => {
                let data = serde_json::to_string(data).unwrap_or_default();
                kind.chars().count() + data.chars().count()
            }
        })
        .sum()
}

pub fn estimate_message_tokens(message: &Message) -> usize {
    count_block_chars(&message.content).div_ceil(4)
}

pub fn estimate_tokens(messages: &[Message]) -> usize {
    messages.iter().map(estimate_message_tokens).sum()
}

pub fn needs_compaction(messages: &[Message], config: &CompactionConfig) -> bool {
    needs_compaction_with_usage(messages, config, None)
}

/// Usage-driven compaction trigger. A provider-reported input token count wins
/// over the local character estimate because it reflects the real request.
/// Delegates directly to [`ContextBudget::needs_compaction`] so `loom-session`
/// and `loom-compaction` share one exact threshold formula.
pub fn needs_compaction_with_usage(
    messages: &[Message],
    config: &CompactionConfig,
    last_input_tokens: Option<u64>,
) -> bool {
    let budget = config.context_budget();
    let effective = match last_input_tokens {
        Some(tokens) => usize::try_from(tokens).unwrap_or(usize::MAX),
        None => estimate_tokens(messages),
    };
    budget.needs_compaction(effective)
}

#[derive(Debug, Clone, PartialEq)]
pub struct CompactionPlan {
    pub replaces_up_to: EntryId,
    /// Backing entry id of the first kept message. Synthetic summary messages
    /// have no entry id and are skipped; `None` when no kept message is backed.
    pub first_kept_entry_id: Option<EntryId>,
    pub messages_to_summarize: Vec<Message>,
    /// Early messages of the split user turn summarized separately so the
    /// original request stays available without keeping the whole turn.
    pub turn_prefix_messages: Vec<Message>,
    pub is_split_turn: bool,
    pub kept_messages: Vec<Message>,
    pub estimated_tokens: usize,
}

/// Plan compaction for the session's current leaf. Returns `Ok(None)` if not
/// needed or if there are no older turns to summarize.
pub fn plan_compaction(
    session: &Session,
    config: &CompactionConfig,
) -> Result<Option<CompactionPlan>, LoomError> {
    plan_compaction_with(session, config, false)
}

/// Like [`plan_compaction`], but plans even when the estimated token count is
/// below the threshold (used by an explicit `/compact` command).
pub fn plan_compaction_forced(
    session: &Session,
    config: &CompactionConfig,
) -> Result<Option<CompactionPlan>, LoomError> {
    plan_compaction_with(session, config, true)
}

/// Entry IDs whose projected `Role::User` messages carry synthetic context
/// (branch summaries, extension content, or background notifications) rather
/// than user-initiated turn boundaries.
fn non_turn_boundary_entry_ids<'a>(path: &[&'a SessionEntry]) -> HashSet<&'a str> {
    path.iter()
        .filter_map(|entry| {
            matches!(
                entry.kind,
                EntryKind::BranchSummary { .. }
                    | EntryKind::ExtensionContent { .. }
                    | EntryKind::SubagentNotification { .. }
                    | EntryKind::TaskNotification { .. }
            )
            .then_some(entry.id.as_str())
        })
        .collect()
}

fn is_non_turn_user_context(
    entry_id: Option<&EntryId>,
    message: &Message,
    non_turn_ids: &HashSet<&str>,
) -> bool {
    if is_synthetic_summary_message(message)
        || is_subagent_notification_message(message)
        || is_task_notification_message(message)
    {
        return true;
    }
    entry_id.is_some_and(|id| non_turn_ids.contains(id.as_str()))
}

fn build_turns(
    effective: &[(Option<EntryId>, Message)],
    non_turn_ids: &HashSet<&str>,
) -> Vec<Vec<usize>> {
    let mut turns: Vec<Vec<usize>> = Vec::new();
    let mut preamble: Vec<usize> = Vec::new();
    for (idx, (entry_id, message)) in effective.iter().enumerate() {
        if is_non_turn_user_context(entry_id.as_ref(), message, non_turn_ids) {
            // Summaries, extension content, and background notifications attach
            // to the surrounding turn instead of starting a new user turn;
            // leading non-turn entries form the first turn's preamble.
            if let Some(last) = turns.last_mut() {
                last.push(idx);
            } else {
                preamble.push(idx);
            }
            continue;
        }
        if message.role == Role::User || turns.is_empty() {
            let mut turn = std::mem::take(&mut preamble);
            turn.push(idx);
            turns.push(turn);
        } else if let Some(last) = turns.last_mut() {
            last.push(idx);
        }
    }
    if !preamble.is_empty() {
        turns.push(preamble);
    }
    turns
}

fn build_plan(
    effective: &[(Option<EntryId>, Message)],
    path: &[&SessionEntry],
    turns: &[Vec<usize>],
    split_at: usize,
) -> Result<Option<CompactionPlan>, LoomError> {
    let mut messages_to_summarize = Vec::new();
    let mut replaces_up_to: Option<EntryId> = None;
    for turn in &turns[..split_at] {
        for &idx in turn {
            let (entry_id, message) = &effective[idx];
            if let Some(entry_id) = entry_id {
                replaces_up_to = Some(entry_id.clone());
            }
            messages_to_summarize.push(message.clone());
        }
    }

    let mut kept_messages = Vec::new();
    let mut first_kept_entry_id: Option<EntryId> = None;
    for turn in &turns[split_at..] {
        for &idx in turn {
            let (entry_id, message) = &effective[idx];
            if first_kept_entry_id.is_none()
                && let Some(entry_id) = entry_id
            {
                first_kept_entry_id = Some(entry_id.clone());
            }
            kept_messages.push(message.clone());
        }
    }

    let replaces_up_to = match replaces_up_to {
        Some(entry_id) => entry_id,
        None => {
            // Only synthetic summary messages were summarized: keep pointing at
            // the existing compaction boundary.
            let existing_boundary = path.iter().rev().find_map(|entry| match &entry.kind {
                EntryKind::Compaction { replaces_up_to, .. } => Some(replaces_up_to.clone()),
                _ => None,
            });
            match existing_boundary {
                Some(boundary) => boundary,
                None => return Ok(None),
            }
        }
    };

    let estimated_tokens: usize = effective
        .iter()
        .map(|(_, message)| estimate_message_tokens(message))
        .sum();
    Ok(Some(CompactionPlan {
        replaces_up_to,
        first_kept_entry_id,
        messages_to_summarize,
        turn_prefix_messages: Vec::new(),
        is_split_turn: false,
        kept_messages,
        estimated_tokens,
    }))
}

/// Plans a compaction cut by the `keep_recent_tokens` suffix budget. The walk
/// goes newest-to-oldest and stops at the nearest valid cut (a user turn
/// boundary or assistant message backed by an entry, never a tool result, never
/// a non-turn notification/summary/extension message, and never inside an open
/// `ToolCall -> ToolResult` span). A cut on an assistant message splits its
/// user turn: earlier messages of that turn become `turn_prefix_messages` and
/// only the suffix from the cut is kept.
fn plan_with_token_budget(
    effective: &[(Option<EntryId>, Message)],
    path: &[&SessionEntry],
    non_turn_ids: &HashSet<&str>,
    keep_recent_tokens: usize,
    allow_summary_only_resummarize: bool,
) -> Option<CompactionPlan> {
    if keep_recent_tokens == 0 {
        return None;
    }
    let total_tokens: usize = effective
        .iter()
        .map(|(_, message)| estimate_message_tokens(message))
        .sum();
    if total_tokens <= keep_recent_tokens {
        return None;
    }
    // Bound each open `ToolCall -> ToolResult` span to the contiguous
    // tool-response region immediately following the Assistant message (any
    // `Role::Tool` or non-turn `Role::User` context). Stopping at the next
    // real user turn or assistant message prevents an abandoned call from
    // locking out cuts at a later reused call id, while recording the last
    // matching result protects multi-result spans with interleaved context.
    let mut max_open_result_idx: Option<usize> = None;
    let mut valid_cuts: Vec<usize> = Vec::new();
    for (index, (entry_id, message)) in effective.iter().enumerate() {
        let inside_open_span = max_open_result_idx.is_some_and(|end| index <= end);
        let is_non_turn = is_non_turn_user_context(entry_id.as_ref(), message, non_turn_ids);
        if entry_id.is_some()
            && !inside_open_span
            && (message.role == Role::Assistant || (message.role == Role::User && !is_non_turn))
        {
            valid_cuts.push(index);
        }
        if message.role == Role::Assistant {
            let call_ids: HashSet<&str> = message
                .content
                .iter()
                .filter_map(|block| match block {
                    ContentBlock::ToolCall { id, .. } => Some(id.as_str()),
                    _ => None,
                })
                .collect();
            if !call_ids.is_empty() {
                for (pos, (pos_entry_id, pos_msg)) in effective.iter().enumerate().skip(index + 1) {
                    if pos_msg.role == Role::Tool {
                        let matches_call = pos_msg.content.iter().any(|block| match block {
                            ContentBlock::ToolResult { tool_call_id, .. } => {
                                call_ids.contains(tool_call_id.as_str())
                            }
                            _ => false,
                        });
                        if matches_call {
                            max_open_result_idx =
                                Some(max_open_result_idx.map_or(pos, |cur| cur.max(pos)));
                        }
                    } else if pos_msg.role == Role::User
                        && is_non_turn_user_context(pos_entry_id.as_ref(), pos_msg, non_turn_ids)
                    {
                        continue;
                    } else {
                        break;
                    }
                }
            }
        }
    }
    if valid_cuts.is_empty() {
        return None;
    }
    let mut accumulated = 0usize;
    let mut cut_index = None;
    for index in (0..effective.len()).rev() {
        let tokens = estimate_message_tokens(&effective[index].1);
        if tokens == 0 {
            continue;
        }
        accumulated = accumulated.saturating_add(tokens);
        if accumulated >= keep_recent_tokens {
            cut_index = Some(
                valid_cuts
                    .iter()
                    .copied()
                    .find(|&candidate| candidate >= index)
                    .unwrap_or(*valid_cuts.last().expect("valid cuts non-empty")),
            );
            break;
        }
    }
    let initial_cut = cut_index?;
    // Prefer a cut that covers at least one backed entry so token-budget
    // compaction advances the boundary instead of emitting a no-op plan that
    // only re-summarizes a prior synthetic summary. Only forced compaction
    // (`/compact`) may fall back to re-summarizing a synthetic-only prefix
    // when no later cut exists and that synthetic prefix itself exceeds
    // `keep_recent_tokens`.
    let cut_index = valid_cuts
        .iter()
        .copied()
        .find(|&candidate| {
            candidate >= initial_cut
                && effective[..candidate]
                    .iter()
                    .any(|(entry_id, _)| entry_id.is_some())
        })
        .or_else(|| {
            if !allow_summary_only_resummarize {
                return None;
            }
            let prefix_tokens: usize = effective[..initial_cut]
                .iter()
                .map(|(_, message)| estimate_message_tokens(message))
                .sum();
            (prefix_tokens > keep_recent_tokens).then_some(initial_cut)
        })?;
    let cut_message = &effective[cut_index].1;
    let split_start = (cut_message.role == Role::Assistant)
        .then(|| {
            effective[..cut_index]
                .iter()
                .rposition(|(entry_id, message)| {
                    message.role == Role::User
                        && !is_non_turn_user_context(entry_id.as_ref(), message, non_turn_ids)
                })
        })
        .flatten();
    let is_split_turn = split_start.is_some();
    let history_end = split_start.unwrap_or(cut_index);
    let messages_to_summarize: Vec<Message> = effective[..history_end]
        .iter()
        .map(|(_, message)| message.clone())
        .collect();
    let turn_prefix_messages: Vec<Message> = match split_start {
        Some(start) => effective[start..cut_index]
            .iter()
            .map(|(_, message)| message.clone())
            .collect(),
        None => Vec::new(),
    };
    if messages_to_summarize.is_empty() && turn_prefix_messages.is_empty() {
        return None;
    }
    let replaces_up_to = match effective[..cut_index]
        .iter()
        .rev()
        .find_map(|(entry_id, _)| entry_id.clone())
    {
        Some(entry_id) => entry_id,
        None => path.iter().rev().find_map(|entry| match &entry.kind {
            EntryKind::Compaction { replaces_up_to, .. } => Some(replaces_up_to.clone()),
            _ => None,
        })?,
    };
    let first_kept_entry_id = effective[cut_index].0.clone();
    let kept_messages = effective[cut_index..]
        .iter()
        .map(|(_, message)| message.clone())
        .collect();
    Some(CompactionPlan {
        replaces_up_to,
        first_kept_entry_id,
        messages_to_summarize,
        turn_prefix_messages,
        is_split_turn,
        kept_messages,
        estimated_tokens: total_tokens,
    })
}

fn is_unanswered_user_turn(
    effective: &[(Option<EntryId>, Message)],
    turn: &[usize],
    non_turn_ids: &HashSet<&str>,
) -> bool {
    let mut saw_user = false;
    for &idx in turn {
        let (entry_id, message) = &effective[idx];
        if is_non_turn_user_context(entry_id.as_ref(), message, non_turn_ids) {
            continue;
        }
        if message.role == Role::User {
            saw_user = true;
        } else {
            return false;
        }
    }
    saw_user
}

/// Number of completed turns considered for `keep_turns`. When user input is
/// persisted before compaction runs, the trailing turn is an unanswered
/// `Role::User` message; exclude it when earlier turns exist so the pending
/// prompt is kept verbatim without consuming a slot of `keep_turns`.
fn completed_turn_count(
    effective: &[(Option<EntryId>, Message)],
    turns: &[Vec<usize>],
    non_turn_ids: &HashSet<&str>,
) -> usize {
    if turns.len() > 1
        && let Some(last) = turns.last()
        && is_unanswered_user_turn(effective, last, non_turn_ids)
    {
        turns.len() - 1
    } else {
        turns.len()
    }
}

fn split_at_plan(
    session: &Session,
    config: &CompactionConfig,
    use_token_budget: bool,
    allow_pending_turn_fallback: bool,
    split_at: impl FnOnce(&[(Option<EntryId>, Message)], &[Vec<usize>], usize) -> usize,
) -> Result<Option<CompactionPlan>, LoomError> {
    let path = session.current_path()?;
    let effective = effective_messages(&path)?;
    let non_turn_ids = non_turn_boundary_entry_ids(&path);

    // v2 projection never contains System messages, so an empty effective
    // transcript means there is nothing to compact. Likewise a transcript made
    // only of synthetic summaries (for example after a compaction that kept no
    // backed messages) must not re-summarize its own summary, regardless of
    // `keep_turns`.
    if effective.is_empty()
        || effective
            .iter()
            .all(|(_, message)| is_synthetic_summary_message(message))
    {
        return Ok(None);
    }

    if use_token_budget
        && let Some(plan) = plan_with_token_budget(
            &effective,
            &path,
            &non_turn_ids,
            config.keep_recent_tokens,
            allow_pending_turn_fallback,
        )
    {
        return Ok(Some(plan));
    }
    let turns = build_turns(&effective, &non_turn_ids);
    let completed = completed_turn_count(&effective, &turns, &non_turn_ids);
    // Prefer preserving `keep_turns` completed turns plus the trailing
    // unanswered user prompt. When forced (overflow recovery or explicit
    // `/compact`) and `completed <= keep_turns`, fall back to `turns.len()` so
    // an overflowing prompt after `keep_turns` large turns can still compact
    // the oldest completed turn(s) instead of returning `None`.
    let effective_turns = if completed > config.keep_turns {
        completed
    } else if allow_pending_turn_fallback && turns.len() > config.keep_turns {
        turns.len()
    } else {
        return Ok(None);
    };
    let split_at = split_at(&effective, &turns, effective_turns);
    build_plan(&effective, &path, &turns, split_at)
}

fn plan_compaction_with(
    session: &Session,
    config: &CompactionConfig,
    force: bool,
) -> Result<Option<CompactionPlan>, LoomError> {
    let projected = session.project()?;
    if !force && !needs_compaction(&projected, config) {
        return Ok(None);
    }
    split_at_plan(session, config, true, force, |_, _, effective_turns| {
        effective_turns - config.keep_turns
    })
}

/// Plan a partial compaction: summarize the fewest oldest whole turns so the
/// remaining transcript estimate is at or below `target_tokens`. Always
/// summarizes at least one older turn and never touches the newest
/// `keep_turns` turns.
pub fn plan_partial_compaction(
    session: &Session,
    config: &CompactionConfig,
    target_tokens: usize,
) -> Result<Option<CompactionPlan>, LoomError> {
    split_at_plan(
        session,
        config,
        false,
        false,
        |effective, turns, completed| {
            let max_summable = completed - config.keep_turns;
            let turn_tokens: Vec<usize> = turns
                .iter()
                .map(|turn| {
                    turn.iter()
                        .map(|&idx| estimate_message_tokens(&effective[idx].1))
                        .sum()
                })
                .collect();
            for candidate in 1..=max_summable {
                let remaining: usize = turn_tokens[candidate..].iter().sum();
                if remaining <= target_tokens {
                    return candidate;
                }
            }
            // Keeping only `keep_turns` is still over target: summarize every turn
            // older than `keep_turns`.
            max_summable
        },
    )
}

/// Race a fallible future against cancellation, polling cancellation first so
/// an already-cancelled token wins even when the future is also ready.
async fn race_cancel<T>(
    future: impl Future<Output = Result<T, LoomError>>,
    cancel: &CancellationToken,
) -> Result<T, LoomError> {
    let mut future = std::pin::pin!(future);
    let mut cancelled = std::pin::pin!(cancel.cancelled());
    std::future::poll_fn(|cx| {
        if cancelled.as_mut().poll(cx).is_ready() {
            return Poll::Ready(Err(LoomError::cancel()));
        }
        future.as_mut().poll(cx)
    })
    .await
}

#[async_trait]
pub trait Summarizer: Send + Sync {
    async fn summarize(&self, messages: &[Message]) -> Result<String, LoomError>;

    async fn summarize_with_instructions(
        &self,
        messages: &[Message],
        _instructions: Option<&str>,
    ) -> Result<String, LoomError> {
        self.summarize(messages).await
    }

    /// Cancellation-aware summarization. Implementations that do not override
    /// this still return promptly because the default races the future against
    /// the token.
    async fn summarize_with_cancel(
        &self,
        messages: &[Message],
        cancel: &CancellationToken,
    ) -> Result<String, LoomError> {
        if cancel.is_cancelled() {
            return Err(LoomError::cancel());
        }
        race_cancel(self.summarize(messages), cancel).await
    }

    async fn summarize_with_instructions_and_cancel(
        &self,
        messages: &[Message],
        instructions: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<String, LoomError> {
        if cancel.is_cancelled() {
            return Err(LoomError::cancel());
        }
        race_cancel(
            self.summarize_with_instructions(messages, instructions),
            cancel,
        )
        .await
    }

    /// Summary of the early part of a split user turn. Defaults to the ordinary
    /// summary call; provider-backed summarizers use a dedicated prompt.
    async fn summarize_turn_prefix_with_cancel(
        &self,
        messages: &[Message],
        instructions: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<String, LoomError> {
        self.summarize_with_instructions_and_cancel(messages, instructions, cancel)
            .await
    }
}

/// Wraps a [`Summarizer`] so every summarization call passes through a
/// [`MiddlewareRegistry::run_compaction`] chain.
pub struct MiddlewareSummarizer {
    inner: Arc<dyn Summarizer>,
    resolver: Arc<dyn Fn() -> MiddlewareRegistry + Send + Sync>,
}

impl MiddlewareSummarizer {
    pub fn new(inner: Arc<dyn Summarizer>, middlewares: MiddlewareRegistry) -> Self {
        Self::with_resolver(inner, Arc::new(move || middlewares.clone()))
    }

    pub fn with_resolver(
        inner: Arc<dyn Summarizer>,
        resolver: Arc<dyn Fn() -> MiddlewareRegistry + Send + Sync>,
    ) -> Self {
        Self { inner, resolver }
    }

    fn registry(&self) -> MiddlewareRegistry {
        (self.resolver)()
    }
}

#[async_trait]
impl Summarizer for MiddlewareSummarizer {
    async fn summarize(&self, messages: &[Message]) -> Result<String, LoomError> {
        let inner = Arc::clone(&self.inner);
        self.registry()
            .run_compaction(messages.to_vec(), move |messages| {
                let inner = Arc::clone(&inner);
                Box::pin(async move { inner.summarize(&messages).await })
            })
            .await
    }

    async fn summarize_with_instructions(
        &self,
        messages: &[Message],
        instructions: Option<&str>,
    ) -> Result<String, LoomError> {
        let inner = Arc::clone(&self.inner);
        let instructions = instructions.map(str::to_string);
        self.registry()
            .run_compaction(messages.to_vec(), move |messages| {
                let inner = Arc::clone(&inner);
                let instructions = instructions.clone();
                Box::pin(async move {
                    inner
                        .summarize_with_instructions(&messages, instructions.as_deref())
                        .await
                })
            })
            .await
    }

    async fn summarize_with_cancel(
        &self,
        messages: &[Message],
        cancel: &CancellationToken,
    ) -> Result<String, LoomError> {
        let inner = Arc::clone(&self.inner);
        let cancel = cancel.clone();
        self.registry()
            .run_compaction(messages.to_vec(), move |messages| {
                let inner = Arc::clone(&inner);
                let cancel = cancel.clone();
                Box::pin(async move { inner.summarize_with_cancel(&messages, &cancel).await })
            })
            .await
    }

    async fn summarize_with_instructions_and_cancel(
        &self,
        messages: &[Message],
        instructions: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<String, LoomError> {
        let inner = Arc::clone(&self.inner);
        let instructions = instructions.map(str::to_string);
        let cancel = cancel.clone();
        self.registry()
            .run_compaction(messages.to_vec(), move |messages| {
                let inner = Arc::clone(&inner);
                let instructions = instructions.clone();
                let cancel = cancel.clone();
                Box::pin(async move {
                    inner
                        .summarize_with_instructions_and_cancel(
                            &messages,
                            instructions.as_deref(),
                            &cancel,
                        )
                        .await
                })
            })
            .await
    }

    async fn summarize_turn_prefix_with_cancel(
        &self,
        messages: &[Message],
        instructions: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<String, LoomError> {
        let inner = Arc::clone(&self.inner);
        let instructions = instructions.map(str::to_string);
        let cancel = cancel.clone();
        self.registry()
            .run_compaction(messages.to_vec(), move |messages| {
                let inner = Arc::clone(&inner);
                let instructions = instructions.clone();
                let cancel = cancel.clone();
                Box::pin(async move {
                    inner
                        .summarize_turn_prefix_with_cancel(
                            &messages,
                            instructions.as_deref(),
                            &cancel,
                        )
                        .await
                })
            })
            .await
    }
}

#[derive(Debug, Clone, Default)]
pub struct CompactionOptions {
    pub force: bool,
    pub instructions: Option<String>,
    pub partial_target_tokens: Option<usize>,
}

/// If needed, plan -> summarize -> append a compaction entry.
pub async fn compact_session(
    store: &dyn SessionStore,
    session_id: &str,
    config: &CompactionConfig,
    summarizer: &dyn Summarizer,
) -> Result<Option<SessionEntry>, LoomError> {
    compact_session_with_options(
        store,
        session_id,
        config,
        summarizer,
        &CompactionOptions::default(),
    )
    .await
}

/// Like [`compact_session`], but compacts whenever there are turns to
/// summarize regardless of the token threshold.
pub async fn compact_session_forced(
    store: &dyn SessionStore,
    session_id: &str,
    config: &CompactionConfig,
    summarizer: &dyn Summarizer,
) -> Result<Option<SessionEntry>, LoomError> {
    let options = CompactionOptions {
        force: true,
        ..CompactionOptions::default()
    };
    compact_session_with_options(store, session_id, config, summarizer, &options).await
}

pub async fn compact_session_with(
    store: &dyn SessionStore,
    session_id: &str,
    config: &CompactionConfig,
    summarizer: &dyn Summarizer,
    force: bool,
) -> Result<Option<SessionEntry>, LoomError> {
    let options = CompactionOptions {
        force,
        ..CompactionOptions::default()
    };
    compact_session_with_options(store, session_id, config, summarizer, &options).await
}

/// Compaction with explicit options: forced planning, summarizer instructions,
/// or a partial compaction target token budget.
pub async fn compact_session_with_options(
    store: &dyn SessionStore,
    session_id: &str,
    config: &CompactionConfig,
    summarizer: &dyn Summarizer,
    options: &CompactionOptions,
) -> Result<Option<SessionEntry>, LoomError> {
    compact_session_with_options_and_cancel(
        store,
        session_id,
        config,
        summarizer,
        options,
        &CancellationToken::new(),
    )
    .await
}

/// Cancellation-aware variant of [`compact_session_with_options`]: aborts
/// planning and summarization promptly and never appends a compaction entry
/// after the token is cancelled.
pub async fn compact_session_with_options_and_cancel(
    store: &dyn SessionStore,
    session_id: &str,
    config: &CompactionConfig,
    summarizer: &dyn Summarizer,
    options: &CompactionOptions,
    cancel: &CancellationToken,
) -> Result<Option<SessionEntry>, LoomError> {
    if cancel.is_cancelled() {
        return Err(LoomError::cancel());
    }
    let session = store.load(session_id)?;
    let plan = match options.partial_target_tokens {
        Some(target_tokens) => plan_partial_compaction(&session, config, target_tokens)?,
        None => plan_compaction_with(&session, config, options.force)?,
    };
    let Some(plan) = plan else {
        return Ok(None);
    };
    let projected = session.project()?;
    let tokens_before = estimate_tokens(&projected);
    let summary = if plan.is_split_turn && !plan.turn_prefix_messages.is_empty() {
        let history_text = if plan.messages_to_summarize.is_empty() {
            "No prior history.".to_string()
        } else {
            let text = race_cancel(
                summarizer.summarize_with_instructions_and_cancel(
                    &plan.messages_to_summarize,
                    options.instructions.as_deref(),
                    cancel,
                ),
                cancel,
            )
            .await?;
            ensure_non_empty_summary(&text)?;
            text
        };
        let turn_prefix_text = race_cancel(
            summarizer.summarize_turn_prefix_with_cancel(
                &plan.turn_prefix_messages,
                options.instructions.as_deref(),
                cancel,
            ),
            cancel,
        )
        .await?;
        ensure_non_empty_summary(&turn_prefix_text)?;
        format!("{history_text}\n\n---\n\n**Turn Context (split turn):**\n\n{turn_prefix_text}")
    } else {
        let summary = race_cancel(
            summarizer.summarize_with_instructions_and_cancel(
                &plan.messages_to_summarize,
                options.instructions.as_deref(),
                cancel,
            ),
            cancel,
        )
        .await?;
        ensure_non_empty_summary(&summary)?;
        summary
    };
    if cancel.is_cancelled() {
        return Err(LoomError::cancel());
    }
    ensure_non_empty_summary(&summary)?;
    // Revalidate the branch under the store's mutation lock so a concurrent
    // leaf switch cannot slip between the check and the append.
    let expected_leaf = session.leaf.clone();
    let boundary = plan
        .first_kept_entry_id
        .as_deref()
        .unwrap_or(plan.replaces_up_to.as_str())
        .to_string();
    let replaces_up_to = plan.replaces_up_to;
    let first_kept_entry_id = plan.first_kept_entry_id;
    let entry = store.append_transaction(session_id, &mut |latest| {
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
            summary: summary.clone(),
            replaces_up_to: replaces_up_to.clone(),
            tokens_before: Some(tokens_before),
            first_kept_entry_id: first_kept_entry_id.clone(),
        }))
    })?;
    entry
        .map(Some)
        .ok_or_else(|| LoomError::session("compaction transaction produced no entry"))
}

fn ensure_non_empty_summary(summary: &str) -> Result<(), LoomError> {
    if summary.trim().is_empty() {
        return Err(LoomError::session("summarizer returned an empty summary"));
    }
    Ok(())
}
