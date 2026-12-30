//! Optional tiered error-aware failure-loop guard (`S3` nudge + pre-call
//! escalation).
//!
//! Tracks non-synthetic tool executions inside a sliding window so both
//! consecutive (`A-A`) and interleaved (`A-B-A-B`) failure loops are detected.
//! Error fingerprints key on `(tool_name, canonical_args_hash, outcome_class)`
//! derived from `ToolFailure.{kind, phase, code}` (or the normalized first
//! error line when unstructured), ignoring full output text so varying error
//! bodies from the same root failure still trigger. Non-error fingerprints
//! retain `output_digest`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use loom_core::{
    ContentBlock, ContextItem, ContextTrust, EphemeralItemMeta, ErrorDisposition, ErrorKind,
    ErrorPhase, ErrorVisibility, FailureOrigin, FailureRecord, Hook, LoomError, Message,
    MessageProvenance, RequestContext, Role, SideEffectState, ToolCallPayload, ToolFailure,
    ToolGate, ToolResult, ToolResultAction,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::epoch::sha256_hex;

/// S3 priority assigned to failure-loop nudges (above reminders and retrieval,
/// below plan and goal items so loop guidance survives reminder eviction).
pub const PRIORITY_LOOP_GUARD: u8 = 65;

const LOOP_GUARD_SOURCE: &str = "runtime:loop_guard";
const LOOP_GUARD_KIND: &str = "loop_guard";

/// Action taken once a repeated fingerprint reaches [`FailureLoopConfig::escalate_after`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LoopEscalation {
    /// Emit S3 advisory nudges only (bounded by `max_nudges`).
    #[default]
    NudgeOnly,
    /// Block repeated calls in preflight with `ErrorKind::Conflict` and
    /// `details.code = "repeated_failure_loop"` (`SideEffectState::NotStarted`).
    DenyToModel,
    /// Escalate through `ToolGate::Ask` (`PermissionBroker`, fail-closed when
    /// unset); approving the call resets that fingerprint's counter.
    Ask,
    /// Terminate the current turn cleanly via `ToolGate::AbortRun` with a
    /// harness `FailureRecord` (`origin = Harness`, `disposition = AbortTurn`).
    AbortRun,
}

/// Configuration for [`FailureLoopGuard`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailureLoopConfig {
    /// When `false`, [`FailureLoopGuard`] neither nudges nor escalates.
    pub enabled: bool,
    /// Matching error executions in the sliding window required before nudging
    /// (default `2`). `0` disables error-tier detection.
    pub error_threshold: usize,
    /// Matching non-error executions in the sliding window required before
    /// nudging (default `4`). `0` disables non-error-tier detection.
    pub non_error_threshold: usize,
    /// Maximum number of recent non-synthetic tool executions retained in the
    /// sliding window (default `16`).
    pub window_size: usize,
    /// Maximum number of S3 nudges emitted per `(tool_name, canonical_args_hash)`
    /// call key (default `3`). `0` emits no nudges.
    pub max_nudges: usize,
    /// Matching executions in the sliding window required before applying
    /// [`Self::escalation`] (default `4`). `0` disables escalation.
    pub escalate_after: usize,
    /// Escalation mode once [`Self::escalate_after`] is reached.
    pub escalation: LoopEscalation,
}

impl Default for FailureLoopConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            error_threshold: 2,
            non_error_threshold: 4,
            window_size: 16,
            max_nudges: 3,
            escalate_after: 4,
            escalation: LoopEscalation::NudgeOnly,
        }
    }
}

impl FailureLoopConfig {
    pub fn disabled() -> Self {
        Self {
            enabled: false,
            ..Self::default()
        }
    }

    pub fn with_enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }

    pub fn with_error_threshold(mut self, threshold: usize) -> Self {
        self.error_threshold = threshold;
        self
    }

    pub fn with_non_error_threshold(mut self, threshold: usize) -> Self {
        self.non_error_threshold = threshold;
        self
    }

    pub fn with_window_size(mut self, window_size: usize) -> Self {
        self.window_size = window_size;
        self
    }

    pub fn with_max_nudges(mut self, max_nudges: usize) -> Self {
        self.max_nudges = max_nudges;
        self
    }

    pub fn with_escalate_after(mut self, escalate_after: usize) -> Self {
        self.escalate_after = escalate_after;
        self
    }

    pub fn with_escalation(mut self, escalation: LoopEscalation) -> Self {
        self.escalation = escalation;
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct CallKey {
    tool_name: String,
    args_hash: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ExecutionFingerprint {
    tool_name: String,
    args_hash: String,
    outcome_class: String,
    is_error: bool,
}

impl ExecutionFingerprint {
    fn call_key(&self) -> CallKey {
        CallKey {
            tool_name: self.tool_name.clone(),
            args_hash: self.args_hash.clone(),
        }
    }
}

#[derive(Debug, Clone)]
struct ExecutionRecord {
    call_id: String,
    fingerprint: ExecutionFingerprint,
}

/// Snapshot of runtime loop-guard counters for observability and tests.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FailureLoopStats {
    pub nudges_emitted: u64,
    pub escalations_triggered: u64,
    pub window_len: usize,
}

/// Mutable state backing [`RuntimeFailureLoopGuardHook`] across a session.
#[derive(Debug, Default)]
pub struct FailureLoopState {
    window: VecDeque<ExecutionRecord>,
    seen_call_ids: HashSet<String>,
    suppressed_call_ids: HashSet<String>,
    in_flight_calls: HashMap<String, CallKey>,
    nudge_counts: HashMap<CallKey, usize>,
    pending_nudge: Option<(CallKey, String)>,
    pending_ask_keys: HashMap<String, CallKey>,
    last_abort_record: Option<FailureRecord>,
    nudges_emitted: u64,
    escalations_triggered: u64,
    clear_existing_on_next_scan: bool,
}

impl FailureLoopState {
    pub fn new() -> Self {
        Self::default()
    }

    /// Clear all sliding-window records, nudge counters, and pending ask state.
    pub fn clear(&mut self) {
        self.window.clear();
        self.seen_call_ids.clear();
        self.suppressed_call_ids.clear();
        self.in_flight_calls.clear();
        self.nudge_counts.clear();
        self.pending_nudge = None;
        self.pending_ask_keys.clear();
        self.last_abort_record = None;
        self.clear_existing_on_next_scan = false;
    }

    /// Clear counters while marking already-persisted tool results on the next
    /// scan (for example after compaction or branch switch where surviving
    /// recent results remain in the projected transcript) as baseline history
    /// that must not immediately re-trip the freshly reset guard.
    pub fn reset_with_baseline(&mut self) {
        self.clear();
        self.clear_existing_on_next_scan = true;
    }

    /// Suppress all currently tracked results matching `messages` (used after
    /// durable compaction so pre-compaction failures do not re-trigger).
    pub fn reset_from_messages(&mut self, messages: &[Message]) {
        self.clear();
        for message in messages {
            for block in &message.content {
                if let ContentBlock::ToolResult { tool_call_id, .. } = block {
                    self.suppressed_call_ids.insert(tool_call_id.clone());
                }
            }
        }
    }

    pub fn stats(&self) -> FailureLoopStats {
        FailureLoopStats {
            nudges_emitted: self.nudges_emitted,
            escalations_triggered: self.escalations_triggered,
            window_len: self.window.len(),
        }
    }

    pub fn take_last_abort_record(&mut self) -> Option<FailureRecord> {
        self.last_abort_record.take()
    }

    /// Clear per-call in-flight and pending-Ask bookkeeping for calls that
    /// ended without reaching `after_tool_call` (denied, aborted, timed out,
    /// cancelled, or panicked).
    pub fn clear_in_flight(&mut self) {
        self.in_flight_calls.clear();
        self.pending_ask_keys.clear();
    }

    #[cfg(test)]
    pub(crate) fn in_flight_counts(&self) -> (usize, usize) {
        (self.in_flight_calls.len(), self.pending_ask_keys.len())
    }

    fn trim_window(&mut self, window_size: usize) {
        while self.window.len() > window_size {
            self.window.pop_front();
        }
    }

    fn push_record(&mut self, record: ExecutionRecord, window_size: usize) {
        if window_size == 0 || self.suppressed_call_ids.contains(&record.call_id) {
            return;
        }
        if !self.seen_call_ids.insert(record.call_id.clone()) {
            return;
        }
        self.window.push_back(record);
        self.trim_window(window_size);
    }

    fn sync_from_messages(&mut self, messages: &[Message], window_size: usize) {
        if self.clear_existing_on_next_scan {
            for message in messages {
                for block in &message.content {
                    if let ContentBlock::ToolResult { tool_call_id, .. } = block {
                        self.suppressed_call_ids.insert(tool_call_id.clone());
                    }
                }
            }
            self.clear_existing_on_next_scan = false;
            return;
        }
        if window_size == 0 {
            self.window.clear();
            return;
        }
        let records = extract_execution_records(messages);
        for record in records {
            self.push_record(record, window_size);
        }
    }

    fn reset_call_key(&mut self, key: &CallKey) {
        self.nudge_counts.remove(key);
        if self.pending_nudge.as_ref().is_some_and(|(k, _)| k == key) {
            self.pending_nudge = None;
        }
        let matching_ids: Vec<String> = self
            .window
            .iter()
            .filter(|rec| {
                rec.fingerprint.tool_name == key.tool_name
                    && rec.fingerprint.args_hash == key.args_hash
            })
            .map(|rec| rec.call_id.clone())
            .collect();
        for id in matching_ids {
            self.suppressed_call_ids.insert(id);
        }
        self.window.retain(|rec| {
            !(rec.fingerprint.tool_name == key.tool_name
                && rec.fingerprint.args_hash == key.args_hash)
        });
    }

    fn max_count_for_call_key(
        &self,
        key: &CallKey,
        config: FailureLoopConfig,
    ) -> Option<(usize, bool)> {
        if !config.enabled || config.window_size == 0 {
            return None;
        }
        let mut counts: HashMap<(&str, bool), usize> = HashMap::new();
        for rec in &self.window {
            let tier_enabled = if rec.fingerprint.is_error {
                config.error_threshold > 0
            } else {
                config.non_error_threshold > 0
            };
            if tier_enabled
                && rec.fingerprint.tool_name == key.tool_name
                && rec.fingerprint.args_hash == key.args_hash
                && !self.suppressed_call_ids.contains(&rec.call_id)
            {
                *counts
                    .entry((
                        rec.fingerprint.outcome_class.as_str(),
                        rec.fingerprint.is_error,
                    ))
                    .or_insert(0) += 1;
            }
        }
        counts
            .into_iter()
            .map(|((_, is_error), count)| (count, is_error))
            .max_by_key(|(count, _)| *count)
    }

    /// Prepare an advisory nudge without charging `max_nudges` yet; the
    /// charge happens in [`Self::record_nudge_sent`] only after the provider
    /// accepts a request whose final post-`S3BudgetGate` tail still contains
    /// the nudge.
    fn select_nudge(
        &mut self,
        messages: &[Message],
        config: FailureLoopConfig,
    ) -> Option<ContextItem> {
        self.pending_nudge = None;
        if !config.enabled || config.window_size == 0 {
            return None;
        }
        self.sync_from_messages(messages, config.window_size);
        if config.max_nudges == 0 || is_turn_ended_after_last_tool(messages) {
            return None;
        }
        let candidate = find_repeated_fingerprint(&self.window, config)?;
        let call_key = candidate.fingerprint.call_key();
        let emitted = self.nudge_counts.get(&call_key).copied().unwrap_or(0);
        if emitted >= config.max_nudges {
            return None;
        }
        let expected_prefix = format!("Loop detected: tool `{}`", candidate.fingerprint.tool_name);
        self.pending_nudge = Some((call_key, expected_prefix));
        Some(build_nudge_item(&candidate, self.window.len()))
    }

    /// Charge the pending nudge against `max_nudges` and `nudges_emitted` ONLY
    /// when the provider accepted a request whose final post-`S3BudgetGate`
    /// `ephemeral_tail` (and aligned `ephemeral_tail_meta`, when present)
    /// still carries that nudge.
    pub fn record_nudge_sent(
        &mut self,
        ephemeral_tail: &[Message],
        ephemeral_tail_meta: &[EphemeralItemMeta],
    ) -> bool {
        let Some((call_key, expected_prefix)) = self.pending_nudge.take() else {
            return false;
        };
        let meta_aligned = ephemeral_tail_meta.len() == ephemeral_tail.len();
        let delivered = ephemeral_tail.iter().enumerate().any(|(idx, msg)| {
            let prov_ok = msg.provenance.as_ref().is_some_and(|p| {
                p.trust == ContextTrust::Trusted
                    && p.source == LOOP_GUARD_SOURCE
                    && p.kind == LOOP_GUARD_KIND
            });
            if !prov_ok {
                return false;
            }
            if meta_aligned
                && !ephemeral_tail_meta[idx]
                    .provenance
                    .as_ref()
                    .is_some_and(|p| {
                        p.trust == ContextTrust::Trusted
                            && p.source == LOOP_GUARD_SOURCE
                            && p.kind == LOOP_GUARD_KIND
                    })
            {
                return false;
            }
            msg.content.iter().any(|block| match block {
                ContentBlock::Text { text } => text.contains(&expected_prefix),
                _ => false,
            })
        });
        if !delivered {
            return false;
        }
        let emitted = self.nudge_counts.get(&call_key).copied().unwrap_or(0);
        self.nudge_counts.insert(call_key, emitted + 1);
        self.nudges_emitted += 1;
        true
    }
}

/// Stateless/reusable hook that nudges the model when recent tool executions
/// repeat within the sliding window (consecutive or interleaved).
#[derive(Debug, Clone, Copy, Default)]
pub struct FailureLoopGuard {
    config: FailureLoopConfig,
}

impl FailureLoopGuard {
    pub fn new(config: FailureLoopConfig) -> Self {
        Self { config }
    }

    pub fn config(&self) -> FailureLoopConfig {
        self.config
    }

    /// Inspect `messages` and return an advisory S3 [`ContextItem`] when any
    /// fingerprint in the trailing sliding window crosses its threshold.
    pub fn detect(&self, messages: &[Message]) -> Option<ContextItem> {
        detect_loop(messages, self.config)
    }
}

#[async_trait]
impl Hook for FailureLoopGuard {
    async fn request_context(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        context: &RequestContext<'_>,
    ) -> Result<Vec<ContextItem>, LoomError> {
        Ok(self.detect(context.messages).into_iter().collect())
    }
}

/// Internal runtime wrapper backed by live-mutable [`FailureLoopConfig`] and
/// [`FailureLoopState`] slots on [`crate::RuntimeSession`].
pub(crate) struct RuntimeFailureLoopGuardHook {
    config: Arc<Mutex<FailureLoopConfig>>,
    state: Arc<Mutex<FailureLoopState>>,
}

impl RuntimeFailureLoopGuardHook {
    pub(crate) fn new(
        config: Arc<Mutex<FailureLoopConfig>>,
        state: Arc<Mutex<FailureLoopState>>,
    ) -> Self {
        Self { config, state }
    }
}

#[async_trait]
impl Hook for RuntimeFailureLoopGuardHook {
    async fn request_context(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        context: &RequestContext<'_>,
    ) -> Result<Vec<ContextItem>, LoomError> {
        let cfg = *self.config.lock().unwrap_or_else(|e| e.into_inner());
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        Ok(state
            .select_nudge(context.messages, cfg)
            .into_iter()
            .collect())
    }

    async fn before_tool_call(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        call: &mut ToolCallPayload,
    ) -> Result<ToolGate, LoomError> {
        let cfg = *self.config.lock().unwrap_or_else(|e| e.into_inner());
        if !cfg.enabled || cfg.window_size == 0 {
            return Ok(ToolGate::Allow);
        }
        let call_key = CallKey {
            tool_name: call.tool_name.clone(),
            args_hash: canonical_value_digest(&call.arguments),
        };
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state
            .in_flight_calls
            .insert(call.call_id.clone(), call_key.clone());

        if cfg.escalate_after == 0 || cfg.escalation == LoopEscalation::NudgeOnly {
            return Ok(ToolGate::Allow);
        }
        let Some((count, _is_error)) = state.max_count_for_call_key(&call_key, cfg) else {
            return Ok(ToolGate::Allow);
        };
        if count < cfg.escalate_after {
            return Ok(ToolGate::Allow);
        }

        state.escalations_triggered += 1;
        match cfg.escalation {
            LoopEscalation::NudgeOnly => Ok(ToolGate::Allow),
            LoopEscalation::DenyToModel => {
                state.in_flight_calls.remove(&call.call_id);
                Err(LoomError::new(
                    ErrorKind::Conflict,
                    format!(
                        "repeated failure loop blocked: tool `{}` already matched {} times in the last {} calls",
                        call.tool_name, count, cfg.window_size
                    ),
                )
                .with_retryable(false)
                .with_phase(ErrorPhase::Hook)
                .with_details(json!({
                    "code": "repeated_failure_loop",
                    "tool_name": call.tool_name,
                    "count": count,
                })))
            }
            LoopEscalation::Ask => {
                state
                    .pending_ask_keys
                    .insert(call.call_id.clone(), call_key);
                Ok(ToolGate::Ask {
                    reason: format!(
                        "repeated failure loop detected for tool `{}` ({count} matching calls); approve to retry",
                        call.tool_name
                    ),
                })
            }
            LoopEscalation::AbortRun => {
                state.in_flight_calls.remove(&call.call_id);
                let reason = format!(
                    "repeated failure loop detected for tool `{}` ({count} matching calls); aborting turn",
                    call.tool_name
                );
                let error = LoomError::new(ErrorKind::Conflict, reason.clone())
                    .with_retryable(false)
                    .with_phase(ErrorPhase::Hook)
                    .with_details(json!({
                        "code": "repeated_failure_loop",
                        "tool_name": call.tool_name,
                        "count": count,
                    }));
                state.last_abort_record = Some(FailureRecord::from_error(
                    &error,
                    FailureOrigin::Harness,
                    ErrorDisposition::AbortTurn,
                    SideEffectState::NotStarted,
                    ErrorVisibility::Both,
                ));
                Ok(ToolGate::AbortRun { reason })
            }
        }
    }

    async fn after_tool_call(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        call: &ToolCallPayload,
        result: &mut ToolResult,
    ) -> Result<ToolResultAction, LoomError> {
        let cfg = *self.config.lock().unwrap_or_else(|e| e.into_inner());
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let call_key = state
            .in_flight_calls
            .remove(&call.call_id)
            .unwrap_or_else(|| CallKey {
                tool_name: call.tool_name.clone(),
                args_hash: canonical_value_digest(&call.arguments),
            });
        // If this call ran after an `Ask` escalation was explicitly approved,
        // reset the counter for that fingerprint before recording the new result.
        if let Some(approved_key) = state.pending_ask_keys.remove(&call.call_id) {
            state.reset_call_key(&approved_key);
        }
        if !cfg.enabled || cfg.window_size == 0 || result.synthetic {
            return Ok(ToolResultAction::Continue);
        }
        let outcome_class = if result.is_error {
            error_outcome_class(
                result.failure.as_ref(),
                result.error.as_ref(),
                &result.content,
            )
        } else {
            canonical_blocks_digest(&result.content)
        };
        let record = ExecutionRecord {
            call_id: call.call_id.clone(),
            fingerprint: ExecutionFingerprint {
                tool_name: call_key.tool_name,
                args_hash: call_key.args_hash,
                outcome_class,
                is_error: result.is_error,
            },
        };
        state.push_record(record, cfg.window_size);
        Ok(ToolResultAction::Continue)
    }
}

struct RepeatedCandidate {
    fingerprint: ExecutionFingerprint,
    count: usize,
    consecutive: bool,
}

fn detect_loop(messages: &[Message], config: FailureLoopConfig) -> Option<ContextItem> {
    if !config.enabled || config.window_size == 0 || config.max_nudges == 0 {
        return None;
    }
    if is_turn_ended_after_last_tool(messages) {
        return None;
    }
    let records = extract_execution_records(messages);
    let start = records.len().saturating_sub(config.window_size);
    let mut window = VecDeque::with_capacity(records.len() - start);
    for rec in records.into_iter().skip(start) {
        window.push_back(rec);
    }
    let candidate = find_repeated_fingerprint(&window, config)?;
    Some(build_nudge_item(&candidate, window.len()))
}

fn find_repeated_fingerprint(
    window: &VecDeque<ExecutionRecord>,
    config: FailureLoopConfig,
) -> Option<RepeatedCandidate> {
    let latest = window.back()?;
    let mut counts: HashMap<&ExecutionFingerprint, usize> = HashMap::new();
    for rec in window {
        *counts.entry(&rec.fingerprint).or_insert(0) += 1;
    }
    // Walk backward from the most recent execution so newly triggered repeats
    // take precedence (including interleaved A-B-A-B loops).
    for rec in window.iter().rev() {
        let count = counts.get(&rec.fingerprint).copied().unwrap_or(0);
        let threshold = if rec.fingerprint.is_error {
            config.error_threshold
        } else {
            config.non_error_threshold
        };
        if threshold > 0 && count >= threshold {
            let consecutive = rec.fingerprint == latest.fingerprint
                && window
                    .iter()
                    .rev()
                    .take_while(|item| item.fingerprint == rec.fingerprint)
                    .count()
                    >= threshold;
            return Some(RepeatedCandidate {
                fingerprint: rec.fingerprint.clone(),
                count,
                consecutive,
            });
        }
    }
    None
}

fn build_nudge_item(candidate: &RepeatedCandidate, window_len: usize) -> ContextItem {
    let outcome = if candidate.fingerprint.is_error {
        "returned the same error"
    } else {
        "returned unchanged output"
    };
    let text = if candidate.consecutive {
        format!(
            "Loop detected: tool `{}` was called {} consecutive times with identical arguments and {}. \
             Re-examine your assumptions, inspect the inputs or output carefully, and try a different strategy instead of repeating the same call.",
            candidate.fingerprint.tool_name, candidate.count, outcome
        )
    } else {
        format!(
            "Loop detected: tool `{}` repeated {} times within the last {} calls with identical arguments and {}. \
             Break out of the cycle by changing your inputs, inspecting state, or choosing a different strategy.",
            candidate.fingerprint.tool_name, candidate.count, window_len, outcome
        )
    };

    ContextItem::new(
        vec![ContentBlock::text(text)],
        MessageProvenance {
            source: LOOP_GUARD_SOURCE.to_string(),
            trust: ContextTrust::Trusted,
            kind: LOOP_GUARD_KIND.to_string(),
        },
    )
    .with_priority(PRIORITY_LOOP_GUARD)
    .with_dedupe_key(LOOP_GUARD_SOURCE)
}

fn is_turn_ended_after_last_tool(messages: &[Message]) -> bool {
    let Some(last_idx) = messages.iter().rposition(|message| {
        message
            .content
            .iter()
            .any(|block| matches!(block, ContentBlock::ToolResult { .. }))
    }) else {
        return false;
    };
    messages[last_idx + 1..].iter().any(|message| {
        message.role == Role::Assistant
            && !message
                .content
                .iter()
                .any(|block| matches!(block, ContentBlock::ToolCall { .. }))
    })
}

fn extract_execution_records(messages: &[Message]) -> Vec<ExecutionRecord> {
    let mut calls: HashMap<&str, (&str, &Value)> = HashMap::new();
    let mut records = Vec::new();
    for message in messages {
        for block in &message.content {
            match block {
                ContentBlock::ToolCall {
                    id,
                    name,
                    arguments,
                    ..
                } => {
                    calls.insert(id.as_str(), (name.as_str(), arguments));
                }
                ContentBlock::ToolResult {
                    tool_call_id,
                    tool_name,
                    content,
                    is_error,
                    synthetic,
                    failure,
                    ..
                } => {
                    if *synthetic {
                        continue;
                    }
                    let (resolved_name, args_value) = match calls.get(tool_call_id.as_str()) {
                        Some((name, args)) => (*name, Some(*args)),
                        None => (tool_name.as_deref().unwrap_or("unknown"), None),
                    };
                    let args_hash = canonical_value_digest(args_value.unwrap_or(&Value::Null));
                    let outcome_class = if *is_error {
                        error_outcome_class(failure.as_ref(), None, content)
                    } else {
                        canonical_blocks_digest(content)
                    };
                    records.push(ExecutionRecord {
                        call_id: tool_call_id.clone(),
                        fingerprint: ExecutionFingerprint {
                            tool_name: resolved_name.to_string(),
                            args_hash,
                            outcome_class,
                            is_error: *is_error,
                        },
                    });
                }
                _ => {}
            }
        }
    }
    records
}

/// Derive a stable error outcome class from `ToolFailure.{kind, phase, code}`
/// (or `LoomError.{kind, phase, details.code}` before `finalize_body_result`
/// runs), ignoring full output text/digest so varying error messages with the
/// same failure class match. When unstructured, fall back to the normalized
/// first non-empty error line.
fn error_outcome_class(
    failure: Option<&ToolFailure>,
    error: Option<&LoomError>,
    content: &[ContentBlock],
) -> String {
    if let Some(failure) = failure {
        let code = failure.code.as_deref().unwrap_or("");
        return format!("err:{:?}:{:?}:{code}", failure.kind, failure.phase);
    }
    if let Some(error) = error {
        let code = error
            .details
            .as_ref()
            .and_then(|d| d.get("code"))
            .and_then(Value::as_str)
            .unwrap_or("");
        return format!("err:{:?}:{:?}:{code}", error.kind, error.phase);
    }
    let first_line = content
        .iter()
        .find_map(|block| match block {
            ContentBlock::Text { text } => {
                text.lines().map(str::trim).find(|line| !line.is_empty())
            }
            _ => None,
        })
        .unwrap_or("");
    let normalized = first_line
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    let capped: String = normalized.chars().take(120).collect();
    format!("err_raw:{capped}")
}

fn canonical_value_digest(value: &Value) -> String {
    let mut buf = Vec::new();
    write_canonical_json(value, &mut buf);
    sha256_hex(&buf)
}

fn canonical_blocks_digest(blocks: &[ContentBlock]) -> String {
    match serde_json::to_value(blocks) {
        Ok(value) => canonical_value_digest(&value),
        Err(_) => {
            let bytes = serde_json::to_vec(blocks).unwrap_or_default();
            sha256_hex(&bytes)
        }
    }
}

/// Deterministic canonical JSON encoder (object keys sorted alphabetically) so
/// key ordering stays stable regardless of Cargo feature unification on
/// `serde_json`.
fn write_canonical_json(value: &Value, out: &mut Vec<u8>) {
    match value {
        Value::Object(map) => {
            let mut entries: Vec<(&str, &Value)> =
                map.iter().map(|(k, v)| (k.as_str(), v)).collect();
            entries.sort_unstable_by_key(|(k, _)| *k);
            out.push(b'{');
            for (idx, (k, v)) in entries.into_iter().enumerate() {
                if idx > 0 {
                    out.push(b',');
                }
                if let Ok(encoded_key) = serde_json::to_vec(k) {
                    out.extend_from_slice(&encoded_key);
                }
                out.push(b':');
                write_canonical_json(v, out);
            }
            out.push(b'}');
        }
        Value::Array(items) => {
            out.push(b'[');
            for (idx, item) in items.iter().enumerate() {
                if idx > 0 {
                    out.push(b',');
                }
                write_canonical_json(item, out);
            }
            out.push(b']');
        }
        other => {
            if let Ok(encoded) = serde_json::to_vec(other) {
                out.extend_from_slice(&encoded);
            }
        }
    }
}

#[cfg(test)]
#[path = "loop_guard_tests.rs"]
mod tests;
