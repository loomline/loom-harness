//! Synchronous app-server backend factory and shared request validation
//! helpers for coding-agent sessions.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use loom_app_server::{BackendFactory, BackendRequest};
use loom_core::{ErrorKind, LoomError, ModelProvider};
use serde_json::json;

use crate::config::Config;
use crate::session::CodingSession;
use crate::subagent::child_metadata;

use super::child_backend::ModelSessionContext;
use super::{ChildCodingSessionBackend, CodingSessionBackend, SubagentHostRegistry, profile};

/// Builds the backend factory used by `serve`: creates new sessions or
/// resumes persisted ones in `workspace` under the layered config.
pub fn app_server_factory(
    workspace: PathBuf,
    config: Config,
    provider_override: Option<Arc<dyn ModelProvider>>,
) -> BackendFactory {
    app_server_factory_with_options(
        workspace,
        config,
        provider_override,
        crate::session::SessionOptions::default(),
    )
}

/// Backend factory variant using injected session options (stores, config
/// dir, model catalog, resource loader, event sink, clock, credentials).
pub fn app_server_factory_with_options(
    workspace: PathBuf,
    config: Config,
    provider_override: Option<Arc<dyn ModelProvider>>,
    options: crate::session::SessionOptions,
) -> BackendFactory {
    app_server_factory_with_registry(
        workspace,
        config,
        provider_override,
        options,
        SubagentHostRegistry::new(),
    )
}

/// Backend factory variant sharing a server-level [`SubagentHostRegistry`] so
/// child sessions always load as [`ChildCodingSessionBackend`] instead of root
/// [`CodingSession`] instances.
pub fn app_server_factory_with_registry(
    workspace: PathBuf,
    config: Config,
    provider_override: Option<Arc<dyn ModelProvider>>,
    options: crate::session::SessionOptions,
    registry: SubagentHostRegistry,
) -> BackendFactory {
    use crate::session::services::{catalog_for_options, options_api_key_store};
    Arc::new(move |request: BackendRequest| {
        crate::host::contributors::ensure_no_async_contributors(&options)?;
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
        let mut session_config = config.clone();
        let env_store = options_api_key_store(&options);
        let catalog = catalog_for_options(&session_config, &options);
        let services = crate::session::SessionServices::new(&workspace, options.clone());
        let store = services.session_store();
        if registry.store().is_none() {
            registry.set_store(store.clone());
        }

        // Single-owner routing: any child session (live in a parent host OR
        // persisted with ChildMetadata.parent_session_id) loads as a narrowed
        // ChildCodingSessionBackend, never a root CodingSession.
        if let Some(session_id) = request.session_id.as_deref() {
            if let Some((parent_id, host)) =
                registry.resolve_child(session_id, Some(store.as_ref()))
            {
                return Ok(Box::new(ChildCodingSessionBackend::new(
                    session_id.to_string(),
                    parent_id,
                    Some(host),
                    registry.clone(),
                    ModelSessionContext {
                        store,
                        config: session_config,
                        catalog,
                        services,
                        provider_override: provider_override.clone(),
                    },
                )));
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
                    registry.clone(),
                    ModelSessionContext {
                        store,
                        config: session_config,
                        catalog,
                        services,
                        provider_override: provider_override.clone(),
                    },
                )));
            }
        }

        // Resolve optional root-session profile before creating the session
        // (fail closed if unknown, disabled, or mainAgent == false).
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
            profile::apply_profile_to_config(&mut session_config, &def, request.model.is_some())?;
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
            // Real providers are built by CodingSession from the resolved model so
            // set_model and persisted ModelChange select the matching adapter.
            crate::session::resolve_requested_model_with_env(
                &mut session_config,
                &catalog,
                request.model.as_deref(),
                &|key| env_store.get(key),
            )?
        };
        let mut builder = CodingSession::builder(&workspace)
            .config(session_config)
            .provider_override(provider_override.clone())
            .options(options.clone());
        builder = if explicit_model {
            builder.resolved_explicit(resolved)
        } else {
            builder.resolved(resolved)
        };
        if let Some(session_id) = request.session_id {
            builder = builder.resume(session_id);
        }
        let mut session = builder.build().map_err(map_missing_session)?;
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
        Ok(Box::new(
            CodingSessionBackend::new(session).with_registry(registry.clone()),
        ))
    })
}

pub(super) fn map_missing_session(error: LoomError) -> LoomError {
    if error.kind == ErrorKind::Session && error.message.starts_with("session not found") {
        LoomError::new(ErrorKind::NotFound, error.message)
    } else {
        error
    }
}

/// A session's requested working directory must name the server workspace.
pub(super) fn cwd_matches(cwd: &str, workspace: &Path) -> bool {
    let requested = Path::new(cwd);
    if requested == workspace {
        return true;
    }
    match (
        std::fs::canonicalize(requested),
        std::fs::canonicalize(workspace),
    ) {
        (Ok(requested), Ok(workspace)) => requested == workspace,
        _ => false,
    }
}
