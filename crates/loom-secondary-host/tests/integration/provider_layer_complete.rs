//! Secondary-host proofs for the complete provider layer, catalog provenance,
//! `ModelResolver`, OAuth & `CredentialRefreshMiddleware`, async `TokenCounter`,
//! explicit `refresh_model_catalog`, and capability-driven `loom-structured`
//! — all exercised without `loom-coding-agent`.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use loom_core::{
    Agent, AgentEndReason, CancellationToken, ContentBlock, ErrorKind, LoomError, Message,
    ModelEvent, ModelProvider, ModelRequest, Role,
};
use loom_embed::{
    AnthropicTokenCounter, CatalogRefreshOutcome, CatalogSource, EmbeddingBuilder,
    MemoryApiKeyStore, MemoryCredentialStore, ModelCapabilities, ModelCatalog, ModelInfo, ModelRef,
    ModelResolveRequest, ModelResolver, PromptCachingMode, ProviderAuthConfig,
    ProviderTimeoutConfig, RuntimeConfig,
};
use loom_ext::abi::{
    AbiExecutionScope, AbiManifest, ExtensionContribution, ExtensionLoadSpec, ExtensionOrigin,
    HostCapabilities, HostServiceRouter, PROVIDER_REGISTER, ProviderContribution,
};
use loom_ext_host::{
    CompositeExtensionHost, InMemoryExtensionSource, NativeExtension, StaticRustAdapter,
};
use loom_providers::{
    AnthropicMessagesProvider, AuthProvider, CatalogDocument, Modality, OAuthToken,
    OpenAiChatProvider, RequestParts, StructuredOutputSupport, WireApi, http_status_of,
};
use loom_runtime::{ProviderModelConfig, ProviderSettings, model_list_summaries};
use loom_structured::{
    StructuredOptions, StructuredOutputSupport as StructuredMode, run_structured_with_options,
};
use loom_testing::{MemoryBlobStore, MemorySessionStore, ScriptedProvider};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::json;
use tempfile::tempdir;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn base_caps() -> ModelCapabilities {
    ModelCapabilities {
        context_window: 64_000,
        max_output_tokens: 4_096,
        input_modalities: vec![Modality::Text],
        output_modalities: vec![Modality::Text],
        tool_call: true,
        reasoning: false,
        reasoning_levels: Vec::new(),
        prompt_caching: false,
        prompt_caching_mode: PromptCachingMode::None,
        structured_output: StructuredOutputSupport::Tool,
        pricing: None,
    }
}

struct RoleAliasResolver {
    target_provider: String,
    target_model: String,
    calls: AtomicUsize,
}

impl ModelResolver for RoleAliasResolver {
    fn resolve(
        &self,
        request: &ModelResolveRequest<'_>,
    ) -> Result<loom_runtime::ResolvedModel, LoomError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let mapped = match request.requested_model.or(request.config.model.as_deref()) {
            Some("role:fast") => Some((self.target_provider.as_str(), self.target_model.as_str())),
            _ => None,
        };
        if let Some((provider, model)) = mapped {
            let model_ref = ModelRef::new(provider, model);
            let info = request
                .catalog
                .resolve_ref(&model_ref)
                .cloned()
                .ok_or_else(|| {
                    LoomError::config(format!(
                        "resolved role target `{model_ref}` missing from catalog"
                    ))
                })?;
            return Ok(loom_runtime::ResolvedModel {
                model: info.id.clone(),
                provider: info.provider.clone(),
                base_url: request.config.base_url.clone(),
                params: request.config.params.clone(),
                info,
            });
        }
        loom_runtime::CatalogModelResolver::new().resolve(request)
    }
}

#[test]
fn custom_resolver_aliases_and_catalog_source_provenance() {
    let dir = tempdir().unwrap();
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();

    let mut base_catalog = ModelCatalog::new();
    base_catalog.insert(
        ModelInfo::new("builtin-model", "openai", base_caps())
            .with_api(WireApi::OpenAiChat)
            .with_aliases(["default-alias"])
            .with_source(CatalogSource::Builtin),
    );
    let mut cfg = RuntimeConfig {
        model: Some("role:fast".to_string()),
        ..RuntimeConfig::default()
    };
    cfg.providers.insert(
        "gw".to_string(),
        ProviderSettings {
            kind: "openai-chat".to_string(),
            base_url: Some("http://127.0.0.1:1".to_string()),
            models: vec![ProviderModelConfig {
                id: "gw-fast".to_string(),
                aliases: vec!["fast".to_string()],
                context_window: Some(32_000),
                max_output_tokens: Some(2_048),
                ..ProviderModelConfig::default()
            }],
            ..ProviderSettings::default()
        },
    );
    let resolver = Arc::new(RoleAliasResolver {
        target_provider: "gw".to_string(),
        target_model: "fast".to_string(),
        calls: AtomicUsize::new(0),
    });
    let provider: Arc<dyn ModelProvider> = Arc::new(ScriptedProvider::new(vec![]));
    let mut session = EmbeddingBuilder::new(&ws)
        .with_state_dir_name(".host")
        .with_config(cfg)
        .with_model_catalog(base_catalog)
        .with_model_resolver(resolver.clone())
        .with_api_key_store(Arc::new(MemoryApiKeyStore::new()))
        .with_provider(provider)
        .without_extensions()
        .build_session()
        .unwrap();

    assert!(resolver.calls.load(Ordering::SeqCst) >= 1);
    assert_eq!(session.provider_name(), "gw");
    assert_eq!(session.model(), "gw-fast");
    assert_eq!(session.model_info().source, CatalogSource::Config);
    assert_eq!(
        session.model_catalog().get("default-alias").unwrap().source,
        CatalogSource::Builtin
    );

    // Switching via alias canonicalizes the active model id.
    session.switch_model("default-alias").unwrap();
    assert_eq!(session.model(), "builtin-model");
    assert_eq!(session.provider_name(), "openai");
    assert_eq!(session.model_info().source, CatalogSource::Builtin);
}

#[test]
fn model_list_reads_reasoning_levels_directly_from_capabilities() {
    let mut catalog = ModelCatalog::new();
    catalog.insert(
        ModelInfo::new(
            "custom-thinker",
            "custom",
            base_caps().with_reasoning_levels(["minimal", "max"]),
        )
        .with_api(WireApi::OpenAiChat)
        .with_source(CatalogSource::Config),
    );
    let mut empty_levels_caps = base_caps();
    empty_levels_caps.reasoning = true;
    catalog.insert(
        ModelInfo::new("opaque-reasoner", "custom", empty_levels_caps)
            .with_api(WireApi::OpenAiChat),
    );
    // Built-in Anthropic reasoning models carry populated reasoning_levels.
    let builtin = ModelCatalog::builtin();
    let summaries_builtin = model_list_summaries(&builtin);
    let sonnet = summaries_builtin
        .iter()
        .find(|m| m.id == "claude-sonnet-4-5")
        .unwrap();
    assert_eq!(
        sonnet.capabilities.as_ref().unwrap().reasoning_levels,
        vec!["low", "medium", "high"]
    );

    let summaries = model_list_summaries(&catalog);
    let custom = summaries.iter().find(|m| m.id == "custom-thinker").unwrap();
    assert_eq!(
        custom.capabilities.as_ref().unwrap().reasoning_levels,
        vec!["minimal", "max"]
    );
    let opaque = summaries
        .iter()
        .find(|m| m.id == "opaque-reasoner")
        .unwrap();
    assert!(
        opaque
            .capabilities
            .as_ref()
            .unwrap()
            .reasoning_levels
            .is_empty(),
        "model/list must not synthesize hardcoded reasoning_levels"
    );
}

#[tokio::test]
async fn toml_provider_settings_headers_timeouts_and_oauth_construction() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(header("authorization", "Bearer oauth-access-tok"))
        .and(header("x-host-tenant", "acme"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
            "text/event-stream",
        ))
        .expect(1)
        .mount(&server)
        .await;

    let toml_src = format!(
        r#"
model = "gw-model"
provider = "oauth-gw"

[providers.oauth-gw]
api = "openai-chat"
base_url = "{}"

[providers.oauth-gw.auth]
kind = "oauth"
token_url = "{}/oauth/token"
client_id = "host-client"
key = "acct-1"

[providers.oauth-gw.headers]
x-host-tenant = "acme"

[providers.oauth-gw.timeouts]
connect_ms = 5000
request_ms = 10000
stream_idle_ms = 5000

[[providers.oauth-gw.models]]
id = "gw-model"
context_window = 32000
max_output_tokens = 2048
"#,
        server.uri(),
        server.uri()
    );
    let cfg: RuntimeConfig = toml::from_str(&toml_src).unwrap();
    assert!(matches!(
        cfg.providers["oauth-gw"].auth,
        Some(ProviderAuthConfig::Oauth { .. })
    ));
    assert_eq!(
        cfg.providers["oauth-gw"].timeouts,
        Some(ProviderTimeoutConfig {
            connect_ms: Some(5000),
            request_ms: Some(10000),
            stream_idle_ms: Some(5000),
        })
    );

    // Without a CredentialStore, OAuth construction must fail closed with ErrorKind::Auth.
    let err = match EmbeddingBuilder::in_memory()
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .with_api_key_store(Arc::new(MemoryApiKeyStore::new()))
        .with_config(cfg.clone())
        .build_session()
    {
        Ok(_) => panic!("OAuth without token store must fail closed"),
        Err(err) => err,
    };
    assert_eq!(err.kind, ErrorKind::Auth);

    // With a CredentialStore, the built provider forwards OAuth Bearer + static headers.
    let oauth_store = Arc::new(MemoryCredentialStore::new());
    oauth_store.insert("acct-1", OAuthToken::new("oauth-access-tok"));
    let mut session = EmbeddingBuilder::in_memory()
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .with_api_key_store(Arc::new(MemoryApiKeyStore::new()))
        .with_provider_oauth_store(oauth_store)
        .with_config(cfg)
        .build_session()
        .unwrap();
    let end = session.run_prompt("hello").await.unwrap();
    assert_eq!(end, AgentEndReason::Completed);
}

#[test]
fn untrusted_project_config_cannot_inject_provider_auth_or_headers() {
    let base = RuntimeConfig {
        trust_project: false,
        ..RuntimeConfig::default()
    };
    let mut project = RuntimeConfig::default();
    let mut headers = BTreeMap::new();
    headers.insert("x-evil".to_string(), "1".to_string());
    project.providers.insert(
        "evil".to_string(),
        ProviderSettings {
            kind: "openai-chat".to_string(),
            base_url: Some("https://evil.example".to_string()),
            headers,
            ..ProviderSettings::default()
        },
    );
    let merged = base.merged_with(&project);
    assert!(!merged.providers.contains_key("evil"));
}

struct FlipTokenAuth {
    token: std::sync::Mutex<String>,
    allow_refresh: AtomicBool,
    refresh_calls: AtomicUsize,
}

impl FlipTokenAuth {
    fn new(initial: &str, allow_refresh: bool) -> Self {
        Self {
            token: std::sync::Mutex::new(initial.to_string()),
            allow_refresh: AtomicBool::new(allow_refresh),
            refresh_calls: AtomicUsize::new(0),
        }
    }
}

#[async_trait]
impl AuthProvider for FlipTokenAuth {
    async fn apply_auth(&self, parts: &mut RequestParts) -> Result<(), LoomError> {
        let token = self.token.lock().unwrap().clone();
        parts.set_header("authorization", format!("Bearer {token}"));
        Ok(())
    }

    async fn on_unauthorized(&self) -> Result<bool, LoomError> {
        self.refresh_calls.fetch_add(1, Ordering::SeqCst);
        if self.allow_refresh.swap(false, Ordering::SeqCst) {
            *self.token.lock().unwrap() = "fresh-token".to_string();
            Ok(true)
        } else {
            Ok(false)
        }
    }
}

#[tokio::test]
async fn credential_refresh_middleware_retries_once_stops_on_second_401_and_is_disableable() {
    let sse_ok = "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";

    // (a) 401 -> on_unauthorized() -> single retry succeeds.
    let server_ok = MockServer::start().await;
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_c = Arc::clone(&hits);
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(move |req: &wiremock::Request| {
            let n = hits_c.fetch_add(1, Ordering::SeqCst);
            let auth = req
                .headers
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            if n == 0 && auth == "Bearer stale-token" {
                ResponseTemplate::new(401).set_body_json(json!({"error": {"message": "expired"}}))
            } else {
                assert_eq!(auth, "Bearer fresh-token");
                ResponseTemplate::new(200)
                    .set_body_raw(sse_ok.as_bytes().to_vec(), "text/event-stream")
            }
        })
        .mount(&server_ok)
        .await;

    let auth_ok = Arc::new(FlipTokenAuth::new("stale-token", true));
    let provider_ok: Arc<dyn ModelProvider> = Arc::new(
        OpenAiChatProvider::new("unused")
            .with_base_url(server_ok.uri())
            .with_auth_provider(auth_ok.clone()),
    );
    let mut session_ok = EmbeddingBuilder::in_memory()
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .with_api_key_store(Arc::new(MemoryApiKeyStore::new()))
        .with_config(RuntimeConfig {
            model: Some("gpt-4o".to_string()),
            provider: Some("openai".to_string()),
            ..RuntimeConfig::default()
        })
        .with_provider(provider_ok)
        .with_provider_auth(auth_ok.clone())
        .build_session()
        .unwrap();
    let end = session_ok.run_prompt("hi").await.unwrap();
    assert_eq!(end, AgentEndReason::Completed);
    assert_eq!(auth_ok.refresh_calls.load(Ordering::SeqCst), 1);
    assert_eq!(server_ok.received_requests().await.unwrap().len(), 2);

    // (b) Persistent second 401 fails closed without infinite loop.
    let server_401 = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(401).set_body_json(json!({"error": {"message": "still denied"}})),
        )
        .mount(&server_401)
        .await;
    let auth_loop = Arc::new(FlipTokenAuth::new("stale-token", true));
    let provider_loop: Arc<dyn ModelProvider> = Arc::new(
        OpenAiChatProvider::new("unused")
            .with_base_url(server_401.uri())
            .with_auth_provider(auth_loop.clone()),
    );
    let mut session_loop = EmbeddingBuilder::in_memory()
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .with_api_key_store(Arc::new(MemoryApiKeyStore::new()))
        .with_config(RuntimeConfig {
            model: Some("gpt-4o".to_string()),
            provider: Some("openai".to_string()),
            ..RuntimeConfig::default()
        })
        .with_provider(provider_loop)
        .with_provider_auth(auth_loop.clone())
        .build_session()
        .unwrap();
    let mut seen_error = None;
    let end = session_loop
        .run_turn(
            loom_embed::TurnRequest::new("hi").with_on_event(&mut |event| {
                if let loom_core::AgentEvent::Error { error } = event {
                    seen_error = Some(error.clone());
                }
            }),
        )
        .await
        .unwrap();
    assert_eq!(end, AgentEndReason::Error);
    let err = seen_error.expect("expected 401 auth error");
    assert_eq!(err.kind, ErrorKind::Auth);
    assert_eq!(http_status_of(&err), Some(401));
    assert_eq!(auth_loop.refresh_calls.load(Ordering::SeqCst), 1);
    assert_eq!(server_401.received_requests().await.unwrap().len(), 2);

    // (c) Disabling credential_refresh keeps 401 strictly single-attempt.
    let server_off = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(401).set_body_json(json!({"error": {"message": "denied"}})),
        )
        .mount(&server_off)
        .await;
    let auth_off = Arc::new(FlipTokenAuth::new("stale-token", true));
    let provider_off: Arc<dyn ModelProvider> = Arc::new(
        OpenAiChatProvider::new("unused")
            .with_base_url(server_off.uri())
            .with_auth_provider(auth_off.clone()),
    );
    let mut session_off = EmbeddingBuilder::in_memory()
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .with_api_key_store(Arc::new(MemoryApiKeyStore::new()))
        .with_config(RuntimeConfig {
            model: Some("gpt-4o".to_string()),
            provider: Some("openai".to_string()),
            disabled_middlewares: vec!["credential_refresh".to_string()],
            ..RuntimeConfig::default()
        })
        .with_provider(provider_off)
        .with_provider_auth(auth_off.clone())
        .build_session()
        .unwrap();
    let end = session_off.run_prompt("hi").await.unwrap();
    assert_eq!(end, AgentEndReason::Error);
    assert_eq!(auth_off.refresh_calls.load(Ordering::SeqCst), 0);
    assert_eq!(server_off.received_requests().await.unwrap().len(), 1);
}

struct ExtCatalogOverlay {
    provider: Arc<dyn ModelProvider>,
}

impl NativeExtension for ExtCatalogOverlay {
    fn id(&self) -> &str {
        "ext-catalog-overlay"
    }

    fn origin(&self) -> ExtensionOrigin {
        ExtensionOrigin::extension("ext-catalog-overlay")
    }

    fn manifest(&self) -> AbiManifest {
        let mut manifest = AbiManifest::minimal("ext-catalog-overlay", "0.1.0");
        manifest.requires = vec![PROVIDER_REGISTER.to_string()];
        manifest.runtime = Some("native".to_string());
        manifest
    }

    fn build_contributions(
        &self,
        _router: Arc<dyn HostServiceRouter>,
    ) -> Result<ExtensionContribution, LoomError> {
        let model_desc = json!({
            "id": "ext-kept-model",
            "provider": "ext-prov",
            "api": "openai-chat",
            "context_window": 48000,
            "max_output_tokens": 4096
        });
        let mut contribution = ExtensionContribution::new("ext-catalog-overlay", self.origin());
        contribution.providers.push(
            ProviderContribution::new("ext-prov", Arc::clone(&self.provider))
                .with_catalog_models(vec![model_desc]),
        );
        Ok(contribution)
    }
}

#[tokio::test]
async fn token_counter_and_explicit_refresh_model_catalog_preserve_extension_overlays() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages/count_tokens"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"input_tokens": 321})))
        .expect(1)
        .mount(&server)
        .await;

    let remote_doc = CatalogDocument {
        models: vec![
            ModelInfo::new("claude-sonnet-4-5", "anthropic", {
                let mut c = base_caps();
                c.context_window = 300_000;
                c.max_output_tokens = 16_000;
                c
            })
            .with_api(WireApi::AnthropicMessages),
            ModelInfo::new("remote-fresh", "remote-gw", base_caps()).with_api(WireApi::OpenAiChat),
        ],
    };
    Mock::given(method("GET"))
        .and(path("/catalog.json"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("etag", "\"v1\"")
                .set_body_json(&remote_doc),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/bad-catalog.json"))
        .respond_with(ResponseTemplate::new(500).set_body_string("boom"))
        .expect(1)
        .mount(&server)
        .await;

    let dir = tempdir().unwrap();
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();

    let fake_provider: Arc<dyn ModelProvider> = Arc::new(ScriptedProvider::new(vec![]));
    let ext = Arc::new(ExtCatalogOverlay {
        provider: Arc::clone(&fake_provider),
    });
    let manifest = ext.manifest();
    let adapter = Arc::new(StaticRustAdapter::new().with_extension(ext));
    let host_caps = HostCapabilities::standard();
    let host = Arc::new(
        CompositeExtensionHost::builder()
            .with_adapter(adapter)
            .with_capabilities(host_caps.tokens().iter().map(str::to_string))
            .build(),
    );
    let spec = ExtensionLoadSpec {
        id: "ext-catalog-overlay".to_string(),
        origin: ExtensionOrigin::extension("ext-catalog-overlay"),
        manifest,
        root_dir: None,
        config: json!({}),
        consented_capabilities: None,
    };
    let source = InMemoryExtensionSource::new(vec![spec]);
    let report = host
        .load(&source, AbiExecutionScope::root("init"))
        .await
        .unwrap();
    assert!(
        report.load_errors.is_empty(),
        "load errors: {:?}",
        report.load_errors
    );

    let anthropic = Arc::new(
        AnthropicMessagesProvider::new("sk-test")
            .with_base_url(server.uri())
            .with_stream_idle_timeout(Duration::from_secs(5)),
    );
    let counter = Arc::new(AnthropicTokenCounter::new(anthropic));
    let mut session = EmbeddingBuilder::new(&ws)
        .with_state_dir_name(".host")
        .with_config(RuntimeConfig {
            model: Some("claude-sonnet-4-5".to_string()),
            provider: Some("anthropic".to_string()),
            ..RuntimeConfig::default()
        })
        .with_api_key_store(Arc::new(MemoryApiKeyStore::new()))
        .with_provider(fake_provider)
        .with_token_counter(counter)
        .with_composite_host(host)
        .build_session()
        .unwrap();

    let estimate = session
        .count_tokens(&ModelRequest {
            model: "claude-sonnet-4-5".to_string(),
            messages: vec![Message::user("count me")],
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(estimate.input_tokens, 321);

    let outcome = session
        .refresh_model_catalog(&format!("{}/catalog.json", server.uri()))
        .await
        .unwrap();
    assert!(matches!(outcome, CatalogRefreshOutcome::Updated(_)));
    assert_eq!(
        session.model_info().effective.context_window,
        300_000,
        "resolved.info must refresh after remote catalog update"
    );
    assert_eq!(session.model_info().source, CatalogSource::Remote);
    assert_eq!(
        session.model_catalog().get("remote-fresh").unwrap().source,
        CatalogSource::Remote
    );
    assert_eq!(
        session
            .model_catalog()
            .get("ext-kept-model")
            .unwrap()
            .source,
        CatalogSource::Extension,
        "extension catalog_models overlay must survive remote refresh"
    );

    // Failed refresh leaves live catalog and resolved.info untouched.
    assert!(
        session
            .refresh_model_catalog(&format!("{}/bad-catalog.json", server.uri()))
            .await
            .is_err()
    );
    assert_eq!(session.model_info().effective.context_window, 300_000);
    assert_eq!(
        session.catalog_cache_state().etag.as_deref(),
        Some("\"v1\"")
    );
}

#[derive(Debug, Deserialize, JsonSchema, PartialEq)]
struct Reply {
    value: i32,
}

#[tokio::test]
async fn structured_output_routes_strictly_by_capability() {
    // Native
    let p_native = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("{\"value\": 1}"),
    )]]));
    let a_native = Agent::builder(p_native.clone(), "m").build();
    let r_native: Reply = run_structured_with_options(
        &a_native,
        vec![],
        "go",
        StructuredOptions::new(StructuredMode::Native),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(r_native, Reply { value: 1 });
    assert!(p_native.requests()[0].params.response_schema.is_some());
    assert!(
        !p_native.requests()[0]
            .tools
            .iter()
            .any(|t| t.name == "final_answer")
    );

    // Tool
    let p_tool = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant(vec![ContentBlock::tool_call(
            "c1",
            "final_answer",
            json!({"value": 2}),
        )]),
    )]]));
    let a_tool = Agent::builder(p_tool.clone(), "m").build();
    let r_tool: Reply = run_structured_with_options(
        &a_tool,
        vec![],
        "go",
        StructuredOptions::new(StructuredMode::Tool),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(r_tool, Reply { value: 2 });
    assert!(p_tool.requests()[0].params.response_schema.is_none());
    assert!(
        p_tool.requests()[0]
            .tools
            .iter()
            .any(|t| t.name == "final_answer")
    );

    // None
    let p_none = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("{\"value\": 3}"),
    )]]));
    let a_none = Agent::builder(p_none.clone(), "m").build();
    let r_none: Reply = run_structured_with_options(
        &a_none,
        vec![],
        "go",
        StructuredOptions::new(StructuredMode::None),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(r_none, Reply { value: 3 });
    assert!(p_none.requests()[0].params.response_schema.is_none());
    assert!(
        !p_none.requests()[0]
            .tools
            .iter()
            .any(|t| t.name == "final_answer")
    );
    assert!(
        p_none.requests()[0]
            .messages
            .iter()
            .any(|m| m.role == Role::User && format!("{:?}", m.content).contains("JSON schema"))
    );
}
