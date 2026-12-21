use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use loom_core::{CancellationToken, ContentBlock, LoomError, Tool, ToolContext, ToolResult};
use loom_ext::{EntrySink, Generation, NestedToolExecutor, NestedToolRequest};
use loom_layout::WorkspaceLayout;
use loom_script::{ExtensionHost, ExtensionOptions};
use serde_json::{Value, json};
use tokio::sync::{Notify, oneshot};

fn write_script(workspace: &Path, name: &str, source: &str) {
    let dir = workspace.join(".loom").join("extensions");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(name), source).unwrap();
}

fn tool_ctx(name: &str) -> ToolContext {
    ToolContext {
        call_id: "call-1".to_string(),
        tool_name: name.to_string(),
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

#[derive(Default)]
struct RecordingEntrySink {
    entries: Mutex<Vec<(String, Value)>>,
}

impl RecordingEntrySink {
    fn entries(&self) -> Vec<(String, Value)> {
        self.entries.lock().unwrap().clone()
    }
}

impl EntrySink for RecordingEntrySink {
    fn append_entry(&self, namespace: &str, data: Value) -> Result<String, LoomError> {
        let mut entries = self.entries.lock().unwrap();
        entries.push((namespace.to_string(), data));
        Ok(format!("entry-{}", entries.len()))
    }
}

struct BlockingExecutor {
    started: Arc<Notify>,
    gate: Mutex<Option<oneshot::Receiver<()>>>,
}

#[async_trait]
impl NestedToolExecutor for BlockingExecutor {
    async fn execute_tool(
        &self,
        _extension_id: &str,
        _generation: Generation,
        _request: NestedToolRequest,
    ) -> Result<ToolResult, LoomError> {
        self.started.notify_one();
        let gate = { self.gate.lock().unwrap().take() };
        if let Some(gate) = gate {
            let _ = gate.await;
        }
        Ok(ToolResult::text("nested-done"))
    }
}

#[tokio::test]
async fn stuck_nested_tool_times_out_and_actor_drains_queued_reload() {
    let dir = tempfile::tempdir().unwrap();
    write_script(
        dir.path(),
        "stuck.lua",
        r#"
loom.register_tool{
  name = "outer",
  execute = function(args, ctx)
    local ok, err = pcall(function() return ctx.execute_tool("stuck", {}) end)
    if ok then return "ok" end
    return "err:" .. tostring(err)
  end,
}
loom.register_tool{
  name = "ping",
  execute = function() return "pong" end,
}
loom.on("session_shutdown", function()
  loom.append_entry{ namespace = "life", data = { stage = "shutdown" } }
end)
"#,
    );
    let started = Arc::new(Notify::new());
    let (gate_tx, gate_rx) = oneshot::channel();
    let executor = Arc::new(BlockingExecutor {
        started: Arc::clone(&started),
        gate: Mutex::new(Some(gate_rx)),
    });
    let sink = Arc::new(RecordingEntrySink::default());
    let sink_dyn: Arc<dyn EntrySink> = sink.clone();
    let host = Arc::new(ExtensionHost::load_with_layout(
        WorkspaceLayout::new(dir.path(), ".loom"),
        ExtensionOptions::default()
            .with_workspace_trusted(true)
            .with_callback_timeout(Duration::from_millis(100))
            .with_nested_tool_executor(executor)
            .with_entry_sink(sink_dyn),
    ));
    let set = host.current();
    assert!(set.load_errors().is_empty(), "{:?}", set.load_errors());
    let outer = set
        .tools()
        .into_iter()
        .find(|tool| tool.name() == "outer")
        .unwrap();

    let reload_host = Arc::clone(&host);
    let reload = async move {
        started.notified().await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        tokio::task::spawn_blocking(move || reload_host.reload())
            .await
            .unwrap()
    };
    let (result, snapshot) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(outer.execute(json!({}), tool_ctx("outer")), reload)
    })
    .await
    .expect("stuck nested tool blocked the queued reload");
    drop(gate_tx);

    let text = text_of(&result);
    assert!(text.contains("timed out"), "{}", text);
    assert_eq!(snapshot.generation(), 2);
    let ping = snapshot
        .tools()
        .into_iter()
        .find(|tool| tool.name() == "ping")
        .unwrap();
    let result = tokio::time::timeout(
        Duration::from_secs(2),
        ping.execute(json!({}), tool_ctx("ping")),
    )
    .await
    .expect("new generation actor is not usable");
    assert!(!result.is_error, "{}", text_of(&result));
    assert_eq!(text_of(&result), "pong");
    let entries = sink.entries();
    assert!(
        entries
            .iter()
            .any(|(_, value)| value["stage"] == json!("shutdown")),
        "old session_shutdown was not drained: {entries:?}"
    );
}

struct DelayedReentrantExecutor {
    delay: Duration,
    started: Arc<Notify>,
    cancel: Mutex<Option<oneshot::Receiver<()>>>,
    nested_tool: Arc<OnceLock<Arc<dyn Tool>>>,
}

#[async_trait]
impl NestedToolExecutor for DelayedReentrantExecutor {
    async fn execute_tool(
        &self,
        _extension_id: &str,
        _generation: Generation,
        _request: NestedToolRequest,
    ) -> Result<ToolResult, LoomError> {
        self.started.notify_one();
        let cancel = { self.cancel.lock().unwrap().take() };
        if let Some(cancel) = cancel {
            tokio::select! {
                _ = tokio::time::sleep(self.delay) => {}
                _ = cancel => return Err(LoomError::tool("cancelled by test")),
            }
        } else {
            tokio::time::sleep(self.delay).await;
        }
        let nested_tool = self
            .nested_tool
            .get()
            .expect("nested Lua tool installed")
            .clone();
        nested_tool.execute(json!({}), tool_ctx("late")).await;
        Ok(ToolResult::text("late-returned"))
    }
}

#[tokio::test]
async fn late_reentrant_callback_is_rejected_after_outer_deadline() {
    let dir = tempfile::tempdir().unwrap();
    write_script(
        dir.path(),
        "reentrant.lua",
        r#"
loom.register_tool{
  name = "late",
  execute = function()
    loom.append_entry{ namespace = "reentrant", data = { stage = "late_reentrant" } }
    return "late"
  end,
}
loom.register_tool{
  name = "outer",
  execute = function(args, ctx)
    local ok, err = pcall(function() return ctx.execute_tool("stuck", {}) end)
    if ok then return "ok" end
    return "err:" .. tostring(err)
  end,
}
"#,
    );
    let started = Arc::new(Notify::new());
    let (cancel_tx, cancel_rx) = oneshot::channel();
    let nested_tool = Arc::new(OnceLock::new());
    let executor = Arc::new(DelayedReentrantExecutor {
        delay: Duration::from_millis(250),
        started,
        cancel: Mutex::new(Some(cancel_rx)),
        nested_tool: Arc::clone(&nested_tool),
    });
    let sink = Arc::new(RecordingEntrySink::default());
    let sink_dyn: Arc<dyn EntrySink> = sink.clone();
    let host = ExtensionHost::load_with_layout(
        WorkspaceLayout::new(dir.path(), ".loom"),
        ExtensionOptions::default()
            .with_workspace_trusted(true)
            .with_callback_timeout(Duration::from_millis(100))
            .with_nested_tool_executor(executor)
            .with_entry_sink(sink_dyn),
    );
    let set = host.current();
    assert!(set.load_errors().is_empty(), "{:?}", set.load_errors());
    let tools = set.tools();
    assert!(
        nested_tool
            .set(
                tools
                    .iter()
                    .find(|tool| tool.name() == "late")
                    .unwrap()
                    .clone()
            )
            .is_ok()
    );
    let outer = tools
        .iter()
        .find(|tool| tool.name() == "outer")
        .unwrap()
        .clone();

    let result = tokio::time::timeout(
        Duration::from_secs(5),
        outer.execute(json!({}), tool_ctx("outer")),
    )
    .await
    .expect("nested tool wait bypassed the callback deadline");
    let _ = cancel_tx.send(());
    let text = text_of(&result);
    assert!(text.contains("timed out"), "{}", text);
    assert!(
        sink.entries().is_empty(),
        "expired outer deadline must reject late reentrant callbacks: {:?}",
        sink.entries()
    );
}

struct ImmediateReentrantExecutor {
    nested_tool: Arc<OnceLock<Arc<dyn Tool>>>,
}

#[async_trait]
impl NestedToolExecutor for ImmediateReentrantExecutor {
    async fn execute_tool(
        &self,
        _extension_id: &str,
        _generation: Generation,
        _request: NestedToolRequest,
    ) -> Result<ToolResult, LoomError> {
        let nested_tool = self
            .nested_tool
            .get()
            .expect("nested Lua tool installed")
            .clone();
        Ok(nested_tool.execute(json!({}), tool_ctx("spin")).await)
    }
}

#[tokio::test]
async fn reentrant_lua_tool_shares_outer_callback_deadline() {
    let dir = tempfile::tempdir().unwrap();
    write_script(
        dir.path(),
        "reentrant_spin.lua",
        r#"
loom.register_tool{
  name = "spin",
  execute = function() while true do end end,
}
loom.register_tool{
  name = "outer",
  execute = function(args, ctx)
    local ok, res = pcall(function() return ctx.execute_tool("spin", {}) end)
    if not ok then return "err:" .. tostring(res) end
    return tostring(res.is_error) .. "|" .. tostring(res.content[1].text)
  end,
}
"#,
    );
    let nested_tool = Arc::new(OnceLock::new());
    let executor = Arc::new(ImmediateReentrantExecutor {
        nested_tool: Arc::clone(&nested_tool),
    });
    let host = ExtensionHost::load_with_layout(
        WorkspaceLayout::new(dir.path(), ".loom"),
        ExtensionOptions::default()
            .with_workspace_trusted(true)
            .with_callback_timeout(Duration::from_millis(100))
            .with_nested_tool_executor(executor),
    );
    let set = host.current();
    assert!(set.load_errors().is_empty(), "{:?}", set.load_errors());
    let tools = set.tools();
    assert!(
        nested_tool
            .set(
                tools
                    .iter()
                    .find(|tool| tool.name() == "spin")
                    .unwrap()
                    .clone()
            )
            .is_ok()
    );
    let outer = tools
        .iter()
        .find(|tool| tool.name() == "outer")
        .unwrap()
        .clone();
    let started = std::time::Instant::now();
    let result = tokio::time::timeout(
        Duration::from_secs(5),
        outer.execute(json!({}), tool_ctx("outer")),
    )
    .await
    .expect("reentrant callback bypassed the shared outer deadline");
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "reentrant callback did not stop at the outer deadline: {:?}",
        started.elapsed()
    );
    let text = text_of(&result);
    assert!(text.contains("timed out"), "{}", text);
}
