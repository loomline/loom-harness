use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use loom_core::{LoomError, ModelParams, PermissionMode};
use loom_layout::WorkspaceLayout;
use loom_providers::ModelInfo;
use loom_runtime::RuntimeConfig;
use loom_session::CompactionConfig;

mod extensions;
mod models;
pub(crate) use models::fallback_model_info;
pub use models::{
    ProviderBuildRequest, ProviderFactory, RequestHeaderBridge, ResolvedModel, build_catalog,
    build_catalog_with_base, build_provider, infer_provider_from_id, resolve_model,
    resolve_model_with_env, resolved_thinking, resource_filters, try_build_catalog,
    try_build_catalog_with_base,
};
mod keymap;
mod mouse;
mod notifications;
mod onboarding;
mod permissions;
mod probe;
mod resources;
mod subagent;
mod vim;
pub use extensions::{
    DEFAULT_MAX_CONSECUTIVE_TURNS, DEFAULT_MAX_PENDING_INPUTS, DEFAULT_MODEL_JOB_TIMEOUT_MS,
    ExtensionRuntimeSettings,
};
pub use keymap::{UiKeymapSettings, resolved_ui_keymap};
pub use loom_runtime::{
    CompactionSettings, DEFAULT_MAX_CONTEXT_IMAGES, DEFAULT_READ_MAX_IMAGE_BASE64_BYTES,
    DEFAULT_READ_MAX_IMAGE_BYTES, DEFAULT_READ_MAX_IMAGE_DIMENSION, FALLBACK_CONTEXT_WINDOW,
    FALLBACK_MAX_OUTPUT_TOKENS, MediaSettings, ModelOverride, PermissionRuleConfig,
    PermissionsSettings, ProviderModelConfig, ProviderSettings, RetrySettings, ToolsSettings,
};
pub use loom_subagent::{
    ChildSessionCleanup, SubagentBudgetSettings, SubagentDefinitionConfig, SubagentSettings,
    WorktreeCleanup,
};
pub use mouse::resolved_ui_mouse;
pub use notifications::{UiNotificationsSettings, resolved_ui_notifications};
pub use onboarding::{
    CREDENTIALS_FILE_NAME, CUSTOM_API_KEY_ENV, CredentialSource, CredentialsFile,
    CredentialsFileApiKeyStore, ONBOARDING_VERSION, OnboardingProviderPreset, OnboardingState,
    ProviderCredential, ProviderReadiness, STATE_FILE_NAME, TRUST_FILE_NAME,
    apply_provider_selection_to_config, apply_provider_selection_to_runtime_config,
    default_trust_store, detect_provider_readiness, parse_setup_context_window,
    resolve_provider_api_key, validate_setup_base_url, write_private_atomic,
};
pub(crate) use permissions::append_permission_rule;
pub use permissions::{permission_rules, validate_tool_groups};
pub use probe::{
    PROBE_TIMEOUT, ProbeOutcome, classify_probe_error, probe_provider_connection,
    probe_with_provider,
};
pub use resources::ResourcesSettings;
pub use subagent::{
    detect_git_repo_root, discover_coding_subagents, resolve_subagent_model,
    validate_subagent_config,
};
pub use vim::resolved_ui_vim;

pub const DEFAULT_MODEL: &str = "claude-sonnet-4-5";
pub const BUILTIN_TOOL_GROUP_NAMES: [&str; 4] = ["files", "search", "shell", "planning"];
/// Default character budget for tool outputs in `loom-coding-agent` when
/// `output_budget_chars` is omitted in config (32 KiB). Setting `0` disables
/// output budgeting.
pub const DEFAULT_OUTPUT_BUDGET_CHARS: usize = 32 * 1024;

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
    /// Explicit provider prompt-cache retention policy (`none`, `short`, `long`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_retention: Option<loom_providers::CacheRetention>,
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
    /// Permission mode name; `None` resolves to `default` (see
    /// [`resolved_permission_mode`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_mode: Option<String>,
    #[serde(default)]
    pub permissions: PermissionsSettings,
    #[serde(default)]
    pub packages: PackagesSettings,
    /// Disabled built-in resources, selectors such as `tool:bash`; user rules
    /// always apply, and project rules apply only when the project is trusted.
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
    /// Raw user-layer `[subagents.<name>]` table preserved for override
    /// tracking and monotonic user `enabled = false` enforcement.
    #[serde(skip)]
    pub user_subagents: BTreeMap<String, SubagentDefinitionConfig>,
    /// Raw project-layer `[subagents.<name>]` table preserved for override
    /// tracking and `trust_project` diagnostics.
    #[serde(skip)]
    pub project_subagents: BTreeMap<String, SubagentDefinitionConfig>,
    /// Distinguishes layered file loads from direct in-memory `Config` values.
    #[serde(skip)]
    pub subagent_layers_tracked: bool,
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

/// `[builtins]`: built-in resources disabled by selector (`<kind>:<name>`).
/// Disabled ids from user config always apply; project entries accumulate only
/// when the project is trusted so a project config cannot re-enable a built-in
/// the user disabled or alter an untrusted session.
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

impl Config {
    /// Layered load: user config at `<config_dir>/config.toml` overlaid by
    /// project `<cwd>/.loom/config.toml`, consulting `<config_dir>/trust.json`
    /// before merging project config.
    pub fn load(cwd: &Path) -> Result<Config, LoomError> {
        match default_config_dir() {
            Some(config_dir) => Self::load_with_config_dir_and_trust(cwd, &config_dir, None),
            None => {
                let project = Self::project_config_path(cwd);
                Self::load_paths(Some(&project), None)
            }
        }
    }

    /// Layered load with an explicit user config directory; avoids HOME and
    /// `LOOM_CONFIG_DIR` lookups for embedded hosts and consults
    /// `<config_dir>/trust.json` before merging project config.
    pub fn load_with_config_dir(cwd: &Path, config_dir: &Path) -> Result<Config, LoomError> {
        Self::load_with_config_dir_and_trust(cwd, config_dir, None)
    }

    /// Layered load with an explicit user config directory and optional live
    /// trust override (`Some(true)` = trust project for this load, `Some(false)`
    /// = keep project untrusted for this load, `None` = consult `trust.json`).
    ///
    /// A project's own `.loom/config.toml` can never grant trust to itself.
    pub fn load_with_config_dir_and_trust(
        cwd: &Path,
        config_dir: &Path,
        trust_override: Option<bool>,
    ) -> Result<Config, LoomError> {
        let project = Self::project_config_path(cwd);
        let user = config_dir.join("config.toml");
        let store_trusted = match trust_override {
            Some(_) => false,
            None => {
                default_trust_store(Some(config_dir))
                    .and_then(|store| store.get(cwd).ok().flatten())
                    == Some(true)
            }
        };
        let factory = ProviderFactory::builtin();
        let config = loom_runtime::load_layered_toml(
            Some(&user),
            Some(&project),
            Config::default,
            |base| match trust_override {
                Some(override_trust) => override_trust,
                None => base.trust_project || store_trusted,
            },
            |mut base, project, trusted| {
                base.trust_project = trusted;
                base.merged_with(&project)
            },
        )?;
        let mut config = config;
        config.trust_project = match trust_override {
            Some(override_trust) => override_trust,
            None => config.trust_project || store_trusted,
        };
        loom_runtime::validate_providers_with_factory(&config.runtime_config(), &factory)?;
        subagent::validate_loaded_config_with_factory(&config, &factory)?;
        crate::builtin_policy::validate_builtin_policy(&config)?;
        resource_filters(&config)?;
        config.validate_resources()?;
        try_build_catalog_with_base(&config, factory.builtin_catalog())?;
        Ok(config)
    }

    /// Testable variant with explicit paths (None = skip that layer; files may
    /// not exist).
    pub fn load_paths(project: Option<&Path>, user: Option<&Path>) -> Result<Config, LoomError> {
        Self::load_paths_with_factory(project, user, &ProviderFactory::builtin())
    }

    /// Variant of [`Self::load_paths`] validating configured providers and
    /// catalog entries against an injected [`ProviderFactory`].
    pub fn load_paths_with_factory(
        project: Option<&Path>,
        user: Option<&Path>,
        factory: &ProviderFactory,
    ) -> Result<Config, LoomError> {
        let config = loom_runtime::load_layered_toml(
            user,
            project,
            Config::default,
            |base| base.trust_project,
            |base, project, _| base.merged_with(&project),
        )?;
        loom_runtime::validate_providers_with_factory(&config.runtime_config(), factory)?;
        subagent::validate_loaded_config_with_factory(&config, factory)?;
        crate::builtin_policy::validate_builtin_policy(&config)?;
        resource_filters(&config)?;
        config.validate_resources()?;
        try_build_catalog_with_base(&config, factory.builtin_catalog())?;
        Ok(config)
    }

    /// Load a single file; Ok(None) if it does not exist.
    pub fn load_file(path: &Path) -> Result<Option<Config>, LoomError> {
        loom_runtime::load_config_file(path)
    }

    pub fn runtime_config(&self) -> RuntimeConfig {
        RuntimeConfig {
            model: self.model.clone(),
            provider: self.provider.clone(),
            base_url: self.base_url.clone(),
            params: self.params.clone(),
            thinking: self.thinking.clone(),
            prompt_cache: self.prompt_cache,
            cache_retention: self.cache_retention,
            models: self.models.clone(),
            providers: self.providers.clone(),
            compaction: self.compaction.clone(),
            trust_project: self.trust_project,
            output_budget_chars: self.output_budget_chars,
            max_turns: self.max_turns,
            permission_mode: self.permission_mode.clone(),
            permissions: self.permissions.clone(),
            disabled_tools: Vec::new(),
            disabled_middlewares: Vec::new(),
            retry: self.retry.clone(),
            tools: self.tools.clone(),
            media: self.media.clone(),
            extensions_enabled: self.extensions_enabled,
            extensions: self.extensions.clone(),
            extension_runtime: self.extension_runtime.clone(),
        }
    }

    /// `overlay` wins field by field; nested maps merge per field.
    pub fn merged_with(&self, overlay: &Config) -> Config {
        let merge_provider_network = self.trust_project;
        let merged = self.runtime_config().merged_with(&overlay.runtime_config());
        let subagent = if merge_provider_network {
            self.subagent.merged_with(&overlay.subagent)
        } else {
            self.subagent.clone()
        };
        let mut subagents = self.subagents.clone();
        let user_subagents = if self.subagent_layers_tracked {
            self.user_subagents.clone()
        } else {
            self.subagents.clone()
        };
        let mut project_subagents = self.project_subagents.clone();
        for (name, definition) in &overlay.subagents {
            project_subagents.insert(name.clone(), definition.clone());
        }
        if merge_provider_network {
            for (name, definition) in &overlay.subagents {
                let user_disabled =
                    user_subagents.get(name).and_then(|cfg| cfg.enabled) == Some(false);
                let mut merged_def = definition.clone();
                if user_disabled && merged_def.enabled == Some(true) {
                    merged_def.enabled = Some(false);
                }
                subagents.insert(name.clone(), merged_def);
            }
        }
        Config {
            model: merged.model,
            provider: merged.provider,
            base_url: merged.base_url,
            params: merged.params,
            thinking: merged.thinking,
            prompt_cache: merged.prompt_cache,
            cache_retention: merged.cache_retention,
            models: merged.models,
            providers: merged.providers,
            compaction: merged.compaction,
            // Trust is a repository-controlled input and must never be granted
            // or weakened by the project layer; it comes only from the user
            // config layer.
            trust_project: merged.trust_project,
            output_budget_chars: merged.output_budget_chars,
            max_turns: merged.max_turns,
            permission_mode: merged.permission_mode,
            permissions: merged.permissions,
            // Package registry choice is user-controlled; project config must
            // not redirect package installs to a different source.
            packages: self.packages.clone(),
            builtins: if merge_provider_network {
                self.builtins.merged_with(&overlay.builtins)
            } else {
                self.builtins.clone()
            },
            retry: merged.retry,
            tools: merged.tools,
            media: merged.media,
            subagent,
            subagents,
            user_subagents,
            project_subagents,
            subagent_layers_tracked: true,
            resources: if merge_provider_network {
                self.resources.merged_with(&overlay.resources)
            } else {
                self.resources.clone()
            },
            // UI preferences are user-controlled presentation settings; project
            // config must not override the user's terminal appearance.
            ui: self.ui.clone(),
            extensions: merged.extensions,
            extensions_enabled: merged.extensions_enabled,
            extension_runtime: merged.extension_runtime,
        }
    }

    pub fn user_config_path() -> Option<PathBuf> {
        default_config_dir().map(|dir| dir.join("config.toml"))
    }

    pub fn project_config_path(cwd: &Path) -> PathBuf {
        workspace_layout(cwd).project_dir().join("config.toml")
    }

    /// Effective character budget for tool outputs in `loom-coding-agent`.
    /// `None` in config defaults to [`DEFAULT_OUTPUT_BUDGET_CHARS`] (32 KiB);
    /// `Some(0)` disables output budgeting.
    pub fn resolved_output_budget_chars(&self) -> Option<usize> {
        match self.output_budget_chars {
            None => Some(DEFAULT_OUTPUT_BUDGET_CHARS),
            Some(0) => None,
            Some(limit) => Some(limit),
        }
    }

    /// Whether skills discovery, `SkillTool`, S0 `# Skills`, and `/skill:*`
    /// commands are enabled (default `true`).
    pub fn resolved_skills_enabled(&self) -> bool {
        self.resources.skills_enabled.unwrap_or(true)
    }

    /// Whether `.agents/skills` roots are enabled (default `true` for coding-agent).
    pub fn include_agents_skills(&self) -> bool {
        self.resources.include_agents_skills.unwrap_or(true)
    }

    /// Whether legacy `.agent/skills` roots are enabled (default `false`).
    pub fn include_legacy_agent_skills(&self) -> bool {
        self.resources.include_legacy_agent_skills.unwrap_or(false)
    }

    /// Whether ancestor-directory skill discovery up to the repository
    /// boundary is enabled (default `true`).
    pub fn ancestor_discovery(&self) -> bool {
        self.resources.ancestor_discovery.unwrap_or(true)
    }

    /// Effective channel name preferred inside versioned skill directories
    /// (default `"stable"`).
    pub fn resolved_versioned_channel(&self) -> &str {
        self.resources
            .versioned_channel
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or(loom_resources::DEFAULT_VERSIONED_CHANNEL)
    }

    /// Effective byte cap for rendered skill metadata in system prompts.
    /// `None` in config uses [`loom_resources::DEFAULT_SKILLS_METADATA_MAX_BYTES`];
    /// `Some(0)` disables truncation.
    pub fn resolved_skills_metadata_max_bytes(&self) -> Option<usize> {
        match self.resources.skills_metadata_max_bytes {
            None => Some(loom_resources::DEFAULT_SKILLS_METADATA_MAX_BYTES),
            Some(0) => None,
            Some(limit) => Some(limit),
        }
    }

    /// Effective per-page byte limit for `SkillTool` body reads
    /// (default [`loom_resources::DEFAULT_SKILL_BODY_MAX_BYTES`]).
    pub fn resolved_skill_body_page_bytes(&self) -> usize {
        self.resources
            .skill_body_page_bytes
            .filter(|&limit| limit > 0)
            .unwrap_or(loom_resources::DEFAULT_SKILL_BODY_MAX_BYTES)
    }

    /// Effective byte limit for Level 3 skill bundle manifests
    /// (default [`loom_resources::DEFAULT_SKILL_BUNDLE_MAX_BYTES`]).
    pub fn resolved_skill_bundle_max_bytes(&self) -> usize {
        self.resources
            .skill_bundle_max_bytes
            .filter(|&limit| limit > 0)
            .unwrap_or(loom_resources::DEFAULT_SKILL_BUNDLE_MAX_BYTES)
    }

    /// Validated `[resources] reload_policy` (`"manual"` or `"before_turn"`,
    /// case-insensitive; default `Manual`).
    pub fn resolved_reload_policy(&self) -> Result<loom_runtime::ResourceReloadPolicy, LoomError> {
        resources::parse_reload_policy(self.resources.reload_policy.as_deref())
    }

    /// Whether the optional background dirty-flag watcher for skill files is
    /// enabled (user-layer only; default `false`).
    pub fn skills_watcher_enabled(&self) -> bool {
        self.resources.watcher_enabled.unwrap_or(false)
    }

    /// Validate `[resources]` scalar fields (`reload_policy`,
    /// `versioned_channel`).
    pub fn validate_resources(&self) -> Result<(), LoomError> {
        self.resolved_reload_policy()?;
        resources::validate_versioned_channel(self.resources.versioned_channel.as_deref())?;
        Ok(())
    }

    /// Construct [`loom_runtime::SkillsRuntimeConfig`] from `[resources]`.
    /// Callers loading untrusted/raw configs should validate with
    /// [`Self::validate_resources`] or [`Self::resolved_reload_policy`] first.
    pub fn skills_runtime_config(&self) -> loom_runtime::SkillsRuntimeConfig {
        let base = if self.resolved_skills_enabled() {
            loom_runtime::SkillsRuntimeConfig::enabled()
        } else {
            loom_runtime::SkillsRuntimeConfig::disabled()
        };
        let bundle_options = loom_resources::BundleManifestOptions::default()
            .with_max_bytes(self.resolved_skill_bundle_max_bytes());
        let reload_policy = self
            .resolved_reload_policy()
            .unwrap_or(loom_runtime::ResourceReloadPolicy::Manual);
        base.with_body_page_bytes(self.resolved_skill_body_page_bytes())
            .with_bundle_options(bundle_options)
            .with_reload_policy(reload_policy)
    }

    /// Build [`loom_resources::ResourceLoadOptions`] from `[resources]`.
    /// When `allow_home_lookup` is true, user `~/.agents/skills` and `~/`
    /// expansion are resolved from `$HOME`.
    pub fn resource_load_options(
        &self,
        workspace: &Path,
        config_dir: &Path,
        allow_home_lookup: bool,
    ) -> loom_resources::ResourceLoadOptions {
        resources::build_resource_load_options(
            &self.resources,
            workspace,
            config_dir,
            allow_home_lookup,
        )
    }
}

/// User-level config/resource directory from the environment: a trimmed
/// non-empty `LOOM_CONFIG_DIR`, then `$HOME/.loom`, or `None` when neither is
/// set.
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
            return Some(PathBuf::from(trimmed).join(".loom"));
        }
    }
    None
}

/// Deterministic `<slug>-<hash8>` directory key for a workspace so runtime
/// state stored outside the repository stays readable and collision-free.
pub fn project_state_key(workspace: &Path) -> String {
    let canonical = std::fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
    let raw_name = canonical
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("workspace");
    let slug: String = raw_name
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                ch.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let slug = slug.trim_matches('-');
    let slug = if slug.is_empty() { "workspace" } else { slug };
    let digest = ring::digest::digest(
        &ring::digest::SHA256,
        canonical.to_string_lossy().as_bytes(),
    );
    let mut hex = String::with_capacity(8);
    for byte in &digest.as_ref()[..4] {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    format!("{slug}-{hex}")
}

/// Runtime state directory for `workspace` rooted under `config_dir/projects/`
/// (no environment lookups).
pub fn project_state_dir(workspace: &Path, config_dir: &Path) -> PathBuf {
    config_dir
        .join("projects")
        .join(project_state_key(workspace))
}

fn default_state_dir(workspace: &Path, config_dir: &Path) -> PathBuf {
    if let Ok(dir) = std::env::var("LOOM_STATE_DIR") {
        let trimmed = dir.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    project_state_dir(workspace, config_dir)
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

/// Default coding-agent workspace layout: project declarative config/resources
/// stay under `<workspace>/.loom`, while runtime state lives under
/// `LOOM_STATE_DIR` or `<config_dir>/projects/<slug>-<hash8>`.
pub fn workspace_layout(workspace: &Path) -> WorkspaceLayout {
    let cfg_dir = config_dir(workspace);
    let state_dir = default_state_dir(workspace, &cfg_dir);
    WorkspaceLayout::new(workspace, DEFAULT_STATE_DIR_NAME)
        .with_config_dir(cfg_dir)
        .with_state_dir(state_dir)
}

/// Coding-agent workspace layout with an explicit user config directory,
/// avoiding environment lookups.
pub fn workspace_layout_with_config_dir(workspace: &Path, config_dir: &Path) -> WorkspaceLayout {
    WorkspaceLayout::new(workspace, DEFAULT_STATE_DIR_NAME)
        .with_config_dir(config_dir)
        .with_state_dir(project_state_dir(workspace, config_dir))
}

/// Resolve a coding-agent workspace layout using `config_dir` when supplied,
/// falling back to [`workspace_layout`] otherwise.
pub fn workspace_layout_for(workspace: &Path, config_dir: Option<&Path>) -> WorkspaceLayout {
    match config_dir {
        Some(dir) => workspace_layout_with_config_dir(workspace, dir),
        None => workspace_layout(workspace),
    }
}

/// Effective permission mode for a config. An omitted mode resolves to
/// `default` so workspace read-only calls allow while mutating tools and shell
/// commands prompt; any configured value must name a builtin mode so typos fail
/// at startup instead of silently allowing/denying calls.
pub fn resolved_permission_mode(config: &Config) -> Result<PermissionMode, LoomError> {
    config
        .runtime_config()
        .resolved_permission_mode(PermissionMode::DEFAULT)
}

/// Effective terminal UI theme. Absent stays unset so the frontend picks its
/// own default; built-in modes (`dark`, `light`, `auto`) are normalized to
/// lowercase, while valid custom theme identifiers preserve their original
/// case so exact-match lookup wins over case-insensitive fallback. Empty or
/// malformed names fail at startup instead of silently falling back.
pub fn resolved_ui_theme(config: &Config) -> Result<Option<String>, LoomError> {
    let Some(value) = &config.ui.theme else {
        return Ok(None);
    };
    let trimmed = value.trim();
    let lower = trimmed.to_ascii_lowercase();
    match lower.as_str() {
        "dark" | "light" | "auto" => Ok(Some(lower)),
        _ => {
            loom_resources::validate_theme_name(trimmed)
                .map_err(|message| LoomError::config(format!("invalid ui theme: {message}")))?;
            Ok(Some(trimmed.to_string()))
        }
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
    config.runtime_config().compaction_config(info)
}
