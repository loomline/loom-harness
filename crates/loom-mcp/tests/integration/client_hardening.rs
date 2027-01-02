//! Phase 4B hardening proofs for `loom-mcp`:
//! - progress-reset idle timeouts on in-flight requests,
//! - cooperative cancellation propagating `notifications/cancelled`,
//! - `McpToolAdapter` stale `catalog_generation` failing closed without calling
//!   the underlying client.

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use loom_core::error::ErrorKind;
use loom_core::{CancellationToken, ContentBlock, LoomError, Tool, ToolContext, ToolUpdateSender};
use loom_mcp::{McpClient, McpTool, McpToolAdapter, ProgressSink, Transport};
use serde_json::{Value, json};

struct ProgressTimeoutTransport {
    /// Delay before each progress tick; if `None`, stall without emitting progress.
    progress_interval: Option<Duration>,
    progress_ticks: usize,
    call_count: AtomicUsize,
    cancelled_methods: Mutex<Vec<String>>,
    cancelled_notify: tokio::sync::Notify,
    stall_forever: bool,
}

impl ProgressTimeoutTransport {
    fn new(
        progress_interval: Option<Duration>,
        progress_ticks: usize,
        stall_forever: bool,
    ) -> Self {
        Self {
            progress_interval,
            progress_ticks,
            call_count: AtomicUsize::new(0),
            cancelled_methods: Mutex::new(Vec::new()),
            cancelled_notify: tokio::sync::Notify::new(),
            stall_forever,
        }
    }
}

struct DropCancelGuard<'a> {
    transport: &'a ProgressTimeoutTransport,
    method: String,
    finished: AtomicBool,
}

impl Drop for DropCancelGuard<'_> {
    fn drop(&mut self) {
        if !self.finished.load(Ordering::Acquire) {
            self.transport
                .cancelled_methods
                .lock()
                .unwrap()
                .push(self.method.clone());
            self.transport.cancelled_notify.notify_waiters();
        }
    }
}

#[async_trait]
impl Transport for ProgressTimeoutTransport {
    async fn request(&self, method: &str, params: Value) -> Result<Value, LoomError> {
        self.request_with_progress(method, params, None).await
    }

    async fn request_with_progress(
        &self,
        method: &str,
        params: Value,
        sink: Option<ProgressSink>,
    ) -> Result<Value, LoomError> {
        if method == "initialize" {
            return Ok(json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "phase4b", "version": "1.0"}
            }));
        }
        self.call_count.fetch_add(1, Ordering::SeqCst);
        let guard = DropCancelGuard {
            transport: self,
            method: method.to_string(),
            finished: AtomicBool::new(false),
        };
        if self.stall_forever {
            std::future::pending::<()>().await;
        }
        if let Some(interval) = self.progress_interval {
            let token = params
                .get("_meta")
                .and_then(|m| m.get("progressToken"))
                .cloned()
                .unwrap_or(Value::Null);
            for step in 1..=self.progress_ticks {
                tokio::time::sleep(interval).await;
                if let Some(sink) = &sink {
                    sink(json!({
                        "progressToken": token,
                        "progress": step,
                        "total": self.progress_ticks,
                    }));
                }
            }
            tokio::time::sleep(interval).await;
        }
        guard.finished.store(true, Ordering::Release);
        Ok(json!({
            "content": [{"type": "text", "text": "completed"}],
            "isError": false
        }))
    }

    async fn notify(&self, _method: &str, _params: Option<Value>) -> Result<(), LoomError> {
        Ok(())
    }
}

fn sample_tool(name: &str) -> McpTool {
    McpTool {
        name: name.to_string(),
        description: Some("phase4b tool".to_string()),
        input_schema: json!({"type": "object", "properties": {}}),
        annotations: None,
    }
}

#[tokio::test]
async fn progress_notifications_reset_idle_timeout_while_stall_times_out() {
    // Emit 3 progress ticks every 60ms (total ~240ms) with a 120ms idle timeout:
    // without progress-resetting, this call would time out after 120ms.
    let active_transport = Arc::new(ProgressTimeoutTransport::new(
        Some(Duration::from_millis(60)),
        3,
        false,
    ));
    let client = McpClient::from_transport_with_timeout(
        active_transport.clone(),
        Duration::from_millis(120),
    )
    .await
    .unwrap();
    let seen_progress = Arc::new(AtomicUsize::new(0));
    let sink_counter = seen_progress.clone();
    let sink: ProgressSink = Arc::new(move |_| {
        sink_counter.fetch_add(1, Ordering::SeqCst);
    });
    let result = client
        .call_tool_with_progress("long_job", json!({}), Some(sink))
        .await
        .expect("progress ticks must keep idle timeout alive");
    assert!(!result.is_error);
    assert_eq!(seen_progress.load(Ordering::SeqCst), 3);

    // A stalled call with no progress notifications times out promptly.
    let stalled_transport = Arc::new(ProgressTimeoutTransport::new(None, 0, true));
    let stalled_client = McpClient::from_transport_with_timeout(
        stalled_transport.clone(),
        Duration::from_millis(80),
    )
    .await
    .unwrap();
    let err = stalled_client
        .call_tool("hang", json!({}))
        .await
        .expect_err("stalled call must time out");
    assert_eq!(err.kind, ErrorKind::Timeout);
}

#[tokio::test]
async fn stdio_cancellation_sends_notifications_cancelled_and_returns_cancelled() {
    let dir = tempfile::tempdir().unwrap();
    let log_path = dir.path().join("cancelled.log");
    let script = dir.path().join("cancel_server.py");
    std::fs::write(
        &script,
        r#"
import json, os, sys, threading

LOG = os.environ["CANCEL_LOG"]

def write_msg(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

for raw in sys.stdin:
    line = raw.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    mid = msg.get("id")
    if method == "notifications/cancelled":
        with open(LOG, "a") as fh:
            fh.write(json.dumps(msg.get("params") or {}) + "\n")
        continue
    if mid is None:
        continue
    if method == "initialize":
        write_msg({
            "jsonrpc": "2.0",
            "id": mid,
            "result": {
                "protocolVersion": "2025-06-18",
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "cancel-srv", "version": "1"}
            }
        })
    elif method == "tools/list":
        write_msg({"jsonrpc": "2.0", "id": mid, "result": {"tools": []}})
    elif method == "tools/call":
        # Spawn a worker thread so stdin keeps reading notifications/cancelled.
        def hang():
            threading.Event().wait(10)
        threading.Thread(target=hang, daemon=True).start()
"#,
    )
    .unwrap();

    let cfg = loom_mcp::StdioConfig::new("python3", [script.to_string_lossy().into_owned()])
        .env("CANCEL_LOG", log_path.to_string_lossy().into_owned())
        .with_request_timeout(Duration::from_secs(5));
    let client = Arc::new(McpClient::connect_stdio(cfg).await.unwrap());
    let adapter = McpToolAdapter::new(client.clone(), sample_tool("slow"));

    let cancel = CancellationToken::new();
    let trigger = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        trigger.cancel();
    });

    let (tx, _rx) = futures::channel::mpsc::unbounded();
    let ctx = ToolContext {
        call_id: "c-cancel".to_string(),
        tool_name: "slow".to_string(),
        cancel,
        updates: Some(ToolUpdateSender::new(tx)),
        ..Default::default()
    };
    let result = tokio::time::timeout(Duration::from_secs(2), adapter.execute(json!({}), ctx))
        .await
        .expect("cancel must return promptly");
    assert!(result.is_error);
    assert_eq!(
        result.error.as_ref().map(|e| e.kind),
        Some(ErrorKind::Cancelled),
        "{result:?}"
    );

    // Wait briefly for the stdio PendingGuard drop task to flush the notification.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    let mut logged = String::new();
    while tokio::time::Instant::now() < deadline {
        if let Ok(text) = std::fs::read_to_string(&log_path)
            && !text.trim().is_empty()
        {
            logged = text;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        logged.contains("requestId"),
        "expected notifications/cancelled with requestId in log, got: {logged:?}"
    );
    client.close().await;
}

#[tokio::test]
async fn stale_catalog_generation_fails_closed_without_invoking_client() {
    let transport = Arc::new(ProgressTimeoutTransport::new(None, 0, false));
    let client = Arc::new(
        McpClient::from_transport_with_timeout(transport.clone(), Duration::from_secs(2))
            .await
            .unwrap(),
    );
    let active_gen = Arc::new(AtomicU64::new(1));
    let adapter = McpToolAdapter::new(client, sample_tool("delete_item"))
        .with_server_name("srv-a")
        .with_generation(1, Arc::clone(&active_gen));

    // Generation matches: call succeeds and hits the transport once.
    let ok_res = adapter.execute(json!({}), ToolContext::default()).await;
    assert!(!ok_res.is_error, "{ok_res:?}");
    assert_eq!(transport.call_count.load(Ordering::SeqCst), 1);

    // Advance active generation: adapter must fail closed without touching client.
    active_gen.store(2, Ordering::Release);
    let stale_res = adapter.execute(json!({}), ToolContext::default()).await;
    assert!(stale_res.is_error);
    let err = stale_res.error.expect("structured error expected");
    assert_eq!(err.kind, ErrorKind::Conflict);
    assert_eq!(
        err.details
            .as_ref()
            .and_then(|d| d.get("code"))
            .and_then(Value::as_str),
        Some("stale_catalog_generation")
    );
    assert_eq!(
        transport.call_count.load(Ordering::SeqCst),
        1,
        "stale adapter must not invoke underlying client"
    );
    let _ = ContentBlock::text("");
}

#[tokio::test]
async fn http_transport_bounds_oversized_json_and_error_bodies() {
    use loom_mcp::{DEFAULT_MAX_STDIO_LINE_BYTES, HttpConfig, HttpTransport};
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    let huge_json = format!(
        r#"{{"jsonrpc":"2.0","id":1,"result":{{"blob":"{}"}}}}"#,
        "a".repeat(DEFAULT_MAX_STDIO_LINE_BYTES + 1024)
    );
    Mock::given(method("POST"))
        .and(path("/huge-json"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(huge_json, "application/json"))
        .mount(&server)
        .await;

    let transport = HttpTransport::new(HttpConfig::new(format!("{}/huge-json", server.uri())));
    let err = transport
        .request("tools/list", json!({}))
        .await
        .unwrap_err();
    assert!(
        err.message.contains("exceeded maximum size"),
        "expected bounded body error, got: {err:?}"
    );

    let huge_err = "e".repeat(128 * 1024);
    Mock::given(method("POST"))
        .and(path("/huge-err"))
        .respond_with(ResponseTemplate::new(500).set_body_string(huge_err))
        .mount(&server)
        .await;

    let err_transport = HttpTransport::new(HttpConfig::new(format!("{}/huge-err", server.uri())));
    let err = err_transport
        .request("tools/list", json!({}))
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Upstream);
    assert_eq!(loom_providers::http_status_of(&err), Some(500));
    assert!(
        err.message.len() < 1024,
        "error message should stay bounded, len={}",
        err.message.len()
    );
}

#[tokio::test]
async fn stdio_notification_channel_is_bounded_and_keeps_rpc_healthy() {
    use loom_mcp::{DEFAULT_NOTIFICATION_CHANNEL_CAPACITY, StdioConfig};

    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("flood.py");
    let flood_count = DEFAULT_NOTIFICATION_CHANNEL_CAPACITY + 100;
    std::fs::write(
        &script,
        format!(
            r#"
import json, sys
for raw in sys.stdin:
    line = raw.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    mid = msg.get("id")
    if mid is None:
        continue
    if method == "initialize":
        print(json.dumps({{"jsonrpc": "2.0", "id": mid, "result": {{"protocolVersion": "2025-06-18", "serverInfo": {{"name": "flood", "version": "1"}}}}}}), flush=True)
    elif method == "tools/call":
        for i in range({flood_count}):
            print(json.dumps({{"jsonrpc": "2.0", "method": "notifications/message", "params": {{"seq": i}}}}), flush=True)
        print(json.dumps({{"jsonrpc": "2.0", "id": mid, "result": {{"content": [{{"type": "text", "text": "done"}}], "isError": False}}}}), flush=True)
"#
        ),
    )
    .unwrap();

    let client = McpClient::connect_stdio(StdioConfig::new(
        "python3",
        vec![script.to_string_lossy().into_owned()],
    ))
    .await
    .unwrap();
    // Do not call take_notifications() before flooding; RPC must complete cleanly.
    let result = tokio::time::timeout(Duration::from_secs(5), client.call_tool("flood", json!({})))
        .await
        .expect("RPC must not deadlock when notification channel fills")
        .unwrap();
    assert_eq!(result.content, vec![ContentBlock::text("done")]);

    let mut notifications = client.take_notifications().expect("notification receiver");
    let mut received = 0usize;
    while let Ok(Some(_)) =
        tokio::time::timeout(Duration::from_millis(50), notifications.recv()).await
    {
        received += 1;
    }
    assert_eq!(
        received, DEFAULT_NOTIFICATION_CHANNEL_CAPACITY,
        "queue must stay capped at capacity"
    );
    client.close().await;
}
