use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use loom_core::ErrorKind;
use loom_mcp::{HttpConfig, McpClient, ReconnectConfig};
use serde_json::{Value, json};
use wiremock::matchers::{method, path};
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

fn body_json(request: &Request) -> Value {
    serde_json::from_slice(&request.body).unwrap()
}

fn session_header(request: &Request) -> Option<String> {
    request
        .headers
        .get("mcp-session-id")
        .and_then(|value| value.to_str().ok())
        .map(str::to_string)
}

fn fast_reconnect() -> ReconnectConfig {
    ReconnectConfig {
        max_attempts: 3,
        initial_backoff: Duration::from_millis(1),
        max_backoff: Duration::from_millis(4),
    }
}

fn fast_config(server: &MockServer) -> HttpConfig {
    HttpConfig::new(format!("{}/mcp", server.uri())).with_reconnect(fast_reconnect())
}

struct Handler<F>(F);

type RequestLog = Arc<Mutex<Vec<(String, Option<String>)>>>;

impl<F> Respond for Handler<F>
where
    F: Fn(&Request) -> ResponseTemplate + Send + Sync,
{
    fn respond(&self, request: &Request) -> ResponseTemplate {
        (self.0)(request)
    }
}

#[tokio::test]
async fn http_reinitializes_session_after_404_and_retries_once() {
    let server = MockServer::start().await;
    let init_calls = Arc::new(AtomicUsize::new(0));
    let log: RequestLog = Arc::new(Mutex::new(Vec::new()));
    let handler = {
        let init_calls = init_calls.clone();
        let log = log.clone();
        Handler(move |request: &Request| {
            let body = body_json(request);
            let rpc_method = body["method"].as_str().unwrap_or("").to_string();
            let session = session_header(request);
            log.lock()
                .unwrap()
                .push((rpc_method.clone(), session.clone()));
            match rpc_method.as_str() {
                "initialize" => {
                    let call = init_calls.fetch_add(1, Ordering::SeqCst) + 1;
                    json_response(body["id"].as_u64().unwrap(), initialize_result())
                        .insert_header("Mcp-Session-Id", format!("sess-{call}"))
                }
                "notifications/initialized" => ResponseTemplate::new(202),
                "tools/list" => {
                    if session.as_deref() == Some("sess-1") {
                        ResponseTemplate::new(404).set_body_string("session not found")
                    } else {
                        json_response(
                            body["id"].as_u64().unwrap(),
                            json!({"tools": [{"name": "echo"}]}),
                        )
                    }
                }
                _ => ResponseTemplate::new(400).set_body_string("unexpected method"),
            }
        })
    };
    Mock::given(method("POST"))
        .and(path("/mcp"))
        .respond_with(handler)
        .mount(&server)
        .await;

    let client = McpClient::connect_http(fast_config(&server)).await.unwrap();
    let tools = client.list_tools().await.unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].name, "echo");
    assert_eq!(init_calls.load(Ordering::SeqCst), 2);

    let log = log.lock().unwrap().clone();
    let methods: Vec<&str> = log.iter().map(|(method, _)| method.as_str()).collect();
    assert_eq!(
        methods,
        vec![
            "initialize",
            "notifications/initialized",
            "tools/list",
            "initialize",
            "notifications/initialized",
            "tools/list",
        ]
    );
    assert_eq!(log[0].1, None);
    assert_eq!(log[1].1.as_deref(), Some("sess-1"));
    assert_eq!(log[2].1.as_deref(), Some("sess-1"));
    // Re-initialization drops the stale session header and adopts the new id.
    assert_eq!(log[3].1, None);
    assert_eq!(log[4].1.as_deref(), Some("sess-2"));
    assert_eq!(log[5].1.as_deref(), Some("sess-2"));
}

#[tokio::test]
async fn http_retries_transient_5xx_on_safe_list_request() {
    let server = MockServer::start().await;
    let list_calls = Arc::new(AtomicUsize::new(0));
    let handler = {
        let list_calls = list_calls.clone();
        Handler(move |request: &Request| {
            let body = body_json(request);
            let rpc_method = body["method"].as_str().unwrap_or("");
            match rpc_method {
                "initialize" => json_response(body["id"].as_u64().unwrap(), initialize_result())
                    .insert_header("Mcp-Session-Id", "sess-1"),
                "notifications/initialized" => ResponseTemplate::new(202),
                "tools/list" => {
                    let call = list_calls.fetch_add(1, Ordering::SeqCst);
                    if call == 0 {
                        ResponseTemplate::new(503).set_body_string("transient")
                    } else {
                        json_response(
                            body["id"].as_u64().unwrap(),
                            json!({"tools": [{"name": "recovered"}]}),
                        )
                    }
                }
                _ => ResponseTemplate::new(400).set_body_string("unexpected method"),
            }
        })
    };
    Mock::given(method("POST"))
        .and(path("/mcp"))
        .respond_with(handler)
        .mount(&server)
        .await;

    let client = McpClient::connect_http(fast_config(&server)).await.unwrap();
    let tools = client.list_tools().await.unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].name, "recovered");
    assert_eq!(list_calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn http_does_not_retry_tools_call_after_transport_failure() {
    let server = MockServer::start().await;
    let call_calls = Arc::new(AtomicUsize::new(0));
    let handler = {
        let call_calls = call_calls.clone();
        Handler(move |request: &Request| {
            let body = body_json(request);
            let rpc_method = body["method"].as_str().unwrap_or("");
            match rpc_method {
                "initialize" => json_response(body["id"].as_u64().unwrap(), initialize_result())
                    .insert_header("Mcp-Session-Id", "sess-1"),
                "notifications/initialized" => ResponseTemplate::new(202),
                "tools/call" => {
                    call_calls.fetch_add(1, Ordering::SeqCst);
                    ResponseTemplate::new(500).set_body_string("boom")
                }
                _ => ResponseTemplate::new(400).set_body_string("unexpected method"),
            }
        })
    };
    Mock::given(method("POST"))
        .and(path("/mcp"))
        .respond_with(handler)
        .mount(&server)
        .await;

    let client = McpClient::connect_http(fast_config(&server)).await.unwrap();
    let err = client
        .call_tool("echo", json!({"text": "hi"}))
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Upstream);
    assert!(err.retryable);
    assert_eq!(loom_providers::http_status_of(&err), Some(500));
    assert_eq!(
        call_calls.load(Ordering::SeqCst),
        1,
        "tools/call is at-most-once after a post-send failure"
    );
}

#[tokio::test]
async fn http_restores_session_state_after_failed_reinitialize() {
    let server = MockServer::start().await;
    let init_calls = Arc::new(AtomicUsize::new(0));
    let allow_reinit = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let seen_sessions: RequestLog = Arc::new(Mutex::new(Vec::new()));
    let handler = {
        let init_calls = init_calls.clone();
        let allow_reinit = allow_reinit.clone();
        let seen_sessions = seen_sessions.clone();
        Handler(move |request: &Request| {
            let body = body_json(request);
            let rpc_method = body["method"].as_str().unwrap_or("").to_string();
            let session = session_header(request);
            seen_sessions
                .lock()
                .unwrap()
                .push((rpc_method.clone(), session.clone()));
            match rpc_method.as_str() {
                "initialize" => {
                    let call = init_calls.fetch_add(1, Ordering::SeqCst) + 1;
                    if call == 1 {
                        json_response(body["id"].as_u64().unwrap(), initialize_result())
                            .insert_header("Mcp-Session-Id", "sess-1")
                    } else if !allow_reinit.load(Ordering::SeqCst) {
                        ResponseTemplate::new(500).set_body_string("still down")
                    } else {
                        json_response(body["id"].as_u64().unwrap(), initialize_result())
                            .insert_header("Mcp-Session-Id", format!("sess-{call}"))
                    }
                }
                "notifications/initialized" => ResponseTemplate::new(202),
                "tools/list" => match session.as_deref() {
                    Some("sess-1") | None => {
                        ResponseTemplate::new(404).set_body_string("session not found")
                    }
                    Some(_) => json_response(
                        body["id"].as_u64().unwrap(),
                        json!({"tools": [{"name": "echo"}]}),
                    ),
                },
                _ => ResponseTemplate::new(400).set_body_string("unexpected method"),
            }
        })
    };
    Mock::given(method("POST"))
        .and(path("/mcp"))
        .respond_with(handler)
        .mount(&server)
        .await;

    let client = McpClient::connect_http(fast_config(&server)).await.unwrap();
    let err = client.list_tools().await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::Upstream);

    allow_reinit.store(true, Ordering::SeqCst);
    let tools = client.list_tools().await.unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].name, "echo");

    let log = seen_sessions.lock().unwrap().clone();
    let tool_lists: Vec<Option<String>> = log
        .iter()
        .filter(|(method, _)| method == "tools/list")
        .map(|(_, session)| session.clone())
        .collect();
    assert_eq!(tool_lists.len(), 3, "{log:?}");
    assert_eq!(tool_lists[0].as_deref(), Some("sess-1"));
    assert_eq!(
        tool_lists[1].as_deref(),
        Some("sess-1"),
        "failed reinitialize must restore the stale session id so 404 recovery still triggers"
    );
    let final_session = tool_lists[2]
        .as_deref()
        .expect("retried with a new session");
    assert_ne!(final_session, "sess-1");
}
