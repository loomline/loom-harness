use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use loom_core::{ErrorPhase, Hook, HookRegistry, LoomError, ProviderHeaderContext};
use loom_providers::{
    MemoryApiKeyStore, ProviderRequestContext, RequestHeaderHook, StaticHeaderHook,
};
use loom_runtime::{
    ProviderBuildOptions, RequestHeaderBridge, ResolvedModel, RuntimeConfig, build_provider,
    build_provider_with_env, fallback_model_info,
};

fn resolved(provider: &str, model: &str, base_url: Option<&str>) -> ResolvedModel {
    ResolvedModel {
        model: model.to_string(),
        provider: provider.to_string(),
        base_url: base_url.map(str::to_string),
        params: Default::default(),
        info: fallback_model_info(model, provider),
    }
}

fn provider_config(kind: &str) -> RuntimeConfig {
    let mut config = RuntimeConfig::default();
    config.providers.insert(
        "custom".into(),
        loom_runtime::ProviderSettings {
            kind: kind.into(),
            base_url: Some("http://provider.example".into()),
            api_key_env: Some("CUSTOM_API_KEY".into()),
            prompt_cache: None,
            api: None,
            request_flavor: None,
            compat: None,
            models: Vec::new(),
        },
    );
    config
}

fn env_map(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
    let map: HashMap<String, String> = pairs
        .iter()
        .map(|(key, value)| (key.to_string(), value.to_string()))
        .collect();
    move |key: &str| map.get(key).cloned()
}

#[test]
fn builds_builtin_provider_from_resolved_config_and_store() {
    let keys = MemoryApiKeyStore::new();
    keys.insert("ANTHROPIC_API_KEY", "a-key");
    keys.insert("OPENAI_API_KEY", "o-key");
    let config = RuntimeConfig::default();

    let anthropic = build_provider_with_env(
        &config,
        &resolved("anthropic", "m", Some("http://localhost")),
        &keys,
        &env_map(&[]),
    )
    .unwrap();
    assert_eq!(anthropic.name(), "anthropic");

    let openai = build_provider_with_env(
        &config,
        &resolved("openai", "m", None),
        &keys,
        &env_map(&[]),
    )
    .unwrap();
    assert_eq!(openai.name(), "openai");

    let responses = build_provider_with_env(
        &config,
        &resolved("openai-responses", "m", None),
        &keys,
        &env_map(&[]),
    )
    .unwrap();
    assert_eq!(responses.name(), "openai-responses");

    let hook: Arc<dyn RequestHeaderHook> = Arc::new(StaticHeaderHook::new([(
        "X-Test".to_string(),
        "1".to_string(),
    )]));
    let with_hook = build_provider(
        &config,
        &resolved("anthropic", "m", None),
        ProviderBuildOptions::new(&keys, &env_map(&[])).with_header_hook(Some(hook)),
    )
    .unwrap();
    assert_eq!(with_hook.name(), "anthropic");
}

#[test]
fn missing_or_blank_keys_fail_closed() {
    let empty = MemoryApiKeyStore::new();
    let config = RuntimeConfig::default();
    let error = build_provider_with_env(
        &config,
        &resolved("anthropic", "m", None),
        &empty,
        &env_map(&[]),
    )
    .err()
    .expect("expected error");
    assert!(error.message.contains("ANTHROPIC_API_KEY"));

    let blank = MemoryApiKeyStore::new();
    blank.insert("OPENAI_API_KEY", "  ");
    let error = build_provider_with_env(
        &config,
        &resolved("openai", "m", None),
        &blank,
        &env_map(&[]),
    )
    .err()
    .expect("expected error");
    assert!(error.message.contains("OPENAI_API_KEY"));

    let error = build_provider_with_env(
        &config,
        &resolved("mystery", "m", None),
        &empty,
        &env_map(&[]),
    )
    .err()
    .expect("expected error");
    assert!(error.message.contains("unknown provider"));
}

#[test]
fn configured_provider_settings_select_kind_and_key_env() {
    let keys = MemoryApiKeyStore::new();
    keys.insert("CUSTOM_API_KEY", "custom-key");

    let anthropic = build_provider_with_env(
        &provider_config("anthropic"),
        &resolved("custom", "m", None),
        &keys,
        &env_map(&[]),
    )
    .unwrap();
    assert_eq!(anthropic.name(), "anthropic");

    let openai = build_provider_with_env(
        &provider_config("openai"),
        &resolved("custom", "m", None),
        &keys,
        &env_map(&[]),
    )
    .unwrap();
    assert_eq!(openai.name(), "openai");

    let responses = build_provider_with_env(
        &provider_config("openai-responses"),
        &resolved("custom", "m", None),
        &keys,
        &env_map(&[]),
    )
    .unwrap();
    assert_eq!(responses.name(), "openai-responses");

    let compatible = build_provider_with_env(
        &provider_config("openai-compatible"),
        &resolved("custom", "m", None),
        &keys,
        &env_map(&[]),
    )
    .unwrap();
    assert_eq!(compatible.name(), "openai");

    let mut no_base_url = provider_config("openai-compatible");
    no_base_url.providers.get_mut("custom").unwrap().base_url = None;
    let error = build_provider_with_env(
        &no_base_url,
        &resolved("custom", "m", None),
        &keys,
        &env_map(&[]),
    )
    .err()
    .expect("expected error");
    assert!(error.message.contains("requires `base_url`"));

    let error = build_provider_with_env(
        &provider_config("mystery"),
        &resolved("custom", "m", None),
        &keys,
        &env_map(&[]),
    )
    .err()
    .expect("expected error");
    assert!(error.message.contains("unknown provider kind"));

    let error = build_provider_with_env(
        &provider_config("anthropic"),
        &resolved("custom", "m", None),
        &MemoryApiKeyStore::new(),
        &env_map(&[]),
    )
    .err()
    .expect("expected error");
    assert!(error.message.contains("CUSTOM_API_KEY"));
}

#[test]
fn base_url_env_override_key_is_host_chosen() {
    let keys = MemoryApiKeyStore::new();
    keys.insert("CUSTOM_API_KEY", "k");
    let config = provider_config("anthropic");

    // An explicit override key is read from the injected lookup only.
    let env = env_map(&[("HOST_BASE_URL", "http://override.example")]);
    let provider = build_provider(
        &config,
        &resolved("custom", "m", None),
        ProviderBuildOptions::new(&keys, &env).with_base_url_env_key("HOST_BASE_URL"),
    )
    .unwrap();
    assert_eq!(provider.name(), "anthropic");

    // A blank key is ignored instead of reading anything.
    let provider = build_provider(
        &config,
        &resolved("custom", "m", None),
        ProviderBuildOptions::new(&keys, &env).with_base_url_env_key("  "),
    )
    .unwrap();
    assert_eq!(provider.name(), "anthropic");

    let provider = build_provider(
        &config,
        &resolved("custom", "m", None),
        ProviderBuildOptions::new(&keys, &env).with_base_url_env_key_opt(None),
    )
    .unwrap();
    assert_eq!(provider.name(), "anthropic");
}

struct HeaderHook {
    header: Option<(&'static str, &'static str)>,
    fail: bool,
}
#[async_trait]
impl Hook for HeaderHook {
    async fn provider_headers(
        &self,
        _context: &ProviderHeaderContext,
    ) -> Result<Vec<(String, String)>, LoomError> {
        if self.fail {
            return Err(LoomError::provider("header boom"));
        }
        Ok(self
            .header
            .map(|(name, value)| vec![(name.to_string(), value.to_string())])
            .unwrap_or_default())
    }
}

#[test]
fn request_header_bridge_reads_live_registry_and_marks_setup_errors() {
    let registry = Arc::new(Mutex::new(HookRegistry::new().with(Arc::new(HeaderHook {
        header: Some(("X-From-Hook", "yes")),
        fail: false,
    }))));
    let bridge = RequestHeaderBridge::new(registry.clone());
    let context = ProviderRequestContext {
        provider: "p".into(),
        model: "m".into(),
    };
    let headers = bridge.headers(&context).unwrap();
    assert_eq!(
        headers,
        vec![("X-From-Hook".to_string(), "yes".to_string())]
    );

    *registry.lock().unwrap() = HookRegistry::new().with(Arc::new(HeaderHook {
        header: None,
        fail: true,
    }));
    let error = bridge.headers(&context).unwrap_err();
    assert!(!error.retryable);
    assert_eq!(error.phase, Some(ErrorPhase::Setup));
    assert!(error.message.contains("header boom"));
}

#[test]
fn configured_request_flavor_rejects_unknown_value_at_build() {
    let keys = MemoryApiKeyStore::new();
    keys.insert("CUSTOM_API_KEY", "custom-key");
    let mut config = provider_config("openai");
    config.providers.get_mut("custom").unwrap().request_flavor = Some("bogus".into());

    let error = build_provider_with_env(
        &config,
        &resolved("custom", "m", None),
        &keys,
        &env_map(&[]),
    )
    .err()
    .expect("expected error");
    assert!(error.message.contains("custom"), "{}", error.message);
    assert!(error.message.contains("bogus"), "{}", error.message);

    config.providers.get_mut("custom").unwrap().request_flavor = Some("deepseek".into());
    let provider = build_provider_with_env(
        &config,
        &resolved("custom", "m", None),
        &keys,
        &env_map(&[]),
    )
    .unwrap();
    assert_eq!(provider.name(), "openai");
}
