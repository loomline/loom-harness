use std::sync::Arc;

use loom_core::AgentInput;
use loom_protocol::SessionEventParams;
use loom_protocol::jsonrpc::{Notification, Request, RequestId, Response, RpcError};
use loom_protocol::methods;
use loom_protocol::params::{
    SessionContinueParams, SessionLoadParams, SessionResumeParams, SessionSubscribeParams,
    SessionUnsubscribeParams,
};
use loom_protocol::results::{
    SessionContinueResult, SessionLoadResult, SessionSubscribeResult, SessionUnsubscribeResult,
};
use serde_json::Value;
use uuid::Uuid;

use super::{load_or_get, load_or_get_with_cwd};
use crate::error::{internal_error, map_session_error, map_store_error};
use crate::handlers::{parse_params, to_value};
use crate::ownership::check_expected_revision;
use crate::runtime::{ActiveTurnState, RuntimeState};
use crate::server::{ConnectionState, Outbound};
use crate::turn::{ActivateTurnArgs, activate_turn_locked};

pub(in crate::handlers) async fn load(
    state: &Arc<ConnectionState>,
    request: &Request,
    request_id: RequestId,
) {
    if let Err(error) = try_load(state, request, &request_id).await {
        state.send_error(request_id, error).await;
    }
}

async fn collect_pending_child_interactions(
    state: &ConnectionState,
    parent_session_id: &str,
) -> Vec<loom_core::PendingInteraction> {
    let children = state.ownership.child_shareds_for_parent(parent_session_id);
    let mut out = Vec::new();
    for child in children {
        let Ok(child_session) = child.store.load(&child.session_id) else {
            continue;
        };
        let Ok(pending) = loom_session::pending_interactions(&child_session) else {
            continue;
        };
        for interaction in pending {
            let interaction = if interaction.session_id.is_none() {
                interaction.with_session_id(&child.session_id)
            } else {
                interaction
            };
            let interaction = if interaction.parent_session_id.is_none() {
                interaction.with_parent_session_id(parent_session_id)
            } else {
                interaction
            };
            out.push(interaction);
        }
    }
    out
}

fn merge_child_pending_interactions(
    snapshot: &mut loom_protocol::Snapshot,
    child_pending: Vec<loom_core::PendingInteraction>,
) {
    for interaction in child_pending {
        if !snapshot
            .pending_interactions
            .iter()
            .any(|existing| existing.id == interaction.id)
        {
            snapshot.pending_interactions.push(interaction);
        }
    }
}

async fn try_load(
    state: &Arc<ConnectionState>,
    request: &Request,
    request_id: &RequestId,
) -> Result<(), RpcError> {
    let params: SessionLoadParams = parse_params(request)?;
    let runtime = load_or_get_with_cwd(state, &params.session_id, params.cwd).await?;
    let pause = runtime.pause_active_turn().await;
    if runtime.is_detached() || runtime.shared.is_unsubscribed() {
        return Err(RpcError::session_not_found(&params.session_id));
    }
    // Register the subscriber before collecting child pending interactions and
    // before building the snapshot so approvals persisted after subscribe
    // registration are either captured below or delivered live.
    if !state.ensure_subscribed_for_runtime(&runtime).await {
        return Err(RpcError::session_not_found(&params.session_id));
    }
    let child_pending = collect_pending_child_interactions(state, &params.session_id).await;
    let mut snapshot = {
        let mut runtime_state = runtime.shared.state.lock().await;
        if runtime.is_detached() || runtime.shared.is_unsubscribed() {
            drop(runtime_state);
            state.detach_subscriber(&params.session_id).await;
            return Err(RpcError::session_not_found(&params.session_id));
        }
        let _ = runtime
            .flush_backend_updates_locked(&mut runtime_state)
            .await;
        runtime
            .snapshot_locked_for_client(&mut runtime_state, &state.extension_ui.capabilities())
            .map_err(map_session_error)?
    };
    merge_child_pending_interactions(&mut snapshot, child_pending);
    let value = to_value(SessionLoadResult { snapshot })?;
    state.send_result(request_id.clone(), value).await;
    drop(pause);
    Ok(())
}

/// Replays journaled events after `after_seq` when the caller's epoch matches
/// and the journal still covers the cursor contiguously; otherwise `None`
/// signals a fresh snapshot.
fn replay_events(
    state: &RuntimeState,
    log_epoch: Option<u64>,
    after_seq: Option<u64>,
) -> Option<Vec<SessionEventParams>> {
    let (Some(epoch), Some(after_seq)) = (log_epoch, after_seq) else {
        return None;
    };
    if epoch != state.log_epoch {
        return None;
    }
    if after_seq > state.seq {
        return None;
    }
    let needed = after_seq.saturating_add(1);
    if needed > state.seq {
        return Some(Vec::new());
    }
    if !covers_contiguously(state, needed) {
        return None;
    }
    Some(
        state
            .journal
            .iter()
            .filter(|params| params.seq > after_seq)
            .cloned()
            .collect(),
    )
}

/// True when every durable seq in `from..=state.seq` is retained in the
/// journal. Transient events carry no durable seq of their own, so coverage is
/// purely over persisted journal events.
fn covers_contiguously(state: &RuntimeState, from: u64) -> bool {
    let mut expected = from;
    for params in &state.journal {
        if params.seq < expected {
            continue;
        }
        if params.seq != expected {
            return false;
        }
        expected += 1;
    }
    expected > state.seq
}

pub(in crate::handlers) async fn subscribe(
    state: &Arc<ConnectionState>,
    request: &Request,
    request_id: RequestId,
    resume: bool,
) {
    if let Err(error) = try_subscribe(state, request, &request_id, resume).await {
        state.send_error(request_id, error).await;
    }
}

async fn try_subscribe(
    state: &Arc<ConnectionState>,
    request: &Request,
    request_id: &RequestId,
    resume: bool,
) -> Result<(), RpcError> {
    let (session_id, after_seq, log_epoch) = if resume {
        let params: SessionResumeParams = parse_params(request)?;
        (
            params.session_id,
            Some(params.after_seq),
            Some(params.log_epoch),
        )
    } else {
        let params: SessionSubscribeParams = parse_params(request)?;
        (params.session_id, params.after_seq, params.log_epoch)
    };
    let runtime = load_or_get(state, &session_id).await?;
    let shared = runtime.shared.clone();
    // Pause the active turn (draining its queued events first), attach this
    // connection, collect pending child interactions while no parent state lock
    // is held, then flush pending backend updates and take the snapshot so no
    // child approval persisted after subscribe registration or parent
    // message_end can be missed or duplicated.
    let pause = runtime.pause_active_turn().await;
    if runtime.is_detached() || shared.is_unsubscribed() {
        return Err(RpcError::session_not_found(&session_id));
    }
    if !state.ensure_subscribed_for_runtime(&runtime).await {
        return Err(RpcError::session_not_found(&session_id));
    }
    let child_pending = collect_pending_child_interactions(state, &session_id).await;
    let mut runtime_state = shared.state.lock().await;
    if runtime.is_detached() || shared.is_unsubscribed() {
        drop(runtime_state);
        state.detach_subscriber(&session_id).await;
        return Err(RpcError::session_not_found(&session_id));
    }
    let _ = runtime
        .flush_backend_updates_locked(&mut runtime_state)
        .await;
    let mut snapshot = runtime
        .snapshot_locked_for_client(&mut runtime_state, &state.extension_ui.capabilities())
        .map_err(map_session_error)?;
    merge_child_pending_interactions(&mut snapshot, child_pending);
    let replay = replay_events(&runtime_state, log_epoch, after_seq);
    let mut replayed = replay.is_some();
    let mut replay_params = replay.unwrap_or_default();
    if replayed && 1 + replay_params.len() > state.outbound.capacity() {
        // When the subscribe response plus replay tail cannot fit synchronously
        // in the outbound channel, fall back to a snapshot-only response so
        // live events emitted after dropping locks cannot interleave ahead of
        // the replay tail.
        replayed = false;
        replay_params.clear();
    }
    let response_value = serde_json::to_value(SessionSubscribeResult { snapshot, replayed })
        .map_err(|error| {
            internal_error(format!("failed to serialize subscribe result: {error}"))
        })?;
    let mut messages = Vec::with_capacity(1 + replay_params.len());
    messages.push(Outbound::Response(Response::success(
        request_id.clone(),
        response_value,
    )));
    for params in &replay_params {
        let value = serde_json::to_value(params)
            .map_err(|error| internal_error(format!("failed to serialize event: {error}")))?;
        messages.push(Outbound::Notification(
            Notification::new(methods::SESSION_EVENT).with_params(value),
        ));
    }
    // Enqueue the response and replay tail synchronously while holding the
    // pause and state locks so healthy clients observe strict ordering with no
    // gap; if the outbound queue fills, drop both locks before awaiting so a
    // slow reader never stalls the active turn or RPCs like `session/cancel`.
    let mut pending = messages.into_iter();
    let mut blocked = None;
    if !state.outbound_close_token().is_cancelled() {
        for message in pending.by_ref() {
            match state.outbound.try_send(message) {
                Ok(()) => {}
                Err(tokio::sync::mpsc::error::TrySendError::Full(unsent)) => {
                    blocked = Some(unsent);
                    break;
                }
                Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                    break;
                }
            }
        }
    }
    drop(runtime_state);
    drop(pause);
    if let Some(unsent) = blocked {
        state.send_outbound(unsent).await;
        for message in pending {
            state.send_outbound(message).await;
        }
    }
    Ok(())
}

pub(in crate::handlers) async fn unsubscribe(
    state: &Arc<ConnectionState>,
    request: &Request,
) -> Result<Value, RpcError> {
    let params: SessionUnsubscribeParams = parse_params(request)?;
    // Acquire `owners` before checking subscriber counts and detaching so two
    // concurrent unsubscribes from the last two subscribers cannot both take
    // the fast path and orphan the runtime. Lock order: `owners` ->
    // `subscriptions` -> `shared.state`.
    let (runtime, is_parent_hosted_child) = {
        let mut sessions = state.ownership.lock_owners().await;
        let sub_id = state
            .subscriptions
            .lock()
            .await
            .get(&params.session_id)
            .copied();
        let Some(sub_id) = sub_id else {
            // Strict connection-scoped semantics: never mutate or tear down a
            // 0-subscriber runtime (cold-loaded or in GracePeriod/KeepAlive) for a
            // connection that does not hold a subscription to it.
            return to_value(SessionUnsubscribeResult {
                session_id: params.session_id,
                unsubscribed: false,
            });
        };
        if !state.ownership.has_subscriber(&params.session_id, sub_id) {
            state.subscriptions.lock().await.remove(&params.session_id);
            let remaining = state
                .ownership
                .remove_subscriber(&params.session_id, sub_id);
            if remaining > 0
                && let Some(rt) = sessions.get(&params.session_id)
            {
                state
                    .ownership
                    .sync_runtime_ui_capabilities_for(&params.session_id, rt);
            }
            return to_value(SessionUnsubscribeResult {
                session_id: params.session_id,
                unsubscribed: false,
            });
        }
        if state
            .ownership
            .has_other_subscribers(&params.session_id, Some(sub_id))
        {
            state.subscriptions.lock().await.remove(&params.session_id);
            let remaining = state
                .ownership
                .remove_subscriber(&params.session_id, sub_id);
            if remaining > 0
                && let Some(rt) = sessions.get(&params.session_id)
            {
                state
                    .ownership
                    .sync_runtime_ui_capabilities_for(&params.session_id, rt);
            }
            return to_value(SessionUnsubscribeResult {
                session_id: params.session_id,
                unsubscribed: true,
            });
        }
        let Some(runtime) = sessions.get(&params.session_id).cloned() else {
            state.subscriptions.lock().await.remove(&params.session_id);
            state
                .ownership
                .remove_subscriber(&params.session_id, sub_id);
            return to_value(SessionUnsubscribeResult {
                session_id: params.session_id,
                unsubscribed: false,
            });
        };
        let is_parent_hosted_child = state
            .ownership
            .get_child_shared(&params.session_id)
            .await
            .is_some_and(|child_shared| Arc::ptr_eq(&child_shared, &runtime.shared));
        {
            let mut runtime_state = runtime.shared.state.lock().await;
            if runtime_state.active.is_some() {
                return Err(RpcError::invalid_state(
                    "cannot unsubscribe while a turn is running; cancel it or keep the session registered first",
                ));
            }
            if runtime_state.compacting {
                return Err(RpcError::invalid_state(
                    "cannot unsubscribe while compaction is in progress",
                ));
            }
            if runtime_state.branch_op_cancel.is_some() {
                return Err(RpcError::invalid_state(
                    "cannot unsubscribe while switching leaf or forking",
                ));
            }
            runtime_state.follow_ups.clear();
            runtime_state.clear_tracked_follow_ups();
            runtime.shared.sync_user_input_pending(&runtime_state);
            runtime.mark_detached();
            // Keep parent-hosted `child_shared` live so closing a standalone
            // child tab does not break the parent broker's approvals/events.
            if !is_parent_hosted_child {
                runtime.shared.mark_unsubscribed();
            }
            sessions.remove(&params.session_id);
        }
        state.subscriptions.lock().await.remove(&params.session_id);
        state
            .ownership
            .remove_subscriber(&params.session_id, sub_id);
        (runtime, is_parent_hosted_child)
    };
    // Close pending extension UI directly on the unsubscribing connection
    // without broadcasting through `ownership` so a concurrently created
    // runtime for the same `session_id` never receives stale close events.
    if let Some(ui) = &runtime.extension_ui {
        ui.close_session_direct(
            &params.session_id,
            "unsubscribed",
            &state.outbound,
            &state.outbound_close_token(),
            state
                .extension_ui
                .capabilities()
                .supports_interactive_modal(),
        )
        .await;
    }
    {
        let mut uploads = state.uploads.lock().await;
        crate::attachments::remove_session_uploads(&mut uploads, &params.session_id);
    }
    if !is_parent_hosted_child {
        runtime.shared.close_journal();
    }
    {
        let mut backend = runtime.backend.lock().await;
        backend.shutdown().await;
    }
    to_value(SessionUnsubscribeResult {
        session_id: params.session_id,
        unsubscribed: true,
    })
}

/// Explicit continuation (`session/continue`): starts a new `invocation_id`
/// linked to any prior abandoned invocation, optionally injecting a recovery note.
pub(in crate::handlers) async fn continue_work(
    state: &Arc<ConnectionState>,
    request: &Request,
) -> Result<Value, RpcError> {
    let params: SessionContinueParams = parse_params(request)?;
    let runtime = load_or_get(state, &params.session_id).await?;
    super::super::subsession::ensure_mutable(&runtime)?;
    let shared = runtime.shared.clone();
    {
        let runtime_state = shared.state.lock().await;
        if shared.is_deleted() || shared.is_deleting() || shared.is_unsubscribed() {
            return Err(RpcError::session_not_found(&params.session_id));
        }
        if let Some(key) = params.client_request_id.as_deref()
            && let Some(cached) = runtime_state
                .idempotency
                .get(methods::SESSION_CONTINUE, key)
        {
            return Ok(cached);
        }
        if runtime_state.active.is_some()
            || runtime_state.compacting
            || runtime_state.branch_op_cancel.is_some()
        {
            return Err(RpcError::invalid_state(
                "cannot continue while an invocation, compaction, or branch operation is already active",
            ));
        }
    }
    state.ensure_subscribed(&params.session_id).await;
    // Acquire the backend lock before state to preserve lock ordering and
    // recheck killed/non-interactive state under contention before clearing
    // `pause_reason` or activating a continuation turn.
    let backend = runtime.backend.lock().await;
    super::super::subsession::ensure_mutable_locked(&runtime, backend.as_ref())?;
    let mut runtime_state = shared.state.lock().await;
    if shared.is_deleted() || shared.is_deleting() || shared.is_unsubscribed() {
        return Err(RpcError::session_not_found(&params.session_id));
    }
    if let Some(key) = params.client_request_id.as_deref()
        && let Some(cached) = runtime_state
            .idempotency
            .get(methods::SESSION_CONTINUE, key)
    {
        return Ok(cached);
    }
    check_expected_revision(
        shared.store.as_ref(),
        &params.session_id,
        params.expected_revision,
    )?;
    if runtime_state.active.is_some()
        || runtime_state.compacting
        || runtime_state.branch_op_cancel.is_some()
    {
        return Err(RpcError::invalid_state(
            "cannot continue while an invocation, compaction, or branch operation is already active",
        ));
    }
    let pause_reason = shared.pause_reason();
    let subsession = shared.subsession_descriptor();
    let status = if pause_reason.is_some() {
        loom_protocol::SessionStatus::Paused
    } else {
        loom_protocol::SessionStatus::Idle
    };
    let session = shared
        .store
        .load(&params.session_id)
        .map_err(map_store_error)?;
    let abandoned = crate::runtime::has_abandoned_invocation(&session);
    let resumable = crate::runtime::is_resumable_state(status, subsession.as_ref(), abandoned);
    if !resumable && pause_reason.is_none() {
        return Err(RpcError::invalid_state(format!(
            "session {} is not resumable",
            params.session_id
        )));
    }
    let parent_invocation_id = runtime_state
        .journal
        .iter()
        .rev()
        .find_map(|event| event.execution.as_ref().map(|e| e.invocation_id.clone()))
        .filter(|id| !id.is_empty());
    let invocation_id = Uuid::new_v4().simple().to_string();
    let note = params.recovery_note.unwrap_or_else(|| {
        "Previous execution was interrupted. Inspect current state before repeating any action that may already have completed.".to_string()
    });
    let input = AgentInput::text(note);
    let active = ActiveTurnState::new(invocation_id.clone(), false);
    let cancel = active.cancel.clone();
    let index = active.index.clone();
    runtime_state.active = Some(active);
    shared.set_pause_reason(None);
    shared.sync_user_input_pending(&runtime_state);
    drop(backend);
    let result_value = to_value(SessionContinueResult {
        session_id: params.session_id,
        invocation_id: invocation_id.clone(),
        parent_invocation_id,
    })?;
    if let Some(key) = params.client_request_id {
        runtime_state
            .idempotency
            .insert(methods::SESSION_CONTINUE, key, result_value.clone());
    }
    activate_turn_locked(
        &runtime,
        &mut runtime_state,
        ActivateTurnArgs {
            turn_id: invocation_id,
            input,
            cancel,
            index,
            wake: false,
            entry_backed: false,
        },
    )
    .await;
    Ok(result_value)
}
