//! Wire-agnostic provider configuration and construction specs.

use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use loom_core::LoomError;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::auth::{AuthProvider, ProviderAuth};
use crate::catalog::{ModelCapabilities, ModelCatalog, WireApi};
use crate::hooks::{ProviderResponseObserver, RequestHeaderHook};
use crate::openai::chat::OpenAiChatCompat;

/// Option key controlling Anthropic-style ephemeral prompt caching breakpoints.
pub const OPTION_PROMPT_CACHE: &str = "prompt_cache";
/// Option key controlling provider-agnostic [`CacheRetention`] (`none`, `short`, `long`).
pub const OPTION_CACHE_RETENTION: &str = "cache_retention";
/// Option key carrying serialized [`OpenAiChatCompat`] gateway compatibility switches.
pub const OPTION_COMPAT: &str = "compat";

/// Provider-agnostic prompt-cache retention tier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CacheRetention {
    /// Disable prompt caching breakpoints and cache-retention hints.
    None,
    /// Short-lived cache (Anthropic default 5m ephemeral, OpenAI default retention).
    #[default]
    Short,
    /// Extended cache (Anthropic 1h ephemeral + extended-cache-ttl beta header;
    /// OpenAI `prompt_cache_retention: "24h"` when endpoint compat allows it).
    Long,
}

/// Wire-agnostic configuration for a single provider endpoint.
///
/// Protocol-specific settings live in `options` so this struct carries no
/// vendor `kind` or wire-specific top-level fields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderConfig {
    pub provider: String,
    pub api: WireApi,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub options: BTreeMap<String, Value>,
}

impl ProviderConfig {
    /// Create a provider configuration, canonicalizing `api` so built-in wire
    /// identifiers match their enum variants.
    pub fn new(provider: impl Into<String>, api: WireApi) -> Self {
        Self {
            provider: provider.into(),
            api: WireApi::parse(api.as_str()),
            base_url: None,
            options: BTreeMap::new(),
        }
    }

    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = Some(base_url.into());
        self
    }

    pub fn with_option(mut self, key: impl Into<String>, value: Value) -> Self {
        self.options.insert(key.into(), value);
        self
    }

    pub fn option(&self, key: &str) -> Option<&Value> {
        self.options.get(key)
    }

    pub fn with_prompt_cache(self, enabled: bool) -> Self {
        self.with_option(OPTION_PROMPT_CACHE, Value::Bool(enabled))
    }

    pub fn prompt_cache(&self) -> Result<Option<bool>, LoomError> {
        let Some(value) = self.option(OPTION_PROMPT_CACHE) else {
            return Ok(None);
        };
        value.as_bool().map(Some).ok_or_else(|| {
            LoomError::config(format!(
                "provider `{}` option `{OPTION_PROMPT_CACHE}` must be a boolean",
                self.provider
            ))
        })
    }

    pub fn with_cache_retention(self, retention: CacheRetention) -> Self {
        let value = serde_json::to_value(retention).expect("CacheRetention serializes to JSON");
        self.with_option(OPTION_CACHE_RETENTION, value)
    }

    pub fn cache_retention(&self) -> Result<Option<CacheRetention>, LoomError> {
        let Some(value) = self.option(OPTION_CACHE_RETENTION) else {
            return Ok(None);
        };
        serde_json::from_value(value.clone())
            .map(Some)
            .map_err(|error| {
                LoomError::config(format!(
                    "provider `{}` option `{OPTION_CACHE_RETENTION}` is invalid: {error}",
                    self.provider
                ))
            })
    }

    /// Resolve effective [`CacheRetention`]: explicit `cache_retention` wins
    /// over legacy boolean `prompt_cache` (`true` -> `Short`, `false` -> `None`).
    pub fn resolved_cache_retention(&self) -> Result<Option<CacheRetention>, LoomError> {
        let explicit = self.cache_retention()?;
        let legacy = self.prompt_cache()?;
        Ok(explicit.or_else(|| {
            legacy.map(|enabled| {
                if enabled {
                    CacheRetention::Short
                } else {
                    CacheRetention::None
                }
            })
        }))
    }

    pub fn with_openai_chat_compat(self, compat: &OpenAiChatCompat) -> Self {
        let value = serde_json::to_value(compat).expect("OpenAiChatCompat serializes to JSON");
        self.with_option(OPTION_COMPAT, value)
    }

    pub fn openai_chat_compat(&self) -> Result<Option<OpenAiChatCompat>, LoomError> {
        let Some(value) = self.option(OPTION_COMPAT) else {
            return Ok(None);
        };
        serde_json::from_value(value.clone())
            .map(Some)
            .map_err(|error| {
                LoomError::config(format!(
                    "provider `{}` option `{OPTION_COMPAT}` is invalid: {error}",
                    self.provider
                ))
            })
    }
}

/// Authentication strategy supplied when constructing a provider instance.
#[derive(Clone)]
pub enum ProviderAuthSpec {
    Standard(ProviderAuth),
    Custom(Arc<dyn AuthProvider>),
}

impl ProviderAuthSpec {
    pub fn api_key(api_key: impl Into<String>) -> Self {
        Self::Standard(ProviderAuth::api_key(api_key))
    }

    pub fn standard(auth: ProviderAuth) -> Self {
        Self::Standard(auth)
    }

    pub fn custom(provider: Arc<dyn AuthProvider>) -> Self {
        Self::Custom(provider)
    }
}

/// Default idle connection timeout applied to shared and built HTTP clients.
pub const DEFAULT_POOL_IDLE_TIMEOUT: Duration = Duration::from_secs(90);
/// Default maximum idle connections retained per host in the pool.
pub const DEFAULT_POOL_MAX_IDLE_PER_HOST: usize = 8;
/// Default TCP keep-alive interval applied to pooled sockets.
pub const DEFAULT_TCP_KEEPALIVE: Duration = Duration::from_secs(60);

fn tuned_client_builder() -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .tcp_nodelay(true)
        .tcp_keepalive(Some(DEFAULT_TCP_KEEPALIVE))
        .pool_idle_timeout(Some(DEFAULT_POOL_IDLE_TIMEOUT))
        .pool_max_idle_per_host(DEFAULT_POOL_MAX_IDLE_PER_HOST)
}

/// Process-default shared HTTP client configured with connection-pool tuning
/// defaults (`tcp_nodelay`, TCP keep-alive, idle pool timeout, and bounded
/// idle connections per host).
///
/// Cloning [`reqwest::Client`] is cheap because it wraps an `Arc` to the
/// underlying connection pool, so providers, auth refreshes, catalog lookups,
/// and model discovery share warm TCP/TLS connections unless overridden.
pub fn default_shared_http_client() -> reqwest::Client {
    static SHARED_CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    SHARED_CLIENT
        .get_or_init(|| {
            tuned_client_builder()
                .build()
                .expect("failed to build default shared HTTP client")
        })
        .clone()
}

/// HTTP and SSE timeout settings forwarded into provider transport construction.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TransportConfig {
    pub connect_timeout: Option<Duration>,
    pub request_timeout: Option<Duration>,
    pub stream_idle_timeout: Option<Duration>,
}

impl TransportConfig {
    /// Returns `true` when no client-level timeout overrides are set and
    /// [`Self::build_client`] can reuse [`default_shared_http_client`].
    pub fn uses_default_client(&self) -> bool {
        self.connect_timeout.is_none() && self.request_timeout.is_none()
    }

    /// Build a [`reqwest::Client`] reflecting `connect_timeout` and
    /// `request_timeout`, reusing [`default_shared_http_client`] when neither
    /// client-level timeout override is set.
    pub fn build_client(&self) -> Result<reqwest::Client, LoomError> {
        if self.uses_default_client() {
            return Ok(default_shared_http_client());
        }
        let mut builder = tuned_client_builder();
        if let Some(connect) = self.connect_timeout {
            builder = builder.connect_timeout(connect);
        }
        if let Some(request) = self.request_timeout {
            builder = builder.timeout(request);
        }
        builder
            .build()
            .map_err(|error| LoomError::config(format!("failed to build HTTP client: {error}")))
    }
}

/// Complete specification passed to [`crate::factory::WireAdapter::build`].
#[derive(Clone)]
pub struct ProviderSpec {
    pub config: ProviderConfig,
    pub auth: Option<ProviderAuthSpec>,
    pub headers: Vec<(String, String)>,
    pub client: Option<reqwest::Client>,
    pub capabilities: Option<ModelCapabilities>,
    pub catalog: Option<ModelCatalog>,
    pub stream_idle_timeout: Option<Duration>,
    pub transport: TransportConfig,
    pub header_hooks: Vec<Arc<dyn RequestHeaderHook>>,
    pub response_observers: Vec<Arc<dyn ProviderResponseObserver>>,
}

impl ProviderSpec {
    pub fn new(config: ProviderConfig) -> Self {
        Self {
            config,
            auth: None,
            headers: Vec::new(),
            client: None,
            capabilities: None,
            catalog: None,
            stream_idle_timeout: None,
            transport: TransportConfig::default(),
            header_hooks: Vec::new(),
            response_observers: Vec::new(),
        }
    }

    pub fn with_auth(mut self, auth: ProviderAuthSpec) -> Self {
        self.auth = Some(auth);
        self
    }

    pub fn with_api_key(self, api_key: impl Into<String>) -> Self {
        self.with_auth(ProviderAuthSpec::api_key(api_key))
    }

    pub fn with_auth_provider(self, provider: Arc<dyn AuthProvider>) -> Self {
        self.with_auth(ProviderAuthSpec::custom(provider))
    }

    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }

    pub fn with_headers(mut self, headers: impl IntoIterator<Item = (String, String)>) -> Self {
        self.headers.extend(headers);
        self
    }

    pub fn with_client(mut self, client: reqwest::Client) -> Self {
        self.client = Some(client);
        self
    }

    /// Resolve the HTTP client for this spec: an explicitly injected
    /// [`Self::client`] always takes precedence; otherwise delegates to
    /// [`TransportConfig::build_client`].
    pub fn resolve_client(&self) -> Result<reqwest::Client, LoomError> {
        match self.client.clone() {
            Some(client) => Ok(client),
            None => self.transport.build_client(),
        }
    }

    pub fn with_capabilities(mut self, capabilities: ModelCapabilities) -> Self {
        self.capabilities = Some(capabilities);
        self
    }

    pub fn with_catalog(mut self, catalog: ModelCatalog) -> Self {
        self.catalog = Some(catalog);
        self
    }

    pub fn with_stream_idle_timeout(mut self, timeout: Duration) -> Self {
        self.stream_idle_timeout = Some(timeout);
        self.transport.stream_idle_timeout = Some(timeout);
        self
    }

    pub fn with_transport_config(mut self, transport: TransportConfig) -> Self {
        if let Some(idle) = transport.stream_idle_timeout {
            self.stream_idle_timeout = Some(idle);
        }
        self.transport = transport;
        self
    }

    pub fn with_header_hook(mut self, hook: Arc<dyn RequestHeaderHook>) -> Self {
        self.header_hooks.push(hook);
        self
    }

    pub fn with_header_hooks(
        mut self,
        hooks: impl IntoIterator<Item = Arc<dyn RequestHeaderHook>>,
    ) -> Self {
        self.header_hooks.extend(hooks);
        self
    }

    pub fn with_response_observer(mut self, observer: Arc<dyn ProviderResponseObserver>) -> Self {
        self.response_observers.push(observer);
        self
    }

    pub fn with_response_observers(
        mut self,
        observers: impl IntoIterator<Item = Arc<dyn ProviderResponseObserver>>,
    ) -> Self {
        self.response_observers.extend(observers);
        self
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{
        DEFAULT_POOL_IDLE_TIMEOUT, DEFAULT_POOL_MAX_IDLE_PER_HOST, DEFAULT_TCP_KEEPALIVE,
        ProviderConfig, ProviderSpec, TransportConfig, default_shared_http_client,
    };
    use crate::catalog::WireApi;

    #[test]
    fn transport_config_reuses_default_client_unless_client_timeout_is_set() {
        assert!(TransportConfig::default().uses_default_client());
        assert!(
            TransportConfig {
                connect_timeout: None,
                request_timeout: None,
                stream_idle_timeout: Some(Duration::from_secs(5)),
            }
            .uses_default_client()
        );
        assert!(
            !TransportConfig {
                connect_timeout: Some(Duration::from_secs(2)),
                request_timeout: None,
                stream_idle_timeout: None,
            }
            .uses_default_client()
        );
        assert!(
            !TransportConfig {
                connect_timeout: None,
                request_timeout: Some(Duration::from_secs(10)),
                stream_idle_timeout: None,
            }
            .uses_default_client()
        );
    }

    #[test]
    fn pool_tuning_constants_are_positive() {
        const {
            assert!(!DEFAULT_POOL_IDLE_TIMEOUT.is_zero());
            assert!(DEFAULT_POOL_MAX_IDLE_PER_HOST >= 1);
            assert!(!DEFAULT_TCP_KEEPALIVE.is_zero());
        }
    }

    #[test]
    fn build_and_resolve_client_succeed_for_default_custom_and_injected_specs() {
        let _shared = default_shared_http_client();
        let _default = TransportConfig::default()
            .build_client()
            .expect("default client builds");
        let _custom = TransportConfig {
            connect_timeout: Some(Duration::from_secs(2)),
            request_timeout: Some(Duration::from_secs(5)),
            stream_idle_timeout: Some(Duration::from_secs(3)),
        }
        .build_client()
        .expect("custom tuned client builds");

        let spec = ProviderSpec::new(ProviderConfig::new("ep", WireApi::OpenAiChat))
            .with_client(reqwest::Client::new());
        let _resolved = spec
            .resolve_client()
            .expect("injected client resolves cleanly");
    }
}
