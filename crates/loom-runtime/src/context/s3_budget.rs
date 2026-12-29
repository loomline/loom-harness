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
    DEFAULT_S3_MAX_TOKENS, DEFAULT_S3_RETRIEVAL_MAX_TOKENS, estimate_content_tokens,
    estimate_messages_tokens,
};
use loom_core::{
    ContentBlock, ContextItem, EphemeralItemMeta, Hook, LoomError, Message, MessageProvenance,
    ModelRequest, Verdict, normalize_ephemeral_tail_with_meta,
};
use serde::{Deserialize, Serialize};

use super::epoch::sha256_hex;
use super::error_evidence::PRIORITY_ERROR_EVIDENCE;
use super::loop_guard::PRIORITY_LOOP_GUARD;
use super::projector::RuntimeRequestProjector;
use super::provenance::{ProvenanceFormatter, format_unformatted_s2_message};
use super::s3_compress::{
    compress_plan_blocks_to_tokens, compress_plan_message_to_formatted_tokens,
    formatted_message_tokens, truncate_blocks_to_tokens, truncate_message_to_formatted_tokens,
};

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
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct S3GateStats {
    pub estimated_tokens: usize,
    pub trimmed_count: usize,
    pub dropped_count: usize,
    #[serde(default)]
    pub sources: Vec<String>,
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
        self.apply_messages_with_meta_and_formatter(messages, &mut Vec::new(), None)
    }

    /// Enforce S3 budgeting on `request.ephemeral_tail` while honoring
    /// preserved [`EphemeralItemMeta`] (`priority`, `dedupe_key`,
    /// `estimated_tokens`) and accounting for [`ProvenanceFormatter`] envelope
    /// overhead and closing-delimiter escaping.
    pub fn apply_request(
        &self,
        request: &mut ModelRequest,
        formatter: Option<&dyn ProvenanceFormatter>,
    ) -> S3GateStats {
        self.apply_messages_with_meta_and_formatter(
            &mut request.ephemeral_tail,
            &mut request.ephemeral_tail_meta,
            formatter,
        )
    }

    /// Enforce S3 budgeting on `messages` with optional preserved
    /// [`EphemeralItemMeta`] and optional [`ProvenanceFormatter`].
    pub fn apply_messages_with_meta_and_formatter(
        &self,
        messages: &mut Vec<Message>,
        meta: &mut Vec<EphemeralItemMeta>,
        formatter: Option<&dyn ProvenanceFormatter>,
    ) -> S3GateStats {
        normalize_ephemeral_tail_with_meta(messages, meta);
        if messages.is_empty() {
            meta.clear();
            return S3GateStats::default();
        }
        if !self.config.enabled {
            let matched = reconcile_ephemeral_meta(messages, meta);
            if let Some(fmt) = formatter {
                for msg in messages.iter_mut() {
                    fmt.format_s3_message(msg);
                }
            }
            *meta = messages
                .iter()
                .zip(matched)
                .map(|(msg, item_meta)| {
                    let (priority, dedupe_key) = match item_meta {
                        Some((m, _)) => (m.priority, m.dedupe_key),
                        None => (priority_for_provenance(msg.provenance.as_ref()), None),
                    };
                    EphemeralItemMeta {
                        priority,
                        dedupe_key,
                        estimated_tokens: Some(estimate_content_tokens(&msg.content)),
                        content_digest: content_blocks_digest(&msg.content),
                        provenance: msg.provenance.clone(),
                    }
                })
                .collect();
            let estimated_tokens = estimate_messages_tokens(messages);
            return S3GateStats {
                estimated_tokens,
                trimmed_count: 0,
                dropped_count: 0,
                sources: super::projector_commit::extract_s3_sources(messages),
            };
        }

        let matched_meta = reconcile_ephemeral_meta(messages, meta);
        let initial_count = messages.len();
        let entries: Vec<S3Entry<Message>> = std::mem::take(messages)
            .into_iter()
            .zip(matched_meta)
            .enumerate()
            .map(|(original_index, (msg, item_meta))| {
                let (priority, explicit_dedupe, explicit_tokens) = match item_meta {
                    Some((m, content_unchanged)) => (
                        m.priority,
                        m.dedupe_key,
                        if content_unchanged {
                            m.estimated_tokens
                        } else {
                            None
                        },
                    ),
                    None => (priority_for_provenance(msg.provenance.as_ref()), None, None),
                };
                let category = classify_entry(priority, msg.provenance.as_ref());
                let dedupe_key =
                    explicit_dedupe.or_else(|| singleton_dedupe_key(msg.provenance.as_ref()));
                let content_digest = content_blocks_digest(&msg.content);
                let actual_formatted = formatted_message_tokens(&msg, formatter);
                // Respect caller-supplied `estimated_tokens` for scheduling
                // when larger than actual, while never letting an item
                // under-report below its real post-formatter token count.
                let tokens =
                    explicit_tokens.map_or(actual_formatted, |est| est.max(actual_formatted));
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

        let (mut kept, mut stats) = run_gate(
            entries,
            self.config,
            |msg, target| truncate_message_to_formatted_tokens(msg, target, formatter),
            |msg, target| compress_plan_message_to_formatted_tokens(msg, target, formatter),
            |msg| formatted_message_tokens(msg, formatter),
            |_msg, _new_tokens| {},
        );

        // Apply the provenance formatter to surviving entries now that raw
        // bodies are sized to fit with their envelopes.
        if let Some(fmt) = formatter {
            for entry in &mut kept {
                fmt.format_s3_message(&mut entry.payload);
                entry.tokens = estimate_content_tokens(&entry.payload.content);
            }
        }

        // Secondary convergence pass: if the actual formatted total still
        // exceeds `max_tokens` (for example under a non-monotonic custom
        // formatter), drop lowest-priority / oldest entries until the real
        // formatted token count is strictly `<= max_tokens`.
        while !kept.is_empty()
            && estimate_messages_tokens(&kept.iter().map(|e| e.payload.clone()).collect::<Vec<_>>())
                > self.config.max_tokens
        {
            if let Some((drop_idx, _)) = kept
                .iter()
                .enumerate()
                .min_by_key(|(_, e)| (e.priority, e.original_index))
            {
                kept.remove(drop_idx);
            } else {
                break;
            }
        }

        kept.sort_by_key(|entry| entry.original_index);
        let surviving_trimmed = kept.iter().filter(|entry| entry.was_trimmed).count();
        let surviving_meta: Vec<EphemeralItemMeta> = kept
            .iter()
            .map(|entry| EphemeralItemMeta {
                priority: entry.priority,
                dedupe_key: entry.dedupe_key.clone(),
                estimated_tokens: Some(entry.tokens),
                content_digest: content_blocks_digest(&entry.payload.content),
                provenance: entry.payload.provenance.clone(),
            })
            .collect();
        *messages = kept.into_iter().map(|entry| entry.payload).collect();
        *meta = surviving_meta;
        stats.estimated_tokens = estimate_messages_tokens(messages);
        stats.trimmed_count = surviving_trimmed;
        stats.dropped_count = initial_count.saturating_sub(messages.len());
        stats.sources = super::projector_commit::extract_s3_sources(messages);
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
            let sources: Vec<String> = items
                .iter()
                .map(|item| item.provenance.source.trim().to_string())
                .filter(|source| !source.is_empty())
                .collect::<std::collections::BTreeSet<_>>()
                .into_iter()
                .collect();
            return S3GateStats {
                estimated_tokens,
                trimmed_count: 0,
                dropped_count: 0,
                sources,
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
                let actual = estimate_content_tokens(&item.content);
                let tokens = item.estimated_tokens.map_or(actual, |est| est.max(actual));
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

        let (kept, mut stats) = run_gate(
            entries,
            self.config,
            |item, target| truncate_blocks_to_tokens(&mut item.content, target),
            |item, target| compress_plan_blocks_to_tokens(&mut item.content, target),
            |item| estimate_content_tokens(&item.content),
            |item, new_tokens| {
                item.estimated_tokens = Some(new_tokens);
            },
        );
        *items = kept.into_iter().map(|entry| entry.payload).collect();
        stats.sources = items
            .iter()
            .map(|item| item.provenance.source.trim().to_string())
            .filter(|source| !source.is_empty())
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect();
        stats
    }
}

/// Match each message in `ephemeral_tail` against preserved
/// [`EphemeralItemMeta`] entries, returning `(meta, content_unchanged)` per
/// message even if earlier hooks filtered, reordered, edited, or appended to
/// `ephemeral_tail`.
fn reconcile_ephemeral_meta(
    messages: &[Message],
    meta: &[EphemeralItemMeta],
) -> Vec<Option<(EphemeralItemMeta, bool)>> {
    if meta.is_empty() {
        return vec![None; messages.len()];
    }
    let mut used = vec![false; meta.len()];
    let mut matched = vec![None; messages.len()];
    let digests: Vec<String> = messages
        .iter()
        .map(|msg| content_blocks_digest(&msg.content))
        .collect();

    // Pass 1: exact same-index match on `(content_digest, provenance)`.
    if meta.len() == messages.len() {
        for i in 0..messages.len() {
            if meta[i].content_digest == digests[i] && meta[i].provenance == messages[i].provenance
            {
                used[i] = true;
                matched[i] = Some((meta[i].clone(), true));
            }
        }
    }

    // Pass 2: exact `(content_digest, provenance)` match anywhere (handles
    // hooks that filtered or reordered `ephemeral_tail`).
    for i in 0..messages.len() {
        if matched[i].is_some() {
            continue;
        }
        if let Some(meta_idx) = meta.iter().enumerate().position(|(idx, m)| {
            !used[idx] && m.content_digest == digests[i] && m.provenance == messages[i].provenance
        }) {
            used[meta_idx] = true;
            matched[i] = Some((meta[meta_idx].clone(), true));
        }
    }

    // Pass 3: same-index provenance match when a hook edited message content in
    // place (keep priority + dedupe_key, invalidate stale `estimated_tokens`).
    if meta.len() == messages.len() {
        for i in 0..messages.len() {
            if matched[i].is_none() && !used[i] && meta[i].provenance == messages[i].provenance {
                used[i] = true;
                matched[i] = Some((meta[i].clone(), false));
            }
        }
    }

    // Pass 4: when sibling items were added, removed, or dropped by
    // normalization (`meta.len() != messages.len()`), match any remaining
    // message whose provenance uniquely matches a single unused metadata entry
    // (preserving explicit `priority` and `dedupe_key` while invalidating stale
    // `estimated_tokens`).
    for i in 0..messages.len() {
        if matched[i].is_some() {
            continue;
        }
        let Some(prov) = messages[i].provenance.as_ref() else {
            continue;
        };
        let matching_msgs = (0..messages.len())
            .filter(|&j| matched[j].is_none() && messages[j].provenance.as_ref() == Some(prov))
            .count();
        let matching_metas: Vec<usize> = meta
            .iter()
            .enumerate()
            .filter(|(idx, m)| !used[*idx] && m.provenance.as_ref() == Some(prov))
            .map(|(idx, _)| idx)
            .collect();
        if matching_msgs == 1 && matching_metas.len() == 1 {
            let meta_idx = matching_metas[0];
            used[meta_idx] = true;
            matched[i] = Some((meta[meta_idx].clone(), false));
        }
    }

    matched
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
        "goal_objective"
            | "goal_reminder"
            | "plan_context"
            | "plan"
            | "reminder"
            | "loop_guard"
            | "error_evidence"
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
        | "recovery_handle" => ContextItem::PRIORITY_GOAL,
        "error_evidence" => PRIORITY_ERROR_EVIDENCE,
        "plan_context" | "plan" => ContextItem::PRIORITY_PLAN,
        "loop_guard" => PRIORITY_LOOP_GUARD,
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

fn run_gate<T, FTrunc, FPlan, FMeasure, FTokens>(
    mut entries: Vec<S3Entry<T>>,
    config: S3BudgetConfig,
    mut truncate_entry: FTrunc,
    mut compress_plan_entry: FPlan,
    mut measure_tokens: FMeasure,
    mut update_tokens: FTokens,
) -> (Vec<S3Entry<T>>, S3GateStats)
where
    T: Clone + PartialEq,
    FTrunc: FnMut(&mut T, usize) -> bool,
    FPlan: FnMut(&mut T, usize) -> bool,
    FMeasure: FnMut(&T) -> usize,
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
                sources: Vec::new(),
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
            &mut truncate_entry,
            &mut measure_tokens,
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
            &mut truncate_entry,
            &mut measure_tokens,
            &mut update_tokens,
        );
    }
    let current = total_tokens(&entries);
    if current > config.max_tokens {
        trim_or_drop_category(
            &mut entries,
            S3Category::Standard,
            current - config.max_tokens,
            &mut truncate_entry,
            &mut measure_tokens,
            &mut update_tokens,
        );
    }

    // Step 4: If still over total budget, compress plan / structured-summary
    // items to a 1-line summary + preserved handle before dropping.
    let current = total_tokens(&entries);
    if current > config.max_tokens {
        compress_or_drop_plan_category(
            &mut entries,
            current - config.max_tokens,
            config.max_tokens,
            &mut compress_plan_entry,
            &mut measure_tokens,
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
            &mut truncate_entry,
            &mut measure_tokens,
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
            sources: Vec::new(),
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

fn trim_or_drop_category<T, FTrunc, FMeasure, FTokens>(
    entries: &mut Vec<S3Entry<T>>,
    category: S3Category,
    mut excess: usize,
    truncate_entry: &mut FTrunc,
    measure_tokens: &mut FMeasure,
    update_tokens: &mut FTokens,
) where
    T: Clone + PartialEq,
    FTrunc: FnMut(&mut T, usize) -> bool,
    FMeasure: FnMut(&T) -> usize,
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
            let mut probe = entries[idx].payload.clone();
            if truncate_entry(&mut probe, target_tokens) {
                let new_tokens = measure_tokens(&probe);
                if new_tokens <= target_tokens {
                    let changed = probe != entries[idx].payload;
                    let saved = item_tokens.saturating_sub(new_tokens);
                    entries[idx].payload = probe;
                    entries[idx].tokens = new_tokens;
                    if changed {
                        entries[idx].was_trimmed = true;
                    }
                    update_tokens(&mut entries[idx].payload, new_tokens);
                    excess = excess.saturating_sub(saved);
                    continue;
                }
            }
            drop_flags[idx] = true;
            excess = excess.saturating_sub(item_tokens);
        }
    }

    let mut idx = 0usize;
    entries.retain(|_| {
        let keep = !drop_flags[idx];
        idx += 1;
        keep
    });
}

/// Step 4 dedicated compression for `S3Category::Plan` items:
/// Pass 4a probes 1-line summary + preserved handle compression transactionally
/// (leaving the entry intact on failure); Pass 4b shrinks further or drops
/// lowest-priority plan items only if total still exceeds `max_tokens`.
fn compress_or_drop_plan_category<T, FPlan, FMeasure, FTokens>(
    entries: &mut Vec<S3Entry<T>>,
    mut excess: usize,
    max_tokens: usize,
    compress_plan_entry: &mut FPlan,
    measure_tokens: &mut FMeasure,
    update_tokens: &mut FTokens,
) where
    T: Clone + PartialEq,
    FPlan: FnMut(&mut T, usize) -> bool,
    FMeasure: FnMut(&T) -> usize,
    FTokens: FnMut(&mut T, usize),
{
    if excess == 0 {
        return;
    }
    let mut order: Vec<usize> = entries
        .iter()
        .enumerate()
        .filter(|(_, entry)| entry.category == S3Category::Plan)
        .map(|(idx, _)| idx)
        .collect();
    order.sort_by_key(|&idx| (entries[idx].priority, entries[idx].original_index));

    let mut drop_flags = vec![false; entries.len()];

    // Pass 4a: transactionally probe 1-line summary + preserved handle
    // compression first, committing only when it strictly reduces tokens.
    for &idx in &order {
        if excess == 0 {
            break;
        }
        let item_tokens = entries[idx].tokens;
        let target_tokens = if item_tokens > excess {
            item_tokens - excess
        } else {
            item_tokens.saturating_sub(1).min(max_tokens.min(120))
        };
        if target_tokens == 0 {
            continue;
        }
        let mut probe = entries[idx].payload.clone();
        if compress_plan_entry(&mut probe, target_tokens) {
            let new_tokens = measure_tokens(&probe);
            if new_tokens < item_tokens && new_tokens <= target_tokens {
                let changed = probe != entries[idx].payload;
                let saved = item_tokens.saturating_sub(new_tokens);
                entries[idx].payload = probe;
                entries[idx].tokens = new_tokens;
                if changed {
                    entries[idx].was_trimmed = true;
                }
                update_tokens(&mut entries[idx].payload, new_tokens);
                excess = excess.saturating_sub(saved);
            }
        }
    }

    // Pass 4b: if still over budget after compression, shrink further or drop.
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
            let mut probe = entries[idx].payload.clone();
            if compress_plan_entry(&mut probe, target_tokens) {
                let new_tokens = measure_tokens(&probe);
                if new_tokens <= target_tokens {
                    let changed = probe != entries[idx].payload;
                    let saved = item_tokens.saturating_sub(new_tokens);
                    entries[idx].payload = probe;
                    entries[idx].tokens = new_tokens;
                    if changed {
                        entries[idx].was_trimmed = true;
                    }
                    update_tokens(&mut entries[idx].payload, new_tokens);
                    excess = excess.saturating_sub(saved);
                    continue;
                }
            }
            drop_flags[idx] = true;
            excess = excess.saturating_sub(item_tokens);
        }
    }

    let mut idx = 0usize;
    entries.retain(|_| {
        let keep = !drop_flags[idx];
        idx += 1;
        keep
    });
}

fn compute_water_filling_cap<T>(entries: &[S3Entry<T>], max_tokens: usize) -> usize {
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
    cap
}

/// Priority-tiered water-filling for Step 5 (`GoalOrError`): partitions entries
/// by distinct priority tier and trims or drops the lowest tier first so
/// higher-priority goals (e.g. `priority = 100`) are never trimmed to
/// accommodate lower-priority reminders (`95`) or error evidence (`90`).
fn trim_goal_items_to_budget<T, FTrunc, FMeasure, FTokens>(
    entries: &mut Vec<S3Entry<T>>,
    max_tokens: usize,
    truncate_entry: &mut FTrunc,
    measure_tokens: &mut FMeasure,
    update_tokens: &mut FTokens,
) where
    T: Clone + PartialEq,
    FTrunc: FnMut(&mut T, usize) -> bool,
    FMeasure: FnMut(&T) -> usize,
    FTokens: FnMut(&mut T, usize),
{
    loop {
        if entries.is_empty() || total_tokens(entries) <= max_tokens {
            return;
        }
        let min_priority = entries.iter().map(|e| e.priority).min().unwrap();
        let max_priority = entries.iter().map(|e| e.priority).max().unwrap();
        if min_priority == max_priority {
            trim_single_tier_to_budget(
                entries,
                max_tokens,
                truncate_entry,
                measure_tokens,
                update_tokens,
            );
            return;
        }
        let higher_tokens = entries
            .iter()
            .filter(|e| e.priority > min_priority)
            .fold(0usize, |acc, e| acc.saturating_add(e.tokens));
        if higher_tokens >= max_tokens {
            entries.retain(|e| e.priority > min_priority);
            continue;
        }
        let (mut tier, higher): (Vec<_>, Vec<_>) =
            entries.drain(..).partition(|e| e.priority == min_priority);
        trim_single_tier_to_budget(
            &mut tier,
            max_tokens - higher_tokens,
            truncate_entry,
            measure_tokens,
            update_tokens,
        );
        *entries = higher;
        entries.extend(tier);
    }
}

/// Water-filling cap within a single equal-priority tier: compute the highest
/// per-item ceiling `cap` such that `sum(min(tokens_i, cap)) <= max_tokens`.
/// Probes truncation non-destructively; if any remaining item cannot fit in
/// `cap` (e.g. `cap` < provenance envelope overhead), drops ONLY the single
/// lowest `(priority, original_index)` item and recomputes iteratively.
fn trim_single_tier_to_budget<T, FTrunc, FMeasure, FTokens>(
    entries: &mut Vec<S3Entry<T>>,
    max_tokens: usize,
    truncate_entry: &mut FTrunc,
    measure_tokens: &mut FMeasure,
    update_tokens: &mut FTokens,
) where
    T: Clone + PartialEq,
    FTrunc: FnMut(&mut T, usize) -> bool,
    FMeasure: FnMut(&T) -> usize,
    FTokens: FnMut(&mut T, usize),
{
    loop {
        if entries.is_empty() || total_tokens(entries) <= max_tokens {
            return;
        }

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
            continue;
        }

        let cap = compute_water_filling_cap(entries, max_tokens);
        let mut staged: Vec<Option<(T, usize, bool)>> = Vec::with_capacity(entries.len());
        let mut all_fit = true;

        for entry in entries.iter() {
            if entry.tokens > cap {
                let mut probe = entry.payload.clone();
                if truncate_entry(&mut probe, cap) {
                    let new_tokens = measure_tokens(&probe);
                    if new_tokens <= cap {
                        let changed = probe != entry.payload;
                        staged.push(Some((probe, new_tokens, changed)));
                        continue;
                    }
                }
                all_fit = false;
                break;
            } else {
                staged.push(None);
            }
        }

        if all_fit {
            for (entry, update) in entries.iter_mut().zip(staged) {
                if let Some((payload, new_tokens, changed)) = update {
                    entry.payload = payload;
                    entry.tokens = new_tokens;
                    if changed {
                        entry.was_trimmed = true;
                    }
                    update_tokens(&mut entry.payload, new_tokens);
                }
            }
            return;
        }

        let drop_idx = entries
            .iter()
            .enumerate()
            .min_by_key(|(_, e)| (e.priority, e.original_index))
            .map(|(idx, _)| idx)
            .expect("entries is non-empty");
        entries.remove(drop_idx);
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
    ) -> Result<Verdict, LoomError> {
        let s3_config = *self.s3_budget.lock().unwrap_or_else(|e| e.into_inner());
        let formatter = self
            .provenance_formatter
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();

        // Format any explicitly untrusted S2 messages not already wrapped
        // during `RuntimeRequestProjector::project` (e.g. injected by
        // `transform_context` or when a custom `RequestProjector` is active).
        let already_formatted_s2 = self.request_projector.take_formatted_s2_digests();
        if let Some(fmt) = formatter.as_deref() {
            for message in &mut request.messages {
                format_unformatted_s2_message(message, fmt, &already_formatted_s2);
            }
        }

        let stats = S3BudgetGate::new(s3_config).apply_request(request, formatter.as_deref());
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
        Ok(Verdict::Continue)
    }
}

#[cfg(test)]
#[path = "s3_budget_tests.rs"]
mod tests;
