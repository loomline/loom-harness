use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use loom_core::{LoomError, ModelParams, PermissionMode, RetryConfig};
use loom_layout::WorkspaceLayout;
use loom_providers::{Modality, ModelCapabilities, ModelInfo, ModelPricing};
use loom_session::CompactionConfig;

mod extensions;
mod models;
pub(crate) use models::fallback_model_info;
pub use models::{
    RequestHeaderBridge, ResolvedModel, build_catalog, build_catalog_with_base, build_provider,
    build_provider_with_api_key_store, build_provider_with_api_key_store_and_header_hook,
    build_provider_with_config, build_provider_with_env, infer_provider_from_id, resolve_model,
    resolve_model_with_env, resolved_thinking, resource_filters, try_build_catalog,
    try_build_catalog_with_base,
};
pub(crate) use models::{apply_selection_hooks_async, apply_selection_hooks_sync};
use models::{merge_params, validate_providers};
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
    pub resources: ResourcesSettings,
    #[serde(default)]
    pub ui: UiSettings,
    /// Per-extension config tables keyed by extension name, including the
    /// per-extension `enabled` control key. Reserved runtime scalars are
    /// extracted into `extension_runtime` instead.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extensions: BTreeMap<String, serde_json::Value>,
    /// Host-wide extension switch parsed from `[extensions].enabled`. `None`
    /// and `Some(true)` load extensions; `Some(false)` disables the extension
    /// host, bundled goal, and injected extension hosts for the session.
    #[serde(skip)]
    pub extensions_enabled: Option<bool>,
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

/// `[resources]`: visibility filters over loaded skills, prompts, and themes.
/// User filters always apply; project filters apply only when the project is
/// trusted (enforced by [`Config::merged_with`]).
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ResourcesSettings {
    #[serde(default)]
    pub filters: Vec<String>,
}

impl ResourcesSettings {
    fn merged_with(&self, overlay: &ResourcesSettings) -> ResourcesSettings {
        let mut filters = self.filters.clone();
        filters.extend(overlay.filters.iter().cloned());
        ResourcesSettings { filters }
    }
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

    /// Layered load with an explicit user config directory; avoids HOME and
    /// `LOOM_CONFIG_DIR` lookups for embedded hosts.
    pub fn load_with_config_dir(cwd: &Path, config_dir: &Path) -> Result<Config, LoomError> {
        let project = Self::project_config_path(cwd);
        let user = config_dir.join("config.toml");
        Self::load_paths(Some(&project), Some(&user))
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
        resource_filters(&config)?;
        try_build_catalog(&config)?;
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
            resources: if merge_provider_network {
                self.resources.merged_with(&overlay.resources)
            } else {
                self.resources.clone()
            },
            // UI preferences are user-controlled presentation settings; project
            // config must not override the user's terminal appearance.
            ui: self.ui.clone(),
            extensions: merged_extensions.0,
            extensions_enabled: merged_extensions.2,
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
        workspace_layout(cwd).state_dir().join("config.toml")
    }
}

/// User-level config/resource directory from the environment: a trimmed
/// non-empty `LOOM_CONFIG_DIR`, then `$HOME/.config/loom`, or `None` when
/// neither is set.
pub fn default_config_dir() -> Option<PathBuf> {
    if let Ok(dir) = std::env::var("LOOM_CONFIG_DIR") {
        let trimmed = dir.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed));
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        let trimmed = home.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed).join(".config").join("loom"));
        }
    }
    None
}

/// User config directory with the per-process temp fallback so an unset
/// environment never promotes workspace `.loom` to a trusted user layer.
pub fn config_dir(workspace: &Path) -> PathBuf {
    let _ = workspace;
    default_config_dir()
        .unwrap_or_else(|| std::env::temp_dir().join(format!("loom-config-{}", std::process::id())))
}

/// Coding-agent project state directory name under each workspace root.
pub const DEFAULT_STATE_DIR_NAME: &str = ".loom";

/// Default coding-agent workspace layout: workspace root with state under
/// [`DEFAULT_STATE_DIR_NAME`], plus the environment-resolved user config
/// directory.
pub fn workspace_layout(workspace: &Path) -> WorkspaceLayout {
    WorkspaceLayout::new(workspace, DEFAULT_STATE_DIR_NAME).with_config_dir(config_dir(workspace))
}

/// Coding-agent workspace layout with an explicit user config directory,
/// avoiding environment lookups.
pub fn workspace_layout_with_config_dir(workspace: &Path, config_dir: &Path) -> WorkspaceLayout {
    WorkspaceLayout::new(workspace, DEFAULT_STATE_DIR_NAME).with_config_dir(config_dir)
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
