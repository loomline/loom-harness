use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use loom_core::{
    ErrorKind, ErrorPhase, Hook, HookRegistry, LoomError, ModelProvider, ModelRequest, ModelStream,
    ProviderHeaderContext,
};
use loom_providers::{
    MemoryApiKeyStore, Modality, ModelCapabilities, ModelInfo, OpenAiChatCompat, ProviderConfig,
    ProviderFactory, ProviderRequestContext, ProviderSpec, RequestHeaderHook, StaticHeaderHook,
    StructuredOutputSupport, WireAdapter, WireApi,
};
use loom_runtime::{
    EnvKeys, ProviderBuildRequest, ProviderModelConfig, ProviderSettings, RequestHeaderBridge,
    ResolvedModel, RuntimeConfig, RuntimeHooks, RuntimeSession, SessionOptions, SessionPaths,
    build_provider, fallback_model_info,
};
use loom_testing::{MemoryBlobStore, MemorySessionStore};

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
        ProviderSettings {
            kind: kind.into(),
            base_url: Some("http://provider.example".into()),
            api_key_env: Some("CUSTOM_API_KEY".into()),
            prompt_cache: None,
            cache_retention: None,
            api: None,
            request_flavor: None,
            compat: None,
            models: Vec::new(),
            ..Default::default()
        },
    );
    config
}

fn env_map(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> + Sync {
    let map: HashMap<String, String> = pairs
        .iter()
        .map(|(key, value)| (key.to_string(), value.to_string()))
        .collect();
    move |key: &str| map.get(key).cloned()
}

struct RecordingProvider {
    name: String,
}

impl ModelProvider for RecordingProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn stream(&self, _request: ModelRequest) -> ModelStream {
        Box::pin(futures::stream::empty())
    }
}

struct SpyAdapter {
    api: WireApi,
    default_models: Vec<ModelInfo>,
    default_api_key_env: Option<&'static str>,
    default_base_url: Option<&'static str>,
    seen: Arc<Mutex<Vec<ProviderConfig>>>,
}

impl SpyAdapter {
    fn new(api: WireApi, seen: Arc<Mutex<Vec<ProviderConfig>>>) -> Self {
        Self {
            api,
            default_models: Vec::new(),
            default_api_key_env: None,
            default_base_url: None,
            seen,
        }
    }

    fn with_models(mut self, models: Vec<ModelInfo>) -> Self {
        self.default_models = models;
        self
    }

    fn with_default_api_key_env(mut self, key: &'static str) -> Self {
        self.default_api_key_env = Some(key);
        self
    }

    fn with_default_base_url(mut self, url: &'static str) -> Self {
        self.default_base_url = Some(url);
        self
    }
}

impl WireAdapter for SpyAdapter {
    fn api(&self) -> WireApi {
        self.api.clone()
    }

    fn default_models(&self) -> Vec<ModelInfo> {
        self.default_models.clone()
    }

    fn default_api_key_env(&self) -> Option<&'static str> {
        self.default_api_key_env
    }

    fn default_base_url(&self) -> Option<&'static str> {
        self.default_base_url
    }

    fn build(&self, spec: &ProviderSpec) -> Result<Arc<dyn ModelProvider>, LoomError> {
        self.seen.lock().unwrap().push(spec.config.clone());
        Ok(Arc::new(RecordingProvider {
            name: spec.config.provider.clone(),
        }))
    }
}

fn custom_model_info(id: &str, provider: &str, api: WireApi) -> ModelInfo {
    ModelInfo::new(
        id,
        provider,
        ModelCapabilities {
            context_window: 32_000,
            max_output_tokens: 4_096,
            input_modalities: vec![Modality::Text],
            output_modalities: vec![Modality::Text],
            tool_call: true,
            reasoning: false,
            prompt_caching: false,
            structured_output: StructuredOutputSupport::Tool,
            pricing: None,
            ..Default::default()
        },
    )
    .with_api(api)
}

#[test]
fn builds_builtin_provider_from_resolved_config_and_store() {
    let keys = MemoryApiKeyStore::new();
    keys.insert("ANTHROPIC_API_KEY", "a-key");
    keys.insert("OPENAI_API_KEY", "o-key");
    let config = RuntimeConfig::default();

    let anthropic = build_provider(
        &config,
        &resolved("anthropic", "m", Some("http://localhost")),
        ProviderBuildRequest::from_keys(&keys),
    )
    .unwrap();
    assert_eq!(anthropic.name(), "anthropic");

    let openai = build_provider(
        &config,
        &resolved("openai", "m", None),
        ProviderBuildRequest::from_keys(&keys),
    )
    .unwrap();
    assert_eq!(openai.name(), "openai");

    let responses = build_provider(
        &config,
        &resolved("openai-responses", "m", None),
        ProviderBuildRequest::from_keys(&keys),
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
        ProviderBuildRequest::new(&keys, &env_map(&[])).with_header_hook(Some(hook)),
    )
    .unwrap();
    assert_eq!(with_hook.name(), "anthropic");
}

#[test]
fn missing_or_blank_keys_fail_closed() {
    let empty = MemoryApiKeyStore::new();
    let config = RuntimeConfig::default();
    let error = build_provider(
        &config,
        &resolved("anthropic", "m", None),
        ProviderBuildRequest::from_keys(&empty),
    )
    .err()
    .expect("expected error");
    assert!(error.message.contains("ANTHROPIC_API_KEY"));

    let blank = MemoryApiKeyStore::new();
    blank.insert("OPENAI_API_KEY", "  ");
    let error = build_provider(
        &config,
        &resolved("openai", "m", None),
        ProviderBuildRequest::from_keys(&blank),
    )
    .err()
    .expect("expected error");
    assert!(error.message.contains("OPENAI_API_KEY"));

    let error = build_provider(
        &config,
        &resolved("mystery", "m", None),
        ProviderBuildRequest::from_keys(&empty),
    )
    .err()
    .expect("expected error");
    assert!(error.message.contains("unknown provider"));
}

#[test]
fn configured_provider_settings_select_kind_and_key_env() {
    let keys = MemoryApiKeyStore::new();
    keys.insert("CUSTOM_API_KEY", "custom-key");

    let anthropic = build_provider(
        &provider_config("anthropic"),
        &resolved("custom", "m", None),
        ProviderBuildRequest::from_keys(&keys),
    )
    .unwrap();
    assert_eq!(anthropic.name(), "custom");

    let openai = build_provider(
        &provider_config("openai"),
        &resolved("custom", "m", None),
        ProviderBuildRequest::from_keys(&keys),
    )
    .unwrap();
    assert_eq!(openai.name(), "custom");

    let responses = build_provider(
        &provider_config("openai-responses"),
        &resolved("custom", "m", None),
        ProviderBuildRequest::from_keys(&keys),
    )
    .unwrap();
    assert_eq!(responses.name(), "custom");

    let compatible = build_provider(
        &provider_config("openai-compatible"),
        &resolved("custom", "m", None),
        ProviderBuildRequest::from_keys(&keys),
    )
    .unwrap();
    assert_eq!(compatible.name(), "custom");

    let mut no_base_url = provider_config("openai-compatible");
    no_base_url.providers.get_mut("custom").unwrap().base_url = None;
    let error = build_provider(
        &no_base_url,
        &resolved("custom", "m", None),
        ProviderBuildRequest::from_keys(&keys),
    )
    .err()
    .expect("expected error");
    assert!(error.message.contains("requires `base_url`"));

    let error = build_provider(
        &provider_config("mystery"),
        &resolved("custom", "m", None),
        ProviderBuildRequest::from_keys(&keys),
    )
    .err()
    .expect("expected error");
    assert!(error.message.contains("unknown provider kind"));

    let error = build_provider(
        &provider_config("anthropic"),
        &resolved("custom", "m", None),
        ProviderBuildRequest::from_keys(&MemoryApiKeyStore::new()),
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
        ProviderBuildRequest::new(&keys, &env).with_base_url_env_key("HOST_BASE_URL"),
    )
    .unwrap();
    assert_eq!(provider.name(), "custom");

    // A blank key is ignored instead of reading anything.
    let provider = build_provider(
        &config,
        &resolved("custom", "m", None),
        ProviderBuildRequest::new(&keys, &env).with_base_url_env_key("  "),
    )
    .unwrap();
    assert_eq!(provider.name(), "custom");

    let provider = build_provider(
        &config,
        &resolved("custom", "m", None),
        ProviderBuildRequest::new(&keys, &env).with_base_url_env_key_opt(None),
    )
    .unwrap();
    assert_eq!(provider.name(), "custom");
}

struct HeaderHook {
    header: Option<(&'static str, &'static str)>,
    fail: bool,
}
#[async_trait]
impl Hook for HeaderHook {
    async fn provider_headers(
        &self,
        _ctx: &loom_core::ReadonlyContext,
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

    let error = build_provider(
        &config,
        &resolved("custom", "m", None),
        ProviderBuildRequest::from_keys(&keys),
    )
    .err()
    .expect("expected error");
    assert!(error.message.contains("custom"), "{}", error.message);
    assert!(error.message.contains("bogus"), "{}", error.message);

    config.providers.get_mut("custom").unwrap().request_flavor = Some("deepseek".into());
    let provider = build_provider(
        &config,
        &resolved("custom", "m", None),
        ProviderBuildRequest::from_keys(&keys),
    )
    .unwrap();
    assert_eq!(provider.name(), "custom");
}

#[test]
fn configured_openai_without_base_url_leaves_compat_for_lazy_openai_default() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let mut factory = ProviderFactory::new();
    factory.register(Arc::new(
        SpyAdapter::new(WireApi::OpenAiChat, Arc::clone(&seen))
            .with_default_api_key_env("OPENAI_API_KEY")
            .with_default_base_url("https://api.openai.com/v1"),
    ));
    let keys = MemoryApiKeyStore::new();
    keys.insert("OPENAI_API_KEY", "o-key");

    let mut config = RuntimeConfig::default();
    config.providers.insert(
        "openai".into(),
        ProviderSettings {
            kind: "openai".into(),
            base_url: None,
            api_key_env: None,
            prompt_cache: None,
            cache_retention: None,
            api: None,
            request_flavor: None,
            compat: None,
            models: Vec::new(),
            ..Default::default()
        },
    );

    build_provider(
        &config,
        &resolved("openai", "gpt-4o", None),
        ProviderBuildRequest::from_keys(&keys).with_factory(Arc::new(factory)),
    )
    .unwrap();

    let recorded = seen.lock().unwrap();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].base_url, None);
    assert_eq!(
        recorded[0].openai_chat_compat().unwrap(),
        None,
        "omitted base_url must not eagerly resolve to openai_compatible_default()"
    );

    let default_compat = OpenAiChatCompat::from_base_url("https://api.openai.com/v1");
    assert_eq!(default_compat, OpenAiChatCompat::openai_default());
    let body = loom_providers::build_openai_chat_request_with_compat(
        &loom_core::ModelRequest {
            model: "gpt-4o".into(),
            system: Some("sys".into()),
            messages: vec![loom_core::Message::user("hi")],
            tools: vec![],
            params: loom_core::ModelParams {
                max_tokens: Some(128),
                thinking: Some(loom_core::ThinkingConfig {
                    enabled: true,
                    budget_tokens: None,
                }),
                ..Default::default()
            },
            attempt: loom_core::ModelAttemptContext::from_cancel(
                loom_core::CancellationToken::new(),
            ),
            ..Default::default()
        },
        &default_compat,
    )
    .unwrap();
    assert_eq!(body["max_completion_tokens"], 128);
    assert!(body.get("max_tokens").is_none());
    assert_eq!(body["messages"][0]["role"], "developer");
}

#[test]
fn unconfigured_builtin_provider_honors_base_url_env_key() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let mut factory = ProviderFactory::new();
    factory.register(Arc::new(
        SpyAdapter::new(WireApi::OpenAiChat, Arc::clone(&seen))
            .with_default_api_key_env("OPENAI_API_KEY")
            .with_default_base_url("https://api.openai.com/v1"),
    ));
    factory.register(Arc::new(
        SpyAdapter::new(WireApi::AnthropicMessages, Arc::clone(&seen))
            .with_default_api_key_env("ANTHROPIC_API_KEY")
            .with_default_base_url("https://api.anthropic.com"),
    ));
    let factory = Arc::new(factory);

    let keys = MemoryApiKeyStore::new();
    keys.insert("OPENAI_API_KEY", "o-key");
    keys.insert("ANTHROPIC_API_KEY", "a-key");
    let env = env_map(&[("HOST_BASE_URL", "http://override.example/v1")]);
    let config = RuntimeConfig::default();

    build_provider(
        &config,
        &resolved("openai", "gpt-4o", None),
        ProviderBuildRequest::new(&keys, &env)
            .with_base_url_env_key("HOST_BASE_URL")
            .with_factory(Arc::clone(&factory)),
    )
    .unwrap();
    build_provider(
        &config,
        &resolved("anthropic", "claude-sonnet-4-5", None),
        ProviderBuildRequest::new(&keys, &env)
            .with_base_url_env_key("HOST_BASE_URL")
            .with_factory(factory),
    )
    .unwrap();

    let recorded = seen.lock().unwrap();
    assert_eq!(recorded.len(), 2);
    assert_eq!(
        recorded[0].base_url.as_deref(),
        Some("http://override.example/v1")
    );
    assert_eq!(
        recorded[1].base_url.as_deref(),
        Some("http://override.example/v1")
    );
}

#[test]
fn removed_builtin_adapter_fails_closed_at_build_and_session_start() {
    let mut factory = ProviderFactory::builtin();
    assert!(factory.remove(&WireApi::OpenAiChat).is_some());
    let factory = Arc::new(factory);

    let keys = MemoryApiKeyStore::new();
    keys.insert("OPENAI_API_KEY", "o-key");
    let error = build_provider(
        &RuntimeConfig::default(),
        &resolved("openai", "gpt-4o", None),
        ProviderBuildRequest::from_keys(&keys).with_factory(Arc::clone(&factory)),
    )
    .err()
    .expect("removed adapter must fail");
    assert_eq!(error.kind, ErrorKind::Config);

    let dir = tempfile::tempdir().unwrap();
    let paths = SessionPaths::new(dir.path(), ".test");
    let options = SessionOptions::new()
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .with_api_key_store(Arc::new(keys))
        .with_provider_factory(factory)
        .without_extensions();
    let mut config = RuntimeConfig {
        model: Some("gpt-4o".into()),
        provider: Some("openai".into()),
        ..Default::default()
    };
    config.providers.insert(
        "openai".into(),
        ProviderSettings {
            kind: "openai".into(),
            models: vec![ProviderModelConfig {
                id: "gpt-4o".into(),
                ..Default::default()
            }],
            ..Default::default()
        },
    );
    let resolved_model = resolved("openai", "gpt-4o", None);
    let error = RuntimeSession::new(
        paths,
        config,
        resolved_model,
        None,
        options,
        RuntimeHooks::new().with_env_keys(EnvKeys::new("M", "P", "U")),
    )
    .err()
    .expect("session start must fail when adapter removed");
    assert_eq!(error.kind, ErrorKind::Config);
}

#[test]
fn session_options_with_provider_factory_builds_and_switches_custom_adapter() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let custom_api = WireApi::Custom("acme-wire".into());
    let mut factory = ProviderFactory::builtin();
    factory.register(Arc::new(
        SpyAdapter::new(custom_api.clone(), Arc::clone(&seen)).with_models(vec![
            custom_model_info("acme-1", "acme", custom_api.clone()),
            custom_model_info("acme-2", "acme", custom_api.clone()),
        ]),
    ));
    let factory = Arc::new(factory);

    let dir = tempfile::tempdir().unwrap();
    let paths = SessionPaths::new(dir.path(), ".test");
    let keys = MemoryApiKeyStore::new();
    let options = SessionOptions::new()
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .with_api_key_store(Arc::new(keys))
        .with_provider_factory(factory)
        .without_extensions();
    let config = RuntimeConfig {
        model: Some("acme-1".into()),
        provider: Some("acme".into()),
        ..Default::default()
    };

    let resolved_model = ResolvedModel {
        model: "acme-1".into(),
        provider: "acme".into(),
        base_url: None,
        params: Default::default(),
        info: custom_model_info("acme-1", "acme", custom_api.clone()),
    };
    let mut session = RuntimeSession::new(
        paths,
        config,
        resolved_model,
        None,
        options,
        RuntimeHooks::new().with_env_keys(EnvKeys::new("M", "P", "U")),
    )
    .expect("custom unauthenticated adapter should build session");
    assert_eq!(session.provider().name(), "acme");
    assert!(session.model_catalog().get("acme-2").is_some());

    session.switch_model("acme-2").expect("switch model works");
    assert_eq!(session.resolved_model().model, "acme-2");
    assert_eq!(session.provider().name(), "acme");

    let recorded = seen.lock().unwrap();
    assert_eq!(recorded.len(), 2);
    assert_eq!(recorded[0].api, custom_api);
    assert_eq!(recorded[1].api, custom_api);
}

#[test]
fn anthropic_messages_api_without_kind_defaults_max_tokens_in_selection_hook() {
    struct SelectAnthHook;
    #[async_trait]
    impl Hook for SelectAnthHook {
        fn has_model_selection_hook(&self, thinking: bool) -> bool {
            !thinking
        }

        async fn model_select(
            &self,
            _ctx: &loom_core::ReadonlyContext,
            _context: &mut loom_core::ModelSelectionContext,
        ) -> Result<loom_core::ModelSelectionAction, LoomError> {
            Ok(loom_core::ModelSelectionAction::Replace {
                provider: Some("anth".into()),
                model: Some("anth-claude".into()),
                params: Some(loom_core::ModelParams::default()),
            })
        }
    }

    let seen = Arc::new(Mutex::new(Vec::new()));
    let mut factory = ProviderFactory::new();
    factory.register(Arc::new(
        SpyAdapter::new(WireApi::OpenAiChat, Arc::clone(&seen))
            .with_default_api_key_env("OPENAI_API_KEY"),
    ));
    factory.register(Arc::new(
        SpyAdapter::new(WireApi::AnthropicMessages, Arc::clone(&seen))
            .with_default_api_key_env("ANTHROPIC_API_KEY"),
    ));

    let keys = MemoryApiKeyStore::new();
    keys.insert("OPENAI_API_KEY", "o-key");
    keys.insert("ANTHROPIC_API_KEY", "a-key");

    let mut config = RuntimeConfig {
        model: Some("start-model".into()),
        provider: Some("start".into()),
        ..Default::default()
    };
    config.providers.insert(
        "start".into(),
        ProviderSettings {
            kind: "openai".into(),
            models: vec![ProviderModelConfig {
                id: "start-model".into(),
                max_output_tokens: Some(4_096),
                ..Default::default()
            }],
            ..Default::default()
        },
    );
    config.providers.insert(
        "anth".into(),
        ProviderSettings {
            kind: String::new(),
            api: Some("anthropic-messages".into()),
            models: vec![ProviderModelConfig {
                id: "anth-claude".into(),
                max_output_tokens: Some(12_345),
                ..Default::default()
            }],
            ..Default::default()
        },
    );

    let dir = tempfile::tempdir().unwrap();
    let paths = SessionPaths::new(dir.path(), ".test");
    let options = SessionOptions::new()
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .with_api_key_store(Arc::new(keys))
        .with_provider_factory(Arc::new(factory))
        .without_extensions();
    let resolved_model = resolved("start", "start-model", None);
    let session = RuntimeSession::new(
        paths,
        config,
        resolved_model,
        None,
        options,
        RuntimeHooks::new()
            .with_env_keys(EnvKeys::new("M", "P", "U"))
            .with_hook(Arc::new(SelectAnthHook)),
    )
    .expect("session builds after selecting api=anthropic-messages provider");
    assert_eq!(session.resolved_model().provider, "anth");
    assert_eq!(session.resolved_model().params.max_tokens, Some(12_345));
}

#[test]
fn effective_cache_retention_precedence_and_wires_anthropic_and_openai_providers() {
    use loom_runtime::{CacheRetention, effective_cache_retention};

    let mut anth = resolved("anthropic", "claude-sonnet-4-5", None);
    let openai_chat = resolved("openai", "gpt-4o", None);
    let mut openai_resp = resolved("openai-responses", "gpt-4.1", None);
    openai_resp.info.api = Some(WireApi::OpenAiResponses);

    // 1. Catalog prompt_caching maps false -> None and true -> Short.
    let empty_cfg = RuntimeConfig::default();
    assert_eq!(
        effective_cache_retention(&empty_cfg, &anth),
        CacheRetention::None
    );
    anth.info.effective.prompt_caching = true;
    assert_eq!(
        effective_cache_retention(&empty_cfg, &anth),
        CacheRetention::Short
    );
    assert_eq!(
        effective_cache_retention(&empty_cfg, &openai_chat),
        CacheRetention::None
    );

    // 2. Global prompt_cache=false maps to None; explicit cache_retention wins.
    let mut global_off = RuntimeConfig {
        prompt_cache: Some(false),
        ..Default::default()
    };
    assert_eq!(
        effective_cache_retention(&global_off, &anth),
        CacheRetention::None
    );
    global_off.cache_retention = Some(CacheRetention::Long);
    assert_eq!(
        effective_cache_retention(&global_off, &anth),
        CacheRetention::Long
    );

    // 3. Provider-level override beats global config (including TOML parsing).
    let parsed: RuntimeConfig = toml::from_str(
        r#"
cache_retention = "long"

[providers.openai]
kind = "openai"
cache_retention = "none"

[providers.anthropic]
kind = "anthropic"
prompt_cache = false
"#,
    )
    .expect("RuntimeConfig parses cache_retention TOML");
    assert_eq!(
        effective_cache_retention(&parsed, &anth),
        CacheRetention::None
    );
    assert_eq!(
        effective_cache_retention(&parsed, &openai_chat),
        CacheRetention::None
    );
    assert_eq!(
        effective_cache_retention(&parsed, &openai_resp),
        CacheRetention::Long
    );

    // 4. build_provider forwards resolved cache_retention to ALL three wire APIs.
    let seen = Arc::new(Mutex::new(Vec::new()));
    let mut factory = ProviderFactory::new();
    for api in [
        WireApi::AnthropicMessages,
        WireApi::OpenAiChat,
        WireApi::OpenAiResponses,
    ] {
        factory.register(Arc::new(
            SpyAdapter::new(api, Arc::clone(&seen)).with_default_api_key_env("TEST_KEY"),
        ));
    }
    let factory = Arc::new(factory);
    let keys = MemoryApiKeyStore::new();
    keys.insert("TEST_KEY", "sk-test");

    let mut wire_cfg = RuntimeConfig {
        cache_retention: Some(CacheRetention::Long),
        ..Default::default()
    };
    wire_cfg.providers.insert(
        "anthropic".into(),
        ProviderSettings {
            kind: "anthropic".into(),
            cache_retention: Some(CacheRetention::Long),
            ..Default::default()
        },
    );
    wire_cfg.providers.insert(
        "openai".into(),
        ProviderSettings {
            kind: "openai".into(),
            cache_retention: Some(CacheRetention::None),
            ..Default::default()
        },
    );
    wire_cfg.providers.insert(
        "openai-responses".into(),
        ProviderSettings {
            kind: "openai-responses".into(),
            cache_retention: Some(CacheRetention::Long),
            ..Default::default()
        },
    );

    for model in [&anth, &openai_chat, &openai_resp] {
        build_provider(
            &wire_cfg,
            model,
            ProviderBuildRequest::from_keys(&keys).with_factory(Arc::clone(&factory)),
        )
        .unwrap();
    }

    let recorded = seen.lock().unwrap();
    assert_eq!(recorded.len(), 3);
    assert_eq!(
        recorded[0].cache_retention().unwrap(),
        Some(CacheRetention::Long)
    );
    assert_eq!(
        recorded[1].cache_retention().unwrap(),
        Some(CacheRetention::None)
    );
    assert_eq!(
        recorded[2].cache_retention().unwrap(),
        Some(CacheRetention::Long)
    );
}
