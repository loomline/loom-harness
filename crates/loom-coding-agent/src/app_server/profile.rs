//! Resolves and applies `mainAgent: true` profile definitions for
//! `session/create` and `session/fork`.

use std::path::Path;

use loom_core::{ErrorKind, LoomError, PermissionMode};
use loom_providers::ModelCatalog;
use loom_subagent::SubagentDefinition;

use crate::config::{Config, discover_coding_subagents};
use crate::permission::mode_restrictiveness;
use crate::session::CodingSession;

/// Resolves a requested root-session `profile` through coding-agent subagent
/// discovery. Fails closed if unknown, disabled, or `main_agent == false`.
pub(crate) fn resolve_main_agent_profile(
    workspace: &Path,
    config_dir: Option<&Path>,
    config: &Config,
    catalog: &ModelCatalog,
    provider_name: &str,
    profile_name: &str,
) -> Result<SubagentDefinition, LoomError> {
    let report =
        discover_coding_subagents(workspace, config_dir, config, catalog, provider_name, &[])?;
    report.registry.resolve_main_agent(profile_name)
}

/// Applies profile config hints (model when caller omitted one, thought level,
/// and narrowing-only permission mode) onto a session `Config` before session
/// creation.
pub(crate) fn apply_profile_to_config(
    config: &mut Config,
    profile: &SubagentDefinition,
    explicit_model_requested: bool,
) -> Result<(), LoomError> {
    if !explicit_model_requested && let Some(model_spec) = profile.model.as_deref() {
        if let Some((provider, model)) = model_spec.split_once('/') {
            config.provider = Some(provider.to_string());
            config.model = Some(model.to_string());
        } else {
            config.model = Some(model_spec.to_string());
        }
    }
    if let Some(level) = &profile.thought_level {
        config.thinking = Some(level.clone());
    }
    if let Some(requested_mode) = &profile.permission_mode {
        if !PermissionMode::BUILTIN_MODES.contains(&requested_mode.as_str()) {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                format!(
                    "profile `{}` specifies unknown permission mode `{}`",
                    profile.name,
                    requested_mode.as_str()
                ),
            ));
        }
        let current = crate::config::resolved_permission_mode(config)?;
        if mode_restrictiveness(requested_mode) > mode_restrictiveness(&current) {
            config.permission_mode = Some(requested_mode.as_str().to_string());
        }
    }
    Ok(())
}

/// Applies a resolved profile onto a live [`CodingSession`] (used for both
/// `session/create` and `session/fork`).
pub(crate) fn apply_profile_to_session(
    session: &mut CodingSession,
    profile: &SubagentDefinition,
    override_model: bool,
) -> Result<(), LoomError> {
    session.apply_profile(profile, override_model)
}
