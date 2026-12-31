use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use loom_core::{ContentBlock, ErrorKind, ErrorPhase, LoomError};
use loom_mcp::{
    HttpConfig, HttpTransport, McpClient, OAuthToken, OAuthTokenStore, ProgressSink, Transport,
};
use serde_json::{Value, json};
use wiremock::matchers::{body_partial_json, header, method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

fn json_response(id: u64, result: Value) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    }))
}

fn initialize_result() -> Value {
    json!({
        "protocolVersion": "2025-06-18",
        "capabilities": {},
        "serverInfo": {"name": "demo", "version": "2.0.0"},
    })
}

fn header_str<'a>(request: &'a Request, name: &str) -> Option<&'a str> {
    request
        .headers
        .get(name)
        .and_then(|value| value.to_str().ok())
}

fn body_json(request: &Request) -> Value {
    serde_json::from_slice(&request.body).unwrap()
}

#[derive(Default)]
struct MemTokenStore {
    token: Mutex<Option<OAuthToken>>,
    loaded_servers: Mutex<Vec<String>>,
}

impl OAuthTokenStore for MemTokenStore {
    fn load(&self, server: &str) -> Option<OAuthToken> {
        self.loaded_servers.lock().unwrap().push(server.to_string());
        self.token.lock().unwrap().clone()
    }

    fn save(&self, _server: &str, token: &OAuthToken) -> Result<(), LoomError> {
        *self.token.lock().unwrap() = Some(token.clone());
        Ok(())
    }

    fn clear(&self, _server: &str) -> Result<(), LoomError> {
        *self.token.lock().unwrap() = None;
        Ok(())
    }
}

#[tokio::test]
async fn http_initialize_session_propagation_and_tool_calls() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/mcp"))
        .and(body_partial_json(json!({"method": "initialize"})))
        .respond_with(
            json_response(1, initialize_result()).insert_header("Mcp-Session-Id", "sess-123"),
        )
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/mcp"))
        .and(body_partial_json(
            json!({"method": "notifications/initialized"}),
        ))
        .respond_with(ResponseTemplate::new(202))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/mcp"))
        .and(body_partial_json(json!({"method": "tools/list"})))
        .respond_with(json_response(
            2,
            json!({"tools": [{"name": "echo", "description": "Echo", "inputSchema": {"type": "object"}}]}),
        ))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/mcp"))
        .and(body_partial_json(json!({"method": "tools/call"})))
        .respond_with(json_response(
            3,
            json!({"content": [{"type": "text", "text": "42"}], "isError": false}),
        ))
        .mount(&server)
        .await;

    let config =
        HttpConfig::new(format!("{}/mcp", server.uri())).with_header("x-api-key", "secret");
    let client = McpClient::connect_http(config).await.unwrap();

    assert_eq!(client.server_info().name, "demo");
    assert_eq!(client.server_info().version.as_deref(), Some("2.0.0"));

    let tools = client.list_tools().await.unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].name, "echo");

    let result = client
        .call_tool("echo", json!({"text": "hi"}))
        .await
        .unwrap();
    assert!(!result.is_error);
    assert_eq!(result.content, vec![loom_core::ContentBlock::text("42")]);

    let received = server.received_requests().await.unwrap();
    let methods: Vec<String> = received
        .iter()
        .map(|req| body_json(req)["method"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(
        methods,
        vec![
            "initialize",
            "notifications/initialized",
            "tools/list",
            "tools/call"
        ]
    );

    let init = &received[0];
    assert_eq!(header_str(init, "x-api-key"), Some("secret"));
    assert_eq!(header_str(init, "content-type"), Some("application/json"));
    let accept = header_str(init, "accept").unwrap();
    assert!(accept.contains("application/json"));
    assert!(accept.contains("text/event-stream"));
    assert_eq!(header_str(init, "mcp-session-id"), None);
    assert_eq!(body_json(init)["jsonrpc"], "2.0");
    assert_eq!(body_json(init)["id"], 1);

    for req in &received[1..] {
        assert_eq!(header_str(req, "mcp-session-id"), Some("sess-123"));
        assert_eq!(header_str(req, "x-api-key"), Some("secret"));
    }
    let notification = body_json(&received[1]);
    assert!(notification.get("id").is_none());
    assert_eq!(notification["jsonrpc"], "2.0");

    let call = body_json(&received[3]);
    assert_eq!(
        call["params"],
        json!({"name": "echo", "arguments": {"text": "hi"}})
    );
}

#[tokio::test]
async fn http_sse_response_skips_notifications_and_joins_multiline_data() {
    let server = MockServer::start().await;
    let sse_body = concat!(
        ": keep-alive comment\n",
        "event: message\n",
        "data: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\",\"params\":{\"progress\":1}}\n",
        "\n",
        "event: message\n",
        "id: evt-5\n",
        "data: {\"jsonrpc\":\"2.0\",\n",
        "data: \"id\":1,\"result\":{\"tools\":[{\"name\":\"sse-tool\",\"description\":\"From SSE\"}]}}\n",
        "\n",
    );
    Mock::given(method("POST"))
        .and(path("/mcp"))
        .and(body_partial_json(json!({"method": "tools/list"})))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(sse_body, "text/event-stream; charset=utf-8"),
        )
        .mount(&server)
        .await;

    let transport = HttpTransport::new(HttpConfig::new(format!("{}/mcp", server.uri())));
    let result = transport.request("tools/list", json!({})).await.unwrap();
    assert_eq!(result["tools"][0]["name"], "sse-tool");
    assert_eq!(result["tools"][0]["description"], "From SSE");
}

#[tokio::test]
async fn http_sse_skips_empty_and_non_json_keepalive_frames() {
    let server = MockServer::start().await;
    let sse_body = concat!(
        ": keep-alive comment\n",
        "\n",
        "data:\n",
        "\n",
        "data: ping\n",
        "\n",
        "data: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"ok\":true}}\n",
        "\n",
        "data: trailing non-json\n",
        "\n",
    );
    Mock::given(method("POST"))
        .and(path("/mcp"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(sse_body, "text/event-stream"))
        .mount(&server)
        .await;

    let transport = HttpTransport::new(HttpConfig::new(format!("{}/mcp", server.uri())));
    let result = transport.request("tools/list", json!({})).await.unwrap();
    assert_eq!(result, json!({"ok": true}));
}

#[tokio::test]
async fn http_sse_matches_numeric_string_ids_and_progress_tokens() {
    let server = MockServer::start().await;
    let sse_body = concat!(
        "data: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\",\"params\":{\"progressToken\":\"1\",\"progress\":1}}\n",
        "\n",
        "data: {\"jsonrpc\":\"2.0\",\"id\":\"1\",\"result\":{\"ok\":true}}\n",
        "\n",
    );
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(sse_body, "text/event-stream"))
        .mount(&server)
        .await;

    let transport = HttpTransport::new(HttpConfig::new(format!("{}/mcp", server.uri())));
    let seen: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let sink: ProgressSink = {
        let seen = seen.clone();
        Arc::new(move |params| seen.lock().unwrap().push(params))
    };
    let result = transport
        .request_with_progress(
            "tools/list",
            json!({"_meta": {"progressToken": 1}}),
            Some(sink),
        )
        .await
        .unwrap();
    assert_eq!(result, json!({"ok": true}));
    assert_eq!(seen.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn http_json_response_matches_numeric_string_ids() {
    let server = MockServer::start().await;
    struct StringIdHandler;
    impl Respond for StringIdHandler {
        fn respond(&self, request: &Request) -> ResponseTemplate {
            let body = body_json(request);
            match body["method"].as_str().unwrap_or("") {
                "notifications/initialized" => ResponseTemplate::new(202),
                "initialize" => {
                    let id = body["id"].as_u64().unwrap();
                    ResponseTemplate::new(200).set_body_json(json!({
                        "jsonrpc": "2.0",
                        "id": id.to_string(),
                        "result": initialize_result(),
                    }))
                }
                "tools/list" => {
                    let id = body["id"].as_u64().unwrap();
                    ResponseTemplate::new(200).set_body_json(json!({
                        "jsonrpc": "2.0",
                        "id": id.to_string(),
                        "result": {"tools": [{"name": "echo"}]},
                    }))
                }
                _ => ResponseTemplate::new(400),
            }
        }
    }
    Mock::given(method("POST"))
        .respond_with(StringIdHandler)
        .mount(&server)
        .await;

    let client = McpClient::connect_http(HttpConfig::new(format!("{}/mcp", server.uri())))
        .await
        .unwrap();
    let tools = client.list_tools().await.unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].name, "echo");
}

#[tokio::test]
async fn http_sse_stream_without_matching_response_errors() {
    let server = MockServer::start().await;
    let sse_body = concat!(
        "data: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/finished\"}\n",
        "\n",
    );
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(sse_body, "text/event-stream"))
        .mount(&server)
        .await;

    let transport = HttpTransport::new(HttpConfig::new(format!("{}/mcp", server.uri())));
    let err = transport
        .request("tools/list", json!({}))
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Internal);
    assert!(!err.retryable);
    assert_eq!(err.message, "mcp http stream ended without response");
    assert_eq!(err.phase, Some(ErrorPhase::Protocol));
}

#[tokio::test]
async fn http_oauth_bearer_header_from_token_store() {
    let server = MockServer::start().await;
    struct EchoIdHandler;
    impl Respond for EchoIdHandler {
        fn respond(&self, request: &Request) -> ResponseTemplate {
            let body = body_json(request);
            ResponseTemplate::new(200).set_body_json(json!({
                "jsonrpc": "2.0",
                "id": body["id"],
                "result": {"tools": []},
            }))
        }
    }
    Mock::given(method("POST"))
        .and(path("/mcp"))
        .and(header("authorization", "Bearer tok-abc"))
        .respond_with(EchoIdHandler)
        .mount(&server)
        .await;

    let store = Arc::new(MemTokenStore::default());
    *store.token.lock().unwrap() = Some(OAuthToken {
        access_token: "tok-abc".into(),
        refresh_token: Some("refresh-1".into()),
        expires_at: Some(1_900_000_000),
        token_type: Some("Bearer".into()),
    });
    let config =
        HttpConfig::new(format!("{}/mcp", server.uri())).with_oauth(store.clone(), "github");
    let transport = HttpTransport::new(config);
    let result = transport.request("tools/list", json!({})).await.unwrap();
    assert_eq!(result, json!({"tools": []}));
    assert_eq!(store.loaded_servers.lock().unwrap().as_slice(), &["github"]);

    // An unrecognized token_type falls back to Bearer.
    *store.token.lock().unwrap() = Some(OAuthToken {
        access_token: "tok-abc".into(),
        refresh_token: None,
        expires_at: None,
        token_type: Some("custom".into()),
    });
    let result = transport.request("tools/list", json!({})).await.unwrap();
    assert_eq!(result, json!({"tools": []}));

    // Without a stored token no Authorization header is sent.
    let server2 = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(json_response(1, json!({"tools": []})))
        .mount(&server2)
        .await;
    let empty_store = Arc::new(MemTokenStore::default());
    let transport = HttpTransport::new(
        HttpConfig::new(format!("{}/mcp", server2.uri())).with_oauth(empty_store, "github"),
    );
    transport.request("tools/list", json!({})).await.unwrap();
    let received = server2.received_requests().await.unwrap();
    assert_eq!(header_str(&received[0], "authorization"), None);
}

#[tokio::test]
async fn http_non_2xx_errors_include_status_and_body() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(body_partial_json(json!({"method": "tools/list"})))
        .respond_with(ResponseTemplate::new(500).set_body_string("upstream exploded"))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(body_partial_json(
            json!({"method": "notifications/initialized"}),
        ))
        .respond_with(ResponseTemplate::new(503).set_body_string("try later"))
        .mount(&server)
        .await;
    // A huge body is truncated in the rendered error.
    Mock::given(method("POST"))
        .and(body_partial_json(json!({"method": "tools/call"})))
        .respond_with(ResponseTemplate::new(400).set_body_string("x".repeat(2000)))
        .mount(&server)
        .await;

    let transport = HttpTransport::new(HttpConfig::new(format!("{}/mcp", server.uri())));

    let err = transport
        .request("tools/list", json!({}))
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Upstream);
    assert!(err.retryable);
    assert_eq!(loom_providers::http_status_of(&err), Some(500));
    assert_eq!(err.phase, Some(ErrorPhase::Transport));
    assert!(err.message.contains("HTTP 500"), "{}", err.message);
    assert!(err.message.contains("upstream exploded"), "{}", err.message);

    let err = transport
        .notify("notifications/initialized", None)
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Upstream);
    assert!(err.retryable);
    assert_eq!(loom_providers::http_status_of(&err), Some(503));
    assert!(err.message.contains("HTTP 503"), "{}", err.message);
    assert!(err.message.contains("try later"), "{}", err.message);

    let err = transport
        .request("tools/call", json!({}))
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::InvalidRequest);
    assert!(!err.retryable);
    assert_eq!(loom_providers::http_status_of(&err), Some(400));
    assert!(err.message.contains("HTTP 400"), "{}", err.message);
    assert!(
        err.message.ends_with("..."),
        "body should be truncated: {}",
        err.message
    );
    assert!(
        err.message.len() < 700,
        "body should be bounded: {}",
        err.message
    );
}

#[tokio::test]
async fn http_401_preserves_www_authenticate_header_in_error_details() {
    let server = MockServer::start().await;
    let challenge =
        "Bearer resource_metadata=\"https://auth.example/.well-known/oauth-protected-resource\"";
    Mock::given(method("POST"))
        .and(path("/mcp"))
        .respond_with(
            ResponseTemplate::new(401)
                .insert_header("WWW-Authenticate", challenge)
                .set_body_string("unauthorized"),
        )
        .mount(&server)
        .await;
    let transport = HttpTransport::new(HttpConfig::new(format!("{}/mcp", server.uri())));
    let err = transport
        .request("tools/list", json!({}))
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Auth, "{err:?}");
    assert_eq!(loom_providers::http_status_of(&err), Some(401));
    assert_eq!(
        err.details
            .as_ref()
            .and_then(|details| details.get("www_authenticate"))
            .and_then(Value::as_str),
        Some(challenge),
        "{err:?}"
    );
}

#[tokio::test]
async fn http_status_classification_maps_kinds_and_retry_after() {
    let server = MockServer::start().await;
    let cases: &[(&str, u16, Option<&str>)] = &[
        ("auth/401", 401, None),
        ("auth/403", 403, None),
        ("missing", 404, None),
        ("invalid", 422, None),
        ("timeout", 408, None),
        ("timeout-retry", 408, Some("4")),
        ("limited", 429, Some("3")),
        ("limited-plain", 429, None),
    ];
    for (method_name, status, retry_after) in cases {
        let mut template = ResponseTemplate::new(*status).set_body_string("nope");
        if let Some(value) = retry_after {
            template = template.insert_header("Retry-After", *value);
        }
        Mock::given(method("POST"))
            .and(body_partial_json(json!({ "method": method_name })))
            .respond_with(template)
            .mount(&server)
            .await;
    }
    let transport = HttpTransport::new(HttpConfig::new(format!("{}/mcp", server.uri())));

    let err = transport.request("auth/401", json!({})).await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::Auth);
    assert!(!err.retryable);
    assert_eq!(loom_providers::http_status_of(&err), Some(401));

    let err = transport.request("auth/403", json!({})).await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::Auth);
    assert!(!err.retryable);
    assert_eq!(loom_providers::http_status_of(&err), Some(403));

    let err = transport.request("missing", json!({})).await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::NotFound);
    assert!(!err.retryable);
    assert_eq!(loom_providers::http_status_of(&err), Some(404));

    let err = transport.request("invalid", json!({})).await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::InvalidRequest);
    assert!(!err.retryable);
    assert_eq!(loom_providers::http_status_of(&err), Some(422));

    let err = transport.request("timeout", json!({})).await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::Timeout);
    assert!(err.retryable);
    assert_eq!(loom_providers::http_status_of(&err), Some(408));
    assert_eq!(err.retry_after_ms, None);

    let err = transport
        .request("timeout-retry", json!({}))
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Timeout);
    assert!(err.retryable);
    assert_eq!(loom_providers::http_status_of(&err), Some(408));
    assert_eq!(err.retry_after_ms, Some(4000));

    let err = transport.request("limited", json!({})).await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::RateLimit);
    assert!(err.retryable);
    assert_eq!(loom_providers::http_status_of(&err), Some(429));
    assert_eq!(err.retry_after_ms, Some(3000));

    let err = transport
        .request("limited-plain", json!({}))
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::RateLimit);
    assert!(err.retryable);
    assert_eq!(err.retry_after_ms, None);
}

#[tokio::test]
async fn http_request_timeout_returns_timeout_error() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(2)))
        .mount(&server)
        .await;
    let config = HttpConfig::new(format!("{}/mcp", server.uri()))
        .with_request_timeout(Duration::from_millis(50));
    let transport = HttpTransport::new(config);
    let started = Instant::now();
    let err = transport
        .request("tools/list", json!({}))
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Timeout);
    assert!(err.retryable);
    assert_eq!(err.phase, Some(ErrorPhase::Transport));
    assert!(
        err.message.contains("mcp http request failed"),
        "{}",
        err.message
    );
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "timeout should fire promptly, took {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn http_sse_forwards_matching_progress_to_sink() {
    let server = MockServer::start().await;
    let sse_body = concat!(
        "data: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\",\"params\":{\"progressToken\":\"tok-1\",\"progress\":1,\"total\":2}}\n",
        "\n",
        "data: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\",\"params\":{\"progressToken\":\"other\",\"progress\":9}}\n",
        "\n",
        "data: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\",\"params\":{\"progressToken\":\"tok-1\",\"progress\":2,\"total\":2}}\n",
        "\n",
        "data: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"content\":[{\"type\":\"text\",\"text\":\"ok\"}],\"isError\":false}}\n",
        "\n",
    );
    Mock::given(method("POST"))
        .and(body_partial_json(json!({"method": "tools/call"})))
        .respond_with(ResponseTemplate::new(200).set_body_raw(sse_body, "text/event-stream"))
        .mount(&server)
        .await;

    let transport = HttpTransport::new(HttpConfig::new(format!("{}/mcp", server.uri())));
    let seen: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let sink: ProgressSink = {
        let seen = seen.clone();
        Arc::new(move |params| seen.lock().unwrap().push(params))
    };
    let result = transport
        .request_with_progress(
            "tools/call",
            json!({"name": "x", "arguments": {}, "_meta": {"progressToken": "tok-1"}}),
            Some(sink),
        )
        .await
        .unwrap();
    assert_eq!(result["content"][0]["text"], "ok");
    let seen = seen.lock().unwrap().clone();
    assert_eq!(
        seen,
        vec![
            json!({"progressToken": "tok-1", "progress": 1, "total": 2}),
            json!({"progressToken": "tok-1", "progress": 2, "total": 2}),
        ]
    );
}

#[tokio::test]
async fn http_without_session_header_omits_it_and_maps_rpc_errors() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/mcp"))
        .and(body_partial_json(json!({"method": "initialize"})))
        .respond_with(json_response(1, initialize_result()))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/mcp"))
        .and(body_partial_json(
            json!({"method": "notifications/initialized"}),
        ))
        .respond_with(ResponseTemplate::new(202))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/mcp"))
        .and(body_partial_json(json!({"method": "tools/list"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "jsonrpc": "2.0",
            "id": 2,
            "error": {"code": -32601, "message": "tools disabled"}
        })))
        .mount(&server)
        .await;

    let config = HttpConfig::new(format!("{}/mcp", server.uri())).with_header("x-custom", "yes");
    let client = McpClient::connect_http(config).await.unwrap();
    let err = client.list_tools().await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::ToolError);
    assert!(!err.retryable);
    assert_eq!(err.message, "mcp error -32601: tools disabled");
    assert_eq!(err.provider_code.as_deref(), Some("-32601"));
    assert_eq!(err.phase, Some(ErrorPhase::Protocol));

    let received = server.received_requests().await.unwrap();
    assert_eq!(received.len(), 3);
    for req in &received {
        assert_eq!(header_str(req, "mcp-session-id"), None);
        assert_eq!(header_str(req, "x-custom"), Some("yes"));
    }
}

struct TimeoutHandler;

impl Respond for TimeoutHandler {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let body = body_json(request);
        let id = body["id"].as_u64().unwrap_or(0);
        match body["method"].as_str().unwrap_or("") {
            "initialize" => json_response(id, initialize_result()),
            "notifications/initialized" => ResponseTemplate::new(202),
            "tools/call" => json_response(
                id,
                json!({"content": [{"type": "text", "text": "slow ok"}], "isError": false}),
            )
            .set_delay(Duration::from_millis(200)),
            _ => ResponseTemplate::new(400).set_body_string("unexpected method"),
        }
    }
}

#[tokio::test]
async fn http_with_request_timeout_applies_raised_and_lowered_timeouts() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/mcp"))
        .respond_with(TimeoutHandler)
        .mount(&server)
        .await;
    let config = HttpConfig::new(format!("{}/mcp", server.uri()))
        .with_request_timeout(Duration::from_millis(50));
    let client = McpClient::connect_http(config).await.unwrap();
    let client = client.with_request_timeout(Duration::from_secs(1));
    assert_eq!(client.request_timeout(), Duration::from_secs(1));
    let started = Instant::now();
    let result = client.call_tool("echo", json!({})).await.unwrap();
    assert_eq!(result.content, vec![ContentBlock::text("slow ok")]);
    assert!(
        started.elapsed() >= Duration::from_millis(150),
        "request should wait for the delayed response, took {:?}",
        started.elapsed()
    );

    let client = client.with_request_timeout(Duration::from_millis(50));
    let err = client.call_tool("echo", json!({})).await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::Timeout);
    assert!(err.retryable);
    assert_eq!(err.phase, Some(ErrorPhase::Transport));
}

type HeaderLog = Arc<Mutex<Vec<(String, Option<String>)>>>;

struct ProtocolHeaderHandler {
    log: HeaderLog,
    negotiated: Option<&'static str>,
}

impl Respond for ProtocolHeaderHandler {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let body = body_json(request);
        let method = body["method"].as_str().unwrap_or("").to_string();
        let id = body["id"].as_u64().unwrap_or(0);
        self.log.lock().unwrap().push((
            method.clone(),
            header_str(request, "mcp-protocol-version").map(str::to_string),
        ));
        match method.as_str() {
            "initialize" => {
                let mut result = initialize_result();
                if let Some(version) = self.negotiated {
                    result["protocolVersion"] = json!(version);
                } else {
                    result.as_object_mut().unwrap().remove("protocolVersion");
                }
                json_response(id, result)
            }
            "notifications/initialized" => ResponseTemplate::new(202),
            "tools/list" => json_response(id, json!({"tools": [{"name": "echo"}]})),
            _ => ResponseTemplate::new(400),
        }
    }
}

#[tokio::test]
async fn http_uses_server_negotiated_protocol_version_header() {
    let server = MockServer::start().await;
    let log = Arc::new(Mutex::new(Vec::new()));
    Mock::given(method("POST"))
        .respond_with(ProtocolHeaderHandler {
            log: log.clone(),
            negotiated: Some("2025-03-26"),
        })
        .mount(&server)
        .await;
    let client = McpClient::connect_http(HttpConfig::new(format!("{}/mcp", server.uri())))
        .await
        .unwrap();
    client.list_tools().await.unwrap();
    let log = log.lock().unwrap().clone();
    assert_eq!(
        log.iter()
            .map(|(method, _)| method.as_str())
            .collect::<Vec<_>>(),
        vec!["initialize", "notifications/initialized", "tools/list"]
    );
    assert_eq!(log[0].1.as_deref(), Some("2025-06-18"));
    assert_eq!(log[2].1.as_deref(), Some("2025-03-26"));
}

#[tokio::test]
async fn http_rejects_missing_or_unsupported_protocol_version() {
    for (negotiated, expect_unsupported) in [(None, false), (Some("2099-01-01"), true)] {
        let server = MockServer::start().await;
        let log = Arc::new(Mutex::new(Vec::new()));
        Mock::given(method("POST"))
            .respond_with(ProtocolHeaderHandler {
                log: log.clone(),
                negotiated,
            })
            .mount(&server)
            .await;
        let err = McpClient::connect_http(HttpConfig::new(format!("{}/mcp", server.uri())))
            .await
            .err()
            .expect("invalid protocolVersion must fail connect");
        assert_eq!(err.kind, ErrorKind::Internal, "{err}");
        assert_eq!(err.phase, Some(ErrorPhase::Protocol));
        if expect_unsupported {
            assert!(
                err.message.contains("unsupported protocol version"),
                "{err}"
            );
        } else {
            assert!(err.message.contains("protocolVersion"), "{err}");
        }
    }
}

#[tokio::test]
async fn http_sends_cancelled_notification_when_request_times_out() {
    let server = MockServer::start().await;
    let log: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    struct CancelHandler {
        log: Arc<Mutex<Vec<Value>>>,
    }
    impl Respond for CancelHandler {
        fn respond(&self, request: &Request) -> ResponseTemplate {
            let body = body_json(request);
            self.log.lock().unwrap().push(body.clone());
            let id = body["id"].as_u64().unwrap_or(0);
            match body["method"].as_str().unwrap_or("") {
                "initialize" => json_response(id, initialize_result()),
                "notifications/initialized" | "notifications/cancelled" => {
                    ResponseTemplate::new(202)
                }
                "tools/call" => ResponseTemplate::new(200).set_delay(Duration::from_millis(500)),
                _ => ResponseTemplate::new(400),
            }
        }
    }
    Mock::given(method("POST"))
        .respond_with(CancelHandler { log: log.clone() })
        .mount(&server)
        .await;

    let config = HttpConfig::new(format!("{}/mcp", server.uri()))
        .with_request_timeout(Duration::from_millis(100));
    let client = McpClient::connect_http(config).await.unwrap();
    let err = client.call_tool("slow", json!({})).await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::Timeout);

    let cancelled = loop {
        let entries = log.lock().unwrap().clone();
        if let Some(cancelled) = entries
            .iter()
            .find(|body| body["method"] == "notifications/cancelled")
            .cloned()
        {
            break cancelled;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    assert_eq!(cancelled["params"]["reason"], "Request cancelled");
    assert!(
        cancelled["params"]["requestId"].is_u64() || cancelled["params"]["requestId"].is_string()
    );
}

#[tokio::test]
async fn custom_headers_replace_defaults_session_and_oauth_headers() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/mcp"))
        .and(body_partial_json(json!({"method": "initialize"})))
        .respond_with(
            json_response(1, initialize_result()).insert_header("Mcp-Session-Id", "server-sess"),
        )
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/mcp"))
        .and(body_partial_json(
            json!({"method": "notifications/initialized"}),
        ))
        .respond_with(ResponseTemplate::new(202))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/mcp"))
        .and(body_partial_json(json!({"method": "tools/list"})))
        .respond_with(json_response(2, json!({"tools": []})))
        .mount(&server)
        .await;

    let store = Arc::new(MemTokenStore::default());
    *store.token.lock().unwrap() = Some(OAuthToken {
        access_token: "oauth-token".into(),
        refresh_token: None,
        expires_at: None,
        token_type: None,
    });
    let config = HttpConfig::new(format!("{}/mcp", server.uri()))
        .with_oauth(store, "server")
        .with_header("authorization", "Bearer custom")
        .with_header("content-type", "application/json; charset=utf-8")
        .with_header("accept", "application/json")
        .with_header("mcp-protocol-version", "2025-03-26")
        .with_header("mcp-session-id", "custom-sess");
    let client = McpClient::connect_http(config).await.unwrap();
    client.list_tools().await.unwrap();

    let received = server.received_requests().await.unwrap();
    let list = received
        .iter()
        .find(|request| body_json(request)["method"] == "tools/list")
        .expect("tools/list request");
    let single = |name: &str| -> String {
        let values: Vec<&str> = list
            .headers
            .get_all(name)
            .iter()
            .map(|value| value.to_str().unwrap())
            .collect();
        assert_eq!(
            values.len(),
            1,
            "expected one `{name}` header, got {values:?}"
        );
        values[0].to_string()
    };
    assert_eq!(single("authorization"), "Bearer custom");
    assert_eq!(single("content-type"), "application/json; charset=utf-8");
    assert_eq!(single("accept"), "application/json");
    assert_eq!(single("mcp-protocol-version"), "2025-03-26");
    assert_eq!(single("mcp-session-id"), "custom-sess");
}

async fn mount_session_server(server: &MockServer, session_id: Option<&str>) {
    let mut init = json_response(1, initialize_result());
    if let Some(session_id) = session_id {
        init = init.insert_header("Mcp-Session-Id", session_id);
    }
    Mock::given(method("POST"))
        .and(path("/mcp"))
        .and(body_partial_json(json!({"method": "initialize"})))
        .respond_with(init)
        .mount(server)
        .await;
    Mock::given(method("POST"))
        .and(path("/mcp"))
        .and(body_partial_json(
            json!({"method": "notifications/initialized"}),
        ))
        .respond_with(ResponseTemplate::new(202))
        .mount(server)
        .await;
    Mock::given(method("DELETE"))
        .and(path("/mcp"))
        .respond_with(ResponseTemplate::new(202))
        .mount(server)
        .await;
}

#[tokio::test]
async fn http_close_sends_delete_with_session_and_protocol_headers() {
    let server = MockServer::start().await;
    mount_session_server(&server, Some("sess-close")).await;
    let client = McpClient::connect_http(HttpConfig::new(format!("{}/mcp", server.uri())))
        .await
        .unwrap();
    client.close().await;

    let received = server.received_requests().await.unwrap();
    let delete = received
        .iter()
        .find(|request| request.method.as_str() == "DELETE")
        .expect("DELETE request sent on close");
    assert_eq!(delete.url.path(), "/mcp");
    assert_eq!(header_str(delete, "mcp-session-id"), Some("sess-close"));
    assert_eq!(
        header_str(delete, "mcp-protocol-version"),
        Some("2025-06-18")
    );
}

#[tokio::test]
async fn http_drop_sends_delete_with_session_header() {
    let server = MockServer::start().await;
    mount_session_server(&server, Some("sess-drop")).await;
    let client = McpClient::connect_http(HttpConfig::new(format!("{}/mcp", server.uri())))
        .await
        .unwrap();
    drop(client);

    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let received = server.received_requests().await.unwrap();
        if let Some(delete) = received
            .iter()
            .find(|request| request.method.as_str() == "DELETE")
        {
            assert_eq!(header_str(delete, "mcp-session-id"), Some("sess-drop"));
            break;
        }
        assert!(
            Instant::now() < deadline,
            "DELETE request was not sent after client drop"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn http_close_without_session_header_skips_delete() {
    let server = MockServer::start().await;
    mount_session_server(&server, None).await;
    let client = McpClient::connect_http(HttpConfig::new(format!("{}/mcp", server.uri())))
        .await
        .unwrap();
    client.close().await;
    let received = server.received_requests().await.unwrap();
    assert!(
        received
            .iter()
            .all(|request| request.method.as_str() != "DELETE"),
        "no DELETE expected without an MCP session"
    );
}
