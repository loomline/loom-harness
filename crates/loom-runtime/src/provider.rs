//! Provider construction from resolved config via [`ProviderFactory`].
//!
//! API keys come from an explicit [`ApiKeyStore`] or env lookup closure and
//! base-url overrides come from an injected env lookup under a host-chosen key
//! (usually [`EnvKeys::base_url`](crate::EnvKeys::base_url)). No process
//! environment is read unless a caller opts in with
//! [`ProviderBuildRequest::from_env`].

use std::sync::Arc;

use loom_core::{
    ErrorKind, ErrorPhase, LoomError, ModelEvent, ModelProvider, ModelRequest, ModelStream,
    ProviderHeaderContext,
};
use loom_providers::{
    ApiKeyStore, AuthProvider, CacheRetention, CredentialStore, EnvApiKeyStore, OAuthConfig,
    OpenAiChatCompat, ProviderAuth, ProviderAuthSpec, ProviderConfig, ProviderFactory,
    ProviderRequestContext, ProviderResponseObserver, ProviderSpec, RequestHeaderHook, WireApi,
};

use crate::catalog::ResolvedModel;
use crate::config::{ProviderAuthConfig, RuntimeConfig};

static ENV_KEYS: EnvApiKeyStore = EnvApiKeyStore;

/// Provider name reported by [`UnconfiguredProvider`].
pub const UNCONFIGURED_PROVIDER_NAME: &str = "unconfigured";

/// Default error message emitted by [`UnconfiguredProvider`] when no model
/// provider credentials are configured.
pub const DEFAULT_UNCONFIGURED_MESSAGE: &str = "no model provider is configured; configure a provider or set an API key before sending messages";

/// Placeholder [`ModelProvider`] used when a host opts into starting sessions
/// without configured credentials.
///
/// Every streaming call emits a single non-retryable [`ErrorKind::Auth`] error
/// instead of failing session construction.
#[derive(Debug, Clone)]
pub struct UnconfiguredProvider {
    message: String,
}

impl UnconfiguredProvider {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }

    pub fn message(&self) -> &str {
        &self.message
    }
}

impl Default for UnconfiguredProvider {
    fn default() -> Self {
        Self::new(DEFAULT_UNCONFIGURED_MESSAGE)
    }
}

impl ModelProvider for UnconfiguredProvider {
    fn name(&self) -> &str {
        UNCONFIGURED_PROVIDER_NAME
    }

    fn stream(&self, _request: ModelRequest) -> ModelStream {
        let error = LoomError::new(ErrorKind::Auth, self.message.clone())
            .with_retryable(false)
            .with_phase(ErrorPhase::Setup);
        Box::pin(futures::stream::iter(vec![ModelEvent::Error(error)]))
    }
}

/// Returns `true` when `error` represents missing provider credentials or an
/// authentication configuration failure eligible for [`UnconfiguredProvider`]
/// fallback.
pub fn is_missing_credentials_error(error: &LoomError) -> bool {
    error.kind == ErrorKind::Auth
        || (error.kind == ErrorKind::Config && error.message.contains("is not set or is empty"))
}

/// Constructed provider paired with its optional [`AuthProvider`] handle so
/// runtime sessions can wire `CredentialRefreshMiddleware` on the same refresh
/// state.
pub type ProviderWithAuth = (Arc<dyn ModelProvider>, Option<Arc<dyn AuthProvider>>);

/// Like [`build_provider`], but falls back to [`UnconfiguredProvider`] when
/// `allow_unconfigured` is `true` and construction fails due to missing
/// credentials. Returns the constructed [`AuthProvider`] alongside the
/// provider so runtime sessions can attach `CredentialRefreshMiddleware`.
pub(crate) fn build_or_unconfigured_provider_with_auth(
    config: &RuntimeConfig,
    resolved: &ResolvedModel,
    request: ProviderBuildRequest<'_>,
    allow_unconfigured: bool,
    custom_message: Option<&str>,
) -> Result<ProviderWithAuth, LoomError> {
    match build_provider_with_auth(config, resolved, request) {
        Ok(pair) => Ok(pair),
        Err(error) if allow_unconfigured && is_missing_credentials_error(&error) => {
            let message = custom_message.map(str::to_string).unwrap_or_else(|| {
                format!(
                    "{}; configure a provider or set an API key before sending messages",
                    error.message
                )
            });
            Ok((Arc::new(UnconfiguredProvider::new(message)), None))
        }
        Err(error) => Err(error),
    }
}

/// Applies a shared core hook registry as provider request headers. The
/// registry is refreshed in place when session hooks are rebuilt, so reloads
/// take effect on the next request.
pub struct RequestHeaderBridge {
    registry: Arc<std::sync::Mutex<loom_core::HookRegistry>>,
}

impl RequestHeaderBridge {
    pub fn new(registry: Arc<std::sync::Mutex<loom_core::HookRegistry>>) -> Self {
        Self { registry }
    }
}

impl RequestHeaderHook for RequestHeaderBridge {
    fn headers(
        &self,
        context: &ProviderRequestContext,
    ) -> Result<Vec<(String, String)>, LoomError> {
        let registry = self
            .registry
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        let hook_ctx = loom_core::ReadonlyContext::default();
        futures::executor::block_on(registry.provider_headers(
            &hook_ctx,
            &ProviderHeaderContext {
                provider: context.provider.clone(),
                model: context.model.clone(),
            },
        ))
        .map_err(|error| {
            // Header hooks run during request setup; extension failures
            // must never be retried or treated as upstream errors.
            error
                .with_retryable(false)
                .with_phase(loom_core::ErrorPhase::Setup)
        })
    }
}

enum KeySource<'a> {
    Store(&'a dyn ApiKeyStore),
    EnvFn(&'a (dyn Fn(&str) -> Option<String> + Sync)),
}

impl KeySource<'_> {
    fn get(&self, key: &str) -> Option<String> {
        match self {
            Self::Store(store) => store.get(key),
            Self::EnvFn(env) => env(key),
        }
    }
}

type EnvLookup<'a> = &'a dyn Fn(&str) -> Option<String>;

/// Injected dependencies and overrides for [`build_provider`].
pub struct ProviderBuildRequest<'a> {
    keys: KeySource<'a>,
    env: Option<EnvLookup<'a>>,
    header_hook: Option<Arc<dyn RequestHeaderHook>>,
    /// Host-chosen env key whose non-empty value overrides a provider
    /// `base_url`.
    base_url_env_key: Option<&'a str>,
    /// Explicit OpenAI Chat compatibility override; wins over configured
    /// `compat` / `request_flavor`.
    compat: Option<OpenAiChatCompat>,
    /// Optional provider factory overriding [`ProviderFactory::builtin`].
    factory: Option<Arc<ProviderFactory>>,
    /// Optional OAuth token store used when `[providers.<name>.auth]` selects OAuth.
    oauth_store: Option<Arc<dyn CredentialStore>>,
    /// Optional fail-open HTTP response observers attached to built providers.
    response_observers: Vec<Arc<dyn ProviderResponseObserver>>,
}

impl<'a> ProviderBuildRequest<'a> {
    /// Build a request reading API keys and `base_url_env_key` from the
    /// process environment via [`EnvApiKeyStore`].
    pub fn from_env() -> ProviderBuildRequest<'static> {
        ProviderBuildRequest {
            keys: KeySource::Store(&ENV_KEYS),
            env: None,
            header_hook: None,
            base_url_env_key: None,
            compat: None,
            factory: None,
            oauth_store: None,
            response_observers: Vec::new(),
        }
    }

    /// Build a request reading API keys and `base_url_env_key` solely from
    /// `keys`, preserving strict process-env isolation for in-memory stores.
    pub fn from_keys(keys: &'a dyn ApiKeyStore) -> Self {
        Self {
            keys: KeySource::Store(keys),
            env: None,
            header_hook: None,
            base_url_env_key: None,
            compat: None,
            factory: None,
            oauth_store: None,
            response_observers: Vec::new(),
        }
    }

    /// Build a request reading API keys and `base_url_env_key` solely from
    /// `env`.
    pub fn from_env_fn(env: &'a (dyn Fn(&str) -> Option<String> + Sync)) -> Self {
        Self {
            keys: KeySource::EnvFn(env),
            env: None,
            header_hook: None,
            base_url_env_key: None,
            compat: None,
            factory: None,
            oauth_store: None,
            response_observers: Vec::new(),
        }
    }

    /// Build a request reading API keys from `keys` and `base_url_env_key`
    /// overrides from `env`.
    pub fn new(keys: &'a dyn ApiKeyStore, env: &'a dyn Fn(&str) -> Option<String>) -> Self {
        Self {
            keys: KeySource::Store(keys),
            env: Some(env),
            header_hook: None,
            base_url_env_key: None,
            compat: None,
            factory: None,
            oauth_store: None,
            response_observers: Vec::new(),
        }
    }

    pub fn with_header_hook(mut self, hook: Option<Arc<dyn RequestHeaderHook>>) -> Self {
        self.header_hook = hook;
        self
    }

    pub fn with_base_url_env_key(mut self, key: &'a str) -> Self {
        self.base_url_env_key = Some(key);
        self
    }

    pub fn with_base_url_env_key_opt(mut self, key: Option<&'a str>) -> Self {
        self.base_url_env_key = key;
        self
    }

    pub fn with_compat(mut self, compat: OpenAiChatCompat) -> Self {
        self.compat = Some(compat);
        self
    }

    pub fn with_compat_opt(mut self, compat: Option<OpenAiChatCompat>) -> Self {
        self.compat = compat;
        self
    }

    pub fn with_factory(mut self, factory: Arc<ProviderFactory>) -> Self {
        self.factory = Some(factory);
        self
    }

    pub fn with_factory_opt(mut self, factory: Option<Arc<ProviderFactory>>) -> Self {
        self.factory = factory;
        self
    }

    pub fn with_oauth_store(mut self, store: Arc<dyn CredentialStore>) -> Self {
        self.oauth_store = Some(store);
        self
    }

    pub fn with_oauth_store_opt(mut self, store: Option<Arc<dyn CredentialStore>>) -> Self {
        self.oauth_store = store;
        self
    }

    pub fn oauth_store(&self) -> Option<&Arc<dyn CredentialStore>> {
        self.oauth_store.as_ref()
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

    pub fn response_observers(&self) -> &[Arc<dyn ProviderResponseObserver>] {
        &self.response_observers
    }

    pub fn base_url_env_key(&self) -> Option<&'a str> {
        self.base_url_env_key
    }

    /// Look up `key` via the request's injected environment closure (or key
    /// store when no separate env closure was provided).
    pub fn env_value(&self, key: &str) -> Option<String> {
        let value = match self.env {
            Some(env) => env(key),
            None => self.keys.get(key),
        };
        trimmed_non_empty(value.as_deref())
    }

    pub fn header_hook(&self) -> Option<&Arc<dyn RequestHeaderHook>> {
        self.header_hook.as_ref()
    }

    pub fn compat(&self) -> Option<&OpenAiChatCompat> {
        self.compat.as_ref()
    }

    pub fn factory(&self) -> Option<&Arc<ProviderFactory>> {
        self.factory.as_ref()
    }
}

fn trimmed_non_empty(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn key_value(keys: &KeySource<'_>, key: &str) -> Result<String, LoomError> {
    keys.get(key)
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| LoomError::config(format!("{key} is not set or is empty")))
}

fn base_url_override(request: &ProviderBuildRequest<'_>) -> Option<String> {
    let key = request.base_url_env_key?.trim();
    if key.is_empty() {
        return None;
    }
    let value = match request.env {
        Some(env) => env(key),
        None => request.keys.get(key),
    };
    trimmed_non_empty(value.as_deref())
}

/// Resolve effective [`CacheRetention`] for `resolved` under `config`:
/// provider-specific override > global config > model catalog capability
/// default. At each layer, explicit `cache_retention` takes precedence over
/// legacy boolean `prompt_cache` (`false` -> `None`, `true` -> `Short`).
pub fn effective_cache_retention(
    config: &RuntimeConfig,
    resolved: &ResolvedModel,
) -> CacheRetention {
    let from_bool = |enabled: bool| {
        if enabled {
            CacheRetention::Short
        } else {
            CacheRetention::None
        }
    };
    if let Some(settings) = config.providers.get(&resolved.provider)
        && let Some(retention) = settings
            .cache_retention
            .or_else(|| settings.prompt_cache.map(from_bool))
    {
        return retention;
    }
    if let Some(retention) = config
        .cache_retention
        .or_else(|| config.prompt_cache.map(from_bool))
    {
        return retention;
    }
    from_bool(resolved.info.effective_capabilities().prompt_caching)
}

/// Resolve whether prompt caching is enabled for `resolved` under `config`:
/// provider-specific override > global `config.prompt_cache` > model catalog
/// capability default.
pub fn effective_prompt_cache(config: &RuntimeConfig, resolved: &ResolvedModel) -> bool {
    effective_cache_retention(config, resolved) != CacheRetention::None
}

/// Build a provider through [`ProviderFactory`] using config-defined provider
/// settings (base URL, API key / OAuth auth, static headers, timeouts, prompt
/// caching, compat) when one matches the resolved provider. Without a matching
/// provider entry, the resolved model's wire API or provider name selects the
/// registered adapter.
pub fn build_provider(
    config: &RuntimeConfig,
    resolved: &ResolvedModel,
    request: ProviderBuildRequest<'_>,
) -> Result<Arc<dyn ModelProvider>, LoomError> {
    build_provider_with_auth(config, resolved, request).map(|(provider, _)| provider)
}

/// Like [`build_provider`], additionally returning the resolved
/// [`AuthProvider`] handle so runtime sessions can wire
/// `CredentialRefreshMiddleware` on the same credential/refresh state.
pub fn build_provider_with_auth(
    config: &RuntimeConfig,
    resolved: &ResolvedModel,
    request: ProviderBuildRequest<'_>,
) -> Result<ProviderWithAuth, LoomError> {
    let factory = request
        .factory
        .clone()
        .unwrap_or_else(|| Arc::new(ProviderFactory::builtin()));
    let env_base_url = base_url_override(&request);
    let header_hook = request.header_hook.clone();
    let effective_cache_retention = effective_cache_retention(config, resolved);
    let model_caps = resolved.info.effective_capabilities().clone();
    let mut static_headers: Vec<(String, String)> = Vec::new();
    let mut transport_cfg = loom_providers::TransportConfig::default();
    let mut refresh_auth: Option<Arc<dyn AuthProvider>> = None;

    let (api, base_url, auth, compat_override) = if let Some(settings) =
        config.providers.get(&resolved.provider)
    {
        let base_url = env_base_url
            .or_else(|| trimmed_non_empty(settings.base_url.as_deref()))
            .or_else(|| trimmed_non_empty(resolved.base_url.as_deref()));
        let api_raw = settings
            .api
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let kind = settings.kind.trim();
        let target = api_raw.unwrap_or(kind);
        let api = settings.effective_api(&resolved.provider);
        if (kind == "openai-compatible" || target == "openai-compatible") && base_url.is_none() {
            return Err(LoomError::config(format!(
                "provider `{}` with kind `openai-compatible` requires `base_url`",
                resolved.provider
            )));
        }
        let adapter = factory.adapter(&api).ok_or_else(|| {
            let display = if target.is_empty() {
                api.as_str()
            } else {
                target
            };
            LoomError::config(format!(
                "unknown provider kind `{display}` for provider `{}`",
                resolved.provider
            ))
        })?;
        // Validate request_flavor against the effective or adapter-default
        // base URL while leaving compat None when nothing explicitly sets
        // it, so OpenAiChatProvider infers lazily from its default URL.
        let flavor_base = base_url
            .as_deref()
            .or_else(|| adapter.default_base_url())
            .unwrap_or("");
        let explicit_compat = settings.resolve_explicit_compat(&resolved.provider, flavor_base)?;
        let compat_override = request.compat.or(explicit_compat);
        static_headers = settings
            .headers
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        if let Some(timeouts) = &settings.timeouts {
            transport_cfg = timeouts.to_transport_config();
        }
        let auth = match &settings.auth {
            Some(ProviderAuthConfig::Oauth {
                token_url,
                client_id,
                client_secret_env,
                scopes,
                key,
                account,
            }) => {
                if token_url.trim().is_empty() || client_id.trim().is_empty() {
                    return Err(LoomError::config(format!(
                        "provider `{}` oauth auth requires non-empty `token_url` and `client_id`",
                        resolved.provider
                    )));
                }
                let store = request.oauth_store.clone().ok_or_else(|| {
                    LoomError::new(
                        ErrorKind::Auth,
                        format!(
                            "provider `{}` configures OAuth authentication, but no provider OAuth token store is installed",
                            resolved.provider
                        ),
                    )
                    .with_retryable(false)
                    .with_phase(ErrorPhase::Setup)
                })?;
                let mut oauth_cfg = OAuthConfig::new(token_url.trim(), client_id.trim());
                if let Some(secret_env) = client_secret_env
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    oauth_cfg = oauth_cfg.with_client_secret(key_value(&request.keys, secret_env)?);
                }
                if let Some(scopes) = scopes {
                    oauth_cfg = oauth_cfg.with_scopes(scopes.iter().cloned());
                }
                if let Some(store_key) = key
                    .as_deref()
                    .or(account.as_deref())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    oauth_cfg = oauth_cfg.with_key(store_key);
                }
                let refresh_client = transport_cfg.build_client()?;
                let provider_auth = Arc::new(
                    ProviderAuth::oauth(oauth_cfg, store).with_refresh_client(refresh_client),
                );
                refresh_auth = Some(Arc::clone(&provider_auth) as Arc<dyn AuthProvider>);
                Some(ProviderAuthSpec::custom(provider_auth))
            }
            Some(ProviderAuthConfig::ApiKey { api_key_env }) => {
                let key_env = api_key_env
                    .as_deref()
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .or_else(|| {
                        settings
                            .api_key_env
                            .as_deref()
                            .map(str::trim)
                            .filter(|value| !value.is_empty())
                    })
                    .or_else(|| adapter.default_api_key_env());
                match key_env {
                    Some(key_env) => Some(ProviderAuthSpec::api_key(key_value(
                        &request.keys,
                        key_env,
                    )?)),
                    None => None,
                }
            }
            None => {
                let key_env = settings
                    .api_key_env
                    .as_deref()
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .or_else(|| adapter.default_api_key_env());
                match key_env {
                    Some(key_env) => Some(ProviderAuthSpec::api_key(key_value(
                        &request.keys,
                        key_env,
                    )?)),
                    None => None,
                }
            }
        };
        (api, base_url, auth, compat_override)
    } else {
        let base_url = env_base_url.or_else(|| trimmed_non_empty(resolved.base_url.as_deref()));
        let api = resolved
            .info
            .api
            .as_ref()
            .filter(|_| resolved.info.provider == resolved.provider)
            .cloned()
            .unwrap_or_else(|| WireApi::from_provider_kind(&resolved.provider));
        let adapter = factory
            .adapter(&api)
            .ok_or_else(|| LoomError::config(format!("unknown provider: {}", resolved.provider)))?;
        let auth = match adapter.default_api_key_env() {
            Some(key_env) => Some(ProviderAuthSpec::api_key(key_value(
                &request.keys,
                key_env,
            )?)),
            None => None,
        };
        (api, base_url, auth, request.compat)
    };

    let mut provider_config = ProviderConfig::new(&resolved.provider, api.clone());
    if let Some(base_url) = base_url {
        provider_config = provider_config.with_base_url(base_url);
    }
    if matches!(
        api,
        WireApi::AnthropicMessages | WireApi::OpenAiChat | WireApi::OpenAiResponses
    ) {
        provider_config = provider_config.with_cache_retention(effective_cache_retention);
    }
    if let Some(compat) = compat_override {
        provider_config = provider_config.with_openai_chat_compat(&compat);
    }
    let mut spec = ProviderSpec::new(provider_config)
        .with_capabilities(model_caps)
        .with_transport_config(transport_cfg);
    if !static_headers.is_empty() {
        spec = spec.with_headers(static_headers);
    }
    if let Some(auth) = auth {
        spec = spec.with_auth(auth);
    }
    if let Some(hook) = header_hook {
        spec = spec.with_header_hook(hook);
    }
    if !request.response_observers.is_empty() {
        spec = spec.with_response_observers(request.response_observers.iter().cloned());
    }
    let provider = factory.build(&spec)?;
    Ok((provider, refresh_auth))
}
