//! Provider-owned authentication: API keys, OAuth token refresh, and custom
//! headers.
//!
//! Custom `extra_headers` are applied after the auth header and win on a
//! case-insensitive name collision; provider static headers (content type,
//! Anthropic version) are only added when no custom/resolved header already
//! uses that name.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use futures::future::Either;
use futures::lock::Mutex as AsyncMutex;
use loom_core::{CancellationToken, ErrorKind, ErrorPhase, LoomError};
use serde::{Deserialize, Serialize};

/// Refresh an OAuth token when it expires within this skew window.
const EXPIRY_SKEW_MS: u64 = 60_000;

/// Bounded lifetime used when a token endpoint omits `expires_in`. Treating
/// such tokens as non-expiring would skip refresh indefinitely; one hour
/// matches common provider access-token defaults.
const DEFAULT_TOKEN_LIFETIME_SECONDS: u64 = 3600;

/// Synchronous API-key backend injected into providers. References are opaque
/// names chosen by the host (for example an env var name or secret-store key);
/// missing or blank secrets resolve to `None`.
pub trait ApiKeyStore: Send + Sync {
    fn get(&self, key: &str) -> Option<String>;
}

/// Reads `key` as an environment variable name.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EnvApiKeyStore;

impl EnvApiKeyStore {
    pub fn new() -> Self {
        Self
    }
}

impl ApiKeyStore for EnvApiKeyStore {
    fn get(&self, key: &str) -> Option<String> {
        let key = key.trim();
        if key.is_empty() {
            return None;
        }
        std::env::var(key)
            .ok()
            .filter(|value| !value.trim().is_empty())
    }
}

/// In-memory API key store for tests and embedded hosts.
#[derive(Default)]
pub struct MemoryApiKeyStore {
    keys: Mutex<HashMap<String, String>>,
}

impl MemoryApiKeyStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&self, key: impl Into<String>, value: impl Into<String>) {
        lock_keys(&self.keys).insert(key.into(), value.into());
    }

    pub fn remove(&self, key: &str) -> Option<String> {
        lock_keys(&self.keys).remove(key)
    }

    pub fn snapshot(&self, key: &str) -> Option<String> {
        lock_keys(&self.keys).get(key).cloned()
    }
}

impl ApiKeyStore for MemoryApiKeyStore {
    fn get(&self, key: &str) -> Option<String> {
        self.snapshot(key).filter(|value| !value.trim().is_empty())
    }
}

/// Queries stores in order and returns the first non-empty secret.
#[derive(Default)]
pub struct ChainedApiKeyStore {
    stores: Vec<Arc<dyn ApiKeyStore>>,
}

impl ChainedApiKeyStore {
    pub fn new(stores: impl IntoIterator<Item = Arc<dyn ApiKeyStore>>) -> Self {
        Self {
            stores: stores.into_iter().collect(),
        }
    }

    pub fn push(&mut self, store: Arc<dyn ApiKeyStore>) {
        self.stores.push(store);
    }
}

impl ApiKeyStore for ChainedApiKeyStore {
    fn get(&self, key: &str) -> Option<String> {
        self.stores
            .iter()
            .find_map(|store| store.get(key))
            .filter(|value| !value.trim().is_empty())
    }
}

fn lock_keys(
    keys: &Mutex<HashMap<String, String>>,
) -> std::sync::MutexGuard<'_, HashMap<String, String>> {
    keys.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Resolve `env_key` when present and non-blank, otherwise `default_env`, from
/// the injected [`ApiKeyStore`].
pub fn resolve_api_key(
    store: &dyn ApiKeyStore,
    env_key: Option<&str>,
    default_env: &str,
) -> Option<String> {
    let reference = env_key
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(default_env.trim());
    if reference.is_empty() {
        return None;
    }
    store
        .get(reference)
        .filter(|value| !value.trim().is_empty())
}

/// Build API-key provider auth from a store reference, failing closed with a
/// config error when the secret is missing or blank.
pub fn build_api_key_auth(
    store: &dyn ApiKeyStore,
    key_ref: &str,
) -> Result<ProviderAuth, LoomError> {
    let key = resolve_api_key(store, Some(key_ref), "")
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| {
            LoomError::new(
                ErrorKind::Config,
                format!(
                    "API key reference `{}` is not available in the API key store",
                    key_ref.trim()
                ),
            )
            .with_retryable(false)
            .with_phase(ErrorPhase::Setup)
        })?;
    Ok(ProviderAuth::api_key(key))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OAuthToken {
    pub access_token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_type: Option<String>,
}

impl OAuthToken {
    pub fn new(access_token: impl Into<String>) -> Self {
        Self {
            access_token: access_token.into(),
            refresh_token: None,
            expires_at_ms: None,
            token_type: None,
        }
    }

    /// Tokens without an expiry are treated as non-expiring; tokens within the
    /// refresh skew window count as expired.
    pub fn is_expired_at(&self, now_ms: u64) -> bool {
        self.expires_at_ms
            .is_some_and(|expires_at| expires_at <= now_ms.saturating_add(EXPIRY_SKEW_MS))
    }
}

/// Async persistence hook for OAuth tokens keyed by an identifier. Apps own
/// the storage backend; the crate ships [`MemoryCredentialStore`] for tests.
#[async_trait]
pub trait CredentialStore: Send + Sync {
    async fn get(&self, key: &str) -> Option<OAuthToken>;

    async fn set(&self, key: &str, token: &OAuthToken) -> Result<(), LoomError>;

    async fn clear(&self, _key: &str) -> Result<(), LoomError> {
        Ok(())
    }
}

#[derive(Default)]
pub struct MemoryCredentialStore {
    tokens: Mutex<HashMap<String, OAuthToken>>,
}

impl MemoryCredentialStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&self, key: impl Into<String>, token: OAuthToken) {
        lock_tokens(&self.tokens).insert(key.into(), token);
    }

    pub fn snapshot(&self, key: &str) -> Option<OAuthToken> {
        lock_tokens(&self.tokens).get(key).cloned()
    }
}

#[async_trait]
impl CredentialStore for MemoryCredentialStore {
    async fn get(&self, key: &str) -> Option<OAuthToken> {
        self.snapshot(key)
    }

    async fn set(&self, key: &str, token: &OAuthToken) -> Result<(), LoomError> {
        self.insert(key, token.clone());
        Ok(())
    }

    async fn clear(&self, key: &str) -> Result<(), LoomError> {
        lock_tokens(&self.tokens).remove(key);
        Ok(())
    }
}

fn lock_tokens(
    tokens: &Mutex<HashMap<String, OAuthToken>>,
) -> std::sync::MutexGuard<'_, HashMap<String, OAuthToken>> {
    tokens
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OAuthConfig {
    pub token_url: String,
    pub client_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_secret: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scopes: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
}

impl OAuthConfig {
    pub fn new(token_url: impl Into<String>, client_id: impl Into<String>) -> Self {
        Self {
            token_url: token_url.into(),
            client_id: client_id.into(),
            client_secret: None,
            scopes: None,
            key: None,
        }
    }

    pub fn with_client_secret(mut self, client_secret: impl Into<String>) -> Self {
        self.client_secret = Some(client_secret.into());
        self
    }

    pub fn with_scopes(mut self, scopes: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.scopes = Some(scopes.into_iter().map(Into::into).collect());
        self
    }

    pub fn with_key(mut self, key: impl Into<String>) -> Self {
        self.key = Some(key.into());
        self
    }

    /// Identifier used to load and persist the token in the credential store.
    pub fn credential_key(&self) -> &str {
        self.key.as_deref().unwrap_or(self.client_id.as_str())
    }
}

/// Wire shape for API-key authentication. OAuth always uses
/// `Authorization: Bearer <token>` regardless of this style.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthStyle {
    /// Anthropic-style `x-api-key: <key>`.
    XApiKey,
    /// OpenAI-style `Authorization: Bearer <key>`.
    Bearer,
}

#[derive(Clone)]
pub enum AuthMode {
    ApiKey(String),
    OAuth {
        config: OAuthConfig,
        store: Arc<dyn CredentialStore>,
    },
}

#[derive(Clone)]
pub struct ProviderAuth {
    mode: AuthMode,
    extra_headers: Vec<(String, String)>,
    base_url: Option<String>,
    refresh_lock: Arc<AsyncMutex<()>>,
    default_style: AuthStyle,
    refresh_client: reqwest::Client,
}

impl ProviderAuth {
    pub fn api_key(api_key: impl Into<String>) -> Self {
        Self::new(AuthMode::ApiKey(api_key.into()))
    }

    pub fn oauth(config: OAuthConfig, store: Arc<dyn CredentialStore>) -> Self {
        Self::new(AuthMode::OAuth { config, store })
    }

    pub fn new(mode: AuthMode) -> Self {
        Self {
            mode,
            extra_headers: Vec::new(),
            base_url: None,
            refresh_lock: Arc::new(AsyncMutex::new(())),
            default_style: AuthStyle::Bearer,
            refresh_client: reqwest::Client::new(),
        }
    }

    /// Set the default header style used when [`AuthProvider::apply_auth`] is
    /// called directly.
    pub fn with_auth_style(mut self, style: AuthStyle) -> Self {
        self.default_style = style;
        self
    }

    /// Replace the HTTP client used by [`AuthProvider::on_unauthorized`] when
    /// refreshing OAuth tokens.
    pub fn with_refresh_client(mut self, client: reqwest::Client) -> Self {
        self.refresh_client = client;
        self
    }

    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.extra_headers.push((name.into(), value.into()));
        self
    }

    pub fn with_headers(mut self, headers: impl IntoIterator<Item = (String, String)>) -> Self {
        self.extra_headers.extend(headers);
        self
    }

    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = Some(base_url.into());
        self
    }

    pub fn base_url(&self) -> Option<&str> {
        self.base_url.as_deref()
    }

    pub fn extra_headers(&self) -> &[(String, String)] {
        &self.extra_headers
    }

    pub fn mode(&self) -> &AuthMode {
        &self.mode
    }

    /// Resolve request headers for one provider call. Returns the auth header
    /// followed by custom headers (which override colliding auth headers).
    pub async fn resolve_headers(
        &self,
        client: &reqwest::Client,
        style: AuthStyle,
    ) -> Result<Vec<(String, String)>, LoomError> {
        let auth_header = match &self.mode {
            AuthMode::ApiKey(key) => match style {
                AuthStyle::XApiKey => ("x-api-key".to_string(), key.clone()),
                AuthStyle::Bearer => ("authorization".to_string(), format!("Bearer {key}")),
            },
            AuthMode::OAuth { config, store } => {
                let token = resolve_oauth_token(config, store, &self.refresh_lock, client).await?;
                (
                    "authorization".to_string(),
                    format!("Bearer {}", token.access_token),
                )
            }
        };
        let mut headers = vec![auth_header];
        for (name, value) in &self.extra_headers {
            set_header(&mut headers, name, value);
        }
        Ok(headers)
    }

    /// Force an OAuth token refresh after an HTTP 401 response. Returns
    /// `Ok(true)` when a fresh token was stored, `Ok(false)` for static API
    /// keys or tokens without a refresh token.
    pub async fn force_refresh(&self, client: &reqwest::Client) -> Result<bool, LoomError> {
        let AuthMode::OAuth { config, store } = &self.mode else {
            return Ok(false);
        };
        let key = config.credential_key();
        let _guard = self.refresh_lock.lock().await;
        let Some(token) = store.get(key).await else {
            return Ok(false);
        };
        if token.refresh_token.is_none() {
            return Ok(false);
        }
        let refreshed = refresh_token(config, &token, client).await?;
        store.set(key, &refreshed).await?;
        Ok(true)
    }
}

/// Outbound HTTP request parts passed to [`AuthProvider::apply_auth`] so
/// request-signing providers (SigV4, ADC, HMAC) can sign method, URL, headers,
/// and serialized body bytes.
#[derive(Debug, Clone)]
pub struct RequestParts {
    pub method: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl RequestParts {
    pub fn new(
        method: impl Into<String>,
        url: impl Into<String>,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    ) -> Self {
        Self {
            method: method.into(),
            url: url.into(),
            headers,
            body,
        }
    }

    pub fn set_header(&mut self, name: impl Into<String>, value: impl Into<String>) {
        set_header(&mut self.headers, &name.into(), &value.into());
    }

    pub fn ensure_header(&mut self, name: impl Into<String>, value: impl Into<String>) {
        ensure_header(&mut self.headers, &name.into(), &value.into());
    }
}

/// Request-signing authentication seam. Providers call [`Self::apply_auth`]
/// before sending each HTTP request, and [`Self::on_unauthorized`] once on
/// HTTP 401 (`attempt == 0`) so `RetryMiddleware` can perform a single retry.
#[async_trait]
pub trait AuthProvider: Send + Sync {
    async fn apply_auth(&self, parts: &mut RequestParts) -> Result<(), LoomError>;

    async fn on_unauthorized(&self) -> Result<bool, LoomError> {
        Ok(false)
    }
}

#[async_trait]
impl AuthProvider for ProviderAuth {
    async fn apply_auth(&self, parts: &mut RequestParts) -> Result<(), LoomError> {
        let auth_headers = self
            .resolve_headers(&self.refresh_client, self.default_style)
            .await?;
        for (name, value) in auth_headers {
            set_header(&mut parts.headers, &name, &value);
        }
        Ok(())
    }

    async fn on_unauthorized(&self) -> Result<bool, LoomError> {
        self.force_refresh(&self.refresh_client).await
    }
}

/// Resolve headers (and apply custom request-signing [`AuthProvider`] if
/// supplied) over serialized request parts, raced against cancellation.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn prepare_request_headers(
    auth: &ProviderAuth,
    auth_provider: Option<&Arc<dyn AuthProvider>>,
    client: &reqwest::Client,
    style: AuthStyle,
    defaults: &[(&str, &str)],
    url: &str,
    body_bytes: &[u8],
    cancel: &CancellationToken,
) -> Result<Vec<(String, String)>, LoomError> {
    if let Some(signer) = auth_provider {
        let mut parts = RequestParts::new("POST", url, Vec::new(), body_bytes.to_vec());
        match crate::shared::race_cancel(signer.apply_auth(&mut parts), cancel).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => return Err(error),
            Err(()) => return Err(LoomError::cancel()),
        }
        for (name, value) in defaults {
            ensure_header(&mut parts.headers, name, value);
        }
        return Ok(parts.headers);
    }
    request_headers(auth, client, style, defaults, cancel).await
}

/// Insert or replace a header by case-insensitive name.
pub(crate) fn set_header(headers: &mut Vec<(String, String)>, name: &str, value: &str) {
    if let Some(existing) = headers
        .iter_mut()
        .find(|(existing, _)| existing.eq_ignore_ascii_case(name))
    {
        *existing = (name.to_string(), value.to_string());
    } else {
        headers.push((name.to_string(), value.to_string()));
    }
}

/// Add a provider default header only when nothing else already supplies it.
pub(crate) fn ensure_header(headers: &mut Vec<(String, String)>, name: &str, value: &str) {
    if !headers
        .iter()
        .any(|(existing, _)| existing.eq_ignore_ascii_case(name))
    {
        headers.push((name.to_string(), value.to_string()));
    }
}

/// Resolve auth/custom headers and append provider defaults that are not
/// already present. Custom headers therefore win over both auth and defaults.
pub(crate) async fn request_headers(
    auth: &ProviderAuth,
    client: &reqwest::Client,
    style: AuthStyle,
    defaults: &[(&str, &str)],
    cancel: &CancellationToken,
) -> Result<Vec<(String, String)>, LoomError> {
    if cancel.is_cancelled() {
        return Err(LoomError::cancel());
    }
    // Header resolution may perform an OAuth refresh (network round trip plus
    // body read); race it against cancellation so a cancelled turn does not
    // wait for the token endpoint.
    let resolve_fut = Box::pin(auth.resolve_headers(client, style));
    let cancel_fut = Box::pin(cancel.cancelled());
    let mut headers = match futures::future::select(resolve_fut, cancel_fut).await {
        Either::Left((result, _)) => result?,
        Either::Right(_) => return Err(LoomError::cancel()),
    };
    for (name, value) in defaults {
        ensure_header(&mut headers, name, value);
    }
    Ok(headers)
}

/// Apply a resolved header list to a request builder.
pub(crate) fn apply_headers(
    mut request: reqwest::RequestBuilder,
    headers: &[(String, String)],
) -> reqwest::RequestBuilder {
    for (name, value) in headers {
        request = request.header(name.as_str(), value.as_str());
    }
    request
}

async fn resolve_oauth_token(
    config: &OAuthConfig,
    store: &Arc<dyn CredentialStore>,
    lock: &Arc<AsyncMutex<()>>,
    client: &reqwest::Client,
) -> Result<OAuthToken, LoomError> {
    let key = config.credential_key();
    let token = load_token(store, key).await?;
    if !token.is_expired_at(now_ms()) {
        return Ok(token);
    }
    // Serialize refresh attempts; after waiting, re-read the store because a
    // concurrent task may have refreshed the token already.
    let _guard = lock.lock().await;
    let token = load_token(store, key).await?;
    if !token.is_expired_at(now_ms()) {
        return Ok(token);
    }
    let refreshed = refresh_token(config, &token, client).await?;
    store.set(key, &refreshed).await?;
    Ok(refreshed)
}

async fn load_token(store: &Arc<dyn CredentialStore>, key: &str) -> Result<OAuthToken, LoomError> {
    store
        .get(key)
        .await
        .ok_or_else(|| auth_error(format!("no stored OAuth token for `{key}`")))
}

#[derive(Deserialize)]
struct RefreshResponse {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    expires_in: Option<u64>,
    #[serde(default)]
    token_type: Option<String>,
}

async fn refresh_token(
    config: &OAuthConfig,
    token: &OAuthToken,
    client: &reqwest::Client,
) -> Result<OAuthToken, LoomError> {
    let refresh_token = token.refresh_token.clone().ok_or_else(|| {
        auth_error(format!(
            "OAuth token for `{}` is expired and has no refresh token",
            config.credential_key()
        ))
    })?;
    let mut form: Vec<(&str, String)> = vec![
        ("grant_type", "refresh_token".to_string()),
        ("refresh_token", refresh_token.clone()),
        ("client_id", config.client_id.clone()),
    ];
    if let Some(client_secret) = &config.client_secret {
        form.push(("client_secret", client_secret.clone()));
    }
    if let Some(scopes) = &config.scopes
        && !scopes.is_empty()
    {
        form.push(("scope", scopes.join(" ")));
    }
    let response = client
        .post(&config.token_url)
        .form(&form)
        .send()
        .await
        .map_err(|error| crate::errors::classify_transport_error("oauth token refresh", &error))?;
    let status = response.status();
    let retry_after = response
        .headers()
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    let body = response.text().await.map_err(|error| {
        crate::errors::classify_stream_read_error("oauth token refresh", &error)
    })?;
    if !status.is_success() {
        // Transient token-endpoint failures (timeouts, rate limits, 5xx) must
        // stay retryable like normal provider requests; only client errors
        // such as `invalid_grant` are terminal auth failures.
        if status == reqwest::StatusCode::REQUEST_TIMEOUT
            || status == reqwest::StatusCode::TOO_MANY_REQUESTS
            || status.is_server_error()
        {
            return Err(crate::errors::classify_http_error(
                "oauth token refresh",
                status,
                retry_after.as_deref(),
                &body,
            ));
        }
        let message = crate::errors::format_http_error("oauth token refresh", status, &body);
        return Err(crate::errors::attach_http_status(
            LoomError::new(ErrorKind::Auth, message)
                .with_retryable(false)
                .with_phase(ErrorPhase::Transport),
            status.as_u16(),
        ));
    }
    let payload: RefreshResponse = serde_json::from_str(&body).map_err(|error| {
        auth_error(format!(
            "oauth token refresh returned invalid JSON: {error}"
        ))
    })?;
    if payload.access_token.trim().is_empty() {
        return Err(auth_error(
            "oauth token refresh response is missing access_token",
        ));
    }
    let expires_at_ms = Some(
        now_ms().saturating_add(
            payload
                .expires_in
                .unwrap_or(DEFAULT_TOKEN_LIFETIME_SECONDS)
                .saturating_mul(1000),
        ),
    );
    let rotated_refresh_token = payload
        .refresh_token
        .map(|token| token.trim().to_string())
        .filter(|token| !token.is_empty())
        .unwrap_or(refresh_token);
    Ok(OAuthToken {
        access_token: payload.access_token,
        refresh_token: Some(rotated_refresh_token),
        expires_at_ms,
        token_type: payload.token_type.or_else(|| token.token_type.clone()),
    })
}

fn auth_error(message: impl Into<String>) -> LoomError {
    LoomError::new(ErrorKind::Auth, message)
        .with_retryable(false)
        .with_phase(ErrorPhase::Setup)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}
