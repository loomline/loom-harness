use std::sync::{Arc, Mutex};

use futures::StreamExt;
use loom_core::{CancellationToken, Message, ModelEvent, ModelProvider, ModelRequest};
use loom_providers::{
    AnthropicMessagesProvider, OpenAiChatProvider, ProviderHttpResponseObservation,
    ProviderResponseObserver, redact_response_headers,
};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

#[derive(Default)]
struct RecordingObserver {
    observations: Mutex<Vec<ProviderHttpResponseObservation>>,
}

impl RecordingObserver {
    fn snapshot(&self) -> Vec<ProviderHttpResponseObservation> {
        self.observations.lock().unwrap().clone()
    }
}

impl ProviderResponseObserver for RecordingObserver {
    fn on_response(&self, observation: &ProviderHttpResponseObservation) {
        self.observations.lock().unwrap().push(observation.clone());
    }
}

struct PanickingObserver;

impl ProviderResponseObserver for PanickingObserver {
    fn on_response(&self, _observation: &ProviderHttpResponseObservation) {
        panic!("observer boom");
    }
}

#[test]
fn redact_response_headers_keeps_operational_headers_and_strips_secrets() {
    let mut raw = HeaderMap::new();
    let entries = [
        ("x-request-id", "req_123"),
        ("request-id", "r_456"),
        ("retry-after", "2"),
        ("x-ratelimit-remaining-tokens", "9000"),
        ("anthropic-ratelimit-requests-remaining", "42"),
        ("openai-processing-ms", "15"),
        ("content-type", "text/event-stream"),
        ("authorization", "Bearer secret"),
        ("proxy-authorization", "Basic secret"),
        ("cookie", "sid=abc"),
        ("set-cookie", "sid=xyz; HttpOnly"),
        ("x-api-key", "sk-secret"),
        ("api-key", "sk-secret"),
        ("x-auth-token", "tok-secret"),
        ("openai-secret", "nope"),
        ("openai-api-key", "nope"),
        ("openai-token", "nope"),
        ("x-custom-unlisted", "nope"),
    ];
    for (k, v) in entries {
        raw.insert(
            HeaderName::from_bytes(k.as_bytes()).unwrap(),
            HeaderValue::from_str(v).unwrap(),
        );
    }

    let redacted = redact_response_headers(&raw);
    assert_eq!(
        redacted.get("x-request-id").map(String::as_str),
        Some("req_123")
    );
    assert_eq!(
        redacted.get("request-id").map(String::as_str),
        Some("r_456")
    );
    assert_eq!(redacted.get("retry-after").map(String::as_str), Some("2"));
    assert_eq!(
        redacted
            .get("x-ratelimit-remaining-tokens")
            .map(String::as_str),
        Some("9000")
    );
    assert_eq!(
        redacted
            .get("anthropic-ratelimit-requests-remaining")
            .map(String::as_str),
        Some("42")
    );
    assert_eq!(
        redacted.get("openai-processing-ms").map(String::as_str),
        Some("15")
    );
    assert_eq!(
        redacted.get("content-type").map(String::as_str),
        Some("text/event-stream")
    );
    for forbidden in [
        "authorization",
        "proxy-authorization",
        "cookie",
        "set-cookie",
        "x-api-key",
        "api-key",
        "x-auth-token",
        "openai-secret",
        "openai-api-key",
        "openai-token",
        "x-custom-unlisted",
    ] {
        assert!(
            !redacted.contains_key(forbidden),
            "sensitive/unlisted header `{forbidden}` must be stripped"
        );
    }
}

#[tokio::test]
async fn response_observer_records_success_ttft_latency_usage_and_redacted_headers() {
    let server = MockServer::start().await;
    let body = concat!(
        "data: {\"id\":\"chatcmpl-1\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"}}]}\n\n",
        "data: {\"id\":\"chatcmpl-1\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":12,\"completion_tokens\":5}}\n\n",
        "data: [DONE]\n\n",
    );
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .insert_header("x-request-id", "req-ok-1")
                .insert_header("openai-processing-ms", "17")
                .insert_header("set-cookie", "session=secret")
                .insert_header("authorization", "Bearer leak")
                .set_body_string(body),
        )
        .mount(&server)
        .await;

    let observer = Arc::new(RecordingObserver::default());
    let provider = OpenAiChatProvider::new("sk-test")
        .with_base_url(format!("{}/v1", server.uri()))
        .with_response_observer(observer.clone());

    let request = ModelRequest {
        model: "gpt-4o-mini".to_string(),
        messages: vec![Message::user("hello")],
        attempt: loom_core::ModelAttemptContext::from_cancel(CancellationToken::new()),
        ..Default::default()
    };
    let events: Vec<_> = provider.stream(request).collect().await;
    assert!(events.iter().any(|e| matches!(e, ModelEvent::Message(_))));

    let recorded = observer.snapshot();
    assert_eq!(recorded.len(), 1);
    let obs = &recorded[0];
    assert_eq!(obs.provider, "openai");
    assert_eq!(obs.model, "gpt-4o-mini");
    assert_eq!(obs.status, 200);
    assert!(obs.ttft_ms.is_some());
    assert!(obs.latency_ms >= obs.ttft_ms.unwrap());
    let usage = obs.usage.expect("usage captured");
    assert_eq!(usage.input_tokens, 12);
    assert_eq!(usage.output_tokens, 5);
    assert!(obs.error_summary.is_none());
    assert_eq!(
        obs.headers.get("x-request-id").map(String::as_str),
        Some("req-ok-1")
    );
    assert_eq!(
        obs.headers.get("openai-processing-ms").map(String::as_str),
        Some("17")
    );
    assert!(!obs.headers.contains_key("set-cookie"));
    assert!(!obs.headers.contains_key("authorization"));
}

#[tokio::test]
async fn response_observer_records_http_429_and_500_error_summary_and_retry_after() {
    for (status, retry_after, body, expected_fragment) in [
        (
            429u16,
            Some("3"),
            r#"{"error":{"message":"rate limit reached"}}"#,
            "rate limit reached",
        ),
        (
            500u16,
            None,
            r#"{"error":{"message":"upstream failure"}}"#,
            "upstream failure",
        ),
    ] {
        let server = MockServer::start().await;
        let mut response = ResponseTemplate::new(status)
            .insert_header("x-request-id", format!("req-{status}"))
            .insert_header("x-api-key", "should-not-leak")
            .set_body_string(body);
        if let Some(ra) = retry_after {
            response = response.insert_header("retry-after", ra);
        }
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .respond_with(response)
            .mount(&server)
            .await;

        let observer = Arc::new(RecordingObserver::default());
        let provider = AnthropicMessagesProvider::new("sk-ant-test")
            .with_base_url(server.uri())
            .with_response_observer(observer.clone());

        let request = ModelRequest {
            model: "claude-sonnet-4-5".to_string(),
            messages: vec![Message::user("hi")],
            attempt: loom_core::ModelAttemptContext::from_cancel(CancellationToken::new()),
            ..Default::default()
        };
        let events: Vec<_> = provider.stream(request).collect().await;
        assert!(matches!(events.as_slice(), [ModelEvent::Error(_)]));

        let recorded = observer.snapshot();
        assert_eq!(recorded.len(), 1);
        let obs = &recorded[0];
        assert_eq!(obs.provider, "anthropic");
        assert_eq!(obs.model, "claude-sonnet-4-5");
        assert_eq!(obs.status, status);
        assert!(obs.ttft_ms.is_none());
        assert!(obs.usage.is_none());
        assert!(
            obs.error_summary
                .as_deref()
                .is_some_and(|s| s.contains(expected_fragment))
        );
        assert_eq!(
            obs.headers.get("retry-after").map(String::as_str),
            retry_after
        );
        assert!(!obs.headers.contains_key("x-api-key"));
    }
}

#[tokio::test]
async fn panicking_response_observer_fails_open_and_preserves_stream_and_other_observers() {
    let server = MockServer::start().await;
    let body = concat!(
        "data: {\"id\":\"chatcmpl-2\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"safe\"}}]}\n\n",
        "data: {\"id\":\"chatcmpl-2\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]\n\n",
    );
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(body),
        )
        .mount(&server)
        .await;

    let trailing = Arc::new(RecordingObserver::default());
    let provider = OpenAiChatProvider::new("sk-test")
        .with_base_url(format!("{}/v1", server.uri()))
        .with_response_observer(Arc::new(PanickingObserver))
        .with_response_observer(trailing.clone());

    let request = ModelRequest {
        model: "gpt-4o-mini".to_string(),
        messages: vec![Message::user("hello")],
        attempt: loom_core::ModelAttemptContext::from_cancel(CancellationToken::new()),
        ..Default::default()
    };
    let events: Vec<_> = provider.stream(request).collect().await;
    assert!(events.iter().any(|e| matches!(
        e,
        ModelEvent::TextDelta { delta, .. } if delta == "safe"
    )));
    assert!(events.iter().any(|e| matches!(e, ModelEvent::Message(_))));
    assert_eq!(trailing.snapshot().len(), 1);
    assert_eq!(trailing.snapshot()[0].status, 200);
}
