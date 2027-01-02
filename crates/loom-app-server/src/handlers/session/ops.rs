use std::sync::Arc;

use loom_core::{
    AgentInput, CancellationToken, CompactionOutcome, CompactionTrigger, ContentBlock, ErrorKind,
    LoomError, MediaSource,
};
use loom_protocol::SessionEvent;
use loom_protocol::error_codes;
use loom_protocol::jsonrpc::{Request, RequestId, RpcError};
use loom_protocol::methods;
use loom_protocol::params::{
    PromptContent, SessionCancelParams, SessionCompactParams, SessionDequeueInputParams,
    SessionPromptParams, StreamingBehavior,
};
use loom_protocol::results::{
    CancelStatus, CompactStatus, SessionCancelResult, SessionCompactResult,
    SessionDequeueInputResult, SessionPromptResult,
};
use serde_json::Value;
use uuid::Uuid;

use super::get_registered;
use crate::backend::SubsessionControl;
use crate::error::map_loom_error;
use crate::handlers::{parse_params, to_value};
use crate::ownership::{SubsessionClaim, SubsessionLookup, check_expected_revision};
use crate::runtime::{
    ActiveTurnState, QueuedTurn, SessionRuntime, apply_context_info, merge_runtime_info_identity,
};
use crate::server::ConnectionState;
use crate::turn::{ActivateTurnArgs, activate_turn_locked};

fn map_subsession_error(session_id: &str, error: loom_core::LoomError) -> RpcError {
    if error
        .details
        .as_ref()
        .and_then(|details| details.get("reason"))
        .and_then(Value::as_str)
        == Some("session_killed")
    {
        return crate::error::session_killed_error(session_id);
    }
    map_loom_error(error, error_codes::INTERNAL_ERROR)
}

async fn resolve_explicit_parent_control(
    state: &Arc<ConnectionState>,
    parent_id: &str,
    child_id: &str,
) -> Result<(Arc<SessionRuntime>, Arc<dyn SubsessionControl>), RpcError> {
    if parent_id == child_id {
        return Err(RpcError::invalid_params(
            "parent_session_id must differ from session_id",
        ));
    }
    let parent_runtime = get_registered(state, parent_id)
        .await
        .ok_or_else(|| RpcError::session_not_found(child_id))?;
    if parent_runtime.shared.is_deleted()
        || parent_runtime.shared.is_deleting()
        || parent_runtime.shared.is_unsubscribed()
    {
        return Err(RpcError::session_not_found(child_id));
    }
    let control = parent_runtime
        .shared
        .subsession_control()
        .ok_or_else(|| RpcError::session_not_found(child_id))?;
    if !control.owns_subsession(child_id) {
        return Err(RpcError::session_not_found(child_id));
    }
    Ok((parent_runtime, control))
}

async fn find_subsession_control(
    state: &Arc<ConnectionState>,
    child_id: &str,
) -> Option<(Arc<SessionRuntime>, Arc<dyn SubsessionControl>)> {
    let runtimes = state.ownership.all_runtimes().await;
    for runtime in runtimes {
        if runtime.shared.is_deleted()
            || runtime.shared.is_deleting()
            || runtime.shared.is_unsubscribed()
            || runtime.shared.session_id == child_id
        {
            continue;
        }
        if let Some(control) = runtime.shared.subsession_control()
            && control.owns_subsession(child_id)
        {
            return Some((runtime, control));
        }
    }
    None
}

async fn build_prompt_input(
    state: &Arc<ConnectionState>,
    session_id: &str,
    parent_session_id: Option<&str>,
    content: &[PromptContent],
) -> Result<AgentInput, RpcError> {
    let mut blocks = Vec::with_capacity(content.len());
    for item in content {
        match item {
            PromptContent::Text { text } => blocks.push(ContentBlock::Text { text: text.clone() }),
            PromptContent::Attachment { attachment } => {
                if !state.config.capabilities.attachments {
                    return Err(RpcError::invalid_params("attachments are not supported"));
                }
                if !state.config.capabilities.media.contains(&attachment.kind) {
                    return Err(RpcError::unsupported_media(format!(
                        "media kind is not supported: {:?}",
                        attachment.kind
                    )));
                }
                if let Some(ref_sha) = attachment.artifact_ref.sha256.as_deref()
                    && !ref_sha.eq_ignore_ascii_case(&attachment.sha256)
                {
                    return Err(RpcError::attachment_error(
                        "attachment sha256 does not match artifact ref",
                    ));
                }
                if !state.ownership.is_attachment_authorized(
                    &attachment.artifact_ref.id,
                    &attachment.sha256,
                    session_id,
                    parent_session_id,
                ) {
                    return Err(RpcError::attachment_error(format!(
                        "attachment {} does not belong to session {session_id}",
                        attachment.artifact_ref.id
                    )));
                }
                state
                    .config
                    .blob_store
                    .read(&attachment.artifact_ref, 0, 0)
                    .await
                    .map_err(|error| match error.kind {
                        ErrorKind::NotFound => RpcError::attachment_error(format!(
                            "attachment blob not found: {}",
                            attachment.artifact_ref.id
                        )),
                        _ => RpcError::attachment_error(format!(
                            "failed to read attachment blob: {}",
                            error.message
                        )),
                    })?;
                blocks.push(ContentBlock::Media {
                    kind: attachment.kind,
                    media_type: attachment.media_type.clone(),
                    source: MediaSource::Artifact(attachment.artifact_ref.clone()),
                    name: Some(attachment.name.clone()),
                });
            }
        }
    }
    Ok(AgentInput::new(blocks))
}

struct SubsessionRouteGuard(tokio::sync::watch::Sender<usize>);

impl SubsessionRouteGuard {
    fn enter(tx: &tokio::sync::watch::Sender<usize>) -> Self {
        tx.send_modify(|n| *n += 1);
        Self(tx.clone())
    }
}

impl Drop for SubsessionRouteGuard {
    fn drop(&mut self) {
        self.0.send_modify(|n| *n = n.saturating_sub(1));
    }
}

async fn prompt_via_subsession_control(
    state: &Arc<ConnectionState>,
    request_id: &RequestId,
    params: SessionPromptParams,
    parent_runtime: Arc<SessionRuntime>,
    control: Arc<dyn SubsessionControl>,
) -> Result<(), RpcError> {
    let input = build_prompt_input(
        state,
        &params.session_id,
        Some(parent_runtime.shared.session_id.as_str()),
        &params.content,
    )
    .await?;
    let value =
        prompt_via_subsession_control_with_input(params, parent_runtime, control, input).await?;
    state.send_result(request_id.clone(), value).await;
    Ok(())
}

async fn await_subsession_wait(
    mut rx: tokio::sync::watch::Receiver<Option<Result<Value, RpcError>>>,
) -> Option<Result<Value, RpcError>> {
    loop {
        let observed = rx.borrow_and_update().clone();
        match observed {
            Some(result) => return Some(result),
            None => {
                if rx.changed().await.is_err() {
                    return None;
                }
            }
        }
    }
}

async fn prompt_via_subsession_control_with_input(
    params: SessionPromptParams,
    parent_runtime: Arc<SessionRuntime>,
    control: Arc<dyn SubsessionControl>,
    input: AgentInput,
) -> Result<Value, RpcError> {
    let guard = if let Some(client_request_id) = params.client_request_id.clone() {
        let key = (params.session_id.clone(), client_request_id);
        loop {
            match parent_runtime
                .shared
                .subsession_idempotency
                .claim(key.clone())
            {
                SubsessionClaim::Cached(cached) => {
                    return Ok(cached);
                }
                SubsessionClaim::Wait(rx) => {
                    if let Some(result) = await_subsession_wait(rx).await {
                        return result;
                    }
                }
                SubsessionClaim::Leader(guard) => break Some(guard),
            }
        }
    } else {
        None
    };

    if parent_runtime.shared.is_deleted()
        || parent_runtime.shared.is_deleting()
        || parent_runtime.shared.is_unsubscribed()
    {
        let err = RpcError::session_not_found(&params.session_id);
        if let Some(guard) = guard {
            guard.complete_err(err.clone());
        }
        return Err(err);
    }
    if parent_runtime
        .shared
        .child_subsession_descriptors()
        .iter()
        .any(|desc| desc.child_session_id == params.session_id && !desc.interactive)
    {
        let err = crate::error::session_non_interactive_error(&params.session_id);
        if let Some(guard) = guard {
            guard.complete_err(err.clone());
        }
        return Err(err);
    }
    if params.expected_revision.is_some()
        && let Err(err) = check_expected_revision(
            parent_runtime.shared.store.as_ref(),
            &params.session_id,
            params.expected_revision,
        )
    {
        if let Some(guard) = guard {
            guard.complete_err(err.clone());
        }
        return Err(err);
    }
    let result = match control
        .prompt_subsession(&params.session_id, input, params.streaming_behavior)
        .await
    {
        Ok(result) => result,
        Err(error) => {
            let rpc_err = map_subsession_error(&params.session_id, error);
            if let Some(guard) = guard {
                guard.complete_err(rpc_err.clone());
            }
            return Err(rpc_err);
        }
    };
    let value = match to_value(result) {
        Ok(value) => value,
        Err(err) => {
            if let Some(guard) = guard {
                guard.complete_err(err.clone());
            }
            return Err(err);
        }
    };
    if let Some(guard) = guard {
        guard.complete_ok(value.clone());
    }
    Ok(value)
}

async fn cancel_child_resources(state: &Arc<ConnectionState>, child_id: &str) {
    if let Some(child_runtime) = get_registered(state, child_id).await {
        if let Some(ui) = &child_runtime.extension_ui {
            ui.close_session(child_id, "cancelled").await;
        }
        let _ = crate::broker::resolve_all_pending(&child_runtime.shared, "cancelled").await;
    }
    if let Some(child_shared) = state.ownership.get_child_shared(child_id).await {
        let _ = crate::broker::resolve_all_pending(&child_shared, "cancelled").await;
    }
}

pub(in crate::handlers) async fn prompt(
    state: &Arc<ConnectionState>,
    request: &Request,
    request_id: RequestId,
) {
    if let Err(error) = try_prompt(state, request, &request_id).await {
        state.send_error(request_id, error).await;
    }
}

async fn try_prompt(
    state: &Arc<ConnectionState>,
    request: &Request,
    request_id: &RequestId,
) -> Result<(), RpcError> {
    let params: SessionPromptParams = parse_params(request)?;
    if params.content.is_empty() {
        return Err(RpcError::invalid_params("content must not be empty"));
    }
    if params.streaming_behavior == StreamingBehavior::Steer && !state.config.capabilities.steering
    {
        return Err(RpcError::invalid_params("steering is not supported"));
    }
    // Resolve the target before touching attachment blobs so an unregistered
    // session is reported as session_not_found even with a missing blob.
    if let Some(parent_id) = params.parent_session_id.as_deref() {
        let (parent_runtime, control) =
            resolve_explicit_parent_control(state, parent_id, &params.session_id).await?;
        return prompt_via_subsession_control(state, request_id, params, parent_runtime, control)
            .await;
    }
    let Some(runtime) = get_registered(state, &params.session_id).await else {
        let (parent_runtime, control) = find_subsession_control(state, &params.session_id)
            .await
            .ok_or_else(|| RpcError::session_not_found(&params.session_id))?;
        return prompt_via_subsession_control(state, request_id, params, parent_runtime, control)
            .await;
    };
    let subsession_control = find_subsession_control(state, &params.session_id).await;
    super::super::subsession::ensure_mutable(&runtime)?;
    let input = build_prompt_input(
        state,
        &params.session_id,
        runtime.shared.parent_session_id().as_deref(),
        &params.content,
    )
    .await?;
    let shared = runtime.shared.clone();
    // Hold the runtime state lock across the routing decision, response,
    // user-message events, and turn activation so wrapper routing and
    // standalone turns stay atomic and steer events precede agent events.
    let mut runtime_state = loop {
        let mut runtime_state = shared.state.lock().await;
        if shared.is_deleted() || shared.is_deleting() || shared.is_unsubscribed() {
            return Err(RpcError::session_not_found(&params.session_id));
        }
        if shared.is_killed() {
            return Err(crate::error::session_killed_error(&params.session_id));
        }
        if super::super::subsession::is_non_interactive_child(&runtime) {
            return Err(crate::error::session_non_interactive_error(
                &params.session_id,
            ));
        }
        if let Some(key) = params.client_request_id.as_deref() {
            if let Some(cached) = runtime_state.idempotency.get(methods::SESSION_PROMPT, key) {
                state.send_result(request_id.clone(), cached).await;
                return Ok(());
            }
            if let Some((parent_runtime, _)) = subsession_control.as_ref() {
                match parent_runtime
                    .shared
                    .subsession_idempotency
                    .lookup(&params.session_id, key)
                {
                    SubsessionLookup::Cached(cached) => {
                        runtime_state.idempotency.insert(
                            methods::SESSION_PROMPT,
                            key.to_string(),
                            cached.clone(),
                        );
                        state.send_result(request_id.clone(), cached).await;
                        return Ok(());
                    }
                    SubsessionLookup::Wait(rx) => {
                        let route_guard =
                            SubsessionRouteGuard::enter(&shared.routing_to_subsession);
                        let key = key.to_string();
                        drop(runtime_state);
                        let waited = await_subsession_wait(rx).await;
                        match waited {
                            Some(Ok(value)) => {
                                {
                                    let mut runtime_state = shared.state.lock().await;
                                    runtime_state.idempotency.insert(
                                        methods::SESSION_PROMPT,
                                        key,
                                        value.clone(),
                                    );
                                }
                                drop(route_guard);
                                state.send_result(request_id.clone(), value).await;
                                return Ok(());
                            }
                            Some(Err(err)) => {
                                drop(route_guard);
                                return Err(err);
                            }
                            None => {
                                drop(route_guard);
                                continue;
                            }
                        }
                    }
                    SubsessionLookup::Missing => {}
                }
            }
        }
        if runtime_state.compacting {
            return Err(RpcError::invalid_state(
                "cannot prompt while compaction is in progress",
            ));
        }
        if runtime_state.branch_op_cancel.is_some() {
            return Err(RpcError::invalid_state(
                "cannot prompt while switching leaf or forking",
            ));
        }
        if runtime_state.active.is_none() {
            if let Some((parent_runtime, control)) = subsession_control.as_ref()
                && control.is_subsession_running(&params.session_id)
            {
                let route_guard = SubsessionRouteGuard::enter(&shared.routing_to_subsession);
                let client_request_id = params.client_request_id.clone();
                drop(runtime_state);
                let value = prompt_via_subsession_control_with_input(
                    params,
                    parent_runtime.clone(),
                    control.clone(),
                    input,
                )
                .await?;
                if let Some(key) = client_request_id {
                    let mut runtime_state = shared.state.lock().await;
                    runtime_state
                        .idempotency
                        .insert(methods::SESSION_PROMPT, key, value.clone());
                }
                drop(route_guard);
                state.send_result(request_id.clone(), value).await;
                return Ok(());
            }
            if *shared.routing_to_subsession.borrow() > 0 {
                let mut rx = shared.routing_to_subsession.subscribe();
                drop(runtime_state);
                let _ = rx.wait_for(|n| *n == 0).await;
                continue;
            }
        }
        break runtime_state;
    };
    check_expected_revision(
        shared.store.as_ref(),
        &params.session_id,
        params.expected_revision,
    )?;
    if runtime_state.active.is_none() {
        let turn_id = Uuid::new_v4().simple().to_string();
        let active = ActiveTurnState::new(turn_id.clone(), false);
        let cancel = active.cancel.clone();
        let index = active.index.clone();
        runtime_state.active = Some(active);
        shared.sync_user_input_pending(&runtime_state);
        let value = serde_json::to_value(SessionPromptResult {
            turn_id: Some(turn_id.clone()),
            queued: false,
        })
        .expect("session prompt result serializes");
        if let Some(key) = params.client_request_id {
            runtime_state
                .idempotency
                .insert(methods::SESSION_PROMPT, key, value.clone());
        }
        state.send_result(request_id.clone(), value).await;
        activate_turn_locked(
            &runtime,
            &mut runtime_state,
            ActivateTurnArgs {
                turn_id,
                input,
                cancel,
                index,
                wake: false,
                entry_backed: false,
            },
        )
        .await;
    } else if params.streaming_behavior == StreamingBehavior::Steer
        && runtime_state
            .active
            .as_ref()
            .is_some_and(|active| active.accepting_steer)
    {
        let turn_id = runtime_state
            .active
            .as_ref()
            .expect("active turn checked")
            .turn_id
            .clone();
        let created_at_ms = crate::runtime::now_unix_ms();
        let (accepted, pre_attach, backend_steer_id) = {
            let active = runtime_state.active.as_mut().expect("active turn checked");
            match active.steer.as_ref() {
                Some(steer) => {
                    let (ok, steer_id) = steer.steer_with_id(input.clone());
                    if ok {
                        (true, false, steer_id)
                    } else {
                        active.accepting_steer = false;
                        (false, false, None)
                    }
                }
                None => {
                    active.pending_steers.push(input.clone());
                    (true, true, None)
                }
            }
        };
        if accepted {
            if pre_attach {
                runtime_state.enqueue_tracked_pre_attach_steer(input.clone(), created_at_ms);
            } else {
                runtime_state.enqueue_tracked_steer(input.clone(), backend_steer_id, created_at_ms);
            }
            let value = serde_json::to_value(SessionPromptResult {
                turn_id: Some(turn_id.clone()),
                queued: true,
            })
            .expect("session prompt result serializes");
            if let Some(key) = params.client_request_id {
                runtime_state
                    .idempotency
                    .insert(methods::SESSION_PROMPT, key, value.clone());
            }
            state.send_result(request_id.clone(), value).await;
            shared.emit_queued_inputs_locked(&mut runtime_state).await;
        } else {
            let follow_up_id = Uuid::new_v4().simple().to_string();
            runtime_state.enqueue_tracked_follow_up(
                follow_up_id.clone(),
                input.clone(),
                created_at_ms,
            );
            runtime_state.follow_ups.push_back(QueuedTurn {
                turn_id: follow_up_id.clone(),
                input,
                wake: false,
                entry_backed: false,
            });
            let value = serde_json::to_value(SessionPromptResult {
                turn_id: Some(follow_up_id),
                queued: true,
            })
            .expect("session prompt result serializes");
            if let Some(key) = params.client_request_id {
                runtime_state
                    .idempotency
                    .insert(methods::SESSION_PROMPT, key, value.clone());
            }
            state.send_result(request_id.clone(), value).await;
            shared.emit_queued_inputs_locked(&mut runtime_state).await;
        }
        shared.sync_user_input_pending(&runtime_state);
    } else {
        let turn_id = Uuid::new_v4().simple().to_string();
        let created_at_ms = crate::runtime::now_unix_ms();
        runtime_state.enqueue_tracked_follow_up(turn_id.clone(), input.clone(), created_at_ms);
        runtime_state.follow_ups.push_back(QueuedTurn {
            turn_id: turn_id.clone(),
            input,
            wake: false,
            entry_backed: false,
        });
        shared.sync_user_input_pending(&runtime_state);
        let value = serde_json::to_value(SessionPromptResult {
            turn_id: Some(turn_id),
            queued: true,
        })
        .expect("session prompt result serializes");
        if let Some(key) = params.client_request_id {
            runtime_state
                .idempotency
                .insert(methods::SESSION_PROMPT, key, value.clone());
        }
        state.send_result(request_id.clone(), value).await;
        shared.emit_queued_inputs_locked(&mut runtime_state).await;
    }
    drop(runtime_state);
    Ok(())
}

pub(in crate::handlers) async fn dequeue_input(
    state: &Arc<ConnectionState>,
    request: &Request,
) -> Result<Value, RpcError> {
    let params: SessionDequeueInputParams = parse_params(request)?;
    let runtime = get_registered(state, &params.session_id)
        .await
        .ok_or_else(|| RpcError::session_not_found(&params.session_id))?;
    super::super::subsession::ensure_mutable(&runtime)?;
    let shared = runtime.shared.clone();
    let mut runtime_state = shared.state.lock().await;
    if shared.is_deleted() || shared.is_deleting() || shared.is_unsubscribed() {
        return Err(RpcError::session_not_found(&params.session_id));
    }
    if shared.is_killed() {
        return Err(crate::error::session_killed_error(&params.session_id));
    }
    if super::super::subsession::is_non_interactive_child(&runtime) {
        return Err(crate::error::session_non_interactive_error(
            &params.session_id,
        ));
    }
    let (removed, changed) = runtime_state.dequeue_input(&params.input_id);
    if changed {
        shared.sync_user_input_pending(&runtime_state);
        shared.emit_queued_inputs_locked(&mut runtime_state).await;
    }
    to_value(SessionDequeueInputResult { removed })
}

pub(in crate::handlers) async fn cancel(
    state: &Arc<ConnectionState>,
    request: &Request,
) -> Result<Value, RpcError> {
    let params: SessionCancelParams = parse_params(request)?;
    if let Some(parent_id) = params.parent_session_id.as_deref() {
        let (_parent_runtime, control) =
            resolve_explicit_parent_control(state, parent_id, &params.session_id).await?;
        let mut status = control
            .cancel_subsession(&params.session_id)
            .await
            .map_err(|error| map_subsession_error(&params.session_id, error))?;
        if status == CancelStatus::NoActiveTurn
            && let Some(child_runtime) = get_registered(state, &params.session_id).await
        {
            let mut child_state = child_runtime.shared.state.lock().await;
            if !child_runtime.shared.is_unsubscribed() {
                let mut queue_changed = false;
                if !child_state.follow_ups.is_empty() {
                    child_state.follow_ups.clear();
                    queue_changed |= child_state.clear_tracked_follow_ups();
                }
                if let Some(active) = child_state.active.as_mut() {
                    active.accepting_steer = false;
                    active.pending_steers.clear();
                    active.cancel.cancel();
                    queue_changed |= child_state.clear_tracked_steers();
                    status = CancelStatus::Cancelling;
                } else if let Some(compact_cancel) = child_state.compact_cancel.as_ref() {
                    compact_cancel.cancel();
                    status = CancelStatus::Cancelling;
                } else if let Some(branch_op_cancel) = child_state.branch_op_cancel.as_ref() {
                    branch_op_cancel.cancel();
                    status = CancelStatus::Cancelling;
                } else if let Some(command_cancel) = child_state.command_cancel.as_ref() {
                    command_cancel.cancel();
                    status = CancelStatus::Cancelling;
                }
                child_runtime.shared.sync_user_input_pending(&child_state);
                if queue_changed {
                    child_runtime
                        .shared
                        .emit_queued_inputs_locked(&mut child_state)
                        .await;
                }
            }
        }
        if status == CancelStatus::Cancelling {
            cancel_child_resources(state, &params.session_id).await;
        }
        return to_value(SessionCancelResult { status });
    }
    let Some(runtime) = get_registered(state, &params.session_id).await else {
        let (_parent_runtime, control) =
            find_subsession_control(state, &params.session_id)
                .await
                .ok_or_else(|| RpcError::session_not_found(&params.session_id))?;
        let status = control
            .cancel_subsession(&params.session_id)
            .await
            .map_err(|error| map_subsession_error(&params.session_id, error))?;
        if status == CancelStatus::Cancelling {
            cancel_child_resources(state, &params.session_id).await;
        }
        return to_value(SessionCancelResult { status });
    };
    let status = {
        let mut runtime_state = runtime.shared.state.lock().await;
        if runtime.shared.is_unsubscribed() {
            return Err(RpcError::session_not_found(&params.session_id));
        }
        let mut queue_changed = false;
        if !runtime_state.follow_ups.is_empty() {
            runtime_state.follow_ups.clear();
            queue_changed |= runtime_state.clear_tracked_follow_ups();
        }
        let cancelled = if let Some(active) = runtime_state.active.as_mut() {
            active.accepting_steer = false;
            active.pending_steers.clear();
            active.cancel.cancel();
            queue_changed |= runtime_state.clear_tracked_steers();
            Some(CancelStatus::Cancelling)
        } else if let Some(compact_cancel) = runtime_state.compact_cancel.as_ref() {
            compact_cancel.cancel();
            Some(CancelStatus::Cancelling)
        } else if let Some(branch_op_cancel) = runtime_state.branch_op_cancel.as_ref() {
            branch_op_cancel.cancel();
            Some(CancelStatus::Cancelling)
        } else if let Some(command_cancel) = runtime_state.command_cancel.as_ref() {
            command_cancel.cancel();
            Some(CancelStatus::Cancelling)
        } else {
            None
        };
        runtime.shared.sync_user_input_pending(&runtime_state);
        if queue_changed {
            runtime
                .shared
                .emit_queued_inputs_locked(&mut runtime_state)
                .await;
        }
        cancelled
    };
    let status = match status {
        Some(status) => status,
        None => match find_subsession_control(state, &params.session_id).await {
            Some((_parent_runtime, control)) => control
                .cancel_subsession(&params.session_id)
                .await
                .map_err(|error| map_subsession_error(&params.session_id, error))?,
            None => CancelStatus::NoActiveTurn,
        },
    };
    if status == CancelStatus::Cancelling {
        cancel_child_resources(state, &params.session_id).await;
    }
    to_value(SessionCancelResult { status })
}

pub(in crate::handlers) async fn compact(
    state: &Arc<ConnectionState>,
    request: &Request,
) -> Result<Value, RpcError> {
    let params: SessionCompactParams = parse_params(request)?;
    let runtime = get_registered(state, &params.session_id)
        .await
        .ok_or_else(|| RpcError::session_not_found(&params.session_id))?;
    super::super::subsession::ensure_mutable(&runtime)?;
    let shared = runtime.shared.clone();
    let cancel = CancellationToken::new();
    {
        let mut runtime_state = shared.state.lock().await;
        if let Some(key) = params.client_request_id.as_deref()
            && let Some(cached) = runtime_state.idempotency.get(methods::SESSION_COMPACT, key)
        {
            return Ok(cached);
        }
        check_expected_revision(
            shared.store.as_ref(),
            &params.session_id,
            params.expected_revision,
        )?;
        if shared.is_deleted() || shared.is_deleting() || shared.is_unsubscribed() {
            return Err(RpcError::session_not_found(&params.session_id));
        }
        if runtime_state.active.is_some() {
            return Err(RpcError::invalid_state(
                "cannot compact while a turn is running",
            ));
        }
        if runtime_state.compacting {
            return Err(RpcError::invalid_state("compaction already in progress"));
        }
        if runtime_state.command_cancel.is_some() {
            return Err(RpcError::invalid_state(
                "cannot compact while a command is running",
            ));
        }
        if runtime_state.branch_op_cancel.is_some() {
            return Err(RpcError::invalid_state(
                "cannot compact while switching leaf or forking",
            ));
        }
        runtime_state.compacting = true;
        runtime_state.compact_cancel = Some(cancel.clone());
    }
    struct CompactCancelGuard {
        shared: Arc<crate::runtime::RuntimeShared>,
        token: CancellationToken,
        cleared: bool,
    }
    impl CompactCancelGuard {
        fn disarm(&mut self) {
            self.cleared = true;
        }
    }
    impl Drop for CompactCancelGuard {
        fn drop(&mut self) {
            if self.cleared {
                return;
            }
            self.cleared = true;
            if let Ok(mut runtime_state) = self.shared.state.try_lock() {
                if runtime_state
                    .compact_cancel
                    .as_ref()
                    .is_some_and(|existing| existing.same_token(&self.token))
                {
                    runtime_state.compacting = false;
                    runtime_state.compact_cancel = None;
                }
                return;
            }
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                let shared = Arc::clone(&self.shared);
                let token = self.token.clone();
                handle.spawn(async move {
                    let mut runtime_state = shared.state.lock().await;
                    if runtime_state
                        .compact_cancel
                        .as_ref()
                        .is_some_and(|existing| existing.same_token(&token))
                    {
                        runtime_state.compacting = false;
                        runtime_state.compact_cancel = None;
                    }
                });
            }
        }
    }
    let mut cancel_guard = CompactCancelGuard {
        shared: Arc::clone(&shared),
        token: cancel.clone(),
        cleared: false,
    };
    let outcome: Result<CompactStatus, RpcError> = async {
        let mut backend = runtime.backend.lock().await;
        super::super::subsession::ensure_mutable_locked(&runtime, backend.as_ref())?;
        if cancel.is_cancelled() {
            return Err(map_loom_error(
                LoomError::cancel(),
                error_codes::INTERNAL_ERROR,
            ));
        }
        shared
            .emit(SessionEvent::CompactionStart {
                trigger: CompactionTrigger::Manual,
            })
            .await;
        let fallback_tokens_before = backend.context_usage().map(|usage| usage.prompt_tokens);
        match backend
            .compact_with_options(params.instructions.clone(), cancel.clone())
            .await
        {
            Ok(report) => {
                let context_usage = backend.context_usage();
                let context_window = backend.context_window();
                let mut info = backend.session_info();
                apply_context_info(&mut info, context_window, context_usage.clone());
                let (status, outcome) = if report.compacted {
                    (CompactStatus::Compacted, CompactionOutcome::Compacted)
                } else {
                    (CompactStatus::Skipped, CompactionOutcome::Skipped)
                };
                shared
                    .emit(SessionEvent::CompactionEnd {
                        trigger: CompactionTrigger::Manual,
                        outcome,
                        error: None,
                        context: context_usage,
                        tokens_before: report.tokens_before.or(fallback_tokens_before),
                        summary: report.summary,
                    })
                    .await;
                {
                    let mut runtime_state = shared.state.lock().await;
                    if !shared.is_deleted() && !shared.is_deleting() {
                        runtime_state.context_window = context_window;
                        merge_runtime_info_identity(&mut runtime_state, &mut info);
                        shared.update_info_locked(&mut runtime_state, info).await;
                    }
                }
                Ok(status)
            }
            Err(error) => {
                shared
                    .emit(SessionEvent::CompactionEnd {
                        trigger: CompactionTrigger::Manual,
                        outcome: CompactionOutcome::Failed,
                        error: Some(error.clone()),
                        context: None,
                        tokens_before: fallback_tokens_before,
                        summary: None,
                    })
                    .await;
                Err(map_loom_error(error, error_codes::INTERNAL_ERROR))
            }
        }
    }
    .await;
    {
        let mut runtime_state = shared.state.lock().await;
        if runtime_state
            .compact_cancel
            .as_ref()
            .is_some_and(|existing| existing.same_token(&cancel))
        {
            runtime_state.compacting = false;
            runtime_state.compact_cancel = None;
        }
        cancel_guard.disarm();
        // Wake inputs arriving during compaction were queued as follow-ups;
        // start the first one now that the backend is idle again unless the
        // session was cancelled, killed, or closed while compacting.
        if shared.is_killed() || cancel.is_cancelled() {
            runtime_state.follow_ups.clear();
            if runtime_state.clear_tracked_follow_ups() {
                shared.emit_queued_inputs_locked(&mut runtime_state).await;
            }
        } else if !shared.is_closed()
            && runtime_state.active.is_none()
            && !runtime_state.follow_ups.is_empty()
        {
            crate::turn::promote_follow_up_locked(&runtime, &mut runtime_state).await;
        }
        shared.sync_user_input_pending(&runtime_state);
    }
    let status = outcome?;
    let value = to_value(SessionCompactResult { status })?;
    if let Some(key) = params.client_request_id {
        shared
            .state
            .lock()
            .await
            .idempotency
            .insert(methods::SESSION_COMPACT, key, value.clone());
    }
    Ok(value)
}
