use std::collections::HashMap;
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Mutex as StdMutex};

use loom_core::{
    AgentInput, CompactionOutcome, CompactionTrigger, ContentBlock, ErrorKind, MediaSource,
};
use loom_protocol::error_codes;
use loom_protocol::jsonrpc::{Notification, Request, RequestId, RpcError};
use loom_protocol::methods;
use loom_protocol::params::{
    InteractionResolveParams, PromptContent, SessionCancelParams, SessionCompactParams,
    SessionCreateParams, SessionLoadParams, SessionPromptParams, SessionResumeParams,
    SessionSubscribeParams, SessionUnsubscribeParams, StreamingBehavior,
};
use loom_protocol::results::{
    CancelStatus, CompactStatus, InteractionResolveResult, InteractionResolveStatus,
    SessionCancelResult, SessionCompactResult, SessionIdResult, SessionLoadResult,
    SessionPromptResult, SessionSubscribeResult, SessionUnsubscribeResult,
};
use loom_protocol::ui::{ExtensionUiResolveParams, ExtensionUiResolveResult, ExtensionUiResponse};
use loom_protocol::{SessionEvent, SessionEventParams};
use loom_session::SessionStore;
use serde_json::Value;
use tokio::sync::Mutex as AsyncMutex;
use uuid::Uuid;

use super::{parse_params, parse_params_or_default, to_value};
use crate::backend::{BackendRequest, ChildEventSerializer, SessionBackend};
use crate::broker::{ProtocolPermissionBroker, try_resolve_interaction};
use crate::error::{internal_error, map_loom_error, map_session_error};
use crate::extension_ui::ProtocolExtensionUiBroker;
use crate::runtime::{
    ActiveTurnState, QueuedTurn, RuntimeShared, RuntimeState, SessionRuntime, apply_context_info,
    latest_session_name, resolve_stale_pending,
};
use crate::server::{ConnectionState, Outbound};
use crate::translate::Translator;
use crate::turn::{activate_turn_locked, emit_user_message_locked};

pub(super) async fn get_registered(
    state: &Arc<ConnectionState>,
    session_id: &str,
) -> Option<Arc<SessionRuntime>> {
    state.sessions.lock().await.get(session_id).cloned()
}

/// Builds a runtime around a backend, optionally resolving stale pending
/// interactions inherited from a previous process before the snapshot is
/// served (no historical events are emitted for those resolutions).
async fn create_runtime(
    state: &ConnectionState,
    mut backend: Box<dyn SessionBackend>,
    load_stale: bool,
) -> Result<Arc<SessionRuntime>, loom_core::LoomError> {
    let session_id = backend.session_id();
    let store: Arc<dyn SessionStore> = backend.store();
    let model = backend.model();
    let usage = backend.usage_summary();
    let mut info = backend.session_info();
    if info.model.is_none() {
        info.model = model.clone();
    }
    if info.name.is_none() {
        info.name = store
            .load(&session_id)
            .ok()
            .and_then(|session| latest_session_name(&session));
    }
    let context_window = backend.context_window();
    let context_usage = backend.context_usage();
    apply_context_info(&mut info, context_window, context_usage);
    let approval_recorder = backend.approval_recorder();
    if load_stale {
        resolve_stale_pending(store.as_ref(), &session_id)?;
    }
    let extensions_enabled = state.config.capabilities.extensions;
    let extension_ui_enabled = state.config.capabilities.extension_ui_enabled();
    let commands = backend.list_commands(&session_id).await;
    let extensions = if extensions_enabled {
        backend.list_extensions(&session_id).await
    } else {
        Ok((0, Vec::new()))
    };
    let models = backend.models();
    let (initial_ui_state, initial_resources) = if extension_ui_enabled {
        let (initial_descriptors, initial_render_descriptors) = backend.client_ui_state();
        let ui_state =
            crate::runtime::normalize_ui_state(initial_descriptors, initial_render_descriptors);
        let mut resources = backend.ui_resources();
        resources.sort_by(|left, right| left.uri.cmp(&right.uri));
        resources.dedup_by(|left, right| left.uri == right.uri);
        if loom_protocol::ui_descriptors::validate_ui_resources(&resources).is_err() {
            resources.clear();
        }
        (ui_state, resources)
    } else {
        (None, Vec::new())
    };
    let shared = Arc::new(
        RuntimeShared::with_journal_and_usage(
            session_id.clone(),
            store,
            state.outbound.clone(),
            state.config.max_journal_events,
            model,
            state.config.journal_dir.as_deref(),
            usage,
        )?
        .with_child_event_seqs(state.child_event_seqs.clone())
        .with_outbound_cancel(state.outbound_close_token()),
    );
    let sink_shared = shared.clone();
    {
        let mut runtime_state = shared.state.lock().await;
        runtime_state.commands = Some(commands);
        runtime_state.extensions = Some(extensions);
        runtime_state.models = Some(models);
        runtime_state.info = info;
        runtime_state.context_window = context_window;
        runtime_state.approval_recorder = approval_recorder;
        if let Some((descriptors, render_descriptors)) = initial_ui_state {
            runtime_state.ui_descriptors = descriptors;
            runtime_state.ui_render_descriptors = render_descriptors;
        }
        runtime_state.ui_resources = initial_resources;
    }
    let broker = Arc::new(ProtocolPermissionBroker::new(shared.clone()));
    backend.set_permission_broker(Some(broker.clone()));
    backend.set_user_input_broker(Some(broker));
    backend.set_user_input_pending_flag(shared.user_input_pending.clone());
    // Attach the extension UI broker only when both extensions and UI
    // descriptors are enabled on the server.
    let extension_ui = if extension_ui_enabled {
        backend.set_extension_ui_broker(Some(Arc::new(ProtocolExtensionUiBroker::with_runtime(
            state.extension_ui.clone(),
            session_id.clone(),
            shared.clone(),
        ))));
        Some(state.extension_ui.clone())
    } else {
        None
    };
    let runtime = Arc::new(SessionRuntime {
        shared,
        backend: AsyncMutex::new(backend),
        extension_ui,
        extensions_enabled,
        background_tasks: StdMutex::new(Vec::new()),
    });
    let wake_rx = if extensions_enabled {
        let (wake_tx, wake_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
        let mut backend = runtime.backend.lock().await;
        backend.set_wake_notifier(Arc::new(move || {
            let _ = wake_tx.send(());
        }));
        Some(wake_rx)
    } else {
        None
    };
    let (child_tx, mut child_rx) = tokio::sync::mpsc::unbounded_channel::<SessionEventParams>();
    let translators = Arc::new(StdMutex::new(HashMap::<String, Translator>::new()));
    {
        let mut backend = runtime.backend.lock().await;
        backend.set_child_event_serializer(Arc::new(ConnectionChildEventSerializer {
            lock: state.child_event_sync.clone(),
        }));
        let sink_translators = Arc::clone(&translators);
        let sink_tx = child_tx.clone();
        backend.set_child_event_sink(Arc::new(move |child_session_id, event| {
            // Translation and sequence assignment run synchronously inside the
            // backend's serializer critical section so a history snapshot and
            // the forwarded cursor are consistent with persisted messages.
            let translated = {
                let mut map = sink_translators
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                let translator = map.entry(child_session_id.clone()).or_insert_with(|| {
                    Translator::for_child(child_session_id.clone(), Arc::new(AtomicUsize::new(0)))
                });
                translator.translate(&event)
            };
            for protocol_event in translated {
                if let Some(params) =
                    sink_shared.prepare_child_event(&child_session_id, protocol_event)
                {
                    let _ = sink_tx.send(params);
                }
            }
        }));
    }
    // The listener holds only a weak runtime handle: the notifier sender lives
    // inside the backend inside the runtime, so dropping the runtime closes the
    // channel and ends this task.
    let wake_task = wake_rx.map(|mut wake_rx| {
        let weak = Arc::downgrade(&runtime);
        tokio::spawn(async move {
            while wake_rx.recv().await.is_some() {
                let Some(runtime) = weak.upgrade() else {
                    break;
                };
                crate::turn::handle_wake_signal(&runtime).await;
            }
        })
    });
    // Child/subagent events are translated per child session and forwarded
    // without registering a runtime or touching the parent's journal.
    let child_weak = Arc::downgrade(&runtime);
    let child_task = tokio::spawn(async move {
        while let Some(params) = child_rx.recv().await {
            let Some(runtime) = child_weak.upgrade() else {
                break;
            };
            let shared = runtime.shared.clone();
            drop(runtime);
            shared.send_child_event(params).await;
        }
    });
    {
        let mut tasks = runtime
            .background_tasks
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(wake_task) = wake_task {
            tasks.push(wake_task);
        }
        tasks.push(child_task);
    }
    Ok(runtime)
}

struct ConnectionChildEventSerializer {
    lock: Arc<StdMutex<()>>,
}

impl ChildEventSerializer for ConnectionChildEventSerializer {
    fn serialize(&self, run: &mut dyn FnMut()) {
        let _guard = self.lock.lock().unwrap_or_else(|error| error.into_inner());
        run();
    }
}

/// Returns the registered runtime for `session_id`, loading it through the
/// backend factory (with stale interaction cleanup) if necessary.
pub(super) async fn load_or_get(
    state: &Arc<ConnectionState>,
    session_id: &str,
) -> Result<Arc<SessionRuntime>, RpcError> {
    let mut sessions = state.sessions.lock().await;
    if let Some(runtime) = sessions.get(session_id) {
        if runtime.shared.is_deleting() {
            return Err(RpcError::session_not_found(session_id));
        }
        return Ok(runtime.clone());
    }
    // `session/delete` records the id while storage is being removed; do not
    // reload a session out from under an in-flight deletion.
    if state.deleting_sessions.lock().await.contains(session_id) {
        return Err(RpcError::session_not_found(session_id));
    }
    let backend = (state.factory)(BackendRequest {
        session_id: Some(session_id.to_string()),
        model: None,
        cwd: None,
        capabilities: state.config.capabilities.clone(),
    })
    .map_err(map_session_error)?;
    let runtime = create_runtime(state, backend, true)
        .await
        .map_err(map_session_error)?;
    let actual_id = runtime.shared.session_id.clone();
    sessions.insert(actual_id, runtime.clone());
    Ok(runtime)
}

pub(super) async fn create(
    state: &Arc<ConnectionState>,
    request: &Request,
) -> Result<Value, RpcError> {
    let params: SessionCreateParams = parse_params_or_default(request)?;
    let backend = (state.factory)(BackendRequest {
        session_id: None,
        model: params.model,
        cwd: params.cwd,
        capabilities: state.config.capabilities.clone(),
    })
    .map_err(|error| map_loom_error(error, error_codes::INTERNAL_ERROR))?;
    let runtime = create_runtime(state, backend, false)
        .await
        .map_err(map_session_error)?;
    let session_id = runtime.shared.session_id.clone();
    state
        .sessions
        .lock()
        .await
        .insert(session_id.clone(), runtime);
    to_value(SessionIdResult { session_id })
}

pub(super) async fn load(state: &Arc<ConnectionState>, request: &Request, request_id: RequestId) {
    if let Err(error) = try_load(state, request, &request_id).await {
        state.send_error(request_id, error).await;
    }
}

async fn try_load(
    state: &Arc<ConnectionState>,
    request: &Request,
    request_id: &RequestId,
) -> Result<(), RpcError> {
    let params: SessionLoadParams = parse_params(request)?;
    let runtime = load_or_get(state, &params.session_id).await?;
    let pause = runtime.pause_active_turn().await;
    let snapshot = {
        let mut runtime_state = runtime.shared.state.lock().await;
        if runtime.shared.is_unsubscribed() {
            return Err(RpcError::session_not_found(&params.session_id));
        }
        runtime
            .snapshot_locked(&mut runtime_state)
            .map_err(map_session_error)?
    };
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

pub(super) async fn subscribe(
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
    // Pause the active turn (draining its queued events first) and hold the
    // emit lock until the response and any replayed events are enqueued so no
    // later message_end can duplicate messages already in the snapshot.
    let pause = runtime.pause_active_turn().await;
    let mut runtime_state = shared.state.lock().await;
    if shared.is_unsubscribed() {
        return Err(RpcError::session_not_found(&session_id));
    }
    let snapshot = runtime
        .snapshot_locked(&mut runtime_state)
        .map_err(map_session_error)?;
    let replay = replay_events(&runtime_state, log_epoch, after_seq);
    let replayed = replay.is_some();
    let replay_params = replay.unwrap_or_default();
    let response_value = serde_json::to_value(SessionSubscribeResult { snapshot, replayed })
        .map_err(|error| {
            internal_error(format!("failed to serialize subscribe result: {error}"))
        })?;
    let mut notifications = Vec::with_capacity(replay_params.len());
    for params in &replay_params {
        let value = serde_json::to_value(params)
            .map_err(|error| internal_error(format!("failed to serialize event: {error}")))?;
        notifications.push(Outbound::Notification(
            Notification::new(methods::SESSION_EVENT).with_params(value),
        ));
    }
    state.send_result(request_id.clone(), response_value).await;
    for notification in notifications {
        state.send_outbound(notification).await;
    }
    drop(runtime_state);
    drop(pause);
    Ok(())
}

pub(super) async fn unsubscribe(
    state: &Arc<ConnectionState>,
    request: &Request,
) -> Result<Value, RpcError> {
    let params: SessionUnsubscribeParams = parse_params(request)?;
    let runtime = {
        let mut sessions = state.sessions.lock().await;
        let Some(runtime) = sessions.get(&params.session_id).cloned() else {
            // Unsubscribe is connection-scoped and idempotent: unknown or
            // already-detached ids (including nonexistent ones) are not errors.
            return to_value(SessionUnsubscribeResult {
                session_id: params.session_id,
                unsubscribed: false,
            });
        };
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
            // Mark and detach under both locks so an emit that already holds
            // the state lock is linearized before the unsubscribe and any
            // later emit from this runtime is dropped.
            runtime_state.follow_ups.clear();
            runtime.shared.sync_user_input_pending(&runtime_state);
            runtime.shared.mark_unsubscribed();
            sessions.remove(&params.session_id);
        }
        runtime
    };
    state
        .extension_ui
        .close_session(&params.session_id, "unsubscribed")
        .await;
    {
        let mut uploads = state.uploads.lock().await;
        crate::attachments::remove_session_uploads(&mut uploads, &params.session_id);
    }
    runtime.shared.close_journal();
    to_value(SessionUnsubscribeResult {
        session_id: params.session_id,
        unsubscribed: true,
    })
}

pub(super) async fn prompt(state: &Arc<ConnectionState>, request: &Request, request_id: RequestId) {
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
        state.send_result(request_id.clone(), value).await;
    }
    drop(runtime_state);
    Ok(())
}

pub(super) async fn cancel(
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
        state
            .extension_ui
            .close_session(&params.session_id, "cancelled")
            .await;
        let _ = crate::broker::resolve_all_pending(&runtime.shared, "cancelled").await;
    }
    to_value(SessionCancelResult { status })
}

pub(super) async fn compact(
    state: &Arc<ConnectionState>,
    request: &Request,
) -> Result<Value, RpcError> {
    let params: SessionCompactParams = parse_params(request)?;
    let runtime = get_registered(state, &params.session_id)
        .await
        .ok_or_else(|| RpcError::session_not_found(&params.session_id))?;
    let shared = runtime.shared.clone();
    {
        let mut runtime_state = shared.state.lock().await;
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
    to_value(SessionCompactResult { status })
}

/// Resolves a pending extension UI request. Runs without backend or runtime
/// locks so a backend blocked in `wait` under its own lock can be released.
pub(super) async fn resolve_extension_ui(
    state: &Arc<ConnectionState>,
    request: &Request,
) -> Result<Value, RpcError> {
    let params: ExtensionUiResolveParams = parse_params(request)?;
    let response = ExtensionUiResponse {
        action: params.action,
        values: params.values,
    };
    let resolved = state
        .extension_ui
        .resolve(&params.session_id, &params.request_id, response)
        .map_err(|error| map_loom_error(error, error_codes::INVALID_PARAMS))?;
    to_value(ExtensionUiResolveResult {
        request_id: params.request_id,
        resolved,
    })
}

pub(super) async fn resolve_interaction(
    state: &Arc<ConnectionState>,
    request: &Request,
) -> Result<Value, RpcError> {
    let params: InteractionResolveParams = parse_params(request)?;
    let runtimes: Vec<Arc<SessionRuntime>> =
        state.sessions.lock().await.values().cloned().collect();
    let mut first_error: Option<loom_core::LoomError> = None;
    for runtime in runtimes {
        match try_resolve_interaction(
            &runtime.shared,
            &params.interaction_id,
            params.resolution.clone(),
        )
        .await
        {
            Ok(Some(status)) => {
                return to_value(InteractionResolveResult {
                    interaction_id: params.interaction_id,
                    status,
                });
            }
            Ok(None) => {}
            Err(error) => {
                // One runtime's storage failure must not prevent finding the
                // interaction on another runtime; keep the first error in case
                // no runtime matches.
                if first_error.is_none() {
                    first_error = Some(error);
                }
            }
        }
    }
    if let Some(error) = first_error {
        return Err(map_loom_error(error, error_codes::INTERNAL_ERROR));
    }
    to_value(InteractionResolveResult {
        interaction_id: params.interaction_id,
        status: InteractionResolveStatus::Unknown,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{BackendRequest, SteerSink};
    use crate::server::ServerConfig;
    use async_trait::async_trait;
    use loom_artifacts::FileBlobStore;
    use loom_core::PermissionBroker;
    use loom_core::{
        AgentEndReason, AgentEvent, AgentInput, CancellationToken, LoomError, PendingInteraction,
    };
    use loom_session::{EntryKind, FileSessionStore};

    struct NullSteer;
    impl SteerSink for NullSteer {
        fn steer(&self, _input: AgentInput) -> bool {
            true
        }
    }

    struct MinimalBackend {
        session_id: String,
        store: Arc<dyn SessionStore>,
    }

    #[async_trait]
    impl SessionBackend for MinimalBackend {
        fn session_id(&self) -> String {
            self.session_id.clone()
        }
        fn model(&self) -> Option<String> {
            None
        }
        fn store(&self) -> Arc<dyn SessionStore> {
            self.store.clone()
        }
        fn set_permission_broker(&mut self, _broker: Option<Arc<dyn PermissionBroker>>) {}
        fn steering_handle(&self) -> Box<dyn SteerSink> {
            Box::new(NullSteer)
        }
        async fn run_turn(
            &mut self,
            _input: AgentInput,
            _cancel: CancellationToken,
            _on_event: &mut (dyn for<'a> FnMut(&'a AgentEvent) + Send),
        ) -> Result<AgentEndReason, LoomError> {
            Ok(AgentEndReason::Completed)
        }
        async fn compact(&mut self) -> Result<bool, LoomError> {
            Ok(false)
        }
    }

    #[tokio::test]
    async fn resolve_interaction_skips_failing_runtimes_and_finds_match() {
        let dir = tempfile::tempdir().unwrap();
        let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
        let failing_id = store.create().unwrap().id;
        let matching_id = store.create().unwrap().id;
        store
            .append(
                &matching_id,
                EntryKind::PendingInteraction {
                    interaction: PendingInteraction::tool_approval(
                        "int-1",
                        "call-1",
                        "write",
                        serde_json::json!({}),
                        None,
                    ),
                },
            )
            .unwrap();

        let (outbound, _rx) = tokio::sync::mpsc::channel(16);
        let config = ServerConfig::new(Arc::new(FileBlobStore::for_dir(dir.path().join("blobs"))));
        let factory: crate::backend::BackendFactory = Arc::new(|_request: BackendRequest| {
            Err(LoomError::new(loom_core::ErrorKind::Internal, "unused"))
        });
        let make_runtime = |state: &Arc<ConnectionState>, id: &str| {
            let shared = Arc::new(RuntimeShared::new(
                id.to_string(),
                store.clone(),
                state.outbound.clone(),
                8,
            ));
            Arc::new(SessionRuntime {
                shared,
                backend: AsyncMutex::new(Box::new(MinimalBackend {
                    session_id: id.to_string(),
                    store: store.clone(),
                })),
                extension_ui: None,
                extensions_enabled: true,
                background_tasks: StdMutex::new(Vec::new()),
            })
        };
        let failing = make_runtime(
            &Arc::new(ConnectionState::new(
                config.clone(),
                factory.clone(),
                outbound.clone(),
            )),
            &failing_id,
        );
        let matching = make_runtime(
            &Arc::new(ConnectionState::new(
                config.clone(),
                factory.clone(),
                outbound.clone(),
            )),
            &matching_id,
        );
        // Corrupt the first session file so its runtime's store load returns a
        // non-"not found" error; resolution must still try the other runtime.
        std::fs::write(dir.path().join(format!("{failing_id}.jsonl")), "not json\n").unwrap();

        let mut state = None;
        for _ in 0..64 {
            let candidate = Arc::new(ConnectionState::new(
                config.clone(),
                factory.clone(),
                outbound.clone(),
            ));
            {
                let mut sessions = candidate.sessions.lock().await;
                sessions.insert(failing_id.clone(), failing.clone());
                sessions.insert(matching_id.clone(), matching.clone());
                if sessions.keys().next().map(String::as_str) != Some(failing_id.as_str()) {
                    continue;
                }
            }
            state = Some(candidate);
            break;
        }
        let state = state.expect("ordered state with failing runtime first");
        let request =
            Request::new(1, methods::INTERACTION_RESOLVE).with_params(serde_json::json!({
                "interaction_id": "int-1",
                "resolution": {"type": "approved"}
            }));
        let value = resolve_interaction(&state, &request).await.unwrap();
        assert_eq!(value["status"], serde_json::json!("resolved"));
        assert_eq!(value["interaction_id"], serde_json::json!("int-1"));
        let resolved = store.load(&matching_id).unwrap();
        assert!(resolved.entries.iter().any(|entry| matches!(
            &entry.kind,
            EntryKind::InteractionResolved { interaction_id, .. } if interaction_id == "int-1"
        )));
    }
}
