use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use loom_core::{
    AgentEndReason, AgentEvent, AgentInput, CancellationToken, InteractionResolution, LoomError,
    Role,
};
use loom_protocol::SessionEvent;
use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;

use crate::runtime::{
    ActiveTurnState, PauseRequest, PendingUserMessage, QueuedTurn, RuntimeShared, RuntimeState,
    SessionRuntime, apply_context_info, drain_extension_and_ui_updates,
    emit_diagnostics_if_changed_locked, emit_extension_content_updates_locked,
    emit_extension_state_updates_locked, emit_themes_if_changed_locked,
    emit_ui_descriptor_updates_locked, merge_runtime_info_identity, messages_match,
    projected_store_state, reconcile_pending_user_messages,
};
use crate::translate::Translator;

/// Emits the user message start/end pair for a prompt or queued follow-up
/// while the caller holds the runtime state lock. Entry-backed wake inputs are
/// already represented by a persisted notification entry, so their pending
/// message reconciles against notification entries instead of plain copies.
pub async fn emit_user_message_locked(
    shared: &Arc<RuntimeShared>,
    state: &mut RuntimeState,
    turn_id: &str,
    input: &AgentInput,
    entry_backed: bool,
) {
    // An entry-backed wake input with empty content is a model-only extension
    // input: the persisted entry carries the model-visible message, and the
    // client transcript must not synthesize a user turn for it.
    if entry_backed && input.is_empty() {
        return;
    }
    let message_id = Uuid::new_v4().simple().to_string();
    let message = input.to_user_message();
    shared
        .emit_locked(
            state,
            SessionEvent::MessageStart {
                message_id: message_id.clone(),
                role: Role::User,
                turn_id: turn_id.to_string(),
            },
        )
        .await;
    shared
        .emit_locked(
            state,
            SessionEvent::MessageEnd {
                message_id,
                message: message.clone(),
                context: None,
            },
        )
        .await;
    let store = shared.store.load(&shared.session_id).ok();
    let projection = store
        .as_ref()
        .map(projected_store_state)
        .transpose()
        .ok()
        .flatten();
    let persisted_before = if entry_backed {
        0
    } else {
        projection
            .as_ref()
            .map(|(messages, _)| {
                messages
                    .iter()
                    .filter(|candidate| messages_match(candidate, &message))
                    .count()
            })
            .unwrap_or(0)
    };
    if let Some((messages, synthetic)) = projection.as_ref() {
        state.pending_user_messages = reconcile_pending_user_messages(
            std::mem::take(&mut state.pending_user_messages),
            messages,
            synthetic,
        );
    }
    state.pending_user_messages.push(PendingUserMessage {
        message,
        persisted_before,
        entry_backed,
    });
}

enum TurnExecution {
    Prompt(AgentInput),
    Wake(AgentInput),
    ResumeSuspension {
        interaction_id: String,
        resolution: InteractionResolution,
        on_prepared: oneshot::Sender<Result<(), LoomError>>,
    },
}

/// Spawns the turn task into the runtime outside the async helper so awaiting
/// `spawn_turn` from `run_turn_task` does not create a recursive future type.
fn spawn_turn_task(
    runtime: Arc<SessionRuntime>,
    turn_id: String,
    execution: TurnExecution,
    cancel: CancellationToken,
    index: Arc<AtomicUsize>,
    pause_rx: mpsc::UnboundedReceiver<PauseRequest>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(run_turn_task(
        runtime, turn_id, execution, cancel, index, pause_rx,
    ))
}

/// Parameters for installing and spawning a turn under the runtime state lock.
pub struct ActivateTurnArgs {
    pub turn_id: String,
    pub input: AgentInput,
    pub cancel: CancellationToken,
    pub index: Arc<AtomicUsize>,
    pub wake: bool,
    pub entry_backed: bool,
}

/// Emits the setup user message and spawns the turn task while the caller
/// holds the runtime state lock and the matching active turn is installed.
/// Running under the lock means `session/delete` always sees the task handle
/// (or the deleting flag) and can never delete storage underneath a starting
/// turn.
pub async fn activate_turn_locked(
    runtime: &Arc<SessionRuntime>,
    state: &mut RuntimeState,
    args: ActivateTurnArgs,
) {
    let ActivateTurnArgs {
        turn_id,
        input,
        cancel,
        index,
        wake,
        entry_backed,
    } = args;
    let shared = runtime.shared.clone();
    if shared.is_deleted() {
        return;
    }
    // Initial prompts and queued follow-ups emit MessageStart/MessageEnd ONLY
    // after the backend commits them to the canonical session log. Wake turns
    // represent already-persisted backend entries that bypass `agent.start`
    // input echo, so they still emit here when not entry-backed.
    if wake {
        emit_user_message_locked(&shared, state, &turn_id, &input, entry_backed).await;
    }
    let (pause_tx, pause_rx) = mpsc::unbounded_channel();
    let execution = if wake {
        TurnExecution::Wake(input)
    } else {
        TurnExecution::Prompt(input)
    };
    let handle = spawn_turn_task(
        runtime.clone(),
        turn_id.clone(),
        execution,
        cancel,
        index,
        pause_rx,
    );
    if let Some(active) = state.active.as_mut()
        && active.turn_id == turn_id
    {
        active.pause = Some(pause_tx);
        active.task = Some(handle);
    } else {
        handle.abort();
    }
}

/// Installs and spawns a durable suspension resume turn under `state`.
/// The returned receiver yields `Ok(())` once validation and
/// `SuspensionResolved` commit succeed, or `Err(error)` if preparation fails
/// closed.
pub(crate) fn activate_suspension_resume_locked(
    runtime: &Arc<SessionRuntime>,
    state: &mut RuntimeState,
    interaction_id: String,
    resolution: InteractionResolution,
) -> oneshot::Receiver<Result<(), LoomError>> {
    let (ready_tx, ready_rx) = oneshot::channel();
    let turn_id = Uuid::new_v4().simple().to_string();
    let active = ActiveTurnState::new(turn_id.clone(), true);
    let cancel = active.cancel.clone();
    let index = active.index.clone();
    state.active = Some(active);
    let (pause_tx, pause_rx) = mpsc::unbounded_channel();
    let handle = spawn_turn_task(
        runtime.clone(),
        turn_id.clone(),
        TurnExecution::ResumeSuspension {
            interaction_id,
            resolution,
            on_prepared: ready_tx,
        },
        cancel,
        index,
        pause_rx,
    );
    if let Some(active) = state.active.as_mut()
        && active.turn_id == turn_id
    {
        active.pause = Some(pause_tx);
        active.task = Some(handle);
    } else {
        handle.abort();
    }
    runtime.shared.sync_user_input_pending(state);
    ready_rx
}

/// Installs and activates the next queued follow-up turn while the caller
/// holds the runtime state lock. Returns `false` when the queue is empty.
pub(crate) async fn promote_follow_up_locked(
    runtime: &Arc<SessionRuntime>,
    state: &mut RuntimeState,
) -> bool {
    if runtime.shared.is_killed() {
        state.follow_ups.clear();
        if state.clear_tracked_follow_ups() {
            runtime.shared.emit_queued_inputs_locked(state).await;
        }
        runtime.shared.sync_user_input_pending(state);
        return false;
    }
    let Some(queued) = state.follow_ups.pop_front() else {
        return false;
    };
    if state.promote_tracked_follow_up(&queued.turn_id) {
        runtime.shared.emit_queued_inputs_locked(state).await;
    }
    let active = ActiveTurnState::new(queued.turn_id.clone(), queued.wake);
    let next_cancel = active.cancel.clone();
    let next_index = active.index.clone();
    state.active = Some(active);
    activate_turn_locked(
        runtime,
        state,
        ActivateTurnArgs {
            turn_id: queued.turn_id,
            input: queued.input,
            cancel: next_cancel,
            index: next_index,
            wake: queued.wake,
            entry_backed: queued.entry_backed,
        },
    )
    .await;
    runtime.shared.sync_user_input_pending(state);
    true
}

/// Handles a backend wake notification: drains pending extension state
/// updates and backend-originated wake inputs, emitting state events and
/// steering, queueing, or starting a turn for each input in order.
pub(crate) async fn handle_wake_signal(runtime: &Arc<SessionRuntime>) {
    let shared = runtime.shared.clone();
    if shared.is_closed() {
        return;
    }
    // Backend lock first: turn tasks and prompt paths acquire backend then
    // state, and state must never be held while waiting on the backend.
    let (extension_updates, content_updates, ui_updates, inputs) = {
        let mut backend = runtime.backend.lock().await;
        if shared.is_closed() {
            return;
        }
        shared.sync_from_backend(backend.as_ref());
        let (extension_updates, content_updates, ui_updates) =
            drain_extension_and_ui_updates(backend.as_mut());
        (
            extension_updates,
            content_updates,
            ui_updates,
            if shared.is_killed() {
                Vec::new()
            } else {
                backend.take_wake_inputs()
            },
        )
    };
    if extension_updates.is_empty()
        && content_updates.is_empty()
        && ui_updates.is_none()
        && inputs.is_empty()
    {
        return;
    }
    let mut state = shared.state.lock().await;
    if shared.is_closed() {
        return;
    }
    emit_extension_state_updates_locked(&shared, &mut state, extension_updates).await;
    emit_extension_content_updates_locked(&shared, &mut state, content_updates).await;
    emit_ui_descriptor_updates_locked(
        &shared,
        &mut state,
        runtime.extension_ui.as_ref(),
        ui_updates,
    )
    .await;
    for input in inputs {
        if !input.reserved_slot {
            continue;
        }
        let entry_backed = input.entry_backed;
        let queue_only = input.queue_only;
        let input = input.input;
        if state.compacting {
            state.follow_ups.push_back(QueuedTurn {
                turn_id: Uuid::new_v4().simple().to_string(),
                input,
                wake: true,
                entry_backed,
            });
            continue;
        }
        let steer_turn = if queue_only {
            None
        } else {
            state
                .active
                .as_ref()
                .filter(|active| active.accepting_steer && active.steer.is_some())
                .map(|active| active.turn_id.clone())
        };
        if let Some(turn_id) = steer_turn {
            let accepted = if let Some(active) = state.active.as_mut()
                && active.turn_id == turn_id
                && let Some(steer) = active.steer.as_ref()
            {
                if steer.steer(input.clone()) {
                    true
                } else {
                    active.accepting_steer = false;
                    false
                }
            } else {
                false
            };
            if accepted {
                continue;
            }
        }
        if state.active.is_some() {
            state.follow_ups.push_back(QueuedTurn {
                turn_id: Uuid::new_v4().simple().to_string(),
                input,
                wake: true,
                entry_backed,
            });
            continue;
        }
        let turn_id = Uuid::new_v4().simple().to_string();
        let active = ActiveTurnState::new(turn_id.clone(), true);
        let cancel = active.cancel.clone();
        let index = active.index.clone();
        state.active = Some(active);
        activate_turn_locked(
            runtime,
            &mut state,
            ActivateTurnArgs {
                turn_id,
                input,
                cancel,
                index,
                wake: true,
                entry_backed,
            },
        )
        .await;
    }
    shared.sync_user_input_pending(&state);
}

async fn run_turn_task(
    runtime: Arc<SessionRuntime>,
    turn_id: String,
    execution: TurnExecution,
    cancel: CancellationToken,
    index: Arc<AtomicUsize>,
    mut pause_rx: mpsc::UnboundedReceiver<PauseRequest>,
) {
    let shared = runtime.shared.clone();
    // Deletion marks the runtime deleting only after the accepted turn was
    // activated or rejected; a spawned task must still run and observe its
    // cancelled token so the client sees the started turn terminate cleanly.
    if shared.is_deleted() {
        return;
    }
    let mut backend = runtime.backend.lock().await;
    if shared.is_deleted() {
        return;
    }
    let commands = match backend.command_facet_mut() {
        Some(facet) => facet.list_commands(&shared.session_id).await,
        None => Ok(Vec::new()),
    };
    let diagnostics = backend.resource_diagnostics();
    let extensions = if runtime.extensions_enabled {
        match backend.extension_facet_mut() {
            Some(facet) => facet.list_extensions(&shared.session_id).await,
            None => Ok((0, Vec::new())),
        }
    } else {
        Ok((0, Vec::new()))
    };
    let models = backend
        .control_facet()
        .map_or_else(Vec::new, |facet| facet.models());
    {
        let mut state = shared.state.lock().await;
        if let Ok(commands) = commands {
            state.commands = Some(commands);
        }
        state.resource_diagnostics = Some(diagnostics);
        if let Ok(extensions) = extensions {
            state.extensions = Some(extensions);
        }
        state.models = Some(models);
    }
    let steer = backend.prepare_turn_steering();
    {
        let mut state = shared.state.lock().await;
        let mut bound_steer_ids = Vec::new();
        if let Some(active) = state.active.as_mut()
            && active.turn_id == turn_id
        {
            let ActiveTurnState {
                steer: slot,
                pending_steers,
                ..
            } = active;
            *slot = Some(steer);
            if let Some(steer_ref) = slot.as_ref() {
                let mut rejected = Vec::new();
                for pending_input in pending_steers.drain(..) {
                    let (ok, steer_id) = steer_ref.steer_with_id(pending_input.clone());
                    if ok {
                        bound_steer_ids.push(steer_id);
                    } else {
                        rejected.push(pending_input);
                    }
                }
                if !rejected.is_empty() {
                    active.accepting_steer = false;
                    *pending_steers = rejected;
                }
            }
        }
        for steer_id in bound_steer_ids {
            state.bind_pre_attach_steer_id(steer_id);
        }
        shared.sync_user_input_pending(&state);
    }
    let context_window = backend.context_window();
    let mut translator = Translator::new(turn_id.clone(), index)
        .with_context_window(context_window)
        .with_cache_tracker(shared.load_cache_tracker());
    let (tx, mut rx) = mpsc::unbounded_channel::<loom_core::AgentEventEnvelope>();
    let mut saw_agent_end = false;
    let is_resume_suspension = matches!(execution, TurnExecution::ResumeSuspension { .. });
    let prepared_failed = Arc::new(AtomicBool::new(false));
    let mut prep_forwarder: Option<tokio::task::JoinHandle<()>> = None;
    let result = {
        let mut on_envelope = |env: &loom_core::AgentEventEnvelope| {
            let _ = tx.send(env.clone());
        };
        let run_cancel = cancel.clone();
        let run_fut = async {
            match execution {
                TurnExecution::Prompt(input) => {
                    backend
                        .run_turn_envelopes(input, run_cancel, &mut on_envelope)
                        .await
                }
                TurnExecution::Wake(input) => {
                    backend
                        .run_wake_turn_envelopes(input, run_cancel, &mut on_envelope)
                        .await
                }
                TurnExecution::ResumeSuspension {
                    interaction_id,
                    resolution,
                    on_prepared,
                } => {
                    let (prep_tx, prep_rx) = oneshot::channel::<Result<(), LoomError>>();
                    let prepared_failed_fwd = Arc::clone(&prepared_failed);
                    prep_forwarder = Some(tokio::spawn(async move {
                        match prep_rx.await {
                            Ok(res) => {
                                if res.is_err() {
                                    prepared_failed_fwd.store(true, Ordering::Release);
                                }
                                let _ = on_prepared.send(res);
                            }
                            Err(_) => {
                                prepared_failed_fwd.store(true, Ordering::Release);
                            }
                        }
                    }));
                    backend
                        .resume_suspension_envelopes(
                            &interaction_id,
                            resolution,
                            run_cancel,
                            Some(prep_tx),
                            &mut on_envelope,
                        )
                        .await
                }
            }
        };
        tokio::pin!(run_fut);
        let mut pause_open = true;
        loop {
            tokio::select! {
                biased;
                pause = pause_rx.recv(), if pause_open => {
                    match pause {
                        Some(pause) => {
                            while let Ok(env) = rx.try_recv() {
                                if matches!(env.event, AgentEvent::AgentEnd { .. }) {
                                    saw_agent_end = true;
                                }
                                emit_translated(&shared, &mut translator, &turn_id, &env).await;
                            }
                            let _ = pause.ack.send(());
                            let _ = pause.release.await;
                        }
                        None => pause_open = false,
                    }
                }
                maybe_event = rx.recv() => {
                    match maybe_event {
                        Some(env) => {
                            if matches!(env.event, AgentEvent::AgentEnd { .. }) {
                                saw_agent_end = true;
                            }
                            emit_translated(&shared, &mut translator, &turn_id, &env).await
                        }
                        None => break (&mut run_fut).await,
                    }
                }
                result = &mut run_fut => {
                    while let Ok(env) = rx.try_recv() {
                        if matches!(env.event, AgentEvent::AgentEnd { .. }) {
                            saw_agent_end = true;
                        }
                        emit_translated(&shared, &mut translator, &turn_id, &env).await;
                    }
                    break result;
                }
            }
        }
    };
    if shared.is_deleted() {
        drop(backend);
        return;
    }
    if let Some(handle) = prep_forwarder.take() {
        let _ = handle.await;
    }
    // Pre-execution suspension preparation failures were returned directly to
    // the `interaction/resolve` caller: exit cleanly without failing the turn,
    // cancelling sibling pending interactions, or firing settled error hooks,
    // while preserving any accepted steering inputs as queued follow-ups.
    if is_resume_suspension && result.is_err() && prepared_failed.load(Ordering::Acquire) {
        let mut backend_steers = backend.drain_undelivered_steers();
        drop(backend);
        let mut state = shared.state.lock().await;
        let mut residual_steers: Vec<AgentInput> = Vec::new();
        let is_current = state
            .active
            .as_ref()
            .is_some_and(|active| active.turn_id == turn_id);
        if is_current && let Some(active) = state.active.as_mut() {
            active.accepting_steer = false;
            if let Some(steer) = active.steer.as_ref() {
                steer.close();
                residual_steers.extend(steer.drain_undelivered());
            }
            residual_steers.append(&mut active.pending_steers);
        }
        residual_steers.append(&mut backend_steers);
        for input in &residual_steers {
            remove_matching_pending_user_message(&mut state.pending_user_messages, input);
        }
        if shared.is_deleted() || shared.is_deleting() || shared.is_killed() {
            state.active = None;
            state.follow_ups.clear();
            if state.clear_tracked_follow_ups() | state.clear_tracked_steers() {
                shared.emit_queued_inputs_locked(&mut state).await;
            }
        } else {
            if state.promote_residual_steers(residual_steers) {
                shared.emit_queued_inputs_locked(&mut state).await;
            }
            if is_current && !promote_follow_up_locked(&runtime, &mut state).await {
                state.active = None;
            }
        }
        shared.sync_user_input_pending(&state);
        return;
    }
    // The backend turn is over even if no AgentEnd event was emitted. Close
    // steering acceptance, drain any residual undelivered steers from both
    // `active.pending_steers` and the backend/steer sink, and apply the
    // terminal policy in one critical section under `shared.state`.
    {
        let mut state = shared.state.lock().await;
        let mut residual_steers: Vec<AgentInput> = Vec::new();
        if let Some(active) = state.active.as_mut()
            && active.turn_id == turn_id
        {
            active.accepting_steer = false;
            if let Some(steer) = active.steer.as_ref() {
                steer.close();
                residual_steers.extend(steer.drain_undelivered());
            }
            residual_steers.append(&mut active.pending_steers);
        }
        residual_steers.extend(backend.drain_undelivered_steers());
        let should_promote = !residual_steers.is_empty()
            && !cancel.is_cancelled()
            && matches!(
                &result,
                Ok(AgentEndReason::Completed | AgentEndReason::MaxTurns)
            )
            && !shared.is_deleted()
            && !shared.is_deleting();
        for input in &residual_steers {
            remove_matching_pending_user_message(&mut state.pending_user_messages, input);
        }
        if should_promote {
            if state.promote_residual_steers(residual_steers) {
                shared.emit_queued_inputs_locked(&mut state).await;
            }
        } else if state.clear_tracked_steers() {
            shared.emit_queued_inputs_locked(&mut state).await;
        }
        shared.sync_user_input_pending(&state);
    }
    match &result {
        Err(error) => {
            for event in translator.fail(error.clone()) {
                shared.emit(event).await;
            }
        }
        // A backend contract may return the end reason without emitting the
        // terminal AgentEnd event; synthesize it so clients always observe a
        // closing turn_end/agent_end pair.
        Ok(reason) if !saw_agent_end => {
            for event in translator.translate(&AgentEvent::AgentEnd {
                reason: reason.clone(),
            }) {
                shared.emit(event).await;
            }
        }
        Ok(_) => {}
    }
    let usage = backend.usage_summary();
    let context_usage = backend.context_usage();
    let context_window = backend.context_window();
    let mut info = backend.session_info();
    apply_context_info(&mut info, context_window, context_usage);
    let (extension_updates, content_updates, ui_updates) =
        drain_extension_and_ui_updates(backend.as_mut());
    let themes = backend.themes();
    let diagnostics = backend.diagnostics();
    let commands_changed = backend
        .command_facet_mut()
        .is_some_and(|facet| facet.take_commands_changed());
    let refreshed_commands = if commands_changed {
        let commands = match backend.command_facet_mut() {
            Some(facet) => facet.list_commands(&shared.session_id).await,
            None => Ok(Vec::new()),
        };
        Some((commands, backend.resource_diagnostics()))
    } else {
        None
    };
    shared.sync_from_backend(backend.as_ref());
    let settled_reason = match &result {
        Ok(reason) => Some(reason.clone()),
        Err(_) => Some(AgentEndReason::Error),
    };
    let settled_error = match &result {
        Ok(_) => None,
        Err(error) => Some(error.clone()),
    };
    let _ = crate::broker::resolve_all_pending(&shared, "cancelled").await;
    shared.reconcile_interaction_ui_prompts().await;
    drop(backend);
    // Promote a queued follow-up atomically with clearing the active turn so a
    // concurrent prompt or delete cannot observe a half-started turn.
    {
        let mut state = shared.state.lock().await;
        emit_extension_state_updates_locked(&shared, &mut state, extension_updates).await;
        emit_extension_content_updates_locked(&shared, &mut state, content_updates).await;
        emit_ui_descriptor_updates_locked(
            &shared,
            &mut state,
            runtime.extension_ui.as_ref(),
            ui_updates,
        )
        .await;
        if shared.is_deleted() || shared.is_deleting() || shared.is_killed() {
            state.active = None;
            state.follow_ups.clear();
            if state.clear_tracked_follow_ups() | state.clear_tracked_steers() {
                shared.emit_queued_inputs_locked(&mut state).await;
            }
        } else {
            if let Some((commands, diagnostics)) = refreshed_commands {
                if let Ok(commands) = commands {
                    state.commands = Some(commands);
                }
                state.resource_diagnostics = Some(diagnostics);
                shared
                    .emit_locked(&mut state, SessionEvent::CommandsChanged)
                    .await;
            }
            emit_themes_if_changed_locked(&shared, &mut state, themes).await;
            emit_diagnostics_if_changed_locked(&shared, &mut state, diagnostics).await;
            state.usage = usage;
            state.context_window = context_window;
            merge_runtime_info_identity(&mut state, &mut info);
            shared.update_info_locked(&mut state, info).await;
            let should_promote_follow_ups = !cancel.is_cancelled()
                && matches!(
                    &result,
                    Ok(AgentEndReason::Completed | AgentEndReason::MaxTurns)
                );
            let is_current = state
                .active
                .as_ref()
                .is_some_and(|active| active.turn_id == turn_id);
            if is_current {
                if should_promote_follow_ups {
                    if !promote_follow_up_locked(&runtime, &mut state).await {
                        state.active = None;
                    }
                } else {
                    state.active = None;
                    state.follow_ups.clear();
                    if state.clear_tracked_follow_ups() | state.clear_tracked_steers() {
                        shared.emit_queued_inputs_locked(&mut state).await;
                    }
                }
            }
        }
        shared.sync_user_input_pending(&state);
    }
    // Notify the backend only when the session is truly idle. Acquire the
    // backend lock before the state lock to preserve the runtime lock order,
    // then release the state lock before awaiting `notify_settled`.
    let mut backend = runtime.backend.lock().await;
    if !shared.is_closed() {
        let idle = {
            let state = shared.state.lock().await;
            state.active.is_none()
                && state.follow_ups.is_empty()
                && !state.compacting
                && backend.is_session_idle()
        };
        if idle {
            backend.notify_settled(settled_reason, settled_error).await;
            let (updates, content_updates, ui_updates) =
                drain_extension_and_ui_updates(backend.as_mut());
            let settled_themes = backend.themes();
            let settled_diagnostics = backend.diagnostics();
            let settled_commands_changed = backend
                .command_facet_mut()
                .is_some_and(|facet| facet.take_commands_changed());
            let settled_commands = if settled_commands_changed {
                let commands = match backend.command_facet_mut() {
                    Some(facet) => facet.list_commands(&shared.session_id).await,
                    None => Ok(Vec::new()),
                };
                Some((commands, backend.resource_diagnostics()))
            } else {
                None
            };
            {
                let mut state = shared.state.lock().await;
                if !updates.is_empty()
                    || !content_updates.is_empty()
                    || ui_updates.is_some()
                    || settled_commands.is_some()
                {
                    emit_extension_state_updates_locked(&shared, &mut state, updates).await;
                    emit_extension_content_updates_locked(&shared, &mut state, content_updates)
                        .await;
                    emit_ui_descriptor_updates_locked(
                        &shared,
                        &mut state,
                        runtime.extension_ui.as_ref(),
                        ui_updates,
                    )
                    .await;
                    if let Some((commands, diagnostics)) = settled_commands {
                        if let Ok(commands) = commands {
                            state.commands = Some(commands);
                        }
                        state.resource_diagnostics = Some(diagnostics);
                        shared
                            .emit_locked(&mut state, SessionEvent::CommandsChanged)
                            .await;
                    }
                }
                emit_themes_if_changed_locked(&shared, &mut state, settled_themes).await;
                emit_diagnostics_if_changed_locked(&shared, &mut state, settled_diagnostics).await;
            }
        }
    }
    drop(backend);
}

async fn emit_translated(
    shared: &Arc<RuntimeShared>,
    translator: &mut Translator,
    turn_id: &str,
    envelope: &loom_core::AgentEventEnvelope,
) {
    let event = &envelope.event;
    if matches!(event, AgentEvent::AgentEnd { .. }) {
        // Clear steer acceptance before emitting the terminal events; outbound
        // backpressure may keep the task (and active slot) alive afterwards.
        let mut state = shared.state.lock().await;
        if let Some(active) = state.active.as_mut()
            && active.turn_id == turn_id
        {
            active.accepting_steer = false;
        }
    } else if matches!(event, AgentEvent::TurnStart { turn } if *turn > 1)
        || matches!(event, AgentEvent::MessageStart { message } if message.role == Role::Assistant)
        || matches!(event, AgentEvent::MessageEnd { message } if message.role == Role::User)
    {
        let mut state = shared.state.lock().await;
        if state.reconcile_queued_steers() {
            shared.emit_queued_inputs_locked(&mut state).await;
        }
    }
    let has_authoritative = !envelope.execution.session_id.is_empty();
    for protocol_event in translator.translate(event) {
        if has_authoritative {
            shared
                .emit_with_envelope(
                    protocol_event,
                    envelope.execution.clone(),
                    envelope.frame.clone(),
                )
                .await;
        } else {
            shared.emit(protocol_event).await;
        }
    }
    shared.flush_context_events().await;
}

pub(crate) fn remove_matching_pending_user_message(
    pending: &mut Vec<PendingUserMessage>,
    input: &AgentInput,
) {
    let target = input.to_user_message();
    if let Some(pos) = pending
        .iter()
        .position(|entry| !entry.entry_backed && messages_match(&entry.message, &target))
    {
        pending.remove(pos);
    }
}

#[cfg(test)]
#[path = "turn_unit_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "turn_tests.rs"]
mod wake_tests;
