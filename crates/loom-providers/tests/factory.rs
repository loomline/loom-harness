use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use loom_core::{
    ContentBlock, ErrorKind, LoomError, Message, ModelEvent, ModelProvider, ModelRequest,
    ModelStream,
};
use loom_providers::{
    AuthProvider, ModelCapabilities, ModelCatalog, ModelInfo, OPTION_COMPAT, OPTION_PROMPT_CACHE,
    OpenAiChatCompat, ProviderAuth, ProviderAuthSpec, ProviderConfig, ProviderFactory,
    ProviderRequestContext, ProviderSpec, RequestHeaderHook, RequestParts, StaticHeaderHook,
    WireAdapter, WireApi,
};
use serde_json::json;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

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
            config = config.with_openai_chat_compat(&OpenAiChatCompat::deepseek_default());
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
    assert_eq!(provider.name(), "c");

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
        .with_openai_chat_compat(&OpenAiChatCompat::deepseek_default());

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
        decoded.openai_chat_compat().unwrap(),
        Some(OpenAiChatCompat::deepseek_default())
    );
}

struct RecordingHook {
    seen: Arc<Mutex<Vec<ProviderRequestContext>>>,
}

impl RequestHeaderHook for RecordingHook {
    fn headers(
        &self,
        context: &ProviderRequestContext,
    ) -> Result<Vec<(String, String)>, LoomError> {
        self.seen.lock().unwrap().push(context.clone());
        Ok(vec![(
            "x-hook-provider".to_string(),
            context.provider.clone(),
        )])
    }
}

struct StaticCustomAuth {
    token: &'static str,
}

#[async_trait]
impl AuthProvider for StaticCustomAuth {
    async fn apply_auth(&self, parts: &mut RequestParts) -> Result<(), LoomError> {
        parts.set_header("authorization", format!("Bearer {}", self.token));
        parts.set_header("x-override-me", "from-auth");
        Ok(())
    }
}

fn assistant_with_thinking(
    provider: &str,
    model: &str,
    thinking: &str,
    signature: &str,
    text: &str,
) -> Message {
    let mut msg = Message::assistant(vec![
        ContentBlock::Thinking {
            thinking: thinking.to_string(),
            signature: Some(signature.to_string()),
        },
        ContentBlock::text(text),
    ]);
    msg.provider = Some(provider.to_string());
    msg.model = Some(model.to_string());
    msg
}

async fn assert_custom_provider_identity_end_to_end(
    api: WireApi,
    custom_name: &str,
    model: &str,
    endpoint_path: &str,
    sse_body: &'static str,
    same_sig: &str,
    foreign_sig: &str,
) {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(endpoint_path))
        .and(header("authorization", "Bearer custom-signer-token"))
        .and(header("x-extra-spec", "spec-value"))
        .and(header("x-override-me", "from-spec"))
        .and(header("x-hook-provider", custom_name))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(sse_body),
        )
        .mount(&server)
        .await;

    let seen_contexts = Arc::new(Mutex::new(Vec::new()));
    let hook = Arc::new(RecordingHook {
        seen: seen_contexts.clone(),
    });
    let spec = ProviderSpec::new(ProviderConfig::new(custom_name, api).with_base_url(server.uri()))
        .with_auth_provider(Arc::new(StaticCustomAuth {
            token: "custom-signer-token",
        }))
        .with_header("x-extra-spec", "spec-value")
        .with_header("x-override-me", "from-spec")
        .with_header_hook(hook);

    let provider = ProviderFactory::builtin()
        .build(&spec)
        .expect("factory build succeeds");
    assert_eq!(provider.name(), custom_name);

    let request = ModelRequest {
        model: model.to_string(),
        messages: vec![
            Message::user("first"),
            assistant_with_thinking(custom_name, model, "keep-me", same_sig, "same reply"),
            Message::user("second"),
            assistant_with_thinking(
                "other-provider",
                model,
                "drop-me",
                foreign_sig,
                "foreign reply",
            ),
            Message::user("third"),
        ],
        ..Default::default()
    };

    let events: Vec<ModelEvent> = provider.stream(request).collect().await;
    let emitted = events
        .into_iter()
        .find_map(|event| match event {
            ModelEvent::Message(message) => Some(message),
            _ => None,
        })
        .expect("stream emits terminal message");
    assert_eq!(emitted.provider.as_deref(), Some(custom_name));

    {
        let contexts = seen_contexts.lock().unwrap();
        assert_eq!(contexts.len(), 1);
        assert_eq!(contexts[0].provider, custom_name);
        assert_eq!(contexts[0].model, model);
    }

    let requests = server.received_requests().await.expect("received requests");
    assert_eq!(requests.len(), 1);
    let body_text = String::from_utf8(requests[0].body.clone()).expect("utf8 body");
    assert!(
        body_text.contains("keep-me") || body_text.contains("enc-keep"),
        "expected same-provider thinking to be preserved in body: {body_text}"
    );
    assert!(
        !body_text.contains("drop-me") && !body_text.contains("enc-drop"),
        "expected foreign thinking to be stripped from body: {body_text}"
    );
}

#[tokio::test]
async fn custom_provider_name_flows_through_all_identity_sites_and_custom_auth_headers() {
    let anth_sse = concat!(
        "event: message_start\n",
        "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":1,\"output_tokens\":0}}}\n\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"ok\"}}\n\n",
        "event: content_block_stop\n",
        "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "event: message_delta\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":1}}\n\n",
        "event: message_stop\n",
        "data: {\"type\":\"message_stop\"}\n\n",
    );
    assert_custom_provider_identity_end_to_end(
        WireApi::AnthropicMessages,
        "custom-anth",
        "claude-sonnet-4-5",
        "/v1/messages",
        anth_sse,
        "sig-keep",
        "sig-drop",
    )
    .await;

    let openai_sse = concat!(
        "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]\n\n",
    );
    assert_custom_provider_identity_end_to_end(
        WireApi::OpenAiChat,
        "openrouter",
        "gpt-4o",
        "/chat/completions",
        openai_sse,
        "reasoning_content",
        "reasoning_content",
    )
    .await;

    let responses_sse = concat!(
        "data: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"content_index\":0,\"delta\":\"ok\"}\n\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"output\":[{\"type\":\"message\",\"id\":\"msg_1\",\"content\":[{\"type\":\"output_text\",\"text\":\"ok\"}]}],\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}}\n\n",
    );
    assert_custom_provider_identity_end_to_end(
        WireApi::OpenAiResponses,
        "custom-resp",
        "gpt-4.1",
        "/responses",
        responses_sse,
        r#"{"type":"reasoning","id":"r1","encrypted_content":"enc-keep"}"#,
        r#"{"type":"reasoning","id":"r2","encrypted_content":"enc-drop"}"#,
    )
    .await;
}
