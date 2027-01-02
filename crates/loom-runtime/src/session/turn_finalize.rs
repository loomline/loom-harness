//! Post-loop turn reconciliation, prompt-snapshot persistence, and user
//! `MessageEnd` commit helpers for [`RuntimeSession`].

use std::collections::HashSet;

use loom_core::{
    AgentEndReason, AgentEventEnvelope, ContentBlock, ExecutionRef, FailureRecord, LoomError,
    Message, PendingBoundaryEntry,
};
#[cfg(feature = "extensions")]
use loom_ext::abi::LifecycleEvent;
use loom_session::{DurabilityLevel, EntryKind, SessionStore, WriterLease, record_prompt_snapshot};

use super::RuntimeSession;
use super::build::{select_provider, tool_names_from_definitions};
use super::selection;
use super::steer::SteerRouter;
use super::transition::SessionTransition;
use super::turn_helpers::{
    UserMessagePhase, convert_boundary_entries, end_status_for_reason, error_source_name,
};
use super::turn_reconcile::{
    FailedTurnReconcile, failure_record_for_error, is_tool_gate_abort, reconcile_failed_turn,
    suspended_tool_call_ids, synthetic_end_result,
};

pub(super) struct UserMessageCommit<'a, F: FnMut(&AgentEventEnvelope) + ?Sized> {
    pub(super) store: &'a dyn SessionStore,
    pub(super) raw_store: &'a dyn SessionStore,
    pub(super) session_id: &'a str,
    pub(super) lease: Option<&'a WriterLease>,
    pub(super) branch_id: &'a str,
    pub(super) inv_started_entry: &'a EntryKind,
    pub(super) invocation_started_committed: &'a mut bool,
    pub(super) deferred_user_start: &'a mut Option<AgentEventEnvelope>,
    pub(super) user_phase: &'a mut UserMessagePhase,
    pub(super) steer_router: &'a SteerRouter,
    #[cfg(feature = "extensions")]
    pub(super) controller:
        Option<&'a std::sync::Arc<crate::extensions::RuntimeExtensionController>>,
    pub(super) background_input_hook:
        Option<&'a std::sync::Arc<dyn super::seams::BackgroundInputHook>>,
    pub(super) session_io_ms: &'a mut u64,
    pub(super) on_event: &'a mut F,
}

#[inline]
pub(super) fn timed_session_io<T>(session_io_ms: &mut u64, f: impl FnOnce() -> T) -> T {
    let started = std::time::Instant::now();
    let out = f();
    *session_io_ms = session_io_ms.saturating_add(loom_core::timing::elapsed_ms(started));
    out
}

#[inline]
pub(super) fn emit_session_io_timing(session_id: &str, invocation_id: &str, session_io_ms: u64) {
    tracing::debug!(
        target: loom_core::TIMING_TARGET,
        session_id,
        invocation_id,
        session_io_ms,
        "session persistence critical-path timing"
    );
}

/// Persist a `Role::User` `MessageEnd` according to the current
/// [`UserMessagePhase`]: turn 1 echoes the post-`transform_input` initial
/// prompt, turn > 1 pre-assistant messages are delivered steers, and
/// post-assistant / post-`TurnEnd` messages are hook injections.
pub(super) fn persist_user_message_end<F: FnMut(&AgentEventEnvelope) + ?Sized>(
    message: &Message,
    ctx: UserMessageCommit<'_, F>,
) -> Result<(), LoomError> {
    match *ctx.user_phase {
        UserMessagePhase::InitialPrompt => {
            *ctx.user_phase = UserMessagePhase::HookInjected;
            commit_prompt_or_hook_user_message(message, ctx)?;
        }
        UserMessagePhase::Steer => {
            if let Some(delivered) = ctx.steer_router.consume_delivered_entry(message) {
                #[cfg(feature = "extensions")]
                if delivered.origin == super::steer::SteerOrigin::Extension
                    && let Some(controller) = ctx.controller
                {
                    let raw_message = delivered.input.to_user_message();
                    if !controller
                        .admitter
                        .consume_steered_message(ctx.session_id, message)
                    {
                        controller
                            .admitter
                            .consume_steered_message(ctx.session_id, &raw_message);
                    }
                }
                if delivered.origin == super::steer::SteerOrigin::User {
                    if let Some(hook) = ctx.background_input_hook {
                        hook.on_steered(message);
                    }
                    if !loom_session::is_subagent_notification_message(message) {
                        timed_session_io(ctx.session_io_ms, || {
                            ctx.store.append(
                                ctx.session_id,
                                EntryKind::Message {
                                    message: message.clone(),
                                },
                            )
                        })?;
                    }
                }
            }
        }
        UserMessagePhase::HookInjected => {
            commit_prompt_or_hook_user_message(message, ctx)?;
        }
    }
    Ok(())
}

fn commit_prompt_or_hook_user_message<F: FnMut(&AgentEventEnvelope) + ?Sized>(
    message: &Message,
    ctx: UserMessageCommit<'_, F>,
) -> Result<(), LoomError> {
    if !*ctx.invocation_started_committed {
        timed_session_io(ctx.session_io_ms, || {
            ctx.raw_store.commit_batch(
                ctx.session_id,
                ctx.lease,
                ctx.branch_id,
                vec![
                    ctx.inv_started_entry.clone(),
                    EntryKind::Message {
                        message: message.clone(),
                    },
                ],
                None,
                None,
                DurabilityLevel::PowerLoss,
            )
        })?;
        *ctx.invocation_started_committed = true;
        if let Some(start_env) = ctx.deferred_user_start.take() {
            (ctx.on_event)(&start_env);
        }
    } else {
        timed_session_io(ctx.session_io_ms, || {
            ctx.store.append(
                ctx.session_id,
                EntryKind::Message {
                    message: message.clone(),
                },
            )
        })?;
    }
    Ok(())
}

pub(super) struct TurnFinalizeInput {
    pub(super) session_id: String,
    pub(super) lease: Option<WriterLease>,
    pub(super) branch_id: String,
    pub(super) invocation_ref: ExecutionRef,
    pub(super) invocation_started_committed: bool,
    pub(super) turn_tool_results: Vec<ContentBlock>,
    pub(super) pending_calls: Vec<(String, String)>,
    pub(super) result_ids: HashSet<String>,
    pub(super) end_reason: Option<AgentEndReason>,
    pub(super) last_error: Option<LoomError>,
    pub(super) abort_record: Option<FailureRecord>,
    pub(super) compacted_this_turn: bool,
    pub(super) session_io_ms: u64,
}

impl RuntimeSession {
    /// Validate every [`PendingBoundaryEntry`] first, then commit the entire
    /// batch atomically to the active session branch.
    pub fn commit_boundary_entries(
        &self,
        entries: &[PendingBoundaryEntry],
    ) -> Result<(), LoomError> {
        if entries.is_empty() {
            return Ok(());
        }
        let kinds = convert_boundary_entries(entries)?;
        self.commit_entries(kinds, DurabilityLevel::Process)?;
        Ok(())
    }

    pub(super) async fn apply_runtime_model_selection(&mut self) -> Result<(), LoomError> {
        let mut candidate_config = self.config.clone();
        let mut candidate_resolved = self.resolved.clone();
        let api_key_store = self.services.api_key_store();
        let env = |key: &str| {
            if key.is_empty() {
                None
            } else {
                api_key_store.get(key)
            }
        };
        let changed = selection::apply_selection_hooks_async(
            &self.hooks,
            &self.catalog,
            &mut candidate_config,
            &mut candidate_resolved,
            selection::SelectionContext {
                trigger: Some(self.last_trigger()),
                base_url_env_key: self
                    .hook_config
                    .lifecycle
                    .env_keys
                    .as_ref()
                    .map(|keys| keys.base_url.as_str()),
                env: &env,
            },
        )
        .await?;
        if !changed {
            return Ok(());
        }
        if let Some(validator) = &self.hook_config.lifecycle.model_config_validator {
            validator.validate(&candidate_config, &self.catalog, &candidate_resolved)?;
        }
        let _ = candidate_config.validated_context_budget(&candidate_resolved.info)?;
        let target_changed = candidate_resolved.provider != self.resolved.provider
            || candidate_resolved.model != self.resolved.model;
        let candidate_provider = if target_changed && self.provider_override.is_none() {
            Some(select_provider(
                &self.services,
                &candidate_config,
                &candidate_resolved,
                #[cfg(feature = "extensions")]
                self.composite_host.as_ref(),
                #[cfg(feature = "extensions")]
                self.main_scope(),
                &self.hook_config,
            )?)
        } else {
            None
        };
        let previous_config = std::mem::replace(&mut self.config, candidate_config);
        let previous_resolved = std::mem::replace(&mut self.resolved, candidate_resolved);
        let previous_provider = match candidate_provider {
            Some(provider) => Some(std::mem::replace(&mut self.provider, provider)),
            None => None,
        };
        if let Err(error) = self.rebuild_agent() {
            self.config = previous_config;
            self.resolved = previous_resolved;
            if let Some(provider) = previous_provider {
                self.provider = provider;
            }
            return Err(error);
        }
        if target_changed {
            self.apply_transition(SessionTransition::ModelChanged);
        }
        Ok(())
    }

    pub(super) fn finalize_turn_error(&mut self, err: &LoomError, input: &mut TurnFinalizeInput) {
        let failure_error = input.last_error.as_ref().unwrap_or(err);
        let mut failure_record = if is_tool_gate_abort(failure_error)
            && let Some(record) = input.abort_record.take()
        {
            record
        } else {
            failure_record_for_error(failure_error, input.end_reason.as_ref())
        };
        let source_name = error_source_name(
            failure_error,
            failure_record.origin,
            &self.resolved.provider,
        );
        failure_record.source = source_name.map(str::to_string);
        timed_session_io(&mut input.session_io_ms, || {
            reconcile_failed_turn(FailedTurnReconcile {
                store: self.store.as_ref(),
                raw_store: self.raw_store.as_ref(),
                session_id: &input.session_id,
                lease: input.lease.as_ref(),
                branch_id: &input.branch_id,
                invocation_ref: &input.invocation_ref,
                invocation_started_committed: input.invocation_started_committed,
                turn_tool_results: std::mem::take(&mut input.turn_tool_results),
                pending_calls: std::mem::take(&mut input.pending_calls),
                result_ids: &input.result_ids,
                end_reason: input.end_reason.as_ref(),
                failure_record: &failure_record,
            });
        });
        emit_session_io_timing(
            &input.session_id,
            &input.invocation_ref.invocation_id,
            input.session_io_ms,
        );
        self.error_evidence
            .record_failure_with_source(&failure_record, failure_record.source.as_deref());
        // Best-effort persistence so activations completed before a failure are
        // not lost without masking the original turn error.
        let _ = self.sync_toolkit_activation();
        #[cfg(feature = "mcp")]
        if self
            .mcp
            .as_mut()
            .is_some_and(crate::mcp::McpManager::drain_lazy_outcomes)
        {
            let _ = self.rebuild_agent();
        }
        #[cfg(feature = "mcp")]
        self.sync_capability_health();
    }

    pub(super) async fn finalize_turn_success(
        &mut self,
        mut input: TurnFinalizeInput,
    ) -> Result<AgentEndReason, LoomError> {
        let session_id = input.session_id.clone();
        let invocation_id = input.invocation_ref.invocation_id.clone();
        let outcome = self.finalize_turn_success_inner(&mut input).await;
        emit_session_io_timing(&session_id, &invocation_id, input.session_io_ms);
        outcome
    }

    async fn finalize_turn_success_inner(
        &mut self,
        input: &mut TurnFinalizeInput,
    ) -> Result<AgentEndReason, LoomError> {
        // Snapshot the prompt actually sent during this turn before a lazy MCP
        // rebuild resets `prompt_capture` for subsequent turns.
        let captured = self.prompt_capture.snapshot();
        // Persist activations BEFORE `rebuild_agent()` updates
        // `self.activated_groups`/`self.activated_tools` from the toolkit.
        self.sync_toolkit_activation()?;
        #[cfg(feature = "mcp")]
        {
            let lazy_changed = self
                .mcp
                .as_mut()
                .is_some_and(crate::mcp::McpManager::drain_lazy_outcomes);
            if lazy_changed {
                let _ = self.rebuild_agent();
            }
            self.sync_capability_health();
        }

        let store = self.store.as_ref();
        if !input.turn_tool_results.is_empty() {
            let blocks = std::mem::take(&mut input.turn_tool_results);
            timed_session_io(&mut input.session_io_ms, || {
                store.append(
                    &input.session_id,
                    EntryKind::Message {
                        message: Message::tool_results(blocks),
                    },
                )
            })?;
        }
        if !matches!(input.end_reason, Some(AgentEndReason::Suspended)) {
            let suspended_res = timed_session_io(&mut input.session_io_ms, || {
                suspended_tool_call_ids(store, &input.session_id)
            });
            match suspended_res {
                Ok(suspended) => {
                    let synthetic_result = synthetic_end_result(input.end_reason.as_ref());
                    let pending_calls = std::mem::take(&mut input.pending_calls);
                    let synthetic: Vec<ContentBlock> = pending_calls
                        .into_iter()
                        .filter(|(id, _)| !input.result_ids.contains(id) && !suspended.contains(id))
                        .map(|(id, name)| {
                            ContentBlock::from_tool_result(id, Some(name), &synthetic_result)
                        })
                        .collect();
                    if !synthetic.is_empty() {
                        timed_session_io(&mut input.session_io_ms, || {
                            store.append(
                                &input.session_id,
                                EntryKind::Message {
                                    message: Message::tool_results(synthetic),
                                },
                            )
                        })?;
                    }
                }
                Err(err) => {
                    tracing::warn!(
                        session_id = %input.session_id,
                        error = %err,
                        "skipping synthetic tool-result closing because live suspensions could not be read"
                    );
                }
            }
        }

        let final_reason = input
            .end_reason
            .clone()
            .ok_or_else(|| LoomError::session("agent stream ended without agent_end"))?;
        let provider_accepted = captured
            .as_ref()
            .is_some_and(|snapshot| snapshot.tools.is_some());
        let skip_fallback_snapshot = final_reason == AgentEndReason::Cancelled
            && !provider_accepted
            && timed_session_io(&mut input.session_io_ms, || {
                loom_session::latest_prompt_snapshot(&store.load(&input.session_id)?)
            })?
            .is_none();
        #[cfg_attr(not(feature = "extensions"), allow(unused_variables))]
        let prompt = match captured {
            Some(captured) => {
                let tools = captured.tools.unwrap_or_else(|| {
                    tool_names_from_definitions(&self.toolkit.active_definitions())
                });
                if !skip_fallback_snapshot {
                    timed_session_io(&mut input.session_io_ms, || {
                        record_prompt_snapshot(
                            store,
                            &input.session_id,
                            &captured.prompt,
                            &captured.sections,
                            &tools,
                        )
                    })?;
                }
                captured.prompt
            }
            None => {
                let prompt = self.system_prompt.render();
                if !skip_fallback_snapshot {
                    let definitions = self.toolkit.active_definitions();
                    let tools = tool_names_from_definitions(&definitions);
                    timed_session_io(&mut input.session_io_ms, || {
                        record_prompt_snapshot(
                            store,
                            &input.session_id,
                            &prompt,
                            &self.system_prompt.sections,
                            &tools,
                        )
                    })?;
                }
                prompt
            }
        };
        let (invocation_error, invocation_error_source) = if matches!(
            final_reason,
            AgentEndReason::Error | AgentEndReason::Cancelled
        ) {
            let err_opt = input
                .last_error
                .take()
                .or_else(|| (final_reason == AgentEndReason::Cancelled).then(LoomError::cancel));
            match err_opt {
                Some(e) => {
                    let mut record = if is_tool_gate_abort(&e)
                        && let Some(record) = input.abort_record.take()
                    {
                        record
                    } else {
                        failure_record_for_error(&e, Some(&final_reason))
                    };
                    let source = error_source_name(&e, record.origin, &self.resolved.provider)
                        .map(str::to_string);
                    record.source = source.clone();
                    (Some(record), source)
                }
                None => (None, None),
            }
        } else {
            (None, None)
        };
        if input.invocation_started_committed {
            timed_session_io(&mut input.session_io_ms, || {
                self.raw_store.commit_batch(
                    &input.session_id,
                    input.lease.as_ref(),
                    &input.branch_id,
                    vec![EntryKind::InvocationEnded {
                        execution: input.invocation_ref.clone(),
                        status: end_status_for_reason(&final_reason),
                        error: invocation_error.clone(),
                    }],
                    None,
                    None,
                    DurabilityLevel::PowerLoss,
                )
            })?;
        }
        if let Some(ref record) = invocation_error {
            self.error_evidence
                .record_failure_with_source(record, invocation_error_source.as_deref());
        } else if final_reason == AgentEndReason::Completed {
            self.error_evidence.record_successful_turn();
            if !input.compacted_this_turn {
                self.compaction_thrash
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .reset_streaks();
            }
        }
        self.request_projector.sync_session_leaf();
        self.flush_turn_observability();
        #[cfg(feature = "extensions")]
        if let Some(composite) = &self.composite_host {
            let _ = composite
                .dispatch_lifecycle(
                    LifecycleEvent::SystemPromptAssembled { prompt },
                    self.main_scope(),
                )
                .await;
        }

        Ok(final_reason)
    }
}
