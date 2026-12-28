//! User-level onboarding state, provider credentials, and setup helpers.
//!
//! Keeps ephemeral onboarding completion state in `~/.loom/state.json`
//! separate from user-authored `~/.loom/config.toml`, stores project trust
//! decisions in `~/.loom/trust.json`, and stores optional API keys in
//! `~/.loom/credentials.toml` with `0600` permissions on Unix. Environment
//! variables always take precedence over stored credentials.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

use loom_core::LoomError;
use loom_providers::ApiKeyStore;
use loom_runtime::ProjectTrustStore;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{Config, ProviderSettings, default_config_dir};

/// Current onboarding wizard schema version.
pub const ONBOARDING_VERSION: u32 = 1;

/// Default filename for user-level onboarding state.
pub const STATE_FILE_NAME: &str = "state.json";

/// Default filename for user-level project-trust decisions (`0600` on Unix).
pub const TRUST_FILE_NAME: &str = "trust.json";

/// Default filename for user-level provider credentials (`0600` on Unix).
pub const CREDENTIALS_FILE_NAME: &str = "credentials.toml";

/// Resolve the [`ProjectTrustStore`] rooted at `config_dir` (when provided) or
/// [`default_config_dir`].
pub fn default_trust_store(config_dir: Option<&Path>) -> Option<ProjectTrustStore> {
    let dir = match config_dir {
        Some(dir) => dir.to_path_buf(),
        None => default_config_dir()?,
    };
    Some(ProjectTrustStore::new(dir.join(TRUST_FILE_NAME)))
}

/// User-level onboarding state stored in `~/.loom/state.json`.
///
/// Project trust decisions live exclusively in `~/.loom/trust.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OnboardingState {
    #[serde(default)]
    pub onboarding_version: u32,
}

impl OnboardingState {
    /// Default path: `<user_config_dir>/state.json`.
    pub fn default_path() -> Option<PathBuf> {
        default_config_dir().map(|dir| dir.join(STATE_FILE_NAME))
    }

    /// Load onboarding state; returns default when the file does not exist.
    pub fn load_from(path: &Path) -> Result<Self, LoomError> {
        let raw = match std::fs::read_to_string(path) {
            Ok(raw) => raw,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::default());
            }
            Err(error) => {
                return Err(LoomError::config(format!(
                    "failed to read onboarding state {}: {error}",
                    path.display()
                )));
            }
        };
        serde_json::from_str(&raw).map_err(|error| {
            LoomError::config(format!(
                "invalid onboarding state {}: {error}",
                path.display()
            ))
        })
    }

    /// Persist onboarding state atomically with `0600` permissions on Unix.
    pub fn save_to(&self, path: &Path) -> Result<(), LoomError> {
        let json = serde_json::to_string_pretty(self).map_err(|error| {
            LoomError::config(format!("failed to serialize onboarding state: {error}"))
        })?;
        write_private_atomic(path, format!("{json}\n").as_bytes())
    }

    /// Whether global onboarding has completed at the current version.
    pub fn is_onboarding_complete(&self) -> bool {
        self.onboarding_version >= ONBOARDING_VERSION
    }

    /// Record global onboarding completion.
    pub fn mark_onboarding_complete(&mut self) {
        self.onboarding_version = ONBOARDING_VERSION;
    }
}

/// Stored API key entry for one provider.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderCredential {
    pub api_key: String,
}

/// User-level credentials file stored at `~/.loom/credentials.toml` (`0600`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CredentialsFile {
    #[serde(default)]
    pub providers: BTreeMap<String, ProviderCredential>,
}

impl CredentialsFile {
    /// Default path: `<user_config_dir>/credentials.toml`.
    pub fn default_path() -> Option<PathBuf> {
        default_config_dir().map(|dir| dir.join(CREDENTIALS_FILE_NAME))
    }

    /// Load credentials; returns empty when the file does not exist.
    pub fn load_from(path: &Path) -> Result<Self, LoomError> {
        let raw = match std::fs::read_to_string(path) {
            Ok(raw) => raw,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::default());
            }
            Err(error) => {
                return Err(LoomError::config(format!(
                    "failed to read credentials file {}: {error}",
                    path.display()
                )));
            }
        };
        toml::from_str(&raw).map_err(|error| {
            LoomError::config(format!(
                "invalid credentials file {}: {error}",
                path.display()
            ))
        })
    }

    /// Persist credentials atomically with `0600` permissions on Unix.
    pub fn save_to(&self, path: &Path) -> Result<(), LoomError> {
        let body = toml::to_string_pretty(self).map_err(|error| {
            LoomError::config(format!("failed to serialize credentials file: {error}"))
        })?;
        write_private_atomic(path, body.as_bytes())
    }

    /// Store or update the API key for `provider`.
    pub fn set_api_key(&mut self, provider: impl Into<String>, api_key: impl Into<String>) {
        let key = api_key.into();
        let trimmed = key.trim().to_string();
        if !trimmed.is_empty() {
            self.providers
                .insert(provider.into(), ProviderCredential { api_key: trimmed });
        }
    }

    /// Read a stored API key for `provider`, if non-empty.
    pub fn api_key(&self, provider: &str) -> Option<&str> {
        self.providers
            .get(provider)
            .map(|entry| entry.api_key.trim())
            .filter(|value| !value.is_empty())
    }
}

/// Environment variable name reserved for custom OpenAI-compatible endpoints.
pub const CUSTOM_API_KEY_ENV: &str = "LOOM_CUSTOM_API_KEY";

/// Dynamic [`ApiKeyStore`] backed by a user `credentials.toml` file.
///
/// Reads from disk on each lookup so keys written by `/setup` take effect in
/// live sessions without restarting. Constructed with an explicit path so
/// embedded hosts and tests stay isolated from `~/.loom`.
#[derive(Debug, Clone)]
pub struct CredentialsFileApiKeyStore {
    path: PathBuf,
}

impl CredentialsFileApiKeyStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

fn provider_slug_for_env_key(key: &str) -> Option<&'static str> {
    match key {
        "ANTHROPIC_API_KEY" => Some("anthropic"),
        "OPENAI_API_KEY" => Some("openai"),
        CUSTOM_API_KEY_ENV => Some("custom"),
        _ => None,
    }
}

impl ApiKeyStore for CredentialsFileApiKeyStore {
    fn get(&self, key: &str) -> Option<String> {
        let key = key.trim();
        if key.is_empty() {
            return None;
        }
        let creds = CredentialsFile::load_from(&self.path).ok()?;
        if let Some(slug) = provider_slug_for_env_key(key)
            && let Some(value) = creds.api_key(slug)
        {
            return Some(value.to_string());
        }
        creds.api_key(key).map(str::to_string)
    }
}

/// Built-in provider presets offered during first-run setup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnboardingProviderPreset {
    Anthropic,
    OpenAi,
    CustomOpenAi,
}

impl OnboardingProviderPreset {
    /// All presets in menu order.
    pub const ALL: [Self; 3] = [Self::Anthropic, Self::OpenAi, Self::CustomOpenAi];

    pub fn slug(self) -> &'static str {
        match self {
            Self::Anthropic => "anthropic",
            Self::OpenAi => "openai",
            Self::CustomOpenAi => "custom",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Anthropic => "Anthropic (Claude)",
            Self::OpenAi => "OpenAI (GPT)",
            Self::CustomOpenAi => "Custom OpenAI-compatible endpoint (base URL)",
        }
    }

    pub fn env_var(self) -> Option<&'static str> {
        match self {
            Self::Anthropic => Some("ANTHROPIC_API_KEY"),
            Self::OpenAi => Some("OPENAI_API_KEY"),
            Self::CustomOpenAi => Some(CUSTOM_API_KEY_ENV),
        }
    }

    pub fn default_model(self) -> &'static str {
        match self {
            Self::Anthropic => "claude-sonnet-4-5",
            Self::OpenAi => "gpt-4.1",
            Self::CustomOpenAi => "gpt-4.1",
        }
    }

    pub fn default_base_url(self) -> Option<&'static str> {
        None
    }

    pub fn requires_api_key(self) -> bool {
        true
    }
}

/// Where a resolved provider credential came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CredentialSource {
    Env(String),
    CredentialsFile,
}

/// High-level readiness check used before entering TUI or printing setup hints.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderReadiness {
    Ready {
        provider: String,
        source: CredentialSource,
    },
    Missing,
}

impl ProviderReadiness {
    pub fn is_ready(&self) -> bool {
        matches!(self, Self::Ready { .. })
    }
}

fn default_env_key_for_provider(provider: &str) -> Option<&'static str> {
    match provider {
        "anthropic" => Some("ANTHROPIC_API_KEY"),
        "openai" => Some("OPENAI_API_KEY"),
        "custom" => Some(CUSTOM_API_KEY_ENV),
        _ => None,
    }
}

/// Resolve an API key for `provider`, always preferring environment variables.
pub fn resolve_provider_api_key(
    provider: &str,
    env: &dyn Fn(&str) -> Option<String>,
    creds: &CredentialsFile,
) -> Option<(String, CredentialSource)> {
    if let Some(key_name) = default_env_key_for_provider(provider)
        && let Some(value) = env(key_name).map(|v| v.trim().to_string())
        && !value.is_empty()
    {
        return Some((value, CredentialSource::Env(key_name.to_string())));
    }
    if let Some(value) = creds.api_key(provider) {
        return Some((value.to_string(), CredentialSource::CredentialsFile));
    }
    None
}

/// Validate the base URL entered during setup for `preset`.
///
/// Requires a non-empty `http://` or `https://` URL for
/// [`OnboardingProviderPreset::CustomOpenAi`], and accepts either blank or an
/// `http://` / `https://` URL for built-in presets.
pub fn validate_setup_base_url(
    preset: OnboardingProviderPreset,
    raw: Option<&str>,
) -> Result<Option<String>, LoomError> {
    let trimmed = raw.map(str::trim).unwrap_or("");
    if trimmed.is_empty() {
        return match preset {
            OnboardingProviderPreset::CustomOpenAi => Err(LoomError::config(
                "base URL is required for custom OpenAI-compatible endpoints",
            )),
            OnboardingProviderPreset::Anthropic | OnboardingProviderPreset::OpenAi => Ok(None),
        };
    }
    if !trimmed.starts_with("http://") && !trimmed.starts_with("https://") {
        return Err(LoomError::config(
            "base URL must start with http:// or https://",
        ));
    }
    Ok(Some(trimmed.to_string()))
}

/// Parse an optional positive integer context-window override entered during
/// setup. Blank input returns `Ok(None)`; zero, negative, or non-integer
/// values return a config error.
pub fn parse_setup_context_window(raw: Option<&str>) -> Result<Option<usize>, LoomError> {
    let trimmed = raw.map(str::trim).unwrap_or("");
    if trimmed.is_empty() {
        return Ok(None);
    }
    let parsed = trimmed
        .parse::<usize>()
        .map_err(|_| LoomError::config("context window must be a positive integer"))?;
    if parsed == 0 {
        return Err(LoomError::config(
            "context window must be greater than zero",
        ));
    }
    Ok(Some(parsed))
}

fn check_explicit_provider_readiness(
    config: &Config,
    provider: &str,
    env: &dyn Fn(&str) -> Option<String>,
    creds: &CredentialsFile,
) -> ProviderReadiness {
    if let Some(settings) = config.providers.get(provider)
        && let Some(env_name) = settings
            .api_key_env
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
    {
        if let Some(val) = env(env_name)
            && !val.trim().is_empty()
        {
            return ProviderReadiness::Ready {
                provider: provider.to_string(),
                source: CredentialSource::Env(env_name.to_string()),
            };
        }
        if let Some(slug) = provider_slug_for_env_key(env_name)
            && creds.api_key(slug).is_some()
        {
            return ProviderReadiness::Ready {
                provider: provider.to_string(),
                source: CredentialSource::CredentialsFile,
            };
        }
        if creds.api_key(provider).is_some() || creds.api_key(env_name).is_some() {
            return ProviderReadiness::Ready {
                provider: provider.to_string(),
                source: CredentialSource::CredentialsFile,
            };
        }
        return ProviderReadiness::Missing;
    }
    if let Some((_, source)) = resolve_provider_api_key(provider, env, creds) {
        return ProviderReadiness::Ready {
            provider: provider.to_string(),
            source,
        };
    }
    ProviderReadiness::Missing
}

/// Check whether `config` + environment + stored credentials yield a usable provider.
pub fn detect_provider_readiness(
    config: &Config,
    env: &dyn Fn(&str) -> Option<String>,
    creds: &CredentialsFile,
) -> ProviderReadiness {
    if let Some(provider) = config.provider.as_deref().map(str::trim)
        && !provider.is_empty()
    {
        return check_explicit_provider_readiness(config, provider, env, creds);
    }

    if let Some(model) = config.model.as_deref().map(str::trim)
        && !model.is_empty()
    {
        let catalog = super::build_catalog(config);
        let runtime = config.runtime_config();
        let (prefixed_provider, _) = loom_runtime::split_model_reference(&runtime, &catalog, model);
        if let Some(inferred) = prefixed_provider
            .or_else(|| catalog.get(model).map(|info| info.provider.clone()))
            .or_else(|| loom_runtime::infer_provider_from_id(model))
        {
            return check_explicit_provider_readiness(config, &inferred, env, creds);
        }
    }

    for candidate in ["anthropic", "openai"] {
        if let Some((_, source)) = resolve_provider_api_key(candidate, env, creds) {
            return ProviderReadiness::Ready {
                provider: candidate.to_string(),
                source,
            };
        }
    }
    if config
        .providers
        .get("custom")
        .and_then(|s| s.base_url.as_deref())
        .is_some_and(|u| !u.trim().is_empty())
        && let Some((_, source)) = resolve_provider_api_key("custom", env, creds)
    {
        return ProviderReadiness::Ready {
            provider: "custom".to_string(),
            source,
        };
    }
    ProviderReadiness::Missing
}

/// Apply a provider preset selection directly to a [`loom_runtime::RuntimeConfig`]
/// in memory (preserving unrelated fields such as disabled tools/middlewares).
pub fn apply_provider_selection_to_runtime_config(
    runtime: &mut loom_runtime::RuntimeConfig,
    preset: OnboardingProviderPreset,
    model: &str,
    base_url: Option<&str>,
    context_window: Option<usize>,
) {
    let model = model.trim().to_string();
    let trimmed_base = base_url
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .map(str::to_string);
    runtime.provider = Some(preset.slug().to_string());
    runtime.model = Some(model.clone());
    match preset {
        OnboardingProviderPreset::CustomOpenAi => {
            runtime.base_url = None;
            let entry = runtime
                .providers
                .entry("custom".to_string())
                .or_insert_with(|| ProviderSettings {
                    kind: "openai-compatible".to_string(),
                    ..ProviderSettings::default()
                });
            entry.kind = "openai-compatible".to_string();
            entry.base_url = trimmed_base;
            entry.api_key_env = Some(CUSTOM_API_KEY_ENV.to_string());
        }
        OnboardingProviderPreset::Anthropic | OnboardingProviderPreset::OpenAi => {
            runtime.base_url = trimmed_base;
        }
    }
    if let Some(ctx) = context_window.filter(|&value| value > 0) {
        let model_override = runtime.models.entry(model).or_default();
        model_override.context_window = Some(ctx);
        if preset == OnboardingProviderPreset::CustomOpenAi {
            model_override.provider = Some("custom".to_string());
        }
    }
}

/// Update `provider`, `model`, optional `base_url` (or `[providers.custom]` for
/// [`OnboardingProviderPreset::CustomOpenAi`]), and optional per-model
/// `context_window` override in a user `config.toml` while preserving all
/// unrelated existing keys.
pub fn apply_provider_selection_to_config(
    config_path: &Path,
    preset: OnboardingProviderPreset,
    model: &str,
    base_url: Option<&str>,
    context_window: Option<usize>,
) -> Result<(), LoomError> {
    let mut table = match std::fs::read_to_string(config_path) {
        Ok(raw) if !raw.trim().is_empty() => toml::from_str::<toml::Value>(&raw)
            .map_err(|error| {
                LoomError::config(format!(
                    "failed to parse existing config {}: {error}",
                    config_path.display()
                ))
            })?
            .as_table()
            .cloned()
            .unwrap_or_default(),
        Ok(_) => toml::map::Map::new(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => toml::map::Map::new(),
        Err(error) => {
            return Err(LoomError::config(format!(
                "failed to read config {}: {error}",
                config_path.display()
            )));
        }
    };

    let trimmed_model = model.trim().to_string();
    let trimmed_base = base_url.map(str::trim).filter(|url| !url.is_empty());

    table.insert(
        "provider".to_string(),
        toml::Value::String(preset.slug().to_string()),
    );
    table.insert(
        "model".to_string(),
        toml::Value::String(trimmed_model.clone()),
    );
    match preset {
        OnboardingProviderPreset::CustomOpenAi => {
            table.remove("base_url");
            let providers_entry = table
                .entry("providers".to_string())
                .or_insert_with(|| toml::Value::Table(toml::map::Map::new()));
            if let Some(providers_table) = providers_entry.as_table_mut() {
                let custom_entry = providers_table
                    .entry("custom".to_string())
                    .or_insert_with(|| toml::Value::Table(toml::map::Map::new()));
                if let Some(custom_table) = custom_entry.as_table_mut() {
                    custom_table.insert(
                        "kind".to_string(),
                        toml::Value::String("openai-compatible".to_string()),
                    );
                    match trimmed_base {
                        Some(url) => {
                            custom_table.insert(
                                "base_url".to_string(),
                                toml::Value::String(url.to_string()),
                            );
                        }
                        None => {
                            custom_table.remove("base_url");
                        }
                    }
                    custom_table.insert(
                        "api_key_env".to_string(),
                        toml::Value::String(CUSTOM_API_KEY_ENV.to_string()),
                    );
                }
            }
        }
        OnboardingProviderPreset::Anthropic | OnboardingProviderPreset::OpenAi => {
            match trimmed_base {
                Some(url) => {
                    table.insert("base_url".to_string(), toml::Value::String(url.to_string()));
                }
                None => {
                    table.remove("base_url");
                }
            }
        }
    }
    if let Some(ctx) = context_window.filter(|&value| value > 0) {
        let models_entry = table
            .entry("models".to_string())
            .or_insert_with(|| toml::Value::Table(toml::map::Map::new()));
        if let Some(models_table) = models_entry.as_table_mut() {
            let model_entry = models_table
                .entry(trimmed_model)
                .or_insert_with(|| toml::Value::Table(toml::map::Map::new()));
            if let Some(model_table) = model_entry.as_table_mut() {
                if preset == OnboardingProviderPreset::CustomOpenAi {
                    model_table.insert(
                        "provider".to_string(),
                        toml::Value::String("custom".to_string()),
                    );
                }
                model_table.insert(
                    "context_window".to_string(),
                    toml::Value::Integer(ctx as i64),
                );
            }
        }
    }

    let rendered = toml::to_string_pretty(&toml::Value::Table(table))
        .map_err(|error| LoomError::config(format!("failed to serialize config: {error}")))?;
    write_private_atomic(config_path, rendered.as_bytes())
}

/// Write `bytes` atomically to `path` via a sibling temp file, setting `0600`
/// permissions on Unix before renaming into place.
pub fn write_private_atomic(path: &Path, bytes: &[u8]) -> Result<(), LoomError> {
    let parent = path.parent().ok_or_else(|| {
        LoomError::config(format!("path has no parent directory: {}", path.display()))
    })?;
    std::fs::create_dir_all(parent).map_err(|error| {
        LoomError::config(format!(
            "failed to create directory {}: {error}",
            parent.display()
        ))
    })?;
    let tmp_path = parent.join(format!(".tmp-{}.{}", Uuid::new_v4(), STATE_FILE_NAME));
    let mut file = open_private_new(&tmp_path)?;
    file.write_all(bytes)
        .and_then(|()| file.sync_all())
        .map_err(|error| {
            let _ = std::fs::remove_file(&tmp_path);
            LoomError::config(format!(
                "failed to write temporary file {}: {error}",
                tmp_path.display()
            ))
        })?;
    drop(file);
    std::fs::rename(&tmp_path, path).map_err(|error| {
        let _ = std::fs::remove_file(&tmp_path);
        LoomError::config(format!("failed to commit file {}: {error}", path.display()))
    })
}

fn open_private_new(path: &Path) -> Result<std::fs::File, LoomError> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path).map_err(|error| {
        LoomError::config(format!(
            "failed to create temporary file {}: {error}",
            path.display()
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_var_takes_precedence_over_credentials_file() {
        let mut creds = CredentialsFile::default();
        creds.set_api_key("anthropic", "file-key");
        let env = |key: &str| {
            if key == "ANTHROPIC_API_KEY" {
                Some("env-key".to_string())
            } else {
                None
            }
        };
        let resolved = resolve_provider_api_key("anthropic", &env, &creds).unwrap();
        assert_eq!(resolved.0, "env-key");
        assert_eq!(
            resolved.1,
            CredentialSource::Env("ANTHROPIC_API_KEY".to_string())
        );
    }

    #[test]
    fn presets_exclude_ollama_and_contain_three_entries() {
        assert_eq!(OnboardingProviderPreset::ALL.len(), 3);
        assert!(
            OnboardingProviderPreset::ALL
                .iter()
                .all(|preset| preset.slug() != "ollama")
        );
        assert_eq!(
            OnboardingProviderPreset::CustomOpenAi.env_var(),
            Some(CUSTOM_API_KEY_ENV)
        );
    }

    #[test]
    fn credentials_file_api_key_store_maps_env_keys_and_reloads_dynamically() {
        let dir = tempfile::tempdir().unwrap();
        let creds_path = dir.path().join(CREDENTIALS_FILE_NAME);
        let store = CredentialsFileApiKeyStore::new(&creds_path);

        assert_eq!(store.get("ANTHROPIC_API_KEY"), None);

        let mut creds = CredentialsFile::default();
        creds.set_api_key("anthropic", "sk-ant-1");
        creds.set_api_key("openai", "sk-oai-1");
        creds.set_api_key("custom", "sk-custom-1");
        creds.set_api_key("MY_DIRECT_KEY", "direct-val");
        creds.save_to(&creds_path).unwrap();

        assert_eq!(store.get("ANTHROPIC_API_KEY").as_deref(), Some("sk-ant-1"));
        assert_eq!(store.get("OPENAI_API_KEY").as_deref(), Some("sk-oai-1"));
        assert_eq!(
            store.get(CUSTOM_API_KEY_ENV).as_deref(),
            Some("sk-custom-1")
        );
        assert_eq!(store.get("MY_DIRECT_KEY").as_deref(), Some("direct-val"));

        // Overwriting the file is observed immediately without recreating store.
        creds.set_api_key("custom", "sk-custom-2");
        creds.save_to(&creds_path).unwrap();
        assert_eq!(
            store.get(CUSTOM_API_KEY_ENV).as_deref(),
            Some("sk-custom-2")
        );
    }

    #[test]
    fn state_persists_onboarding_version_without_project_trust_fields() {
        let dir = tempfile::tempdir().unwrap();
        let state_path = dir.path().join("state.json");

        let mut state = OnboardingState::default();
        assert!(!state.is_onboarding_complete());
        state.mark_onboarding_complete();
        state.save_to(&state_path).unwrap();

        let raw = std::fs::read_to_string(&state_path).unwrap();
        assert!(!raw.contains("trusted_projects"), "{raw}");
        assert!(!raw.contains("dismissed_projects"), "{raw}");

        let loaded = OnboardingState::load_from(&state_path).unwrap();
        assert!(loaded.is_onboarding_complete());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&state_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[test]
    fn apply_provider_selection_persists_custom_openai_and_preserves_unrelated_keys() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        std::fs::write(
            &config_path,
            "max_turns = 12\nbase_url = \"https://stale.example\"\n[ui]\ntheme = \"dark\"\n",
        )
        .unwrap();

        apply_provider_selection_to_config(
            &config_path,
            OnboardingProviderPreset::CustomOpenAi,
            "deepseek-chat",
            Some("https://api.deepseek.com/v1"),
            Some(64_000),
        )
        .unwrap();

        let parsed: toml::Value =
            toml::from_str(&std::fs::read_to_string(&config_path).unwrap()).unwrap();
        assert_eq!(parsed["provider"].as_str(), Some("custom"));
        assert_eq!(parsed["model"].as_str(), Some("deepseek-chat"));
        assert!(parsed.get("base_url").is_none());
        assert_eq!(
            parsed["providers"]["custom"]["kind"].as_str(),
            Some("openai-compatible")
        );
        assert_eq!(
            parsed["providers"]["custom"]["base_url"].as_str(),
            Some("https://api.deepseek.com/v1")
        );
        assert_eq!(
            parsed["providers"]["custom"]["api_key_env"].as_str(),
            Some(CUSTOM_API_KEY_ENV)
        );
        assert_eq!(
            parsed["models"]["deepseek-chat"]["provider"].as_str(),
            Some("custom")
        );
        assert_eq!(
            parsed["models"]["deepseek-chat"]["context_window"].as_integer(),
            Some(64_000)
        );
        assert_eq!(parsed["max_turns"].as_integer(), Some(12));
        assert_eq!(parsed["ui"]["theme"].as_str(), Some("dark"));
    }

    #[test]
    fn apply_provider_selection_clears_stale_base_url_for_builtin_presets() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        std::fs::write(
            &config_path,
            "provider = \"openai\"\nbase_url = \"https://proxy.example/v1\"\n",
        )
        .unwrap();

        apply_provider_selection_to_config(
            &config_path,
            OnboardingProviderPreset::Anthropic,
            "claude-sonnet-4-5",
            None,
            None,
        )
        .unwrap();

        let parsed: toml::Value =
            toml::from_str(&std::fs::read_to_string(&config_path).unwrap()).unwrap();
        assert_eq!(parsed["provider"].as_str(), Some("anthropic"));
        assert_eq!(parsed["model"].as_str(), Some("claude-sonnet-4-5"));
        assert!(parsed.get("base_url").is_none());
    }

    #[test]
    fn readiness_distinguishes_env_credentials_file_and_custom_api_key_env() {
        let mut creds = CredentialsFile::default();
        let empty_env = |_: &str| None;
        let cfg = Config::default();
        assert_eq!(
            detect_provider_readiness(&cfg, &empty_env, &creds),
            ProviderReadiness::Missing
        );

        let openai_env = |key: &str| {
            if key == "OPENAI_API_KEY" {
                Some("sk-test".to_string())
            } else {
                None
            }
        };
        assert_eq!(
            detect_provider_readiness(&cfg, &openai_env, &creds),
            ProviderReadiness::Ready {
                provider: "openai".to_string(),
                source: CredentialSource::Env("OPENAI_API_KEY".to_string())
            }
        );

        let mut custom_cfg = Config {
            provider: Some("custom".to_string()),
            ..Config::default()
        };
        custom_cfg.providers.insert(
            "custom".to_string(),
            ProviderSettings {
                kind: "openai-compatible".to_string(),
                base_url: Some("https://api.example.com/v1".to_string()),
                api_key_env: Some("MY_CUSTOM_KEY".to_string()),
                ..ProviderSettings::default()
            },
        );
        let custom_env = |key: &str| (key == "MY_CUSTOM_KEY").then(|| "secret".to_string());
        assert_eq!(
            detect_provider_readiness(&custom_cfg, &custom_env, &creds),
            ProviderReadiness::Ready {
                provider: "custom".to_string(),
                source: CredentialSource::Env("MY_CUSTOM_KEY".to_string())
            }
        );

        creds.set_api_key("custom", "file-secret");
        assert_eq!(
            detect_provider_readiness(&custom_cfg, &empty_env, &creds),
            ProviderReadiness::Ready {
                provider: "custom".to_string(),
                source: CredentialSource::CredentialsFile
            }
        );
    }

    #[test]
    fn detect_provider_readiness_infers_provider_from_model_before_fallback() {
        let creds = CredentialsFile::default();
        let anthropic_only = |key: &str| {
            if key == "ANTHROPIC_API_KEY" {
                Some("sk-ant-only".to_string())
            } else {
                None
            }
        };
        let cfg = Config {
            provider: None,
            model: Some("gpt-4.1".to_string()),
            ..Config::default()
        };
        assert_eq!(
            detect_provider_readiness(&cfg, &anthropic_only, &creds),
            ProviderReadiness::Missing
        );

        let openai_env = |key: &str| {
            if key == "OPENAI_API_KEY" {
                Some("sk-oai".to_string())
            } else {
                None
            }
        };
        assert_eq!(
            detect_provider_readiness(&cfg, &openai_env, &creds),
            ProviderReadiness::Ready {
                provider: "openai".to_string(),
                source: CredentialSource::Env("OPENAI_API_KEY".to_string())
            }
        );
    }

    #[test]
    fn detect_provider_readiness_resolves_model_from_configured_provider_catalog() {
        let creds = CredentialsFile::default();
        let mut cfg = Config {
            provider: None,
            model: Some("mock-model".to_string()),
            ..Config::default()
        };
        cfg.providers.insert(
            "mock".to_string(),
            ProviderSettings {
                kind: "openai-compatible".to_string(),
                base_url: Some("http://127.0.0.1:8080".to_string()),
                api_key_env: Some("TEST_API_KEY".to_string()),
                models: vec![super::super::ProviderModelConfig {
                    id: "mock-model".to_string(),
                    ..Default::default()
                }],
                ..ProviderSettings::default()
            },
        );
        let empty_env = |_: &str| None;
        assert_eq!(
            detect_provider_readiness(&cfg, &empty_env, &creds),
            ProviderReadiness::Missing
        );
        let mock_env = |key: &str| (key == "TEST_API_KEY").then(|| "test-key".to_string());
        assert_eq!(
            detect_provider_readiness(&cfg, &mock_env, &creds),
            ProviderReadiness::Ready {
                provider: "mock".to_string(),
                source: CredentialSource::Env("TEST_API_KEY".to_string())
            }
        );
    }

    #[test]
    fn validate_setup_base_url_and_parse_context_window_enforce_bounds() {
        assert!(validate_setup_base_url(OnboardingProviderPreset::CustomOpenAi, None).is_err());
        assert!(
            validate_setup_base_url(OnboardingProviderPreset::CustomOpenAi, Some("   ")).is_err()
        );
        assert!(
            validate_setup_base_url(
                OnboardingProviderPreset::CustomOpenAi,
                Some("ftp://example.com/v1")
            )
            .is_err()
        );
        assert_eq!(
            validate_setup_base_url(
                OnboardingProviderPreset::CustomOpenAi,
                Some("https://api.example.com/v1")
            )
            .unwrap(),
            Some("https://api.example.com/v1".to_string())
        );
        assert_eq!(
            validate_setup_base_url(OnboardingProviderPreset::OpenAi, Some("  ")).unwrap(),
            None
        );
        assert!(
            validate_setup_base_url(OnboardingProviderPreset::OpenAi, Some("not-a-url")).is_err()
        );

        assert_eq!(parse_setup_context_window(None).unwrap(), None);
        assert_eq!(parse_setup_context_window(Some("  ")).unwrap(), None);
        assert_eq!(
            parse_setup_context_window(Some("64000")).unwrap(),
            Some(64_000)
        );
        assert!(parse_setup_context_window(Some("0")).is_err());
        assert!(parse_setup_context_window(Some("-1")).is_err());
        assert!(parse_setup_context_window(Some("abc")).is_err());
    }
}
