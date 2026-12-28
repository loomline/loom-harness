//! User-level onboarding state, provider credentials, and setup helpers.
//!
//! Keeps ephemeral onboarding/trust decisions in `~/.loom/state.json` separate
//! from user-authored `~/.loom/config.toml`, and stores optional API keys in
//! `~/.loom/credentials.toml` with `0600` permissions on Unix. Environment
//! variables always take precedence over stored credentials.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Path, PathBuf};

use loom_core::LoomError;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{Config, default_config_dir};

/// Current onboarding wizard schema version.
pub const ONBOARDING_VERSION: u32 = 1;

/// Default filename for user-level onboarding and project-trust state.
pub const STATE_FILE_NAME: &str = "state.json";

/// Default filename for user-level provider credentials (`0600` on Unix).
pub const CREDENTIALS_FILE_NAME: &str = "credentials.toml";

/// User-level onboarding and project-trust state stored in `~/.loom/state.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OnboardingState {
    #[serde(default)]
    pub onboarding_version: u32,
    #[serde(default)]
    pub trusted_projects: BTreeSet<String>,
    #[serde(default)]
    pub dismissed_projects: BTreeSet<String>,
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

    /// Normalize a workspace path for stable set membership.
    pub fn normalize_project_key(workspace: &Path) -> String {
        std::fs::canonicalize(workspace)
            .unwrap_or_else(|_| workspace.to_path_buf())
            .display()
            .to_string()
    }

    /// Whether `workspace` has been explicitly trusted by the user.
    pub fn is_project_trusted(&self, workspace: &Path) -> bool {
        self.trusted_projects
            .contains(&Self::normalize_project_key(workspace))
    }

    /// Whether the user previously dismissed trust prompts for `workspace`.
    pub fn is_project_dismissed(&self, workspace: &Path) -> bool {
        self.dismissed_projects
            .contains(&Self::normalize_project_key(workspace))
    }

    /// Record explicit user trust for `workspace`.
    pub fn trust_project(&mut self, workspace: &Path) {
        let key = Self::normalize_project_key(workspace);
        self.dismissed_projects.remove(&key);
        self.trusted_projects.insert(key);
    }

    /// Record that the user chose to keep `workspace` untrusted.
    pub fn dismiss_project(&mut self, workspace: &Path) {
        let key = Self::normalize_project_key(workspace);
        self.trusted_projects.remove(&key);
        self.dismissed_projects.insert(key);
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

/// Built-in provider presets offered during first-run setup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnboardingProviderPreset {
    Anthropic,
    OpenAi,
    CustomOpenAi,
    Ollama,
}

impl OnboardingProviderPreset {
    /// All presets in menu order.
    pub const ALL: [Self; 4] = [
        Self::Anthropic,
        Self::OpenAi,
        Self::CustomOpenAi,
        Self::Ollama,
    ];

    pub fn slug(self) -> &'static str {
        match self {
            Self::Anthropic => "anthropic",
            Self::OpenAi => "openai",
            Self::CustomOpenAi => "custom",
            Self::Ollama => "ollama",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Anthropic => "Anthropic (Claude)",
            Self::OpenAi => "OpenAI (GPT)",
            Self::CustomOpenAi => "Custom OpenAI-compatible endpoint (base URL)",
            Self::Ollama => "Local Ollama (http://localhost:11434/v1)",
        }
    }

    pub fn env_var(self) -> Option<&'static str> {
        match self {
            Self::Anthropic => Some("ANTHROPIC_API_KEY"),
            Self::OpenAi => Some("OPENAI_API_KEY"),
            Self::CustomOpenAi => Some("OPENAI_API_KEY"),
            Self::Ollama => None,
        }
    }

    pub fn default_model(self) -> &'static str {
        match self {
            Self::Anthropic => "claude-sonnet-4-5",
            Self::OpenAi => "gpt-4.1",
            Self::CustomOpenAi => "gpt-4.1",
            Self::Ollama => "llama3.2",
        }
    }

    pub fn default_base_url(self) -> Option<&'static str> {
        match self {
            Self::Anthropic => None,
            Self::OpenAi => None,
            Self::CustomOpenAi => None,
            Self::Ollama => Some("http://localhost:11434/v1"),
        }
    }

    pub fn requires_api_key(self) -> bool {
        matches!(self, Self::Anthropic | Self::OpenAi)
    }
}

/// Where a resolved provider credential came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CredentialSource {
    Env(&'static str),
    CredentialsFile,
    LocalEndpoint,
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

/// Resolve an API key for `provider`, always preferring environment variables.
pub fn resolve_provider_api_key(
    provider: &str,
    env: &dyn Fn(&str) -> Option<String>,
    creds: &CredentialsFile,
) -> Option<(String, CredentialSource)> {
    let env_key = match provider {
        "anthropic" => Some("ANTHROPIC_API_KEY"),
        "openai" => Some("OPENAI_API_KEY"),
        _ => None,
    };
    if let Some(key_name) = env_key
        && let Some(value) = env(key_name).map(|v| v.trim().to_string())
        && !value.is_empty()
    {
        return Some((value, CredentialSource::Env(key_name)));
    }
    if let Some(value) = creds.api_key(provider) {
        return Some((value.to_string(), CredentialSource::CredentialsFile));
    }
    None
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
        if is_local_provider(provider, config) {
            return ProviderReadiness::Ready {
                provider: provider.to_string(),
                source: CredentialSource::LocalEndpoint,
            };
        }
        if let Some((_, source)) = resolve_provider_api_key(provider, env, creds) {
            return ProviderReadiness::Ready {
                provider: provider.to_string(),
                source,
            };
        }
        if let Some(settings) = config.providers.get(provider)
            && let Some(env_name) = settings.api_key_env.as_deref()
            && let Some(val) = env(env_name)
            && !val.trim().is_empty()
        {
            return ProviderReadiness::Ready {
                provider: provider.to_string(),
                source: CredentialSource::CredentialsFile,
            };
        }
        return ProviderReadiness::Missing;
    }

    for candidate in ["anthropic", "openai"] {
        if let Some((_, source)) = resolve_provider_api_key(candidate, env, creds) {
            return ProviderReadiness::Ready {
                provider: candidate.to_string(),
                source,
            };
        }
    }
    ProviderReadiness::Missing
}

fn is_local_provider(provider: &str, config: &Config) -> bool {
    if provider.eq_ignore_ascii_case("ollama") {
        return true;
    }
    let base_url = config
        .base_url
        .as_deref()
        .or_else(|| config.providers.get(provider)?.base_url.as_deref());
    base_url.is_some_and(|url| {
        let lower = url.to_ascii_lowercase();
        lower.starts_with("http://localhost")
            || lower.starts_with("http://127.0.0.1")
            || lower.starts_with("http://[::1]")
    })
}

/// Update `provider`, `model`, optional `base_url`, and optional per-model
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

    table.insert(
        "provider".to_string(),
        toml::Value::String(preset.slug().to_string()),
    );
    table.insert(
        "model".to_string(),
        toml::Value::String(model.trim().to_string()),
    );
    match base_url.map(str::trim).filter(|url| !url.is_empty()) {
        Some(url) => {
            table.insert("base_url".to_string(), toml::Value::String(url.to_string()));
        }
        None => {
            table.remove("base_url");
        }
    }
    if let Some(ctx) = context_window.filter(|&value| value > 0) {
        let model_key = model.trim().to_string();
        let models_entry = table
            .entry("models".to_string())
            .or_insert_with(|| toml::Value::Table(toml::map::Map::new()));
        if let Some(models_table) = models_entry.as_table_mut() {
            let model_entry = models_table
                .entry(model_key)
                .or_insert_with(|| toml::Value::Table(toml::map::Map::new()));
            if let Some(model_table) = model_entry.as_table_mut() {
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
        assert_eq!(resolved.1, CredentialSource::Env("ANTHROPIC_API_KEY"));
    }

    #[test]
    fn state_persists_onboarding_trust_and_dismiss() {
        let dir = tempfile::tempdir().unwrap();
        let state_path = dir.path().join("state.json");
        let project_a = dir.path().join("repo-a");
        let project_b = dir.path().join("repo-b");
        std::fs::create_dir_all(&project_a).unwrap();
        std::fs::create_dir_all(&project_b).unwrap();

        let mut state = OnboardingState::default();
        assert!(!state.is_onboarding_complete());
        state.mark_onboarding_complete();
        state.trust_project(&project_a);
        state.dismiss_project(&project_b);
        state.save_to(&state_path).unwrap();

        let loaded = OnboardingState::load_from(&state_path).unwrap();
        assert!(loaded.is_onboarding_complete());
        assert!(loaded.is_project_trusted(&project_a));
        assert!(!loaded.is_project_dismissed(&project_a));
        assert!(loaded.is_project_dismissed(&project_b));
        assert!(!loaded.is_project_trusted(&project_b));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&state_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[test]
    fn apply_provider_selection_preserves_unrelated_config_keys() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        std::fs::write(&config_path, "max_turns = 12\n[ui]\ntheme = \"dark\"\n").unwrap();

        apply_provider_selection_to_config(
            &config_path,
            OnboardingProviderPreset::Ollama,
            "llama3.2",
            Some("http://localhost:11434/v1"),
            Some(64_000),
        )
        .unwrap();

        let parsed: toml::Value =
            toml::from_str(&std::fs::read_to_string(&config_path).unwrap()).unwrap();
        assert_eq!(parsed["provider"].as_str(), Some("ollama"));
        assert_eq!(parsed["model"].as_str(), Some("llama3.2"));
        assert_eq!(
            parsed["base_url"].as_str(),
            Some("http://localhost:11434/v1")
        );
        assert_eq!(
            parsed["models"]["llama3.2"]["context_window"].as_integer(),
            Some(64_000)
        );
        assert_eq!(parsed["max_turns"].as_integer(), Some(12));
        assert_eq!(parsed["ui"]["theme"].as_str(), Some("dark"));
    }

    #[test]
    fn readiness_detects_local_env_and_missing_states() {
        let creds = CredentialsFile::default();
        let empty_env = |_: &str| None;
        let cfg = Config::default();
        assert_eq!(
            detect_provider_readiness(&cfg, &empty_env, &creds),
            ProviderReadiness::Missing
        );

        let ollama_cfg = Config {
            provider: Some("ollama".to_string()),
            ..Config::default()
        };
        assert_eq!(
            detect_provider_readiness(&ollama_cfg, &empty_env, &creds),
            ProviderReadiness::Ready {
                provider: "ollama".to_string(),
                source: CredentialSource::LocalEndpoint
            }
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
                source: CredentialSource::Env("OPENAI_API_KEY")
            }
        );
    }
}
