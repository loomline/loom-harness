use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use loom_core::{CancellationToken, ContentBlock, Tool, ToolContext, ToolResult};
use loom_ext::abi::{
    EVENT_SUBSCRIBE, HostServiceRouter, LifecycleEvent, RuntimeAdapter, SESSION_WRITE, ServiceCall,
    ServiceError, SessionShutdownReason, TOOL_EXECUTE, TOOL_REGISTER,
};
use loom_layout::WorkspaceLayout;
use loom_script::{LuaRuntimeAdapter, discover_lua_specs};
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
        ..Default::default()
    }
}

fn text_of(result: &ToolResult) -> String {
    match result.content.first() {
        Some(ContentBlock::Text { text }) => text.clone(),
        other => panic!("expected text block, got {other:?}"),
    }
}

fn caps() -> BTreeSet<String> {
    [TOOL_REGISTER, TOOL_EXECUTE, SESSION_WRITE, EVENT_SUBSCRIBE]
        .into_iter()
        .map(str::to_string)
        .collect()
}

struct BlockingRouter {
    started: Arc<Notify>,
    gate: Mutex<Option<oneshot::Receiver<()>>>,
    entries: Mutex<Vec<(String, Value)>>,
}

#[async_trait]
impl HostServiceRouter for BlockingRouter {
    async fn invoke(&self, call: ServiceCall) -> Result<Value, ServiceError> {
        match (call.service.as_str(), call.method.as_str()) {
            ("nested_tool", "execute") => {
                self.started.notify_one();
                let gate = self.gate.lock().unwrap().take();
                if let Some(gate) = gate {
                    let _ = gate.await;
                }
                Ok(json!({
                    "content": [{ "type": "text", "text": "nested-done" }],
                    "is_error": false,
                }))
            }
            ("session_log", "append_entry") => {
                let mut entries = self.entries.lock().unwrap();
                let ns = call
                    .params
                    .get("namespace")
                    .and_then(Value::as_str)
                    .unwrap_or("extension")
                    .to_string();
                let data = call.params.get("data").cloned().unwrap_or(Value::Null);
                entries.push((ns, data));
                Ok(json!(format!("entry-{}", entries.len())))
            }
            _ => Ok(json!({ "ok": true })),
        }
    }

    fn supports_service(&self, _service: &str) -> bool {
        true
    }

    fn service_names(&self) -> Vec<String> {
        vec!["nested_tool".to_string(), "session_log".to_string()]
    }
}

#[tokio::test]
async fn stuck_nested_tool_times_out_and_shutdown_drains_lifecycle() {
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
loom.on("session_shutdown", function()
  loom.append_entry{ namespace = "life", data = { stage = "shutdown" } }
end)
"#,
    );
    let cap_set = caps();
    let cap_list: Vec<String> = cap_set.iter().cloned().collect();
    let discovered = discover_lua_specs(
        &WorkspaceLayout::new(dir.path(), ".loom"),
        true,
        None,
        &[],
        &cap_list,
        &BTreeMap::new(),
    );
    assert!(discovered.load_errors.is_empty());

    let started = Arc::new(Notify::new());
    let (gate_tx, gate_rx) = oneshot::channel();
    let router = Arc::new(BlockingRouter {
        started: Arc::clone(&started),
        gate: Mutex::new(Some(gate_rx)),
        entries: Mutex::new(Vec::new()),
    });
    let adapter = LuaRuntimeAdapter::new().with_callback_timeout(Duration::from_millis(120));
    let generation = adapter
        .load_generation(loom_ext::abi::LoadGenerationRequest::new(
            1,
            discovered.specs.to_vec(),
            cap_set.clone(),
            router.clone(),
        ))
        .await
        .unwrap();
    assert!(
        generation.load_errors().is_empty(),
        "{:?}",
        generation.load_errors()
    );
    let outer = generation
        .contributions()
        .tools()
        .find(|t| t.tool.name() == "outer")
        .unwrap()
        .tool
        .clone();

    let result = tokio::time::timeout(
        Duration::from_secs(5),
        outer.execute(json!({}), tool_ctx("outer")),
    )
    .await
    .expect("stuck nested tool bypassed callback deadline");
    drop(gate_tx);

    let text = text_of(&result);
    assert!(
        text.contains("timed out"),
        "expected timeout error, got {text}"
    );

    generation
        .dispatch_lifecycle(loom_ext::abi::LifecycleDispatchRequest::new(
            LifecycleEvent::SessionShutdown {
                reason: SessionShutdownReason::Shutdown,
            },
            loom_ext::abi::AbiExecutionScope::root("sess-1"),
        ))
        .await
        .unwrap();
    let entries = router.entries.lock().unwrap().clone();
    assert!(
        entries.iter().any(|(_, v)| v["stage"] == json!("shutdown")),
        "session_shutdown entry missing: {entries:?}"
    );
    generation
        .shutdown(Duration::from_millis(200))
        .await
        .unwrap();
}

struct ReentrantRouter {
    nested_tool: Arc<OnceLock<Arc<dyn Tool>>>,
}

#[async_trait]
impl HostServiceRouter for ReentrantRouter {
    async fn invoke(&self, call: ServiceCall) -> Result<Value, ServiceError> {
        if call.service == "nested_tool" && call.method == "execute" {
            let nested = self
                .nested_tool
                .get()
                .expect("nested tool installed")
                .clone();
            let result = nested.execute(json!({}), tool_ctx("spin")).await;
            return Ok(json!({
                "content": result.content,
                "is_error": result.is_error,
                "error": result.error.map(|e| e.message),
            }));
        }
        Ok(json!({ "ok": true }))
    }

    fn supports_service(&self, _service: &str) -> bool {
        true
    }

    fn service_names(&self) -> Vec<String> {
        vec!["nested_tool".to_string()]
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
    let cap_set = caps();
    let cap_list: Vec<String> = cap_set.iter().cloned().collect();
    let discovered = discover_lua_specs(
        &WorkspaceLayout::new(dir.path(), ".loom"),
        true,
        None,
        &[],
        &cap_list,
        &BTreeMap::new(),
    );
    let nested_tool = Arc::new(OnceLock::new());
    let router = Arc::new(ReentrantRouter {
        nested_tool: Arc::clone(&nested_tool),
    });
    let adapter = LuaRuntimeAdapter::new().with_callback_timeout(Duration::from_millis(120));
    let generation = adapter
        .load_generation(loom_ext::abi::LoadGenerationRequest::new(
            1,
            discovered.specs.to_vec(),
            cap_set.clone(),
            router,
        ))
        .await
        .unwrap();
    assert!(
        generation.load_errors().is_empty(),
        "{:?}",
        generation.load_errors()
    );
    let spin = generation
        .contributions()
        .tools()
        .find(|t| t.tool.name() == "spin")
        .unwrap()
        .tool
        .clone();
    assert!(nested_tool.set(spin).is_ok());
    let outer = generation
        .contributions()
        .tools()
        .find(|t| t.tool.name() == "outer")
        .unwrap()
        .tool
        .clone();

    let started = std::time::Instant::now();
    let result = tokio::time::timeout(
        Duration::from_secs(5),
        outer.execute(json!({}), tool_ctx("outer")),
    )
    .await
    .expect("reentrant callback bypassed shared outer deadline");
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "reentrant callback did not stop at outer deadline: {:?}",
        started.elapsed()
    );
    let text = text_of(&result);
    assert!(
        text.contains("timed out"),
        "expected timeout error, got {text}"
    );
    generation
        .shutdown(Duration::from_millis(200))
        .await
        .unwrap();
}

struct CaptureRouter {
    calls: Mutex<Vec<Value>>,
}

#[async_trait]
impl HostServiceRouter for CaptureRouter {
    async fn invoke(&self, call: ServiceCall) -> Result<Value, ServiceError> {
        if call.service == "nested_tool" && call.method == "execute" {
            self.calls.lock().unwrap().push(call.params.clone());
            return Ok(json!({
                "content": [{ "type": "text", "text": "captured" }],
                "is_error": false,
            }));
        }
        Ok(json!({ "ok": true }))
    }

    fn supports_service(&self, _service: &str) -> bool {
        true
    }

    fn service_names(&self) -> Vec<String> {
        vec!["nested_tool".to_string()]
    }
}

#[tokio::test]
async fn lua_execute_tool_and_raw_invoke_cannot_spoof_depth_or_parent_call_id() {
    let dir = tempfile::tempdir().unwrap();
    write_script(
        dir.path(),
        "spoof.lua",
        r#"
loom.register_tool{
  name = "spoofer",
  execute = function(args, ctx)
    ctx.execute_tool("inner", { x = 1 }, { depth = 0, parent_call_id = "fake-parent" })
    ctx.invoke("nested_tool", "execute", {
      name = "inner",
      arguments = { x = 2 },
      depth = 0,
      parent_call_id = "fake-top",
      options = { depth = 0, parent_call_id = "fake-opt" },
    })
    return "done"
  end,
}
"#,
    );
    let cap_set = caps();
    let cap_list: Vec<String> = cap_set.iter().cloned().collect();
    let discovered = discover_lua_specs(
        &WorkspaceLayout::new(dir.path(), ".loom"),
        true,
        None,
        &[],
        &cap_list,
        &BTreeMap::new(),
    );
    assert!(discovered.load_errors.is_empty());

    let router = Arc::new(CaptureRouter {
        calls: Mutex::new(Vec::new()),
    });
    let adapter = LuaRuntimeAdapter::new();
    let generation = adapter
        .load_generation(loom_ext::abi::LoadGenerationRequest::new(
            1,
            discovered.specs.to_vec(),
            cap_set.clone(),
            router.clone(),
        ))
        .await
        .unwrap();
    assert!(
        generation.load_errors().is_empty(),
        "{:?}",
        generation.load_errors()
    );
    let spoofer = generation
        .contributions()
        .tools()
        .find(|t| t.tool.name() == "spoofer")
        .unwrap()
        .tool
        .clone();
    let result = spoofer.execute(json!({}), tool_ctx("spoofer")).await;
    assert!(!result.is_error, "{result:?}");

    let calls = router.calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 2, "{calls:?}");
    for (idx, params) in calls.iter().enumerate() {
        assert!(
            params.get("depth").is_none(),
            "call {idx} leaked depth: {params}"
        );
        assert!(
            params.get("parent_call_id").is_none(),
            "call {idx} leaked top-level parent_call_id: {params}"
        );
        assert!(
            params["options"].get("depth").is_none(),
            "call {idx} leaked options.depth: {params}"
        );
        assert_eq!(
            params["options"]["parent_call_id"],
            json!("call-1"),
            "call {idx} did not overwrite parent_call_id: {params}"
        );
    }

    generation
        .shutdown(Duration::from_millis(200))
        .await
        .unwrap();
}
