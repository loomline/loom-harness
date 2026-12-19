use loom_layout::WorkspaceLayout;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use loom_core::{CancellationToken, ContentBlock, LoomError, ToolContext, ToolResult};
use loom_script::{EntrySink, ExtensionHost, ExtensionOptions};
use serde_json::{Value, json};

fn write_script(workspace: &Path, name: &str, source: &str) {
    let dir = workspace.join(".loom").join("extensions");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(name), source).unwrap();
}

struct GatedSink {
    order: Mutex<Vec<String>>,
    calls: AtomicUsize,
    entered_tx: std::sync::mpsc::SyncSender<()>,
    release_rx: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
}

impl GatedSink {
    fn new() -> (
        Arc<Self>,
        std::sync::mpsc::Receiver<()>,
        std::sync::mpsc::Sender<()>,
    ) {
        let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(4);
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        (
            Arc::new(Self {
                order: Mutex::new(Vec::new()),
                calls: AtomicUsize::new(0),
                entered_tx,
                release_rx: Mutex::new(Some(release_rx)),
            }),
            entered_rx,
            release_tx,
        )
    }

    fn order(&self) -> Vec<String> {
        self.order.lock().unwrap().clone()
    }
}

impl EntrySink for GatedSink {
    fn append_entry(&self, _namespace: &str, data: Value) -> Result<String, LoomError> {
        let id = data
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string();
        self.order.lock().unwrap().push(id);
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        if call == 0 {
            let _ = self.entered_tx.send(());
            let guard = self.release_rx.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(release) = guard.as_ref() {
                let _ = release.recv_timeout(Duration::from_secs(5));
            }
        }
        Ok(format!("entry-{call}"))
    }
}

fn tool_ctx(tool_name: &str) -> ToolContext {
    ToolContext {
        call_id: "call-1".to_string(),
        tool_name: tool_name.to_string(),
        cancel: CancellationToken::new(),
        updates: None,
        nested_depth: 0,
    }
}

fn text_of(result: &ToolResult) -> String {
    match result.content.first() {
        Some(ContentBlock::Text { text }) => text.clone(),
        other => panic!("expected text block, got {other:?}"),
    }
}

const SERIAL_SCRIPT: &str = r#"
loom.register_tool{
  name = "serial",
  execute = function(args, ctx)
    loom.append_entry{ namespace = "order", data = { id = args.id } }
    return "done:" .. args.id
  end,
}
"#;

fn serial_host(dir: &tempfile::TempDir, sink: Arc<GatedSink>) -> ExtensionHost {
    write_script(dir.path(), "serial.lua", SERIAL_SCRIPT);
    let sink_dyn: Arc<dyn EntrySink> = sink;
    ExtensionHost::load_with_layout(
        WorkspaceLayout::new(dir.path(), ".loom"),
        ExtensionOptions::default()
            .with_entry_sink(sink_dyn)
            .with_workspace_trusted(true),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_rust_calls_serialize_through_one_actor_in_arrival_order() {
    let dir = tempfile::tempdir().unwrap();
    let (sink, entered_rx, release_tx) = GatedSink::new();
    let host = serial_host(&dir, sink.clone());
    let set = host.current();
    let tool = set
        .tools()
        .into_iter()
        .find(|tool| tool.name() == "serial")
        .unwrap();

    let mut first = Box::pin(tool.execute(json!({"id": "one"}), tool_ctx("serial")));
    assert!(futures::poll!(first.as_mut()).is_pending());
    entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("first call did not enter sink");
    assert_eq!(sink.order(), vec!["one".to_string()]);

    let mut second = Box::pin(tool.execute(json!({"id": "two"}), tool_ctx("serial")));
    assert!(futures::poll!(second.as_mut()).is_pending());
    let mut third = Box::pin(tool.execute(json!({"id": "three"}), tool_ctx("serial")));
    assert!(futures::poll!(third.as_mut()).is_pending());

    // Neither queued call can reach the sink while the first callback owns
    // the actor thread.
    assert_eq!(sink.order(), vec!["one".to_string()]);

    release_tx.send(()).expect("release first call");
    let first = tokio::time::timeout(Duration::from_secs(5), first)
        .await
        .expect("first call timed out");
    let second = tokio::time::timeout(Duration::from_secs(5), second)
        .await
        .expect("second call timed out");
    let third = tokio::time::timeout(Duration::from_secs(5), third)
        .await
        .expect("third call timed out");
    assert_eq!(text_of(&first), "done:one");
    assert_eq!(text_of(&second), "done:two");
    assert_eq!(text_of(&third), "done:three");
    assert_eq!(
        sink.order(),
        vec!["one".to_string(), "two".to_string(), "three".to_string()]
    );
    assert!(set.take_runtime_errors().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn blocked_host_does_not_block_another_host() {
    let dir_one = tempfile::tempdir().unwrap();
    let (sink, entered_rx, release_tx) = GatedSink::new();
    let host_one = serial_host(&dir_one, sink);
    let set_one = host_one.current();
    let serial = set_one
        .tools()
        .into_iter()
        .find(|tool| tool.name() == "serial")
        .unwrap();
    let mut blocked = Box::pin(serial.execute(json!({"id": "blocked"}), tool_ctx("serial")));
    assert!(futures::poll!(blocked.as_mut()).is_pending());
    entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("first host did not enter sink");

    let dir_two = tempfile::tempdir().unwrap();
    write_script(
        dir_two.path(),
        "fast.lua",
        r#"
loom.register_tool{
  name = "fast",
  execute = function() return "fast-result" end,
}
"#,
    );
    let host_two = ExtensionHost::load_with_layout(
        WorkspaceLayout::new(dir_two.path(), ".loom"),
        ExtensionOptions::default().with_workspace_trusted(true),
    );
    let fast = host_two
        .current()
        .tools()
        .into_iter()
        .find(|tool| tool.name() == "fast")
        .unwrap();
    let result = tokio::time::timeout(
        Duration::from_secs(5),
        fast.execute(json!({}), tool_ctx("fast")),
    )
    .await
    .expect("second host was blocked by the first");
    assert!(!result.is_error);
    assert_eq!(text_of(&result), "fast-result");

    release_tx.send(()).expect("release first host");
    let result = tokio::time::timeout(Duration::from_secs(5), blocked)
        .await
        .expect("blocked call timed out");
    assert_eq!(text_of(&result), "done:blocked");
    assert!(set_one.take_runtime_errors().is_empty());
}
