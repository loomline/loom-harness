#[cfg(test)]
mod mod_tests;
mod ops;
mod stream;

use std::collections::HashMap;
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Mutex as StdMutex};

use loom_protocol::SessionEventParams;
use loom_protocol::error_codes;
use loom_protocol::jsonrpc::{Request, RpcError};
use loom_protocol::params::{InteractionResolveParams, SessionCreateParams, SessionReadParams};
use loom_protocol::results::{
    InteractionResolveResult, InteractionResolveStatus, SessionIdResult, SessionReadResult,
};
use loom_protocol::ui::{
    ExtensionUiResolveParams, ExtensionUiResolveResult, ExtensionUiResourceMessageParams,
    ExtensionUiResourceMessageResult, ExtensionUiResponse,
};
use loom_protocol::ui_descriptors::{
    UiResourceMessage, parse_ui_resource_uri, ui_unsupported,
    validate_ui_resource_message_for_extension,
};
use loom_session::SessionStore;
use serde_json::Value;
use tokio::sync::Mutex as AsyncMutex;

use super::{parse_params, parse_params_or_default, to_value};
use crate::backend::{BackendRequest, ChildEventSerializer, SessionBackend};
use crate::broker::{ProtocolPermissionBroker, resolve_interaction_authoritative};
use crate::error::{map_loom_error, map_session_error};
use crate::extension_ui::{ExtensionUiShared, ProtocolExtensionUiBroker};
use crate::ownership::cold_read_snapshot;
use crate::runtime::{RuntimeShared, SessionRuntime, apply_context_info, latest_session_name};
use crate::server::ConnectionState;
use crate::translate::Translator;

pub(super) use ops::{cancel, compact, dequeue_input, prompt};
pub(super) use stream::{continue_work, load, subscribe, unsubscribe};

pub(super) async fn get_registered(
    state: &Arc<ConnectionState>,
    session_id: &str,
) -> Option<Arc<SessionRuntime>> {
    state.ownership.get(session_id).await
}

fn build_runtime_shared(
    state: &ConnectionState,
    backend: &dyn SessionBackend,
) -> Result<Arc<RuntimeShared>, loom_core::LoomError> {
    let session_id = backend.session_id();
    let store: Arc<dyn SessionStore> = backend.store();
    let model = backend.model();
    let usage = backend.usage_summary();
    Ok(Arc::new(
        RuntimeShared::with_ownership_and_journal(
            session_id,
            store,
            state.ownership.clone(),
            state.config.max_journal_events,
            model,
            state.config.journal_dir.as_deref(),
            usage,
        )?
        .with_child_event_seqs(state.child_event_seqs.clone())
        .with_interaction_timeout(state.config.interaction_timeout),
    ))
}

/// Builds a runtime around a backend, optionally resolving stale pending
/// interactions inherited from a previous process before the snapshot is
/// served (no historical events are emitted for those resolutions).
async fn create_runtime_with_shared(
    state: &ConnectionState,
    mut backend: Box<dyn SessionBackend>,
    shared: Arc<RuntimeShared>,
    load_stale: bool,
    ownership: crate::runtime::RuntimeOwnership,
) -> Result<Arc<SessionRuntime>, loom_core::LoomError> {
    let session_id = backend.session_id();
    let store: Arc<dyn SessionStore> = backend.store();
    let model = backend.model();
    let provider = backend.provider();
    let mut info = backend.session_info();
    if info.model.is_none() {
        info.model = model.clone();
    }
    if info.provider.is_none() {
        info.provider = provider;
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
    let extensions_enabled = state.config.capabilities.extensions;
    let extension_ui_enabled = state.config.capabilities.extension_ui_enabled();
    let commands = match backend.command_facet_mut() {
        Some(facet) => facet.list_commands(&session_id).await,
        None => Ok(Vec::new()),
    };
    let extensions = if extensions_enabled {
        match backend.extension_facet_mut() {
            Some(facet) => facet.list_extensions(&session_id).await,
            None => Ok((0, Vec::new())),
        }
    } else {
        Ok((0, Vec::new()))
    };
    let models = backend
        .control_facet()
        .map_or_else(Vec::new, |facet| facet.models());
    let themes = backend.themes();
    let active_work = backend.active_work();
    let (initial_ui_state, initial_resources) = if extension_ui_enabled {
        let (initial_descriptors, initial_render_descriptors) = backend
            .ui_facet()
            .map_or_else(|| (Vec::new(), Vec::new()), |facet| facet.client_ui_state());
        let ui_state =
            crate::runtime::normalize_ui_state(initial_descriptors, initial_render_descriptors);
        let mut resources = backend
            .ui_facet()
            .map_or_else(Vec::new, |facet| facet.ui_resources());
        resources.sort_by(|left, right| left.uri.cmp(&right.uri));
        resources.dedup_by(|left, right| left.uri == right.uri);
        if loom_protocol::ui_descriptors::validate_ui_resources(&resources).is_err() {
            resources.clear();
        }
        (ui_state, resources)
    } else {
        (None, Vec::new())
    };
    let was_narrowed = shared.is_narrowed_child();
    let prev_killed = shared.is_killed();
    let prev_pause_reason = shared.pause_reason();
    let prev_parent_session_id = shared.parent_session_id();
    let prev_source_label = shared.source_label();
    let prev_subsession = shared.subsession_descriptor();
    let prev_child_subsessions = shared.child_subsession_descriptors();
    shared.sync_from_backend(backend.as_ref());
    if !load_stale {
        if prev_killed {
            shared.set_killed(true);
        }
        if shared.pause_reason().is_none() && prev_pause_reason.is_some() {
            shared.set_pause_reason(prev_pause_reason);
        }
        if shared.parent_session_id().is_none() && prev_parent_session_id.is_some() {
            shared.set_parent_session_id(prev_parent_session_id);
        }
        if shared.source_label().is_none() && prev_source_label.is_some() {
            shared.set_source_label(prev_source_label);
        }
        if shared.subsession_descriptor().is_none() && prev_subsession.is_some() {
            shared.set_subsession_descriptor(prev_subsession);
        }
        if shared.child_subsession_descriptors().is_empty() && !prev_child_subsessions.is_empty() {
            shared.set_child_subsession_descriptors(prev_child_subsessions);
        }
    }
    if was_narrowed {
        shared.set_narrowed_child(true);
    }
    shared.set_model_switch_handle(backend.model_switch_handle());
    shared.set_permission_mode_switch_handle(backend.permission_mode_switch_handle());
    shared.set_command_completer(backend.command_completer());
    shared.set_subsession_control(backend.subsession_control());
    shared.set_task_control(backend.task_control());
    shared.set_cached_active_work(active_work.0, active_work.1);
    let task_shared = shared.clone();
    backend.set_task_event_sink(Arc::new(move |task| {
        task_shared.emit_task_updated_sync(task);
    }));
    shared.set_extension_content_drainer(
        backend
            .extension_facet()
            .and_then(|facet| facet.extension_content_drainer()),
    );
    shared.set_context_event_drainer(backend.context_event_drainer());
    if load_stale
        && let Err(error) =
            crate::runtime::resolve_stale_pending(shared.store.as_ref(), &session_id)
    {
        backend.shutdown().await;
        return Err(error);
    }
    let sink_shared = shared.clone();
    {
        // Hold `interaction_lock` before `shared.state` while reading the
        // store so a concurrent `resolve_interaction_authoritative` cannot
        // commit a resolution between `store.load()` and prompt seeding.
        let _interaction_guard = shared.interaction_lock.lock().await;
        let mut runtime_state = shared.state.lock().await;
        if let Ok(loaded) = shared.store.load(&session_id)
            && let Ok(pending) = loom_session::pending_interactions(&loaded)
        {
            shared.seed_pending_ui_prompts(
                pending
                    .into_iter()
                    .map(|interaction| format!("interaction:{}", interaction.id)),
            );
        }
        runtime_state.commands = commands.ok();
        runtime_state.extensions = extensions.ok();
        runtime_state.models = Some(models);
        runtime_state.provider = info.provider.clone();
        runtime_state.info = info;
        runtime_state.context_window = context_window;
        if approval_recorder.is_some() && (load_stale || runtime_state.approval_recorder.is_none())
        {
            runtime_state.approval_recorder = approval_recorder;
        }
        runtime_state.active_work = active_work;
        if let Some((descriptors, render_descriptors)) = initial_ui_state {
            runtime_state.ui_descriptors = descriptors;
            runtime_state.ui_render_descriptors = render_descriptors;
        }
        runtime_state.ui_resources = initial_resources;
        runtime_state.themes = themes;
    }
    let broker = Arc::new(ProtocolPermissionBroker::new(shared.clone()));
    backend.set_permission_broker(Some(broker.clone()));
    backend.set_user_input_broker(Some(broker));
    backend.set_user_input_pending_flag(shared.user_input_pending.clone());
    // Attach a runtime-owned extension UI broker when extensions and UI
    // descriptors are enabled so multi-client fan-out and resolution stay
    // independent of the connection that created the session.
    let extension_ui = if extension_ui_enabled {
        // Do not pin the creating connection's `outbound` sender inside a
        // runtime-owned UI broker: the runtime can outlive the creating
        // connection under `GracePeriod` / `KeepAlive`, and fan-out always
        // goes through `ownership`.
        let (runtime_ui_tx, _runtime_ui_rx) = tokio::sync::mpsc::channel(1);
        let runtime_ui = Arc::new(
            ExtensionUiShared::new(
                runtime_ui_tx,
                loom_core::CancellationToken::new(),
                state.config.extension_ui_timeout,
            )
            .with_ownership(state.ownership.clone()),
        );
        runtime_ui.set_capabilities(state.extension_ui.capabilities());
        runtime_ui.register_runtime(session_id.clone(), Arc::downgrade(&shared));
        state
            .ownership
            .register_ui_handle(&session_id, Arc::downgrade(&runtime_ui));
        if let Some(ui_facet) = backend.ui_facet_mut() {
            ui_facet.set_extension_ui_broker(Some(Arc::new(
                ProtocolExtensionUiBroker::with_runtime(
                    runtime_ui.clone(),
                    session_id.clone(),
                    shared.clone(),
                ),
            )));
        }
        Some(runtime_ui)
    } else {
        None
    };
    let runtime = Arc::new(SessionRuntime {
        shared,
        backend: AsyncMutex::new(backend),
        extension_ui,
        extensions_enabled,
        ownership,
        detached: std::sync::atomic::AtomicBool::new(false),
        background_tasks: StdMutex::new(Vec::new()),
    });
    // Wake listener is always active so background tasks and subagents wake
    // the session even when extensions are disabled.
    let wake_rx = {
        let (wake_tx, wake_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
        let mut backend = runtime.backend.lock().await;
        backend.set_wake_notifier(Arc::new(move || {
            let _ = wake_tx.send(());
        }));
        wake_rx
    };
    let (child_tx, mut child_rx) = tokio::sync::mpsc::unbounded_channel::<SessionEventParams>();
    let translators = Arc::new(StdMutex::new(HashMap::<String, Translator>::new()));
    {
        let mut backend = runtime.backend.lock().await;
        backend.set_child_event_serializer(Arc::new(SharedChildEventSerializer {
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
    let wake_task = {
        let mut wake_rx = wake_rx;
        let weak = Arc::downgrade(&runtime);
        tokio::spawn(async move {
            while wake_rx.recv().await.is_some() {
                let Some(runtime) = weak.upgrade() else {
                    break;
                };
                crate::turn::handle_wake_signal(&runtime).await;
            }
        })
    };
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
        tasks.push(wake_task);
        tasks.push(child_task);
    }
    Ok(runtime)
}

struct SharedChildEventSerializer {
    lock: Arc<StdMutex<()>>,
}

impl ChildEventSerializer for SharedChildEventSerializer {
    fn serialize(&self, run: &mut dyn FnMut()) {
        let _guard = self.lock.lock().unwrap_or_else(|error| error.into_inner());
        run();
    }
}

/// Returns the live owning runtime for `session_id` (`Attach` mode), or
/// cold-loads it through the backend factory (`ResumeLoad` mode) without
/// starting turns or executing tools.
pub(in crate::handlers) async fn load_or_get(
    state: &Arc<ConnectionState>,
    session_id: &str,
) -> Result<Arc<SessionRuntime>, RpcError> {
    load_or_get_with_cwd(state, session_id, None).await
}

/// Same as [`load_or_get`], forwarding `cwd` to `BackendRequest` only on cold
/// load; live attach ignores `cwd`.
pub(in crate::handlers) async fn load_or_get_with_cwd(
    state: &Arc<ConnectionState>,
    session_id: &str,
    cwd: Option<String>,
) -> Result<Arc<SessionRuntime>, RpcError> {
    let mut sessions = state.ownership.lock_owners().await;
    if let Some(runtime) = sessions.get(session_id) {
        if runtime.shared.is_deleting() || runtime.is_detached() {
            return Err(RpcError::session_not_found(session_id));
        }
        if let Some(ttl) = state.config.idle_runtime_ttl {
            state
                .ownership
                .refresh_idle_reclaim_if_scheduled(session_id, ttl);
        }
        return Ok(runtime.clone());
    }
    if state.ownership.is_deleting(session_id).await {
        return Err(RpcError::session_not_found(session_id));
    }
    let mut backend = state
        .create_backend(BackendRequest {
            session_id: Some(session_id.to_string()),
            model: None,
            cwd,
            profile: None,
            capabilities: state.config.capabilities.clone(),
        })
        .await
        .map_err(map_session_error)?;
    let actual_session_id = backend.session_id();
    let existing_child_shared = state
        .ownership
        .get_child_shared(&actual_session_id)
        .await
        .filter(|child| !child.is_deleted() && !child.is_deleting() && !child.is_unsubscribed());
    let (shared, load_stale, ownership) = match existing_child_shared {
        Some(child_shared) => (
            child_shared,
            false,
            crate::runtime::RuntimeOwnership::ParentHostedChild,
        ),
        None => match build_runtime_shared(state, backend.as_ref()) {
            Ok(shared) => (shared, true, crate::runtime::RuntimeOwnership::Standalone),
            Err(error) => {
                backend.shutdown().await;
                return Err(map_session_error(error));
            }
        },
    };
    let runtime =
        match create_runtime_with_shared(state, backend, shared, load_stale, ownership).await {
            Ok(runtime) => runtime,
            Err(error) => return Err(map_session_error(error)),
        };
    let actual_id = runtime.shared.session_id.clone();
    sessions.insert(actual_id.clone(), runtime.clone());
    if let Some(ttl) = state.config.idle_runtime_ttl
        && state.ownership.subscriber_count(&actual_id) == 0
    {
        state.ownership.schedule_idle_reclaim(&actual_id, ttl);
    }
    Ok(runtime)
}

pub(super) async fn create(
    state: &Arc<ConnectionState>,
    request: &Request,
) -> Result<Value, RpcError> {
    let params: SessionCreateParams = parse_params_or_default(request)?;
    let mut backend = state
        .create_backend(BackendRequest {
            session_id: None,
            model: params.model,
            cwd: params.cwd,
            profile: params.profile,
            capabilities: state.config.capabilities.clone(),
        })
        .await
        .map_err(|error| map_loom_error(error, error_codes::INTERNAL_ERROR))?;
    let shared = match build_runtime_shared(state, backend.as_ref()) {
        Ok(shared) => shared,
        Err(error) => {
            backend.shutdown().await;
            return Err(map_session_error(error));
        }
    };
    let runtime = match create_runtime_with_shared(
        state,
        backend,
        shared,
        false,
        crate::runtime::RuntimeOwnership::Standalone,
    )
    .await
    {
        Ok(runtime) => runtime,
        Err(error) => return Err(map_session_error(error)),
    };
    let session_id = runtime.shared.session_id.clone();
    state.ownership.insert(session_id.clone(), runtime).await;
    state.ensure_subscribed(&session_id).await;
    to_value(SessionIdResult { session_id })
}

/// Pure cold read (`session/read`): reads directly from `SessionStore` without
/// creating a live runtime owner, acquiring a writer lease, or running any
/// side effects.
pub(super) async fn read(
    state: &Arc<ConnectionState>,
    request: &Request,
) -> Result<Value, RpcError> {
    let params: SessionReadParams = parse_params(request)?;
    let store = super::control::resolve_store_for(state, &params.session_id).await?;
    let mut snapshot = cold_read_snapshot(store.as_ref(), &params.session_id)?;
    if let Some(shared) = state.ownership.get_shared(&params.session_id).await {
        snapshot.pending_ui_prompt_count = shared.pending_ui_prompt_count();
    }
    super::subsession::enrich_cold_snapshot(state, &mut snapshot).await;
    to_value(SessionReadResult { snapshot })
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
        action_id: params.action_id,
        values: params.values,
    };
    let ui = state
        .ownership
        .get(&params.session_id)
        .await
        .and_then(|runtime| runtime.extension_ui.clone())
        .unwrap_or_else(|| state.extension_ui.clone());
    let resolved = ui
        .resolve(&params.session_id, &params.request_id, response)
        .map_err(|error| map_loom_error(error, error_codes::INVALID_PARAMS))?;
    if resolved && let Some(shared) = state.ownership.get_shared(&params.session_id).await {
        shared
            .close_ui_prompt(&format!("ext_ui:{}", params.request_id))
            .await;
    }
    to_value(ExtensionUiResolveResult {
        request_id: params.request_id,
        resolved,
    })
}

/// Validates and routes a client-originated `ui://` resource message to the
/// owning extension's RPC handler or backend resource handler, strictly
/// rejecting cross-extension `ext/<other>/*` method calls.
pub(super) async fn resource_message_extension_ui(
    state: &Arc<ConnectionState>,
    request: &Request,
) -> Result<Value, RpcError> {
    if !state.config.capabilities.extension_ui_enabled()
        || !state.config.capabilities.ui_rich_documents
        || !state.config.capabilities.ui_resources
    {
        return Err(map_loom_error(
            ui_unsupported("server does not support rich UI resources"),
            error_codes::INVALID_PARAMS,
        ));
    }
    let params: ExtensionUiResourceMessageParams = parse_params(request)?;
    let (owner_ext, _path) = parse_ui_resource_uri(&params.uri)
        .map_err(|error| map_loom_error(error, error_codes::INVALID_PARAMS))?;
    validate_ui_resource_message_for_extension(owner_ext, &params.message)
        .map_err(|error| map_loom_error(error, error_codes::INVALID_PARAMS))?;
    let runtime = load_or_get(state, &params.session_id).await?;
    let mut backend = runtime.backend.lock().await;
    if runtime.shared.is_closed() {
        return Err(RpcError::session_not_found(&params.session_id));
    }
    let declared_in_broker = runtime.extension_ui.as_ref().is_some_and(|ui| {
        ui.ui_resources(&params.session_id)
            .iter()
            .any(|res| res.uri == params.uri && res.extension == owner_ext)
    });
    let declared_in_backend = !declared_in_broker
        && backend.ui_facet().is_some_and(|facet| {
            facet
                .ui_resources()
                .iter()
                .any(|res| res.uri == params.uri && res.extension == owner_ext)
        });
    if !declared_in_broker && !declared_in_backend {
        return Err(map_loom_error(
            loom_core::LoomError::new(
                loom_core::ErrorKind::NotFound,
                format!("ui resource not declared: {}", params.uri),
            ),
            error_codes::INVALID_PARAMS,
        ));
    }
    if let Some(method) = params.message.method.as_deref()
        && method.starts_with("ext/")
    {
        if let Some(authorizer) = &state.config.action_authorizer {
            let rpc_params = params.message.params.as_ref().unwrap_or(&Value::Null);
            let action = crate::authorizer::PrivilegedAction::custom_rpc(
                &params.session_id,
                method,
                rpc_params,
                Some(owner_ext.to_string()),
            );
            authorizer
                .authorize(&action)
                .map_err(|err| map_loom_error(err, error_codes::INTERNAL_ERROR))?;
        }
        let mut rpc_params = params
            .message
            .params
            .clone()
            .unwrap_or_else(|| Value::Object(serde_json::Map::new()));
        if let Some(obj) = rpc_params.as_object_mut() {
            obj.insert(
                "session_id".to_string(),
                Value::String(params.session_id.clone()),
            );
        }
        let rpc_result = match backend.extension_facet_mut() {
            Some(facet) => facet.call_extension_rpc(method, rpc_params).await,
            None => Err(crate::facets::method_not_found_error(method)),
        };
        match rpc_result {
            Ok(value) => {
                let response = params
                    .message
                    .id
                    .clone()
                    .map(|id| UiResourceMessage::result(id, value));
                return to_value(ExtensionUiResourceMessageResult {
                    delivered: true,
                    response,
                });
            }
            Err(error)
                if error.kind == loom_core::ErrorKind::NotFound
                    && error
                        .details
                        .as_ref()
                        .and_then(|d| d.get("reason"))
                        .and_then(Value::as_str)
                        == Some(crate::facets::REASON_METHOD_NOT_FOUND) =>
            {
                let (delivered, response) = match backend.ui_facet_mut() {
                    Some(facet) => facet
                        .handle_ui_resource_message(&params.uri, params.message)
                        .await
                        .map_err(|err| map_loom_error(err, error_codes::INTERNAL_ERROR))?,
                    None => (false, None),
                };
                return to_value(ExtensionUiResourceMessageResult {
                    delivered,
                    response,
                });
            }
            Err(error) => {
                return Err(map_loom_error(error, error_codes::INTERNAL_ERROR));
            }
        }
    }
    let (delivered, response) = match backend.ui_facet_mut() {
        Some(facet) => facet
            .handle_ui_resource_message(&params.uri, params.message)
            .await
            .map_err(|err| map_loom_error(err, error_codes::INTERNAL_ERROR))?,
        None => (false, None),
    };
    to_value(ExtensionUiResourceMessageResult {
        delivered,
        response,
    })
}

pub(super) async fn resolve_interaction(
    state: &Arc<ConnectionState>,
    request: &Request,
) -> Result<Value, RpcError> {
    let params: InteractionResolveParams = parse_params(request)?;
    // Parent-hosted child brokers hold live approval waiters in `child_shared`
    // even when a standalone child tab runtime is also open in `owners`.
    let shared = if let Some(child_shared) =
        state.ownership.get_child_shared(&params.session_id).await
        && child_shared
            .has_interaction_waiter(&params.interaction_id)
            .await
    {
        child_shared
    } else if let Some(shared) = state.ownership.get_shared(&params.session_id).await {
        shared
    } else {
        return to_value(InteractionResolveResult {
            interaction_id: params.interaction_id,
            status: InteractionResolveStatus::Unknown,
        });
    };
    if let Some(runtime) = state.ownership.get(&params.session_id).await
        && let Ok(session) = shared.store.load(&shared.session_id)
    {
        let pending_suspension = loom_session::pending_suspensions(&session)
            .map_err(map_session_error)?
            .into_iter()
            .find(|(_, req)| req.interaction_id() == params.interaction_id);
        if let Some((execution, suspension_req)) = pending_suspension {
            let mut tool_calls = std::collections::BTreeMap::new();
            if let Ok(path) = session.current_path() {
                for entry in path {
                    if let loom_session::EntryKind::Message { message } = &entry.kind {
                        for block in &message.content {
                            if let loom_core::ContentBlock::ToolCall {
                                id,
                                name,
                                arguments,
                                ..
                            } = block
                            {
                                tool_calls.insert(id.clone(), (name.clone(), arguments.clone()));
                            }
                        }
                    }
                }
            }
            let pending_wire = loom_session::suspension_to_pending_interaction(
                &shared.session_id,
                &execution,
                &suspension_req,
                &tool_calls,
            );
            crate::ownership::verify_interaction_correlation(&pending_wire, &params)?;
            let ready_rx = {
                if let Ok(backend) = runtime.backend.try_lock() {
                    runtime.shared.sync_from_backend(backend.as_ref());
                }
                let mut runtime_state = runtime.shared.state.lock().await;
                if shared.is_deleted()
                    || shared.is_deleting()
                    || shared.is_unsubscribed()
                    || runtime.shared.is_deleted()
                    || runtime.shared.is_deleting()
                    || runtime.shared.is_unsubscribed()
                {
                    return Err(RpcError::invalid_state(format!(
                        "session {} is unavailable",
                        params.session_id
                    )));
                }
                if shared.is_killed() || runtime.shared.is_killed() {
                    return Err(crate::error::session_killed_error(&params.session_id));
                }
                if super::subsession::is_non_interactive_child(&runtime) {
                    return Err(crate::error::session_non_interactive_error(
                        &params.session_id,
                    ));
                }
                runtime_state.ensure_idle(
                    "cannot resume suspension while a turn, compaction, command, or branch operation is running",
                )?;
                crate::turn::activate_suspension_resume_locked(
                    &runtime,
                    &mut runtime_state,
                    params.interaction_id.clone(),
                    params.resolution.clone(),
                )
            };
            match ready_rx.await {
                Ok(Ok(())) => {
                    runtime
                        .shared
                        .emit(loom_protocol::SessionEvent::InteractionResolved {
                            interaction_id: params.interaction_id.clone(),
                            resolution: params.resolution,
                        })
                        .await;
                    return to_value(InteractionResolveResult {
                        interaction_id: params.interaction_id,
                        status: InteractionResolveStatus::Resolved,
                    });
                }
                Ok(Err(error)) => {
                    return Err(map_loom_error(error, error_codes::INTERNAL_ERROR));
                }
                Err(_) => {
                    return Err(RpcError::internal_error(
                        "suspension resume task ended before preparing",
                    ));
                }
            }
        }
        let already_resolved_suspension = session.entries.iter().any(|entry| {
            matches!(
                &entry.kind,
                loom_session::EntryKind::SuspensionResolved { interaction_id, .. }
                    if interaction_id == &params.interaction_id
            )
        });
        if already_resolved_suspension {
            return to_value(InteractionResolveResult {
                interaction_id: params.interaction_id,
                status: InteractionResolveStatus::AlreadyResolved,
            });
        }
    }
    let status = resolve_interaction_authoritative(&shared, &params)
        .await
        .map_err(|error| map_loom_error(error, error_codes::INTERNAL_ERROR))?
        .unwrap_or(InteractionResolveStatus::Unknown);
    to_value(InteractionResolveResult {
        interaction_id: params.interaction_id,
        status,
    })
}
