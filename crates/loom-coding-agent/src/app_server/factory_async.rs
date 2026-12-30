//! Asynchronous app-server backend factory wiring session and execution
//! contributors into coding-agent sessions.

use std::path::PathBuf;
use std::sync::Arc;

use loom_app_server::{AsyncBackendFactory, BackendRequest, SessionBackend};
use loom_core::{ErrorKind, LoomError, ModelProvider};
use serde_json::json;

use crate::config::Config;
use crate::session::CodingSession;
use crate::subagent::child_metadata;

use super::{
    ChildCodingSessionBackend, CodingSessionBackend, SubagentHostRegistry, cwd_matches,
    map_missing_session, profile,
};

/// Asynchronous backend factory sharing a server-level
/// [`SubagentHostRegistry`] and attaching session/execution contributors before
/// returning each root session backend.
pub fn app_server_factory_async_with_registry(
    workspace: PathBuf,
    config: Config,
    provider_override: Option<Arc<dyn ModelProvider>>,
    options: crate::session::SessionOptions,
    registry: SubagentHostRegistry,
) -> AsyncBackendFactory {
    use crate::session::services::{catalog_for_options, options_api_key_store};
    Arc::new(move |request: BackendRequest| {
        let workspace = workspace.clone();
        let config = config.clone();
        let provider_override = provider_override.clone();
        let options = options.clone();
        let registry = registry.clone();
        Box::pin(async move {
            if let Some(cwd) = &request.cwd
                && !cwd_matches(cwd, &workspace)
            {
                return Err(LoomError::new(
                    ErrorKind::InvalidRequest,
                    format!(
                        "session cwd `{cwd}` does not match the server workspace `{}`",
                        workspace.display()
                    ),
                ));
            }
            let mut session_config = config;
            let env_store = options_api_key_store(&options);
            let catalog = catalog_for_options(&session_config, &options);
            let services = crate::session::SessionServices::new(&workspace, options.clone());
            let store = services.session_store();
            if registry.store().is_none() {
                registry.set_store(store.clone());
            }
            if let Some(session_id) = request.session_id.as_deref() {
                if let Some((parent_id, host)) =
                    registry.resolve_child(session_id, Some(store.as_ref()))
                {
                    return Ok(Box::new(ChildCodingSessionBackend::new(
                        session_id.to_string(),
                        parent_id,
                        Some(host),
                        registry,
                        store,
                        session_config,
                        catalog,
                        services,
                        provider_override,
                    )) as Box<dyn SessionBackend>);
                }
                if let Ok(existing) = store.load(session_id)
                    && let Some(meta) = child_metadata(&existing)
                    && let Some(parent_id) = meta.parent_session_id
                    && parent_id != session_id
                {
                    return Ok(Box::new(ChildCodingSessionBackend::new(
                        session_id.to_string(),
                        parent_id,
                        None,
                        registry,
                        store,
                        session_config,
                        catalog,
                        services,
                        provider_override,
                    )) as Box<dyn SessionBackend>);
                }
            }
            let resolved_profile = if request.session_id.is_none()
                && let Some(profile_name) = request.profile.as_deref()
            {
                let provider_hint = session_config.provider.as_deref().unwrap_or("openai");
                let def = profile::resolve_main_agent_profile(
                    &workspace,
                    Some(services.config_dir()),
                    &session_config,
                    &catalog,
                    provider_hint,
                    profile_name,
                )?;
                profile::apply_profile_to_config(
                    &mut session_config,
                    &def,
                    request.model.is_some(),
                )?;
                Some(def)
            } else {
                None
            };
            let mut session = if let Some(provider) = &provider_override {
                let resolved = crate::session::resolve_requested_model_with_env(
                    &mut session_config,
                    &catalog,
                    request.model.as_deref(),
                    &|key| {
                        if key == "LOOM_MODEL" {
                            None
                        } else {
                            env_store.get(key)
                        }
                    },
                )?;
                match request.session_id {
                    Some(session_id) => {
                        CodingSession::resume_async_with_provider_and_resolved_and_options(
                            workspace,
                            session_config,
                            &session_id,
                            resolved,
                            provider.clone(),
                            request.model.is_none(),
                            options,
                        )
                        .await
                    }
                    None => {
                        CodingSession::new_async_with_provider_and_resolved_and_options(
                            workspace,
                            session_config,
                            resolved,
                            provider.clone(),
                            options,
                        )
                        .await
                    }
                }
                .map_err(map_missing_session)?
            } else {
                let resolved = crate::session::resolve_requested_model_with_env(
                    &mut session_config,
                    &catalog,
                    request.model.as_deref(),
                    &|key| env_store.get(key),
                )?;
                match request.session_id {
                    Some(session_id) if request.model.is_some() => {
                        CodingSession::resume_async_with_config_and_resolved_explicit_model_and_options(
                            workspace,
                            session_config,
                            &session_id,
                            resolved,
                            options,
                        )
                        .await
                    }
                    Some(session_id) => {
                        CodingSession::resume_async_with_config_and_resolved_and_options(
                            workspace,
                            session_config,
                            &session_id,
                            resolved,
                            options,
                        )
                        .await
                    }
                    None => {
                        CodingSession::new_async_with_config_and_resolved_and_options(
                            workspace,
                            session_config,
                            resolved,
                            options,
                        )
                        .await
                    }
                }
                .map_err(map_missing_session)?
            };
            if let Some(def) = &resolved_profile {
                profile::apply_profile_to_session(&mut session, def, false)?;
                let _ = session.store().append(
                    session.session_id(),
                    loom_session::EntryKind::Custom {
                        namespace: Some("profile".to_string()),
                        data: json!({
                            "name": def.name,
                            "color": def.color,
                        }),
                    },
                );
            }
            Ok(
                Box::new(CodingSessionBackend::new(session).with_registry(registry))
                    as Box<dyn SessionBackend>,
            )
        })
    })
}
