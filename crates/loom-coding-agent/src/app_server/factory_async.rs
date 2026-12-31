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

use super::child_backend::ModelSessionContext;
use super::factory::{cwd_matches, map_missing_session};
use super::{ChildCodingSessionBackend, CodingSessionBackend, SubagentHostRegistry, profile};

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
                        ModelSessionContext {
                            store,
                            config: session_config,
                            catalog,
                            services,
                            provider_override,
                        },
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
                        ModelSessionContext {
                            store,
                            config: session_config,
                            catalog,
                            services,
                            provider_override,
                        },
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
            let explicit_model = request.model.is_some();
            let resolved = if provider_override.is_some() {
                crate::session::resolve_requested_model_with_env(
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
                )?
            } else {
                crate::session::resolve_requested_model_with_env(
                    &mut session_config,
                    &catalog,
                    request.model.as_deref(),
                    &|key| env_store.get(key),
                )?
            };
            let mut builder = CodingSession::builder(&workspace)
                .config(session_config)
                .provider_override(provider_override)
                .options(options);
            builder = if explicit_model {
                builder.resolved_explicit(resolved)
            } else {
                builder.resolved(resolved)
            };
            if let Some(session_id) = request.session_id {
                builder = builder.resume(session_id);
            }
            let mut session = builder.build_async().await.map_err(map_missing_session)?;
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
