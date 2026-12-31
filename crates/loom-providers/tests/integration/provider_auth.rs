use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures::StreamExt;
use loom_core::{
    CancellationToken, ErrorKind, Message, ModelEvent, ModelParams, ModelProvider, ModelRequest,
};
use loom_providers::{
    AnthropicMessagesProvider, MemoryCredentialStore, OAuthConfig, OAuthToken, OpenAiChatProvider,
    OpenAiResponsesProvider, ProviderAuth,
};
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const ANTHROPIC_SSE: &str = "event: message_start
data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}}

event: content_block_start
data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}

event: content_block_delta
data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"ok\"}}

event: content_block_stop
data: {\"type\":\"content_block_stop\",\"index\":0}

event: message_delta
data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":1}}

event: message_stop
data: {\"type\":\"message_stop\"}

";

const OPENAI_SSE: &str = "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":1}}

data: [DONE]

";

const RESPONSES_SSE: &str = "event: response.output_text.delta
data: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"delta\":\"ok\"}

event: response.completed
data: {\"type\":\"response.completed\",\"response\":{\"output\":[{\"type\":\"message\",\"content\":[{\"type\":\"output_text\",\"text\":\"ok\"}]}],\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}}

";

fn sse_template(body: &str) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_raw(body.as_bytes().to_vec(), "text/event-stream")
}

fn request(model: &str) -> ModelRequest {
    ModelRequest {
        model: model.into(),
        system: None,
        messages: vec![Message::user("hello")],
        tools: vec![],
        params: ModelParams::default(),
        attempt: loom_core::ModelAttemptContext::from_cancel(CancellationToken::new()),
        ..Default::default()
    }
}

async fn collect(provider: &dyn ModelProvider, model: &str) -> Vec<ModelEvent> {
    provider.stream(request(model)).collect().await
}

fn assert_message(events: &[ModelEvent]) {
    assert!(
        events
            .iter()
            .any(|event| matches!(event, ModelEvent::Message(_))),
        "expected assistant message, got {events:?}"
    );
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

#[test]
fn oauth_token_expiry_uses_sixty_second_skew_and_serializes() {
    let token = OAuthToken {
        access_token: "access".into(),
        refresh_token: Some("refresh".into()),
        expires_at_ms: Some(60_060_000),
        token_type: Some("Bearer".into()),
    };
    assert!(token.is_expired_at(60_000_000));
    assert!(!token.is_expired_at(59_999_999));
    let json = serde_json::to_value(&token).unwrap();
    assert_eq!(json["access_token"], "access");
    let roundtrip: OAuthToken = serde_json::from_value(json).unwrap();
    assert_eq!(roundtrip, token);
    assert!(!OAuthToken::new("forever").is_expired_at(u64::MAX));
}

#[tokio::test]
async fn static_api_key_and_custom_headers_apply_to_all_adapters() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .and(header("x-api-key", "anthropic-key"))
        .and(header("x-custom", "yes"))
        .and(header("anthropic-version", "2023-06-01"))
        .and(header("content-type", "application/json"))
        .respond_with(sse_template(ANTHROPIC_SSE))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(header("authorization", "Bearer openai-key"))
        .and(header("x-custom", "yes"))
        .and(header("content-type", "application/json"))
        .respond_with(sse_template(OPENAI_SSE))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/responses"))
        .and(header("authorization", "Bearer responses-key"))
        .and(header("x-custom", "yes"))
        .and(header("content-type", "application/json"))
        .respond_with(sse_template(RESPONSES_SSE))
        .expect(1)
        .mount(&server)
        .await;

    let anthropic = AnthropicMessagesProvider::from_api_key("anthropic-key")
        .with_header("x-custom", "yes")
        .with_base_url(server.uri());
    let openai = OpenAiChatProvider::from_api_key("openai-key")
        .with_header("x-custom", "yes")
        .with_base_url(server.uri());
    let responses = OpenAiResponsesProvider::from_api_key("responses-key")
        .with_header("x-custom", "yes")
        .with_base_url(server.uri());

    for events in [
        collect(&anthropic, "claude-sonnet-4-5").await,
        collect(&openai, "gpt-4o").await,
        collect(&responses, "gpt-4.1").await,
    ] {
        assert_message(&events);
    }
    server.verify().await;
}

#[tokio::test]
async fn custom_headers_override_colliding_auth_headers_case_insensitively() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .and(header("x-api-key", "override-anthropic"))
        .respond_with(sse_template(ANTHROPIC_SSE))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(header("authorization", "Bearer override-openai"))
        .respond_with(sse_template(OPENAI_SSE))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/responses"))
        .and(header("authorization", "Bearer override-responses"))
        .respond_with(sse_template(RESPONSES_SSE))
        .expect(1)
        .mount(&server)
        .await;

    let anthropic = AnthropicMessagesProvider::from_api_key("ignored")
        .with_header("X-Api-Key", "override-anthropic")
        .with_base_url(server.uri());
    let openai = OpenAiChatProvider::from_api_key("ignored")
        .with_header("AUTHORIZATION", "Bearer override-openai")
        .with_base_url(server.uri());
    let responses = OpenAiResponsesProvider::from_api_key("ignored")
        .with_header("authorization", "Bearer override-responses")
        .with_base_url(server.uri());

    for events in [
        collect(&anthropic, "claude-sonnet-4-5").await,
        collect(&openai, "gpt-4o").await,
        collect(&responses, "gpt-4.1").await,
    ] {
        assert_message(&events);
    }
    server.verify().await;
}

#[tokio::test]
async fn oauth_stored_token_is_sent_as_bearer_for_all_adapters() {
    let server = MockServer::start().await;
    let store = Arc::new(MemoryCredentialStore::new());
    store.insert("client-id", OAuthToken::new("stored-access-token"));
    let auth = ProviderAuth::oauth(
        OAuthConfig::new(format!("{}/oauth/token", server.uri()), "client-id"),
        store.clone(),
    );

    for (endpoint, body) in [
        ("/v1/messages", ANTHROPIC_SSE),
        ("/chat/completions", OPENAI_SSE),
        ("/responses", RESPONSES_SSE),
    ] {
        Mock::given(method("POST"))
            .and(path(endpoint))
            .and(header("authorization", "Bearer stored-access-token"))
            .respond_with(sse_template(body))
            .expect(1)
            .mount(&server)
            .await;
    }

    let anthropic = AnthropicMessagesProvider::from_api_key("ignored")
        .with_auth(auth.clone())
        .with_base_url(server.uri());
    let openai = OpenAiChatProvider::from_api_key("ignored")
        .with_auth(auth.clone())
        .with_base_url(server.uri());
    let responses = OpenAiResponsesProvider::from_api_key("ignored")
        .with_auth(auth)
        .with_base_url(server.uri());

    for events in [
        collect(&anthropic, "claude-sonnet-4-5").await,
        collect(&openai, "gpt-4o").await,
        collect(&responses, "gpt-4.1").await,
    ] {
        assert_message(&events);
    }
    server.verify().await;
    let token_requests = server
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|req| req.url.path() == "/oauth/token")
        .count();
    assert_eq!(token_requests, 0);
}

#[tokio::test]
async fn expired_oauth_token_refreshes_persists_and_uses_new_bearer() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/oauth/token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "access_token": "new-access-token",
            "refresh_token": "new-refresh-token",
            "expires_in": 3600,
            "token_type": "Bearer",
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .and(header("authorization", "Bearer new-access-token"))
        .respond_with(sse_template(ANTHROPIC_SSE))
        .expect(1)
        .mount(&server)
        .await;

    let store = Arc::new(MemoryCredentialStore::new());
    store.insert(
        "client-id",
        OAuthToken {
            access_token: "old-access-token".into(),
            refresh_token: Some("old-refresh-token".into()),
            expires_at_ms: Some(now_ms().saturating_sub(1_000)),
            token_type: None,
        },
    );
    let auth = ProviderAuth::oauth(
        OAuthConfig::new(format!("{}/oauth/token", server.uri()), "client-id")
            .with_client_secret("client-secret")
            .with_scopes(["read", "write"]),
        store.clone(),
    );
    let provider = AnthropicMessagesProvider::from_api_key("ignored")
        .with_auth(auth)
        .with_base_url(server.uri());

    let events = collect(&provider, "claude-sonnet-4-5").await;
    assert_message(&events);
    server.verify().await;

    let requests = server.received_requests().await.unwrap();
    let token_request = requests
        .iter()
        .find(|req| req.url.path() == "/oauth/token")
        .expect("token request recorded");
    let form = String::from_utf8(token_request.body.clone()).unwrap();
    assert!(form.contains("grant_type=refresh_token"), "{form}");
    assert!(form.contains("refresh_token=old-refresh-token"), "{form}");
    assert!(form.contains("client_id=client-id"), "{form}");
    assert!(form.contains("client_secret=client-secret"), "{form}");
    assert!(form.contains("scope="), "{form}");
    assert!(form.contains("read"), "{form}");
    assert!(form.contains("write"), "{form}");

    let persisted = store.snapshot("client-id").expect("token persisted");
    assert_eq!(persisted.access_token, "new-access-token");
    assert_eq!(
        persisted.refresh_token.as_deref(),
        Some("new-refresh-token")
    );
    assert_eq!(persisted.token_type.as_deref(), Some("Bearer"));
    assert!(
        persisted
            .expires_at_ms
            .is_some_and(|expires| expires > now_ms())
    );
}

#[tokio::test]
async fn refresh_without_expires_in_uses_bounded_default_lifetime() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/oauth/token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "access_token": "new-access-token",
            "refresh_token": "new-refresh-token",
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .and(header("authorization", "Bearer new-access-token"))
        .respond_with(sse_template(ANTHROPIC_SSE))
        .expect(1)
        .mount(&server)
        .await;

    let store = Arc::new(MemoryCredentialStore::new());
    store.insert(
        "client-id",
        OAuthToken {
            access_token: "old-access-token".into(),
            refresh_token: Some("old-refresh-token".into()),
            expires_at_ms: Some(now_ms().saturating_sub(1_000)),
            token_type: None,
        },
    );
    let auth = ProviderAuth::oauth(
        OAuthConfig::new(format!("{}/oauth/token", server.uri()), "client-id"),
        store.clone(),
    );
    let provider = AnthropicMessagesProvider::from_api_key("ignored")
        .with_auth(auth)
        .with_base_url(server.uri());

    let before = now_ms();
    let events = collect(&provider, "claude-sonnet-4-5").await;
    assert_message(&events);
    server.verify().await;

    let persisted = store.snapshot("client-id").expect("token persisted");
    let expires_at_ms = persisted
        .expires_at_ms
        .expect("missing expires_in must still yield a bounded expiry");
    assert!(
        expires_at_ms > before.saturating_add(3_400_000),
        "expiry should be about an hour in the future, got {expires_at_ms}"
    );
    assert!(
        expires_at_ms <= now_ms().saturating_add(3_700_000),
        "expiry should stay bounded, got {expires_at_ms}"
    );
}

#[tokio::test]
async fn refresh_with_empty_rotated_refresh_token_preserves_old_token() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/oauth/token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "access_token": "new-access-token",
            "refresh_token": "",
            "expires_in": 3600,
        })))
        .expect(2)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .and(header("authorization", "Bearer new-access-token"))
        .respond_with(sse_template(ANTHROPIC_SSE))
        .expect(2)
        .mount(&server)
        .await;

    let store = Arc::new(MemoryCredentialStore::new());
    store.insert(
        "client-id",
        OAuthToken {
            access_token: "old-access-token".into(),
            refresh_token: Some("old-refresh-token".into()),
            expires_at_ms: Some(now_ms().saturating_sub(1_000)),
            token_type: None,
        },
    );
    let auth = ProviderAuth::oauth(
        OAuthConfig::new(format!("{}/oauth/token", server.uri()), "client-id"),
        store.clone(),
    );
    let provider = AnthropicMessagesProvider::from_api_key("ignored")
        .with_auth(auth)
        .with_base_url(server.uri());

    let events = collect(&provider, "claude-sonnet-4-5").await;
    assert_message(&events);
    let persisted = store.snapshot("client-id").expect("token persisted");
    assert_eq!(
        persisted.refresh_token.as_deref(),
        Some("old-refresh-token")
    );

    // Expire the refreshed token and confirm the next refresh still sends the
    // preserved refresh token instead of an empty one.
    store.insert(
        "client-id",
        OAuthToken {
            expires_at_ms: Some(now_ms().saturating_sub(1_000)),
            ..persisted
        },
    );
    let events = collect(&provider, "claude-sonnet-4-5").await;
    assert_message(&events);
    server.verify().await;

    let token_requests: Vec<_> = server
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|req| req.url.path() == "/oauth/token")
        .collect();
    assert_eq!(token_requests.len(), 2);
    for token_request in token_requests {
        let form = String::from_utf8(token_request.body.clone()).unwrap();
        assert!(
            form.contains("refresh_token=old-refresh-token"),
            "refresh form should keep the old token: {form}"
        );
    }
}

#[tokio::test]
async fn unexpired_oauth_token_does_not_call_token_endpoint() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/oauth/token"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .and(header("authorization", "Bearer fresh-token"))
        .respond_with(sse_template(ANTHROPIC_SSE))
        .expect(1)
        .mount(&server)
        .await;

    let store = Arc::new(MemoryCredentialStore::new());
    store.insert(
        "client-id",
        OAuthToken {
            access_token: "fresh-token".into(),
            refresh_token: Some("refresh-token".into()),
            expires_at_ms: Some(now_ms().saturating_add(3_600_000)),
            token_type: Some("Bearer".into()),
        },
    );
    let auth = ProviderAuth::oauth(
        OAuthConfig::new(format!("{}/oauth/token", server.uri()), "client-id"),
        store,
    );
    let provider = AnthropicMessagesProvider::from_api_key("ignored")
        .with_auth(auth)
        .with_base_url(server.uri());

    let events = collect(&provider, "claude-sonnet-4-5").await;
    assert_message(&events);
    server.verify().await;
}

#[tokio::test]
async fn refresh_failure_returns_auth_error_without_model_request() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/oauth/token"))
        .respond_with(ResponseTemplate::new(400).set_body_string("{\"error\":\"invalid_grant\"}"))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(sse_template(ANTHROPIC_SSE))
        .expect(0)
        .mount(&server)
        .await;

    let store = Arc::new(MemoryCredentialStore::new());
    store.insert(
        "client-id",
        OAuthToken {
            access_token: "old-access-token".into(),
            refresh_token: Some("old-refresh-token".into()),
            expires_at_ms: Some(now_ms().saturating_sub(1_000)),
            token_type: None,
        },
    );
    let auth = ProviderAuth::oauth(
        OAuthConfig::new(format!("{}/oauth/token", server.uri()), "client-id"),
        store,
    );
    let provider = AnthropicMessagesProvider::from_api_key("ignored")
        .with_auth(auth)
        .with_base_url(server.uri());

    let events = collect(&provider, "claude-sonnet-4-5").await;
    assert_eq!(events.len(), 1, "{events:?}");
    match &events[0] {
        ModelEvent::Error(error) => {
            assert_eq!(error.kind, ErrorKind::Auth, "{error:?}");
            assert!(!error.retryable);
        }
        other => panic!("expected auth error, got {other:?}"),
    }
    server.verify().await;
}

#[tokio::test]
async fn refresh_transient_http_failures_are_retryably_classified() {
    for (status, expected_kind) in [
        (503u16, ErrorKind::Upstream),
        (429u16, ErrorKind::RateLimit),
    ] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(ResponseTemplate::new(status))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .respond_with(sse_template(ANTHROPIC_SSE))
            .expect(0)
            .mount(&server)
            .await;

        let store = Arc::new(MemoryCredentialStore::new());
        store.insert(
            "client-id",
            OAuthToken {
                access_token: "old-access-token".into(),
                refresh_token: Some("old-refresh-token".into()),
                expires_at_ms: Some(now_ms().saturating_sub(1_000)),
                token_type: None,
            },
        );
        let auth = ProviderAuth::oauth(
            OAuthConfig::new(format!("{}/oauth/token", server.uri()), "client-id"),
            store,
        );
        let provider = AnthropicMessagesProvider::from_api_key("ignored")
            .with_auth(auth)
            .with_base_url(server.uri());

        let events = collect(&provider, "claude-sonnet-4-5").await;
        assert_eq!(events.len(), 1, "{events:?}");
        match &events[0] {
            ModelEvent::Error(error) => {
                assert_eq!(error.kind, expected_kind, "{error:?}");
                assert!(error.retryable, "{error:?}");
            }
            other => panic!("expected error event, got {other:?}"),
        }
        server.verify().await;
    }
}

#[tokio::test]
async fn refresh_transport_failure_returns_network_error_without_model_request() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(sse_template(ANTHROPIC_SSE))
        .expect(0)
        .mount(&server)
        .await;
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let closed_addr = listener.local_addr().unwrap();
    drop(listener);

    let store = Arc::new(MemoryCredentialStore::new());
    store.insert(
        "client-id",
        OAuthToken {
            access_token: "old-access-token".into(),
            refresh_token: Some("old-refresh-token".into()),
            expires_at_ms: Some(now_ms().saturating_sub(1_000)),
            token_type: None,
        },
    );
    let auth = ProviderAuth::oauth(
        OAuthConfig::new(format!("http://{closed_addr}/oauth/token"), "client-id"),
        store,
    );
    let provider = AnthropicMessagesProvider::from_api_key("ignored")
        .with_auth(auth)
        .with_base_url(server.uri());

    let events = collect(&provider, "claude-sonnet-4-5").await;
    assert_eq!(events.len(), 1, "{events:?}");
    match &events[0] {
        ModelEvent::Error(error) => {
            assert_eq!(error.kind, ErrorKind::Network, "{error:?}");
            assert!(error.retryable);
        }
        other => panic!("expected network error, got {other:?}"),
    }
    server.verify().await;
}

#[tokio::test]
async fn concurrent_refresh_is_serialized_to_one_token_request() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/oauth/token"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(Duration::from_millis(100))
                .set_body_json(serde_json::json!({
                    "access_token": "shared-access-token",
                    "refresh_token": "shared-refresh-token",
                    "expires_in": 3600,
                    "token_type": "Bearer",
                })),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(header("authorization", "Bearer shared-access-token"))
        .respond_with(sse_template(OPENAI_SSE))
        .expect(2)
        .mount(&server)
        .await;

    let store = Arc::new(MemoryCredentialStore::new());
    store.insert(
        "client-id",
        OAuthToken {
            access_token: "expired-access-token".into(),
            refresh_token: Some("old-refresh-token".into()),
            expires_at_ms: Some(now_ms().saturating_sub(1_000)),
            token_type: None,
        },
    );
    let auth = ProviderAuth::oauth(
        OAuthConfig::new(format!("{}/oauth/token", server.uri()), "client-id"),
        store.clone(),
    );
    let provider = OpenAiChatProvider::from_api_key("ignored")
        .with_auth(auth)
        .with_base_url(server.uri());
    let first = provider.clone();
    let second = provider.clone();

    let (first_events, second_events) =
        futures::future::join(async move { collect(&first, "gpt-4o").await }, async move {
            collect(&second, "gpt-4o").await
        })
        .await;

    assert_message(&first_events);
    assert_message(&second_events);
    server.verify().await;
    let token_requests = server
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|req| req.url.path() == "/oauth/token")
        .count();
    assert_eq!(token_requests, 1);
    assert_eq!(
        store.snapshot("client-id").unwrap().access_token,
        "shared-access-token"
    );
}
