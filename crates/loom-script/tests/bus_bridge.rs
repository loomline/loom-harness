use loom_layout::WorkspaceLayout;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use loom_core::{CancellationToken, ContentBlock, LoomError, Tool, ToolContext, ToolResult};
use loom_ext::{
    AgentKind, BackgroundWorkSummary, BusSink, ExecutionScope, Generation, publish_bus_event,
};
use loom_script::{ExtensionHost, ExtensionOptions, ExtensionSet};
use serde_json::{Value, json};

fn write_script(workspace: &Path, name: &str, source: &str) {
    let dir = workspace.join(".loom").join("extensions");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(name), source).unwrap();
}

fn write_package(workspace: &Path, name: &str, manifest: &str, source: &str) {
    let dir = workspace.join(".loom").join("extensions").join(name);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("manifest.toml"), manifest).unwrap();
    std::fs::write(dir.join("main.lua"), source).unwrap();
}

fn scope() -> ExecutionScope {
    ExecutionScope {
        session_id: "sess-1".to_string(),
        agent_id: "agent-1".to_string(),
        parent_session_id: None,
        agent_kind: AgentKind::Main,
        model: None,
        trigger: None,
        background_work: BackgroundWorkSummary {
            active: 2,
            queued: 3,
        },
        host: BTreeMap::new(),
    }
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

async fn run_named_tool(set: &ExtensionSet, name: &str) -> String {
    let tool: Arc<dyn Tool> = set
        .tools()
        .into_iter()
        .find(|tool| tool.name() == name)
        .unwrap_or_else(|| panic!("missing tool {name}"));
    let result = tool.execute(json!({}), tool_ctx(name)).await;
    assert!(!result.is_error, "{}", text_of(&result));
    text_of(&result)
}

type Published = (String, Generation, String, Value, Option<ExecutionScope>);

#[derive(Default)]
struct RecordingBusSink {
    published: Mutex<Vec<Published>>,
}

#[async_trait]
impl BusSink for RecordingBusSink {
    async fn publish(
        &self,
        extension_id: &str,
        generation: Generation,
        topic: &str,
        payload: Value,
        scope: Option<ExecutionScope>,
    ) -> Result<(), LoomError> {
        self.published.lock().unwrap().push((
            extension_id.to_string(),
            generation,
            topic.to_string(),
            payload,
            scope,
        ));
        Ok(())
    }
}

#[tokio::test]
async fn bus_publish_and_subscribe_round_trip_with_scope() {
    let dir = tempfile::tempdir().unwrap();
    write_script(
        dir.path(),
        "ext.lua",
        r#"
captured = nil
loom.bus.subscribe("demo/topic", function(ev, ctx)
  captured = {
    type = ev.type,
    topic = ev.topic,
    payload_text = ev.payload.text,
    payload_n = ev.payload.n,
    scope_session = ev.scope and ev.scope.session_id or nil,
    agent_id = ev.agent_id,
    ctx_agent_id = ctx.agent_id,
    ctx_session_id = ctx.session_id,
  }
end)
loom.register_tool{
  name = "publish",
  execute = function(args, ctx)
    return tostring(loom.bus.publish("demo/out", { n = 7, ok = true }))
  end,
}
loom.register_tool{
  name = "captured",
  execute = function()
    if not captured then return "none" end
    local c = captured
    return table.concat({
      c.type,
      c.topic,
      tostring(c.payload_text),
      tostring(c.payload_n),
      tostring(c.scope_session),
      tostring(c.agent_id),
      tostring(c.ctx_agent_id),
      tostring(c.ctx_session_id),
    }, "|")
  end,
}
"#,
    );
    let sink = Arc::new(RecordingBusSink::default());
    let sink_dyn: Arc<dyn BusSink> = sink.clone();
    let host = ExtensionHost::load_with_layout(
        WorkspaceLayout::new(dir.path(), ".loom"),
        ExtensionOptions::default()
            .with_bus_sink(sink_dyn)
            .with_scope(scope())
            .with_workspace_trusted(true),
    );
    let set = host.current();
    assert!(set.load_errors().is_empty(), "{:?}", set.load_errors());

    let output = run_named_tool(&set, "publish").await;
    assert_eq!(output, "true");
    let published = sink.published.lock().unwrap().clone();
    assert_eq!(
        published,
        vec![(
            "ext".to_string(),
            Generation::new(1),
            "demo/out".to_string(),
            json!({"n": 7, "ok": true}),
            Some(scope()),
        )]
    );

    publish_bus_event(
        &set.snapshot(),
        "demo/topic",
        &json!({"text": "hi", "n": 3}),
        Some(&scope()),
    )
    .await
    .unwrap();
    let output = run_named_tool(&set, "captured").await;
    assert_eq!(output, "bus|demo/topic|hi|3|sess-1|agent-1|agent-1|sess-1");

    publish_bus_event(
        &set.snapshot(),
        "demo/topic",
        &json!({"text": "none"}),
        None,
    )
    .await
    .unwrap();
    let output = run_named_tool(&set, "captured").await;
    assert_eq!(output, "bus|demo/topic|none|nil|nil|nil|agent-1|sess-1");
    assert!(set.take_runtime_errors().is_empty());
}

#[tokio::test]
async fn bus_validation_capability_and_load_errors_fail_closed() {
    let dir = tempfile::tempdir().unwrap();
    write_package(
        dir.path(),
        "limited",
        "name = \"limited\"\nversion = \"0.1.0\"\nrequires = [\"tool:register\"]\n",
        r#"
local subscribe_err = ""
local ok, err = pcall(function()
  loom.bus.subscribe("demo/topic", function() end)
end)
if not ok then subscribe_err = tostring(err) end

loom.register_tool{
  name = "capability_probe",
  execute = function(args, ctx)
    local ok2, err2 = pcall(function()
      return loom.bus.publish("demo/out", { ok = true })
    end)
    return subscribe_err .. "|" .. (ok2 and "OK" or tostring(err2))
  end,
}
"#,
    );
    write_script(
        dir.path(),
        "validate.lua",
        r#"
local load_subscribe_err = ""
local ok_sub, err_sub = pcall(function()
  loom.bus.subscribe("single", function() end)
end)
if not ok_sub then load_subscribe_err = tostring(err_sub) end

loom.register_tool{
  name = "validate",
  execute = function(args, ctx)
    local function try(fn)
      local ok, err = pcall(fn)
      return ok and "OK" or tostring(err)
    end
    return table.concat({
      load_subscribe_err,
      try(function() loom.bus.publish("single", {}) end),
      try(function() loom.bus.publish(5, {}) end),
      try(function() loom.bus.publish("demo/out", function() end) end),
      try(function() loom.bus.subscribe("demo/topic", function() end) end),
      try(function() return loom.bus.publish("demo/out", { ok = true }) end),
    }, "|")
  end,
}
"#,
    );
    let sink = Arc::new(RecordingBusSink::default());
    let sink_dyn: Arc<dyn BusSink> = sink.clone();
    let host = ExtensionHost::load_with_layout(
        WorkspaceLayout::new(dir.path(), ".loom"),
        ExtensionOptions::default()
            .with_bus_sink(sink_dyn)
            .with_workspace_trusted(true),
    );
    let set = host.current();
    assert!(set.load_errors().is_empty(), "{:?}", set.load_errors());

    let output = run_named_tool(&set, "capability_probe").await;
    let parts: Vec<&str> = output.split('|').collect();
    assert!(
        parts[0].contains("missing capability: event:subscribe"),
        "{}",
        parts[0]
    );
    assert!(
        parts[1].contains("missing capability: event:publish"),
        "{}",
        parts[1]
    );

    let output = run_named_tool(&set, "validate").await;
    let parts: Vec<&str> = output.split('|').collect();
    assert_eq!(parts.len(), 6, "{output}");
    assert!(parts[0].contains("invalid bus topic"), "{}", parts[0]);
    assert!(parts[0].contains("single"), "{}", parts[0]);
    assert!(parts[1].contains("invalid bus topic"), "{}", parts[1]);
    assert!(parts[2].contains("topic must be a string"), "{}", parts[2]);
    assert!(parts[3].contains("invalid payload"), "{}", parts[3]);
    assert!(
        parts[4].contains("can only be called while extension scripts are loading"),
        "{}",
        parts[4]
    );
    assert_eq!(parts[5], "OK");
    assert_eq!(sink.published.lock().unwrap().len(), 1);

    let bad_dir = tempfile::tempdir().unwrap();
    write_script(
        bad_dir.path(),
        "bad.lua",
        r#"loom.bus.subscribe("single", function() end)"#,
    );
    let host = ExtensionHost::load_with_layout(
        WorkspaceLayout::new(bad_dir.path(), ".loom"),
        ExtensionOptions::default().with_workspace_trusted(true),
    );
    let errors = host.current().load_errors();
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(errors[0].source.ends_with("bad.lua"), "{errors:?}");
    assert!(
        errors[0].message.contains("invalid bus topic"),
        "{errors:?}"
    );
}

#[tokio::test]
async fn bus_callback_errors_are_recorded_and_swallowed() {
    let dir = tempfile::tempdir().unwrap();
    write_script(
        dir.path(),
        "ext.lua",
        r#"
loom.bus.subscribe("demo/err", function(ev, ctx)
  error("bus boom")
end)
loom.register_tool{
  name = "ping",
  execute = function() return "pong" end,
}
loom.register_tool{
  name = "publish_without_sink",
  execute = function(args, ctx)
    local ok, err = pcall(function()
      return loom.bus.publish("demo/out", {})
    end)
    return tostring(ok) .. ":" .. tostring(err)
  end,
}
"#,
    );
    let host = ExtensionHost::load_with_layout(
        WorkspaceLayout::new(dir.path(), ".loom"),
        ExtensionOptions::default().with_workspace_trusted(true),
    );
    let set = host.current();
    assert!(set.load_errors().is_empty(), "{:?}", set.load_errors());

    publish_bus_event(&set.snapshot(), "demo/err", &json!({}), None)
        .await
        .unwrap();
    let errors = set.take_runtime_errors();
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert_eq!(errors[0].source, "hook:bus:demo/err");
    assert!(errors[0].message.contains("bus boom"), "{errors:?}");

    assert_eq!(run_named_tool(&set, "ping").await, "pong");
    let output = run_named_tool(&set, "publish_without_sink").await;
    assert!(output.starts_with("false:"), "{output}");
    assert!(output.contains("no bus sink"), "{output}");
}

#[tokio::test]
async fn bus_only_extension_set_is_not_empty() {
    let dir = tempfile::tempdir().unwrap();
    write_script(
        dir.path(),
        "listener.lua",
        r#"loom.bus.subscribe("demo/topic", function() end)"#,
    );
    let host = ExtensionHost::load_with_layout(
        WorkspaceLayout::new(dir.path(), ".loom"),
        ExtensionOptions::default().with_workspace_trusted(true),
    );
    let set = host.current();
    assert!(set.load_errors().is_empty(), "{:?}", set.load_errors());
    assert!(
        !set.is_empty(),
        "a bus-subscription-only extension set must not report empty"
    );

    let empty_dir = tempfile::tempdir().unwrap();
    let empty_host = ExtensionHost::load_with_layout(
        WorkspaceLayout::new(empty_dir.path(), ".loom"),
        ExtensionOptions::default().with_workspace_trusted(true),
    );
    assert!(empty_host.current().is_empty());
}
