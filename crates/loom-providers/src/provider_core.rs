//! Shared HTTP provider state and transport configuration builder.

use std::sync::Arc;
use std::time::Duration;

use loom_core::LoomError;

use crate::auth::{AuthProvider, AuthStyle, ProviderAuth};
use crate::catalog::{ModelCapabilities, ModelCatalog, WireApi};
use crate::hooks::{ProviderResponseObserver, RequestHeaderHook};
use crate::images::MediaLimits;
use crate::spec::{ProviderAuthSpec, ProviderSpec};
use crate::transport::SseTransportConfig;

/// Shared state embedded by built-in HTTP wire adapters.
#[derive(Clone)]
pub(crate) struct ProviderCore {
    provider_name: String,
    client: reqwest::Client,
    auth: ProviderAuthSpec,
    extra_headers: Vec<(String, String)>,
    base_url: String,
    model_capabilities: Option<ModelCapabilities>,
    catalog: Option<ModelCatalog>,
    stream_idle_timeout: Option<Duration>,
    header_hooks: Vec<Arc<dyn RequestHeaderHook>>,
    response_observers: Vec<Arc<dyn ProviderResponseObserver>>,
}

impl ProviderCore {
    pub(crate) fn from_api_key(
        default_provider: &'static str,
        default_base_url: &'static str,
        api_key: impl Into<String>,
    ) -> Self {
        Self {
            provider_name: default_provider.to_string(),
            client: reqwest::Client::new(),
            auth: ProviderAuthSpec::api_key(api_key),
            extra_headers: Vec::new(),
            base_url: default_base_url.to_string(),
            model_capabilities: None,
            catalog: None,
            stream_idle_timeout: None,
            header_hooks: Vec::new(),
            response_observers: Vec::new(),
        }
    }

    pub(crate) fn from_spec(
        default_provider: &'static str,
        default_base_url: &'static str,
        spec: &ProviderSpec,
    ) -> Result<Self, LoomError> {
        let auth = spec.auth.clone().ok_or_else(|| {
            LoomError::config(format!(
                "provider `{}` ({}) requires authentication",
                spec.config.provider, spec.config.api
            ))
        })?;
        let provider_name = match spec.config.provider.trim() {
            "" => default_provider.to_string(),
            trimmed => trimmed.to_string(),
        };
        let explicit_base_url = spec
            .config
            .base_url
            .as_deref()
            .map(str::trim)
            .filter(|url| !url.is_empty());
        let auth_base_url = match &auth {
            ProviderAuthSpec::Standard(standard) => standard
                .base_url()
                .map(str::trim)
                .filter(|url| !url.is_empty()),
            ProviderAuthSpec::Custom(_) => None,
        };
        let base_url = explicit_base_url
            .or(auth_base_url)
            .unwrap_or(default_base_url)
            .to_string();
        let client = match spec.client.clone() {
            Some(client) => client,
            None => spec.transport.build_client()?,
        };
        let stream_idle_timeout = spec
            .stream_idle_timeout
            .or(spec.transport.stream_idle_timeout);

        Ok(Self {
            provider_name,
            client,
            auth,
            extra_headers: spec.headers.clone(),
            base_url,
            model_capabilities: spec.capabilities.clone(),
            catalog: spec.catalog.clone(),
            stream_idle_timeout,
            header_hooks: spec.header_hooks.clone(),
            response_observers: spec.response_observers.clone(),
        })
    }

    pub(crate) fn with_provider_name(mut self, name: impl Into<String>) -> Self {
        self.provider_name = name.into();
        self
    }

    pub(crate) fn provider_name(&self) -> &str {
        &self.provider_name
    }

    pub(crate) fn with_auth(mut self, auth: ProviderAuth) -> Self {
        if let Some(url) = auth.base_url() {
            self.base_url = url.to_string();
        }
        self.auth = ProviderAuthSpec::Standard(auth);
        self
    }

    pub(crate) fn with_auth_provider(mut self, provider: Arc<dyn AuthProvider>) -> Self {
        self.auth = ProviderAuthSpec::Custom(provider);
        self
    }

    pub(crate) fn auth(&self) -> &ProviderAuthSpec {
        &self.auth
    }

    pub(crate) fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.extra_headers.push((name.into(), value.into()));
        self
    }

    pub(crate) fn with_headers(
        mut self,
        headers: impl IntoIterator<Item = (String, String)>,
    ) -> Self {
        self.extra_headers.extend(headers);
        self
    }

    pub(crate) fn extra_headers(&self) -> &[(String, String)] {
        &self.extra_headers
    }

    pub(crate) fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into();
        self
    }

    pub(crate) fn base_url(&self) -> &str {
        &self.base_url
    }

    pub(crate) fn with_client(mut self, client: reqwest::Client) -> Self {
        self.client = client;
        self
    }

    pub(crate) fn client(&self) -> &reqwest::Client {
        &self.client
    }

    pub(crate) fn with_model_capabilities(mut self, capabilities: ModelCapabilities) -> Self {
        self.model_capabilities = Some(capabilities);
        self
    }

    pub(crate) fn with_catalog(mut self, catalog: ModelCatalog) -> Self {
        self.catalog = Some(catalog);
        self
    }

    pub(crate) fn with_stream_idle_timeout(mut self, timeout: Duration) -> Self {
        self.stream_idle_timeout = Some(timeout);
        self
    }

    pub(crate) fn stream_idle_timeout(&self) -> Option<Duration> {
        self.stream_idle_timeout
    }

    pub(crate) fn with_header_hook(mut self, hook: Arc<dyn RequestHeaderHook>) -> Self {
        self.header_hooks.push(hook);
        self
    }

    pub(crate) fn with_header_hooks(
        mut self,
        hooks: impl IntoIterator<Item = Arc<dyn RequestHeaderHook>>,
    ) -> Self {
        self.header_hooks.extend(hooks);
        self
    }

    pub(crate) fn with_response_observer(
        mut self,
        observer: Arc<dyn ProviderResponseObserver>,
    ) -> Self {
        self.response_observers.push(observer);
        self
    }

    pub(crate) fn with_response_observers(
        mut self,
        observers: impl IntoIterator<Item = Arc<dyn ProviderResponseObserver>>,
    ) -> Self {
        self.response_observers.extend(observers);
        self
    }

    pub(crate) fn effective_capabilities(
        &self,
        api: &WireApi,
        model: &str,
    ) -> Option<ModelCapabilities> {
        self.model_capabilities.clone().or_else(|| {
            let catalog = self.catalog.as_ref()?;
            catalog
                .get_by_key(api, Some(self.provider_name()), model)
                .or_else(|| catalog.get_by_key(api, None, model))
                .or_else(|| catalog.get(model))
                .map(|info| info.effective_capabilities().clone())
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn transport_config(
        &self,
        api: &WireApi,
        model: &str,
        endpoint_path: &str,
        error_label: &'static str,
        auth_style: AuthStyle,
        default_headers: Vec<(&'static str, &'static str)>,
        media_limits: MediaLimits,
    ) -> SseTransportConfig {
        SseTransportConfig {
            provider_name: self.provider_name.clone(),
            error_label,
            url: format!("{}{}", self.base_url.trim_end_matches('/'), endpoint_path),
            auth: self.auth.clone(),
            auth_style,
            extra_headers: self.extra_headers.clone(),
            default_headers,
            merge_csv_headers: Vec::new(),
            header_hooks: self.header_hooks.clone(),
            response_observers: self.response_observers.clone(),
            client: self.client.clone(),
            media_limits,
            capabilities: self.effective_capabilities(api, model),
            idle_timeout: self.stream_idle_timeout,
        }
    }
}
