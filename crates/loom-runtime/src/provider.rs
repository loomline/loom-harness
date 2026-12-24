//! Provider construction from resolved config with injected auth and env.
//!
//! API keys come from an explicit [`ApiKeyStore`] and base-url overrides come
//! from an injected env lookup under a host-chosen key (usually
//! [`EnvKeys::base_url`](crate::EnvKeys::base_url)). No process environment is
//! read here.

use std::sync::Arc;

use loom_core::{LoomError, ModelProvider, ProviderHeaderContext};
use loom_providers::{
    AnthropicMessagesProvider, ApiKeyStore, OpenAiChatCompat, OpenAiChatProvider,
    OpenAiResponsesProvider, ProviderRequestContext, RequestHeaderHook, WireApi,
};

use crate::catalog::ResolvedModel;
use crate::config::RuntimeConfig;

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
        futures::executor::block_on(registry.provider_headers(&ProviderHeaderContext {
            provider: context.provider.clone(),
            model: context.model.clone(),
        }))
        .map_err(|error| {
            // Header hooks run during request setup; extension failures
            // must never be retried or treated as upstream errors.
            error
                .with_retryable(false)
                .with_phase(loom_core::ErrorPhase::Setup)
        })
    }
}

/// Injected dependencies for [`build_provider`].
pub struct ProviderBuildOptions<'a> {
    pub keys: &'a dyn ApiKeyStore,
    pub env: &'a dyn Fn(&str) -> Option<String>,
    pub header_hook: Option<Arc<dyn RequestHeaderHook>>,
    /// Host-chosen env key whose non-empty value overrides a configured
    /// provider `base_url`.
    pub base_url_env_key: Option<&'a str>,
    /// Explicit OpenAI Chat compatibility override; wins over configured
    /// `compat` / `request_flavor`.
    pub compat: Option<OpenAiChatCompat>,
}

impl<'a> ProviderBuildOptions<'a> {
    pub fn new(keys: &'a dyn ApiKeyStore, env: &'a dyn Fn(&str) -> Option<String>) -> Self {
        Self {
            keys,
            env,
            header_hook: None,
            base_url_env_key: None,
            compat: None,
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
}

fn key_value(keys: &dyn ApiKeyStore, key: &str) -> Result<String, LoomError> {
    keys.get(key)
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| LoomError::config(format!("{key} is not set or is empty")))
}

fn base_url_override(options: &ProviderBuildOptions<'_>) -> Option<String> {
    let key = options.base_url_env_key?.trim();
    if key.is_empty() {
        return None;
    }
    (options.env)(key).filter(|value| !value.trim().is_empty())
}

/// Resolve whether prompt caching is enabled for `resolved` under `config`:
/// provider-specific override > global `config.prompt_cache` > model catalog
/// capability default.
pub fn effective_prompt_cache(config: &RuntimeConfig, resolved: &ResolvedModel) -> bool {
    config
        .providers
        .get(&resolved.provider)
        .and_then(|settings| settings.prompt_cache)
        .or(config.prompt_cache)
        .unwrap_or(resolved.info.effective_capabilities().prompt_caching)
}

/// Build a provider using config-defined provider settings (base URL, API key
/// reference, prompt caching) when one matches the resolved provider. Without
/// a matching provider entry, the resolved provider name selects the adapter.
pub fn build_provider(
    config: &RuntimeConfig,
    resolved: &ResolvedModel,
    options: ProviderBuildOptions<'_>,
) -> Result<Arc<dyn ModelProvider>, LoomError> {
    let header_hook = options.header_hook.clone();
    let effective_prompt_cache = effective_prompt_cache(config, resolved);
    let model_caps = resolved.info.effective_capabilities().clone();
    if let Some(settings) = config.providers.get(&resolved.provider) {
        let base_url = base_url_override(&options)
            .or_else(|| settings.base_url.clone())
            .or_else(|| resolved.base_url.clone());
        let configured_compat =
            settings.resolve_compat(&resolved.provider, base_url.as_deref().unwrap_or(""))?;
        let kind = settings.kind.trim();
        let api = settings.effective_api(&resolved.provider);
        match api {
            WireApi::AnthropicMessages => {
                let key_env = settings
                    .api_key_env
                    .as_deref()
                    .unwrap_or("ANTHROPIC_API_KEY");
                let key = key_value(options.keys, key_env)?;
                let mut provider = AnthropicMessagesProvider::from_api_key(key)
                    .with_prompt_cache(effective_prompt_cache)
                    .with_model_capabilities(model_caps);
                if let Some(base_url) = base_url {
                    provider = provider.with_base_url(base_url);
                }
                if let Some(hook) = header_hook {
                    provider = provider.with_header_hook(hook);
                }
                Ok(Arc::new(provider))
            }
            WireApi::OpenAiChat => {
                if kind == "openai-compatible" && base_url.is_none() {
                    return Err(LoomError::config(format!(
                        "provider `{}` with kind `openai-compatible` requires `base_url`",
                        resolved.provider
                    )));
                }
                let key_env = settings.api_key_env.as_deref().unwrap_or("OPENAI_API_KEY");
                let key = key_value(options.keys, key_env)?;
                let compat = options.compat.unwrap_or(configured_compat);
                let mut provider = OpenAiChatProvider::from_api_key(key)
                    .with_compat(compat)
                    .with_model_capabilities(model_caps);
                if let Some(base_url) = base_url {
                    provider = provider.with_base_url(base_url);
                }
                if let Some(hook) = header_hook {
                    provider = provider.with_header_hook(hook);
                }
                Ok(Arc::new(provider))
            }
            WireApi::OpenAiResponses => {
                let key_env = settings.api_key_env.as_deref().unwrap_or("OPENAI_API_KEY");
                let key = key_value(options.keys, key_env)?;
                let mut provider =
                    OpenAiResponsesProvider::from_api_key(key).with_model_capabilities(model_caps);
                if let Some(base_url) = base_url {
                    provider = provider.with_base_url(base_url);
                }
                if let Some(hook) = header_hook {
                    provider = provider.with_header_hook(hook);
                }
                Ok(Arc::new(provider))
            }
            WireApi::Custom(other) => Err(LoomError::config(format!(
                "unknown provider kind `{other}` for provider `{}`",
                resolved.provider
            ))),
        }
    } else {
        match resolved.provider.as_str() {
            "anthropic" => {
                let key = key_value(options.keys, "ANTHROPIC_API_KEY")?;
                let mut provider = AnthropicMessagesProvider::from_api_key(key)
                    .with_prompt_cache(effective_prompt_cache)
                    .with_model_capabilities(model_caps);
                if let Some(base_url) = &resolved.base_url {
                    provider = provider.with_base_url(base_url.clone());
                }
                if let Some(hook) = header_hook {
                    provider = provider.with_header_hook(hook);
                }
                Ok(Arc::new(provider))
            }
            "openai" => {
                let key = key_value(options.keys, "OPENAI_API_KEY")?;
                let mut provider =
                    OpenAiChatProvider::from_api_key(key).with_model_capabilities(model_caps);
                if let Some(compat) = options.compat {
                    provider = provider.with_compat(compat);
                }
                if let Some(base_url) = &resolved.base_url {
                    provider = provider.with_base_url(base_url.clone());
                }
                if let Some(hook) = header_hook {
                    provider = provider.with_header_hook(hook);
                }
                Ok(Arc::new(provider))
            }
            "openai-responses" => {
                let key = key_value(options.keys, "OPENAI_API_KEY")?;
                let mut provider =
                    OpenAiResponsesProvider::from_api_key(key).with_model_capabilities(model_caps);
                if let Some(base_url) = &resolved.base_url {
                    provider = provider.with_base_url(base_url.clone());
                }
                if let Some(hook) = header_hook {
                    provider = provider.with_header_hook(hook);
                }
                Ok(Arc::new(provider))
            }
            other => Err(LoomError::config(format!("unknown provider: {other}"))),
        }
    }
}

/// Convenience wrapper for hosts that resolve overrides from an env-key
/// mapping and pass no base-url override key explicitly.
pub fn build_provider_with_env(
    config: &RuntimeConfig,
    resolved: &ResolvedModel,
    keys: &dyn ApiKeyStore,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<Arc<dyn ModelProvider>, LoomError> {
    build_provider(config, resolved, ProviderBuildOptions::new(keys, env))
}
