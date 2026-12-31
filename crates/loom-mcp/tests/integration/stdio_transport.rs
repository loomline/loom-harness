use std::fs;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use loom_core::{ContentBlock, ErrorKind, ErrorPhase, MediaKind, MediaSource};
use loom_mcp::{McpClient, ProgressSink, StdioConfig, StdioTransport, Transport};
use serde_json::{Value, json};

const PY_SERVER: &str = r#"
import json
import sys
import time

for raw in sys.stdin:
    line = raw.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    mid = msg.get("id")
    if mid is None:
        # Notifications (e.g. notifications/initialized) need no reply.
        continue
    # Emit noise first: a blank line, a notification, and another id.
    sys.stdout.write("\n")
    sys.stdout.write(json.dumps({"jsonrpc": "2.0", "method": "notifications/message", "params": {"level": "info"}}) + "\n")
    sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": 999, "result": {"stale": True}}) + "\n")
    if method == "initialize":
        result = {"protocolVersion": "2025-06-18", "serverInfo": {"name": "py-mcp", "version": "0.1.0"}}
    elif method == "tools/list":
        cursor = (msg.get("params") or {}).get("cursor")
        if cursor is None:
            result = {
                "tools": [
                    {"name": "echo", "description": "Echo text", "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}}},
                    {"name": "fail"},
                ],
                "nextCursor": "page-2",
            }
        else:
            result = {"tools": [{"name": "late", "description": "Second page"}]}
    elif method == "tools/call":
        name = msg["params"]["name"]
        args = msg["params"].get("arguments") or {}
        if name == "echo":
            result = {"content": [{"type": "text", "text": str(args.get("text", ""))}], "isError": False}
        elif name == "fail":
            result = {"content": [{"type": "text", "text": "boom"}], "isError": True}
        elif name == "late":
            result = {"content": [{"type": "image", "data": "aGk=", "mimeType": "image/png"}]}
        elif name == "progress":
            token = ((msg.get("params") or {}).get("_meta") or {}).get("progressToken")
            # A notification for another token must be ignored by the client.
            sys.stdout.write(json.dumps({"jsonrpc": "2.0", "method": "notifications/progress", "params": {"progressToken": "wrong-token", "progress": 99}}) + "\n")
            sys.stdout.write(json.dumps({"jsonrpc": "2.0", "method": "notifications/progress", "params": {"progressToken": token, "progress": 1, "total": 2, "message": "half"}}) + "\n")
            sys.stdout.write(json.dumps({"jsonrpc": "2.0", "method": "notifications/progress", "params": {"progressToken": token, "progress": 2, "total": 2}}) + "\n")
            sys.stdout.flush()
            result = {"content": [{"type": "text", "text": "done"}], "isError": False}
        elif name == "notify":
            sys.stdout.write(json.dumps({"jsonrpc": "2.0", "method": "notifications/tools/list_changed", "params": {"reason": "test"}}) + "\n")
            sys.stdout.flush()
            result = {"content": [{"type": "text", "text": "notified"}], "isError": False}
        elif name == "sleepy":
            time.sleep(5)
            result = {"content": [{"type": "text", "text": "finally"}], "isError": False}
        else:
            sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": mid, "error": {"code": -32602, "message": "unknown tool"}}) + "\n")
            sys.stdout.flush()
            continue
    else:
        sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": mid, "error": {"code": -32601, "message": "method not found"}}) + "\n")
        sys.stdout.flush()
        continue
    sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": mid, "result": result}) + "\n")
    sys.stdout.flush()
"#;

fn write_server(dir: &tempfile::TempDir) -> StdioConfig {
    let script = dir.path().join("mcp_server.py");
    fs::write(&script, PY_SERVER).unwrap();
    StdioConfig::new("python3", vec![script.to_string_lossy().into_owned()])
}

#[tokio::test]
async fn stdio_roundtrip_initialize_list_and_call() {
    let dir = tempfile::tempdir().unwrap();
    let config = write_server(&dir);
    assert_eq!(
        config.request_timeout,
        Duration::from_millis(loom_mcp::DEFAULT_REQUEST_TIMEOUT_MS)
    );
    let client = McpClient::connect_stdio(config).await.unwrap();
    assert_eq!(client.server_info().name, "py-mcp");
    assert_eq!(client.server_info().version.as_deref(), Some("0.1.0"));

    let tools = client.list_tools().await.unwrap();
    let names: Vec<&str> = tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(names, vec!["echo", "fail", "late"]);
    assert_eq!(tools[0].description.as_deref(), Some("Echo text"));
    assert_eq!(tools[0].input_schema["type"], "object");
    // Missing inputSchema defaults to an empty object schema.
    assert_eq!(tools[1].input_schema, json!({}));

    let echo = client
        .call_tool("echo", json!({"text": "hi"}))
        .await
        .unwrap();
    assert!(!echo.is_error);
    assert_eq!(echo.content, vec![ContentBlock::text("hi")]);

    let fail = client.call_tool("fail", json!({})).await.unwrap();
    assert!(fail.is_error);
    assert_eq!(fail.content, vec![ContentBlock::text("boom")]);

    let late = client.call_tool("late", json!({})).await.unwrap();
    assert_eq!(
        late.content,
        vec![ContentBlock::media(
            MediaKind::Image,
            "image/png",
            MediaSource::Base64 {
                data: "aGk=".into()
            }
        )]
    );

    let err = client.call_tool("missing", json!({})).await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::ToolError);
    assert!(!err.retryable);
    assert_eq!(err.message, "mcp error -32602: unknown tool");
    assert_eq!(err.provider_code.as_deref(), Some("-32602"));
    assert_eq!(err.phase, Some(ErrorPhase::Protocol));

    drop(client);
    // The temp dir owns the script; dropping the client triggers kill_on_drop.
    drop(dir);
}

#[tokio::test]
async fn stdio_progress_notifications_forwarded_to_sink() {
    let dir = tempfile::tempdir().unwrap();
    let config = write_server(&dir);
    let client = McpClient::connect_stdio(config).await.unwrap();
    let seen: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let sink: ProgressSink = {
        let seen = seen.clone();
        Arc::new(move |params| seen.lock().unwrap().push(params))
    };
    let result = client
        .call_tool_with_progress("progress", json!({}), Some(sink))
        .await
        .unwrap();
    assert_eq!(result.content, vec![ContentBlock::text("done")]);

    let seen = seen.lock().unwrap().clone();
    assert_eq!(
        seen.len(),
        2,
        "only matching progress notifications: {seen:?}"
    );
    assert_eq!(seen[0]["progress"], 1);
    assert_eq!(seen[0]["total"], 2);
    assert_eq!(seen[0]["message"], "half");
    assert_eq!(seen[1]["progress"], 2);
    assert!(seen[0]["progressToken"].is_string());
    assert_ne!(seen[0]["progressToken"], "wrong-token");
}

#[tokio::test]
async fn stdio_request_timeout_returns_timeout_without_hanging() {
    let dir = tempfile::tempdir().unwrap();
    let config = write_server(&dir).with_request_timeout(Duration::from_millis(200));
    assert_eq!(config.request_timeout, Duration::from_millis(200));
    let client = McpClient::connect_stdio(config).await.unwrap();
    let started = Instant::now();
    let err = client.call_tool("sleepy", json!({})).await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::Timeout);
    assert!(err.retryable);
    assert_eq!(err.phase, Some(ErrorPhase::Transport));
    assert!(err.message.contains("timed out"), "{}", err.message);
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "timeout should fire promptly, took {:?}",
        started.elapsed()
    );
    drop(client);
    drop(dir);
}

#[tokio::test]
async fn stdio_forwards_server_notifications_to_receiver() {
    let dir = tempfile::tempdir().unwrap();
    let config = write_server(&dir);
    let client = McpClient::connect_stdio(config).await.unwrap();
    let mut notifications = client
        .take_notifications()
        .expect("stdio transport exposes notification stream");
    assert!(
        client.take_notifications().is_none(),
        "notification receiver is handed out once"
    );
    let result = client.call_tool("notify", json!({})).await.unwrap();
    assert_eq!(result.content, vec![ContentBlock::text("notified")]);

    let mut methods = Vec::new();
    loop {
        let notification = tokio::time::timeout(Duration::from_millis(500), notifications.recv())
            .await
            .expect("notification should arrive")
            .expect("notification channel open");
        methods.push(notification.method.clone());
        if notification.method == "notifications/tools/list_changed" {
            assert_eq!(notification.params, json!({"reason": "test"}));
            break;
        }
    }
    assert!(
        methods.contains(&"notifications/tools/list_changed".to_string()),
        "{methods:?}"
    );
    drop(client);
    drop(dir);
}

#[tokio::test]
async fn stdio_closed_stdout_reports_network_error() {
    let config = StdioConfig::new("python3", vec!["-c".to_string(), "pass".to_string()]);
    let transport = StdioTransport::connect(config).await.unwrap();
    let err = transport
        .request("initialize", json!({}))
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Network);
    assert!(err.retryable);
    assert_eq!(err.phase, Some(ErrorPhase::Transport));
    assert_eq!(err.message, "mcp stdio server closed stdout");
}

#[tokio::test]
async fn stdio_propagates_json_rpc_errors() {
    let dir = tempfile::tempdir().unwrap();
    let config = write_server(&dir);
    let transport = StdioTransport::connect(config).await.unwrap();
    let result = transport.request("resources/list", json!({})).await;
    let err = result.unwrap_err();
    assert_eq!(err.kind, ErrorKind::ToolError);
    assert!(!err.retryable);
    assert_eq!(err.message, "mcp error -32601: method not found");
    assert_eq!(err.provider_code.as_deref(), Some("-32601"));
}

#[tokio::test]
async fn stdio_delivers_null_id_error_response_to_pending_request() {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("null_id_error.py");
    fs::write(
        &script,
        r#"
import json
import sys

for raw in sys.stdin:
    line = raw.strip()
    if not line:
        continue
    sys.stdout.write(json.dumps({
        "jsonrpc": "2.0",
        "id": None,
        "error": {"code": -32700, "message": "parse error"},
    }) + "\n")
    sys.stdout.flush()
"#,
    )
    .unwrap();
    let config = StdioConfig::new("python3", vec![script.to_string_lossy().into_owned()]);
    let transport = StdioTransport::connect(config).await.unwrap();
    let err = tokio::time::timeout(
        Duration::from_secs(2),
        transport.request("tools/list", json!({})),
    )
    .await
    .expect("transport must not hang on a null-id error response")
    .unwrap_err();
    assert_eq!(err.kind, ErrorKind::ToolError, "{err:?}");
    assert!(err.message.contains("parse error"), "{err:?}");
    assert_eq!(err.provider_code.as_deref(), Some("-32700"));
}

#[tokio::test]
async fn stdio_skips_non_json_stdout_lines_and_keeps_reading() {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("garbage_then_valid.py");
    fs::write(
        &script,
        r#"
import json
import sys

sys.stdout.write("not json at all\n")
sys.stdout.flush()
while True:
    raw = sys.stdin.readline()
    if not raw:
        break
    line = raw.strip()
    if not line:
        continue
    msg = json.loads(line)
    mid = msg.get("id")
    if mid is None:
        continue
    result = {"protocolVersion": "2025-06-18", "serverInfo": {"name": "ok", "version": "1"}}
    sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": mid, "result": result}) + "\n")
    sys.stdout.flush()
"#,
    )
    .unwrap();
    let config = StdioConfig::new("python3", vec![script.to_string_lossy().into_owned()]);
    let transport = StdioTransport::connect(config).await.unwrap();
    let result = tokio::time::timeout(
        Duration::from_secs(2),
        transport.request("initialize", json!({})),
    )
    .await
    .expect("transport must not hang")
    .expect("a garbled stdout line must not kill the transport");
    assert_eq!(result["protocolVersion"], "2025-06-18");
    drop(dir);
}

#[tokio::test]
async fn stdio_idle_notifications_arrive_without_an_inflight_request() {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("idle.py");
    fs::write(
        &script,
        r#"
import json
import sys
import time

for raw in sys.stdin:
    line = raw.strip()
    if not line:
        continue
    msg = json.loads(line)
    mid = msg.get("id")
    if mid is None:
        continue
    result = {"protocolVersion": "2025-06-18", "serverInfo": {"name": "idle", "version": "1.0"}}
    sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": mid, "result": result}) + "\n")
    sys.stdout.flush()
    time.sleep(0.05)
    sys.stdout.write(json.dumps({"jsonrpc": "2.0", "method": "notifications/tools/list_changed", "params": {"reason": "idle"}}) + "\n")
    sys.stdout.flush()
    time.sleep(5)
"#,
    )
    .unwrap();
    let config = StdioConfig::new("python3", vec![script.to_string_lossy().into_owned()]);
    let client = McpClient::connect_stdio(config).await.unwrap();
    let mut notifications = client
        .take_notifications()
        .expect("stdio transport exposes notification stream");
    let notification = tokio::time::timeout(Duration::from_millis(500), notifications.recv())
        .await
        .expect("idle notification should arrive without a request")
        .expect("notification channel open");
    assert_eq!(notification.method, "notifications/tools/list_changed");
    assert_eq!(notification.params, json!({"reason": "idle"}));
    drop(client);
    drop(dir);
}

#[tokio::test]
async fn stdio_answers_server_requests_even_on_id_collision() {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("server_requests.py");
    fs::write(
        &script,
        r#"
import json
import sys

while True:
    raw = sys.stdin.readline()
    if not raw:
        break
    line = raw.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    mid = msg.get("id")
    if method is None or mid is None:
        continue
    if method == "initialize":
        result = {"protocolVersion": "2025-06-18", "serverInfo": {"name": "sr", "version": "1"}}
    elif method == "tools/call":
        for rid, rmethod in [(mid, "ping"), (900, "roots/list"), (901, "no/such/method")]:
            req = {"jsonrpc": "2.0", "id": rid, "method": rmethod}
            if rmethod == "ping":
                req["params"] = {}
            sys.stdout.write(json.dumps(req) + "\n")
        sys.stdout.flush()
        replies = []
        while len(replies) < 3:
            reply_raw = sys.stdin.readline()
            if not reply_raw:
                break
            replies.append(json.loads(reply_raw))
        result = {"content": [{"type": "text", "text": json.dumps(replies)}], "isError": False}
    else:
        result = {}
    sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": mid, "result": result}) + "\n")
    sys.stdout.flush()
"#,
    )
    .unwrap();
    let config = StdioConfig::new("python3", vec![script.to_string_lossy().into_owned()]);
    let client = McpClient::connect_stdio(config).await.unwrap();
    let result = tokio::time::timeout(
        Duration::from_secs(3),
        client.call_tool("collide", json!({})),
    )
    .await
    .expect("client request must not hang")
    .expect("a colliding server request must not consume the pending entry");
    let ContentBlock::Text { text } = &result.content[0] else {
        panic!("expected text content, got {:?}", result.content);
    };
    let replies: Vec<Value> = serde_json::from_str(text).unwrap();
    let find = |id: u64| {
        replies
            .iter()
            .find(|reply| reply["id"] == id)
            .unwrap_or_else(|| panic!("missing reply for id {id}: {replies:?}"))
    };
    assert_eq!(find(900)["result"], json!({"roots": []}));
    assert_eq!(find(901)["error"]["code"], json!(-32601));
    // The ping reply collided with the client's own in-flight request id; it
    // still carries an empty result and the client request above succeeded.
    let ping_id = replies
        .iter()
        .find(|reply| reply["result"] == json!({}))
        .expect("ping reply");
    assert!(ping_id["id"].is_u64());
    drop(client);
    drop(dir);
}

#[tokio::test]
async fn stdio_matches_numeric_string_ids_and_progress_tokens() {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("string_ids.py");
    fs::write(
        &script,
        r#"
import json
import sys

while True:
    raw = sys.stdin.readline()
    if not raw:
        break
    line = raw.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    mid = msg.get("id")
    if method is None or mid is None:
        continue
    params = msg.get("params") or {}
    token = (params.get("_meta") or {}).get("progressToken")
    if token is not None:
        sys.stdout.write(json.dumps({
            "jsonrpc": "2.0",
            "method": "notifications/progress",
            "params": {"progressToken": str(token), "progress": 1},
        }) + "\n")
    if method == "initialize":
        result = {"protocolVersion": "2025-06-18", "serverInfo": {"name": "sid", "version": "1"}}
    elif method == "tools/call":
        result = {"content": [{"type": "text", "text": "ok"}], "isError": False}
    elif method == "tools/list":
        result = {"tools": []}
    else:
        result = {}
    sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": str(mid), "result": result}) + "\n")
    sys.stdout.flush()
"#,
    )
    .unwrap();
    let config = StdioConfig::new("python3", vec![script.to_string_lossy().into_owned()]);
    let client = McpClient::connect_stdio(config).await.unwrap();
    let result = client.call_tool("echo", json!({})).await.unwrap();
    assert_eq!(result.content, vec![ContentBlock::text("ok")]);

    let transport = StdioTransport::connect(StdioConfig::new(
        "python3",
        vec![script.to_string_lossy().into_owned()],
    ))
    .await
    .unwrap();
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
    assert_eq!(result, json!({"tools": []}));
    assert_eq!(seen.lock().unwrap().len(), 1);
    assert_eq!(seen.lock().unwrap()[0]["progressToken"], "1");
    drop(dir);
}

#[tokio::test]
async fn stdio_progress_notifications_extend_request_timeout() {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("progress_slow.py");
    fs::write(
        &script,
        r#"
import json
import sys
import time

while True:
    raw = sys.stdin.readline()
    if not raw:
        break
    line = raw.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    mid = msg.get("id")
    if method is None or mid is None:
        continue
    if method == "initialize":
        result = {"protocolVersion": "2025-06-18", "serverInfo": {"name": "ps", "version": "1"}}
    elif method == "tools/call":
        params = msg.get("params") or {}
        token = (params.get("_meta") or {}).get("progressToken")
        for progress in range(1, 6):
            time.sleep(0.04)
            sys.stdout.write(json.dumps({
                "jsonrpc": "2.0",
                "method": "notifications/progress",
                "params": {"progressToken": token, "progress": progress, "total": 5},
            }) + "\n")
            sys.stdout.flush()
        result = {"content": [{"type": "text", "text": "done"}], "isError": False}
    else:
        result = {}
    sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": mid, "result": result}) + "\n")
    sys.stdout.flush()
"#,
    )
    .unwrap();
    let config = StdioConfig::new("python3", vec![script.to_string_lossy().into_owned()]);
    let client = McpClient::connect_stdio(config).await.unwrap();
    // Apply the short timeout after the handshake so a slow Python start
    // under load does not fail initialize.
    let client = client.with_request_timeout(Duration::from_millis(120));
    let sink: ProgressSink = Arc::new(|_| {});
    let started = Instant::now();
    let result = tokio::time::timeout(
        Duration::from_secs(3),
        client.call_tool_with_progress("slow", json!({}), Some(sink)),
    )
    .await
    .expect("progress must keep the request alive")
    .unwrap();
    assert_eq!(result.content, vec![ContentBlock::text("done")]);
    assert!(
        started.elapsed() >= Duration::from_millis(150),
        "call should outlive the original 120ms timeout, took {:?}",
        started.elapsed()
    );
    drop(client);
    drop(dir);
}

#[tokio::test]
async fn stdio_sends_cancelled_notification_on_timeout() {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("cancel_seen.py");
    fs::write(
        &script,
        r#"
import json
import sys

while True:
    raw = sys.stdin.readline()
    if not raw:
        break
    line = raw.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    mid = msg.get("id")
    if method == "notifications/cancelled":
        sys.stdout.write(json.dumps({
            "jsonrpc": "2.0",
            "method": "notifications/cancelled_seen",
            "params": msg.get("params"),
        }) + "\n")
        sys.stdout.flush()
        continue
    if method is None or mid is None:
        continue
    if method == "initialize":
        result = {"protocolVersion": "2025-06-18", "serverInfo": {"name": "cs", "version": "1"}}
        sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": mid, "result": result}) + "\n")
        sys.stdout.flush()
    elif method == "tools/call":
        # Never answer; wait for the client to cancel.
        continue
"#,
    )
    .unwrap();
    let config = StdioConfig::new("python3", vec![script.to_string_lossy().into_owned()]);
    let client = McpClient::connect_stdio(config).await.unwrap();
    let client = client.with_request_timeout(Duration::from_millis(100));
    let mut notifications = client.take_notifications().expect("notification stream");
    let err = client.call_tool("slow", json!({})).await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::Timeout);
    let notification = loop {
        let notification = tokio::time::timeout(Duration::from_millis(500), notifications.recv())
            .await
            .expect("cancellation notification should reach the server")
            .expect("notification channel open");
        if notification.method == "notifications/cancelled_seen" {
            break notification;
        }
    };
    assert_eq!(notification.params["reason"], "Request cancelled");
    assert!(notification.params["requestId"].is_u64());
    drop(client);
    drop(dir);
}

#[cfg(unix)]
fn process_alive(pid: u32) -> bool {
    let result = unsafe { libc::kill(pid as i32, 0) };
    result == 0 || std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

#[cfg(unix)]
async fn read_pid(path: &std::path::Path) -> u32 {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if let Ok(text) = fs::read_to_string(path)
            && let Ok(pid) = text.trim().parse::<u32>()
        {
            return pid;
        }
        assert!(
            Instant::now() < deadline,
            "grandchild pid file was never written"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[cfg(unix)]
async fn assert_process_dead(pid: u32) {
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if !process_alive(pid) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("grandchild process {pid} survived client shutdown");
}

#[cfg(unix)]
fn write_grandchild_server(dir: &tempfile::TempDir) -> (StdioConfig, std::path::PathBuf) {
    let script = dir.path().join("grandchild_server.py");
    let pid_path = dir.path().join("grandchild.pid");
    fs::write(
        &script,
        r#"
import json
import subprocess
import sys

pid_path = sys.argv[1]
child = subprocess.Popen([sys.executable, "-c", "import time; time.sleep(120)"])
with open(pid_path, "w") as handle:
    handle.write(str(child.pid))
    handle.flush()

for raw in sys.stdin:
    line = raw.strip()
    if not line:
        continue
    msg = json.loads(line)
    mid = msg.get("id")
    if mid is None:
        continue
    result = {"protocolVersion": "2025-06-18", "serverInfo": {"name": "gc", "version": "1"}}
    sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": mid, "result": result}) + "\n")
    sys.stdout.flush()
"#,
    )
    .unwrap();
    let config = StdioConfig::new(
        "python3",
        vec![
            script.to_string_lossy().into_owned(),
            pid_path.to_string_lossy().into_owned(),
        ],
    );
    (config, pid_path)
}

#[cfg(unix)]
#[tokio::test]
async fn stdio_shutdown_kills_grandchild_in_process_group() {
    let drop_dir = tempfile::tempdir().unwrap();
    let (config, pid_path) = write_grandchild_server(&drop_dir);
    let client = McpClient::connect_stdio(config).await.unwrap();
    let drop_pid = read_pid(&pid_path).await;
    drop(client);
    assert_process_dead(drop_pid).await;

    let close_dir = tempfile::tempdir().unwrap();
    let (config, pid_path) = write_grandchild_server(&close_dir);
    let client = McpClient::connect_stdio(config).await.unwrap();
    let close_pid = read_pid(&pid_path).await;
    client.close().await;
    assert_process_dead(close_pid).await;
}

#[tokio::test]
async fn stdio_dispatches_concurrent_requests_by_id() {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("concurrent.py");
    fs::write(
        &script,
        r#"
import json
import sys

pending = []

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

for raw in sys.stdin:
    line = raw.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    mid = msg.get("id")
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": mid, "result": {"protocolVersion": "2025-06-18", "serverInfo": {"name": "c", "version": "1"}}})
    elif method == "tools/call":
        name = msg.get("params", {}).get("name")
        pending.append((mid, name))
        if len(pending) == 2:
            for pid, pname in pending:
                send({"jsonrpc": "2.0", "id": pid, "result": {"content": [{"type": "text", "text": pname}], "isError": False}})
            pending.clear()
"#,
    )
    .unwrap();
    let config = StdioConfig::new("python3", vec![script.to_string_lossy().into_owned()]);
    let client = McpClient::connect_stdio(config).await.unwrap();
    let (first, second) = tokio::time::timeout(Duration::from_secs(2), async {
        tokio::join!(
            client.call_tool("first", json!({})),
            client.call_tool("second", json!({})),
        )
    })
    .await
    .expect("concurrent requests must not serialize behind a lock");
    assert_eq!(first.unwrap().content, vec![ContentBlock::text("first")]);
    assert_eq!(second.unwrap().content, vec![ContentBlock::text("second")]);
    drop(client);
    drop(dir);
}

#[tokio::test]
async fn stdio_timeout_cancels_only_the_timed_out_request() {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("cancel_ids.py");
    fs::write(
        &script,
        r#"
import json
import sys
import threading
import time

lock = threading.Lock()
state = {}
cancelled = threading.Event()

def send(obj):
    with lock:
        sys.stdout.write(json.dumps(obj) + "\n")
        sys.stdout.flush()

def progress_loop():
    while not cancelled.is_set():
        time.sleep(0.02)
        if "id" in state and "token" in state:
            send({"jsonrpc": "2.0", "method": "notifications/progress", "params": {"progressToken": state["token"], "progress": 1}})

threading.Thread(target=progress_loop, daemon=True).start()

for raw in sys.stdin:
    line = raw.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    mid = msg.get("id")
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": mid, "result": {"protocolVersion": "2025-06-18", "serverInfo": {"name": "c", "version": "1"}}})
    elif method == "tools/call":
        name = msg.get("params", {}).get("name")
        if name == "progress":
            state["id"] = mid
            state["token"] = msg.get("params", {}).get("_meta", {}).get("progressToken")
        else:
            state["other_id"] = mid
    elif method == "notifications/cancelled":
        params = msg.get("params", {})
        send({"jsonrpc": "2.0", "method": "notifications/cancelled_seen", "params": {"requestId": params.get("requestId"), "first_id": state.get("id"), "other_id": state.get("other_id")}})
        if params.get("requestId") == state.get("other_id"):
            cancelled.set()
            send({"jsonrpc": "2.0", "id": state["id"], "result": {"content": [{"type": "text", "text": "first ok"}], "isError": False}})
"#,
    )
    .unwrap();
    let config = StdioConfig::new("python3", vec![script.to_string_lossy().into_owned()]);
    let client = McpClient::connect_stdio(config).await.unwrap();
    let client = client.with_request_timeout(Duration::from_millis(150));
    let mut notifications = client.take_notifications().expect("notification stream");
    let sink: ProgressSink = Arc::new(|_| {});
    let (progress_result, other_result) = tokio::time::timeout(Duration::from_secs(2), async {
        tokio::join!(
            client.call_tool_with_progress("progress", json!({}), Some(sink)),
            client.call_tool("other", json!({})),
        )
    })
    .await
    .expect("requests must complete within the test window");
    assert_eq!(
        progress_result.unwrap().content,
        vec![ContentBlock::text("first ok")],
        "the progressing request must not be cancelled"
    );
    let err = other_result.unwrap_err();
    assert_eq!(err.kind, ErrorKind::Timeout);
    let notification = loop {
        let notification = tokio::time::timeout(Duration::from_millis(500), notifications.recv())
            .await
            .expect("cancellation notification should reach the server")
            .expect("notification channel open");
        if notification.method == "notifications/cancelled_seen" {
            break notification;
        }
    };
    assert_eq!(
        notification.params["requestId"], notification.params["other_id"],
        "cancel must target the timed-out request id: {:?}",
        notification.params
    );
    assert_ne!(
        notification.params["requestId"],
        notification.params["first_id"]
    );
    drop(client);
    drop(dir);
}

#[tokio::test]
async fn child_exit_closes_notification_stream_and_marks_transport_closed() {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("exit_after_init.py");
    std::fs::write(
        &script,
        r#"
import json, sys
for raw in sys.stdin:
    line = raw.strip()
    if not line:
        continue
    msg = json.loads(line)
    if msg.get("method") == "initialize":
        print(json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": {"protocolVersion": "2025-06-18", "serverInfo": {"name": "ephemeral", "version": "1"}}}), flush=True)
    elif msg.get("method") == "notifications/initialized":
        sys.exit(0)
"#,
    )
    .unwrap();
    let client = McpClient::connect_stdio(StdioConfig::new(
        "python3",
        vec![script.to_string_lossy().into_owned()],
    ))
    .await
    .unwrap();
    let mut notifications = client.take_notifications().expect("notification stream");
    let next = tokio::time::timeout(Duration::from_secs(2), notifications.recv())
        .await
        .expect("notification stream must close promptly when child exits");
    assert!(next.is_none(), "expected EOF, got {next:?}");
    assert!(client.is_closed());
    drop(client);
}
