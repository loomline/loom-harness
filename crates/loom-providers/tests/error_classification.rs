use futures::StreamExt;
use loom_core::{
    CancellationToken, ErrorKind, ErrorPhase, LoomError, Message, ModelEvent, ModelParams,
    ModelProvider, ModelRequest,
};
use loom_providers::{AnthropicMessagesProvider, OpenAiChatProvider};
use serde_json::{Value, json};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn anthropic_request(model: &str) -> ModelRequest {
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

fn openai_request(model: &str) -> ModelRequest {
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

fn anthropic_body(kind: &str, message: &str) -> Value {
    json!({"type": "error", "error": {"type": kind, "message": message}})
}

fn sse_template(body: &str) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_raw(body.as_bytes().to_vec(), "text/event-stream")
}

async fn anthropic_error_for(
    status: u16,
    headers: &[(&str, &str)],
    body: Value,
) -> (LoomError, usize) {
    let server = MockServer::start().await;
    let mut template = ResponseTemplate::new(status).set_body_json(body);
    for (name, value) in headers {
        template = template.insert_header(*name, *value);
    }
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(template)
        .mount(&server)
        .await;
    let provider = AnthropicMessagesProvider::new("test-key").with_base_url(server.uri());
    let events: Vec<ModelEvent> = provider
        .stream(anthropic_request("claude-sonnet-4-5"))
        .collect()
        .await;
    assert_eq!(
        events.len(),
        1,
        "expected one terminal event, got {events:?}"
    );
    let requests = server.received_requests().await.unwrap().len();
    match events.into_iter().next().unwrap() {
        ModelEvent::Error(error) => (error, requests),
        other => panic!("expected error event, got {other:?}"),
    }
}

#[tokio::test]
async fn http_status_classification() {
    let (err, requests) = anthropic_error_for(
        401,
        &[],
        anthropic_body("authentication_error", "invalid x-api-key"),
    )
    .await;
    assert_eq!(err.kind, ErrorKind::Auth, "error: {err:?}");
    assert!(!err.retryable);
    assert_eq!(loom_providers::http_status_of(&err), Some(401));
    assert_eq!(err.provider_code.as_deref(), Some("authentication_error"));
    assert_eq!(err.phase, Some(ErrorPhase::Transport));
    assert!(err.message.contains("401"), "message: {}", err.message);
    assert!(
        err.message.contains("invalid x-api-key"),
        "message: {}",
        err.message
    );
    // Providers do one attempt only: retries belong to core RetryMiddleware.
    assert_eq!(requests, 1);

    let (err, _) =
        anthropic_error_for(403, &[], anthropic_body("permission_error", "forbidden")).await;
    assert_eq!(err.kind, ErrorKind::Auth);
    assert!(!err.retryable);
    assert_eq!(loom_providers::http_status_of(&err), Some(403));

    let (err, requests) = anthropic_error_for(
        429,
        &[("retry-after", "2")],
        anthropic_body("rate_limit_error", "slow down"),
    )
    .await;
    assert_eq!(err.kind, ErrorKind::RateLimit, "error: {err:?}");
    assert!(err.retryable);
    assert_eq!(err.retry_after_ms, Some(2000));
    assert_eq!(loom_providers::http_status_of(&err), Some(429));
    assert_eq!(err.provider_code.as_deref(), Some("rate_limit_error"));
    assert_eq!(err.phase, Some(ErrorPhase::Transport));
    assert_eq!(requests, 1);

    let (err, _) =
        anthropic_error_for(408, &[], anthropic_body("timeout_error", "timed out")).await;
    assert_eq!(err.kind, ErrorKind::Timeout);
    assert!(err.retryable);

    let (err, _) =
        anthropic_error_for(404, &[], anthropic_body("not_found_error", "missing")).await;
    assert_eq!(err.kind, ErrorKind::NotFound);
    assert!(!err.retryable);

    let (err, _) =
        anthropic_error_for(409, &[], anthropic_body("conflict_error", "conflict")).await;
    assert_eq!(err.kind, ErrorKind::Upstream);
    assert!(err.retryable);

    let (err, _) =
        anthropic_error_for(400, &[], anthropic_body("invalid_request_error", "bad")).await;
    assert_eq!(err.kind, ErrorKind::InvalidRequest);
    assert!(!err.retryable);

    let (err, requests) = anthropic_error_for(500, &[], anthropic_body("api_error", "boom")).await;
    assert_eq!(err.kind, ErrorKind::Upstream, "error: {err:?}");
    assert!(err.retryable);
    assert_eq!(loom_providers::http_status_of(&err), Some(500));
    assert_eq!(requests, 1);

    let (err, requests) =
        anthropic_error_for(503, &[], anthropic_body("overloaded_error", "busy")).await;
    assert_eq!(err.kind, ErrorKind::Upstream);
    assert!(err.retryable);
    assert_eq!(loom_providers::http_status_of(&err), Some(503));
    assert_eq!(requests, 1);
}

#[tokio::test]
async fn http_429_without_retry_after_leaves_field_unset() {
    let (err, _) =
        anthropic_error_for(429, &[], anthropic_body("rate_limit_error", "slow down")).await;
    assert_eq!(err.kind, ErrorKind::RateLimit);
    assert!(err.retryable);
    assert_eq!(err.retry_after_ms, None);
}

#[tokio::test]
async fn openai_provider_code_prefers_error_code_over_type() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(429).set_body_json(json!({
            "error": {
                "message": "Rate limit reached",
                "type": "requests",
                "code": "rate_limit_exceeded"
            }
        })))
        .mount(&server)
        .await;
    let provider = OpenAiChatProvider::new("test-key").with_base_url(server.uri());
    let events: Vec<ModelEvent> = provider.stream(openai_request("gpt-4o")).collect().await;
    match events.as_slice() {
        [ModelEvent::Error(err)] => {
            assert_eq!(err.kind, ErrorKind::RateLimit);
            assert_eq!(err.provider_code.as_deref(), Some("rate_limit_exceeded"));
            assert_eq!(loom_providers::http_status_of(err), Some(429));
            assert!(
                err.message.contains("openai API error (HTTP 429)"),
                "message: {}",
                err.message
            );
        }
        other => panic!("expected rate limit error, got {other:?}"),
    }
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn transport_error_is_network_retryable_with_transport_phase() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);

    let provider = AnthropicMessagesProvider::new("test-key")
        .with_base_url(format!("http://127.0.0.1:{port}"));
    let events: Vec<ModelEvent> = provider
        .stream(anthropic_request("claude-sonnet-4-5"))
        .collect()
        .await;
    match events.as_slice() {
        [ModelEvent::Error(err)] => {
            assert_eq!(err.kind, ErrorKind::Network, "error: {err:?}");
            assert!(err.retryable);
            assert_eq!(err.phase, Some(ErrorPhase::Transport));
            assert!(err.message.contains("anthropic request failed"));
        }
        other => panic!("expected network error, got {other:?}"),
    }
}

#[tokio::test]
async fn malformed_sse_json_is_non_retryable_stream_protocol_error() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(sse_template("data: {not json\n\n"))
        .mount(&server)
        .await;
    let provider = AnthropicMessagesProvider::new("test-key").with_base_url(server.uri());
    let events: Vec<ModelEvent> = provider
        .stream(anthropic_request("claude-sonnet-4-5"))
        .collect()
        .await;
    match events.as_slice() {
        [ModelEvent::Error(err)] => {
            assert_eq!(err.kind, ErrorKind::Upstream, "error: {err:?}");
            assert!(!err.retryable);
            assert_eq!(err.phase, Some(ErrorPhase::Stream));
            assert!(
                err.message.contains("invalid JSON"),
                "message: {}",
                err.message
            );
        }
        other => panic!("expected stream protocol error, got {other:?}"),
    }

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(sse_template("data: {not json\n\n"))
        .mount(&server)
        .await;
    let provider = OpenAiChatProvider::new("test-key").with_base_url(server.uri());
    let events: Vec<ModelEvent> = provider.stream(openai_request("gpt-4o")).collect().await;
    match events.as_slice() {
        [ModelEvent::Error(err)] => {
            assert_eq!(err.kind, ErrorKind::Upstream);
            assert!(!err.retryable);
            assert_eq!(err.phase, Some(ErrorPhase::Stream));
            assert!(err.message.contains("invalid JSON"));
        }
        other => panic!("expected stream protocol error, got {other:?}"),
    }
}

#[tokio::test]
async fn truncated_stream_is_non_retryable_stream_protocol_error() {
    let server = MockServer::start().await;
    let body = "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":1,\"output_tokens\":0}}}\n\n";
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(sse_template(body))
        .mount(&server)
        .await;
    let provider = AnthropicMessagesProvider::new("test-key").with_base_url(server.uri());
    let events: Vec<ModelEvent> = provider
        .stream(anthropic_request("claude-sonnet-4-5"))
        .collect()
        .await;
    match events.as_slice() {
        [ModelEvent::Error(err)] => {
            assert_eq!(err.kind, ErrorKind::Upstream);
            assert!(!err.retryable);
            assert_eq!(err.phase, Some(ErrorPhase::Stream));
            assert!(err.message.contains("message_stop"));
        }
        other => panic!("expected truncated stream error, got {other:?}"),
    }

    let server = MockServer::start().await;
    let body = "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n";
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(sse_template(body))
        .mount(&server)
        .await;
    let provider = OpenAiChatProvider::new("test-key").with_base_url(server.uri());
    let events: Vec<ModelEvent> = provider.stream(openai_request("gpt-4o")).collect().await;
    assert!(
        matches!(
            events.first(),
            Some(ModelEvent::TextDelta { index: 0, delta }) if delta == "hi"
        ),
        "events: {events:?}"
    );
    match events.last() {
        Some(ModelEvent::Error(err)) => {
            assert_eq!(err.kind, ErrorKind::Upstream);
            assert!(!err.retryable);
            assert_eq!(err.phase, Some(ErrorPhase::Stream));
            assert!(err.message.contains("before [DONE]"));
        }
        other => panic!("expected truncated stream error, got {other:?}"),
    }
}

#[tokio::test]
async fn stream_error_frames_classify_rate_limits() {
    let server = MockServer::start().await;
    let body = "data: {\"error\":{\"message\":\"Rate limit reached\",\"code\":\"rate_limit_exceeded\"}}\n\n";
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(sse_template(body))
        .mount(&server)
        .await;
    let provider = OpenAiChatProvider::new("test-key").with_base_url(server.uri());
    let events: Vec<ModelEvent> = provider.stream(openai_request("gpt-4o")).collect().await;
    match events.as_slice() {
        [ModelEvent::Error(err)] => {
            assert_eq!(err.kind, ErrorKind::RateLimit, "error: {err:?}");
            assert!(err.retryable);
            assert_eq!(err.phase, Some(ErrorPhase::Stream));
            assert_eq!(err.provider_code.as_deref(), Some("rate_limit_exceeded"));
            assert!(err.message.contains("openai stream error"));
        }
        other => panic!("expected rate limit error, got {other:?}"),
    }

    let server = MockServer::start().await;
    let body = "event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"rate_limit_error\",\"message\":\"Number of request tokens has exceeded your rate limit\"}}\n\n";
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(sse_template(body))
        .mount(&server)
        .await;
    let provider = AnthropicMessagesProvider::new("test-key").with_base_url(server.uri());
    let events: Vec<ModelEvent> = provider
        .stream(anthropic_request("claude-sonnet-4-5"))
        .collect()
        .await;
    match events.as_slice() {
        [ModelEvent::Error(err)] => {
            assert_eq!(err.kind, ErrorKind::RateLimit);
            assert!(err.retryable);
            assert_eq!(err.phase, Some(ErrorPhase::Stream));
            assert_eq!(err.provider_code.as_deref(), Some("rate_limit_error"));
            assert!(err.message.contains("anthropic stream error"));
        }
        other => panic!("expected rate limit error, got {other:?}"),
    }
}

#[tokio::test]
async fn http_413_request_too_large_is_context_overflow() {
    let (err, _) = anthropic_error_for(
        413,
        &[],
        anthropic_body("request_too_large", "Request exceeds the maximum size"),
    )
    .await;
    assert_eq!(err.kind, ErrorKind::ContextOverflow, "error: {err:?}");
    assert!(!err.retryable);
    assert_eq!(loom_providers::http_status_of(&err), Some(413));
}

#[tokio::test]
async fn invalid_tool_arguments_json_becomes_malformed_tool_call_message() {
    let server = MockServer::start().await;
    let body = "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"function\":{\"name\":\"read\",\"arguments\":\"{bad\"}}]}}]}\n\ndata: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\ndata: [DONE]\n\n";
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(sse_template(body))
        .mount(&server)
        .await;
    let provider = OpenAiChatProvider::new("test-key").with_base_url(server.uri());
    let events: Vec<ModelEvent> = provider.stream(openai_request("gpt-4o")).collect().await;
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, ModelEvent::Error(_))),
        "malformed tool arguments must not abort the stream: {events:?}"
    );
    match events.last() {
        Some(ModelEvent::Message(msg)) => {
            assert_eq!(msg.stop_reason, Some(loom_core::StopReason::ToolUse));
            match msg.content.as_slice() {
                [
                    loom_core::ContentBlock::ToolCall {
                        id,
                        name,
                        arguments,
                        arguments_error: Some(err),
                    },
                ] => {
                    assert_eq!(id, "call_1");
                    assert_eq!(name, "read");
                    assert_eq!(arguments, &serde_json::json!({}));
                    assert!(err.contains("invalid tool arguments JSON"), "{err}");
                }
                other => panic!("expected malformed ToolCall block, got {other:?}"),
            }
        }
        other => panic!("expected terminal message, got {other:?}"),
    }
}
