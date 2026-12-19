use loom_core::{LoomError, PermissionMode};
use loom_providers::{ModelCatalog, ModelInfo};
use loom_subagent::{RolloutBudgetConfig, SubagentDefinition, SubagentLimits, SubagentRegistry};

use super::{Config, ResolvedModel, build_catalog, resolved_thinking};

/// What to do with a delegated child's git worktree after its run.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorktreeCleanup {
    /// Leave the worktree on disk for review (default).
    #[default]
    Keep,
    /// Remove the worktree after a successful child run.
    CleanOnSuccess,
    /// Remove the worktree after the run regardless of success.
    Clean,
}

/// What to do with a delegated child's session record after its run.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChildSessionCleanup {
    /// Keep the child session inspectable (default).
    #[default]
    Keep,
    /// Delete the child session after a failed or timed-out child run.
    DeleteOnFailure,
}

impl ChildSessionCleanup {
    /// Whether a failed or timed-out child session record is deleted.
    pub fn deletes_on_failure(self) -> bool {
        matches!(self, Self::DeleteOnFailure)
    }
}

/// `[subagent]`: bounds for delegated child agents.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct SubagentSettings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_concurrent: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_turns: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_depth: Option<usize>,
    /// Default timeout in milliseconds for child runs whose definition omits
    /// `timeout_ms`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_cleanup: Option<WorktreeCleanup>,
    /// Whether failed or timed-out child session records are deleted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child_session_cleanup: Option<ChildSessionCleanup>,
    /// Default `delegate` execution mode when the tool call omits
    /// `run_in_background`; foreground unless enabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_background: Option<bool>,
    /// Shared rollout token budget for the session and its subagents.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget: Option<SubagentBudgetSettings>,
}

/// `[subagent.budget]`: shared weighted token budget across the session tree.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubagentBudgetSettings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    /// Fail turns when exhausted; defaults to true.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enforce_limit: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reminder_at_remaining_tokens: Option<Vec<u64>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sampling_token_weight: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefill_token_weight: Option<f64>,
}

impl SubagentBudgetSettings {
    pub(crate) fn merged_with(&self, overlay: &Self) -> Self {
        Self {
            enabled: overlay.enabled.or(self.enabled),
            enforce_limit: overlay.enforce_limit.or(self.enforce_limit),
            limit_tokens: overlay.limit_tokens.or(self.limit_tokens),
            reminder_at_remaining_tokens: overlay
                .reminder_at_remaining_tokens
                .clone()
                .or_else(|| self.reminder_at_remaining_tokens.clone()),
            sampling_token_weight: overlay.sampling_token_weight.or(self.sampling_token_weight),
            prefill_token_weight: overlay.prefill_token_weight.or(self.prefill_token_weight),
        }
    }

    fn validate(&self) -> Result<(), LoomError> {
        let enabled = self.enabled.unwrap_or(false);
        if enabled && self.limit_tokens.is_none() {
            return Err(LoomError::config(
                "subagent budget limit_tokens is required when budget is enabled",
            ));
        }
        if let Some(limit_tokens) = self.limit_tokens {
            if limit_tokens == 0 {
                return Err(LoomError::config(
                    "subagent budget limit_tokens must be at least 1",
                ));
            }
            if let Some(thresholds) = &self.reminder_at_remaining_tokens {
                for &threshold in thresholds {
                    if threshold == 0 {
                        return Err(LoomError::config(
                            "subagent budget reminder threshold must be at least 1",
                        ));
                    }
                    if threshold >= limit_tokens {
                        return Err(LoomError::config(
                            "subagent budget reminder threshold must be less than limit_tokens",
                        ));
                    }
                }
            }
        } else if let Some(thresholds) = &self.reminder_at_remaining_tokens
            && thresholds.contains(&0)
        {
            return Err(LoomError::config(
                "subagent budget reminder threshold must be at least 1",
            ));
        }
        for (name, weight) in [
            ("sampling_token_weight", self.sampling_token_weight),
            ("prefill_token_weight", self.prefill_token_weight),
        ] {
            if let Some(weight) = weight
                && (!weight.is_finite() || weight < 0.0)
            {
                return Err(LoomError::config(format!(
                    "subagent budget {name} must be finite and non-negative"
                )));
            }
        }
        Ok(())
    }
}

impl SubagentSettings {
    pub fn resolved(&self) -> SubagentLimits {
        let defaults = SubagentLimits::default();
        SubagentLimits::new(
            self.max_concurrent.unwrap_or(defaults.max_concurrent),
            self.max_turns.unwrap_or(defaults.max_turns),
        )
        .with_max_depth(self.max_depth.unwrap_or(defaults.max_depth))
    }

    pub fn resolved_timeout_ms(&self) -> Option<u64> {
        self.timeout_ms
    }

    pub fn resolved_worktree_cleanup(&self) -> WorktreeCleanup {
        self.worktree_cleanup.unwrap_or_default()
    }

    pub fn resolved_child_session_cleanup(&self) -> ChildSessionCleanup {
        self.child_session_cleanup.unwrap_or_default()
    }

    pub fn resolved_default_background(&self) -> bool {
        self.default_background.unwrap_or(false)
    }

    /// Resolve the rollout budget config, or `None` when the budget is absent
    /// or disabled.
    pub fn resolved_budget(&self) -> Option<RolloutBudgetConfig> {
        let budget = self.budget.as_ref()?;
        if !budget.enabled.unwrap_or(false) {
            return None;
        }
        let limit_tokens = budget.limit_tokens?;
        Some(RolloutBudgetConfig {
            limit_tokens,
            enforce_limit: budget.enforce_limit.unwrap_or(true),
            reminder_at_remaining_tokens: budget
                .reminder_at_remaining_tokens
                .clone()
                .unwrap_or_default(),
            sampling_token_weight: budget.sampling_token_weight.unwrap_or(1.0),
            prefill_token_weight: budget.prefill_token_weight.unwrap_or(1.0),
        })
    }

    pub(crate) fn validate(&self) -> Result<(), LoomError> {
        for (name, value) in [
            ("max_concurrent", self.max_concurrent),
            ("max_turns", self.max_turns),
            ("max_depth", self.max_depth),
        ] {
            if value == Some(0) {
                return Err(LoomError::config(format!(
                    "subagent {name} must be at least 1"
                )));
            }
        }
        if self.timeout_ms == Some(0) {
            return Err(LoomError::config("subagent timeout_ms must be at least 1"));
        }
        if let Some(budget) = &self.budget {
            budget.validate()?;
        }
        Ok(())
    }

    pub(crate) fn merged_with(&self, overlay: &SubagentSettings) -> SubagentSettings {
        SubagentSettings {
            max_concurrent: overlay.max_concurrent.or(self.max_concurrent),
            max_turns: overlay.max_turns.or(self.max_turns),
            max_depth: overlay.max_depth.or(self.max_depth),
            timeout_ms: overlay.timeout_ms.or(self.timeout_ms),
            worktree_cleanup: overlay.worktree_cleanup.or(self.worktree_cleanup),
            child_session_cleanup: overlay.child_session_cleanup.or(self.child_session_cleanup),
            default_background: overlay.default_background.or(self.default_background),
            budget: match (&self.budget, &overlay.budget) {
                (Some(base), Some(overlay)) => Some(base.merged_with(overlay)),
                (Some(base), None) => Some(base.clone()),
                (None, Some(overlay)) => Some(overlay.clone()),
                (None, None) => None,
            },
        }
    }
}

/// `[subagents.<name>]`: one named child definition.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubagentDefinitionConfig {
    #[serde(default)]
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub disallowed_tools: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_mode: Option<PermissionMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_turns: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
}

impl SubagentDefinitionConfig {
    pub fn to_definition(&self, name: &str) -> SubagentDefinition {
        SubagentDefinition {
            name: name.to_string(),
            description: self.description.clone(),
            prompt: self.prompt.clone(),
            model: self.model.clone(),
            tools: self.tools.clone(),
            disallowed_tools: self.disallowed_tools.clone(),
            permission_mode: self.permission_mode.clone(),
            max_turns: self.max_turns,
            timeout_ms: self.timeout_ms,
        }
    }
}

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
    let info: ModelInfo = catalog.get(&model).cloned().ok_or_else(|| {
        LoomError::config(format!(
            "unknown model `{model}` for subagent provider `{provider}`"
        ))
    })?;
    if info.provider != provider {
        return Err(LoomError::config(format!(
            "model `{model}` belongs to provider `{}` not `{provider}`",
            info.provider
        )));
    }
    let mut params = config.params.clone();
    let provider_kind = config
        .providers
        .get(&provider)
        .map(|settings| settings.kind.trim())
        .filter(|kind| !kind.is_empty())
        .unwrap_or(provider.as_str());
    if params.max_tokens.is_none() && provider_kind == "anthropic" {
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
pub(crate) fn validate_loaded_config(config: &Config) -> Result<(), LoomError> {
    let catalog = build_catalog(config);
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

pub(crate) fn build_subagent_registry(
    config: &Config,
    catalog: &ModelCatalog,
    parent_provider: &str,
    extension_definitions: &[SubagentDefinition],
) -> Result<SubagentRegistry, LoomError> {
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
    let mut registry = SubagentRegistry::new();
    if !disabled.is_subagent("default") {
        let mut default = SubagentDefinition::default();
        default.timeout_ms = default.timeout_ms.or(default_timeout);
        registry
            .insert(default)
            .map_err(|error| definition_config_error("default", error))?;
    }
    // Extension definitions sit between built-ins and config so a same-named
    // config definition still wins while scripts can replace `default`.
    for definition in extension_definitions {
        let mut definition = definition.clone();
        definition.timeout_ms = definition.timeout_ms.or(default_timeout);
        registry
            .insert(definition)
            .map_err(|error| definition_config_error("extension", error))?;
    }
    for (name, definition_config) in &config.subagents {
        let mut definition = definition_config.to_definition(name);
        definition.timeout_ms = definition.timeout_ms.or(default_timeout);
        registry
            .insert(definition)
            .map_err(|error| definition_config_error(name, error))?;
    }
    Ok(registry)
}
