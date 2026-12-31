//! Ledger commit calculation, prefix-stability encoding, and cache-hit helpers
//! for [`super::projector::RuntimeRequestProjector`].

use std::collections::BTreeSet;

use loom_compaction::estimate_messages_tokens;
use loom_core::{
    ContentBlock, HookDispatchSummary, Message, MiddlewareReport, ToolDefinition, Usage,
};

use super::epoch::{
    EpochSwitchReason, sha256_hex, tool_definitions_with_digests, tool_schema_digest,
};
use super::error_evidence::ERROR_EVIDENCE_KIND;
use super::ledger::ProjectionLedger;
use super::pressure::{AnchorState, estimate_s0_rendered_tokens, estimate_s1_s2_tokens};
use super::projector::RuntimeRequestProjector;
use super::projector_commit::{ContextTelemetry, PendingCallContext, StagedProjection};
use super::report::{ContextEpochSwitchEvent, ContextReport};

/// Inputs required to commit a [`StagedProjection`] into a [`ProjectionLedger`].
pub(crate) struct LedgerCommitInput<'a> {
    pub staged: StagedProjection,
    pub rendered_system: &'a str,
    pub tools: &'a [ToolDefinition],
    pub messages: &'a [Message],
    pub ephemeral_tail: &'a [Message],
    pub input_limit: Option<usize>,
    pub soft_limit: Option<usize>,
    pub hook_summary: Option<HookDispatchSummary>,
    pub middleware_report: Option<MiddlewareReport>,
    pub telemetry: ContextTelemetry,
    pub loop_counters: (usize, usize),
}

pub(crate) fn count_error_evidence_s3(ephemeral_tail: &[Message]) -> usize {
    ephemeral_tail
        .iter()
        .filter(|msg| {
            msg.provenance
                .as_ref()
                .is_some_and(|p| p.kind == ERROR_EVIDENCE_KIND)
        })
        .count()
}

fn count_synthetic_blocks(blocks: &[ContentBlock]) -> usize {
    let mut count = 0usize;
    for block in blocks {
        if let ContentBlock::ToolResult {
            synthetic, content, ..
        } = block
        {
            if *synthetic {
                count += 1;
            }
            count += count_synthetic_blocks(content);
        }
    }
    count
}

pub(crate) fn count_synthetic_tool_results(messages: &[Message]) -> usize {
    messages
        .iter()
        .map(|msg| count_synthetic_blocks(&msg.content))
        .sum()
}

/// Encode `S0 + S1 + S2` as an append-only canonical byte stream (one JSON
/// record per line) and return `(full_prefix_bytes, messages_only_bytes)`.
/// Keeping `messages_only_bytes` separate ensures tool tail-append never masks
/// an S1+S2 message prefix divergence.
pub(crate) fn encode_stable_prefix_parts(
    rendered_system: &str,
    tools: &[ToolDefinition],
    messages: &[Message],
) -> (Vec<u8>, Vec<u8>) {
    let mut full = Vec::with_capacity(rendered_system.len() + 256);
    full.extend_from_slice(b"S0:");
    if let Ok(encoded) = serde_json::to_vec(&rendered_system) {
        full.extend_from_slice(&encoded);
    }
    full.push(b'\n');
    for tool in tools {
        full.extend_from_slice(b"T:");
        if let Ok(encoded) = serde_json::to_vec(tool) {
            full.extend_from_slice(&encoded);
        }
        full.push(b'\n');
    }

    let mut msg_bytes = Vec::with_capacity(messages.len() * 64);
    for message in messages {
        msg_bytes.extend_from_slice(b"M:");
        if let Ok(encoded) = serde_json::to_vec(message) {
            msg_bytes.extend_from_slice(&encoded);
        }
        msg_bytes.push(b'\n');
    }
    full.extend_from_slice(&msg_bytes);
    (full, msg_bytes)
}

pub(crate) fn longest_common_prefix_len(a: &[u8], b: &[u8]) -> usize {
    a.iter().zip(b.iter()).take_while(|(x, y)| x == y).count()
}

pub(crate) fn extract_s3_sources(messages: &[Message]) -> Vec<String> {
    let mut set = BTreeSet::new();
    for msg in messages {
        if let Some(prov) = &msg.provenance {
            let source = prov.source.trim();
            if !source.is_empty() {
                set.insert(source.to_string());
            }
        }
    }
    set.into_iter().collect()
}

/// Compute provider cache hit ratio strictly from real provider [`Usage`]:
/// `cache_read_input_tokens / (input_tokens + cache_read_input_tokens + cache_creation_input_tokens)`.
/// Returns `None` when the provider did not report cache token fields or when
/// total prompt tokens are zero.
pub(crate) fn compute_provider_cache_hit_ratio(usage: &Usage) -> Option<f64> {
    if usage.cache_read_input_tokens.is_none() && usage.cache_creation_input_tokens.is_none() {
        return None;
    }
    let total = usage.prompt_tokens();
    if total == 0 {
        return None;
    }
    let read = usage.cache_read_input_tokens.unwrap_or(0);
    Some((read as f64 / total as f64).clamp(0.0, 1.0))
}

/// Apply post-response provider [`Usage`] telemetry onto `report` without
/// conflating it with pre-send `prefix_lcp_ratio`.
pub(crate) fn enrich_report_with_usage(report: &mut ContextReport, usage: &Usage) {
    report.input_tokens = Some(usage.input_tokens);
    report.cache_read_tokens = usage.cache_read_input_tokens;
    report.cache_write_tokens = usage.cache_creation_input_tokens;
    report.cache_hit_ratio = compute_provider_cache_hit_ratio(usage);
}

pub(crate) fn commit_staged_into_ledger(
    ledger: &mut ProjectionLedger,
    input: LedgerCommitInput<'_>,
) -> ContextReport {
    let LedgerCommitInput {
        staged,
        rendered_system,
        tools,
        messages,
        ephemeral_tail,
        input_limit,
        soft_limit,
        hook_summary,
        middleware_report,
        telemetry,
        loop_counters,
    } = input;

    let prev_prefix_bytes = ledger.last_stable_prefix_bytes.clone();
    let prev_messages_bytes = ledger.last_messages_prefix_bytes.clone();
    let prev_omitted_media_count = ledger.last_omitted_media_count;
    let prev_stable_estimated_tokens = ledger.last_stable_estimated_tokens;
    let prev_stable_prefix_len = ledger.last_stable_prefix_len;
    let prev_initialized = ledger.initialized;
    let prev_system_digest = ledger.system_digest.clone();
    let prev_exposed_tool_defs = ledger.exposed_tool_defs.clone();
    let prev_model = ledger.last_model.clone();
    let tokens_before_mc_est = staged.tokens_before_mc_est;
    let compacted_batches = staged.compacted_batches;
    let staged_invalidated_tokens_est = staged.invalidated_prefix_tokens_est;
    let current_model = staged
        .model
        .as_deref()
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .map(str::to_string);

    let final_sys_digest = sha256_hex(rendered_system.as_bytes());
    let final_tool_defs = tool_definitions_with_digests(tools);
    let final_tools_digest = tool_schema_digest(tools);

    let mut next_ledger = staged.candidate_ledger;
    let mut epoch_switch_reason = staged.epoch_switch_reason;
    let mut tool_activation_extended = staged.tool_activation_extended;

    // Re-verify S0 against the committed ledger in case a post-projector hook
    // (`before_provider_request`) or request-mutating middleware modified
    // `request.system` or `request.tools`. Preserve `next_ledger.frozen_overrides`
    // because `project()` already applied them to `messages` for this request;
    // wiping them here would revert compacted tool results on the next
    // unchanged turn and trigger a false `PrefixDiverged`.
    if prev_initialized && epoch_switch_reason.is_none() {
        if final_sys_digest != prev_system_digest {
            next_ledger.epoch_id = next_ledger.epoch_id.saturating_add(1);
            next_ledger.epoch_reason = EpochSwitchReason::SystemPromptChanged;
            next_ledger.epoch_anchor = AnchorState::Cleared;
            epoch_switch_reason = Some(EpochSwitchReason::SystemPromptChanged);
            tool_activation_extended = false;
        } else if final_tool_defs != prev_exposed_tool_defs {
            let prev_len = prev_exposed_tool_defs.len();
            if final_tool_defs.len() > prev_len
                && final_tool_defs[..prev_len] == prev_exposed_tool_defs[..]
            {
                tool_activation_extended = true;
            } else {
                next_ledger.epoch_id = next_ledger.epoch_id.saturating_add(1);
                next_ledger.epoch_reason = EpochSwitchReason::ToolSchemaChanged;
                next_ledger.epoch_anchor = AnchorState::Cleared;
                epoch_switch_reason = Some(EpochSwitchReason::ToolSchemaChanged);
                tool_activation_extended = false;
            }
        }
    }
    next_ledger.system_digest = final_sys_digest.clone();
    next_ledger.tool_schema_digest = final_tools_digest.clone();
    next_ledger.exposed_tool_defs = final_tool_defs;

    let (current_prefix_bytes, current_messages_bytes) =
        encode_stable_prefix_parts(rendered_system, tools, messages);
    let stable_prefix_hash = sha256_hex(&current_prefix_bytes);
    let lcp_bytes = longest_common_prefix_len(&prev_prefix_bytes, &current_prefix_bytes);
    let msg_lcp_bytes = longest_common_prefix_len(&prev_messages_bytes, &current_messages_bytes);
    let prefix_lcp_ratio = (!prev_prefix_bytes.is_empty() && !current_prefix_bytes.is_empty())
        .then(|| (lcp_bytes as f64 / current_prefix_bytes.len() as f64).clamp(0.0, 1.0));
    let cold_start_or_ttl = prev_prefix_bytes.is_empty() || staged.ttl_triggered;

    // Always inspect S1+S2 message prefix continuity even when
    // `tool_activation_extended` is true so tool tail-append never masks an
    // S1+S2 divergence, and detect both image omission (0 -> 1) and image
    // restoration (1 -> 0) under `max_images` changes.
    let first_unexpected_divergence = if epoch_switch_reason.is_some() {
        None
    } else if !prev_messages_bytes.is_empty() && msg_lcp_bytes < prev_messages_bytes.len() {
        if staged.omitted_media_count != prev_omitted_media_count {
            // Request-only media cap omitted or restored an image in previously
            // sent history: promote to an explicit Microcompact epoch while
            // preserving `frozen_overrides` already applied to `messages` so
            // the next turn does not revert compacted tool results.
            next_ledger.epoch_id = next_ledger.epoch_id.saturating_add(1);
            next_ledger.epoch_reason = EpochSwitchReason::Microcompact;
            next_ledger.epoch_anchor = AnchorState::Cleared;
            epoch_switch_reason = Some(EpochSwitchReason::Microcompact);
            None
        } else {
            // Unexpected mutation to previously sent S1+S2 prefix bytes (for
            // example by `transform_context`, `before_provider_request`, or
            // request-mutating middleware, or alongside tool tail-append).
            next_ledger.epoch_id = next_ledger.epoch_id.saturating_add(1);
            next_ledger.epoch_reason = EpochSwitchReason::PrefixDiverged;
            next_ledger.epoch_anchor = AnchorState::Cleared;
            epoch_switch_reason = Some(EpochSwitchReason::PrefixDiverged);
            Some(lcp_bytes)
        }
    } else if !tool_activation_extended && lcp_bytes < prev_prefix_bytes.len() {
        next_ledger.epoch_id = next_ledger.epoch_id.saturating_add(1);
        next_ledger.epoch_reason = EpochSwitchReason::PrefixDiverged;
        next_ledger.epoch_anchor = AnchorState::Cleared;
        epoch_switch_reason = Some(EpochSwitchReason::PrefixDiverged);
        Some(lcp_bytes)
    } else {
        None
    };

    if epoch_switch_reason.is_some() && epoch_switch_reason != Some(EpochSwitchReason::Initial) {
        next_ledger.epoch_anchor = AnchorState::Cleared;
    }

    let current_prefix_len = current_prefix_bytes.len();
    next_ledger.last_stable_prefix_bytes = current_prefix_bytes;
    next_ledger.last_messages_prefix_bytes = current_messages_bytes;
    next_ledger.last_committed_message_count = messages.len();
    next_ledger.last_omitted_media_count = staged.omitted_media_count;
    next_ledger.last_request_at = Some(staged.now);
    next_ledger.last_model = current_model.or(prev_model);
    next_ledger.initialized = true;
    *ledger = next_ledger;

    let s0_estimated_tokens = estimate_s0_rendered_tokens(
        (!rendered_system.is_empty()).then_some(rendered_system),
        tools,
    );
    let (s1_estimated_tokens, s2_estimated_tokens) = estimate_s1_s2_tokens(messages);
    let s3_estimated_tokens = estimate_messages_tokens(ephemeral_tail);
    let total_estimated_tokens = s0_estimated_tokens
        .saturating_add(s1_estimated_tokens)
        .saturating_add(s2_estimated_tokens)
        .saturating_add(s3_estimated_tokens);
    ledger.last_stable_estimated_tokens = s0_estimated_tokens
        .saturating_add(s1_estimated_tokens)
        .saturating_add(s2_estimated_tokens);
    ledger.last_stable_prefix_len = current_prefix_len;

    let epoch_switch = epoch_switch_reason
        .filter(|reason| *reason != EpochSwitchReason::Initial)
        .map(|reason| {
            let tokens_after_est = s0_estimated_tokens
                .saturating_add(s1_estimated_tokens)
                .saturating_add(s2_estimated_tokens);
            let tokens_before_est = tokens_before_mc_est
                .max(prev_stable_estimated_tokens)
                .max(tokens_after_est);
            let saved_tokens_est = tokens_before_est.saturating_sub(tokens_after_est);
            let omitted_media_delta =
                staged.omitted_media_count as i64 - prev_omitted_media_count as i64;
            let invalidated_prefix_tokens_est = if staged_invalidated_tokens_est > 0 {
                staged_invalidated_tokens_est
            } else if matches!(
                reason,
                EpochSwitchReason::SystemPromptChanged
                    | EpochSwitchReason::ToolSchemaChanged
                    | EpochSwitchReason::SecurityRevocation
                    | EpochSwitchReason::PrefixDiverged
            ) && !prev_prefix_bytes.is_empty()
            {
                prev_prefix_bytes.len().saturating_sub(lcp_bytes) / 4
            } else if reason == EpochSwitchReason::Microcompact
                && staged.omitted_media_count != prev_omitted_media_count
                && !prev_messages_bytes.is_empty()
            {
                prev_messages_bytes.len().saturating_sub(msg_lcp_bytes) / 4
            } else if matches!(
                reason,
                EpochSwitchReason::DurableCompaction
                    | EpochSwitchReason::BranchSwitch
                    | EpochSwitchReason::ExplicitReset
            ) {
                let baseline = if prev_prefix_bytes.is_empty() {
                    prev_stable_prefix_len
                } else {
                    prev_prefix_bytes.len().saturating_sub(lcp_bytes)
                };
                baseline / 4
            } else {
                0
            };
            ContextEpochSwitchEvent {
                epoch_id: ledger.epoch_id,
                reason,
                tokens_before_est,
                tokens_after_est,
                saved_tokens_est,
                compacted_batches,
                omitted_media_delta,
                invalidated_prefix_tokens_est,
            }
        });

    let (s3_trimmed_count, s3_dropped_count) = match &staged.s3_stats {
        Some(stats) => (stats.trimmed_count, stats.dropped_count),
        None => (0, 0),
    };
    let s3_sources = if ephemeral_tail.is_empty() {
        staged
            .s3_stats
            .map(|stats| stats.sources)
            .unwrap_or_default()
    } else {
        extract_s3_sources(ephemeral_tail)
    };

    ContextReport {
        context_epoch: ledger.epoch_id,
        epoch_switch_reason,
        epoch_switch,
        s0_estimated_tokens,
        s1_estimated_tokens,
        s2_estimated_tokens,
        s3_estimated_tokens,
        total_estimated_tokens,
        input_limit,
        soft_limit,
        s3_sources,
        s3_trimmed_count,
        s3_dropped_count,
        system_digest: final_sys_digest,
        tool_schema_digest: final_tools_digest,
        stable_prefix_hash,
        lcp_bytes,
        prefix_lcp_ratio,
        first_unexpected_divergence,
        tool_activation_extended,
        microcompacted_count: staged.microcompacted_count,
        omitted_media_count: staged.omitted_media_count,
        input_tokens: None,
        cache_read_tokens: None,
        cache_write_tokens: None,
        cache_hit_ratio: None,
        missed_cache_tokens: None,
        prev_prompt_tokens: None,
        session_cache_read_tokens: None,
        session_prompt_tokens: None,
        session_missed_cache_tokens: None,
        cache_miss: None,
        cold_start_or_ttl,
        hook_summary,
        middleware_report,
        error_evidence_count: count_error_evidence_s3(ephemeral_tail),
        last_error_kind: telemetry.last_error_kind,
        retry_count: telemetry.retry_count,
        loop_nudge_count: loop_counters.0,
        loop_escalation_count: loop_counters.1,
        synthetic_tool_result_count: count_synthetic_tool_results(messages),
        compaction_failure_count: telemetry.compaction_failure_count,
        compaction_thrash_count: telemetry.compaction_thrash_count,
    }
}

impl RuntimeRequestProjector {
    pub(crate) fn build_terminal_failure_report(
        &self,
        pending: Option<&PendingCallContext>,
    ) -> ContextReport {
        if let Some(pending) = pending {
            let s0_estimated_tokens = estimate_s0_rendered_tokens(
                (!pending.rendered_system.is_empty()).then_some(pending.rendered_system.as_str()),
                &pending.tools,
            );
            let (s1_estimated_tokens, s2_estimated_tokens) =
                estimate_s1_s2_tokens(&pending.messages);
            let s3_estimated_tokens = estimate_messages_tokens(&pending.ephemeral_tail);
            let total_estimated_tokens = s0_estimated_tokens
                .saturating_add(s1_estimated_tokens)
                .saturating_add(s2_estimated_tokens)
                .saturating_add(s3_estimated_tokens);
            let (s3_trimmed_count, s3_dropped_count) = match &pending.staged.s3_stats {
                Some(stats) => (stats.trimmed_count, stats.dropped_count),
                None => (0, 0),
            };
            let s3_sources = if pending.ephemeral_tail.is_empty() {
                pending
                    .staged
                    .s3_stats
                    .as_ref()
                    .map(|stats| stats.sources.clone())
                    .unwrap_or_default()
            } else {
                extract_s3_sources(&pending.ephemeral_tail)
            };
            let (prefix_bytes, _) = encode_stable_prefix_parts(
                &pending.rendered_system,
                &pending.tools,
                &pending.messages,
            );
            let mut report = ContextReport {
                s0_estimated_tokens,
                s1_estimated_tokens,
                s2_estimated_tokens,
                s3_estimated_tokens,
                total_estimated_tokens,
                s3_sources,
                s3_trimmed_count,
                s3_dropped_count,
                system_digest: sha256_hex(pending.rendered_system.as_bytes()),
                tool_schema_digest: tool_schema_digest(&pending.tools),
                stable_prefix_hash: sha256_hex(&prefix_bytes),
                microcompacted_count: pending.staged.microcompacted_count,
                omitted_media_count: pending.staged.omitted_media_count,
                ..self.empty_report()
            };
            self.apply_telemetry_to_report(
                &mut report,
                Some(&pending.ephemeral_tail),
                Some(&pending.messages),
            );
            return report;
        }
        let mut report = self.last_report().unwrap_or_else(|| self.empty_report());
        self.apply_telemetry_to_report(&mut report, None, None);
        report
    }

    pub(crate) fn empty_report(&self) -> ContextReport {
        ContextReport {
            context_epoch: self.context_epoch(),
            epoch_switch_reason: None,
            epoch_switch: None,
            s0_estimated_tokens: 0,
            s1_estimated_tokens: 0,
            s2_estimated_tokens: 0,
            s3_estimated_tokens: 0,
            total_estimated_tokens: 0,
            input_limit: self.input_limit_tokens(),
            soft_limit: self.soft_limit_tokens(),
            s3_sources: Vec::new(),
            s3_trimmed_count: 0,
            s3_dropped_count: 0,
            system_digest: String::new(),
            tool_schema_digest: String::new(),
            stable_prefix_hash: String::new(),
            lcp_bytes: 0,
            prefix_lcp_ratio: None,
            first_unexpected_divergence: None,
            tool_activation_extended: false,
            microcompacted_count: 0,
            omitted_media_count: 0,
            input_tokens: None,
            cache_read_tokens: None,
            cache_write_tokens: None,
            cache_hit_ratio: None,
            missed_cache_tokens: None,
            prev_prompt_tokens: None,
            session_cache_read_tokens: None,
            session_prompt_tokens: None,
            session_missed_cache_tokens: None,
            cache_miss: None,
            cold_start_or_ttl: false,
            hook_summary: self.current_hook_summary(),
            middleware_report: self.current_middleware_report(),
            error_evidence_count: 0,
            last_error_kind: None,
            retry_count: 0,
            loop_nudge_count: 0,
            loop_escalation_count: 0,
            synthetic_tool_result_count: 0,
            compaction_failure_count: 0,
            compaction_thrash_count: 0,
        }
    }
}
