//! Generic runtime configuration.
//!
//! The config captures provider, model, budget, permission, retry, media,
//! compaction, subagent, and extension settings without any application TOML
//! schema, UI preferences, or default model/state-dir assumptions. Hosts layer
//! users and projects with [`RuntimeConfig::merged_with`], which keeps trust,
//! permission mode/rules, and provider network endpoints user-controlled.

use std::collections::BTreeMap;
use std::time::Duration;

use loom_core::{LoomError, ModelParams, PermissionDecision, PermissionMode, RetryConfig};
use loom_ext::extension_session::ExtensionRuntimeSettings;
use loom_policy::PermissionRule;
use loom_providers::{Modality, ModelCapabilities, ModelInfo, ModelPricing};
use loom_session::CompactionConfig;
use loom_subagent::{RolloutBudgetConfig, SubagentDefinition, SubagentLimits};

/// Fallback context window for models absent from the catalog and config.
pub const FALLBACK_CONTEXT_WINDOW: usize = 128_000;
/// Fallback output budget for models absent from the catalog and config.
pub const FALLBACK_MAX_OUTPUT_TOKENS: usize = 8_192;
/// Default cap on images retained in the model-visible context.
pub const DEFAULT_MAX_CONTEXT_IMAGES: usize = 5;
/// Default image byte limit accepted by tools.
pub const DEFAULT_READ_MAX_IMAGE_BYTES: usize = 5 * 1024 * 1024;

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct RuntimeConfig {
    pub model: Option<String>,
    pub provider: Option<String>,
    pub base_url: Option<String>,
    #[serde(default)]
    pub params: ModelParams,
    /// Thinking level override (`off`, `low`, `medium`, `high`); overrides
    /// `params.thinking` when set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking: Option<String>,
    /// Opt into provider prompt caching when the catalog does not declare it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_cache: Option<bool>,
    #[serde(default)]
    pub models: BTreeMap<String, ModelOverride>,
    /// Named provider backends; each provider's models join the catalog under
    /// its provider name.
    #[serde(default)]
    pub providers: BTreeMap<String, ProviderSettings>,
    pub compaction: Option<CompactionSettings>,
    /// Project-level inputs (provider endpoints, permissions, subagents) are a
    /// trust boundary; they stay restricted unless explicitly trusted.
    #[serde(default)]
    pub trust_project: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_budget_chars: Option<usize>,
    /// Caps model/tool turns within a single agent run; omitted means
    /// unbounded turns.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_turns: Option<usize>,
    /// Permission mode name; `None` leaves the host-selected default in place
    /// (see [`RuntimeConfig::resolved_permission_mode`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_mode: Option<String>,
    #[serde(default)]
    pub permissions: PermissionsSettings,
    /// Host-owned tool names disabled in this configuration.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub disabled_tools: Vec<String>,
    /// Host-owned middleware names disabled in this configuration.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub disabled_middlewares: Vec<String>,
    #[serde(default)]
    pub retry: RetrySettings,
    #[serde(default)]
    pub tools: ToolsSettings,
    #[serde(default)]
    pub media: MediaSettings,
    #[serde(default)]
    pub subagent: SubagentSettings,
    #[serde(default)]
    pub subagents: BTreeMap<String, SubagentDefinitionConfig>,
    /// Host-wide extension switch; `Some(false)` disables every extension
    /// including injected hosts. Omitted means enabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extensions_enabled: Option<bool>,
    /// Per-extension config tables keyed by extension name, including the
    /// per-extension `enabled` control key.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extensions: BTreeMap<String, serde_json::Value>,
    #[serde(default, skip_serializing_if = "ExtensionRuntimeSettings::is_default")]
    pub extension_runtime: ExtensionRuntimeSettings,
}

/// `[permissions]`: ordered permission rules from a host-owned config layer.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize, PartialEq)]
pub struct PermissionsSettings {
    #[serde(default)]
    pub rules: Vec<PermissionRuleConfig>,
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize, PartialEq)]
pub struct PermissionRuleConfig {
    pub action: String,
    pub tool: String,
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub argument_contains: Option<String>,
    #[serde(default)]
    pub reason: Option<String>,
}

/// `[retry]`: model-call retry policy owned by the core retry middleware.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RetrySettings {
    pub max_retries: Option<u32>,
    pub initial_backoff_ms: Option<u64>,
    pub max_backoff_ms: Option<u64>,
    pub jitter: Option<bool>,
}

impl RetrySettings {
    pub fn resolved(&self) -> RetryConfig {
        let defaults = RetryConfig::default();
        RetryConfig {
            max_retries: self.max_retries.unwrap_or(defaults.max_retries),
            initial_backoff: self
                .initial_backoff_ms
                .map(Duration::from_millis)
                .unwrap_or(defaults.initial_backoff),
            max_backoff: self
                .max_backoff_ms
                .map(Duration::from_millis)
                .unwrap_or(defaults.max_backoff),
            jitter: self.jitter.unwrap_or(defaults.jitter),
        }
    }

    fn merged_with(&self, overlay: &RetrySettings) -> RetrySettings {
        RetrySettings {
            max_retries: overlay.max_retries.or(self.max_retries),
            initial_backoff_ms: overlay.initial_backoff_ms.or(self.initial_backoff_ms),
            max_backoff_ms: overlay.max_backoff_ms.or(self.max_backoff_ms),
            jitter: overlay.jitter.or(self.jitter),
        }
    }
}

/// `[tools]`: default and per-tool timeout overrides in milliseconds.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ToolsSettings {
    pub default_timeout_ms: Option<u64>,
    #[serde(default)]
    pub timeouts: BTreeMap<String, u64>,
    /// When set, only the named tool groups start active; when `None` every
    /// host-defined group stays default-active.
    #[serde(default)]
    pub active_groups: Option<Vec<String>>,
}

impl ToolsSettings {
    /// Per-tool override wins over `default_timeout_ms`; `None` leaves the
    /// tool's own declared timeout in place.
    pub fn resolve_timeout(&self, tool_name: &str) -> Option<Duration> {
        self.timeouts
            .get(tool_name)
            .copied()
            .or(self.default_timeout_ms)
            .map(Duration::from_millis)
    }

    fn merged_with(&self, overlay: &ToolsSettings) -> ToolsSettings {
        let mut timeouts = self.timeouts.clone();
        for (name, ms) in &overlay.timeouts {
            timeouts.insert(name.clone(), *ms);
        }
        ToolsSettings {
            default_timeout_ms: overlay.default_timeout_ms.or(self.default_timeout_ms),
            timeouts,
            active_groups: overlay
                .active_groups
                .clone()
                .or_else(|| self.active_groups.clone()),
        }
    }
}

/// `[media]`: image budget controls for the model-visible context and tools.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MediaSettings {
    pub max_context_images: Option<usize>,
    pub read_max_image_bytes: Option<usize>,
}

impl MediaSettings {
    pub fn resolved_max_context_images(&self) -> usize {
        self.max_context_images
            .unwrap_or(DEFAULT_MAX_CONTEXT_IMAGES)
    }

    pub fn resolved_read_max_image_bytes(&self) -> usize {
        self.read_max_image_bytes
            .unwrap_or(DEFAULT_READ_MAX_IMAGE_BYTES)
    }

    fn merged_with(&self, overlay: &MediaSettings) -> MediaSettings {
        MediaSettings {
            max_context_images: overlay.max_context_images.or(self.max_context_images),
            read_max_image_bytes: overlay.read_max_image_bytes.or(self.read_max_image_bytes),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ModelOverride {
    pub provider: Option<String>,
    /// Optional base model whose declared capabilities seed a virtual model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_model: Option<String>,
    pub context_window: Option<usize>,
    pub max_output_tokens: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_images: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_tool_call: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_caching: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_modalities: Option<Vec<Modality>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_modalities: Option<Vec<Modality>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pricing: Option<ModelPricing>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capabilities: Option<ModelCapabilities>,
}

impl ModelOverride {
    fn merged_with(&self, overlay: &ModelOverride) -> ModelOverride {
        ModelOverride {
            provider: overlay.provider.clone().or_else(|| self.provider.clone()),
            base_model: overlay
                .base_model
                .clone()
                .or_else(|| self.base_model.clone()),
            context_window: overlay.context_window.or(self.context_window),
            max_output_tokens: overlay.max_output_tokens.or(self.max_output_tokens),
            supports_images: overlay.supports_images.or(self.supports_images),
            supports_tool_call: overlay.supports_tool_call.or(self.supports_tool_call),
            reasoning: overlay.reasoning.or(self.reasoning),
            prompt_caching: overlay.prompt_caching.or(self.prompt_caching),
            input_modalities: overlay
                .input_modalities
                .clone()
                .or_else(|| self.input_modalities.clone()),
            output_modalities: overlay
                .output_modalities
                .clone()
                .or_else(|| self.output_modalities.clone()),
            pricing: overlay.pricing.clone().or_else(|| self.pricing.clone()),
            capabilities: overlay
                .capabilities
                .clone()
                .or_else(|| self.capabilities.clone()),
        }
    }
}

/// `[providers.<name>]`: a named provider backend and its model entries.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ProviderSettings {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_cache: Option<bool>,
    #[serde(default)]
    pub models: Vec<ProviderModelConfig>,
}

impl ProviderSettings {
    fn merged_with(&self, overlay: &ProviderSettings) -> ProviderSettings {
        let mut models = self.models.clone();
        for overlay_model in &overlay.models {
            if let Some(index) = models.iter().position(|model| model.id == overlay_model.id) {
                let merged = models[index].merged_with(overlay_model);
                models[index] = merged;
            } else {
                models.push(overlay_model.clone());
            }
        }
        ProviderSettings {
            kind: if overlay.kind.trim().is_empty() {
                self.kind.clone()
            } else {
                overlay.kind.clone()
            },
            base_url: overlay.base_url.clone().or_else(|| self.base_url.clone()),
            api_key_env: overlay
                .api_key_env
                .clone()
                .or_else(|| self.api_key_env.clone()),
            prompt_cache: overlay.prompt_cache.or(self.prompt_cache),
            models,
        }
    }
}

/// One model entry under `[[providers.<name>.models]]`.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ProviderModelConfig {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_images: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_caching: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_tool_call: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pricing: Option<ModelPricing>,
}

impl ProviderModelConfig {
    fn merged_with(&self, overlay: &ProviderModelConfig) -> ProviderModelConfig {
        ProviderModelConfig {
            id: if overlay.id.trim().is_empty() {
                self.id.clone()
            } else {
                overlay.id.clone()
            },
            context_window: overlay.context_window.or(self.context_window),
            max_output_tokens: overlay.max_output_tokens.or(self.max_output_tokens),
            supports_images: overlay.supports_images.or(self.supports_images),
            prompt_caching: overlay.prompt_caching.or(self.prompt_caching),
            reasoning: overlay.reasoning.or(self.reasoning),
            supports_tool_call: overlay.supports_tool_call.or(self.supports_tool_call),
            pricing: overlay.pricing.clone().or_else(|| self.pricing.clone()),
        }
    }
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct CompactionSettings {
    pub reserve_ratio: Option<f64>,
    pub keep_turns: Option<usize>,
    pub keep_recent_tokens: Option<usize>,
}

impl CompactionSettings {
    fn merged_with(&self, overlay: &CompactionSettings) -> CompactionSettings {
        CompactionSettings {
            reserve_ratio: overlay.reserve_ratio.or(self.reserve_ratio),
            keep_turns: overlay.keep_turns.or(self.keep_turns),
            keep_recent_tokens: overlay.keep_recent_tokens.or(self.keep_recent_tokens),
        }
    }
}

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
    /// Default background execution mode when a delegation omits it.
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
    fn merged_with(&self, overlay: &Self) -> Self {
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

    pub fn validate(&self) -> Result<(), LoomError> {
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

    pub fn validate(&self) -> Result<(), LoomError> {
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

    fn merged_with(&self, overlay: &SubagentSettings) -> SubagentSettings {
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

impl RuntimeConfig {
    /// `overlay` wins field by field; nested maps merge per field. Project
    /// overlays may redirect provider traffic, define subagents, or extend
    /// extensions only when the base layer trusted the project; trust,
    /// permission mode, and permission rules always come from the base layer.
    pub fn merged_with(&self, overlay: &RuntimeConfig) -> RuntimeConfig {
        let merge_project = self.trust_project;
        let merged_extensions = self.merge_extensions_with(overlay, merge_project);
        let mut models = self.models.clone();
        if merge_project {
            for (id, overlay_override) in &overlay.models {
                let merged = match models.get(id) {
                    Some(base) => base.merged_with(overlay_override),
                    None => overlay_override.clone(),
                };
                models.insert(id.clone(), merged);
            }
        }
        let mut providers = self.providers.clone();
        if merge_project {
            for (name, overlay_settings) in &overlay.providers {
                let merged = match providers.get(name) {
                    Some(base) => base.merged_with(overlay_settings),
                    None => overlay_settings.clone(),
                };
                providers.insert(name.clone(), merged);
            }
        }
        let mut subagents = self.subagents.clone();
        if merge_project {
            for (name, definition) in &overlay.subagents {
                subagents.insert(name.clone(), definition.clone());
            }
        }
        let compaction = match (&self.compaction, &overlay.compaction) {
            (Some(base), Some(overlay)) => Some(base.merged_with(overlay)),
            (Some(base), None) => Some(base.clone()),
            (None, Some(overlay)) => Some(overlay.clone()),
            (None, None) => None,
        };
        RuntimeConfig {
            model: overlay.model.clone().or_else(|| self.model.clone()),
            provider: overlay.provider.clone().or_else(|| self.provider.clone()),
            base_url: if merge_project {
                overlay.base_url.clone().or_else(|| self.base_url.clone())
            } else {
                self.base_url.clone()
            },
            params: merge_params(&self.params, &overlay.params),
            thinking: overlay.thinking.clone().or_else(|| self.thinking.clone()),
            prompt_cache: overlay.prompt_cache.or(self.prompt_cache),
            models,
            providers,
            compaction,
            trust_project: self.trust_project,
            output_budget_chars: overlay.output_budget_chars.or(self.output_budget_chars),
            max_turns: overlay.max_turns.or(self.max_turns),
            permission_mode: self.permission_mode.clone(),
            permissions: self.permissions.clone(),
            disabled_tools: merge_names(&self.disabled_tools, &overlay.disabled_tools),
            disabled_middlewares: merge_names(
                &self.disabled_middlewares,
                &overlay.disabled_middlewares,
            ),
            retry: self.retry.merged_with(&overlay.retry),
            tools: self.tools.merged_with(&overlay.tools),
            media: self.media.merged_with(&overlay.media),
            subagent: if merge_project {
                self.subagent.merged_with(&overlay.subagent)
            } else {
                self.subagent.clone()
            },
            subagents,
            extensions_enabled: if merge_project {
                match (self.extensions_enabled, overlay.extensions_enabled) {
                    (Some(false), _) | (_, Some(false)) => Some(false),
                    (Some(true), _) | (_, Some(true)) => Some(true),
                    (None, None) => None,
                }
            } else {
                self.extensions_enabled
            },
            extensions: merged_extensions.0,
            extension_runtime: merged_extensions.1,
        }
    }

    /// Effective permission mode for this config. Omitted mode uses the
    /// host-supplied `default_mode`; any configured value must name a builtin
    /// mode so typos fail at setup instead of silently allowing/denying calls.
    pub fn resolved_permission_mode(
        &self,
        default_mode: &str,
    ) -> Result<PermissionMode, LoomError> {
        match &self.permission_mode {
            None => Ok(PermissionMode::new(default_mode)),
            Some(value) => {
                let trimmed = value.trim();
                if PermissionMode::BUILTIN_MODES.contains(&trimmed) {
                    Ok(PermissionMode::new(trimmed))
                } else {
                    Err(LoomError::config(format!(
                        "unknown permission mode: {trimmed}"
                    )))
                }
            }
        }
    }

    /// Configured permission rules resolved into engine rules, validating
    /// action names and filling in default ask/deny reasons.
    pub fn permission_rules(&self) -> Result<Vec<PermissionRule>, LoomError> {
        let mut rules = Vec::with_capacity(self.permissions.rules.len());
        for entry in &self.permissions.rules {
            let action = entry.action.trim().to_ascii_lowercase();
            let decision = match action.as_str() {
                "allow" => PermissionDecision::allow(),
                "ask" => PermissionDecision::ask(
                    entry
                        .reason
                        .clone()
                        .unwrap_or_else(|| format!("rule requires approval: {}", entry.tool)),
                ),
                "deny" => PermissionDecision::deny(
                    entry
                        .reason
                        .clone()
                        .unwrap_or_else(|| format!("denied by rule: {}", entry.tool)),
                ),
                _ => {
                    return Err(LoomError::config(format!(
                        "unknown permission rule action: {}",
                        entry.action
                    )));
                }
            };
            let mut rule = PermissionRule::new(entry.tool.clone(), decision);
            if let Some(command) = &entry.command {
                rule = rule.with_command(command.clone());
            }
            if let Some(path) = &entry.path {
                rule = rule.with_path(path.clone());
            }
            if let Some(argument_contains) = &entry.argument_contains {
                rule = rule.with_argument_contains(argument_contains.clone());
            }
            rules.push(rule);
        }
        Ok(rules)
    }

    pub fn is_tool_disabled(&self, name: &str) -> bool {
        self.disabled_tools.iter().any(|disabled| disabled == name)
    }

    pub fn is_middleware_disabled(&self, name: &str) -> bool {
        self.disabled_middlewares
            .iter()
            .any(|disabled| disabled == name)
    }

    /// Compaction configuration derived from the resolved model's effective
    /// context window and the host's compaction overrides.
    pub fn compaction_config(&self, info: &ModelInfo) -> CompactionConfig {
        CompactionConfig {
            context_window: info.effective.context_window,
            reserve_ratio: self
                .compaction
                .as_ref()
                .and_then(|settings| settings.reserve_ratio)
                .unwrap_or(0.2),
            keep_turns: self
                .compaction
                .as_ref()
                .and_then(|settings| settings.keep_turns)
                .unwrap_or(2),
            keep_recent_tokens: self
                .compaction
                .as_ref()
                .and_then(|settings| settings.keep_recent_tokens)
                .unwrap_or(20_000),
        }
    }

    /// Per-extension configs passed to the extension host, without the
    /// host-interpreted `enabled` control key.
    pub fn extension_configs(&self) -> BTreeMap<String, serde_json::Value> {
        self.extensions
            .iter()
            .filter(|(name, _)| name.as_str() != "enabled")
            .map(|(name, value)| (name.clone(), strip_enabled(value)))
            .collect()
    }

    /// Whether the extension host may load for this config. A host-wide
    /// `extensions_enabled = Some(false)` or an `[extensions] enabled = false`
    /// entry disables every extension including injected hosts.
    pub fn extensions_host_enabled(&self) -> bool {
        if self.extensions_enabled == Some(false) {
            return false;
        }
        self.extensions
            .get("enabled")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(true)
    }

    /// Whether an extension is enabled by merged config. Extensions without an
    /// explicit `enabled` value are enabled.
    pub fn extension_enabled(&self, id: &str, name: &str) -> bool {
        for key in [name, id] {
            if let Some(object) = self
                .extensions
                .get(key)
                .and_then(serde_json::Value::as_object)
                && let Some(enabled) = object.get("enabled").and_then(serde_json::Value::as_bool)
            {
                return enabled;
            }
        }
        true
    }

    fn merge_extensions_with(
        &self,
        overlay: &RuntimeConfig,
        trusted: bool,
    ) -> (
        BTreeMap<String, serde_json::Value>,
        ExtensionRuntimeSettings,
    ) {
        if !trusted {
            return (self.extensions.clone(), self.extension_runtime.clone());
        }
        let mut extensions = self.extensions.clone();
        for (name, overlay_value) in &overlay.extensions {
            if is_reserved_extension_key(name) {
                continue;
            }
            match extensions.get_mut(name) {
                Some(base) => merge_json(base, overlay_value),
                None => {
                    extensions.insert(name.clone(), overlay_value.clone());
                }
            }
        }
        (
            extensions,
            self.extension_runtime
                .merged_with(&overlay.extension_runtime),
        )
    }
}

/// Merge two core model parameter tables, with `overlay` winning per field and
/// thinking/extra maps merged key by key.
pub fn merge_params(base: &ModelParams, overlay: &ModelParams) -> ModelParams {
    let thinking = match (&base.thinking, &overlay.thinking) {
        (Some(base), Some(overlay)) => Some(loom_core::ThinkingConfig {
            enabled: overlay.enabled,
            budget_tokens: overlay.budget_tokens.or(base.budget_tokens),
        }),
        (Some(base), None) => Some(base.clone()),
        (None, Some(overlay)) => Some(overlay.clone()),
        (None, None) => None,
    };
    let extra = match (&base.extra, &overlay.extra) {
        (Some(base), Some(overlay)) => {
            let mut merged = base.clone();
            for (key, value) in overlay {
                merged.insert(key.clone(), value.clone());
            }
            Some(merged)
        }
        (Some(base), None) => Some(base.clone()),
        (None, Some(overlay)) => Some(overlay.clone()),
        (None, None) => None,
    };
    ModelParams {
        max_tokens: overlay.max_tokens.or(base.max_tokens),
        temperature: overlay.temperature.or(base.temperature),
        thinking,
        response_schema: overlay
            .response_schema
            .clone()
            .or_else(|| base.response_schema.clone()),
        top_p: overlay.top_p.or(base.top_p),
        stop: overlay.stop.clone().or_else(|| base.stop.clone()),
        tool_choice: overlay
            .tool_choice
            .clone()
            .or_else(|| base.tool_choice.clone()),
        extra,
    }
}

fn is_reserved_extension_key(name: &str) -> bool {
    matches!(
        name,
        "enabled" | "max_consecutive_turns" | "max_pending_inputs" | "model_job_timeout_ms"
    )
}

fn merge_names(base: &[String], overlay: &[String]) -> Vec<String> {
    let mut merged = base.to_vec();
    for name in overlay {
        if !merged.contains(name) {
            merged.push(name.clone());
        }
    }
    merged
}

fn strip_enabled(value: &serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Object(object) => {
            let mut stripped = object.clone();
            stripped.remove("enabled");
            serde_json::Value::Object(stripped)
        }
        other => other.clone(),
    }
}

fn merge_json(base: &mut serde_json::Value, overlay: &serde_json::Value) {
    match (base, overlay) {
        (serde_json::Value::Object(base_map), serde_json::Value::Object(overlay_map)) => {
            for (key, value) in overlay_map {
                match base_map.get_mut(key) {
                    Some(existing) => merge_json(existing, value),
                    None => {
                        base_map.insert(key.clone(), value.clone());
                    }
                }
            }
        }
        (base, overlay) => *base = overlay.clone(),
    }
}
