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
use crate::handlers::subsession::{ensure_not_killed, ensure_not_killed_locked};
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
    // `params.save_as_default` is accepted for forward compatibility until a
    // host provides an optional default-persistence callback on the backend.
    let _save_as_default = params.save_as_default;
    let runtime = load_or_get(state, &params.session_id).await?;
    ensure_not_killed(&runtime)?;
    let (is_running, is_paused) = {
        let state = runtime.shared.state.lock().await;
        (
            state.active.is_some(),
            runtime.shared.pause_reason().is_some(),
        )
    };
    if is_running || is_paused {
        if let Some(handle) = runtime.shared.model_switch_handle() {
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
                crate::backend::ModelSwitchOutcome::Queued { model, provider } => (model, provider),
            };
            {
                let mut runtime_state = runtime.shared.state.lock().await;
                runtime_state.model = Some(effective_model.clone());
                runtime_state.provider = effective_provider.clone();
                let mut info = runtime_state.info.clone();
                info.model = Some(effective_model.clone());
                info.provider = effective_provider.clone();
                runtime
                    .shared
                    .update_info_locked(&mut runtime_state, info)
                    .await;
            }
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
    let mut backend = runtime.backend.lock().await;
    ensure_not_killed_locked(&runtime, backend.as_ref())?;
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
    ensure_not_killed(&runtime)?;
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
        let mut backend = runtime.backend.lock().await;
        ensure_not_killed_locked(&runtime, backend.as_ref())?;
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
    // `params.save_as_default` is accepted for forward compatibility until a
    // host provides an optional default-persistence callback on the backend.
    let _save_as_default = params.save_as_default;
    if level.is_empty() {
        return Err(RpcError::invalid_params("thinking level must not be empty"));
    }
    let runtime = load_or_get(state, &params.session_id).await?;
    ensure_not_killed(&runtime)?;
    ensure_idle(
        &runtime,
        "cannot change thinking level while a turn is running",
    )
    .await?;
    let mut backend = runtime.backend.lock().await;
    ensure_not_killed_locked(&runtime, backend.as_ref())?;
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
