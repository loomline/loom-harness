use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use loom_core::{
    LoomError, ModelParams, ModelProvider, PermissionMode, RetryConfig, ThinkingConfig,
};
use loom_providers::{
    AnthropicProvider, Modality, ModelCapabilities, ModelCatalog, ModelInfo, OpenAiProvider,
    OpenAiResponsesProvider,
};
use loom_session::CompactionConfig;

mod extensions;
mod keymap;
mod mouse;
mod notifications;
mod permissions;
mod subagent;
mod vim;
pub use extensions::{
    DEFAULT_MAX_CONSECUTIVE_TURNS, DEFAULT_MAX_PENDING_INPUTS, DEFAULT_MODEL_JOB_TIMEOUT_MS,
    ExtensionRuntimeSettings,
};
pub use keymap::{UiKeymapSettings, resolved_ui_keymap};
pub use mouse::resolved_ui_mouse;
pub use notifications::{UiNotificationsSettings, resolved_ui_notifications};
pub(crate) use permissions::append_permission_rule;
pub use permissions::{permission_rules, validate_tool_groups};
pub(crate) use subagent::build_subagent_registry;
pub use subagent::{
    ChildSessionCleanup, SubagentBudgetSettings, SubagentDefinitionConfig, SubagentSettings,
    WorktreeCleanup, resolve_subagent_model, validate_subagent_config,
};
pub use vim::resolved_ui_vim;

pub const DEFAULT_MODEL: &str = "claude-sonnet-4-5";
pub const FALLBACK_CONTEXT_WINDOW: usize = 128_000;
pub const FALLBACK_MAX_OUTPUT_TOKENS: usize = 8_192;
pub const DEFAULT_MAX_CONTEXT_IMAGES: usize = 5;
pub const DEFAULT_READ_MAX_IMAGE_BYTES: usize = 5 * 1024 * 1024;
pub const BUILTIN_TOOL_GROUP_NAMES: [&str; 4] = ["files", "search", "shell", "planning"];

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct Config {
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
    /// Project-level resources (`.loom/skills`, `.loom/prompts`) are a trust
    /// boundary; they stay disabled unless explicitly trusted.
    #[serde(default)]
    pub trust_project: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_budget_chars: Option<usize>,
    /// Caps the model/tool turns within a single agent run; omitted means
    /// unbounded turns.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_turns: Option<usize>,
    /// Permission mode name; `None` resolves to `bypass` (see
    /// [`resolved_permission_mode`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_mode: Option<String>,
    #[serde(default)]
    pub permissions: PermissionsSettings,
    #[serde(default)]
    pub packages: PackagesSettings,
    /// Disabled built-in resources, selectors such as `tool:bash`; both config
    /// layers contribute restrictions and validation rejects unknown names.
    #[serde(default)]
    pub builtins: BuiltinsSettings,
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
    #[serde(default)]
    pub ui: UiSettings,
    /// Per-extension config tables keyed by extension name, including the
    /// per-extension `enabled` control key. Reserved runtime scalars are
    /// extracted into `extension_runtime` instead.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extensions: BTreeMap<String, serde_json::Value>,
    #[serde(default, skip_serializing_if = "ExtensionRuntimeSettings::is_default")]
    pub extension_runtime: ExtensionRuntimeSettings,
}

/// `[ui]`: terminal UI preferences from the user config layer only.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UiSettings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub theme: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    #[serde(default, skip_serializing_if = "UiNotificationsSettings::is_empty")]
    pub notifications: UiNotificationsSettings,
    #[serde(default, skip_serializing_if = "UiKeymapSettings::is_empty")]
    pub keymap: UiKeymapSettings,
    /// Enable composer-local Vim modal editing (default disabled).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vim: Option<bool>,
    /// Optional two-character Insert-mode Escape sequence, for example `jj`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vim_escape: Option<String>,
    /// Fullscreen mouse capture preference: `auto`, `on`, or `off`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mouse: Option<String>,
    /// Copy non-empty mouse selections on release (default false).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub copy_on_select: Option<bool>,
}

/// `[packages]`: package registry locator from the user config layer only.
/// The value is `https://...` for a remote index or a path/`file://`/`local:`
/// locator for a local index file.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PackagesSettings {
    #[serde(default)]
    pub registry: Option<String>,
}

/// `[builtins]`: built-in resources disabled by selector (`<kind>:<name>`).
/// Disabled ids from user and project layers accumulate so a project config
/// cannot re-enable a built-in the user disabled.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct BuiltinsSettings {
    #[serde(default)]
    pub disabled: Vec<String>,
}

impl BuiltinsSettings {
    fn merged_with(&self, overlay: &BuiltinsSettings) -> BuiltinsSettings {
        let mut disabled = self.disabled.clone();
        for id in &overlay.disabled {
            if !disabled.contains(id) {
                disabled.push(id.clone());
            }
        }
        BuiltinsSettings { disabled }
    }
}

/// `[permissions]`: ordered permission rules from the user config layer only.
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
    /// When set, only the named builtin tool groups start active; when `None`
    /// every builtin group stays default-active.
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

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct ModelOverride {
    pub provider: Option<String>,
    pub context_window: Option<usize>,
    pub max_output_tokens: Option<usize>,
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
    pub pricing: Option<loom_providers::ModelPricing>,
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

impl Config {
    /// Layered load: user config at `<home>/.config/loom/config.toml` overlaid by
    /// project `<cwd>/.loom/config.toml`.
    pub fn load(cwd: &Path) -> Result<Config, LoomError> {
        let project = Self::project_config_path(cwd);
        let user = Self::user_config_path();
        Self::load_paths(Some(&project), user.as_deref())
    }

    /// Testable variant with explicit paths (None = skip that layer; files may
    /// not exist).
    pub fn load_paths(project: Option<&Path>, user: Option<&Path>) -> Result<Config, LoomError> {
        let mut config = match user {
            Some(path) => Self::load_file(path)?.unwrap_or_default(),
            None => Config::default(),
        };
        if let Some(path) = project
            && let Some(project_config) = Self::load_file(path)?
        {
            config = config.merged_with(&project_config);
        }
        validate_providers(&config)?;
        subagent::validate_loaded_config(&config)?;
        crate::builtin_policy::validate_builtin_policy(&config)?;
        Ok(config)
    }

    /// Load a single file; Ok(None) if it does not exist.
    pub fn load_file(path: &Path) -> Result<Option<Config>, LoomError> {
        let contents = match std::fs::read_to_string(path) {
            Ok(contents) => contents,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(LoomError::config(format!(
                    "failed to read config file `{}`: {error}",
                    path.display()
                )));
            }
        };
        let config = toml::from_str::<Config>(&contents).map_err(|error| {
            LoomError::config(format!(
                "failed to parse config file `{}`: {error}",
                path.display()
            ))
        })?;
        Ok(Some(config))
    }

    /// `overlay` wins field by field; nested maps merge per field.
    pub fn merged_with(&self, overlay: &Config) -> Config {
        // Project config may define provider network endpoints, model routing,
        // and credential environment names only when the user has trusted the
        // project; an untrusted repository must not redirect provider traffic.
        let merge_provider_network = self.trust_project;
        let merged_extensions = self.merge_extensions_with(overlay, merge_provider_network);
        let mut models = self.models.clone();
        if merge_provider_network {
            for (id, overlay_override) in &overlay.models {
                let merged = match models.get(id) {
                    Some(base) => base.merged_with(overlay_override),
                    None => overlay_override.clone(),
                };
                models.insert(id.clone(), merged);
            }
        }
        let mut providers = self.providers.clone();
        if merge_provider_network {
            for (name, overlay_settings) in &overlay.providers {
                let merged = match providers.get(name) {
                    Some(base) => base.merged_with(overlay_settings),
                    None => overlay_settings.clone(),
                };
                providers.insert(name.clone(), merged);
            }
        }
        let mut subagents = self.subagents.clone();
        if merge_provider_network {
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
        Config {
            model: overlay.model.clone().or_else(|| self.model.clone()),
            provider: overlay.provider.clone().or_else(|| self.provider.clone()),
            base_url: if merge_provider_network {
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
            // Trust and permission mode are repository-controlled inputs and
            // must never be granted or weakened by the project layer; they come
            // only from the user config layer.
            trust_project: self.trust_project,
            output_budget_chars: overlay.output_budget_chars.or(self.output_budget_chars),
            max_turns: overlay.max_turns.or(self.max_turns),
            permission_mode: self.permission_mode.clone(),
            // Permission rules grant or restrict capabilities and must never be
            // defined by repository-controlled project config.
            permissions: self.permissions.clone(),
            // Package registry choice is user-controlled; project config must
            // not redirect package installs to a different source.
            packages: self.packages.clone(),
            builtins: self.builtins.merged_with(&overlay.builtins),
            retry: self.retry.merged_with(&overlay.retry),
            tools: self.tools.merged_with(&overlay.tools),
            media: self.media.merged_with(&overlay.media),
            // Subagent bounds (concurrency, depth, timeout, budget) are
            // project-controlled only when the workspace is trusted.
            subagent: if merge_provider_network {
                self.subagent.merged_with(&overlay.subagent)
            } else {
                self.subagent.clone()
            },
            subagents,
            // UI preferences are user-controlled presentation settings; project
            // config must not override the user's terminal appearance.
            ui: self.ui.clone(),
            extensions: merged_extensions.0,
            extension_runtime: merged_extensions.1,
        }
    }

    pub fn user_config_path() -> Option<PathBuf> {
        let home = std::env::var("HOME").ok()?;
        if home.trim().is_empty() {
            return None;
        }
        Some(
            PathBuf::from(home)
                .join(".config")
                .join("loom")
                .join("config.toml"),
        )
    }

    pub fn project_config_path(cwd: &Path) -> PathBuf {
        cwd.join(".loom").join("config.toml")
    }
}

/// Effective permission mode for a config. An omitted mode stays `bypass` so
/// existing configs keep their pre-permission behavior until a host or user
/// opts into prompting explicitly; any configured value must name a builtin
/// mode so typos fail at startup instead of silently allowing/denying calls.
pub fn resolved_permission_mode(config: &Config) -> Result<PermissionMode, LoomError> {
    match &config.permission_mode {
        None => Ok(PermissionMode::new(PermissionMode::BYPASS)),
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

/// Effective terminal UI theme. Absent stays unset so the frontend picks its
/// own default; configured values are normalized and restricted to canonical
/// names so typos fail at startup instead of silently falling back.
pub fn resolved_ui_theme(config: &Config) -> Result<Option<String>, LoomError> {
    let Some(value) = &config.ui.theme else {
        return Ok(None);
    };
    let normalized = value.trim().to_ascii_lowercase();
    match normalized.as_str() {
        "dark" | "light" | "auto" => Ok(Some(normalized)),
        _ => Err(LoomError::config(format!("unknown ui theme: {normalized}"))),
    }
}

/// Effective terminal UI display mode. Absent or `auto` lets the terminal
/// capability profile choose; explicit fullscreen or inline values win.
pub fn resolved_ui_mode(config: &Config) -> Result<Option<String>, LoomError> {
    let Some(value) = &config.ui.mode else {
        return Ok(None);
    };
    let normalized = value.trim().to_ascii_lowercase();
    match normalized.as_str() {
        "fullscreen" | "inline" => Ok(Some(normalized)),
        "auto" => Ok(None),
        _ => Err(LoomError::config(format!("unknown ui mode: {normalized}"))),
    }
}

impl ModelOverride {
    fn merged_with(&self, overlay: &ModelOverride) -> ModelOverride {
        ModelOverride {
            provider: overlay.provider.clone().or_else(|| self.provider.clone()),
            context_window: overlay.context_window.or(self.context_window),
            max_output_tokens: overlay.max_output_tokens.or(self.max_output_tokens),
        }
    }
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

fn merge_params(base: &ModelParams, overlay: &ModelParams) -> ModelParams {
    let thinking = match (&base.thinking, &overlay.thinking) {
        (Some(base), Some(overlay)) => Some(ThinkingConfig {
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

#[derive(Debug, Clone)]
pub struct ResolvedModel {
    pub model: String,
    pub provider: String,
    pub base_url: Option<String>,
    pub params: ModelParams,
    pub info: ModelInfo,
}

/// Conservative capabilities for models absent from the catalog and config.
fn fallback_capabilities(context_window: usize, max_output_tokens: usize) -> ModelCapabilities {
    ModelCapabilities {
        context_window,
        max_output_tokens,
        input_modalities: vec![Modality::Text],
        output_modalities: vec![Modality::Text],
        tool_call: true,
        reasoning: false,
        prompt_caching: false,
        pricing: None,
    }
}

/// Conservative model info for ids absent from the catalog and config.
pub(crate) fn fallback_model_info(model: &str, provider: &str) -> ModelInfo {
    ModelInfo::new(
        model,
        provider,
        fallback_capabilities(FALLBACK_CONTEXT_WINDOW, FALLBACK_MAX_OUTPUT_TOKENS),
    )
}

/// Builtin catalog plus configured provider models and `config.models`
/// overrides. Configured provider models register under their provider name;
/// declared capabilities stay untouched for builtins, and `config.models`
/// overrides apply last and only clamp the effective values.
pub fn build_catalog(config: &Config) -> ModelCatalog {
    let mut catalog = ModelCatalog::builtin();
    for (provider_name, settings) in &config.providers {
        for model in &settings.models {
            let capabilities = ModelCapabilities {
                context_window: model.context_window.unwrap_or(FALLBACK_CONTEXT_WINDOW),
                max_output_tokens: model
                    .max_output_tokens
                    .unwrap_or(FALLBACK_MAX_OUTPUT_TOKENS),
                input_modalities: if model.supports_images.unwrap_or(false) {
                    vec![Modality::Text, Modality::Image]
                } else {
                    vec![Modality::Text]
                },
                output_modalities: vec![Modality::Text],
                tool_call: model.supports_tool_call.unwrap_or(true),
                reasoning: model.reasoning.unwrap_or(false),
                prompt_caching: model.prompt_caching.unwrap_or(false),
                pricing: model.pricing.clone(),
            };
            catalog.insert(ModelInfo::new(
                model.id.clone(),
                provider_name.clone(),
                capabilities,
            ));
        }
    }
    for (id, model_override) in &config.models {
        let info = match catalog.get(id) {
            Some(existing) => {
                let mut info = existing.clone();
                if let Some(provider) = &model_override.provider {
                    info.provider = provider.clone();
                }
                let mut effective = existing.effective.clone();
                if let Some(context_window) = model_override.context_window {
                    effective.context_window = context_window.min(existing.declared.context_window);
                }
                if let Some(max_output_tokens) = model_override.max_output_tokens {
                    effective.max_output_tokens =
                        max_output_tokens.min(existing.declared.max_output_tokens);
                }
                info.with_effective(effective)
            }
            None => {
                let provider = model_override
                    .provider
                    .clone()
                    .or_else(|| infer_provider_from_id(id))
                    .unwrap_or_else(|| "unknown".to_string());
                ModelInfo::new(
                    id.clone(),
                    provider,
                    fallback_capabilities(
                        model_override
                            .context_window
                            .unwrap_or(FALLBACK_CONTEXT_WINDOW),
                        model_override
                            .max_output_tokens
                            .unwrap_or(FALLBACK_MAX_OUTPUT_TOKENS),
                    ),
                )
            }
        };
        catalog.insert(info);
    }
    catalog
}

fn validate_providers(config: &Config) -> Result<(), LoomError> {
    for (name, settings) in &config.providers {
        match settings.kind.trim() {
            "anthropic" | "openai" | "openai-responses" => {}
            "openai-compatible" => {
                if settings
                    .base_url
                    .as_deref()
                    .is_none_or(|url| url.trim().is_empty())
                {
                    return Err(LoomError::config(format!(
                        "provider `{name}` with kind `openai-compatible` requires `base_url`"
                    )));
                }
            }
            other => {
                return Err(LoomError::config(format!(
                    "unknown provider kind `{other}` for provider `{name}`"
                )));
            }
        }
    }
    Ok(())
}

/// Prefix heuristic only.
pub fn infer_provider_from_id(model: &str) -> Option<String> {
    let lower = model.to_ascii_lowercase();
    if lower.starts_with("claude") {
        return Some("anthropic".to_string());
    }
    if ["gpt", "o1", "o3", "o4", "chatgpt"]
        .iter()
        .any(|prefix| lower.starts_with(prefix))
    {
        return Some("openai".to_string());
    }
    None
}

fn non_empty(env: &dyn Fn(&str) -> Option<String>, key: &str) -> Option<String> {
    env(key).filter(|value| !value.trim().is_empty())
}

/// Testable resolver with an injected env lookup.
pub fn resolve_model_with_env(
    config: &Config,
    catalog: &ModelCatalog,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<ResolvedModel, LoomError> {
    let model = non_empty(env, "LOOM_MODEL")
        .or_else(|| {
            config
                .model
                .clone()
                .filter(|model| !model.trim().is_empty())
        })
        .unwrap_or_else(|| DEFAULT_MODEL.to_string());

    let provider = non_empty(env, "LOOM_PROVIDER")
        .or_else(|| {
            config
                .provider
                .clone()
                .filter(|provider| !provider.trim().is_empty())
        })
        .or_else(|| catalog.get(&model).map(|info| info.provider.clone()))
        .or_else(|| infer_provider_from_id(&model))
        .ok_or_else(|| {
            LoomError::config(format!(
                "cannot determine provider for model `{model}`; set `provider` in config or LOOM_PROVIDER"
            ))
        })?;

    let base_url = non_empty(env, "LOOM_BASE_URL")
        .or_else(|| config.base_url.clone().filter(|url| !url.trim().is_empty()));

    let info = catalog.get(&model).cloned().unwrap_or_else(|| {
        ModelInfo::new(
            model.clone(),
            provider.clone(),
            fallback_capabilities(FALLBACK_CONTEXT_WINDOW, FALLBACK_MAX_OUTPUT_TOKENS),
        )
    });

    let mut params = config.params.clone();
    // Anthropic requires an explicit max_tokens; without configuration use
    // the catalog output budget instead of the adapter's small constant. Use
    // the configured provider kind so custom anthropic-kind providers get the
    // same defaulting as the builtin provider name.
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
    Ok(ResolvedModel {
        model,
        provider,
        base_url,
        params,
        info,
    })
}

pub fn resolve_model(config: &Config, catalog: &ModelCatalog) -> Result<ResolvedModel, LoomError> {
    resolve_model_with_env(config, catalog, &|key| std::env::var(key).ok())
}

/// Resolve the effective thinking configuration. A top-level `thinking` level
/// overrides `params.thinking`; invalid levels are a config error. When
/// thinking is enabled with a budget and `params.max_tokens` is `Some(n)`, the
/// budget is clamped to at most `n - 1` so the reply still has room (clamped
/// budgets stay at least 1).
pub fn resolved_thinking(config: &Config) -> Result<Option<ThinkingConfig>, LoomError> {
    let thinking = match &config.thinking {
        Some(level) => Some(ThinkingConfig::from_level(level)?),
        None => config.params.thinking.clone(),
    };
    Ok(thinking.map(|mut thinking| {
        if thinking.enabled
            && let Some(budget) = thinking.budget_tokens
            && let Some(max_tokens) = config.params.max_tokens
        {
            let limit = max_tokens.saturating_sub(1).max(1);
            thinking.budget_tokens = Some(budget.min(limit).max(1));
        }
        thinking
    }))
}

fn env_key(env: &dyn Fn(&str) -> Option<String>, key: &str) -> Result<String, LoomError> {
    non_empty(env, key).ok_or_else(|| LoomError::config(format!("{key} is not set or is empty")))
}

/// Build a real provider from the resolved model using default config (no
/// `[providers.<name>]` entries).
pub fn build_provider(resolved: &ResolvedModel) -> Result<Arc<dyn ModelProvider>, LoomError> {
    build_provider_with_env(&Config::default(), resolved, &|key| std::env::var(key).ok())
}

/// Build a provider using config-defined provider settings (base URL, API key
/// env var, prompt caching) when one matches the resolved provider.
pub fn build_provider_with_config(
    config: &Config,
    resolved: &ResolvedModel,
) -> Result<Arc<dyn ModelProvider>, LoomError> {
    build_provider_with_env(config, resolved, &|key| std::env::var(key).ok())
}

/// Testable provider constructor with an injected environment lookup.
pub fn build_provider_with_env(
    config: &Config,
    resolved: &ResolvedModel,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<Arc<dyn ModelProvider>, LoomError> {
    if let Some(settings) = config.providers.get(&resolved.provider) {
        let effective_prompt_cache = settings
            .prompt_cache
            .or(config.prompt_cache)
            .unwrap_or(resolved.info.effective_capabilities().prompt_caching);
        let base_url = non_empty(env, "LOOM_BASE_URL")
            .or_else(|| settings.base_url.clone())
            .or_else(|| resolved.base_url.clone());
        let kind = settings.kind.trim();
        match kind {
            "anthropic" => {
                let key_env = settings
                    .api_key_env
                    .as_deref()
                    .unwrap_or("ANTHROPIC_API_KEY");
                let key = env_key(env, key_env)?;
                let mut provider =
                    AnthropicProvider::from_api_key(key).with_prompt_cache(effective_prompt_cache);
                if let Some(base_url) = base_url {
                    provider = provider.with_base_url(base_url);
                }
                Ok(Arc::new(provider))
            }
            "openai" | "openai-compatible" => {
                if kind == "openai-compatible" && base_url.is_none() {
                    return Err(LoomError::config(format!(
                        "provider `{}` with kind `openai-compatible` requires `base_url`",
                        resolved.provider
                    )));
                }
                let key_env = settings.api_key_env.as_deref().unwrap_or("OPENAI_API_KEY");
                let key = env_key(env, key_env)?;
                let mut provider = OpenAiProvider::from_api_key(key);
                if let Some(base_url) = base_url {
                    provider = provider.with_base_url(base_url);
                }
                Ok(Arc::new(provider))
            }
            "openai-responses" => {
                let key_env = settings.api_key_env.as_deref().unwrap_or("OPENAI_API_KEY");
                let key = env_key(env, key_env)?;
                let mut provider = OpenAiResponsesProvider::from_api_key(key);
                if let Some(base_url) = base_url {
                    provider = provider.with_base_url(base_url);
                }
                Ok(Arc::new(provider))
            }
            other => Err(LoomError::config(format!(
                "unknown provider kind `{other}` for provider `{}`",
                resolved.provider
            ))),
        }
    } else {
        let effective_prompt_cache = config
            .prompt_cache
            .unwrap_or(resolved.info.effective_capabilities().prompt_caching);
        match resolved.provider.as_str() {
            "anthropic" => {
                let key = env_key(env, "ANTHROPIC_API_KEY")?;
                let mut provider =
                    AnthropicProvider::from_api_key(key).with_prompt_cache(effective_prompt_cache);
                if let Some(base_url) = &resolved.base_url {
                    provider = provider.with_base_url(base_url.clone());
                }
                Ok(Arc::new(provider))
            }
            "openai" => {
                let key = env_key(env, "OPENAI_API_KEY")?;
                let mut provider = OpenAiProvider::from_api_key(key);
                if let Some(base_url) = &resolved.base_url {
                    provider = provider.with_base_url(base_url.clone());
                }
                Ok(Arc::new(provider))
            }
            "openai-responses" => {
                let key = env_key(env, "OPENAI_API_KEY")?;
                let mut provider = OpenAiResponsesProvider::from_api_key(key);
                if let Some(base_url) = &resolved.base_url {
                    provider = provider.with_base_url(base_url.clone());
                }
                Ok(Arc::new(provider))
            }
            provider => Err(LoomError::config(format!("unknown provider: {provider}"))),
        }
    }
}

pub fn compaction_config(resolved: &ResolvedModel, config: &Config) -> CompactionConfig {
    compaction_config_for_model_info(&resolved.info, config)
}

pub(crate) fn compaction_config_for_model_info(
    info: &ModelInfo,
    config: &Config,
) -> CompactionConfig {
    CompactionConfig {
        context_window: info.effective.context_window,
        reserve_ratio: config
            .compaction
            .as_ref()
            .and_then(|settings| settings.reserve_ratio)
            .unwrap_or(0.2),
        keep_turns: config
            .compaction
            .as_ref()
            .and_then(|settings| settings.keep_turns)
            .unwrap_or(2),
        keep_recent_tokens: config
            .compaction
            .as_ref()
            .and_then(|settings| settings.keep_recent_tokens)
            .unwrap_or(20_000),
    }
}
