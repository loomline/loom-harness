//! Generic runtime configuration.
//!
//! The config captures provider, model, budget, permission, retry, media,
//! compaction, and extension settings without any application TOML schema, UI
//! preferences, or default model/state-dir assumptions. Hosts layer users and
//! projects with [`RuntimeConfig::merged_with`], which keeps trust, permission
//! mode/rules, and provider network endpoints user-controlled.

use std::collections::BTreeMap;
use std::time::Duration;

use loom_core::{LoomError, ModelParams, PermissionDecision, PermissionMode, RetryConfig};
use loom_ext::abi::ExtensionRuntimeSettings;
use loom_policy::PermissionRule;
use loom_providers::{
    CacheRetention, Modality, ModelCapabilities, ModelInfo, ModelPricing, OpenAiChatCompat,
    PromptCachingMode, WireApi,
};
use loom_session::CompactionConfig;

pub mod loader;
pub use loader::{load_config_file, load_config_layers, load_layered_toml};

/// Fallback context window for models absent from the catalog and config.
pub const FALLBACK_CONTEXT_WINDOW: usize = 128_000;
/// Fallback output budget for models absent from the catalog and config.
pub const FALLBACK_MAX_OUTPUT_TOKENS: usize = 8_192;
/// Default cap on images retained in the model-visible context.
pub const DEFAULT_MAX_CONTEXT_IMAGES: usize = 5;
/// Default image byte limit accepted by tools.
pub const DEFAULT_READ_MAX_IMAGE_BYTES: usize = 5 * 1024 * 1024;
/// Default maximum image width/height before proportional resizing.
pub const DEFAULT_READ_MAX_IMAGE_DIMENSION: u32 = 2048;
/// Default maximum base64-encoded image payload size accepted by tools.
pub const DEFAULT_READ_MAX_IMAGE_BASE64_BYTES: usize = 5 * 1024 * 1024;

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
    /// Unified prompt-cache retention tier (`none`, `short`, `long`). Takes
    /// precedence over `prompt_cache` when both are set at the same layer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_retention: Option<CacheRetention>,
    #[serde(default)]
    pub models: BTreeMap<String, ModelOverride>,
    /// Named provider backends; each provider's models join the catalog under
    /// its provider name.
    #[serde(default)]
    pub providers: BTreeMap<String, ProviderSettings>,
    pub compaction: Option<CompactionSettings>,
    /// Project-level inputs (provider endpoints, permissions, extensions) are a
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

/// `[permissions]`: ordered permission rules and optional classifier settings
/// from a host-owned config layer.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize, PartialEq)]
pub struct PermissionsSettings {
    #[serde(default)]
    pub rules: Vec<PermissionRuleConfig>,
    /// Host opt-in toggle for the fail-closed read-only shell classifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub readonly_shell: Option<bool>,
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct PermissionRuleConfig {
    pub action: String,
    pub tool: String,
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workdir: Option<String>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_hysteresis_slack: Option<usize>,
    pub read_max_image_bytes: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_max_image_dimension: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_max_image_base64_bytes: Option<usize>,
}

impl MediaSettings {
    pub fn resolved_max_context_images(&self) -> usize {
        self.max_context_images
            .unwrap_or(DEFAULT_MAX_CONTEXT_IMAGES)
    }

    pub fn resolved_media_hysteresis_slack(&self) -> usize {
        self.media_hysteresis_slack
            .unwrap_or(loom_session::DEFAULT_MEDIA_HYSTERESIS_SLACK)
    }

    pub fn resolved_read_max_image_bytes(&self) -> usize {
        self.read_max_image_bytes
            .unwrap_or(DEFAULT_READ_MAX_IMAGE_BYTES)
    }

    pub fn resolved_read_max_image_dimension(&self) -> u32 {
        self.read_max_image_dimension
            .unwrap_or(DEFAULT_READ_MAX_IMAGE_DIMENSION)
    }

    pub fn resolved_read_max_image_base64_bytes(&self) -> usize {
        self.read_max_image_base64_bytes
            .or(self.read_max_image_bytes)
            .unwrap_or(DEFAULT_READ_MAX_IMAGE_BASE64_BYTES)
    }

    fn merged_with(&self, overlay: &MediaSettings) -> MediaSettings {
        MediaSettings {
            max_context_images: overlay.max_context_images.or(self.max_context_images),
            media_hysteresis_slack: overlay
                .media_hysteresis_slack
                .or(self.media_hysteresis_slack),
            read_max_image_bytes: overlay.read_max_image_bytes.or(self.read_max_image_bytes),
            read_max_image_dimension: overlay
                .read_max_image_dimension
                .or(self.read_max_image_dimension),
            read_max_image_base64_bytes: overlay
                .read_max_image_base64_bytes
                .or(self.read_max_image_base64_bytes),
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

/// Authentication configuration for `[providers.<name>.auth]`.
///
/// Never embeds raw secrets: API keys and OAuth client secrets are referenced
/// by store/env key name only.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ProviderAuthConfig {
    ApiKey {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        api_key_env: Option<String>,
    },
    Oauth {
        token_url: String,
        client_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        client_secret_env: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scopes: Option<Vec<String>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        key: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        account: Option<String>,
    },
}

/// HTTP/SSE timeout overrides in milliseconds for `[providers.<name>.timeouts]`.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ProviderTimeoutConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connect_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream_idle_ms: Option<u64>,
}

impl ProviderTimeoutConfig {
    fn merged_with(&self, overlay: &ProviderTimeoutConfig) -> ProviderTimeoutConfig {
        ProviderTimeoutConfig {
            connect_ms: overlay.connect_ms.or(self.connect_ms),
            request_ms: overlay.request_ms.or(self.request_ms),
            stream_idle_ms: overlay.stream_idle_ms.or(self.stream_idle_ms),
        }
    }

    /// Convert millisecond config values to [`loom_providers::TransportConfig`].
    pub fn to_transport_config(&self) -> loom_providers::TransportConfig {
        loom_providers::TransportConfig {
            connect_timeout: self.connect_ms.map(Duration::from_millis),
            request_timeout: self.request_ms.map(Duration::from_millis),
            stream_idle_timeout: self.stream_idle_ms.map(Duration::from_millis),
        }
    }
}

/// `[providers.<name>]`: a named provider backend and its model entries.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ProviderSettings {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub kind: String,
    /// Optional canonical wire protocol identifier (`anthropic-messages`,
    /// `openai-chat`, `openai-responses`, or extension-defined).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<String>,
    /// Structured authentication configuration (`api_key` or `oauth`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth: Option<ProviderAuthConfig>,
    /// Static HTTP headers forwarded into outbound provider requests.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    /// HTTP/SSE timeout overrides in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeouts: Option<ProviderTimeoutConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_cache: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_retention: Option<CacheRetention>,
    /// Legacy OpenAI Chat preset selector: `auto`, `openai`,
    /// `openai-compatible`, or `deepseek`. Superseded by [`Self::compat`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_flavor: Option<String>,
    /// Composable OpenAI Chat Completions compatibility switches.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compat: Option<OpenAiChatCompat>,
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
        let mut headers = self.headers.clone();
        for (name, value) in &overlay.headers {
            headers.insert(name.clone(), value.clone());
        }
        let timeouts = match (&self.timeouts, &overlay.timeouts) {
            (Some(base), Some(over)) => Some(base.merged_with(over)),
            (Some(base), None) => Some(base.clone()),
            (None, Some(over)) => Some(over.clone()),
            (None, None) => None,
        };
        ProviderSettings {
            kind: if overlay.kind.trim().is_empty() {
                self.kind.clone()
            } else {
                overlay.kind.clone()
            },
            api: overlay.api.clone().or_else(|| self.api.clone()),
            base_url: overlay.base_url.clone().or_else(|| self.base_url.clone()),
            api_key_env: overlay
                .api_key_env
                .clone()
                .or_else(|| self.api_key_env.clone()),
            auth: overlay.auth.clone().or_else(|| self.auth.clone()),
            headers,
            timeouts,
            prompt_cache: overlay.prompt_cache.or(self.prompt_cache),
            cache_retention: overlay.cache_retention.or(self.cache_retention),
            request_flavor: overlay
                .request_flavor
                .clone()
                .or_else(|| self.request_flavor.clone()),
            compat: overlay.compat.clone().or_else(|| self.compat.clone()),
            models,
        }
    }

    /// Effective wire protocol for this provider settings entry.
    pub fn effective_api(&self, provider_name: &str) -> WireApi {
        if let Some(api) = self.api.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            return WireApi::from_provider_kind(api);
        }
        if !self.kind.trim().is_empty() {
            return WireApi::from_provider_kind(&self.kind);
        }
        WireApi::from_provider_kind(provider_name)
    }

    /// Resolve explicitly configured [`OpenAiChatCompat`] switches without
    /// falling back to `base_url` inference. Unknown `request_flavor` names
    /// fail config validation even when `base_url` is absent.
    pub fn resolve_explicit_compat(
        &self,
        provider_name: &str,
        base_url: &str,
    ) -> Result<Option<OpenAiChatCompat>, LoomError> {
        let preset = match self.request_flavor.as_deref() {
            None => None,
            Some(raw) => Some(
                OpenAiChatCompat::from_preset(raw, base_url).map_err(|error| {
                    LoomError::config(format!("provider `{provider_name}`: {}", error.message))
                })?,
            ),
        };
        Ok(self.compat.clone().or(preset))
    }

    /// Resolve effective [`OpenAiChatCompat`] switches: explicit `compat` wins
    /// over `request_flavor` preset, which wins over `base_url` inference.
    /// Unknown `request_flavor` names fail config validation.
    pub fn resolve_compat(
        &self,
        provider_name: &str,
        base_url: &str,
    ) -> Result<OpenAiChatCompat, LoomError> {
        Ok(self
            .resolve_explicit_compat(provider_name, base_url)?
            .unwrap_or_else(|| OpenAiChatCompat::from_base_url(base_url)))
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
    pub prompt_caching_mode: Option<PromptCachingMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<bool>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reasoning_levels: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<String>,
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
            prompt_caching_mode: overlay.prompt_caching_mode.or(self.prompt_caching_mode),
            reasoning: overlay.reasoning.or(self.reasoning),
            reasoning_levels: if overlay.reasoning_levels.is_empty() {
                self.reasoning_levels.clone()
            } else {
                overlay.reasoning_levels.clone()
            },
            aliases: if overlay.aliases.is_empty() {
                self.aliases.clone()
            } else {
                overlay.aliases.clone()
            },
            supports_tool_call: overlay.supports_tool_call.or(self.supports_tool_call),
            pricing: overlay.pricing.clone().or_else(|| self.pricing.clone()),
        }
    }
}

fn deserialize_reserve_ratio<'de, D>(deserializer: D) -> Result<Option<f64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value: Option<f64> = serde::Deserialize::deserialize(deserializer)?;
    if let Some(ratio) = value
        && (!ratio.is_finite() || !(0.0..1.0).contains(&ratio))
    {
        return Err(serde::de::Error::custom(format!(
            "compaction.reserve_ratio must be finite and in [0.0, 1.0), got {ratio}"
        )));
    }
    Ok(value)
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct CompactionSettings {
    #[serde(default, deserialize_with = "deserialize_reserve_ratio")]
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

impl RuntimeConfig {
    /// `overlay` wins field by field; nested maps merge per field. Project
    /// overlays may redirect provider traffic or extend extensions only when
    /// the base layer trusted the project; trust, permission mode, and
    /// permission rules always come from the base layer.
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
            cache_retention: overlay.cache_retention.or(self.cache_retention),
            models,
            providers,
            compaction,
            trust_project: self.trust_project,
            output_budget_chars: overlay.output_budget_chars.or(self.output_budget_chars),
            max_turns: overlay.max_turns.or(self.max_turns),
            permission_mode: self.permission_mode.clone(),
            permissions: self.permissions.clone(),
            disabled_tools: if merge_project {
                merge_names(&self.disabled_tools, &overlay.disabled_tools)
            } else {
                self.disabled_tools.clone()
            },
            disabled_middlewares: if merge_project {
                merge_names(&self.disabled_middlewares, &overlay.disabled_middlewares)
            } else {
                self.disabled_middlewares.clone()
            },
            retry: self.retry.merged_with(&overlay.retry),
            tools: self.tools.merged_with(&overlay.tools),
            media: self.media.merged_with(&overlay.media),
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
        self.resolved_permission_mode_with_custom(default_mode, &[])
    }

    /// Like [`Self::resolved_permission_mode`], additionally accepting
    /// host-registered custom mode names.
    pub fn resolved_permission_mode_with_custom(
        &self,
        default_mode: &str,
        custom_modes: &[String],
    ) -> Result<PermissionMode, LoomError> {
        match &self.permission_mode {
            None => Ok(PermissionMode::new(default_mode)),
            Some(value) => {
                let trimmed = value.trim();
                if PermissionMode::BUILTIN_MODES.contains(&trimmed)
                    || custom_modes.iter().any(|mode| mode.trim() == trimmed)
                {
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
            if let Some(workdir) = &entry.workdir {
                rule = rule.with_workdir(workdir.clone());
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

    /// Effective output token reserve passed into [`loom_compaction::ContextBudget`]:
    /// explicit `params.max_tokens` when set (and positive), otherwise the
    /// resolved catalog model's `effective.max_output_tokens` when it leaves a
    /// positive input budget after `DEFAULT_SAFETY_MARGIN_TOKENS`.
    pub fn effective_max_output_tokens(&self, info: &ModelInfo) -> Option<usize> {
        if let Some(max_tokens) = self
            .params
            .max_tokens
            .map(|v| v as usize)
            .filter(|&v| v > 0)
        {
            return Some(max_tokens);
        }
        let catalog_max = info.effective.max_output_tokens;
        if catalog_max == 0 {
            return None;
        }
        // Catalog entries with `max_output_tokens == context_window` (or tiny
        // windows smaller than `max_output_tokens + safety_margin`) fall back
        // to `reserve_ratio` rather than producing an unusable `input_limit = 0`.
        let reserved = catalog_max.saturating_add(loom_compaction::DEFAULT_SAFETY_MARGIN_TOKENS);
        (info.effective.context_window > reserved).then_some(catalog_max)
    }

    /// Compaction configuration derived from the resolved model's effective
    /// context window, output limit, and the host's compaction overrides.
    pub fn compaction_config(&self, info: &ModelInfo) -> CompactionConfig {
        CompactionConfig {
            context_window: info.effective.context_window,
            reserve_ratio: self
                .compaction
                .as_ref()
                .and_then(|settings| settings.reserve_ratio)
                .unwrap_or(loom_compaction::DEFAULT_RESERVE_RATIO),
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
            max_output_tokens: self.effective_max_output_tokens(info),
            safety_margin_tokens: loom_compaction::DEFAULT_SAFETY_MARGIN_TOKENS,
        }
    }

    /// Derive and validate a [`loom_compaction::ContextBudget`] from this
    /// config and `info`. Fails closed when `reserve_ratio` is invalid
    /// (non-finite, `< 0.0`, or `>= 1.0`) or when `output_reserve >=
    /// context_window` leaves `input_limit == 0`.
    pub fn validated_context_budget(
        &self,
        info: &ModelInfo,
    ) -> Result<loom_compaction::ContextBudget, LoomError> {
        let compaction = self.compaction_config(info);
        let budget = compaction.context_budget();
        budget.validate()?;
        Ok(budget)
    }

    /// Raw per-extension config tables passed to the extension host and
    /// runtime, preserving each extension's `enabled` control key. Only the
    /// top-level `[extensions] enabled` host switch is excluded.
    pub fn extension_configs(&self) -> BTreeMap<String, serde_json::Value> {
        self.extensions
            .iter()
            .filter(|(name, _)| name.as_str() != "enabled")
            .map(|(name, value)| (name.clone(), value.clone()))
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
