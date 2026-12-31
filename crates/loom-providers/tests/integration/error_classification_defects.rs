use futures::StreamExt;
use loom_core::{
    CancellationToken, ErrorKind, LoomError, Message, ModelEvent, ModelParams, ModelProvider,
    ModelRequest,
};
use loom_providers::{AnthropicMessagesProvider, OpenAiChatProvider};
use serde_json::{Value, json};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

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

fn sse_template(body: &str) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_raw(body.as_bytes().to_vec(), "text/event-stream")
}

async fn stream_anthropic(server: &MockServer, sse: &str) -> Vec<ModelEvent> {
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(sse_template(sse))
        .mount(server)
        .await;
    let provider = AnthropicMessagesProvider::new("test-key").with_base_url(server.uri());
    provider
        .stream(request("claude-sonnet-4-5"))
        .collect()
        .await
}

async fn stream_openai(server: &MockServer, sse: &str) -> Vec<ModelEvent> {
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(sse_template(sse))
        .mount(server)
        .await;
    let provider = OpenAiChatProvider::new("test-key").with_base_url(server.uri());
    provider.stream(request("gpt-4o")).collect().await
}

async fn http_anthropic_error(server: &MockServer, status: u16, body: Value) -> LoomError {
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(status).set_body_json(body))
        .mount(server)
        .await;
    let provider = AnthropicMessagesProvider::new("test-key").with_base_url(server.uri());
    let events: Vec<ModelEvent> = provider
        .stream(request("claude-sonnet-4-5"))
        .collect()
        .await;
    match events.as_slice() {
        [ModelEvent::Error(error)] => error.clone(),
        other => panic!("expected one error event, got {other:?}"),
    }
}

fn only_error(events: Vec<ModelEvent>) -> LoomError {
    match events.as_slice() {
        [ModelEvent::Error(error)] => error.clone(),
        other => panic!("expected one error event, got {other:?}"),
    }
}

#[tokio::test]
async fn stream_rate_limit_with_overflow_wording_stays_retryable_rate_limit() {
    let server = MockServer::start().await;
    let sse = "event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"rate_limit_error\",\"message\":\"Rate limit reached: too many tokens per minute\"}}\n\n";
    let error = only_error(stream_anthropic(&server, sse).await);
    assert_eq!(error.kind, ErrorKind::RateLimit, "error: {error:?}");
    assert!(error.retryable);
}

#[tokio::test]
async fn http_overflow_code_with_generic_message_classifies_as_overflow() {
    let server = MockServer::start().await;
    let error = http_anthropic_error(
        &server,
        400,
        json!({"error": {"code": "context_length_exceeded", "message": "Bad request"}}),
    )
    .await;
    assert_eq!(error.kind, ErrorKind::ContextOverflow, "error: {error:?}");
    assert!(!error.retryable);
}

#[tokio::test]
async fn throttling_wording_on_http_errors_does_not_become_context_overflow() {
    let server = MockServer::start().await;
    let error = http_anthropic_error(
        &server,
        500,
        json!({"error": {"type": "api_error", "message": "Too many tokens, please wait"}}),
    )
    .await;
    assert_eq!(error.kind, ErrorKind::Upstream, "error: {error:?}");
    assert!(error.retryable);

    let server = MockServer::start().await;
    let error = http_anthropic_error(
        &server,
        429,
        json!({"error": {"type": "rate_limit_error", "message": "Too many tokens, please wait"}}),
    )
    .await;
    assert_eq!(error.kind, ErrorKind::RateLimit, "error: {error:?}");
    assert!(error.retryable);
}

#[tokio::test]
async fn stream_status_413_classifies_as_context_overflow() {
    let server = MockServer::start().await;
    let sse = "data: {\"error\":{\"status\":413,\"message\":\"payload too large\"}}\n\n";
    let error = only_error(stream_openai(&server, sse).await);
    assert_eq!(error.kind, ErrorKind::ContextOverflow, "error: {error:?}");
    assert!(!error.retryable);
}

#[tokio::test]
async fn quota_exhaustion_is_not_retryable() {
    let server = MockServer::start().await;
    let error = http_anthropic_error(
        &server,
        429,
        json!({"error": {"type": "insufficient_quota", "code": "insufficient_quota", "message": "You exceeded your current quota, please check your plan and billing details"}}),
    )
    .await;
    assert_eq!(error.kind, ErrorKind::QuotaExhausted, "error: {error:?}");
    assert!(
        !error.retryable,
        "quota error must not be retried: {error:?}"
    );

    let server = MockServer::start().await;
    let sse = "data: {\"error\":{\"code\":\"insufficient_quota\",\"type\":\"insufficient_quota\",\"message\":\"You exceeded your current quota\"}}\n\n";
    let error = only_error(stream_openai(&server, sse).await);
    assert_eq!(error.kind, ErrorKind::QuotaExhausted, "error: {error:?}");
    assert!(
        !error.retryable,
        "quota stream error must not be retried: {error:?}"
    );
}

#[tokio::test]
async fn openai_429_insufficient_quota_with_retry_after_is_quota_exhausted() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("retry-after", "5")
                .set_body_json(json!({
                    "error": {
                        "type": "insufficient_quota",
                        "code": "insufficient_quota",
                        "message": "You exceeded your current quota, please check your plan and billing details."
                    }
                })),
        )
        .mount(&server)
        .await;
    let provider = OpenAiChatProvider::new("test-key").with_base_url(server.uri());
    let error = only_error(provider.stream(request("gpt-4o")).collect().await);
    assert_eq!(error.kind, ErrorKind::QuotaExhausted, "error: {error:?}");
    assert!(!error.retryable);
}

#[tokio::test]
async fn anthropic_400_credit_balance_low_and_http_402_are_quota_exhausted() {
    let server = MockServer::start().await;
    let error = http_anthropic_error(
        &server,
        400,
        json!({
            "error": {
                "type": "invalid_request_error",
                "message": "Your credit balance is too low to access the Anthropic API. Please go to Plans & Billing to upgrade or purchase credits."
            }
        }),
    )
    .await;
    assert_eq!(error.kind, ErrorKind::QuotaExhausted, "error: {error:?}");
    assert!(!error.retryable);

    let server = MockServer::start().await;
    let error = http_anthropic_error(
        &server,
        402,
        json!({"error": {"type": "billing_error", "message": "payment required"}}),
    )
    .await;
    assert_eq!(error.kind, ErrorKind::QuotaExhausted, "error: {error:?}");
    assert!(!error.retryable);

    let server = MockServer::start().await;
    let sse = "data: {\"error\":{\"status\":402,\"message\":\"payment required\"}}\n\n";
    let error = only_error(stream_openai(&server, sse).await);
    assert_eq!(error.kind, ErrorKind::QuotaExhausted, "error: {error:?}");
    assert!(!error.retryable);

    let server = MockServer::start().await;
    let sse = "event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"invalid_request_error\",\"message\":\"Your credit balance is too low\"}}\n\n";
    let error = only_error(stream_anthropic(&server, sse).await);
    assert_eq!(error.kind, ErrorKind::QuotaExhausted, "error: {error:?}");
    assert!(!error.retryable);
}

#[tokio::test]
async fn transient_429_rate_limit_with_retry_after_stays_retryable() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("retry-after", "2")
                .set_body_json(json!({
                    "error": {
                        "type": "requests",
                        "code": "rate_limit_exceeded",
                        "message": "Rate limit reached for requests"
                    }
                })),
        )
        .mount(&server)
        .await;
    let provider = OpenAiChatProvider::new("test-key").with_base_url(server.uri());
    let error = only_error(provider.stream(request("gpt-4o")).collect().await);
    assert_eq!(error.kind, ErrorKind::RateLimit, "error: {error:?}");
    assert!(error.retryable);
}

#[tokio::test]
async fn quota_codes_classify_as_quota_exhausted() {
    for code in [
        "quota_exceeded",
        "billing_hard_limit",
        "credit_balance_too_low",
    ] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(ResponseTemplate::new(429).set_body_json(json!({
                "error": {
                    "code": code,
                    "message": "limit hit"
                }
            })))
            .mount(&server)
            .await;
        let provider = OpenAiChatProvider::new("test-key").with_base_url(server.uri());
        let error = only_error(provider.stream(request("gpt-4o")).collect().await);
        assert_eq!(
            error.kind,
            ErrorKind::QuotaExhausted,
            "code={code}, error={error:?}"
        );
        assert!(!error.retryable, "code={code}");
    }
}
