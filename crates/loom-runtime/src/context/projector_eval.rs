//! Request projection evaluation (`impl RequestProjector for RuntimeRequestProjector`).

use std::collections::HashSet;
use std::sync::atomic::Ordering;

use loom_compaction::estimate_messages_tokens;
use loom_core::{LoomError, Message, ProjectionInput, RequestProjector};
use loom_session::{limit_context_media_with_hysteresis, microcompact_tool_batches_with_positions};

use super::epoch::{
    EpochSwitchReason, system_prompt_digest, tool_definitions_with_digests, tool_schema_digest,
};
use super::ledger::ProjectionLedger;
use super::pressure::{AnchorState, effective_pressure, estimate_s0_tokens};
use super::projector::RuntimeRequestProjector;
use super::projector_commit::StagedProjection;
use super::projector_ledger::{LedgerCommitInput, commit_staged_into_ledger};
use super::projector_overrides::{
    align_message_entry_ids, apply_frozen_overrides, capture_microcompact_overrides,
};
use super::projector_policy::{
    MicrocompactEvalInput, allow_microcompact_outcome, estimate_invalidated_cached_tokens,
    evaluate_microcompact_precheck,
};
use super::provenance::record_newly_formatted_s2_digests;
use super::report::count_compacted_batches;

struct MicrocompactStepInput<'a> {
    original_messages: &'a [Message],
    entry_ids: &'a [Option<String>],
    s0_estimated_tokens: usize,
    current_s3_tokens: usize,
    soft_limit: Option<usize>,
    input_limit: Option<usize>,
    ttl_triggered: bool,
}

struct MicrocompactStepOutcome {
    projected: Vec<Message>,
    microcompacted_count: usize,
    compacted_batches: usize,
    invalidated_prefix_tokens_est: usize,
}

impl RuntimeRequestProjector {
    fn evaluate_microcompact_step(
        &self,
        candidate_ledger: &mut ProjectionLedger,
        epoch_switch_reason: &mut Option<EpochSwitchReason>,
        step: &MicrocompactStepInput<'_>,
        is_compactable: impl Fn(&str) -> bool,
        entry_id_for_result: impl Fn(usize, &str, &str) -> Option<String>,
    ) -> MicrocompactStepOutcome {
        let on_epoch_switch = epoch_switch_reason.is_some();
        let mut current = step.original_messages.to_vec();
        let mut microcompacted_count = if on_epoch_switch {
            0
        } else {
            apply_frozen_overrides(
                &mut current,
                &candidate_ledger.frozen_overrides,
                step.entry_ids,
            )
        };
        let local_tokens = step
            .s0_estimated_tokens
            .saturating_add(estimate_messages_tokens(&current))
            .saturating_add(step.current_s3_tokens);
        let pressure = effective_pressure(
            local_tokens,
            candidate_ledger
                .epoch_anchor
                .active_for_epoch(candidate_ledger.epoch_id),
            step.s0_estimated_tokens,
            &current,
            step.current_s3_tokens,
        );
        let explicit_microcompact =
            on_epoch_switch && *epoch_switch_reason == Some(EpochSwitchReason::Microcompact);
        let eval_input = MicrocompactEvalInput {
            config: &self.microcompact_config,
            ledger: candidate_ledger,
            messages: &current,
            pressure,
            soft_limit: step.soft_limit,
            input_limit: step.input_limit,
            explicit_microcompact,
            ttl_triggered: step.ttl_triggered,
            cache_already_invalidated: on_epoch_switch,
        };
        let precheck = evaluate_microcompact_precheck(&eval_input);
        let clear_cooldown = precheck.clear_cooldown;
        let allowed_outcome = if precheck.should_attempt {
            let outcome = microcompact_tool_batches_with_positions(
                &current,
                &self.microcompact_config,
                is_compactable,
                entry_id_for_result,
            );
            allow_microcompact_outcome(&eval_input, precheck, &outcome).then_some(outcome)
        } else {
            None
        };
        if clear_cooldown {
            candidate_ledger.microcompact_cooldown_active = false;
        }
        let mut compacted_batches = 0usize;
        let mut invalidated_prefix_tokens_est = 0usize;
        if let Some(outcome) = allowed_outcome {
            compacted_batches = count_compacted_batches(&current, &outcome.messages);
            invalidated_prefix_tokens_est = estimate_invalidated_cached_tokens(
                &current,
                candidate_ledger.last_committed_message_count,
                outcome.earliest_compacted_msg_idx,
            );
            let overrides = capture_microcompact_overrides(
                step.original_messages,
                &outcome.messages,
                step.entry_ids,
            );
            microcompacted_count = overrides.len();
            if !on_epoch_switch {
                candidate_ledger.epoch_id = candidate_ledger.epoch_id.saturating_add(1);
                candidate_ledger.epoch_reason = EpochSwitchReason::Microcompact;
                *epoch_switch_reason = Some(EpochSwitchReason::Microcompact);
            }
            candidate_ledger.frozen_overrides = overrides;
            candidate_ledger.epoch_anchor = AnchorState::Cleared;
            if precheck.is_pressure_trigger || step.ttl_triggered {
                candidate_ledger.last_microcompact_batch_count = Some(outcome.batch_count);
                candidate_ledger.microcompact_cooldown_active = true;
            }
            current = outcome.messages;
        } else if on_epoch_switch {
            candidate_ledger.frozen_overrides.clear();
        }
        MicrocompactStepOutcome {
            projected: current,
            microcompacted_count,
            compacted_batches,
            invalidated_prefix_tokens_est,
        }
    }
}

impl RequestProjector for RuntimeRequestProjector {
    fn project(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        input: &ProjectionInput<'_>,
    ) -> Result<Vec<Message>, LoomError> {
        let now = (self.clock)();
        let anchors = self.inspect_session_anchors();
        let entry_ids = align_message_entry_ids(input.messages, &anchors.effective_entries);
        let sys_digest = system_prompt_digest(input.system_prompt);
        let tool_defs = tool_definitions_with_digests(input.tools);
        let tools_digest = tool_schema_digest(input.tools);
        let max_images = self.max_context_images.load(Ordering::SeqCst);
        let media_slack = self.media_hysteresis_slack.load(Ordering::SeqCst);
        let s0_estimated_tokens = estimate_s0_tokens(input.system_prompt, input.tools);
        let compactability_configured = self.tool_compactability_configured.load(Ordering::SeqCst);
        let compactability_map = self
            .tool_compactability
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let is_compactable = |tool_name: &str| -> bool {
            if compactability_configured && let Some(&allowed) = compactability_map.get(tool_name) {
                return allowed;
            }
            if let Some(spec) = input.tool_specs.iter().find(|spec| spec.name == tool_name) {
                return spec.is_result_compactable();
            }
            false
        };
        let current_catalog_gen = self.current_catalog_generation();
        let current_revocation_gen = self.current_revocation_generation();
        let input_limit = self.input_limit_tokens();
        let soft_limit = self.soft_limit_tokens();
        let idle_ttl = *self
            .idle_cache_ttl
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let entry_id_for_result = |msg_idx: usize, _block_path: &str, _call_id: &str| {
            entry_ids.get(msg_idx).and_then(|id| id.clone())
        };

        // Stage all ledger mutations on a clone so aborted post-projector hooks
        // (`Err`/`Deny`/`Ask`) or proactive compactions never pollute the
        // committed prefix baseline.
        let mut candidate_ledger = self
            .ledger
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let prev_last_request_at = candidate_ledger.last_request_at;
        let ttl_triggered = match (idle_ttl, prev_last_request_at) {
            (Some(ttl), Some(last)) => now.saturating_duration_since(last) >= ttl,
            _ => false,
        };

        let staged_commit = self.staged_commit.load(Ordering::SeqCst);
        let mut epoch_switch_reason: Option<EpochSwitchReason> = None;
        let mut tool_activation_extended = false;

        if !candidate_ledger.initialized {
            let reason = candidate_ledger.pending_switch_reason.take().unwrap_or(
                if input.compaction_attempt > 0 {
                    EpochSwitchReason::DurableCompaction
                } else {
                    EpochSwitchReason::Initial
                },
            );
            if candidate_ledger.epoch_id == 0 {
                candidate_ledger.epoch_id = 1;
            }
            candidate_ledger.epoch_reason = reason;
            candidate_ledger.system_digest = sys_digest.clone();
            candidate_ledger.tool_schema_digest = tools_digest.clone();
            candidate_ledger.exposed_tool_defs = tool_defs;
            candidate_ledger.s1_compaction_entry_id = anchors.latest_compaction_id;
            candidate_ledger.last_leaf_id = anchors.leaf_id;
            candidate_ledger.catalog_generation = current_catalog_gen;
            candidate_ledger.revocation_generation = current_revocation_gen;
            candidate_ledger.frozen_overrides.clear();
            candidate_ledger.last_omitted_media_count = 0;
            if reason == EpochSwitchReason::DurableCompaction {
                candidate_ledger.epoch_anchor = AnchorState::Cleared;
            }
            candidate_ledger.initialized = true;
            epoch_switch_reason = Some(reason);
        } else {
            let branch_switched = candidate_ledger
                .invalidate_if_leaf_diverged(anchors.leaf_id.as_ref(), &anchors.path_ids);
            if branch_switched {
                epoch_switch_reason = Some(EpochSwitchReason::BranchSwitch);
            }

            let compacted = input.compaction_attempt > 0
                || anchors.latest_compaction_id != candidate_ledger.s1_compaction_entry_id;
            if compacted && epoch_switch_reason.is_none() {
                candidate_ledger.bump_epoch(EpochSwitchReason::DurableCompaction);
                epoch_switch_reason = Some(EpochSwitchReason::DurableCompaction);
            }

            // In staged-commit mode, defer S0 (system prompt + tool schema)
            // comparison to `commit_staged_into_ledger` so deterministic
            // `before_provider_request` hooks appending fixed system footers or
            // stable tools compare post-hook against post-hook without thrashing.
            if !staged_commit
                && epoch_switch_reason.is_none()
                && sys_digest != candidate_ledger.system_digest
            {
                candidate_ledger.bump_epoch(EpochSwitchReason::SystemPromptChanged);
                epoch_switch_reason = Some(EpochSwitchReason::SystemPromptChanged);
            }

            if epoch_switch_reason.is_none()
                && let Some(reason) = candidate_ledger
                    .evaluate_catalog_and_revocation(current_catalog_gen, current_revocation_gen)
            {
                epoch_switch_reason = Some(reason);
            }

            if epoch_switch_reason.is_some() {
                candidate_ledger.system_digest = sys_digest.clone();
                candidate_ledger.tool_schema_digest = tools_digest.clone();
                candidate_ledger.exposed_tool_defs = tool_defs;
                candidate_ledger.s1_compaction_entry_id = anchors.latest_compaction_id;
                candidate_ledger.last_leaf_id = anchors.leaf_id;
                candidate_ledger.catalog_generation = current_catalog_gen;
                candidate_ledger.revocation_generation = current_revocation_gen;
            } else {
                if !staged_commit {
                    let s0 = candidate_ledger.evaluate_s0(
                        sys_digest.clone(),
                        tools_digest.clone(),
                        tool_defs,
                    );
                    if s0.epoch_bumped {
                        epoch_switch_reason = s0.reason;
                    }
                    tool_activation_extended = s0.tool_activation_extended;
                }
                candidate_ledger.s1_compaction_entry_id = anchors.latest_compaction_id;
                candidate_ledger.last_leaf_id = anchors.leaf_id;
                candidate_ledger.catalog_generation = current_catalog_gen;
                candidate_ledger.revocation_generation = current_revocation_gen;
            }
        }

        let current_s3_tokens = if epoch_switch_reason.is_some() {
            0
        } else {
            self.last_report
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
                .map_or(0, |report| report.s3_estimated_tokens)
        };
        let tokens_before_mc_est =
            s0_estimated_tokens.saturating_add(estimate_messages_tokens(input.messages));
        let mc = self.evaluate_microcompact_step(
            &mut candidate_ledger,
            &mut epoch_switch_reason,
            &MicrocompactStepInput {
                original_messages: input.messages,
                entry_ids: &entry_ids,
                s0_estimated_tokens,
                current_s3_tokens,
                soft_limit,
                input_limit,
                ttl_triggered,
            },
            is_compactable,
            entry_id_for_result,
        );
        let mut projected = mc.projected;

        // Media capping runs on every attempt with batch hysteresis so single
        // images past `max_context_images` do not bust the cached prefix every
        // turn; piggybacks on already-triggered `Microcompact` epochs.
        let max_images_increased = candidate_ledger
            .last_max_context_images
            .is_some_and(|prev| max_images > prev);
        let prev_omitted = if max_images_increased {
            0
        } else {
            candidate_ledger.last_omitted_media_count
        };
        let force_evict_to_target =
            matches!(epoch_switch_reason, Some(EpochSwitchReason::Microcompact));
        let omitted_media_count = limit_context_media_with_hysteresis(
            &mut projected,
            max_images,
            media_slack,
            prev_omitted,
            force_evict_to_target,
        );
        candidate_ledger.last_max_context_images = Some(max_images);

        // Apply the session ProvenanceFormatter to explicitly untrusted S2
        // messages before prefix hashing so stability and S2 token estimates
        // reflect the actual formatted bytes.
        let mut formatted_s2_digests = HashSet::new();
        if let Some(formatter) = self.provenance_formatter.get() {
            for message in &mut projected {
                let before = message.clone();
                formatter.format_s2_message(message);
                if *message != before {
                    record_newly_formatted_s2_digests(&before, message, &mut formatted_s2_digests);
                }
            }
        }
        *self
            .last_formatted_s2_digests
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = formatted_s2_digests;

        let staged = StagedProjection {
            candidate_ledger,
            epoch_switch_reason,
            tool_activation_extended,
            microcompacted_count: mc.microcompacted_count,
            omitted_media_count,
            now,
            ttl_triggered,
            prev_last_request_at,
            tokens_before_mc_est,
            compacted_batches: mc.compacted_batches,
            invalidated_prefix_tokens_est: mc.invalidated_prefix_tokens_est,
            model: None,
            s3_stats: None,
        };

        if self.staged_commit.load(Ordering::SeqCst) {
            // A fresh projection always supersedes any prior uncommitted call
            // context (including standalone `Agent` runs reusing a call id).
            self.pending_call
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
            *self
                .staged_projection
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some(staged);
        } else {
            let rendered_system = input.system_prompt.render();
            let input_limit = self.input_limit_tokens();
            let hook_summary = self.current_hook_summary();
            let middleware_report = self.current_middleware_report();
            let telemetry = self.current_telemetry_snapshot();
            let loop_counters = self.current_loop_counters();
            let report = {
                let mut ledger = self.ledger.lock().unwrap_or_else(|e| e.into_inner());
                commit_staged_into_ledger(
                    &mut ledger,
                    LedgerCommitInput {
                        staged,
                        rendered_system: &rendered_system,
                        tools: input.tools,
                        messages: &projected,
                        ephemeral_tail: &[],
                        input_limit,
                        soft_limit,
                        hook_summary,
                        middleware_report,
                        telemetry,
                        loop_counters,
                    },
                )
            };
            self.finalize_and_notify(&report);
        }

        Ok(projected)
    }
}
