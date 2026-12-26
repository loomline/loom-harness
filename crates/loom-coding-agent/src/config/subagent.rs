use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use loom_core::LoomError;
use loom_providers::{ModelCatalog, ModelInfo, ProviderFactory, WireApi};
use loom_subagent::{
    DEFAULT_AGENTS_MANIFEST_FILENAME, DefinitionDiagnostic, DefinitionSource, DiscoveryConfig,
    DiscoveryReport, LoadedDefinition, ParseOptions, ShadowedDefinition, SubagentDefinition,
    SubagentDefinitionConfig, SubagentOverride, SubagentRegistry, discover_subagents,
};

use super::{Config, ResolvedModel, build_catalog_with_base, resolved_thinking};
use crate::subagent::builtin_subagent_definitions;

fn definition_config_error(name: &str, error: LoomError) -> LoomError {
    LoomError::config(format!(
        "invalid subagent definition `{name}`: {}",
        error.message
    ))
}

fn is_known_provider(config: &Config, provider: &str) -> bool {
    matches!(provider, "anthropic" | "openai" | "openai-responses")
        || config.providers.contains_key(provider)
}

/// Walk ancestors from `workspace` looking for `.git` (file or directory),
/// stopping at the first match.
pub fn detect_git_repo_root(workspace: &Path) -> Option<PathBuf> {
    let start = std::fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
    for ancestor in start.ancestors() {
        if ancestor.join(".git").exists() {
            return Some(ancestor.to_path_buf());
        }
    }
    None
}

fn personal_user_from_env() -> Option<String> {
    for key in ["USER", "USERNAME"] {
        if let Ok(value) = std::env::var(key) {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

fn is_override_only(cfg: &SubagentDefinitionConfig) -> bool {
    cfg.description.is_empty()
        && cfg.prompt.is_none()
        && cfg.tools.is_none()
        && cfg.disallowed_tools.is_empty()
        && cfg.read_only.is_none()
        && cfg.permission_mode.is_none()
        && cfg.max_turns.is_none()
        && cfg.timeout_ms.is_none()
        && cfg.inject_context_files.is_none()
        && cfg.mcp_servers.is_empty()
        && cfg.return_budget.is_none()
        && cfg.color.is_none()
        && cfg.exclude_default_components.is_none()
        && cfg.main_agent.is_none()
        && cfg.subagent.is_none()
        && cfg.dependencies.is_empty()
}

fn to_subagent_override(cfg: &SubagentDefinitionConfig) -> SubagentOverride {
    SubagentOverride {
        enabled: cfg.enabled,
        model: cfg.model.clone(),
        thought_level: cfg.thought_level.clone(),
        background: cfg.background,
    }
}

fn split_subagent_layers(
    config: &Config,
) -> (
    &BTreeMap<String, SubagentDefinitionConfig>,
    Option<&BTreeMap<String, SubagentDefinitionConfig>>,
) {
    if config.subagent_layers_tracked {
        (&config.user_subagents, Some(&config.project_subagents))
    } else {
        (&config.subagents, None)
    }
}

/// Resolve a definition's `model` reference. An explicit `provider/model`
/// names a builtin or configured provider; a bare model id inherits the parent
/// provider. In both cases the model must exist in the catalog under that
/// provider so typos fail closed at config and session load.
pub fn resolve_subagent_model(
    config: &Config,
    catalog: &ModelCatalog,
    parent_provider: &str,
    reference: &str,
) -> Result<ResolvedModel, LoomError> {
    let reference = reference.trim();
    if reference.is_empty() {
        return Err(LoomError::config("subagent model must not be empty"));
    }
    let (provider, model) = match reference.split_once('/') {
        Some((provider, model)) => {
            let provider = provider.trim();
            let model = model.trim();
            if provider.is_empty() || model.is_empty() {
                return Err(LoomError::config(format!(
                    "invalid subagent model `{reference}`; expected `provider/model` or a model id"
                )));
            }
            if !is_known_provider(config, provider) {
                return Err(LoomError::config(format!(
                    "unknown provider `{provider}` for subagent model `{reference}`"
                )));
            }
            (provider.to_string(), model.to_string())
        }
        None => {
            let provider = parent_provider.trim();
            if provider.is_empty() {
                return Err(LoomError::config(format!(
                    "cannot resolve subagent model `{reference}` without a parent provider"
                )));
            }
            (provider.to_string(), reference.to_string())
        }
    };
    let api = config.providers.get(&provider).map_or_else(
        || WireApi::from_provider_kind(&provider),
        |settings| settings.effective_api(&provider),
    );
    let runtime = config.runtime_config();
    let info: ModelInfo =
        loom_runtime::lookup_model_for_provider(&runtime, catalog, &provider, &model)
            .cloned()
            .ok_or_else(|| {
                if let Some(other) = catalog.get(&model) {
                    LoomError::config(format!(
                        "model `{model}` belongs to provider `{}` not `{provider}`",
                        other.provider
                    ))
                } else {
                    LoomError::config(format!(
                        "unknown model `{model}` for subagent provider `{provider}`"
                    ))
                }
            })?;
    let mut params = config.params.clone();
    if params.max_tokens.is_none() && api == WireApi::AnthropicMessages {
        let max_output = info.effective_capabilities().max_output_tokens;
        if max_output > 0 {
            params.max_tokens = Some(u32::try_from(max_output).unwrap_or(u32::MAX));
        }
    }
    params.thinking = resolved_thinking(config)?;
    if let Some(thinking) = &mut params.thinking
        && thinking.enabled
        && let Some(budget) = thinking.budget_tokens
    {
        // Root setup clamps against configured `max_tokens`; a target model
        // with a smaller catalog output limit needs the same clamp so the
        // reply still has room on the target provider.
        let target_max_output = info.effective_capabilities().max_output_tokens;
        let catalog_limit =
            (target_max_output > 0).then(|| u32::try_from(target_max_output).unwrap_or(u32::MAX));
        let limit = match (params.max_tokens, catalog_limit) {
            (Some(max_tokens), Some(catalog)) => Some(max_tokens.min(catalog)),
            (Some(max_tokens), None) => Some(max_tokens),
            (None, Some(catalog)) => Some(catalog),
            (None, None) => None,
        };
        if let Some(limit) = limit {
            let allowed = limit.saturating_sub(1).max(1);
            thinking.budget_tokens = Some(budget.min(allowed).max(1));
        }
    }
    Ok(ResolvedModel {
        model,
        provider,
        base_url: config.base_url.clone().filter(|url| !url.trim().is_empty()),
        params,
        info,
    })
}

pub(crate) fn resolve_definition_model(
    config: &Config,
    catalog: &ModelCatalog,
    parent_provider: &str,
    definition: &SubagentDefinition,
) -> Result<Option<ResolvedModel>, LoomError> {
    definition
        .model
        .as_deref()
        .map(|reference| resolve_subagent_model(config, catalog, parent_provider, reference))
        .transpose()
}

pub fn validate_subagent_config(
    config: &Config,
    catalog: &ModelCatalog,
    parent_provider: &str,
) -> Result<(), LoomError> {
    config.subagent.validate()?;
    for (name, definition_config) in &config.subagents {
        let definition = definition_config.to_definition(name);
        definition
            .validate()
            .map_err(|error| definition_config_error(name, error))?;
        resolve_definition_model(config, catalog, parent_provider, &definition)
            .map_err(|error| definition_config_error(name, error))?;
    }
    Ok(())
}

/// Config-file load validation. The parent provider is not final here (env and
/// CLI flags can override it later), so bare model ids only check catalog
/// existence; provider-ownership checks run when the session resolves its real
/// parent provider via [`validate_subagent_config`].
pub(crate) fn validate_loaded_config_with_factory(
    config: &Config,
    factory: &ProviderFactory,
) -> Result<(), LoomError> {
    let catalog = build_catalog_with_base(config, factory.builtin_catalog());
    config.subagent.validate()?;
    for (name, definition_config) in &config.subagents {
        let definition = definition_config.to_definition(name);
        definition
            .validate()
            .map_err(|error| definition_config_error(name, error))?;
        let Some(reference) = definition.model.as_deref() else {
            continue;
        };
        let reference = reference.trim();
        if reference.is_empty() {
            return Err(definition_config_error(
                name,
                LoomError::config("subagent model must not be empty"),
            ));
        }
        if reference.contains('/') {
            resolve_subagent_model(config, &catalog, "", reference)
                .map_err(|error| definition_config_error(name, error))?;
        } else if catalog.get(reference).is_none() {
            return Err(definition_config_error(
                name,
                LoomError::config(format!(
                    "unknown model `{reference}` for subagent definition `{name}`"
                )),
            ));
        }
    }
    Ok(())
}

/// Discover coding-agent subagent definitions across built-ins, plugins/extensions,
/// global `<config_dir>/agents/`, workspace `.agents/agents/` (walking ancestors
/// to repo root), `agents.json` manifests, and layered TOML `[subagents.<name>]`
/// configs/overrides.
pub fn discover_coding_subagents(
    workspace: &Path,
    config_dir: Option<&Path>,
    config: &Config,
    catalog: &ModelCatalog,
    parent_provider: &str,
    extension_definitions: &[SubagentDefinition],
) -> Result<DiscoveryReport, LoomError> {
    validate_subagent_config(config, catalog, parent_provider)?;
    for definition in extension_definitions {
        definition
            .validate()
            .map_err(|error| definition_config_error(&definition.name, error))?;
        resolve_definition_model(config, catalog, parent_provider, definition)
            .map_err(|error| definition_config_error(&definition.name, error))?;
    }

    let default_timeout = config.subagent.resolved_timeout_ms();
    let disabled = config.disabled_builtins();
    let builtins: Vec<SubagentDefinition> = builtin_subagent_definitions()
        .into_iter()
        .filter(|def| !disabled.is_subagent(&def.name))
        .map(|mut def| {
            def.timeout_ms = def.timeout_ms.or(default_timeout);
            def
        })
        .collect();

    let plugin_definitions: Vec<LoadedDefinition> = extension_definitions
        .iter()
        .map(|def| {
            let mut definition = def.clone();
            definition.timeout_ms = definition.timeout_ms.or(default_timeout);
            LoadedDefinition::from_definition(
                definition,
                DefinitionSource::Plugin {
                    package_id: "extension".to_string(),
                },
            )
        })
        .collect();

    let (user_layer, project_layer) = split_subagent_layers(config);
    let mut user_overrides: BTreeMap<String, SubagentOverride> = BTreeMap::new();
    let mut project_overrides: BTreeMap<String, SubagentOverride> = BTreeMap::new();
    for (name, cfg) in user_layer {
        let ov = to_subagent_override(cfg);
        if !ov.is_empty() {
            user_overrides.insert(name.clone(), ov);
        }
    }
    if let Some(project) = project_layer {
        for (name, cfg) in project {
            let ov = to_subagent_override(cfg);
            if !ov.is_empty() {
                project_overrides.insert(name.clone(), ov);
            }
        }
    }

    let mut report = discover_subagents(&DiscoveryConfig {
        workspace_root: Some(workspace.to_path_buf()),
        repo_root: detect_git_repo_root(workspace),
        workspace_relative_dirs: vec![PathBuf::from(".agents/agents")],
        global_dir: config_dir.map(|dir| dir.join("agents")),
        personal_user: personal_user_from_env(),
        trust_project: config.trust_project,
        manifest_filename: DEFAULT_AGENTS_MANIFEST_FILENAME.to_string(),
        plugin_definitions,
        builtins,
        parse_options: ParseOptions::new().with_alias("injectAgentsMd", "injectContextFiles"),
        known_extension_ids: None,
        user_overrides: user_overrides.clone(),
        project_overrides: project_overrides.clone(),
    });

    // Apply default timeout to discovered file definitions that leave timeout unset.
    let mut updated_entries: Vec<LoadedDefinition> = Vec::with_capacity(report.entries.len());
    for mut loaded in report.entries.drain(..) {
        loaded.definition.timeout_ms = loaded.definition.timeout_ms.or(default_timeout);
        let _ = report.registry.insert_loaded(loaded.clone());
        updated_entries.push(loaded);
    }
    report.entries = updated_entries;

    // Layer full inline TOML `[subagents.<name>]` definitions (those specifying
    // fields beyond simple overrides) while preserving monotonic user disable.
    apply_inline_toml_layer(
        &mut report,
        user_layer,
        DefinitionSource::Global,
        default_timeout,
        config.trust_project,
        &user_overrides,
    )?;
    if let Some(project) = project_layer {
        if config.trust_project {
            apply_inline_toml_layer(
                &mut report,
                project,
                DefinitionSource::Workspace,
                default_timeout,
                config.trust_project,
                &user_overrides,
            )?;
        } else {
            for (name, cfg) in project {
                if !is_override_only(cfg) {
                    report.diagnostics.push(DefinitionDiagnostic::ignored(
                        Some(name),
                        None,
                        None,
                        format!(
                            "project inline subagent definition `{name}` ignored because project is untrusted"
                        ),
                    ));
                }
            }
        }
    }

    Ok(report)
}

fn apply_inline_toml_layer(
    report: &mut DiscoveryReport,
    layer: &BTreeMap<String, SubagentDefinitionConfig>,
    source: DefinitionSource,
    default_timeout: Option<u64>,
    _trust_project: bool,
    user_overrides: &BTreeMap<String, SubagentOverride>,
) -> Result<(), LoomError> {
    for (name, cfg) in layer {
        if is_override_only(cfg)
            && (report.registry.get_loaded(name).is_some() || !to_subagent_override(cfg).is_empty())
        {
            continue;
        }
        let mut definition = cfg.to_definition(name);
        definition.timeout_ms = definition.timeout_ms.or(default_timeout);
        definition
            .validate()
            .map_err(|error| definition_config_error(name, error))?;
        let user_disabled = user_overrides.get(name).and_then(|ov| ov.enabled) == Some(false);
        let mut loaded = LoadedDefinition::from_definition(definition, source.clone());
        if source == DefinitionSource::Global && cfg.enabled == Some(false) {
            loaded.disabled_by_user = true;
        } else if source == DefinitionSource::Workspace && user_disabled {
            loaded.disabled_by_user = true;
            if cfg.enabled == Some(true) {
                loaded.definition.enabled = false;
                report.diagnostics.push(DefinitionDiagnostic::warning(
                    Some(name),
                    None,
                    Some("enabled"),
                    format!(
                        "project inline definition cannot re-enable subagent `{name}` disabled by user override"
                    ),
                ));
            }
        }
        if let Some(prev) = report.registry.get_loaded(name).cloned() {
            report.shadowed.push(ShadowedDefinition {
                name: name.clone(),
                winner_source: loaded.source.clone(),
                winner_path: loaded.origin_path.clone(),
                shadowed_source: prev.source,
                shadowed_path: prev.origin_path,
            });
        }
        report
            .registry
            .insert_loaded(loaded.clone())
            .map_err(|error| definition_config_error(name, error))?;
        if let Some(existing) = report
            .entries
            .iter_mut()
            .find(|entry| entry.definition.name == *name)
        {
            *existing = loaded;
        } else {
            report.entries.push(loaded);
        }
    }
    Ok(())
}

#[allow(dead_code)]
pub(crate) fn build_subagent_registry(
    config: &Config,
    catalog: &ModelCatalog,
    parent_provider: &str,
    extension_definitions: &[SubagentDefinition],
) -> Result<SubagentRegistry, LoomError> {
    let report = discover_coding_subagents(
        Path::new("."),
        None,
        config,
        catalog,
        parent_provider,
        extension_definitions,
    )?;
    Ok(report.registry)
}
