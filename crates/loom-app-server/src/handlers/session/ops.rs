use std::sync::Arc;

use loom_core::{
    AgentInput, CompactionOutcome, CompactionTrigger, ContentBlock, ErrorKind, MediaSource,
};
use loom_protocol::SessionEvent;
use loom_protocol::error_codes;
use loom_protocol::jsonrpc::{Request, RequestId, RpcError};
use loom_protocol::params::{
    PromptContent, SessionCancelParams, SessionCompactParams, SessionPromptParams,
    StreamingBehavior,
};
use loom_protocol::results::{
    CancelStatus, CompactStatus, SessionCancelResult, SessionCompactResult, SessionPromptResult,
};
use serde_json::Value;
use uuid::Uuid;

use super::get_registered;
use crate::error::map_loom_error;
use crate::handlers::{parse_params, to_value};
use crate::ownership::check_expected_revision;
use crate::runtime::{ActiveTurnState, QueuedTurn, apply_context_info};
use crate::server::ConnectionState;
use crate::turn::{activate_turn_locked, emit_user_message_locked};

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
    // Resolve the session before touching attachment blobs so an unregistered
    // session is reported as session_not_found even with a missing blob.
    let runtime = get_registered(state, &params.session_id)
        .await
        .ok_or_else(|| RpcError::session_not_found(&params.session_id))?;
    super::super::subsession::ensure_not_killed(&runtime)?;
    let mut blocks = Vec::with_capacity(params.content.len());
    for item in &params.content {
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
    let input = AgentInput::new(blocks);
    let shared = runtime.shared.clone();
    // Hold the runtime state lock across the response, user-message events,
    // and turn activation so a concurrent delete cannot remove the session
    // between decision and start, and steer user events precede agent events.
    let mut runtime_state = shared.state.lock().await;
    if let Some(key) = params.client_request_id.as_deref()
        && let Some(cached) = runtime_state.idempotency.get(key)
    {
        state.send_result(request_id.clone(), cached).await;
        return Ok(());
    }
    check_expected_revision(
        shared.store.as_ref(),
        &params.session_id,
        params.expected_revision,
    )?;
    if shared.is_deleted() || shared.is_deleting() || shared.is_unsubscribed() {
        return Err(RpcError::session_not_found(&params.session_id));
    }
    if runtime_state.compacting {
        return Err(RpcError::invalid_state(
            "cannot prompt while compaction is in progress",
        ));
    }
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
            runtime_state.idempotency.insert(key, value.clone());
        }
        state.send_result(request_id.clone(), value).await;
        activate_turn_locked(
            &runtime,
            &mut runtime_state,
            turn_id,
            input,
            cancel,
            index,
            false,
            false,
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
        let accepted = {
            let active = runtime_state.active.as_mut().expect("active turn checked");
            match active.steer.as_ref() {
                Some(steer) => {
                    if steer.steer(input.clone()) {
                        true
                    } else {
                        active.accepting_steer = false;
                        false
                    }
                }
                None => {
                    active.pending_steers.push(input.clone());
                    true
                }
            }
        };
        if accepted {
            let value = serde_json::to_value(SessionPromptResult {
                turn_id: Some(turn_id.clone()),
                queued: true,
            })
            .expect("session prompt result serializes");
            if let Some(key) = params.client_request_id {
                runtime_state.idempotency.insert(key, value.clone());
            }
            state.send_result(request_id.clone(), value).await;
            emit_user_message_locked(&shared, &mut runtime_state, &turn_id, &input, false).await;
        } else {
            let follow_up_id = Uuid::new_v4().simple().to_string();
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
                runtime_state.idempotency.insert(key, value.clone());
            }
            state.send_result(request_id.clone(), value).await;
        }
        shared.sync_user_input_pending(&runtime_state);
    } else {
        let turn_id = Uuid::new_v4().simple().to_string();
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
            runtime_state.idempotency.insert(key, value.clone());
        }
        state.send_result(request_id.clone(), value).await;
    }
    drop(runtime_state);
    Ok(())
}

pub(in crate::handlers) async fn cancel(
    state: &Arc<ConnectionState>,
    request: &Request,
) -> Result<Value, RpcError> {
    let params: SessionCancelParams = parse_params(request)?;
    let runtime = get_registered(state, &params.session_id)
        .await
        .ok_or_else(|| RpcError::session_not_found(&params.session_id))?;
    let status = {
        let mut runtime_state = runtime.shared.state.lock().await;
        if runtime.shared.is_unsubscribed() {
            return Err(RpcError::session_not_found(&params.session_id));
        }
        match runtime_state.active.as_mut() {
            Some(active) => {
                active.cancel.cancel();
                CancelStatus::Cancelling
            }
            None => CancelStatus::NoActiveTurn,
        }
    };
    if status == CancelStatus::Cancelling {
        if let Some(ui) = &runtime.extension_ui {
            ui.close_session(&params.session_id, "cancelled").await;
        }
        let _ = crate::broker::resolve_all_pending(&runtime.shared, "cancelled").await;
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
    super::super::subsession::ensure_not_killed(&runtime)?;
    let shared = runtime.shared.clone();
    {
        let mut runtime_state = shared.state.lock().await;
        if let Some(key) = params.client_request_id.as_deref()
            && let Some(cached) = runtime_state.idempotency.get(key)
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
        runtime_state.compacting = true;
    }
    let outcome: Result<CompactStatus, RpcError> = async {
        let mut backend = runtime.backend.lock().await;
        shared
            .emit(SessionEvent::CompactionStart {
                trigger: CompactionTrigger::Manual,
            })
            .await;
        match backend.compact().await {
            Ok(compacted) => {
                let context_usage = backend.context_usage();
                let context_window = backend.context_window();
                let mut info = backend.session_info();
                apply_context_info(&mut info, context_window, context_usage.clone());
                let (status, outcome) = if compacted {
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
                    })
                    .await;
                {
                    let mut runtime_state = shared.state.lock().await;
                    if !shared.is_deleted() && !shared.is_deleting() {
                        runtime_state.context_window = context_window;
                        if info.name.is_none() {
                            info.name = runtime_state.info.name.clone();
                        }
                        if info.model.is_none() {
                            info.model = runtime_state.model.clone();
                        }
                        if info.model.is_some() {
                            runtime_state.model = info.model.clone();
                        }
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
                    })
                    .await;
                Err(map_loom_error(error, error_codes::INTERNAL_ERROR))
            }
        }
    }
    .await;
    {
        let mut runtime_state = shared.state.lock().await;
        runtime_state.compacting = false;
        // Wake inputs arriving during compaction were queued as follow-ups;
        // start the first one now that the backend is idle again.
        if !shared.is_closed()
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
            .insert(key, value.clone());
    }
    Ok(value)
}
