mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use common::{MockTransport, initialize_result};
use loom_core::{ContentBlock, ErrorKind, ErrorPhase, LoomError, MediaKind, MediaSource};
use loom_mcp::transport::parse_response;
use loom_mcp::{McpClient, McpServerInfo, McpTool, Transport, transport};
use serde_json::{Value, json};

#[tokio::test]
async fn initialize_handshake_order_and_params() {
    let transport = Arc::new(MockTransport::new(|method, _params| {
        assert_eq!(method, "initialize");
        Ok(initialize_result("demo-server", "1.2.3"))
    }));
    let client = McpClient::from_transport(transport.clone())
        .await
        .unwrap_or_else(|e| panic!("connect failed: {e}"));

    assert_eq!(client.server_info().name, "demo-server");
    assert_eq!(client.server_info().version.as_deref(), Some("1.2.3"));
    assert_eq!(
        client.request_timeout(),
        Duration::from_millis(loom_mcp::DEFAULT_REQUEST_TIMEOUT_MS)
    );

    let requests = transport.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].0, "initialize");
    assert_eq!(requests[0].1["protocolVersion"], "2025-06-18");
    assert_eq!(requests[0].1["capabilities"], json!({}));
    assert_eq!(requests[0].1["clientInfo"]["name"], "loom-mcp");
    assert_eq!(
        requests[0].1["clientInfo"]["version"],
        env!("CARGO_PKG_VERSION")
    );

    let notifications = transport.notifications();
    assert_eq!(
        notifications,
        vec![("notifications/initialized".to_string(), None)]
    );
}

#[tokio::test]
async fn initialize_tolerates_missing_server_info_and_propagates_errors() {
    let minimal = Arc::new(MockTransport::new(|_, _| {
        Ok(json!({"protocolVersion": "2025-06-18"}))
    }));
    let client = McpClient::from_transport(minimal).await.unwrap();
    assert_eq!(client.server_info().name, "unknown");
    assert_eq!(client.server_info().version, None);

    let failing = Arc::new(MockTransport::new(|_, _| {
        Err(LoomError::tool("mcp error -32601: method not found"))
    }));
    let err = McpClient::from_transport(failing)
        .await
        .err()
        .expect("initialize error must fail connect");
    assert_eq!(err.kind, ErrorKind::ToolError);
    assert!(!err.retryable);
    assert_eq!(err.message, "mcp error -32601: method not found");
}

#[tokio::test]
async fn initialize_validates_protocol_version() {
    for result in [
        json!({}),
        json!({"protocolVersion": 7}),
        json!({"protocolVersion": ""}),
        json!({"protocolVersion": "1999-01-01"}),
    ] {
        let value = result.clone();
        let transport = Arc::new(MockTransport::new(move |_, _| Ok(value.clone())));
        let err = McpClient::from_transport(transport)
            .await
            .err()
            .unwrap_or_else(|| panic!("result {result} must be rejected"));
        assert_eq!(err.kind, ErrorKind::Internal, "{result}: {err}");
        assert_eq!(err.phase, Some(ErrorPhase::Protocol));
    }

    for supported in ["2025-06-18", "2025-03-26", "2024-11-05"] {
        let transport = Arc::new(MockTransport::new(move |_, _| {
            Ok(json!({"protocolVersion": supported}))
        }));
        McpClient::from_transport(transport)
            .await
            .unwrap_or_else(|e| panic!("{supported} must be accepted: {e}"));
    }
}

#[tokio::test]
async fn list_tools_paginates_with_next_cursor() {
    let transport = Arc::new(MockTransport::new(|method, params| {
        if method == "initialize" {
            return Ok(initialize_result("mock", "0.1.0"));
        }
        assert_eq!(method, "tools/list");
        if params.get("cursor").and_then(Value::as_str) == Some("page-2") {
            Ok(json!({
                "tools": [
                    {"name": "second", "description": "Second tool", "inputSchema": {"type": "object"}}
                ]
            }))
        } else {
            Ok(json!({
                "tools": [
                    {"name": "first", "inputSchema": {"type": "object", "properties": {}}}
                ],
                "nextCursor": "page-2"
            }))
        }
    }));
    let client = McpClient::from_transport(transport.clone()).await.unwrap();
    let tools = client.list_tools().await.unwrap();
    let names: Vec<&str> = tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(names, vec!["first", "second"]);
    assert_eq!(tools[0].description, None);
    assert_eq!(tools[1].description.as_deref(), Some("Second tool"));

    let requests = transport.requests();
    assert_eq!(requests[1], ("tools/list".to_string(), json!({})));
    assert_eq!(
        requests[2],
        ("tools/list".to_string(), json!({"cursor": "page-2"}))
    );
}

#[tokio::test]
async fn list_tools_stops_on_repeated_cursor() {
    let transport = Arc::new(MockTransport::new(|method, _params| {
        if method == "initialize" {
            return Ok(initialize_result("mock", "0.1.0"));
        }
        assert_eq!(method, "tools/list");
        Ok(json!({
            "tools": [{"name": "loop", "inputSchema": {}}],
            "nextCursor": "same"
        }))
    }));
    let client = McpClient::from_transport(transport.clone()).await.unwrap();
    let tools = client.list_tools().await.unwrap();
    // First request has no cursor; the second sends "same", returns "same"
    // again, and the seen-set guard stops the loop.
    assert_eq!(tools.len(), 2);
    assert_eq!(transport.requests().len(), 3); // initialize + 2 list pages
}

fn media(kind: MediaKind, media_type: &str, data: &str) -> ContentBlock {
    ContentBlock::media(
        kind,
        media_type,
        MediaSource::Base64 {
            data: data.to_string(),
        },
    )
}

#[tokio::test]
async fn call_tool_maps_content_blocks() {
    let transport = Arc::new(MockTransport::new(|method, params| {
        if method == "initialize" {
            return Ok(initialize_result("mock", "0.1.0"));
        }
        assert_eq!(method, "tools/call");
        match params["name"].as_str() {
            Some("mixed") => Ok(json!({
                "content": [
                    {"type": "text", "text": "hello"},
                    {"type": "image", "data": "aGVsbG8=", "mimeType": "image/png"},
                    {"type": "audio", "data": "aGk=", "mimeType": "audio/wav"},
                    {"type": "resource", "resource": {"uri": "file:///x", "text": "raw"}}
                ],
                "isError": true
            })),
            Some("empty") => Ok(json!({})),
            Some("structured-only") => Ok(json!({"structuredContent": {"answer": 42}})),
            Some("structured-empty-content") => Ok(json!({
                "content": [],
                "structuredContent": [1, 2]
            })),
            Some("structured-null") => Ok(json!({"structuredContent": null})),
            Some("structured-with-content") => Ok(json!({
                "content": [{"type": "text", "text": "text wins"}],
                "structuredContent": {"ignored": true}
            })),
            Some("bad") => Ok(json!({"content": "not-an-array"})),
            Some("bad-error-flag") => Ok(json!({"content": [], "isError": "yes"})),
            Some("bad-image") => Ok(json!({"content": [{"type": "image", "data": "aGk="}]})),
            Some("remote-error") => Err(LoomError::tool("mcp error -32000: boom")),
            other => panic!("unexpected tool {other:?}"),
        }
    }));
    let client = McpClient::from_transport(transport).await.unwrap();

    let mixed = client.call_tool("mixed", json!({"q": 1})).await.unwrap();
    assert!(mixed.is_error);
    assert_eq!(
        mixed.content,
        vec![
            ContentBlock::text("hello"),
            media(MediaKind::Image, "image/png", "aGVsbG8="),
            media(MediaKind::Audio, "audio/wav", "aGk="),
            ContentBlock::text("raw"),
        ]
    );

    let empty = client.call_tool("empty", json!({})).await.unwrap();
    assert!(!empty.is_error);
    assert!(empty.content.is_empty());

    let structured = client
        .call_tool("structured-only", json!({}))
        .await
        .unwrap();
    assert_eq!(
        structured.content,
        vec![ContentBlock::text(
            serde_json::to_string_pretty(&json!({"answer": 42})).unwrap()
        )]
    );
    assert_eq!(structured.structured_content, Some(json!({"answer": 42})));

    let structured = client
        .call_tool("structured-empty-content", json!({}))
        .await
        .unwrap();
    assert_eq!(
        structured.content,
        vec![ContentBlock::text(
            serde_json::to_string_pretty(&json!([1, 2])).unwrap()
        )]
    );
    assert_eq!(structured.structured_content, Some(json!([1, 2])));

    let structured_null = client
        .call_tool("structured-null", json!({}))
        .await
        .unwrap();
    assert!(structured_null.content.is_empty());
    assert_eq!(structured_null.structured_content, None);

    let structured_with_content = client
        .call_tool("structured-with-content", json!({}))
        .await
        .unwrap();
    assert_eq!(
        structured_with_content.content,
        vec![ContentBlock::text("text wins")]
    );
    assert_eq!(
        structured_with_content.structured_content,
        Some(json!({"ignored": true}))
    );

    let err = client.call_tool("bad", json!({})).await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::Internal);
    assert!(err.message.contains("invalid tools/call result"));

    let err = client
        .call_tool("bad-error-flag", json!({}))
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Internal);
    assert!(err.message.contains("isError must be a boolean"));

    let err = client.call_tool("bad-image", json!({})).await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::Internal);
    assert!(
        err.message
            .contains("image content missing string mimeType")
    );

    let err = client
        .call_tool("remote-error", json!({}))
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::ToolError);
    assert!(!err.retryable);
    assert_eq!(err.message, "mcp error -32000: boom");
}

#[tokio::test]
async fn call_tool_maps_embedded_resources_and_resource_links() {
    let transport = Arc::new(MockTransport::new(|method, _params| {
        if method == "initialize" {
            return Ok(initialize_result("mock", "0.1.0"));
        }
        assert_eq!(method, "tools/call");
        Ok(json!({
            "content": [
                {"type": "resource_link", "uri": "file:///a.txt", "name": "a.txt"},
                {"type": "resource", "resource": {"uri": "file:///t", "text": "embedded"}},
                {
                    "type": "resource",
                    "resource": {"uri": "file:///pic.png", "mimeType": "image/png", "blob": "aGk="}
                },
                {
                    "type": "resource",
                    "resource": {"uri": "file:///doc.pdf", "mimeType": "application/pdf", "blob": "JVBERi0="}
                },
                {
                    "type": "resource",
                    "resource": {"uri": "file:///a.wav", "mimeType": "audio/wav", "blob": "aGk="}
                },
                {"type": "resource", "resource": {"uri": "file:///bin", "blob": "Yg=="}}
            ]
        }))
    }));
    let client = McpClient::from_transport(transport).await.unwrap();
    let result = client.call_tool("resources", json!({})).await.unwrap();
    assert_eq!(
        result.content,
        vec![
            ContentBlock::text("a.txt: file:///a.txt"),
            ContentBlock::text("embedded"),
            media(MediaKind::Image, "image/png", "aGk="),
            media(MediaKind::File, "application/pdf", "JVBERi0="),
            media(MediaKind::Audio, "audio/wav", "aGk="),
            media(MediaKind::File, "application/octet-stream", "Yg=="),
        ]
    );
}

#[test]
fn parse_response_rejects_requests_and_ambiguous_ids() {
    let err = parse_response(
        7,
        json!({"jsonrpc": "2.0", "id": 7, "method": "tools/list", "result": {}}),
    )
    .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Internal);
    assert_eq!(err.phase, Some(ErrorPhase::Protocol));

    let err = parse_response(7, json!({"jsonrpc": "2.0", "result": {}})).unwrap_err();
    assert!(err.message.contains("id"), "{err:?}");
    let err = parse_response(7, json!({"jsonrpc": "2.0", "id": null, "result": {}})).unwrap_err();
    assert!(err.message.contains("id"), "{err:?}");
    let err = parse_response(7, json!({"id": 7, "result": {}})).unwrap_err();
    assert!(err.message.contains("jsonrpc"), "{err:?}");
    let err = parse_response(7, json!({"jsonrpc": "1.0", "id": 7, "result": {}})).unwrap_err();
    assert!(err.message.contains("jsonrpc"), "{err:?}");

    // Null id remains valid for a JSON-RPC error response.
    let err = parse_response(
        7,
        json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32700, "message": "parse error"}}),
    )
    .unwrap_err();
    assert_eq!(err.kind, ErrorKind::ToolError);
}

#[test]
fn json_rpc_helpers_and_error_rendering() {
    let request = transport::rpc_request(7, "tools/list", json!({"cursor": "c"}));
    assert_eq!(
        request,
        json!({"jsonrpc": "2.0", "id": 7, "method": "tools/list", "params": {"cursor": "c"}})
    );
    let notification = transport::rpc_notification("notifications/initialized", None);
    assert_eq!(
        notification,
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"})
    );
    assert!(notification.get("id").is_none());

    let ok = parse_response(
        7,
        json!({"jsonrpc": "2.0", "id": 7, "result": {"ok": true}}),
    )
    .unwrap();
    assert_eq!(ok, json!({"ok": true}));

    // JSON-RPC permits string ids; numeric strings that echo an integer id
    // match the same request.
    let ok = parse_response(
        7,
        json!({"jsonrpc": "2.0", "id": "7", "result": {"ok": true}}),
    )
    .unwrap();
    assert_eq!(ok, json!({"ok": true}));
    let err = parse_response(7, json!({"jsonrpc": "2.0", "id": "8", "result": {}})).unwrap_err();
    assert!(err.message.contains("id mismatch"));
    let err = parse_response(7, json!({"jsonrpc": "2.0", "id": "07", "result": {}})).unwrap_err();
    assert!(err.message.contains("id mismatch"));

    let err = parse_response(
        7,
        json!({
            "jsonrpc": "2.0",
            "id": 7,
            "error": {"code": -32601, "message": "method not found", "data": {"method": "x"}}
        }),
    )
    .unwrap_err();
    assert_eq!(err.kind, ErrorKind::ToolError);
    assert!(!err.retryable);
    assert_eq!(
        err.message,
        r#"mcp error -32601: method not found (data: {"method":"x"})"#
    );
    assert_eq!(err.provider_code.as_deref(), Some("-32601"));
    assert_eq!(err.phase, Some(ErrorPhase::Protocol));
    assert_eq!(
        err.details,
        Some(json!({"code": -32601, "data": {"method": "x"}}))
    );

    let err = parse_response(
        7,
        json!({"jsonrpc": "2.0", "id": 7, "error": {"code": -32000, "message": "plain"}}),
    )
    .unwrap_err();
    assert_eq!(err.kind, ErrorKind::ToolError);
    assert_eq!(err.message, "mcp error -32000: plain");
    assert_eq!(err.provider_code.as_deref(), Some("-32000"));
    assert_eq!(err.details, Some(json!({"code": -32000})));

    let err = parse_response(7, json!({"jsonrpc": "2.0", "id": 8, "result": {}})).unwrap_err();
    assert_eq!(err.kind, ErrorKind::Internal);
    assert!(!err.retryable);
    assert!(err.message.contains("id mismatch"));

    let err = parse_response(7, json!({"jsonrpc": "2.0", "id": 7})).unwrap_err();
    assert_eq!(err.kind, ErrorKind::Internal);
    assert!(err.message.contains("missing result"));

    let err = parse_response(7, json!("not an object")).unwrap_err();
    assert_eq!(err.kind, ErrorKind::Internal);
    assert!(err.message.contains("expected an object"));
}

/// Transport that answers the handshake instantly but stalls on `tools/call`,
/// so client-level request timeouts can be exercised without real delays.
struct SlowCallTransport;

#[async_trait::async_trait]
impl Transport for SlowCallTransport {
    async fn request(&self, method: &str, _params: Value) -> Result<Value, LoomError> {
        if method == "tools/call" {
            tokio::time::sleep(Duration::from_secs(5)).await;
            return Ok(json!({"content": []}));
        }
        if method == "initialize" {
            return Ok(initialize_result("slow", "1.0"));
        }
        Ok(json!({}))
    }

    async fn notify(&self, _method: &str, _params: Option<Value>) -> Result<(), LoomError> {
        Ok(())
    }
}

#[tokio::test]
async fn request_timeout_returns_retryable_timeout_error() {
    let client = McpClient::from_transport_with_timeout(
        Arc::new(SlowCallTransport),
        Duration::from_millis(30),
    )
    .await
    .unwrap();
    let started = Instant::now();
    let err = client.call_tool("slow", json!({})).await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::Timeout);
    assert!(err.retryable);
    assert_eq!(err.phase, Some(ErrorPhase::Transport));
    assert!(err.message.contains("tools/call"), "{}", err.message);
    assert!(err.message.contains("timed out"), "{}", err.message);
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "timeout must fire promptly, took {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn with_request_timeout_overrides_default() {
    let transport = Arc::new(SlowCallTransport);
    let client = McpClient::from_transport(transport)
        .await
        .unwrap()
        .with_request_timeout(Duration::from_millis(25));
    assert_eq!(client.request_timeout(), Duration::from_millis(25));
    let err = client.call_tool("slow", json!({})).await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::Timeout);
}

/// Answers initialize immediately, then emits `ticks` progress notifications
/// spaced by `tick` before returning from `tools/call`.
struct ProgressingTransport {
    tick: Duration,
    ticks: usize,
}

#[async_trait::async_trait]
impl Transport for ProgressingTransport {
    async fn request(&self, method: &str, params: Value) -> Result<Value, LoomError> {
        self.request_with_progress(method, params, None).await
    }

    async fn request_with_progress(
        &self,
        method: &str,
        params: Value,
        sink: Option<loom_mcp::ProgressSink>,
    ) -> Result<Value, LoomError> {
        match method {
            "initialize" => Ok(initialize_result("progress", "1.0")),
            "tools/call" => {
                let token = params["_meta"]["progressToken"].clone();
                for index in 1..=self.ticks {
                    tokio::time::sleep(self.tick).await;
                    if let Some(sink) = &sink {
                        sink(json!({"progressToken": token, "progress": index}));
                    }
                }
                Ok(json!({"content": [{"type": "text", "text": "done"}]}))
            }
            _ => Ok(json!({})),
        }
    }

    async fn notify(&self, _method: &str, _params: Option<Value>) -> Result<(), LoomError> {
        Ok(())
    }
}

#[tokio::test]
async fn progress_notifications_extend_the_request_timeout() {
    let transport = Arc::new(ProgressingTransport {
        tick: Duration::from_millis(40),
        ticks: 5,
    });
    let client = McpClient::from_transport_with_timeout(transport, Duration::from_millis(120))
        .await
        .unwrap();
    let seen = Arc::new(AtomicUsize::new(0));
    let sink: loom_mcp::ProgressSink = {
        let seen = seen.clone();
        Arc::new(move |_| {
            seen.fetch_add(1, Ordering::SeqCst);
        })
    };
    let started = Instant::now();
    let result = tokio::time::timeout(
        Duration::from_secs(2),
        client.call_tool_with_progress("slow", json!({}), Some(sink)),
    )
    .await
    .expect("call must not hang")
    .expect("progress must keep the request alive past the original deadline");
    assert_eq!(result.content, vec![ContentBlock::text("done")]);
    assert_eq!(seen.load(Ordering::SeqCst), 5);
    assert!(
        started.elapsed() >= Duration::from_millis(150),
        "call should outlive the original 120ms timeout, took {:?}",
        started.elapsed()
    );
}

/// Endless unique-cursor pagination so the client's page cap is exercised.
struct EndlessPagesTransport {
    pages: Arc<AtomicUsize>,
}

#[async_trait::async_trait]
impl Transport for EndlessPagesTransport {
    async fn request(&self, method: &str, _params: Value) -> Result<Value, LoomError> {
        if method == "initialize" {
            return Ok(initialize_result("pages", "1.0"));
        }
        tokio::task::yield_now().await;
        let page = self.pages.fetch_add(1, Ordering::SeqCst);
        Ok(json!({
            "tools": [{"name": format!("tool-{page}")}],
            "nextCursor": format!("cursor-{}", page + 1),
        }))
    }

    async fn notify(&self, _method: &str, _params: Option<Value>) -> Result<(), LoomError> {
        Ok(())
    }
}

#[tokio::test]
async fn list_tools_stops_at_the_page_cap() {
    let pages = Arc::new(AtomicUsize::new(0));
    let client = McpClient::from_transport(Arc::new(EndlessPagesTransport {
        pages: pages.clone(),
    }))
    .await
    .unwrap();
    let result = tokio::time::timeout(Duration::from_secs(2), client.list_tools())
        .await
        .expect("pagination must terminate");
    let err = result.unwrap_err();
    assert_eq!(err.kind, ErrorKind::Internal);
    assert_eq!(err.phase, Some(ErrorPhase::Protocol));
    assert!(
        err.message.contains("1000") || err.message.contains("pages"),
        "unexpected error: {err}"
    );
    assert_eq!(pages.load(Ordering::SeqCst), 1000);
}

#[test]
fn mcp_tool_serde_defaults_and_field_names() {
    let tool: McpTool = serde_json::from_value(json!({"name": "bare"})).unwrap();
    assert_eq!(tool.name, "bare");
    assert_eq!(tool.description, None);
    assert_eq!(tool.input_schema, json!({}));

    let encoded = serde_json::to_value(&tool).unwrap();
    assert_eq!(encoded, json!({"name": "bare", "inputSchema": {}}));

    let info: McpServerInfo =
        serde_json::from_value(json!({"name": "srv", "version": "0.1"})).unwrap();
    assert_eq!(info.name, "srv");
    assert_eq!(info.version.as_deref(), Some("0.1"));
}

#[tokio::test]
async fn call_tool_decodes_embedded_text_resource_blobs_as_text() {
    let transport = Arc::new(MockTransport::new(|method, _params| {
        if method == "initialize" {
            return Ok(initialize_result("mock", "0.1.0"));
        }
        assert_eq!(method, "tools/call");
        Ok(json!({
            "content": [
                {
                    "type": "resource",
                    "resource": {"uri": "docs://note", "mimeType": "text/markdown", "blob": "IyBUaXRsZQ=="}
                },
                {
                    "type": "resource",
                    "resource": {"uri": "docs://data", "mimeType": "application/json", "blob": "eyJhIjoxfQ=="}
                }
            ]
        }))
    }));
    let client = McpClient::from_transport(transport).await.unwrap();
    let result = client.call_tool("read", json!({})).await.unwrap();
    assert_eq!(
        result.content,
        vec![
            ContentBlock::text("# Title"),
            ContentBlock::text("{\"a\":1}"),
        ]
    );
}

#[tokio::test]
async fn list_tools_sorts_paginated_results_deterministically_by_name() {
    let transport = Arc::new(MockTransport::new(|method, params| {
        if method == "initialize" {
            return Ok(initialize_result("mock", "0.1.0"));
        }
        assert_eq!(method, "tools/list");
        if params.get("cursor").and_then(Value::as_str) == Some("page-2") {
            Ok(json!({
                "tools": [
                    {"name": "alpha", "description": "b", "inputSchema": {"type": "object"}},
                    {"name": "beta", "description": "beta tool", "inputSchema": {"type": "object"}}
                ]
            }))
        } else {
            Ok(json!({
                "tools": [
                    {"name": "zeta", "description": "zeta tool", "inputSchema": {"type": "object"}},
                    {"name": "alpha", "description": "a", "inputSchema": {"type": "object"}}
                ],
                "nextCursor": "page-2"
            }))
        }
    }));
    let client = McpClient::from_transport(transport).await.unwrap();
    let tools = client.list_tools().await.unwrap();
    let ordered: Vec<(&str, Option<&str>)> = tools
        .iter()
        .map(|t| (t.name.as_str(), t.description.as_deref()))
        .collect();
    assert_eq!(
        ordered,
        vec![
            ("alpha", Some("a")),
            ("alpha", Some("b")),
            ("beta", Some("beta tool")),
            ("zeta", Some("zeta tool")),
        ]
    );
}
