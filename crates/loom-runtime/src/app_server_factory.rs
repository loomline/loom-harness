//! Sync and async app-server backend factories over [`RuntimeSession`].

use std::sync::Arc;

use loom_app_server::{ApprovalRecorder, AsyncBackendFactory, BackendFactory, BackendRequest};
use loom_core::{ErrorKind, LoomError, ModelProvider};

use crate::app_server::RuntimeSessionBackend;
use crate::catalog::{
    EnvKeys, apply_persisted_model, resolve_requested_model, try_build_catalog_with_base,
};
use crate::config::RuntimeConfig;
use crate::paths::SessionPaths;
use crate::services::{SessionOptions, SessionServices};
use crate::session::{RuntimeHooks, RuntimeSession};

/// Builds the synchronous backend factory used by `serve`: creates new sessions
/// or resumes persisted ones using explicit paths, config, options, hooks, and
/// an optional provider override.
///
/// Fails closed if `hooks` has registered async
/// [`crate::SessionContributor`]s; use [`app_server_factory_async`] in that
/// case.
pub fn app_server_factory(
    paths: SessionPaths,
    config: RuntimeConfig,
    options: SessionOptions,
    hooks: RuntimeHooks,
    provider_override: Option<Arc<dyn ModelProvider>>,
) -> BackendFactory {
    app_server_factory_with_default_model(paths, config, options, hooks, provider_override, "")
}

/// Synchronous backend factory variant with an explicit fallback model id used
/// when neither the request nor the config selects a model.
pub fn app_server_factory_with_default_model(
    paths: SessionPaths,
    config: RuntimeConfig,
    options: SessionOptions,
    hooks: RuntimeHooks,
    provider_override: Option<Arc<dyn ModelProvider>>,
    default_model: &'static str,
) -> BackendFactory {
    build_app_server_factory(
        paths,
        config,
        options,
        hooks,
        provider_override,
        default_model,
        None,
    )
}

/// Synchronous backend factory variant that installs a host-supplied approval
/// recorder on every created backend. Registered
/// [`crate::ApprovalRecorderWrapper`]s are applied around it in order.
pub fn app_server_factory_with_approval_recorder(
    paths: SessionPaths,
    config: RuntimeConfig,
    options: SessionOptions,
    hooks: RuntimeHooks,
    provider_override: Option<Arc<dyn ModelProvider>>,
    approval_recorder: Arc<dyn ApprovalRecorder>,
) -> BackendFactory {
    build_app_server_factory(
        paths,
        config,
        options,
        hooks,
        provider_override,
        "",
        Some(approval_recorder),
    )
}

/// Asynchronous backend factory supporting [`crate::SessionContributor`] attach
/// and rollback before returning a backend, and bounded async teardown on
/// session close.
pub fn app_server_factory_async(
    paths: SessionPaths,
    config: RuntimeConfig,
    options: SessionOptions,
    hooks: RuntimeHooks,
    provider_override: Option<Arc<dyn ModelProvider>>,
) -> AsyncBackendFactory {
    app_server_factory_async_with_default_model(
        paths,
        config,
        options,
        hooks,
        provider_override,
        "",
    )
}

/// Asynchronous backend factory variant with an explicit fallback model id.
pub fn app_server_factory_async_with_default_model(
    paths: SessionPaths,
    config: RuntimeConfig,
    options: SessionOptions,
    hooks: RuntimeHooks,
    provider_override: Option<Arc<dyn ModelProvider>>,
    default_model: &'static str,
) -> AsyncBackendFactory {
    build_app_server_factory_async(
        paths,
        config,
        options,
        hooks,
        provider_override,
        default_model,
        None,
    )
}

/// Asynchronous backend factory variant installing a host-supplied base
/// [`ApprovalRecorder`], wrapped in order by all registered
/// [`crate::ApprovalRecorderWrapper`]s (including contributor wrappers).
pub fn app_server_factory_async_with_approval_recorder(
    paths: SessionPaths,
    config: RuntimeConfig,
    options: SessionOptions,
    hooks: RuntimeHooks,
    provider_override: Option<Arc<dyn ModelProvider>>,
    approval_recorder: Arc<dyn ApprovalRecorder>,
) -> AsyncBackendFactory {
    build_app_server_factory_async(
        paths,
        config,
        options,
        hooks,
        provider_override,
        "",
        Some(approval_recorder),
    )
}

fn resolve_factory_model(
    paths: &SessionPaths,
    config: &RuntimeConfig,
    options: &SessionOptions,
    hooks: &RuntimeHooks,
    default_model: &str,
    request: &BackendRequest,
) -> Result<(RuntimeConfig, crate::catalog::ResolvedModel), LoomError> {
    let mut session_config = config.clone();
    let services = SessionServices::new(paths.clone(), options.clone());
    let catalog =
        try_build_catalog_with_base(&session_config, services.base_model_catalog().clone())?;
    let env_store = services.api_key_store();
    let env_keys = hooks
        .env_keys
        .clone()
        .unwrap_or_else(|| EnvKeys::new("", "", ""));
    let env = |key: &str| {
        if key.is_empty() {
            None
        } else {
            env_store.get(key)
        }
    };
    if request.model.is_none()
        && let Some(session_id) = request.session_id.as_deref()
        && let Ok(existing) = services.session_store().load(session_id)
    {
        apply_persisted_model(&mut session_config, &catalog, &existing);
    }
    let resolved = resolve_requested_model(
        &mut session_config,
        &catalog,
        &env_keys,
        default_model,
        request.model.as_deref(),
        &env,
    )?;
    Ok((session_config, resolved))
}

fn wrap_backend(
    session: RuntimeSession,
    approval_recorder: Option<Arc<dyn ApprovalRecorder>>,
) -> Box<dyn loom_app_server::SessionBackend> {
    let backend = RuntimeSessionBackend::new(session);
    let backend = match approval_recorder {
        Some(recorder) => backend.with_approval_recorder(recorder),
        None => backend,
    };
    Box::new(backend)
}

fn build_app_server_factory(
    paths: SessionPaths,
    config: RuntimeConfig,
    options: SessionOptions,
    hooks: RuntimeHooks,
    provider_override: Option<Arc<dyn ModelProvider>>,
    default_model: &'static str,
    approval_recorder: Option<Arc<dyn ApprovalRecorder>>,
) -> BackendFactory {
    Arc::new(move |request: BackendRequest| {
        let (session_config, resolved) =
            resolve_factory_model(&paths, &config, &options, &hooks, default_model, &request)?;
        let session = match request.session_id {
            Some(session_id) => RuntimeSession::resume(
                paths.clone(),
                session_config,
                resolved,
                session_id,
                provider_override.clone(),
                options.clone(),
                hooks.clone(),
            ),
            None => RuntimeSession::new(
                paths.clone(),
                session_config,
                resolved,
                provider_override.clone(),
                options.clone(),
                hooks.clone(),
            ),
        }
        .map_err(map_missing_session)?;
        Ok(wrap_backend(session, approval_recorder.clone()))
    })
}

fn build_app_server_factory_async(
    paths: SessionPaths,
    config: RuntimeConfig,
    options: SessionOptions,
    hooks: RuntimeHooks,
    provider_override: Option<Arc<dyn ModelProvider>>,
    default_model: &'static str,
    approval_recorder: Option<Arc<dyn ApprovalRecorder>>,
) -> AsyncBackendFactory {
    Arc::new(move |request: BackendRequest| {
        let paths = paths.clone();
        let config = config.clone();
        let options = options.clone();
        let hooks = hooks.clone();
        let provider_override = provider_override.clone();
        let approval_recorder = approval_recorder.clone();
        Box::pin(async move {
            let (session_config, resolved) =
                resolve_factory_model(&paths, &config, &options, &hooks, default_model, &request)?;
            let session = match request.session_id {
                Some(session_id) => {
                    RuntimeSession::resume_async(
                        paths,
                        session_config,
                        resolved,
                        session_id,
                        provider_override,
                        options,
                        hooks,
                    )
                    .await
                }
                None => {
                    RuntimeSession::new_async(
                        paths,
                        session_config,
                        resolved,
                        provider_override,
                        options,
                        hooks,
                    )
                    .await
                }
            }
            .map_err(map_missing_session)?;
            Ok(wrap_backend(session, approval_recorder))
        })
    })
}

fn map_missing_session(error: LoomError) -> LoomError {
    if error.kind == ErrorKind::Session && error.message.starts_with("session not found") {
        LoomError::new(ErrorKind::NotFound, error.message)
    } else {
        error
    }
}
