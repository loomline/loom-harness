use std::sync::Arc;

use loom_protocol::jsonrpc::{Request, RpcError};
use loom_protocol::params::{
    SessionSetModelParams, SessionSetPermissionModeParams, SessionSetThinkingParams,
};
use loom_protocol::results::{
    SessionSetModelResult, SessionSetPermissionModeResult, SessionSetThinkingResult,
};
use serde_json::Value;

use super::{emit_control_updates, ensure_idle, map_backend_error};
use crate::facets::unsupported_facet_error;
use crate::handlers::session::load_or_get;
use crate::handlers::subsession::{ensure_mutable, ensure_mutable_locked};
use crate::handlers::{parse_params, to_value};
use crate::runtime::{apply_context_info, drain_extension_and_ui_updates};
use crate::server::ConnectionState;

pub(in crate::handlers) async fn session_set_model(
    state: &Arc<ConnectionState>,
    request: &Request,
) -> Result<Value, RpcError> {
    let params: SessionSetModelParams = parse_params(request)?;
    if params.model.trim().is_empty() {
        return Err(RpcError::invalid_params("model must not be empty"));
    }
    let explicit_provider = match params.provider.as_deref() {
        Some(provider) => {
            let trimmed = provider.trim();
            if trimmed.is_empty() {
                return Err(RpcError::invalid_params("provider must not be empty"));
            }
            Some(trimmed)
        }
        None => None,
    };
    if params.save_as_default {
        return Err(RpcError::invalid_params(
            "save_as_default is not supported by this server",
        ));
    }
    let runtime = load_or_get(state, &params.session_id).await?;
    ensure_mutable(&runtime)?;
    let (is_running, is_paused) = {
        let state = runtime.shared.state.lock().await;
        // Reject non-turn exclusive operations before taking the lock-free
        // handle path on paused sessions so model state never mutates mid-op.
        if state.is_non_turn_op_running() {
            state.ensure_idle_for("change model")?;
        }
        (
            state.is_turn_running(),
            runtime.shared.pause_reason().is_some(),
        )
    };
    if is_running || is_paused {
        if let Some(handle) = runtime.shared.model_switch_handle() {
            let _model_guard = runtime.shared.model_switch_lock.lock().await;
            let outcome = handle
                .request_model_switch_with_provider(&params.model, explicit_provider)
                .map_err(map_backend_error)?;
            let (effective_model, effective_provider) = match outcome {
                crate::backend::ModelSwitchOutcome::Applied {
                    model,
                    provider,
                    woke_paused,
                } => {
                    if woke_paused {
                        runtime.shared.set_pause_reason(None);
                    }
                    (model, provider)
                }
                crate::backend::ModelSwitchOutcome::Queued { model, provider } => {
                    // Queued switches apply at the next turn/model-call boundary;
                    // keep reporting the active model and window until then.
                    return to_value(SessionSetModelResult {
                        session_id: runtime.shared.session_id.clone(),
                        model,
                        provider,
                    });
                }
            };
            // Use try_lock so a concurrent turn holding the backend never blocks
            // or deadlocks this control RPC; context metadata refreshes when free.
            let mut backend_guard = runtime.backend.try_lock().ok();
            let drained = backend_guard.as_mut().map(|backend| {
                let context_window = backend.context_window();
                let context_usage = backend.context_usage();
                let mut info = backend.session_info();
                apply_context_info(&mut info, context_window, context_usage);
                let updates = drain_extension_and_ui_updates(backend.as_mut());
                (context_window, info, updates)
            });
            drop(backend_guard);

            let mut drained_context = None;
            if let Some((context_window, mut info, (ext, content, ui))) = drained {
                emit_control_updates(&runtime, ext, content, ui).await;
                info.model = Some(effective_model.clone());
                info.provider = effective_provider.clone();
                drained_context = Some((context_window, info));
            }
            let mut runtime_state = runtime.shared.state.lock().await;
            runtime_state.model = Some(effective_model.clone());
            runtime_state.provider = effective_provider.clone();
            let mut info = runtime_state.info.clone();
            info.model = Some(effective_model.clone());
            info.provider = effective_provider.clone();
            if let Some((context_window, drained_info)) = drained_context {
                runtime_state.context_window = context_window;
                info.context = drained_info.context;
            }
            runtime
                .shared
                .update_info_locked(&mut runtime_state, info)
                .await;
            return to_value(SessionSetModelResult {
                session_id: runtime.shared.session_id.clone(),
                model: effective_model,
                provider: effective_provider,
            });
        }
        if is_running {
            return Err(RpcError::invalid_state(
                "cannot change model while a turn is running",
            ));
        }
    }
    ensure_idle(&runtime, "cannot change model while a turn is running").await?;
    let _model_guard = runtime.shared.model_switch_lock.lock().await;
    let mut backend = runtime.backend.lock().await;
    ensure_mutable_locked(&runtime, backend.as_ref())?;
    ensure_idle(&runtime, "cannot change model while a turn is running").await?;
    let control = backend.control_facet_mut().ok_or_else(|| {
        map_backend_error(unsupported_facet_error(
            "control",
            "backend does not support model selection",
        ))
    })?;
    control
        .set_model_with_provider(&params.model, explicit_provider)
        .await
        .map_err(map_backend_error)?;
    runtime.shared.sync_from_backend(backend.as_ref());
    let backend_info = backend.session_info();
    let backend_model = backend.model();
    let backend_provider = backend.provider();
    let context_window = backend.context_window();
    let context_usage = backend.context_usage();
    let (extension_updates, content_updates, ui_updates) =
        drain_extension_and_ui_updates(backend.as_mut());
    drop(backend);
    emit_control_updates(&runtime, extension_updates, content_updates, ui_updates).await;
    let effective_model = backend_info
        .model
        .clone()
        .or(backend_model)
        .unwrap_or_else(|| params.model.clone());
    let effective_provider = backend_info.provider.clone().or(backend_provider);
    {
        let mut runtime_state = runtime.shared.state.lock().await;
        runtime_state.model = Some(effective_model.clone());
        runtime_state.provider = effective_provider.clone();
        runtime_state.context_window = context_window;
        let mut info = runtime_state.info.clone();
        info.model = Some(effective_model.clone());
        info.provider = effective_provider.clone();
        apply_context_info(&mut info, context_window, context_usage);
        runtime
            .shared
            .update_info_locked(&mut runtime_state, info)
            .await;
    }
    to_value(SessionSetModelResult {
        session_id: runtime.shared.session_id.clone(),
        model: effective_model,
        provider: effective_provider,
    })
}

pub(in crate::handlers) async fn session_set_permission_mode(
    state: &Arc<ConnectionState>,
    request: &Request,
) -> Result<Value, RpcError> {
    let params: SessionSetPermissionModeParams = parse_params(request)?;
    let target_mode = if let Some(desc) = state
        .config
        .capabilities
        .resolve_permission_mode(&params.mode)
    {
        if !state.config.capabilities.permission_modes.is_empty()
            && !state.config.capabilities.allows_permission_mode(&desc.id)
        {
            return Err(RpcError::invalid_params(format!(
                "unknown permission mode: {}",
                params.mode
            )));
        }
        if let Some(disabled) = &desc.disabled_reason {
            return Err(RpcError::invalid_params(format!(
                "permission mode `{}` is disabled: {disabled}",
                desc.id
            )));
        }
        desc.id.clone()
    } else if state
        .config
        .capabilities
        .allows_permission_mode(&params.mode)
    {
        params.mode.trim().to_string()
    } else {
        return Err(RpcError::invalid_params(format!(
            "unknown permission mode: {}",
            params.mode
        )));
    };
    let runtime = load_or_get(state, &params.session_id).await?;
    ensure_mutable(&runtime)?;
    // Prefer the lock-free mid-turn handle so mode switches succeed while a
    // turn or approval holds the backend lock.
    let effective_mode = if let Some(handle) = runtime.shared.permission_mode_switch_handle() {
        let _mode_guard = runtime.shared.permission_mode_switch_lock.lock().await;
        let effective = handle
            .set_permission_mode(&target_mode)
            .map_err(map_backend_error)?;
        let mut runtime_state = runtime.shared.state.lock().await;
        let mut info = runtime_state.info.clone();
        info.permission_mode = Some(effective.clone());
        runtime
            .shared
            .update_info_locked(&mut runtime_state, info)
            .await;
        effective
    } else {
        ensure_idle(
            &runtime,
            "cannot change permission mode while a turn is running",
        )
        .await?;
        let mut backend = runtime.backend.lock().await;
        ensure_mutable_locked(&runtime, backend.as_ref())?;
        ensure_idle(
            &runtime,
            "cannot change permission mode while a turn is running",
        )
        .await?;
        let control = backend.control_facet_mut().ok_or_else(|| {
            map_backend_error(unsupported_facet_error(
                "control",
                "backend does not support permission modes",
            ))
        })?;
        control
            .set_permission_mode(&target_mode)
            .await
            .map_err(map_backend_error)?;
        let effective = backend
            .session_info()
            .permission_mode
            .unwrap_or_else(|| target_mode.clone());
        let (extension_updates, content_updates, ui_updates) =
            drain_extension_and_ui_updates(backend.as_mut());
        drop(backend);
        emit_control_updates(&runtime, extension_updates, content_updates, ui_updates).await;
        let mut runtime_state = runtime.shared.state.lock().await;
        let mut info = runtime_state.info.clone();
        info.permission_mode = Some(effective.clone());
        runtime
            .shared
            .update_info_locked(&mut runtime_state, info)
            .await;
        effective
    };
    to_value(SessionSetPermissionModeResult {
        session_id: runtime.shared.session_id.clone(),
        mode: effective_mode,
    })
}

pub(in crate::handlers) async fn session_set_thinking(
    state: &Arc<ConnectionState>,
    request: &Request,
) -> Result<Value, RpcError> {
    let params: SessionSetThinkingParams = parse_params(request)?;
    let level = params.level.trim().to_string();
    if params.save_as_default {
        return Err(RpcError::invalid_params(
            "save_as_default is not supported by this server",
        ));
    }
    if level.is_empty() {
        return Err(RpcError::invalid_params("thinking level must not be empty"));
    }
    let runtime = load_or_get(state, &params.session_id).await?;
    ensure_mutable(&runtime)?;
    ensure_idle(
        &runtime,
        "cannot change thinking level while a turn is running",
    )
    .await?;
    let mut backend = runtime.backend.lock().await;
    ensure_mutable_locked(&runtime, backend.as_ref())?;
    ensure_idle(
        &runtime,
        "cannot change thinking level while a turn is running",
    )
    .await?;
    let control = backend.control_facet_mut().ok_or_else(|| {
        map_backend_error(unsupported_facet_error(
            "control",
            "backend does not support thinking levels",
        ))
    })?;
    control
        .set_thinking_level(&level)
        .await
        .map_err(map_backend_error)?;
    let effective = backend
        .session_info()
        .thinking_level
        .unwrap_or_else(|| level.clone());
    let (extension_updates, content_updates, ui_updates) =
        drain_extension_and_ui_updates(backend.as_mut());
    drop(backend);
    emit_control_updates(&runtime, extension_updates, content_updates, ui_updates).await;
    {
        let mut runtime_state = runtime.shared.state.lock().await;
        let mut info = runtime_state.info.clone();
        info.thinking_level = Some(effective.clone());
        runtime
            .shared
            .update_info_locked(&mut runtime_state, info)
            .await;
    }
    to_value(SessionSetThinkingResult {
        session_id: runtime.shared.session_id.clone(),
        thinking_level: effective,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use loom_artifacts::FileBlobStore;
    use loom_core::{ErrorKind, LoomError};
    use loom_protocol::{error_codes, methods};
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test]
    async fn save_as_default_true_fails_closed_before_loading_or_mutating_session() {
        let dir = tempfile::tempdir().unwrap();
        let (outbound, _rx) = tokio::sync::mpsc::channel(8);
        let config = crate::server::ServerConfig::new(Arc::new(FileBlobStore::for_dir(
            dir.path().join("blobs"),
        )));
        let factory_calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = factory_calls.clone();
        let factory: crate::backend::BackendFactory = Arc::new(move |_| {
            calls_ref.fetch_add(1, Ordering::SeqCst);
            Err(LoomError::new(ErrorKind::Internal, "should not be called"))
        });
        let state = Arc::new(ConnectionState::new(config, factory, outbound));

        let model_err = session_set_model(
            &state,
            &Request::new(1, methods::SESSION_SET_MODEL).with_params(json!({
                "session_id": "s1",
                "model": "gpt-test",
                "save_as_default": true
            })),
        )
        .await
        .expect_err("save_as_default must fail closed for session/set_model");
        assert_eq!(model_err.code, error_codes::INVALID_PARAMS);

        let thinking_err = session_set_thinking(
            &state,
            &Request::new(2, methods::SESSION_SET_THINKING).with_params(json!({
                "session_id": "s1",
                "level": "high",
                "save_as_default": true
            })),
        )
        .await
        .expect_err("save_as_default must fail closed for session/set_thinking");
        assert_eq!(thinking_err.code, error_codes::INVALID_PARAMS);

        assert_eq!(factory_calls.load(Ordering::SeqCst), 0);
    }

    struct NullSteer;
    impl crate::backend::SteerSink for NullSteer {
        fn steer(&self, _input: loom_core::AgentInput) -> bool {
            true
        }
    }

    struct BusyFallbackBackend {
        session_id: String,
        store: Arc<dyn loom_session::SessionStore>,
    }

    #[async_trait::async_trait]
    impl crate::facets::ControlFacet for BusyFallbackBackend {
        async fn set_permission_mode(&mut self, _mode: &str) -> Result<(), LoomError> {
            Ok(())
        }
    }

    #[async_trait::async_trait]
    impl crate::backend::SessionBackend for BusyFallbackBackend {
        fn session_id(&self) -> String {
            self.session_id.clone()
        }
        fn model(&self) -> Option<String> {
            None
        }
        fn store(&self) -> Arc<dyn loom_session::SessionStore> {
            self.store.clone()
        }
        fn set_permission_broker(&mut self, _broker: Option<Arc<dyn loom_core::PermissionBroker>>) {
        }
        fn steering_handle(&self) -> Box<dyn crate::backend::SteerSink> {
            Box::new(NullSteer)
        }
        fn control_facet(&self) -> Option<&dyn crate::facets::ControlFacet> {
            Some(self)
        }
        fn control_facet_mut(&mut self) -> Option<&mut dyn crate::facets::ControlFacet> {
            Some(self)
        }
        async fn run_turn(
            &mut self,
            _input: loom_core::AgentInput,
            _cancel: loom_core::CancellationToken,
            _on_event: &mut (dyn for<'a> FnMut(&'a loom_core::AgentEvent) + Send),
        ) -> Result<loom_core::AgentEndReason, LoomError> {
            Ok(loom_core::AgentEndReason::Completed)
        }
        async fn compact(
            &mut self,
            _cancel: loom_core::CancellationToken,
        ) -> Result<bool, LoomError> {
            Ok(false)
        }
    }

    #[tokio::test]
    async fn set_permission_mode_returns_invalid_state_without_blocking_when_backend_busy() {
        let dir = tempfile::tempdir().unwrap();
        let store: Arc<dyn loom_session::SessionStore> =
            Arc::new(loom_session::FileSessionStore::new(dir.path()));
        let session_id = store.create().unwrap().id;
        let (outbound, _rx) = tokio::sync::mpsc::channel(8);
        let caps = crate::backend::BackendCapabilities {
            permission_modes: vec!["strict".to_string(), "auto".to_string()],
            ..Default::default()
        };
        let config = crate::server::ServerConfig::new(Arc::new(FileBlobStore::for_dir(
            dir.path().join("blobs"),
        )))
        .with_store(store.clone())
        .with_capabilities(caps);
        let factory: crate::backend::BackendFactory =
            Arc::new(|_| Err(LoomError::new(ErrorKind::Internal, "unused")));
        let state = Arc::new(ConnectionState::new(config, factory, outbound.clone()));
        let runtime = Arc::new(crate::runtime::SessionRuntime {
            shared: Arc::new(crate::runtime::RuntimeShared::new(
                session_id.clone(),
                store.clone(),
                outbound,
                8,
            )),
            backend: tokio::sync::Mutex::new(Box::new(BusyFallbackBackend {
                session_id: session_id.clone(),
                store,
            })),
            extension_ui: None,
            extensions_enabled: true,
            ownership: crate::runtime::RuntimeOwnership::Standalone,
            detached: std::sync::atomic::AtomicBool::new(false),
            background_tasks: std::sync::Mutex::new(Vec::new()),
        });
        state
            .ownership
            .insert(session_id.clone(), runtime.clone())
            .await;

        // Mark the runtime as busy (compacting/active turn) and hold the backend
        // lock to simulate an active turn on a generic backend with no lock-free
        // permission_mode_switch_handle().
        runtime.shared.state.lock().await.set_non_turn_op_for_test(
            crate::runtime::ExclusiveOpKind::Compaction,
            loom_core::CancellationToken::new(),
        );
        let _held = runtime.backend.lock().await;
        let res = tokio::time::timeout(
            std::time::Duration::from_millis(200),
            session_set_permission_mode(
                &state,
                &Request::new(1, methods::SESSION_SET_PERMISSION_MODE).with_params(json!({
                    "session_id": session_id,
                    "mode": "auto"
                })),
            ),
        )
        .await
        .expect("session/set_permission_mode must not block when backend lock is held");
        let err = res.expect_err("busy generic backend must return INVALID_STATE");
        assert_eq!(err.code, error_codes::INVALID_STATE);
    }

    struct ConcurrentModelBackend {
        session_id: String,
        store: Arc<dyn loom_session::SessionStore>,
        model: String,
        calls: Arc<std::sync::Mutex<Vec<String>>>,
        first_entered: Arc<tokio::sync::Notify>,
        release_first: Arc<tokio::sync::Notify>,
    }

    #[async_trait::async_trait]
    impl crate::facets::ControlFacet for ConcurrentModelBackend {
        async fn set_model(&mut self, model: &str) -> Result<(), LoomError> {
            let n = {
                let mut calls = self.calls.lock().unwrap();
                calls.push(model.to_string());
                calls.len()
            };
            if n == 1 {
                self.first_entered.notify_one();
                self.release_first.notified().await;
            }
            self.model = model.to_string();
            Ok(())
        }
    }

    #[async_trait::async_trait]
    impl crate::backend::SessionBackend for ConcurrentModelBackend {
        fn session_id(&self) -> String {
            self.session_id.clone()
        }
        fn model(&self) -> Option<String> {
            Some(self.model.clone())
        }
        fn store(&self) -> Arc<dyn loom_session::SessionStore> {
            self.store.clone()
        }
        fn set_permission_broker(&mut self, _broker: Option<Arc<dyn loom_core::PermissionBroker>>) {
        }
        fn steering_handle(&self) -> Box<dyn crate::backend::SteerSink> {
            Box::new(NullSteer)
        }
        fn control_facet(&self) -> Option<&dyn crate::facets::ControlFacet> {
            Some(self)
        }
        fn control_facet_mut(&mut self) -> Option<&mut dyn crate::facets::ControlFacet> {
            Some(self)
        }
        async fn run_turn(
            &mut self,
            _input: loom_core::AgentInput,
            _cancel: loom_core::CancellationToken,
            _on_event: &mut (dyn for<'a> FnMut(&'a loom_core::AgentEvent) + Send),
        ) -> Result<loom_core::AgentEndReason, LoomError> {
            Ok(loom_core::AgentEndReason::Completed)
        }
        async fn compact(
            &mut self,
            _cancel: loom_core::CancellationToken,
        ) -> Result<bool, LoomError> {
            Ok(false)
        }
    }

    #[tokio::test]
    async fn concurrent_idle_set_model_serializes_info_with_final_call() {
        let dir = tempfile::tempdir().unwrap();
        let store: Arc<dyn loom_session::SessionStore> =
            Arc::new(loom_session::FileSessionStore::new(dir.path()));
        let session_id = store.create().unwrap().id;
        let (outbound, _rx) = tokio::sync::mpsc::channel(8);
        let config = crate::server::ServerConfig::new(Arc::new(FileBlobStore::for_dir(
            dir.path().join("blobs"),
        )))
        .with_store(store.clone());
        let factory: crate::backend::BackendFactory =
            Arc::new(|_| Err(LoomError::new(ErrorKind::Internal, "unused")));
        let state = Arc::new(ConnectionState::new(config, factory, outbound.clone()));
        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let first_entered = Arc::new(tokio::sync::Notify::new());
        let release_first = Arc::new(tokio::sync::Notify::new());
        let runtime = Arc::new(crate::runtime::SessionRuntime {
            shared: Arc::new(crate::runtime::RuntimeShared::new(
                session_id.clone(),
                store.clone(),
                outbound,
                8,
            )),
            backend: tokio::sync::Mutex::new(Box::new(ConcurrentModelBackend {
                session_id: session_id.clone(),
                store,
                model: "initial".to_string(),
                calls: calls.clone(),
                first_entered: first_entered.clone(),
                release_first: release_first.clone(),
            })),
            extension_ui: None,
            extensions_enabled: true,
            ownership: crate::runtime::RuntimeOwnership::Standalone,
            detached: std::sync::atomic::AtomicBool::new(false),
            background_tasks: std::sync::Mutex::new(Vec::new()),
        });
        state
            .ownership
            .insert(session_id.clone(), runtime.clone())
            .await;

        let s1 = state.clone();
        let id1 = session_id.clone();
        let t1 = tokio::spawn(async move {
            session_set_model(
                &s1,
                &Request::new(1, methods::SESSION_SET_MODEL).with_params(json!({
                    "session_id": id1,
                    "model": "model-a"
                })),
            )
            .await
        });
        first_entered.notified().await;
        let s2 = state.clone();
        let id2 = session_id.clone();
        let t2 = tokio::spawn(async move {
            session_set_model(
                &s2,
                &Request::new(2, methods::SESSION_SET_MODEL).with_params(json!({
                    "session_id": id2,
                    "model": "model-b"
                })),
            )
            .await
        });
        tokio::task::yield_now().await;
        release_first.notify_one();

        t1.await.unwrap().expect("set_model a");
        t2.await.unwrap().expect("set_model b");
        let last = calls.lock().unwrap().last().cloned().unwrap();
        let info_model = runtime.shared.state.lock().await.info.model.clone();
        assert_eq!(info_model.as_deref(), Some(last.as_str()));
    }

    #[tokio::test]
    async fn set_model_rejects_non_turn_exclusive_op_on_paused_session() {
        struct RecordingModelSwitchHandle {
            calls: Arc<AtomicUsize>,
        }
        impl crate::backend::ModelSwitchHandle for RecordingModelSwitchHandle {
            fn request_model_switch(
                &self,
                model: &str,
            ) -> Result<crate::backend::ModelSwitchOutcome, LoomError> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Ok(crate::backend::ModelSwitchOutcome::Applied {
                    model: model.to_string(),
                    provider: None,
                    woke_paused: true,
                })
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let store: Arc<dyn loom_session::SessionStore> =
            Arc::new(loom_session::FileSessionStore::new(dir.path()));
        let session_id = store.create().unwrap().id;
        let (outbound, _rx) = tokio::sync::mpsc::channel(8);
        let config = crate::server::ServerConfig::new(Arc::new(FileBlobStore::for_dir(
            dir.path().join("blobs"),
        )))
        .with_store(store.clone());
        let factory: crate::backend::BackendFactory =
            Arc::new(|_| Err(LoomError::new(ErrorKind::Internal, "unused")));
        let state = Arc::new(ConnectionState::new(config, factory, outbound.clone()));
        let calls = Arc::new(AtomicUsize::new(0));
        let runtime = Arc::new(crate::runtime::SessionRuntime {
            shared: Arc::new(crate::runtime::RuntimeShared::new(
                session_id.clone(),
                store.clone(),
                outbound,
                8,
            )),
            backend: tokio::sync::Mutex::new(Box::new(BusyFallbackBackend {
                session_id: session_id.clone(),
                store,
            })),
            extension_ui: None,
            extensions_enabled: true,
            ownership: crate::runtime::RuntimeOwnership::Standalone,
            detached: std::sync::atomic::AtomicBool::new(false),
            background_tasks: std::sync::Mutex::new(Vec::new()),
        });
        runtime
            .shared
            .set_model_switch_handle(Some(Arc::new(RecordingModelSwitchHandle {
                calls: calls.clone(),
            })));
        runtime.shared.set_pause_reason(Some("waiting".to_string()));
        state
            .ownership
            .insert(session_id.clone(), runtime.clone())
            .await;

        for kind in [
            crate::runtime::ExclusiveOpKind::Command,
            crate::runtime::ExclusiveOpKind::Compaction,
            crate::runtime::ExclusiveOpKind::BranchOp,
        ] {
            runtime
                .shared
                .state
                .lock()
                .await
                .set_non_turn_op_for_test(kind, loom_core::CancellationToken::new());
            let err = session_set_model(
                &state,
                &Request::new(1, methods::SESSION_SET_MODEL).with_params(json!({
                    "session_id": session_id,
                    "model": "gpt-test"
                })),
            )
            .await
            .expect_err("paused session with active non-turn op must reject set_model");
            assert_eq!(err.code, error_codes::INVALID_STATE);
            runtime
                .shared
                .state
                .lock()
                .await
                .clear_exclusive_op_for_test();
        }
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "lock-free model switch handle must never be invoked during non-turn exclusive ops"
        );
    }
}
