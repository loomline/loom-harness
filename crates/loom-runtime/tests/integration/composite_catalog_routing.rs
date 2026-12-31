use std::io::{ErrorKind as IoErrorKind, Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures::StreamExt;
#[cfg(feature = "app-server")]
use loom_app_server::SessionBackend;
use loom_core::{
    CancellationToken, ErrorKind, Hook, LoomError, Message, ModelAttemptContext, ModelEvent,
    ModelParams, ModelRequest, ModelSelectionAction, ModelSelectionContext,
};
use loom_providers::{
    MemoryApiKeyStore, Modality, ModelCapabilities, ModelCatalog, ModelInfo,
    StructuredOutputSupport, WireApi,
};
#[cfg(feature = "app-server")]
use loom_runtime::RuntimeSessionBackend;
use loom_runtime::{
    EnvKeys, ModelOverride, ProviderBuildRequest, ProviderSettings, RuntimeConfig, RuntimeHooks,
    RuntimeSession, SessionOptions, SessionPaths, apply_persisted_model, build_catalog,
    build_provider, lookup_model_for_provider, no_env, resolve_definition_model, resolve_model,
    resolve_requested_model, try_build_catalog,
};
use loom_session::{EntryKind, SessionStore};
use loom_testing::{MemoryBlobStore, MemorySessionStore};
use serde_json::Value;

const RESPONSES_SSE: &str = "event: response.output_text.delta\n\
data: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"delta\":\"ok\"}\n\n\
event: response.completed\n\
data: {\"type\":\"response.completed\",\"response\":{\"output\":[{\"type\":\"message\",\"content\":[{\"type\":\"output_text\",\"text\":\"ok\"}]}],\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}}\n\n";

const CHAT_SSE: &str = "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":1}}\n\n\
data: [DONE]\n\n";

#[derive(Debug, Clone)]
struct CapturedHttpRequest {
    request_line: String,
    body: String,
}

fn spawn_single_http_server(
    expected_path: &'static str,
    sse_body: &'static str,
) -> (
    String,
    Arc<Mutex<Vec<CapturedHttpRequest>>>,
    thread::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback test server");
    listener
        .set_nonblocking(true)
        .expect("configure nonblocking listener");
    let addr = listener.local_addr().unwrap();
    let captured = Arc::new(Mutex::new(Vec::new()));
    let captured_bg = Arc::clone(&captured);

    let handle = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(error) if error.kind() == IoErrorKind::WouldBlock => {
                    if Instant::now() >= deadline {
                        return;
                    }
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => return,
            }
        };
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
        let mut raw = Vec::new();
        let mut buf = [0u8; 4096];
        let mut header_end = None;
        let mut content_length = 0usize;

        while let Ok(n) = stream.read(&mut buf) {
            if n == 0 {
                break;
            }
            raw.extend_from_slice(&buf[..n]);
            if header_end.is_none()
                && let Some(pos) = raw.windows(4).position(|window| window == b"\r\n\r\n")
            {
                let end = pos + 4;
                header_end = Some(end);
                let headers = String::from_utf8_lossy(&raw[..pos]);
                for line in headers.lines() {
                    if let Some((name, value)) = line.split_once(':')
                        && name.trim().eq_ignore_ascii_case("content-length")
                    {
                        content_length = value.trim().parse().unwrap_or(0);
                    }
                }
            }
            if let Some(end) = header_end
                && raw.len() >= end + content_length
            {
                break;
            }
        }

        let end = header_end.unwrap_or(raw.len());
        let header_str = String::from_utf8_lossy(&raw[..end]);
        let request_line = header_str.lines().next().unwrap_or("").to_string();
        let body = String::from_utf8_lossy(&raw[end..]).to_string();
        captured_bg.lock().unwrap().push(CapturedHttpRequest {
            request_line: request_line.clone(),
            body,
        });

        let expected_prefix = format!("POST {expected_path} ");
        let response = if request_line.starts_with(&expected_prefix) {
            format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{sse_body}",
                sse_body.len()
            )
        } else {
            let err = format!("{{\"error\":{{\"message\":\"unexpected path: {request_line}\"}}}}");
            format!(
                "HTTP/1.1 404 Not Found\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{err}",
                err.len()
            )
        };
        let _ = stream.write_all(response.as_bytes());
        let _ = stream.flush();
    });

    (format!("http://{addr}"), captured, handle)
}

fn minimal_request(model: &str) -> ModelRequest {
    ModelRequest {
        model: model.into(),
        system: None,
        messages: vec![Message::user("hello")],
        tools: Vec::new(),
        params: ModelParams::default(),
        attempt: ModelAttemptContext::from_cancel(CancellationToken::new()),
        ..Default::default()
    }
}

#[tokio::test]
async fn explicit_openai_responses_provider_with_builtin_gpt4o_routes_to_responses() {
    let (base_url, captured, handle) = spawn_single_http_server("/responses", RESPONSES_SSE);
    let config = RuntimeConfig {
        provider: Some("openai-responses".into()),
        model: Some("gpt-4o".into()),
        base_url: Some(base_url),
        ..Default::default()
    };
    let catalog = build_catalog(&config);
    let keys = EnvKeys::new("HOST_MODEL", "HOST_PROVIDER", "HOST_BASE_URL");
    let resolved = resolve_model(&config, &catalog, &keys, "unused", &no_env).unwrap();

    assert_eq!(resolved.provider, "openai-responses");
    assert_eq!(resolved.model, "gpt-4o");
    assert_eq!(resolved.info.provider, "openai-responses");
    assert_eq!(resolved.info.api, Some(WireApi::OpenAiResponses));

    let api_keys = MemoryApiKeyStore::new();
    api_keys.insert("OPENAI_API_KEY", "test-key");
    let provider = build_provider(
        &config,
        &resolved,
        ProviderBuildRequest::from_keys(&api_keys),
    )
    .unwrap();
    let events: Vec<ModelEvent> = provider
        .stream(minimal_request(&resolved.model))
        .collect()
        .await;
    handle.join().unwrap();

    assert!(
        events
            .iter()
            .any(|event| matches!(event, ModelEvent::Message(_))),
        "expected assistant message from /responses, got {events:?}"
    );
    let requests = captured.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert!(
        requests[0].request_line.starts_with("POST /responses "),
        "unexpected route: {}",
        requests[0].request_line
    );
    let payload: Value = serde_json::from_str(&requests[0].body).unwrap();
    assert_eq!(payload["model"], "gpt-4o");
}

#[tokio::test]
async fn explicit_openai_chat_provider_with_builtin_gpt4o_routes_to_chat_completions() {
    let (base_url, captured, handle) = spawn_single_http_server("/chat/completions", CHAT_SSE);
    let config = RuntimeConfig {
        provider: Some("openai".into()),
        model: Some("gpt-4o".into()),
        base_url: Some(base_url),
        ..Default::default()
    };
    let catalog = build_catalog(&config);
    let keys = EnvKeys::new("HOST_MODEL", "HOST_PROVIDER", "HOST_BASE_URL");
    let resolved = resolve_model(&config, &catalog, &keys, "unused", &no_env).unwrap();

    assert_eq!(resolved.provider, "openai");
    assert_eq!(resolved.model, "gpt-4o");
    assert_eq!(resolved.info.provider, "openai");
    assert_eq!(resolved.info.api, Some(WireApi::OpenAiChat));

    let api_keys = MemoryApiKeyStore::new();
    api_keys.insert("OPENAI_API_KEY", "test-key");
    let provider = build_provider(
        &config,
        &resolved,
        ProviderBuildRequest::from_keys(&api_keys),
    )
    .unwrap();
    let events: Vec<ModelEvent> = provider
        .stream(minimal_request(&resolved.model))
        .collect()
        .await;
    handle.join().unwrap();

    assert!(
        events
            .iter()
            .any(|event| matches!(event, ModelEvent::Message(_))),
        "expected assistant message from /chat/completions, got {events:?}"
    );
    let requests = captured.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert!(
        requests[0]
            .request_line
            .starts_with("POST /chat/completions "),
        "unexpected route: {}",
        requests[0].request_line
    );
}

#[tokio::test]
async fn prefixed_openai_responses_model_resolves_and_routes_to_responses() {
    let (base_url, captured, handle) = spawn_single_http_server("/responses", RESPONSES_SSE);
    let config = RuntimeConfig {
        model: Some("openai-responses/gpt-4o".into()),
        base_url: Some(base_url),
        ..Default::default()
    };
    let catalog = build_catalog(&config);
    let keys = EnvKeys::new("HOST_MODEL", "HOST_PROVIDER", "HOST_BASE_URL");
    let resolved = resolve_model(&config, &catalog, &keys, "unused", &no_env).unwrap();

    assert_eq!(resolved.provider, "openai-responses");
    assert_eq!(resolved.model, "gpt-4o");
    assert_eq!(resolved.info.provider, "openai-responses");
    assert_eq!(resolved.info.api, Some(WireApi::OpenAiResponses));

    let api_keys = MemoryApiKeyStore::new();
    api_keys.insert("OPENAI_API_KEY", "test-key");
    let provider = build_provider(
        &config,
        &resolved,
        ProviderBuildRequest::from_keys(&api_keys),
    )
    .unwrap();
    let events: Vec<ModelEvent> = provider
        .stream(minimal_request(&resolved.model))
        .collect()
        .await;
    handle.join().unwrap();
    assert!(
        events
            .iter()
            .any(|event| matches!(event, ModelEvent::Message(_))),
        "expected assistant message from /responses, got {events:?}"
    );
    let requests = captured.lock().unwrap();
    assert!(requests[0].request_line.starts_with("POST /responses "));
    let payload: Value = serde_json::from_str(&requests[0].body).unwrap();
    assert_eq!(payload["model"], "gpt-4o");

    // Requested model with provider prefix resolves cleanly and rejects wrong provider.
    let mut req_config = RuntimeConfig::default();
    let requested = resolve_requested_model(
        &mut req_config,
        &catalog,
        &keys,
        "unused",
        Some("openai-responses/gpt-4o"),
        &no_env,
    )
    .unwrap();
    assert_eq!(requested.provider, "openai-responses");
    assert_eq!(requested.model, "gpt-4o");
    assert_eq!(requested.info.api, Some(WireApi::OpenAiResponses));
    assert_eq!(req_config.model.as_deref(), Some("gpt-4o"));
    assert_eq!(req_config.provider.as_deref(), Some("openai-responses"));

    let mut invalid_config = RuntimeConfig {
        model: Some("gpt-4o".into()),
        provider: Some("openai".into()),
        ..Default::default()
    };
    let error = resolve_requested_model(
        &mut invalid_config,
        &catalog,
        &keys,
        "unused",
        Some("anthropic/gpt-4o"),
        &no_env,
    )
    .unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert_eq!(invalid_config.model.as_deref(), Some("gpt-4o"));
    assert_eq!(invalid_config.provider.as_deref(), Some("openai"));

    // Definition model resolution accepts prefixed and parent-inherited openai-responses/gpt-4o.
    let def_prefixed =
        resolve_definition_model(&config, &catalog, "anthropic", "openai-responses/gpt-4o")
            .unwrap();
    assert_eq!(def_prefixed.provider, "openai-responses");
    assert_eq!(def_prefixed.model, "gpt-4o");
    assert_eq!(def_prefixed.info.provider, "openai-responses");
    assert_eq!(def_prefixed.info.api, Some(WireApi::OpenAiResponses));

    let def_inherited =
        resolve_definition_model(&config, &catalog, "openai-responses", "gpt-4o").unwrap();
    assert_eq!(def_inherited.provider, "openai-responses");
    assert_eq!(def_inherited.info.api, Some(WireApi::OpenAiResponses));

    let def_bad =
        resolve_definition_model(&config, &catalog, "anthropic", "anthropic/gpt-4o").unwrap_err();
    assert!(def_bad.message.contains("belongs to provider"), "{def_bad}");
}

#[test]
fn config_model_overrides_and_virtual_models_preserve_composite_keys() {
    // Provider-scoped override via provider field leaves sibling untouched.
    let mut scoped_config = RuntimeConfig::default();
    scoped_config.models.insert(
        "gpt-4o".into(),
        ModelOverride {
            provider: Some("openai-responses".into()),
            context_window: Some(64_000),
            ..Default::default()
        },
    );
    let catalog = try_build_catalog(&scoped_config).unwrap();
    let chat = catalog
        .get_by_key(&WireApi::OpenAiChat, Some("openai"), "gpt-4o")
        .unwrap();
    let responses = catalog
        .get_by_key(
            &WireApi::OpenAiResponses,
            Some("openai-responses"),
            "gpt-4o",
        )
        .unwrap();
    assert_eq!(chat.effective.context_window, 128_000);
    assert_eq!(responses.effective.context_window, 64_000);

    // Prefixed override key `[models."openai-responses/gpt-4o"]` leaves sibling untouched.
    let mut prefixed_override_config = RuntimeConfig::default();
    prefixed_override_config.models.insert(
        "openai-responses/gpt-4o".into(),
        ModelOverride {
            context_window: Some(48_000),
            ..Default::default()
        },
    );
    let catalog = try_build_catalog(&prefixed_override_config).unwrap();
    assert_eq!(
        catalog
            .get_by_key(&WireApi::OpenAiChat, Some("openai"), "gpt-4o")
            .unwrap()
            .effective
            .context_window,
        128_000
    );
    assert_eq!(
        catalog
            .get_by_key(
                &WireApi::OpenAiResponses,
                Some("openai-responses"),
                "gpt-4o"
            )
            .unwrap()
            .effective
            .context_window,
        48_000
    );

    // Unscoped override `[models."gpt-4o"]` applies to both protocol entries without clobbering api.
    let mut unscoped = RuntimeConfig::default();
    unscoped.models.insert(
        "gpt-4o".into(),
        ModelOverride {
            context_window: Some(32_000),
            ..Default::default()
        },
    );
    let catalog = try_build_catalog(&unscoped).unwrap();
    assert_eq!(
        catalog
            .get_by_key(&WireApi::OpenAiChat, Some("openai"), "gpt-4o")
            .unwrap()
            .effective
            .context_window,
        32_000
    );
    assert_eq!(
        catalog
            .get_by_key(
                &WireApi::OpenAiResponses,
                Some("openai-responses"),
                "gpt-4o"
            )
            .unwrap()
            .effective
            .context_window,
        32_000
    );

    // Virtual model inheriting prefixed base_model + custom provider sharing `gpt-4o` id.
    let mut virtual_config = RuntimeConfig::default();
    virtual_config.providers.insert(
        "gw".into(),
        ProviderSettings {
            kind: String::new(),
            api: Some("openai-responses".into()),
            base_url: Some("https://gw.example/v1".into()),
            ..Default::default()
        },
    );
    virtual_config.models.insert(
        "resp-alias".into(),
        ModelOverride {
            base_model: Some("openai-responses/gpt-4o".into()),
            context_window: Some(96_000),
            ..Default::default()
        },
    );
    virtual_config.models.insert(
        "gpt-4o".into(),
        ModelOverride {
            provider: Some("gw".into()),
            context_window: Some(50_000),
            ..Default::default()
        },
    );
    let catalog = try_build_catalog(&virtual_config).unwrap();
    let alias = catalog
        .get_by_key(
            &WireApi::OpenAiResponses,
            Some("openai-responses"),
            "resp-alias",
        )
        .expect("resp-alias must keep openai-responses composite key");
    assert_eq!(alias.effective.context_window, 96_000);

    let gw_model = catalog
        .get_by_key(&WireApi::OpenAiResponses, Some("gw"), "gpt-4o")
        .expect("gw/gpt-4o must coexist with builtin entries");
    assert_eq!(gw_model.effective.context_window, 50_000);
    assert!(
        catalog
            .get_by_key(&WireApi::OpenAiChat, Some("openai"), "gpt-4o")
            .is_some()
    );
    assert!(
        catalog
            .get_by_key(
                &WireApi::OpenAiResponses,
                Some("openai-responses"),
                "gpt-4o"
            )
            .is_some()
    );
}

#[test]
fn runtime_session_switch_model_and_selection_hooks_preserve_responses_provider() {
    struct SelectResponsesHook;
    #[async_trait]
    impl Hook for SelectResponsesHook {
        fn has_model_selection_hook(&self, thinking: bool) -> bool {
            !thinking
        }

        async fn model_select(
            &self,
            _ctx: &loom_core::ReadonlyContext,
            context: &mut ModelSelectionContext,
        ) -> Result<ModelSelectionAction, LoomError> {
            if context.trigger.as_deref() == Some("user") {
                return Ok(ModelSelectionAction::Replace {
                    provider: Some("openai-responses".into()),
                    model: Some("gpt-4o".into()),
                    params: None,
                });
            }
            Ok(ModelSelectionAction::Continue)
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let paths = SessionPaths::new(dir.path(), ".test");
    let keys = Arc::new(MemoryApiKeyStore::new());
    keys.insert("OPENAI_API_KEY", "test-key");
    let options = SessionOptions::new()
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .with_api_key_store(Arc::clone(&keys) as Arc<dyn loom_providers::ApiKeyStore>)
        .without_extensions();

    let config = RuntimeConfig {
        provider: Some("openai".into()),
        model: Some("gpt-4o".into()),
        ..Default::default()
    };
    let catalog = build_catalog(&config);
    let env_keys = EnvKeys::new("M", "P", "U");
    let resolved = resolve_model(&config, &catalog, &env_keys, "gpt-4o", &no_env).unwrap();

    let mut session = RuntimeSession::new(
        paths,
        config,
        resolved,
        None,
        options,
        RuntimeHooks::new()
            .with_env_keys(env_keys)
            .with_hook(Arc::new(SelectResponsesHook)),
    )
    .expect("selection hook replacing openai/gpt-4o with openai-responses/gpt-4o must succeed");

    assert_eq!(session.provider_name(), "openai-responses");
    assert_eq!(session.model(), "gpt-4o");
    assert_eq!(session.info().provider, "openai-responses");
    assert_eq!(session.info().api, Some(WireApi::OpenAiResponses));

    // Switching to bare sibling model stays on openai-responses even when
    // startup provider/model env vars are populated.
    keys.insert("P", "openai");
    keys.insert("M", "gpt-4o");
    session.switch_model("gpt-4o-mini").unwrap();
    assert_eq!(session.provider_name(), "openai-responses");
    assert_eq!(session.model(), "gpt-4o-mini");
    assert_eq!(session.info().provider, "openai-responses");
    assert_eq!(session.info().api, Some(WireApi::OpenAiResponses));

    // model_info_for prefers active provider on bare id and honors prefixes.
    assert_eq!(
        session.model_info_for("gpt-4o").unwrap().api,
        Some(WireApi::OpenAiResponses)
    );
    assert_eq!(
        session.model_info_for("openai/gpt-4o").unwrap().api,
        Some(WireApi::OpenAiChat)
    );
    assert_eq!(
        session
            .model_info_for("openai-responses/gpt-4o")
            .unwrap()
            .api,
        Some(WireApi::OpenAiResponses)
    );
    assert!(session.model_info_for("anthropic/gpt-4o").is_none());

    // Bare cross-provider switch is not hijacked by `P = "openai"`.
    keys.insert("ANTHROPIC_API_KEY", "anth-key");
    session.switch_model("claude-sonnet-4-5").unwrap();
    assert_eq!(session.provider_name(), "anthropic");
    assert_eq!(session.model(), "claude-sonnet-4-5");
    assert_eq!(session.info().api, Some(WireApi::AnthropicMessages));

    // Switching via prefixed reference switches protocol provider cleanly,
    // even when provider env override is set.
    session.switch_model("openai/gpt-4o").unwrap();
    assert_eq!(session.provider_name(), "openai");
    assert_eq!(session.model(), "gpt-4o");
    assert_eq!(session.info().api, Some(WireApi::OpenAiChat));

    session.switch_model("openai-responses/gpt-4o").unwrap();
    assert_eq!(session.provider_name(), "openai-responses");
    assert_eq!(session.model(), "gpt-4o");
    assert_eq!(session.info().api, Some(WireApi::OpenAiResponses));
}

#[cfg(feature = "app-server")]
#[tokio::test]
async fn idle_app_server_set_model_and_switch_handle_preserve_composite_keys() {
    let dir = tempfile::tempdir().unwrap();
    let paths = SessionPaths::new(dir.path(), ".test");
    let keys = Arc::new(MemoryApiKeyStore::new());
    keys.insert("OPENAI_API_KEY", "test-key");
    keys.insert("ANTHROPIC_API_KEY", "anth-key");
    keys.insert("P", "openai");
    keys.insert("M", "gpt-4o");
    let options = SessionOptions::new()
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .with_api_key_store(Arc::clone(&keys) as Arc<dyn loom_providers::ApiKeyStore>)
        .without_extensions();

    let config = RuntimeConfig {
        provider: Some("openai".into()),
        model: Some("gpt-4o".into()),
        ..Default::default()
    };
    let catalog = build_catalog(&config);
    let env_keys = EnvKeys::new("M", "P", "U");
    let resolved = resolve_model(&config, &catalog, &env_keys, "gpt-4o", &no_env).unwrap();

    let session = RuntimeSession::new(
        paths,
        config,
        resolved,
        None,
        options,
        RuntimeHooks::new().with_env_keys(env_keys),
    )
    .unwrap();
    let mut backend = RuntimeSessionBackend::new(session);

    // Idle `set_model` accepts prefixed `openai-responses/gpt-4o` and rejects
    // mismatched `anthropic/gpt-4o`.
    use loom_app_server::ControlFacet;
    backend
        .set_model("openai-responses/gpt-4o")
        .await
        .expect("idle set_model must accept openai-responses/gpt-4o");
    assert_eq!(backend.session().provider_name(), "openai-responses");
    assert_eq!(backend.session().model(), "gpt-4o");
    assert_eq!(backend.session().info().api, Some(WireApi::OpenAiResponses));

    let error = backend.set_model("anthropic/gpt-4o").await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);

    // Mid-turn handle also ignores `P = "openai"` on bare sibling & cross-provider switches.
    let handle = backend
        .model_switch_handle()
        .expect("runtime backend exposes model switch handle");
    handle
        .request_model_switch("gpt-4o-mini")
        .expect("bare sibling switch through handle must succeed");
    handle
        .request_model_switch("claude-sonnet-4-5")
        .expect("bare cross-provider switch through handle must succeed");
    let error = handle.request_model_switch("anthropic/gpt-4o").unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
}

#[tokio::test]
async fn custom_gateway_preserves_slash_containing_model_ids_without_hijacking_provider() {
    let (base_url, captured, handle) = spawn_single_http_server("/chat/completions", CHAT_SSE);
    let mut config = RuntimeConfig {
        provider: Some("openrouter".into()),
        model: Some("openai/gpt-4o".into()),
        ..Default::default()
    };
    config.providers.insert(
        "openrouter".into(),
        ProviderSettings {
            kind: String::new(),
            api: Some("openai-chat".into()),
            base_url: Some(base_url),
            api_key_env: Some("OPENROUTER_API_KEY".into()),
            ..Default::default()
        },
    );
    let catalog = build_catalog(&config);
    let keys = EnvKeys::new("HOST_MODEL", "HOST_PROVIDER", "HOST_BASE_URL");
    let resolved = resolve_model(&config, &catalog, &keys, "unused", &no_env).unwrap();

    assert_eq!(resolved.provider, "openrouter");
    assert_eq!(resolved.model, "openai/gpt-4o");
    assert_eq!(resolved.info.provider, "openrouter");
    assert_eq!(resolved.info.api, Some(WireApi::OpenAiChat));

    let api_keys = MemoryApiKeyStore::new();
    api_keys.insert("OPENROUTER_API_KEY", "or-key");
    let provider = build_provider(
        &config,
        &resolved,
        ProviderBuildRequest::from_keys(&api_keys),
    )
    .unwrap();
    let events: Vec<ModelEvent> = provider
        .stream(minimal_request(&resolved.model))
        .collect()
        .await;
    handle.join().unwrap();

    assert!(
        events
            .iter()
            .any(|event| matches!(event, ModelEvent::Message(_))),
        "expected assistant message from openrouter mock, got {events:?}"
    );
    let requests = captured.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert!(
        requests[0]
            .request_line
            .starts_with("POST /chat/completions ")
    );
    let payload: Value = serde_json::from_str(&requests[0].body).unwrap();
    assert_eq!(payload["model"], "openai/gpt-4o");

    // Anthropic-prefixed slash id on openrouter also stays on openrouter.
    let mut anth_on_or = config.clone();
    anth_on_or.model = Some("anthropic/claude-sonnet-4-5".into());
    let resolved_anth = resolve_model(&anth_on_or, &catalog, &keys, "unused", &no_env).unwrap();
    assert_eq!(resolved_anth.provider, "openrouter");
    assert_eq!(resolved_anth.model, "anthropic/claude-sonnet-4-5");

    // Matching redundant prefix strips cleanly to the catalog model id.
    let matching_prefix = RuntimeConfig {
        provider: Some("openai-responses".into()),
        model: Some("openai-responses/gpt-4o".into()),
        ..Default::default()
    };
    let resolved_matching =
        resolve_model(&matching_prefix, &catalog, &keys, "unused", &no_env).unwrap();
    assert_eq!(resolved_matching.provider, "openai-responses");
    assert_eq!(resolved_matching.model, "gpt-4o");
    assert_eq!(resolved_matching.info.api, Some(WireApi::OpenAiResponses));
}

#[test]
fn resolve_requested_model_populates_provider_when_prefix_comes_from_config_or_env() {
    let catalog = ModelCatalog::builtin();
    let keys = EnvKeys::new("HOST_MODEL", "HOST_PROVIDER", "HOST_BASE_URL");

    let mut from_config = RuntimeConfig {
        model: Some("openai-responses/gpt-4o".into()),
        provider: None,
        ..Default::default()
    };
    let resolved =
        resolve_requested_model(&mut from_config, &catalog, &keys, "unused", None, &no_env)
            .unwrap();
    assert_eq!(resolved.provider, "openai-responses");
    assert_eq!(resolved.model, "gpt-4o");
    assert_eq!(from_config.model.as_deref(), Some("gpt-4o"));
    assert_eq!(from_config.provider.as_deref(), Some("openai-responses"));

    let mut from_env = RuntimeConfig::default();
    let env = |key: &str| {
        if key == "HOST_MODEL" {
            Some("openai-responses/gpt-4o".into())
        } else {
            None
        }
    };
    let resolved =
        resolve_requested_model(&mut from_env, &catalog, &keys, "unused", None, &env).unwrap();
    assert_eq!(resolved.provider, "openai-responses");
    assert_eq!(resolved.model, "gpt-4o");
    assert_eq!(from_env.model.as_deref(), Some("gpt-4o"));
    assert_eq!(from_env.provider.as_deref(), Some("openai-responses"));
}

#[test]
fn lookup_model_for_provider_rejects_wrong_wire_api_and_persisted_model_checks_composite_key() {
    let mut config = RuntimeConfig::default();
    config.providers.insert(
        "gw".into(),
        ProviderSettings {
            kind: String::new(),
            api: Some("openai-responses".into()),
            ..Default::default()
        },
    );
    let mut catalog = ModelCatalog::builtin();
    catalog.insert(
        ModelInfo::new(
            "gpt-4o",
            "gw",
            ModelCapabilities {
                context_window: 32_000,
                max_output_tokens: 4_000,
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
        .with_api(WireApi::OpenAiChat),
    );
    // Pinned `gw` (openai-responses) must not cross-match an `OpenAiChat` entry.
    assert!(lookup_model_for_provider(&config, &catalog, "gw", "gpt-4o").is_none());

    // Persisted ModelChange restores valid composite `(provider, model)` and
    // rejects stale/mismatched providers instead of matching bare `gpt-4o`.
    let store = MemorySessionStore::new();
    let valid_session = store.create().unwrap();
    store
        .append(
            &valid_session.id,
            EntryKind::ModelChange {
                model: "gpt-4o".into(),
                provider: Some("openai-responses".into()),
            },
        )
        .unwrap();
    let loaded_valid = store.load(&valid_session.id).unwrap();
    let mut cfg = RuntimeConfig::default();
    assert!(apply_persisted_model(&mut cfg, &catalog, &loaded_valid));
    assert_eq!(cfg.model.as_deref(), Some("gpt-4o"));
    assert_eq!(cfg.provider.as_deref(), Some("openai-responses"));

    let stale_session = store.create().unwrap();
    store
        .append(
            &stale_session.id,
            EntryKind::ModelChange {
                model: "gpt-4o".into(),
                provider: Some("removed-provider".into()),
            },
        )
        .unwrap();
    let loaded_stale = store.load(&stale_session.id).unwrap();
    let mut stale_cfg = RuntimeConfig::default();
    assert!(!apply_persisted_model(
        &mut stale_cfg,
        &catalog,
        &loaded_stale
    ));
    assert_eq!(stale_cfg.model, None);
    assert_eq!(stale_cfg.provider, None);

    let prefixed_session = store.create().unwrap();
    store
        .append(
            &prefixed_session.id,
            EntryKind::ModelChange {
                model: "openai-responses/gpt-4o".into(),
                provider: None,
            },
        )
        .unwrap();
    let loaded_prefixed = store.load(&prefixed_session.id).unwrap();
    let mut prefixed_cfg = RuntimeConfig::default();
    assert!(apply_persisted_model(
        &mut prefixed_cfg,
        &catalog,
        &loaded_prefixed
    ));
    assert_eq!(prefixed_cfg.model.as_deref(), Some("gpt-4o"));
    assert_eq!(prefixed_cfg.provider.as_deref(), Some("openai-responses"));
}

#[test]
fn mixed_syntax_chained_virtual_models_preserve_composite_keys() {
    let mut config = RuntimeConfig::default();
    config.models.insert(
        "base-resp".into(),
        ModelOverride {
            provider: Some("openai-responses".into()),
            context_window: Some(64_000),
            max_output_tokens: Some(8_000),
            ..Default::default()
        },
    );
    config.models.insert(
        "child-from-prefixed-base".into(),
        ModelOverride {
            base_model: Some("openai-responses/base-resp".into()),
            context_window: Some(48_000),
            ..Default::default()
        },
    );
    config.models.insert(
        "openai-responses/prefixed-base".into(),
        ModelOverride {
            context_window: Some(80_000),
            max_output_tokens: Some(10_000),
            ..Default::default()
        },
    );
    config.models.insert(
        "child-from-provider-field".into(),
        ModelOverride {
            provider: Some("openai-responses".into()),
            base_model: Some("prefixed-base".into()),
            context_window: Some(40_000),
            ..Default::default()
        },
    );

    let catalog = try_build_catalog(&config).unwrap();
    let child1 = catalog
        .get_by_key(
            &WireApi::OpenAiResponses,
            Some("openai-responses"),
            "child-from-prefixed-base",
        )
        .expect("mixed syntax child-from-prefixed-base must resolve");
    assert_eq!(child1.effective.context_window, 48_000);
    assert_eq!(child1.effective.max_output_tokens, 8_000);

    let child2 = catalog
        .get_by_key(
            &WireApi::OpenAiResponses,
            Some("openai-responses"),
            "child-from-provider-field",
        )
        .expect("mixed syntax child-from-provider-field must resolve");
    assert_eq!(child2.effective.context_window, 40_000);
    assert_eq!(child2.effective.max_output_tokens, 10_000);
}

#[test]
fn bare_sibling_switch_preserves_resolved_provider_even_when_config_provider_was_unset_or_stale() {
    let dir = tempfile::tempdir().unwrap();
    let paths = SessionPaths::new(dir.path(), ".test");
    let keys = Arc::new(MemoryApiKeyStore::new());
    keys.insert("OPENAI_API_KEY", "test-key");
    let options = SessionOptions::new()
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .with_api_key_store(Arc::clone(&keys) as Arc<dyn loom_providers::ApiKeyStore>)
        .without_extensions();

    // (a) Session constructed directly from `resolve_model` where
    // `config.provider` stayed `None` while `resolved.provider` is
    // `openai-responses`.
    let config = RuntimeConfig {
        provider: None,
        model: Some("openai-responses/gpt-4o".into()),
        ..Default::default()
    };
    let catalog = build_catalog(&config);
    let env_keys = EnvKeys::new("M", "P", "U");
    let resolved = resolve_model(&config, &catalog, &env_keys, "unused", &no_env).unwrap();
    assert_eq!(resolved.provider, "openai-responses");

    let mut session = RuntimeSession::new(
        paths.clone(),
        config,
        resolved,
        None,
        options.clone(),
        RuntimeHooks::new().with_env_keys(env_keys.clone()),
    )
    .unwrap();
    session.switch_model("gpt-4o-mini").unwrap();
    assert_eq!(session.provider_name(), "openai-responses");
    assert_eq!(session.model(), "gpt-4o-mini");
    assert_eq!(session.info().api, Some(WireApi::OpenAiResponses));

    #[cfg(feature = "app-server")]
    {
        let config_unset = RuntimeConfig {
            provider: None,
            model: Some("openai-responses/gpt-4o".into()),
            ..Default::default()
        };
        let resolved_unset =
            resolve_model(&config_unset, &catalog, &env_keys, "unused", &no_env).unwrap();
        let session_for_handle = RuntimeSession::new(
            paths.clone(),
            config_unset,
            resolved_unset,
            None,
            options.clone(),
            RuntimeHooks::new().with_env_keys(env_keys.clone()),
        )
        .unwrap();
        let backend = RuntimeSessionBackend::new(session_for_handle);
        let handle = backend.model_switch_handle().unwrap();
        handle.request_model_switch("gpt-4o-mini").unwrap();
        let pending = backend
            .session()
            .model_switch_slot()
            .take()
            .expect("queued switch");
        assert_eq!(pending.model, "gpt-4o-mini");
        assert_eq!(pending.provider.name(), "openai-responses");
    }

    // (b) `resolve_requested_model` with stale `config.provider = Some("openai")`
    // overridden by `HOST_PROVIDER = "openai-responses"` syncs `config.provider`
    // so subsequent bare sibling switches stay on `openai-responses`.
    let mut overridden_config = RuntimeConfig {
        provider: Some("openai".into()),
        model: Some("gpt-4o".into()),
        ..Default::default()
    };
    let env = |key: &str| {
        if key == "P" {
            Some("openai-responses".into())
        } else {
            None
        }
    };
    let resolved_env = resolve_requested_model(
        &mut overridden_config,
        &catalog,
        &env_keys,
        "unused",
        None,
        &env,
    )
    .unwrap();
    assert_eq!(resolved_env.provider, "openai-responses");
    assert_eq!(
        overridden_config.provider.as_deref(),
        Some("openai-responses")
    );

    let mut env_session = RuntimeSession::new(
        paths,
        overridden_config,
        resolved_env,
        None,
        options,
        RuntimeHooks::new().with_env_keys(env_keys),
    )
    .unwrap();
    env_session.switch_model("gpt-4o-mini").unwrap();
    assert_eq!(env_session.provider_name(), "openai-responses");
    assert_eq!(env_session.model(), "gpt-4o-mini");
    assert_eq!(env_session.info().api, Some(WireApi::OpenAiResponses));
}
