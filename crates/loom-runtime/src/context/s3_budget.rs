//! Ephemeral S3 working-tail budget gate and deterministic session prompt-cache
//! key derivation.
//!
//! Enforces a 5-step deterministic trimming hierarchy over S3 items
//! (`ModelRequest.ephemeral_tail` or `Vec<ContextItem>`) so runaway extension
//! context cannot bloat requests or crowd out active goals and error evidence:
//!
//! 1. Deduplicate identical explicit `dedupe_key` / `(source, kind)` or
//!    identical content items (keeping the highest-priority / latest item).
//! 2. Drop lowest-priority reminder/extension items (`priority < 40`) while
//!    over `max_tokens`.
//! 3. Cap retrieval/external items to `retrieval_max_tokens`, then trim or drop
//!    retrieval and standard-priority items while still over `max_tokens`.
//! 4. Trim plan items (`plan_context`) while still over `max_tokens`.
//! 5. Preserve goal / next-step / blocker / error / recovery-handle items up to
//!    `max_tokens`, truncating only the largest items if they alone exceed
//!    `max_tokens`.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use loom_compaction::{
    CHARS_PER_TOKEN_ESTIMATE, DEFAULT_S3_MAX_TOKENS, DEFAULT_S3_RETRIEVAL_MAX_TOKENS,
    estimate_content_tokens, media_token_estimate,
};
use loom_core::{
    ContentBlock, ContextItem, Hook, HookDecision, LoomError, Message, MessageProvenance,
    ModelRequest,
};
use serde::{Deserialize, Serialize};

use super::anti_loop::PRIORITY_ANTI_LOOP;
use super::epoch::sha256_hex;
use super::projector::RuntimeRequestProjector;
use super::provenance::ProvenanceFormatter;

const S3_TRUNCATION_MARKER: &str = "\n...[s3 truncated]";

/// Configuration for [`S3BudgetGate`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct S3BudgetConfig {
    /// Total estimated token cap across all S3 items (default `2_000`).
    pub max_tokens: usize,
    /// Sub-budget reserved for retrieval / external items inside S3
    /// (default `600`).
    pub retrieval_max_tokens: usize,
    /// When `false`, the gate records S3 token estimates without mutating or
    /// dropping any items.
    pub enabled: bool,
}

impl Default for S3BudgetConfig {
    fn default() -> Self {
        Self {
            max_tokens: DEFAULT_S3_MAX_TOKENS,
            retrieval_max_tokens: DEFAULT_S3_RETRIEVAL_MAX_TOKENS,
            enabled: true,
        }
    }
}

impl S3BudgetConfig {
    pub fn new(max_tokens: usize, retrieval_max_tokens: usize) -> Self {
        Self {
            max_tokens,
            retrieval_max_tokens,
            enabled: true,
        }
    }

    pub fn disabled() -> Self {
        Self {
            enabled: false,
            ..Self::default()
        }
    }

    pub fn with_max_tokens(mut self, max_tokens: usize) -> Self {
        self.max_tokens = max_tokens;
        self
    }

    pub fn with_retrieval_max_tokens(mut self, retrieval_max_tokens: usize) -> Self {
        self.retrieval_max_tokens = retrieval_max_tokens;
        self
    }

    pub fn with_enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }
}

/// Telemetry emitted by [`S3BudgetGate`] after governing one request's S3 tail.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct S3GateStats {
    pub estimated_tokens: usize,
    pub trimmed_count: usize,
    pub dropped_count: usize,
}

/// Deterministic budget gate for S3 ephemeral context items.
#[derive(Debug, Clone, Copy)]
pub struct S3BudgetGate {
    config: S3BudgetConfig,
}

impl Default for S3BudgetGate {
    fn default() -> Self {
        Self::new(S3BudgetConfig::default())
    }
}

impl S3BudgetGate {
    pub fn new(config: S3BudgetConfig) -> Self {
        Self { config }
    }

    pub fn config(&self) -> S3BudgetConfig {
        self.config
    }

    /// Enforce S3 budgeting in place on `ModelRequest.ephemeral_tail` messages,
    /// deriving priority and deduplication keys from each message's
    /// [`MessageProvenance`].
    pub fn apply_messages(&self, messages: &mut Vec<Message>) -> S3GateStats {
        if messages.is_empty() {
            return S3GateStats::default();
        }
        if !self.config.enabled {
            let estimated_tokens = messages
                .iter()
                .map(|msg| estimate_content_tokens(&msg.content))
                .sum();
            return S3GateStats {
                estimated_tokens,
                trimmed_count: 0,
                dropped_count: 0,
            };
        }

        let entries: Vec<S3Entry<Message>> = std::mem::take(messages)
            .into_iter()
            .enumerate()
            .map(|(original_index, msg)| {
                let priority = priority_for_provenance(msg.provenance.as_ref());
                let category = classify_entry(priority, msg.provenance.as_ref());
                let dedupe_key = singleton_dedupe_key(msg.provenance.as_ref());
                let content_digest = content_blocks_digest(&msg.content);
                let tokens = estimate_content_tokens(&msg.content);
                S3Entry {
                    original_index,
                    priority,
                    category,
                    dedupe_key,
                    content_digest,
                    tokens,
                    was_trimmed: false,
                    payload: msg,
                }
            })
            .collect();

        let (kept, stats) = run_gate(
            entries,
            self.config,
            |msg| &mut msg.content,
            |_msg, _new_tokens| {},
        );
        *messages = kept.into_iter().map(|entry| entry.payload).collect();
        stats
    }

    /// Enforce S3 budgeting in place on raw [`ContextItem`] values, honoring
    /// explicit `priority`, `dedupe_key`, and `estimated_tokens` metadata.
    pub fn apply_items(&self, items: &mut Vec<ContextItem>) -> S3GateStats {
        if items.is_empty() {
            return S3GateStats::default();
        }
        if !self.config.enabled {
            let estimated_tokens = items
                .iter()
                .map(|item| {
                    item.estimated_tokens
                        .unwrap_or_else(|| estimate_content_tokens(&item.content))
                })
                .sum();
            return S3GateStats {
                estimated_tokens,
                trimmed_count: 0,
                dropped_count: 0,
            };
        }

        let entries: Vec<S3Entry<ContextItem>> = std::mem::take(items)
            .into_iter()
            .enumerate()
            .map(|(original_index, item)| {
                let priority = item.priority;
                let category = classify_entry(priority, Some(&item.provenance));
                let dedupe_key = item
                    .dedupe_key
                    .clone()
                    .or_else(|| singleton_dedupe_key(Some(&item.provenance)));
                let content_digest = content_blocks_digest(&item.content);
                let tokens = item
                    .estimated_tokens
                    .unwrap_or_else(|| estimate_content_tokens(&item.content));
                S3Entry {
                    original_index,
                    priority,
                    category,
                    dedupe_key,
                    content_digest,
                    tokens,
                    was_trimmed: false,
                    payload: item,
                }
            })
            .collect();

        let (kept, stats) = run_gate(
            entries,
            self.config,
            |item| &mut item.content,
            |item, new_tokens| {
                item.estimated_tokens = Some(new_tokens);
            },
        );
        *items = kept.into_iter().map(|entry| entry.payload).collect();
        stats
    }
}

/// Derive a deterministic, provider-safe prompt-cache routing key from
/// `session_id` alone (never `context_epoch`) so prefix-cache routing stays
/// sticky across microcompact and durable compaction epochs.
pub fn deterministic_session_cache_key(session_id: &str) -> String {
    let digest = sha256_hex(session_id.as_bytes());
    format!("session-{}", &digest[..32])
}

/// Derive an implicit singleton deduplication key only for status kinds where
/// a source logically publishes one current snapshot (plan, goal, reminder,
/// anti-loop). Multi-item kinds such as `retrieval` or generic
/// `extension_context` keep distinct entries unless they share an explicit
/// `dedupe_key` or identical content digest.
fn singleton_dedupe_key(provenance: Option<&MessageProvenance>) -> Option<String> {
    let prov = provenance?;
    let is_singleton = matches!(
        prov.kind.as_str(),
        "goal_objective" | "goal_reminder" | "plan_context" | "plan" | "reminder" | "anti_loop"
    );
    is_singleton.then(|| format!("{}:{}", prov.source, prov.kind))
}

/// Derive S3 priority from a message's provenance `kind`.
pub fn priority_for_provenance(provenance: Option<&MessageProvenance>) -> u8 {
    let Some(prov) = provenance else {
        return ContextItem::PRIORITY_DEFAULT;
    };
    match prov.kind.as_str() {
        "goal_objective" | "goal_reminder" | "goal" | "next_step" | "blocker"
        | "error_evidence" | "recovery_handle" => ContextItem::PRIORITY_GOAL,
        "plan_context" | "plan" => ContextItem::PRIORITY_PLAN,
        "anti_loop" => PRIORITY_ANTI_LOOP,
        "retrieval" | "semantic_memory" | "external_reference" => ContextItem::PRIORITY_RETRIEVAL,
        "reminder" | "extension_reminder" | "nudge" => ContextItem::PRIORITY_REMINDER,
        _ => ContextItem::PRIORITY_DEFAULT,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum S3Category {
    LowReminder,
    Retrieval,
    Standard,
    Plan,
    GoalOrError,
}

fn classify_entry(priority: u8, provenance: Option<&MessageProvenance>) -> S3Category {
    if priority < ContextItem::PRIORITY_RETRIEVAL {
        return S3Category::LowReminder;
    }
    if priority >= 90 {
        return S3Category::GoalOrError;
    }
    if priority >= 70 {
        return S3Category::Plan;
    }
    let kind = provenance.map(|prov| prov.kind.as_str()).unwrap_or("");
    if matches!(kind, "retrieval" | "semantic_memory" | "external_reference")
        || priority == ContextItem::PRIORITY_RETRIEVAL
    {
        return S3Category::Retrieval;
    }
    if matches!(
        kind,
        "goal_objective"
            | "goal_reminder"
            | "goal"
            | "next_step"
            | "blocker"
            | "error_evidence"
            | "recovery_handle"
    ) {
        return S3Category::GoalOrError;
    }
    if matches!(kind, "plan_context" | "plan") {
        return S3Category::Plan;
    }
    S3Category::Standard
}

struct S3Entry<T> {
    original_index: usize,
    priority: u8,
    category: S3Category,
    dedupe_key: Option<String>,
    content_digest: String,
    tokens: usize,
    was_trimmed: bool,
    payload: T,
}

fn run_gate<T, FBlocks, FTokens>(
    mut entries: Vec<S3Entry<T>>,
    config: S3BudgetConfig,
    mut blocks_mut: FBlocks,
    mut update_tokens: FTokens,
) -> (Vec<S3Entry<T>>, S3GateStats)
where
    FBlocks: FnMut(&mut T) -> &mut Vec<ContentBlock>,
    FTokens: FnMut(&mut T, usize),
{
    let initial_count = entries.len();
    if config.max_tokens == 0 {
        return (
            Vec::new(),
            S3GateStats {
                estimated_tokens: 0,
                trimmed_count: 0,
                dropped_count: initial_count,
            },
        );
    }

    // Step 1: Deduplicate by explicit dedupe_key / (source, kind) and by
    // identical content digest, keeping the highest-priority / latest entry.
    entries = deduplicate_entries(entries);

    // Step 2: Drop lowest-priority reminder/extension items (`priority < 40`)
    // while over the total S3 budget.
    if total_tokens(&entries) > config.max_tokens {
        drop_category_until(&mut entries, S3Category::LowReminder, config.max_tokens);
    }

    // Step 3a: Enforce the retrieval sub-budget (`retrieval_max_tokens`,
    // clamped to `max_tokens`).
    let retrieval_cap = config.retrieval_max_tokens.min(config.max_tokens);
    let retrieval_tokens = category_tokens(&entries, S3Category::Retrieval);
    if retrieval_tokens > retrieval_cap {
        let excess = retrieval_tokens - retrieval_cap;
        trim_or_drop_category(
            &mut entries,
            S3Category::Retrieval,
            excess,
            &mut blocks_mut,
            &mut update_tokens,
        );
    }

    // Step 3b: If still over total budget, trim/drop remaining retrieval items
    // first, then standard-priority generic extension items.
    let current = total_tokens(&entries);
    if current > config.max_tokens {
        trim_or_drop_category(
            &mut entries,
            S3Category::Retrieval,
            current - config.max_tokens,
            &mut blocks_mut,
            &mut update_tokens,
        );
    }
    let current = total_tokens(&entries);
    if current > config.max_tokens {
        trim_or_drop_category(
            &mut entries,
            S3Category::Standard,
            current - config.max_tokens,
            &mut blocks_mut,
            &mut update_tokens,
        );
    }

    // Step 4: If still over total budget, trim (and drop only if exhausted)
    // plan items (`plan_context`).
    let current = total_tokens(&entries);
    if current > config.max_tokens {
        trim_or_drop_category(
            &mut entries,
            S3Category::Plan,
            current - config.max_tokens,
            &mut blocks_mut,
            &mut update_tokens,
        );
    }

    // Step 5: Preserve goal / next-step / blocker / error / recovery-handle
    // items up to `max_tokens`, truncating the largest items via water-filling
    // only when they alone exceed `max_tokens`.
    let current = total_tokens(&entries);
    if current > config.max_tokens {
        trim_goal_items_to_budget(
            &mut entries,
            config.max_tokens,
            &mut blocks_mut,
            &mut update_tokens,
        );
    }

    entries.sort_by_key(|entry| entry.original_index);
    let estimated_tokens = total_tokens(&entries);
    let trimmed_count = entries.iter().filter(|entry| entry.was_trimmed).count();
    let dropped_count = initial_count.saturating_sub(entries.len());
    (
        entries,
        S3GateStats {
            estimated_tokens,
            trimmed_count,
            dropped_count,
        },
    )
}

fn total_tokens<T>(entries: &[S3Entry<T>]) -> usize {
    entries
        .iter()
        .fold(0usize, |acc, entry| acc.saturating_add(entry.tokens))
}

fn category_tokens<T>(entries: &[S3Entry<T>], category: S3Category) -> usize {
    entries
        .iter()
        .filter(|entry| entry.category == category)
        .fold(0usize, |acc, entry| acc.saturating_add(entry.tokens))
}

fn prefer_candidate<T>(candidate: &S3Entry<T>, existing: &S3Entry<T>) -> bool {
    (candidate.priority, candidate.original_index) > (existing.priority, existing.original_index)
}

fn deduplicate_entries<T>(entries: Vec<S3Entry<T>>) -> Vec<S3Entry<T>> {
    // Pass 1: deduplicate by explicit dedupe_key or `(source, kind)`.
    let mut by_key: HashMap<String, usize> = HashMap::new();
    let mut alive = vec![true; entries.len()];
    for (idx, entry) in entries.iter().enumerate() {
        if let Some(key) = &entry.dedupe_key {
            if let Some(&prev_idx) = by_key.get(key) {
                if prefer_candidate(entry, &entries[prev_idx]) {
                    alive[prev_idx] = false;
                    by_key.insert(key.clone(), idx);
                } else {
                    alive[idx] = false;
                }
            } else {
                by_key.insert(key.clone(), idx);
            }
        }
    }

    // Pass 2: deduplicate surviving items with identical content digest.
    let mut by_digest: HashMap<String, usize> = HashMap::new();
    for (idx, entry) in entries.iter().enumerate() {
        if !alive[idx] {
            continue;
        }
        if let Some(&prev_idx) = by_digest.get(&entry.content_digest) {
            if prefer_candidate(entry, &entries[prev_idx]) {
                alive[prev_idx] = false;
                by_digest.insert(entry.content_digest.clone(), idx);
            } else {
                alive[idx] = false;
            }
        } else {
            by_digest.insert(entry.content_digest.clone(), idx);
        }
    }

    entries
        .into_iter()
        .enumerate()
        .filter_map(|(idx, entry)| alive[idx].then_some(entry))
        .collect()
}

fn drop_category_until<T>(entries: &mut Vec<S3Entry<T>>, category: S3Category, max_tokens: usize) {
    let mut excess = total_tokens(entries).saturating_sub(max_tokens);
    if excess == 0 {
        return;
    }
    let mut order: Vec<usize> = entries
        .iter()
        .enumerate()
        .filter(|(_, entry)| entry.category == category)
        .map(|(idx, _)| idx)
        .collect();
    order.sort_by_key(|&idx| (entries[idx].priority, entries[idx].original_index));

    let mut drop_flags = vec![false; entries.len()];
    for idx in order {
        if excess == 0 {
            break;
        }
        drop_flags[idx] = true;
        excess = excess.saturating_sub(entries[idx].tokens);
    }

    let mut idx = 0usize;
    entries.retain(|_| {
        let keep = !drop_flags[idx];
        idx += 1;
        keep
    });
}

fn trim_or_drop_category<T, FBlocks, FTokens>(
    entries: &mut Vec<S3Entry<T>>,
    category: S3Category,
    mut excess: usize,
    blocks_mut: &mut FBlocks,
    update_tokens: &mut FTokens,
) where
    FBlocks: FnMut(&mut T) -> &mut Vec<ContentBlock>,
    FTokens: FnMut(&mut T, usize),
{
    if excess == 0 {
        return;
    }
    let mut order: Vec<usize> = entries
        .iter()
        .enumerate()
        .filter(|(_, entry)| entry.category == category)
        .map(|(idx, _)| idx)
        .collect();
    order.sort_by_key(|&idx| (entries[idx].priority, entries[idx].original_index));

    let mut drop_flags = vec![false; entries.len()];
    for idx in order {
        if excess == 0 {
            break;
        }
        let item_tokens = entries[idx].tokens;
        if item_tokens <= excess {
            drop_flags[idx] = true;
            excess = excess.saturating_sub(item_tokens);
        } else {
            let target_tokens = item_tokens - excess;
            let blocks = blocks_mut(&mut entries[idx].payload);
            if truncate_blocks_to_tokens(blocks, target_tokens) {
                let new_tokens = estimate_content_tokens(blocks).min(target_tokens);
                let saved = item_tokens.saturating_sub(new_tokens);
                entries[idx].tokens = new_tokens;
                entries[idx].was_trimmed = true;
                update_tokens(&mut entries[idx].payload, new_tokens);
                excess = excess.saturating_sub(saved);
            } else {
                drop_flags[idx] = true;
                excess = excess.saturating_sub(item_tokens);
            }
        }
    }

    let mut idx = 0usize;
    entries.retain(|_| {
        let keep = !drop_flags[idx];
        idx += 1;
        keep
    });
}

/// Water-filling cap for Step 5 (`GoalOrError`): compute the highest per-item
/// ceiling `cap` such that `sum(min(tokens_i, cap)) <= max_tokens`, then
/// truncate only items above `cap` so small critical goals/blockers remain
/// untouched while oversized items shrink to fit.
fn trim_goal_items_to_budget<T, FBlocks, FTokens>(
    entries: &mut Vec<S3Entry<T>>,
    max_tokens: usize,
    blocks_mut: &mut FBlocks,
    update_tokens: &mut FTokens,
) where
    FBlocks: FnMut(&mut T) -> &mut Vec<ContentBlock>,
    FTokens: FnMut(&mut T, usize),
{
    if entries.is_empty() || total_tokens(entries) <= max_tokens {
        return;
    }

    // If there are more items than tokens available in `max_tokens`, drop the
    // lowest-priority / oldest items first so surviving items get at least 1
    // token each.
    if entries.len() > max_tokens {
        let to_drop = entries.len() - max_tokens;
        let mut order: Vec<usize> = (0..entries.len()).collect();
        order.sort_by_key(|&idx| (entries[idx].priority, entries[idx].original_index));
        let mut drop_flags = vec![false; entries.len()];
        for &idx in order.iter().take(to_drop) {
            drop_flags[idx] = true;
        }
        let mut idx = 0usize;
        entries.retain(|_| {
            let keep = !drop_flags[idx];
            idx += 1;
            keep
        });
        if total_tokens(entries) <= max_tokens {
            return;
        }
    }

    // Water-filling: sort item sizes ascending to find the uniform cap for
    // oversized items.
    let mut sorted_sizes: Vec<usize> = entries.iter().map(|entry| entry.tokens).collect();
    sorted_sizes.sort_unstable();
    let mut remaining_budget = max_tokens;
    let mut cap = max_tokens;
    for (pos, &size) in sorted_sizes.iter().enumerate() {
        let remaining_items = sorted_sizes.len() - pos;
        let fair_share = remaining_budget / remaining_items;
        if size <= fair_share {
            remaining_budget = remaining_budget.saturating_sub(size);
        } else {
            cap = fair_share;
            break;
        }
    }

    let mut drop_flags = vec![false; entries.len()];
    for (idx, entry) in entries.iter_mut().enumerate() {
        if entry.tokens > cap {
            let blocks = blocks_mut(&mut entry.payload);
            if truncate_blocks_to_tokens(blocks, cap) {
                let new_tokens = estimate_content_tokens(blocks).min(cap);
                entry.tokens = new_tokens;
                entry.was_trimmed = true;
                update_tokens(&mut entry.payload, new_tokens);
            } else {
                drop_flags[idx] = true;
            }
        }
    }

    let mut idx = 0usize;
    entries.retain(|_| {
        let keep = !drop_flags[idx];
        idx += 1;
        keep
    });
}

/// Truncate `blocks` in place so `estimate_content_tokens(blocks) <= target_tokens`.
/// Returns `false` if no content can fit within `target_tokens` (caller should
/// drop the entry instead).
fn truncate_blocks_to_tokens(blocks: &mut Vec<ContentBlock>, target_tokens: usize) -> bool {
    let max_chars = target_tokens.saturating_mul(CHARS_PER_TOKEN_ESTIMATE);
    if max_chars == 0 {
        blocks.clear();
        return false;
    }

    let marker_chars = S3_TRUNCATION_MARKER.chars().count();
    let mut remaining_chars = max_chars;
    let mut out = Vec::with_capacity(blocks.len());

    for block in blocks.drain(..) {
        if remaining_chars == 0 {
            break;
        }
        match block {
            ContentBlock::Text { text } => {
                let len = text.chars().count();
                if len <= remaining_chars {
                    remaining_chars -= len;
                    out.push(ContentBlock::Text { text });
                } else {
                    out.push(ContentBlock::Text {
                        text: truncate_text(&text, remaining_chars, marker_chars),
                    });
                    remaining_chars = 0;
                }
            }
            ContentBlock::Hint { hint } => {
                let len = hint.chars().count();
                if len <= remaining_chars {
                    remaining_chars -= len;
                    out.push(ContentBlock::Hint { hint });
                } else {
                    out.push(ContentBlock::Hint {
                        hint: truncate_text(&hint, remaining_chars, marker_chars),
                    });
                    remaining_chars = 0;
                }
            }
            other => {
                let block_chars = single_block_chars(&other);
                if block_chars <= remaining_chars {
                    remaining_chars -= block_chars;
                    out.push(other);
                }
            }
        }
    }

    *blocks = out;
    !blocks.is_empty()
}

fn truncate_text(text: &str, max_chars: usize, marker_chars: usize) -> String {
    if max_chars <= marker_chars {
        return text.chars().take(max_chars).collect();
    }
    let head_chars = max_chars - marker_chars;
    let mut out: String = text.chars().take(head_chars).collect();
    out.push_str(S3_TRUNCATION_MARKER);
    out
}

fn single_block_chars(block: &ContentBlock) -> usize {
    match block {
        ContentBlock::Text { text } => text.chars().count(),
        ContentBlock::Thinking { thinking, .. } => thinking.chars().count(),
        ContentBlock::ToolCall {
            name, arguments, ..
        } => name.chars().count() + arguments.to_string().chars().count(),
        ContentBlock::ToolResult { content, .. } => content.iter().map(single_block_chars).sum(),
        ContentBlock::Media { kind, .. } => {
            media_token_estimate(kind).saturating_mul(CHARS_PER_TOKEN_ESTIMATE)
        }
        ContentBlock::Hint { hint } => hint.chars().count(),
        ContentBlock::Custom { kind, data } => {
            kind.chars().count() + data.to_string().chars().count()
        }
    }
}

fn content_blocks_digest(blocks: &[ContentBlock]) -> String {
    let bytes = serde_json::to_vec(blocks).unwrap_or_default();
    sha256_hex(&bytes)
}

/// Internal runtime hook installed last in `Agent`'s hook chain by
/// `RuntimeSession` to:
///
/// 1. Run [`S3BudgetGate`] on `request.ephemeral_tail` and record S3 metrics on
///    [`RuntimeRequestProjector`].
/// 2. Apply the configured [`ProvenanceFormatter`] (when enabled) to every
///    surviving message in `request.ephemeral_tail` so budget truncation never
///    chops off closing provenance delimiters.
/// 3. Populate deterministic `request.prompt_cache_key` from `session_id` alone
///    when prompt caching is enabled and the key is not already set.
pub(crate) struct RuntimeRequestHook {
    request_projector: Arc<RuntimeRequestProjector>,
    s3_budget: Arc<Mutex<S3BudgetConfig>>,
    provenance_formatter: Arc<Mutex<Option<Arc<dyn ProvenanceFormatter>>>>,
    session_id: Arc<Mutex<String>>,
    prompt_cache_enabled: bool,
}

impl RuntimeRequestHook {
    pub(crate) fn new(
        request_projector: Arc<RuntimeRequestProjector>,
        s3_budget: Arc<Mutex<S3BudgetConfig>>,
        provenance_formatter: Arc<Mutex<Option<Arc<dyn ProvenanceFormatter>>>>,
        session_id: Arc<Mutex<String>>,
        prompt_cache_enabled: bool,
    ) -> Self {
        Self {
            request_projector,
            s3_budget,
            provenance_formatter,
            session_id,
            prompt_cache_enabled,
        }
    }
}

#[async_trait]
impl Hook for RuntimeRequestHook {
    async fn before_provider_request(
        &self,
        request: &mut ModelRequest,
    ) -> Result<HookDecision, LoomError> {
        let s3_config = *self.s3_budget.lock().unwrap_or_else(|e| e.into_inner());
        let stats = S3BudgetGate::new(s3_config).apply_messages(&mut request.ephemeral_tail);
        if let Some(formatter) = self
            .provenance_formatter
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
        {
            for message in &mut request.ephemeral_tail {
                formatter.format_s3_message(message);
            }
        }
        self.request_projector.record_s3_stats(stats);

        if self.prompt_cache_enabled && request.prompt_cache_key.is_none() {
            let session_id = self
                .session_id
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            if !session_id.is_empty() {
                request.prompt_cache_key = Some(deterministic_session_cache_key(&session_id));
            }
        }
        Ok(HookDecision::Continue)
    }
}

#[cfg(test)]
mod tests {
    use loom_core::{ContextTrust, Role};

    use super::*;

    fn prov(source: &str, kind: &str) -> MessageProvenance {
        MessageProvenance {
            source: source.to_string(),
            trust: ContextTrust::Untrusted,
            kind: kind.to_string(),
        }
    }

    fn text_of(msg: &Message) -> String {
        msg.content
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("")
    }

    fn tokens_text(tokens: usize, fill: char) -> String {
        fill.to_string()
            .repeat(tokens.saturating_mul(CHARS_PER_TOKEN_ESTIMATE))
    }

    #[test]
    fn dedupe_keeps_latest_or_highest_priority_and_preserves_distinct_explicit_keys() {
        let gate = S3BudgetGate::default();
        let mut items = vec![
            ContextItem::new(
                vec![ContentBlock::text("reminder v1")],
                prov("ext:a", "reminder"),
            )
            .with_priority(ContextItem::PRIORITY_REMINDER),
            ContextItem::new(
                vec![ContentBlock::text("reminder v2")],
                prov("ext:a", "reminder"),
            )
            .with_priority(ContextItem::PRIORITY_REMINDER),
            // Distinct explicit dedupe_key with same (source, kind) survives.
            ContextItem::new(
                vec![ContentBlock::text("retrieval 1")],
                prov("ext:mem", "retrieval"),
            )
            .with_priority(ContextItem::PRIORITY_RETRIEVAL)
            .with_dedupe_key("mem:1"),
            ContextItem::new(
                vec![ContentBlock::text("retrieval 2")],
                prov("ext:mem", "retrieval"),
            )
            .with_priority(ContextItem::PRIORITY_RETRIEVAL)
            .with_dedupe_key("mem:2"),
            // Identical content with higher priority wins over lower priority.
            ContextItem::new(
                vec![ContentBlock::text("shared body")],
                prov("ext:goal", "goal_objective"),
            )
            .with_priority(ContextItem::PRIORITY_GOAL),
            ContextItem::new(
                vec![ContentBlock::text("shared body")],
                prov("ext:dup", "reminder"),
            )
            .with_priority(ContextItem::PRIORITY_REMINDER),
        ];

        let stats = gate.apply_items(&mut items);
        assert_eq!(stats.dropped_count, 2);
        assert_eq!(stats.trimmed_count, 0);
        assert_eq!(items.len(), 4);
        assert!(matches!(
            &items[0].content[0],
            ContentBlock::Text { text } if text == "reminder v2"
        ));
        assert_eq!(items[1].dedupe_key.as_deref(), Some("mem:1"));
        assert_eq!(items[2].dedupe_key.as_deref(), Some("mem:2"));
        assert_eq!(items[3].priority, ContextItem::PRIORITY_GOAL);
    }

    #[test]
    fn five_step_hierarchy_evicts_reminders_caps_retrieval_trims_plan_preserves_goal() {
        let gate = S3BudgetGate::default(); // max=2000, retrieval=600
        let mut messages = vec![
            Message::new(
                Role::User,
                vec![ContentBlock::text(tokens_text(1_000, 'r'))],
            )
            .with_provenance(prov("ext:rem", "reminder")),
            Message::new(
                Role::User,
                vec![ContentBlock::text(tokens_text(1_000, 'm'))],
            )
            .with_provenance(prov("ext:mem", "retrieval")),
            Message::new(
                Role::User,
                vec![ContentBlock::text(tokens_text(1_500, 'p'))],
            )
            .with_provenance(prov("host:plan", "plan_context")),
            Message::new(
                Role::User,
                vec![ContentBlock::text(tokens_text(1_200, 'g'))],
            )
            .with_provenance(prov("ext:goal", "goal_objective")),
        ];

        let stats = gate.apply_messages(&mut messages);
        assert!(stats.estimated_tokens <= 2_000);
        assert_eq!(stats.dropped_count, 2, "reminder and retrieval dropped");
        assert_eq!(stats.trimmed_count, 1, "plan truncated to fit");
        assert_eq!(messages.len(), 2);
        assert_eq!(
            messages[0].provenance.as_ref().unwrap().kind,
            "plan_context"
        );
        assert_eq!(estimate_content_tokens(&messages[0].content), 800);
        assert!(text_of(&messages[0]).ends_with(S3_TRUNCATION_MARKER));
        assert_eq!(
            messages[1].provenance.as_ref().unwrap().kind,
            "goal_objective"
        );
        assert_eq!(estimate_content_tokens(&messages[1].content), 1_200);
    }

    #[test]
    fn step_five_water_filling_preserves_small_goal_when_error_item_exceeds_budget() {
        let gate = S3BudgetGate::new(S3BudgetConfig::new(2_000, 600));
        let mut messages = vec![
            Message::new(Role::User, vec![ContentBlock::text(tokens_text(100, 'g'))])
                .with_provenance(prov("ext:goal", "goal_objective")),
            Message::new(
                Role::User,
                vec![ContentBlock::text(tokens_text(2_500, 'e'))],
            )
            .with_provenance(prov("runtime:err", "error_evidence")),
        ];

        let stats = gate.apply_messages(&mut messages);
        assert_eq!(stats.estimated_tokens, 2_000);
        assert_eq!(stats.dropped_count, 0);
        assert_eq!(stats.trimmed_count, 1);
        assert_eq!(messages.len(), 2);
        assert_eq!(estimate_content_tokens(&messages[0].content), 100);
        assert_eq!(estimate_content_tokens(&messages[1].content), 1_900);
    }

    #[test]
    fn disabled_gate_reports_tokens_without_mutating() {
        let gate = S3BudgetGate::new(S3BudgetConfig::disabled());
        let mut messages = vec![
            Message::new(
                Role::User,
                vec![ContentBlock::text(tokens_text(3_500, 'x'))],
            )
            .with_provenance(prov("ext:rem", "reminder")),
        ];
        let stats = gate.apply_messages(&mut messages);
        assert_eq!(stats.estimated_tokens, 3_500);
        assert_eq!(stats.trimmed_count, 0);
        assert_eq!(stats.dropped_count, 0);
        assert_eq!(messages.len(), 1);
        assert_eq!(estimate_content_tokens(&messages[0].content), 3_500);
    }

    #[test]
    fn apply_messages_keeps_distinct_retrieval_and_extension_items_from_same_source() {
        let gate = S3BudgetGate::default();
        let mut messages = vec![
            Message::new(Role::User, vec![ContentBlock::text("doc A about auth")])
                .with_provenance(prov("mem:search", "retrieval")),
            Message::new(Role::User, vec![ContentBlock::text("doc B about cache")])
                .with_provenance(prov("mem:search", "retrieval")),
            Message::new(Role::User, vec![ContentBlock::text("doc A about auth")])
                .with_provenance(prov("mem:search", "retrieval")),
            Message::new(Role::User, vec![ContentBlock::text("ext note 1")])
                .with_provenance(prov("extension:demo", "extension_context")),
            Message::new(Role::User, vec![ContentBlock::text("ext note 2")])
                .with_provenance(prov("extension:demo", "extension_context")),
        ];

        let stats = gate.apply_messages(&mut messages);
        assert_eq!(stats.dropped_count, 1, "only exact duplicate doc A dropped");
        assert_eq!(messages.len(), 4);
        let texts: Vec<String> = messages.iter().map(text_of).collect();
        assert_eq!(
            texts,
            vec![
                "doc B about cache",
                "doc A about auth",
                "ext note 1",
                "ext note 2"
            ]
        );
    }

    #[test]
    fn deterministic_session_cache_key_is_stable_and_bounded() {
        let k1 = deterministic_session_cache_key("sess-alpha");
        let k2 = deterministic_session_cache_key("sess-alpha");
        let k3 = deterministic_session_cache_key("sess-beta");
        assert_eq!(k1, k2);
        assert_ne!(k1, k3);
        assert!(k1.len() <= 64);
        assert!(k1.starts_with("session-"));
    }
}
