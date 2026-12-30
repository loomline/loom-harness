//! Secondary-host proof tests for `ProviderFactory` with zero
//! `loom-coding-agent` dependency.

use std::sync::{Arc, Mutex};

use loom_core::{
    AgentEndReason, ErrorKind, LoomError, Message, ModelEvent, ModelProvider, ModelRequest,
    ModelStream,
};
use loom_embed::{
    EmbeddingBuilder, MemoryApiKeyStore, ModelCapabilities, ModelCatalog, ModelInfo,
    ProviderFactory, ProviderSpec, RuntimeConfig, WireAdapter, WireApi,
};
use loom_providers::{
    ANTHROPIC_EXTENDED_CACHE_TTL_BETA, CacheRetention, Modality, OpenAiChatCompat,
    StructuredOutputSupport,
};
use loom_testing::{MemoryBlobStore, MemorySessionStore};
use tempfile::tempdir;

fn text_caps() -> ModelCapabilities {
    ModelCapabilities {
        context_window: 64_000,
        max_output_tokens: 4_096,
        input_modalities: vec![Modality::Text],
        output_modalities: vec![Modality::Text],
        tool_call: true,
        reasoning: false,
        prompt_caching: false,
        structured_output: StructuredOutputSupport::Tool,
        pricing: None,
        ..Default::default()
    }
}

struct RecordingProvider {
    name: String,
    calls: Arc<Mutex<Vec<(String, String)>>>,
}

impl ModelProvider for RecordingProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn stream(&self, request: ModelRequest) -> ModelStream {
        self.calls
            .lock()
            .unwrap()
            .push((self.name.clone(), request.model.clone()));
        let reply = Message::assistant_text(format!("{}:{}", self.name, request.model));
        Box::pin(futures::stream::iter(vec![ModelEvent::Message(reply)]))
    }
}

struct SecondaryWireAdapter {
    calls: Arc<Mutex<Vec<(String, String)>>>,
}

impl WireAdapter for SecondaryWireAdapter {
    fn api(&self) -> WireApi {
        WireApi::Custom("secondary-wire".to_string())
    }

    fn default_models(&self) -> Vec<ModelInfo> {
        vec![
            ModelInfo::new("secondary-fast", "sec-gw", text_caps()).with_api(self.api()),
            ModelInfo::new("secondary-deep", "sec-gw", text_caps()).with_api(self.api()),
        ]
    }

    fn build(&self, spec: &ProviderSpec) -> Result<Arc<dyn ModelProvider>, LoomError> {
        Ok(Arc::new(RecordingProvider {
            name: spec.config.provider.clone(),
            calls: Arc::clone(&self.calls),
        }))
    }
}

#[tokio::test]
async fn custom_wire_adapter_runs_turn_and_handles_switch_model_without_coding_agent() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();

    let calls = Arc::new(Mutex::new(Vec::new()));
    let mut factory = ProviderFactory::builtin();
    factory.register(Arc::new(SecondaryWireAdapter {
        calls: Arc::clone(&calls),
    }));

    let config = RuntimeConfig {
        model: Some("secondary-fast".to_string()),
        provider: Some("sec-gw".to_string()),
        permission_mode: Some("bypass".to_string()),
        ..RuntimeConfig::default()
    };

    let mut session = EmbeddingBuilder::new(&workspace)
        .with_state_dir_name(".secondary")
        .with_config(config)
        .with_provider_factory(Arc::new(factory))
        .with_api_key_store(Arc::new(MemoryApiKeyStore::new()))
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .without_extensions()
        .build_session()
        .expect("secondary wire adapter builds session");

    assert!(session.model_catalog().get("secondary-fast").is_some());
    assert!(session.model_catalog().get("secondary-deep").is_some());
    let reason = session.run_prompt("first").await.unwrap();
    assert_eq!(reason, AgentEndReason::Completed);

    session
        .switch_model("secondary-deep")
        .expect("switch_model onto custom wire adapter model");
    let reason = session.run_prompt("second").await.unwrap();
    assert_eq!(reason, AgentEndReason::Completed);

    let recorded = calls.lock().unwrap().clone();
    assert_eq!(
        recorded,
        vec![
            ("sec-gw".to_string(), "secondary-fast".to_string()),
            ("sec-gw".to_string(), "secondary-deep".to_string()),
        ]
    );
}

#[test]
fn empty_provider_factory_disables_builtins_and_fails_closed() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();

    let keys = MemoryApiKeyStore::new();
    keys.insert("OPENAI_API_KEY", "sk-unused");
    let config = RuntimeConfig {
        model: Some("gpt-4o".to_string()),
        provider: Some("openai".to_string()),
        permission_mode: Some("bypass".to_string()),
        ..RuntimeConfig::default()
    };
    let err = match EmbeddingBuilder::new(&workspace)
        .with_state_dir_name(".secondary")
        .with_config(config)
        .with_model_catalog(ModelCatalog::builtin())
        .with_provider_factory(Arc::new(ProviderFactory::new()))
        .with_api_key_store(Arc::new(keys))
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .without_extensions()
        .build_session()
    {
        Ok(_) => panic!("empty factory must disable built-in adapters"),
        Err(err) => err,
    };
    assert_eq!(err.kind, ErrorKind::Config);
}

#[test]
fn secondary_host_configures_anthropic_1h_ttl_and_openai_compat_without_coding_agent() {
    use loom_providers::{
        ProviderConfig, build_anthropic_messages_request_with_retention,
        build_openai_chat_request_with_retention,
    };
    use loom_runtime::{ProviderBuildRequest, build_provider, effective_cache_retention};

    let factory = Arc::new(ProviderFactory::builtin());
    let keys = MemoryApiKeyStore::new();
    keys.insert("ANTHROPIC_API_KEY", "test-anth-key");
    keys.insert("OPENAI_API_KEY", "test-openai-key");

    // 1. Validate Anthropic Long (1h TTL) and None (disabled) through ProviderFactory.
    let anth_long_cfg = ProviderConfig::new("anthropic", WireApi::AnthropicMessages)
        .with_cache_retention(CacheRetention::Long);
    factory.validate(&anth_long_cfg).unwrap();
    let anth_long = factory
        .build(&ProviderSpec::new(anth_long_cfg).with_api_key("test-anth-key"))
        .unwrap();
    assert_eq!(anth_long.name(), "anthropic");

    let anth_none_cfg = ProviderConfig::new("anthropic", WireApi::AnthropicMessages)
        .with_cache_retention(CacheRetention::None);
    factory.validate(&anth_none_cfg).unwrap();
    let _ = factory
        .build(&ProviderSpec::new(anth_none_cfg).with_api_key("test-anth-key"))
        .unwrap();

    // Invalid cache_retention fails closed.
    let bad_cfg = ProviderConfig::new("anthropic", WireApi::AnthropicMessages).with_option(
        loom_providers::OPTION_CACHE_RETENTION,
        serde_json::json!("forever"),
    );
    assert_eq!(
        factory.validate(&bad_cfg).unwrap_err().kind,
        ErrorKind::Config
    );

    // 2. Build OpenAI Chat with custom compat enabling developer role,
    //    cache_control_format, and 24h prompt_cache_retention via RuntimeConfig.
    let compat = OpenAiChatCompat {
        supports_developer_role: true,
        cache_control_format: true,
        supports_prompt_cache_retention: true,
        ..OpenAiChatCompat::openai_compatible_default()
    };
    let mut cfg = RuntimeConfig {
        cache_retention: Some(CacheRetention::Long),
        ..RuntimeConfig::default()
    };
    cfg.providers.insert(
        "custom-openai".into(),
        loom_runtime::ProviderSettings {
            kind: "openai-compatible".into(),
            base_url: Some("https://gateway.example/v1".into()),
            cache_retention: Some(CacheRetention::Long),
            compat: Some(compat.clone()),
            ..Default::default()
        },
    );
    let openai_model = loom_runtime::ResolvedModel {
        provider: "custom-openai".into(),
        model: "gw-model".into(),
        base_url: Some("https://gateway.example/v1".into()),
        params: loom_core::ModelParams::default(),
        info: ModelInfo::new("gw-model", "custom-openai", text_caps())
            .with_api(WireApi::OpenAiChat),
    };
    assert_eq!(
        effective_cache_retention(&cfg, &openai_model),
        CacheRetention::Long
    );
    let openai_provider = build_provider(
        &cfg,
        &openai_model,
        ProviderBuildRequest::from_keys(&keys).with_factory(Arc::clone(&factory)),
    )
    .unwrap();
    assert_eq!(openai_provider.name(), "custom-openai");

    // 3. Verify wire payloads produced for both providers under the configured options.
    let req = ModelRequest {
        model: "test-model".into(),
        system: Some("stable system".into()),
        messages: vec![Message::user("hello")],
        ephemeral_tail: vec![
            Message::user("trusted ephemeral tail").with_provenance(loom_core::MessageProvenance {
                source: "host:policy".into(),
                trust: loom_core::ContextTrust::Trusted,
                kind: "policy".into(),
            }),
            Message::user("untrusted ephemeral tail").with_provenance(
                loom_core::MessageProvenance {
                    source: "tool:read".into(),
                    trust: loom_core::ContextTrust::Untrusted,
                    kind: "error_evidence".into(),
                },
            ),
        ],
        prompt_cache_key: Some("session:sec-host".into()),
        ..Default::default()
    };

    let anth_long_body =
        build_anthropic_messages_request_with_retention(&req, CacheRetention::Long, None).unwrap();
    assert_eq!(
        anth_long_body["system"][0]["cache_control"],
        serde_json::json!({"type": "ephemeral", "ttl": "1h"})
    );
    let anth_none_body =
        build_anthropic_messages_request_with_retention(&req, CacheRetention::None, None).unwrap();
    assert_eq!(anth_none_body["system"], "stable system");

    let openai_body =
        build_openai_chat_request_with_retention(&req, &compat, None, CacheRetention::Long)
            .unwrap();
    assert_eq!(openai_body["prompt_cache_retention"], "24h");
    assert_eq!(openai_body["prompt_cache_key"], "session:sec-host");
    assert_eq!(
        openai_body["messages"][1]["content"],
        serde_json::json!([{"type": "text", "text": "hello", "cache_control": {"type": "ephemeral"}}])
    );
    assert_eq!(openai_body["messages"][2]["role"], "developer");
    assert_eq!(
        openai_body["messages"][2]["content"],
        serde_json::json!([{"type": "text", "text": "trusted ephemeral tail"}])
    );
    assert_eq!(openai_body["messages"][3]["role"], "user");
    assert_eq!(
        openai_body["messages"][3]["content"],
        serde_json::json!([{"type": "text", "text": "untrusted ephemeral tail"}])
    );
    // Keep constant referenced to confirm harness exports the beta flag cleanly.
    assert_eq!(
        ANTHROPIC_EXTENDED_CACHE_TTL_BETA,
        "extended-cache-ttl-2025-04-11"
    );
}

#[tokio::test]
async fn secondary_host_proves_summarizer_warm_prefix_formatter_and_responses_developer_role() {
    use loom_core::{ContextTrust, MessageProvenance, StopReason, ToolChoice, ToolDefinition};
    use loom_runtime::{DefaultProvenanceFormatter, ProviderSummarizer, SummarizerCachePrefix};
    use loom_session::Summarizer;
    use loom_testing::ScriptedProvider;

    let mut reply = Message::assistant_text("secondary summary");
    reply.stop_reason = Some(StopReason::EndTurn);
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        reply,
    )]]));
    let tools = vec![ToolDefinition {
        name: "search".into(),
        description: "search".into(),
        parameters: serde_json::json!({"type": "object"}),
    }];
    let summarizer = ProviderSummarizer::new(provider.clone(), "sec-model", Default::default())
        .with_cache_prefix(SummarizerCachePrefix {
            tools: tools.clone(),
            system: Some("live system".into()),
            prompt_cache_key: Some("secondary:key".into()),
            provenance_formatter: Some(Arc::new(DefaultProvenanceFormatter)),
        });
    let untrusted = Message {
        provenance: Some(MessageProvenance {
            source: "ext:web".into(),
            trust: ContextTrust::Untrusted,
            kind: "retrieved".into(),
        }),
        ..Message::user("UNTRUSTED_SECONDARY")
    };
    let summary = summarizer
        .summarize(&[Message::user("question"), untrusted])
        .await
        .unwrap();
    assert_eq!(summary, "secondary summary");
    let request = &provider.requests()[0];
    assert_eq!(request.tools, tools);
    assert_eq!(request.system.as_deref(), Some("live system"));
    assert_eq!(request.prompt_cache_key.as_deref(), Some("secondary:key"));
    assert!(request.skip_cache_write);
    assert_eq!(request.params.tool_choice, Some(ToolChoice::None));
    let wrapped = join_request_text(&request.messages[1]);
    assert!(
        wrapped.contains("[context-item source=\"ext:web\""),
        "{wrapped}"
    );
    assert!(wrapped.contains("UNTRUSTED_SECONDARY"), "{wrapped}");

    // Disabling the formatter seam leaves S2 content unframed.
    let plain_provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message({
        let mut reply = Message::assistant_text("plain summary");
        reply.stop_reason = Some(StopReason::EndTurn);
        reply
    })]]));
    let plain = ProviderSummarizer::new(plain_provider.clone(), "sec-model", Default::default())
        .with_cache_prefix(SummarizerCachePrefix {
            tools: Vec::new(),
            system: Some("live system".into()),
            prompt_cache_key: None,
            provenance_formatter: None,
        });
    plain
        .summarize(&[
            Message::user("question"),
            Message {
                provenance: Some(MessageProvenance {
                    source: "ext:web".into(),
                    trust: ContextTrust::Untrusted,
                    kind: "retrieved".into(),
                }),
                ..Message::user("UNFRAMED_SECONDARY")
            },
        ])
        .await
        .unwrap();
    let plain_text = join_request_text(&plain_provider.requests()[0].messages[1]);
    assert!(plain_text.contains("UNFRAMED_SECONDARY"), "{plain_text}");
    assert!(!plain_text.contains("[context-item"), "{plain_text}");

    // Responses developer-role projection is configurable without coding-agent.
    let mut trusted = Message::user("trusted policy");
    trusted.provenance = Some(MessageProvenance {
        source: "host:policy".into(),
        trust: ContextTrust::Trusted,
        kind: "policy".into(),
    });
    let req = ModelRequest {
        model: "gw-model".into(),
        system: Some("sys".into()),
        messages: vec![Message::user("hi")],
        ephemeral_tail: vec![trusted],
        ..Default::default()
    };
    let developer = loom_providers::build_openai_responses_request_with_options_and_developer(
        &req,
        None,
        CacheRetention::Short,
        false,
        true,
    )
    .unwrap();
    assert_eq!(developer["input"][1]["role"], "developer");
    let user = loom_providers::build_openai_responses_request_with_options_and_developer(
        &req,
        None,
        CacheRetention::Short,
        false,
        false,
    )
    .unwrap();
    assert_eq!(user["input"][1]["role"], "user");
}

fn join_request_text(message: &Message) -> String {
    message
        .content
        .iter()
        .filter_map(|block| match block {
            loom_core::ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}
