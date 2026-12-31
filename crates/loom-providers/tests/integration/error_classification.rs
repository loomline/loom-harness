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
async fn malformed_sse_json_is_retryable_stream_transport_error() {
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
            assert!(err.retryable);
            assert_eq!(err.phase, Some(ErrorPhase::Stream));
            assert!(
                err.message.contains("invalid JSON"),
                "message: {}",
                err.message
            );
        }
        other => panic!("expected stream transport error, got {other:?}"),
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
            assert!(err.retryable);
            assert_eq!(err.phase, Some(ErrorPhase::Stream));
            assert!(err.message.contains("invalid JSON"));
        }
        other => panic!("expected stream transport error, got {other:?}"),
    }
}

#[tokio::test]
async fn truncated_stream_is_retryable_stream_transport_error() {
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
            assert!(err.retryable);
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
            assert!(err.retryable);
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

#[tokio::test]
async fn http_should_retry_false_disables_transient_retry_and_sets_request_id() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("x-should-retry", "true")
                .append_header("x-should-retry", "false")
                .insert_header("retry-after-ms", "250")
                .insert_header("x-request-id", "req_abc123")
                .set_body_json(anthropic_body("rate_limit_error", "slow down")),
        )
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
            assert!(!err.retryable, "x-should-retry: false must fail closed");
            assert_eq!(err.retry_after_ms, Some(250));
            assert_eq!(err.request_id.as_deref(), Some("req_abc123"));
            assert_eq!(loom_providers::http_status_of(err), Some(429));
        }
        other => panic!("expected single error event, got {other:?}"),
    }
}

#[tokio::test]
async fn http_401_refresh_proceeds_even_with_should_retry_false() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct OneShotRefresh(AtomicUsize);

    #[async_trait::async_trait]
    impl loom_providers::AuthProvider for OneShotRefresh {
        async fn apply_auth(
            &self,
            parts: &mut loom_providers::RequestParts,
        ) -> Result<(), LoomError> {
            parts.set_header("authorization", "Bearer stale");
            Ok(())
        }

        async fn on_unauthorized(&self) -> Result<bool, LoomError> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(true)
        }
    }

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(
            ResponseTemplate::new(401)
                .insert_header("x-should-retry", "false")
                .insert_header("request-id", "req_401")
                .set_body_json(anthropic_body("authentication_error", "expired")),
        )
        .mount(&server)
        .await;
    let auth = Arc::new(OneShotRefresh(AtomicUsize::new(0)));
    let provider: Arc<dyn ModelProvider> = Arc::new(
        AnthropicMessagesProvider::from_api_key("ignored")
            .with_auth_provider(auth.clone())
            .with_base_url(server.uri()),
    );
    // Raw transport stays strictly single-attempt (no refresh, non-retryable).
    let raw_events: Vec<ModelEvent> = provider
        .stream(anthropic_request("claude-sonnet-4-5"))
        .collect()
        .await;
    assert_eq!(auth.0.load(Ordering::SeqCst), 0);
    match raw_events.as_slice() {
        [ModelEvent::Error(err)] => {
            assert_eq!(err.kind, ErrorKind::Auth);
            assert!(!err.retryable);
            assert_eq!(loom_providers::http_status_of(err), Some(401));
            assert_eq!(err.request_id.as_deref(), Some("req_401"));
        }
        other => panic!("expected single non-retryable auth error, got {other:?}"),
    }

    // CredentialRefreshMiddleware still refreshes once even when x-should-retry: false.
    let middleware = loom_providers::CredentialRefreshMiddleware::new(auth.clone());
    let req = anthropic_request("claude-sonnet-4-5");
    let attempt = req.attempt.clone();
    let exec = loom_core::ExecutionRef::new("t", "a", "i");
    let ctrl = loom_core::ExecutionControl::new(attempt.cancel.clone());
    let ctx = loom_core::MiddlewareContext::new(
        &exec,
        &ctrl,
        Some(&attempt),
        loom_core::MiddlewarePoint::ModelCall,
        4,
    );
    let provider_for_next = Arc::clone(&provider);
    let next = loom_core::Next::new(
        loom_core::MiddlewarePoint::ModelCall,
        "credential_refresh",
        4,
        move |req| {
            let p = Arc::clone(&provider_for_next);
            Box::pin(async move { p.stream(req) })
        },
    );
    let events: Vec<ModelEvent> = loom_core::Middleware::model_call(&middleware, &ctx, req, next)
        .await
        .collect()
        .await;
    assert_eq!(auth.0.load(Ordering::SeqCst), 1);
    match events.as_slice() {
        [ModelEvent::Error(err)] => {
            assert_eq!(err.kind, ErrorKind::Auth);
            assert!(!err.retryable);
            assert_eq!(loom_providers::http_status_of(err), Some(401));
            assert_eq!(err.request_id.as_deref(), Some("req_401"));
        }
        other => panic!("expected single error event after refresh, got {other:?}"),
    }
    assert_eq!(
        server.received_requests().await.unwrap().len(),
        3,
        "1 raw request + 1 initial + 1 post-refresh retry"
    );
}

#[tokio::test]
async fn anthropic_model_context_window_exceeded_splits_zero_content_and_post_content() {
    // Zero-content phase -> ContextOverflow so CompactionMiddleware can compact and retry.
    let server = MockServer::start().await;
    let zero_content = concat!(
        "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":100,\"output_tokens\":0}}}\n\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"model_context_window_exceeded\"},\"usage\":{\"output_tokens\":0}}\n\n",
        "data: {\"type\":\"message_stop\"}\n\n"
    );
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(sse_template(zero_content))
        .mount(&server)
        .await;
    let provider = AnthropicMessagesProvider::new("test-key").with_base_url(server.uri());
    let events: Vec<ModelEvent> = provider
        .stream(anthropic_request("claude-sonnet-4-5"))
        .collect()
        .await;
    match events.as_slice() {
        [ModelEvent::Error(err)] => {
            assert_eq!(err.kind, ErrorKind::ContextOverflow);
            assert!(!err.retryable);
            assert_eq!(err.phase, Some(ErrorPhase::Stream));
            assert_eq!(
                err.provider_code.as_deref(),
                Some("model_context_window_exceeded")
            );
        }
        other => panic!("expected ContextOverflow error, got {other:?}"),
    }

    // Post-content phase -> StopReason::MaxTokens preserving partial content.
    let server = MockServer::start().await;
    let post_content = concat!(
        "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":100,\"output_tokens\":0}}}\n\n",
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"partial\"}}\n\n",
        "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"model_context_window_exceeded\"},\"usage\":{\"output_tokens\":5}}\n\n",
        "data: {\"type\":\"message_stop\"}\n\n"
    );
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(sse_template(post_content))
        .mount(&server)
        .await;
    let provider = AnthropicMessagesProvider::new("test-key").with_base_url(server.uri());
    let events: Vec<ModelEvent> = provider
        .stream(anthropic_request("claude-sonnet-4-5"))
        .collect()
        .await;
    let message = events
        .iter()
        .find_map(|event| match event {
            ModelEvent::Message(msg) => Some(msg),
            _ => None,
        })
        .expect("post-content overflow must finalize partial message");
    assert_eq!(message.stop_reason, Some(loom_core::StopReason::MaxTokens));
    assert_eq!(
        message.content,
        vec![loom_core::ContentBlock::text("partial")]
    );
}

#[tokio::test]
async fn retry_middleware_handles_content_filter_cancelled_and_stream_eof_properly() {
    use loom_core::middleware::BoxFuture;
    use loom_core::{MiddlewareRegistry, ModelStream, RetryConfig, RetryMiddleware};
    use std::sync::Arc;
    use std::time::Duration;

    async fn run_with_retry(sse: &str, sse_headers: &[(&str, &str)]) -> (Vec<ModelEvent>, usize) {
        let server = MockServer::start().await;
        let mut template = sse_template(sse);
        for (name, value) in sse_headers {
            template = template.insert_header(*name, *value);
        }
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .respond_with(template)
            .mount(&server)
            .await;
        let provider =
            Arc::new(AnthropicMessagesProvider::new("test-key").with_base_url(server.uri()));
        let terminal_provider = provider.clone();
        let terminal = move |req: ModelRequest| -> BoxFuture<'static, ModelStream> {
            let p = terminal_provider.clone();
            Box::pin(async move { p.stream(req) })
        };
        let registry = MiddlewareRegistry::new().with(Arc::new(RetryMiddleware::new(
            RetryConfig::new(2, Duration::from_millis(1), Duration::from_millis(5))
                .with_jitter(false),
        )));
        let events = registry
            .run_model_call(anthropic_request("claude-sonnet-4-5"), terminal)
            .await
            .collect()
            .await;
        let requests = server.received_requests().await.unwrap().len();
        (events, requests)
    }

    // Zero-content refusal -> non-retryable ContentFiltered (1 request).
    let (events, requests) = run_with_retry(
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"refusal\"},\"usage\":{\"output_tokens\":0}}\n\ndata: {\"type\":\"message_stop\"}\n\n",
        &[],
    )
    .await;
    assert_eq!(requests, 1);
    assert!(matches!(
        events.last(),
        Some(ModelEvent::Error(e)) if e.kind == ErrorKind::ContentFiltered && !e.retryable
    ));

    // Pre-content invalid SSE JSON -> retried up to max_retries (3 requests).
    let (events, requests) = run_with_retry("data: {bad\n\n", &[]).await;
    assert_eq!(requests, 3);
    assert!(matches!(
        events.last(),
        Some(ModelEvent::Error(e)) if e.kind == ErrorKind::Upstream && e.retryable
    ));

    // Pre-content invalid SSE JSON with x-should-retry: false -> 1 request.
    let (events, requests) = run_with_retry("data: {bad\n\n", &[("x-should-retry", "false")]).await;
    assert_eq!(requests, 1);
    assert!(matches!(
        events.last(),
        Some(ModelEvent::Error(e)) if e.kind == ErrorKind::Upstream && !e.retryable
    ));

    // Post-content EOF -> NOT retried (1 request).
    let (events, requests) = run_with_retry(
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"hi\"}}\n\n",
        &[],
    )
    .await;
    assert_eq!(requests, 1);
    assert!(matches!(events.first(), Some(ModelEvent::TextDelta { .. })));
    assert!(matches!(events.last(), Some(ModelEvent::Error(_))));
}
