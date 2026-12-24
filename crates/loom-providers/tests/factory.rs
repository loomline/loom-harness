use std::sync::Arc;
use std::time::Duration;

use loom_core::{ErrorKind, LoomError, ModelProvider, ModelRequest, ModelStream};
use loom_providers::{
    ModelCapabilities, ModelCatalog, ModelInfo, OPTION_COMPAT, OPTION_PROMPT_CACHE, OpenAiCompat,
    ProviderAuth, ProviderAuthSpec, ProviderConfig, ProviderFactory, ProviderSpec,
    StaticHeaderHook, WireAdapter, WireApi,
};
use serde_json::json;

struct MockProvider {
    name: String,
}

impl ModelProvider for MockProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn stream(&self, _request: ModelRequest) -> ModelStream {
        Box::pin(futures::stream::empty())
    }
}

struct MockWireAdapter {
    api: WireApi,
    models: Vec<ModelInfo>,
    reject_validate: bool,
    provider_label: String,
}

impl MockWireAdapter {
    fn new(api: WireApi, provider_label: impl Into<String>) -> Self {
        Self {
            api,
            models: Vec::new(),
            reject_validate: false,
            provider_label: provider_label.into(),
        }
    }

    fn with_models(mut self, models: Vec<ModelInfo>) -> Self {
        self.models = models;
        self
    }

    fn rejecting_validate(mut self) -> Self {
        self.reject_validate = true;
        self
    }
}

impl WireAdapter for MockWireAdapter {
    fn api(&self) -> WireApi {
        self.api.clone()
    }

    fn default_models(&self) -> Vec<ModelInfo> {
        self.models.clone()
    }

    fn validate(&self, config: &ProviderConfig) -> Result<(), LoomError> {
        if self.reject_validate {
            return Err(LoomError::config(format!(
                "validation rejected for `{}`",
                config.provider
            )));
        }
        Ok(())
    }

    fn build(&self, spec: &ProviderSpec) -> Result<Arc<dyn ModelProvider>, LoomError> {
        Ok(Arc::new(MockProvider {
            name: format!("{}:{}", self.provider_label, spec.config.provider),
        }))
    }
}

#[test]
fn builtin_factory_builds_all_three_adapters_and_exposes_defaults() {
    let factory = ProviderFactory::builtin();

    let cases = [
        (
            WireApi::AnthropicMessages,
            "anthropic",
            "ANTHROPIC_API_KEY",
            "https://api.anthropic.com",
        ),
        (
            WireApi::OpenAiChat,
            "openai",
            "OPENAI_API_KEY",
            "https://api.openai.com/v1",
        ),
        (
            WireApi::OpenAiResponses,
            "openai-responses",
            "OPENAI_API_KEY",
            "https://api.openai.com/v1",
        ),
    ];

    for (api, expected_name, expected_env, expected_url) in cases {
        let adapter = factory.adapter(&api).expect("built-in adapter registered");
        assert_eq!(adapter.default_api_key_env(), Some(expected_env));
        assert_eq!(adapter.default_base_url(), Some(expected_url));

        let mut config = ProviderConfig::new(expected_name, api.clone())
            .with_base_url("https://example.invalid/custom");
        if api == WireApi::AnthropicMessages {
            config = config.with_prompt_cache(true);
        }
        if api == WireApi::OpenAiChat {
            config = config.with_openai_compat(&OpenAiCompat::deepseek_default());
        }

        let spec = ProviderSpec::new(config)
            .with_api_key("sk-test")
            .with_header("x-custom", "1")
            .with_client(reqwest::Client::new())
            .with_capabilities(ModelCapabilities::default())
            .with_catalog(ModelCatalog::new())
            .with_stream_idle_timeout(Duration::from_secs(5))
            .with_header_hook(Arc::new(StaticHeaderHook::default()));

        let provider = factory.build(&spec).expect("built-in build succeeds");
        assert_eq!(provider.name(), expected_name);
    }
}

#[test]
fn builtin_adapters_fail_closed_when_auth_is_missing() {
    let factory = ProviderFactory::builtin();
    for api in [
        WireApi::AnthropicMessages,
        WireApi::OpenAiChat,
        WireApi::OpenAiResponses,
    ] {
        let spec = ProviderSpec::new(ProviderConfig::new("ep", api));
        let err = match factory.build(&spec) {
            Ok(_) => panic!("expected config error when auth is missing"),
            Err(err) => err,
        };
        assert_eq!(err.kind, ErrorKind::Config);
    }
}

#[test]
fn unknown_custom_api_fails_validate_and_build() {
    let factory = ProviderFactory::builtin();
    let config = ProviderConfig::new("x", WireApi::Custom("unknown".to_string()));
    let validate_err = factory
        .validate(&config)
        .expect_err("unknown api fails validate");
    assert_eq!(validate_err.kind, ErrorKind::Config);

    let spec = ProviderSpec::new(config).with_api_key("sk-test");
    let build_err = match factory.build(&spec) {
        Ok(_) => panic!("unknown api fails build"),
        Err(err) => err,
    };
    assert_eq!(build_err.kind, ErrorKind::Config);
}

#[test]
fn custom_string_canonicalizes_across_factory_operations() {
    let mut factory = ProviderFactory::builtin();
    let alias = WireApi::Custom("openai-chat".to_string());

    assert!(factory.adapter(&alias).is_some());
    assert!(
        factory
            .validate(&ProviderConfig::new("c", alias.clone()))
            .is_ok()
    );

    let spec = ProviderSpec::new(ProviderConfig::new("c", alias.clone())).with_api_key("sk");
    let provider = factory.build(&spec).expect("canonical build succeeds");
    assert_eq!(provider.name(), "openai");

    factory.register(Arc::new(MockWireAdapter::new(alias.clone(), "override")));
    let overridden = factory.build(&spec).expect("overridden build succeeds");
    assert_eq!(overridden.name(), "override:c");

    let removed = factory.remove(&alias);
    assert!(removed.is_some());
    assert!(factory.adapter(&WireApi::OpenAiChat).is_none());
}

#[test]
fn custom_adapter_allows_none_auth_and_can_override_or_remove_builtins() {
    let mut factory = ProviderFactory::builtin();

    let custom_api = WireApi::Custom("mock-wire".to_string());
    factory.register(Arc::new(MockWireAdapter::new(custom_api.clone(), "mock")));
    let spec = ProviderSpec::new(ProviderConfig::new("local", custom_api));
    let provider = factory
        .build(&spec)
        .expect("custom adapter accepts auth=None");
    assert_eq!(provider.name(), "mock:local");

    factory.register(Arc::new(MockWireAdapter::new(
        WireApi::AnthropicMessages,
        "custom-anth",
    )));
    let anth_spec = ProviderSpec::new(ProviderConfig::new("a", WireApi::AnthropicMessages));
    let anth = factory.build(&anth_spec).expect("override works");
    assert_eq!(anth.name(), "custom-anth:a");

    assert!(factory.remove(&WireApi::OpenAiResponses).is_some());
    let resp_spec = ProviderSpec::new(ProviderConfig::new("r", WireApi::OpenAiResponses))
        .with_auth(ProviderAuthSpec::standard(ProviderAuth::api_key("sk")));
    let err = match factory.build(&resp_spec) {
        Ok(_) => panic!("removed adapter should fail build"),
        Err(err) => err,
    };
    assert_eq!(err.kind, ErrorKind::Config);
}

#[test]
fn empty_factory_has_no_adapters_or_catalog() {
    let factory = ProviderFactory::new();
    assert_eq!(factory.apis().count(), 0);
    assert!(factory.builtin_catalog().is_empty());

    let spec =
        ProviderSpec::new(ProviderConfig::new("a", WireApi::AnthropicMessages)).with_api_key("sk");
    let err = match factory.build(&spec) {
        Ok(_) => panic!("empty factory must fail build"),
        Err(err) => err,
    };
    assert_eq!(err.kind, ErrorKind::Config);
}

#[test]
fn builtin_catalog_has_all_nine_models_and_deterministic_resolution() {
    let catalog = ProviderFactory::builtin().builtin_catalog();
    assert_eq!(catalog.len(), 9);
    let gpt4o = catalog.get("gpt-4o").expect("gpt-4o present");
    assert_eq!(gpt4o.provider, "openai");
    assert_eq!(gpt4o.effective_api(), WireApi::OpenAiChat);
    assert!(
        catalog
            .get_by_key(
                &WireApi::OpenAiResponses,
                Some("openai-responses"),
                "gpt-4o"
            )
            .is_some()
    );
    assert!(
        catalog
            .get_by_key(
                &WireApi::AnthropicMessages,
                Some("anthropic"),
                "claude-sonnet-4-5"
            )
            .is_some()
    );
}

#[test]
fn option_validation_rejects_malformed_prompt_cache_and_compat() {
    let factory = ProviderFactory::builtin();

    let bad_cache = ProviderConfig::new("anth", WireApi::AnthropicMessages)
        .with_option(OPTION_PROMPT_CACHE, json!("yes"));
    assert_eq!(
        factory.validate(&bad_cache).unwrap_err().kind,
        ErrorKind::Config
    );
    let bad_cache_spec = ProviderSpec::new(bad_cache).with_api_key("sk");
    let err = match factory.build(&bad_cache_spec) {
        Ok(_) => panic!("bad prompt_cache must fail build"),
        Err(err) => err,
    };
    assert_eq!(err.kind, ErrorKind::Config);

    let bad_compat = ProviderConfig::new("oai", WireApi::OpenAiChat)
        .with_option(OPTION_COMPAT, json!({"max_tokens_field": "bogus"}));
    assert_eq!(
        factory.validate(&bad_compat).unwrap_err().kind,
        ErrorKind::Config
    );
    let bad_compat_spec = ProviderSpec::new(bad_compat).with_api_key("sk");
    let err = match factory.build(&bad_compat_spec) {
        Ok(_) => panic!("bad compat must fail build"),
        Err(err) => err,
    };
    assert_eq!(err.kind, ErrorKind::Config);
}

#[test]
fn custom_adapter_validate_error_prevents_build() {
    let mut factory = ProviderFactory::new();
    let api = WireApi::Custom("strict".to_string());
    factory.register(Arc::new(
        MockWireAdapter::new(api.clone(), "strict")
            .with_models(Vec::new())
            .rejecting_validate(),
    ));
    let spec = ProviderSpec::new(ProviderConfig::new("ep", api));
    let err = match factory.build(&spec) {
        Ok(_) => panic!("validate error must prevent build"),
        Err(err) => err,
    };
    assert_eq!(err.kind, ErrorKind::Config);
    assert!(err.message.contains("validation rejected"));
}

#[test]
fn provider_config_round_trips_without_wire_specific_top_level_fields() {
    let config = ProviderConfig::new("my-endpoint", WireApi::Custom("openai-chat".to_string()))
        .with_base_url("https://proxy.example/v1")
        .with_prompt_cache(true)
        .with_openai_compat(&OpenAiCompat::deepseek_default());

    assert_eq!(config.api, WireApi::OpenAiChat);
    let serialized = serde_json::to_value(&config).expect("serialize ProviderConfig");
    assert!(serialized.get("kind").is_none());
    assert!(serialized.get("compat").is_none());
    assert!(serialized.get("prompt_cache").is_none());
    assert_eq!(serialized["options"][OPTION_PROMPT_CACHE], json!(true));
    assert_eq!(
        serialized["options"][OPTION_COMPAT]["reasoning_field"],
        json!("reasoning_content")
    );

    let decoded: ProviderConfig = serde_json::from_value(serialized).expect("deserialize");
    assert_eq!(decoded, config);
    assert_eq!(decoded.prompt_cache().unwrap(), Some(true));
    assert_eq!(
        decoded.openai_compat().unwrap(),
        Some(OpenAiCompat::deepseek_default())
    );
}
