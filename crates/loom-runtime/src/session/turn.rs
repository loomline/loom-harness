//! Turn execution and event persistence for `RuntimeSession`.

use std::collections::HashSet;
use std::sync::Arc;

use loom_core::{
    AgentEndReason, AgentEvent, AgentEventEnvelope, AgentInput, CancellationToken, ContentBlock,
    EffectCommitPort, ExecutionControl, ExecutionTrigger, InvocationContext, InvocationIdentity,
    LoomError, Message, OperationCommitPort, Role,
};
use loom_session::{DurabilityLevel, EntryKind, record_usage, replay_branch_state};

use crate::execution::{
    InvocationStateStore, RuntimeEffectCommitPort, RuntimeExecutionServices,
    RuntimeOperationCommitPort, RuntimeStateAccessor,
};

use super::RuntimeSession;
use super::steer::SteerHandle;
use super::turn_finalize::{
    TurnFinalizeInput, UserMessageCommit, persist_user_message_end, timed_session_io,
};
#[cfg(feature = "extensions")]
use super::turn_helpers::lifecycle_event_for;
use super::turn_helpers::{
    ActiveTurnGuard, InvocationStateCleanup, TurnMode, UserMessagePhase, convert_boundary_entries,
    find_admitted_request_outcome,
};

impl RuntimeSession {
    /// Drive one user turn, forwarding every event to `on_event` and to the
    /// configured session event sink. Messages, tool results, tool errors,
    /// usage, and the prompt snapshot are persisted to the session store.
    pub async fn run_turn<F: FnMut(&AgentEvent) + ?Sized>(
        &mut self,
        input: impl Into<AgentInput>,
        cancel: CancellationToken,
        on_event: &mut F,
    ) -> Result<AgentEndReason, LoomError> {
        let mut forward = |env: &AgentEventEnvelope| on_event(&env.event);
        self.run_turn_envelopes(input, cancel, &mut forward).await
    }

    /// Variant of [`Self::run_turn`] forwarding authoritative
    /// [`AgentEventEnvelope`] values from the core loop.
    pub async fn run_turn_envelopes<F: FnMut(&AgentEventEnvelope) + ?Sized>(
        &mut self,
        input: impl Into<AgentInput>,
        cancel: CancellationToken,
        on_envelope: &mut F,
    ) -> Result<AgentEndReason, LoomError> {
        self.run_turn_with_request_id_envelopes(input, None, cancel, on_envelope)
            .await
    }

    /// Drive one user turn with an optional idempotent `client_request_id`.
    ///
    /// Repeating a `client_request_id` already committed on the active branch
    /// returns cleanly without duplicating the user message or calling the
    /// model again.
    pub async fn run_turn_with_request_id<F: FnMut(&AgentEvent) + ?Sized>(
        &mut self,
        input: impl Into<AgentInput>,
        client_request_id: Option<String>,
        cancel: CancellationToken,
        on_event: &mut F,
    ) -> Result<AgentEndReason, LoomError> {
        let mut forward = |env: &AgentEventEnvelope| on_event(&env.event);
        self.run_turn_with_request_id_envelopes(input, client_request_id, cancel, &mut forward)
            .await
    }

    /// Variant of [`Self::run_turn_with_request_id`] forwarding authoritative
    /// [`AgentEventEnvelope`] values.
    pub async fn run_turn_with_request_id_envelopes<F: FnMut(&AgentEventEnvelope) + ?Sized>(
        &mut self,
        input: impl Into<AgentInput>,
        client_request_id: Option<String>,
        cancel: CancellationToken,
        on_envelope: &mut F,
    ) -> Result<AgentEndReason, LoomError> {
        let loaded = self.load_session()?;
        let branch_id = self.update_branch_from_snapshot(&loaded.branch_id);
        if let Some(ref req_id) = client_request_id
            && let Some(existing_reason) = find_admitted_request_outcome(&loaded, req_id)?
        {
            return Ok(existing_reason);
        }
        let identity = InvocationIdentity::root(
            self.session_id.clone(),
            "runtime",
            format!("inv-{}", uuid::Uuid::new_v4().simple()),
            ExecutionTrigger::UserInput,
        )
        .with_branch(Some(branch_id));
        self.run_turn_with_identity_envelopes(
            input,
            identity,
            client_request_id,
            cancel,
            on_envelope,
        )
        .await
    }

    pub(crate) async fn run_turn_with_identity<F: FnMut(&AgentEvent) + ?Sized>(
        &mut self,
        input: impl Into<AgentInput>,
        identity: InvocationIdentity,
        client_request_id: Option<String>,
        cancel: CancellationToken,
        on_event: &mut F,
    ) -> Result<AgentEndReason, LoomError> {
        let mut forward = |env: &AgentEventEnvelope| on_event(&env.event);
        self.run_turn_with_identity_envelopes(
            input,
            identity,
            client_request_id,
            cancel,
            &mut forward,
        )
        .await
    }

    pub(crate) async fn run_turn_with_identity_envelopes<F: FnMut(&AgentEventEnvelope) + ?Sized>(
        &mut self,
        input: impl Into<AgentInput>,
        identity: InvocationIdentity,
        client_request_id: Option<String>,
        cancel: CancellationToken,
        on_envelope: &mut F,
    ) -> Result<AgentEndReason, LoomError> {
        let input: AgentInput = input.into();
        self.maybe_reload_resources_before_turn();
        if let Some(hook) = &self.hook_config.lifecycle.background_input_hook {
            hook.before_user_turn();
        }
        self.note_user_prompt();
        self.set_last_trigger("user");
        #[cfg(feature = "extensions")]
        if let Some(ui) = self.composite_host.as_ref().and_then(|host| host.ui()) {
            ui.clear_ephemeral_for_session(&self.session_id);
        }
        let sink = self.services.event_sink();
        let mut forward = |env: &AgentEventEnvelope| {
            on_envelope(env);
            if let Some(sink) = &sink {
                sink.on_event(&env.event);
            }
        };
        let result = self
            .run_turn_inner(
                input,
                TurnMode::Prompt,
                identity,
                client_request_id,
                cancel,
                &mut forward,
            )
            .await;
        self.process_controls_keep_result(result).await
    }

    /// Drive a wake turn for extension or background input. The wake input is
    /// already persisted, so no user message is appended; the agent consumes
    /// the updated projection with an empty input.
    pub async fn run_wake_turn<F: FnMut(&AgentEvent) + ?Sized>(
        &mut self,
        input: AgentInput,
        cancel: CancellationToken,
        on_event: &mut F,
    ) -> Result<AgentEndReason, LoomError> {
        let mut forward = |env: &AgentEventEnvelope| on_event(&env.event);
        self.run_wake_turn_envelopes(input, cancel, &mut forward)
            .await
    }

    /// Variant of [`Self::run_wake_turn`] forwarding authoritative
    /// [`AgentEventEnvelope`] values.
    pub async fn run_wake_turn_envelopes<F: FnMut(&AgentEventEnvelope) + ?Sized>(
        &mut self,
        input: AgentInput,
        cancel: CancellationToken,
        on_envelope: &mut F,
    ) -> Result<AgentEndReason, LoomError> {
        #[cfg(feature = "extensions")]
        let trigger = {
            let extension_trigger = self.extension_controller.as_ref().and_then(|controller| {
                controller
                    .admitter
                    .match_wake_trigger(&self.session_id, &input)
            });
            if extension_trigger.is_none()
                && let Some(hook) = &self.hook_config.lifecycle.background_input_hook
            {
                hook.before_wake_turn(&input);
            }
            extension_trigger.unwrap_or_else(|| {
                if loom_session::is_subagent_notification_message(&input.to_user_message()) {
                    "subagent".to_string()
                } else {
                    "background".to_string()
                }
            })
        };
        #[cfg(not(feature = "extensions"))]
        let trigger = {
            if let Some(hook) = &self.hook_config.lifecycle.background_input_hook {
                hook.before_wake_turn(&input);
            }
            if loom_session::is_subagent_notification_message(&input.to_user_message()) {
                "subagent".to_string()
            } else {
                "background".to_string()
            }
        };
        self.set_last_trigger(trigger);
        let sink = self.services.event_sink();
        let mut forward = |env: &AgentEventEnvelope| {
            on_envelope(env);
            if let Some(sink) = &sink {
                sink.on_event(&env.event);
            }
        };
        let branch_id = self.sync_branch_from_store()?;
        let identity = InvocationIdentity::root(
            self.session_id.clone(),
            "runtime",
            format!("inv-{}", uuid::Uuid::new_v4().simple()),
            ExecutionTrigger::BackgroundWake,
        )
        .with_branch(Some(branch_id));
        let result = self
            .run_turn_inner(
                AgentInput::default(),
                TurnMode::Wake,
                identity,
                None,
                cancel,
                &mut forward,
            )
            .await;
        self.process_controls_keep_result(result).await
    }

    async fn run_turn_inner<F: FnMut(&AgentEventEnvelope) + ?Sized>(
        &mut self,
        input: AgentInput,
        mode: TurnMode,
        identity: InvocationIdentity,
        client_request_id: Option<String>,
        cancel: CancellationToken,
        on_event: &mut F,
    ) -> Result<AgentEndReason, LoomError> {
        self.request_projector.reset_turn_error_counters();
        let mut session_io_ms: u64 = 0;
        let mut compacted_this_turn = false;
        let mut turn_guard = ActiveTurnGuard::begin(
            self.active_cancel.clone(),
            self.steer_router.clone(),
            cancel.clone(),
            Some(Arc::clone(&self.request_projector)),
            #[cfg(feature = "extensions")]
            self.extension_controller
                .as_ref()
                .map(|controller| (Arc::clone(controller), self.session_id.clone())),
        );
        self.apply_runtime_model_selection().await?;
        if matches!(mode, TurnMode::Prompt) {
            let limits = crate::media::media_limits_for_provider(&self.config, &self.resolved);
            crate::media::preflight_validate_input_media(
                &input,
                self.services.blob_store().as_ref(),
                limits,
            )
            .await?;
        }
        #[cfg(feature = "mcp")]
        {
            let policy = self.services.mcp_connect_policy();
            let active_groups = self.activated_groups.clone();
            let active_tools = self.activated_tools.clone();
            let config_active_groups = self.config.tools.active_groups.clone();
            let mcp_changed = match &mut self.mcp {
                Some(manager) => match policy {
                    crate::mcp::McpConnectPolicy::OnDemand => {
                        manager
                            .prepare_turn_on_demand(
                                &active_groups,
                                &active_tools,
                                config_active_groups.as_deref(),
                                &cancel,
                            )
                            .await
                    }
                    crate::mcp::McpConnectPolicy::Background => manager.poll_ready_nonblocking(),
                    crate::mcp::McpConnectPolicy::Eager => {
                        manager.ensure_ready_with_cancel(&cancel).await
                    }
                },
                None => false,
            };
            if mcp_changed {
                self.rebuild_agent()?;
            }
        }
        if matches!(mode, TurnMode::Prompt) {
            self.abandon_pending_suspensions()?;
        }
        let loaded_session = timed_session_io(&mut session_io_ms, || self.load_session())?;
        let branch_id = self.update_branch_from_snapshot(&loaded_session.branch_id);
        let identity = identity.with_branch(Some(branch_id.clone()));
        let context = loaded_session.project()?;
        let (replayed_state, replayed_rev) = replay_branch_state(&loaded_session)?;
        let invocation_state = InvocationStateStore::new();
        let _invocation_state_cleanup = InvocationStateCleanup(invocation_state.clone());
        let state_accessor = Arc::new(RuntimeStateAccessor::new(
            replayed_state,
            replayed_rev,
            self.services.host_state_backend(),
            invocation_state,
        ));
        let exec_services = Arc::new(
            RuntimeExecutionServices::new("runtime", self.services.clock())
                .with_artifacts(self.services.artifact_facade()),
        );
        let invocation_ref = identity.to_execution_ref();
        let invocation_ctx = InvocationContext::new(
            identity.clone(),
            ExecutionControl::new(cancel.clone()),
            exec_services,
            state_accessor.clone(),
            input.clone(),
        );
        let lease = self.writer_lease();
        let op_port: Arc<dyn OperationCommitPort> = Arc::new(RuntimeOperationCommitPort::new(
            Arc::clone(&self.raw_store),
            self.session_id.clone(),
            branch_id.clone(),
            lease.clone(),
        ));
        let effect_port: Arc<dyn EffectCommitPort> = Arc::new(RuntimeEffectCommitPort::new(
            Arc::clone(&self.raw_store),
            self.session_id.clone(),
            branch_id.clone(),
            lease.clone(),
            state_accessor,
            self.services.host_state_backend(),
            self.services.clock(),
        ));

        let store = Arc::clone(&self.store);
        let raw_store = Arc::clone(&self.raw_store);
        let session_id = self.session_id.clone();
        // Do not persist raw `TurnMode::Prompt` input before `agent.start()`:
        // wait for turn 1's echoed `MessageEnd` after `Hook::transform_input`
        // succeeds (and before `start_model_stream` / compaction), then commit
        // `InvocationStarted` + user message atomically with PowerLoss
        // durability. Clear the flag on the first assistant `MessageStart` or
        // `TurnEnd` so an empty or emptied initial prompt can never swallow a
        // later steered message.
        let (agent_input, mut user_phase) = match mode {
            TurnMode::Prompt => (input, UserMessagePhase::InitialPrompt),
            TurnMode::Wake => (AgentInput::default(), UserMessagePhase::HookInjected),
        };
        let mut invocation_started_committed = false;
        let inv_started_entry = EntryKind::InvocationStarted {
            execution: invocation_ref.clone(),
            parent_invocation_id: identity.parent_invocation_id.clone(),
            root_invocation_id: identity.root_invocation_id.clone(),
            trigger: identity.trigger.clone(),
            client_request_id: client_request_id.clone(),
        };
        if matches!(mode, TurnMode::Wake) || agent_input.is_empty() {
            timed_session_io(&mut session_io_ms, || {
                raw_store.commit_batch(
                    &session_id,
                    lease.as_ref(),
                    &branch_id,
                    vec![inv_started_entry.clone()],
                    None,
                    None,
                    DurabilityLevel::PowerLoss,
                )
            })?;
            invocation_started_committed = true;
        }

        let agent =
            self.agent
                .with_execution_context(invocation_ctx, Some(op_port), Some(effect_port));
        let steer_router = self.steer_router.clone();
        self.prompt_capture.reset();
        #[cfg(feature = "extensions")]
        turn_guard.set_steerable(true);
        #[cfg(feature = "extensions")]
        let composite_for_events = self.composite_host.clone();
        #[cfg(feature = "extensions")]
        let scope_for_events = self.main_scope();
        #[cfg(feature = "extensions")]
        let model_for_events = self.resolved.model.clone();
        #[cfg(feature = "extensions")]
        let controller_for_events = self.extension_controller.clone();
        let mut turn_tool_results: Vec<ContentBlock> = Vec::new();
        let mut result_ids: HashSet<String> = HashSet::new();
        let mut pending_calls: Vec<(String, String)> = Vec::new();
        let mut end_reason: Option<AgentEndReason> = None;
        let mut last_error: Option<LoomError> = None;
        let mut deferred_user_start: Option<AgentEventEnvelope> = None;

        let run_loop = async {
            let (mut run, core_steer) = agent.start(context, agent_input, cancel)?;
            steer_router.attach(core_steer);
            while let Some(envelope) = run.next_envelope().await {
                let event = &envelope.event;
                #[cfg(feature = "extensions")]
                let lifecycle_event = lifecycle_event_for(event, &model_for_events);
                match &event {
                    AgentEvent::ToolExecutionEnd {
                        tool_call_id,
                        tool_name,
                        result,
                        ..
                    } => {
                        if result_ids.insert(tool_call_id.clone()) {
                            turn_tool_results.push(ContentBlock::from_tool_result(
                                tool_call_id.clone(),
                                Some(tool_name.clone()),
                                result,
                            ));
                        }
                    }
                    AgentEvent::TurnStart { turn } if *turn > 1 => {
                        deferred_user_start = None;
                        user_phase = UserMessagePhase::Steer;
                        steer_router.sync_from_core();
                    }
                    AgentEvent::MessageStart { message } if message.role == Role::Assistant => {
                        deferred_user_start = None;
                        user_phase = UserMessagePhase::HookInjected;
                        steer_router.sync_from_core();
                    }
                    AgentEvent::MessageStart { message }
                        if message.role == Role::User && !invocation_started_committed =>
                    {
                        // Hold the user MessageStart envelope until the atomic
                        // PowerLoss commit of InvocationStarted + user message
                        // succeeds on MessageEnd so a failed commit emits zero
                        // fabricated user message events.
                        deferred_user_start = Some(envelope);
                        continue;
                    }
                    AgentEvent::MessageEnd { message } => {
                        if message.role == Role::User {
                            persist_user_message_end(
                                message,
                                UserMessageCommit {
                                    store: store.as_ref(),
                                    raw_store: raw_store.as_ref(),
                                    session_id: &session_id,
                                    lease: lease.as_ref(),
                                    branch_id: &branch_id,
                                    inv_started_entry: &inv_started_entry,
                                    invocation_started_committed: &mut invocation_started_committed,
                                    deferred_user_start: &mut deferred_user_start,
                                    user_phase: &mut user_phase,
                                    steer_router: &steer_router,
                                    #[cfg(feature = "extensions")]
                                    controller: controller_for_events.as_ref(),
                                    background_input_hook: self
                                        .hook_config
                                        .lifecycle
                                        .background_input_hook
                                        .as_ref(),
                                    session_io_ms: &mut session_io_ms,
                                    on_event,
                                },
                            )?;
                        } else {
                            let assistant_calls = if message.role == Role::Assistant {
                                message
                                    .content
                                    .iter()
                                    .filter_map(|block| match block {
                                        ContentBlock::ToolCall { id, name, .. } => {
                                            Some((id.clone(), name.clone()))
                                        }
                                        _ => None,
                                    })
                                    .collect::<Vec<_>>()
                            } else {
                                Vec::new()
                            };
                            if message.role == Role::Tool {
                                let mut delivered = Vec::new();
                                for block in &message.content {
                                    if let ContentBlock::ToolResult { tool_call_id, .. } = block {
                                        result_ids.insert(tool_call_id.clone());
                                        delivered.push(tool_call_id.clone());
                                    }
                                }
                                if !delivered.is_empty() {
                                    turn_tool_results.retain(|block| match block {
                                        ContentBlock::ToolResult { tool_call_id, .. } => {
                                            !delivered.contains(tool_call_id)
                                        }
                                        _ => true,
                                    });
                                }
                            }
                            timed_session_io(&mut session_io_ms, || {
                                store.append(
                                    &session_id,
                                    EntryKind::Message {
                                        message: message.clone(),
                                    },
                                )
                            })?;
                            // Register pending calls strictly after the
                            // assistant entry commits so an append failure
                            // cannot leave orphan synthetic tool results.
                            pending_calls.extend(assistant_calls);
                            if let Some(usage) = message.usage {
                                let model = message
                                    .model
                                    .as_deref()
                                    .filter(|m| !m.trim().is_empty())
                                    .unwrap_or(self.resolved.model.as_str());
                                timed_session_io(&mut session_io_ms, || {
                                    record_usage(store.as_ref(), &session_id, &usage, Some(model))
                                })?;
                            }
                        }
                    }
                    AgentEvent::TurnEnd { .. } => {
                        deferred_user_start = None;
                        user_phase = UserMessagePhase::HookInjected;
                        if !turn_tool_results.is_empty() {
                            let blocks = std::mem::take(&mut turn_tool_results);
                            timed_session_io(&mut session_io_ms, || {
                                store.append(
                                    &session_id,
                                    EntryKind::Message {
                                        message: Message::tool_results(blocks),
                                    },
                                )
                            })?;
                        }
                        pending_calls.retain(|(id, _)| !result_ids.contains(id));
                        self.loop_guard_state
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .clear_in_flight();
                    }
                    AgentEvent::BoundaryEntries { entries } => {
                        if !entries.is_empty() {
                            let kinds = convert_boundary_entries(entries)?;
                            timed_session_io(&mut session_io_ms, || {
                                raw_store.commit_batch(
                                    &session_id,
                                    lease.as_ref(),
                                    &branch_id,
                                    kinds,
                                    None,
                                    None,
                                    DurabilityLevel::Process,
                                )
                            })?;
                        }
                    }
                    AgentEvent::CompactionEnd {
                        outcome: loom_core::CompactionOutcome::Compacted,
                        ..
                    } => {
                        compacted_this_turn = true;
                        self.skill_load_cache.clear();
                        self.loop_guard_state
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .reset_with_baseline();
                        self.request_projector.discard_staged();
                    }
                    AgentEvent::CompactionEnd {
                        outcome: loom_core::CompactionOutcome::Failed,
                        error: Some(err),
                        ..
                    } => {
                        self.error_evidence.record_compaction_error(&err.message);
                    }
                    AgentEvent::Error { error } => {
                        last_error = Some(error.clone());
                    }
                    AgentEvent::AgentEnd { reason } => {
                        end_reason = Some(reason.clone());
                    }
                    _ => {}
                }
                #[cfg(feature = "extensions")]
                if let (Some(composite), Some(ev)) = (&composite_for_events, lifecycle_event) {
                    let _ = composite
                        .dispatch_lifecycle(ev, scope_for_events.clone())
                        .await;
                }
                on_event(&envelope);
            }
            Ok::<(), LoomError>(())
        };
        #[cfg(feature = "extensions")]
        let loop_result =
            crate::extensions::scope_turn_callback(session_id.clone(), run_loop).await;
        #[cfg(not(feature = "extensions"))]
        let loop_result = run_loop.await;
        #[cfg(feature = "extensions")]
        turn_guard.set_steerable(false);
        let interrupted = matches!(end_reason, Some(AgentEndReason::Cancelled));
        #[cfg(feature = "extensions")]
        if interrupted && let Some(controller) = turn_guard.controller() {
            controller.jobs.cancel_session(&self.session_id).await;
        }
        self.loop_guard_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear_in_flight();
        let abort_record = self
            .loop_guard_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take_last_abort_record();
        if loop_result.is_err() || matches!(end_reason, Some(AgentEndReason::Error)) {
            let failure_err = last_error.as_ref().or_else(|| loop_result.as_ref().err());
            self.request_projector.flush_pending_failure_report(
                failure_err.map(|err| err.kind),
                failure_err.and_then(|err| err.attempts),
            );
        }
        turn_guard.finish(interrupted);
        let mut finalize_input = TurnFinalizeInput {
            session_id,
            lease,
            branch_id,
            invocation_ref,
            invocation_started_committed,
            turn_tool_results,
            pending_calls,
            result_ids,
            end_reason,
            last_error,
            abort_record,
            compacted_this_turn,
            session_io_ms,
        };
        if let Err(err) = &loop_result {
            self.finalize_turn_error(err, &mut finalize_input);
        }
        loop_result?;
        self.finalize_turn_success(finalize_input).await
    }

    pub(crate) async fn run_continuation_turn_envelopes<F: FnMut(&AgentEventEnvelope) + ?Sized>(
        &mut self,
        identity: InvocationIdentity,
        cancel: CancellationToken,
        on_envelope: &mut F,
    ) -> Result<AgentEndReason, LoomError> {
        let sink = self.services.event_sink();
        let mut forward = |env: &AgentEventEnvelope| {
            on_envelope(env);
            if let Some(sink) = &sink {
                sink.on_event(&env.event);
            }
        };
        let result = self
            .run_turn_inner(
                AgentInput::default(),
                TurnMode::Wake,
                identity,
                None,
                cancel,
                &mut forward,
            )
            .await;
        self.process_controls_keep_result(result).await
    }

    pub fn steering_handle(&self) -> SteerHandle {
        self.steer_router.handle()
    }

    /// Re-open steering acceptance for an upcoming turn (clearing any stale
    /// `Closed` state from the previous turn) and return its handle.
    pub fn prepare_turn_steering(&self) -> SteerHandle {
        self.steer_router.begin_turn();
        self.steer_router.handle()
    }

    /// Close steering acceptance and drain accepted-but-undelivered user
    /// steers from the current or just-finished turn in arrival order.
    pub fn drain_undelivered_steers(&self) -> Vec<AgentInput> {
        self.steer_router.close_and_drain_undelivered()
    }

    /// Cancel the turn currently active on this session, if any.
    pub fn abort_active_turn(&self) -> bool {
        let local = self.active_cancel.get();
        if let Some(cancel) = local {
            cancel.cancel();
            return true;
        }
        #[cfg(feature = "extensions")]
        if let Some(controller) = &self.extension_controller {
            return controller.session_control.abort_session(&self.session_id);
        }
        false
    }

    /// Queue steering input into the session's active or starting turn.
    pub fn steer(&self, input: impl Into<AgentInput>) -> bool {
        self.steering_handle().steer(input)
    }
}
