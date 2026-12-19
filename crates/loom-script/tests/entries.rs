use loom_layout::WorkspaceLayout;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use loom_core::{
    CancellationToken, ContentBlock, Hook, HookDecision, LoomError, ToolCallContext, ToolContext,
};
use loom_script::{EntrySink, ExtensionHost, ExtensionOptions};
use serde_json::{Value, json};
use tempfile::TempDir;

fn ext_dir(workspace: &Path) -> PathBuf {
    workspace.join(".loom").join("extensions")
}

fn write_script(workspace: &Path, name: &str, source: &str) {
    let dir = ext_dir(workspace);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(name), source).unwrap();
}

fn host_with_sink(source: &str, sink: Arc<dyn EntrySink>) -> (TempDir, ExtensionHost) {
    let dir = tempfile::tempdir().unwrap();
    write_script(dir.path(), "ext.lua", source);
    let options = ExtensionOptions::default()
        .with_entry_sink(sink)
        .with_workspace_trusted(true);
    let host = ExtensionHost::load_with_layout(WorkspaceLayout::new(dir.path(), ".loom"), options);
    (dir, host)
}

#[derive(Default)]
struct RecordingSink {
    entries: Mutex<Vec<(String, Value)>>,
}

impl RecordingSink {
    fn entries(&self) -> Vec<(String, Value)> {
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

impl EntrySink for RecordingSink {
    fn append_entry(&self, namespace: &str, data: Value) -> Result<String, LoomError> {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries.push((namespace.to_string(), data));
        Ok(format!("entry-{}", entries.len()))
    }
}

struct FailingSink {
    called: AtomicBool,
}

impl EntrySink for FailingSink {
    fn append_entry(&self, _namespace: &str, _data: Value) -> Result<String, LoomError> {
        self.called.store(true, Ordering::SeqCst);
        Err(LoomError::session("disk full"))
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

fn text_of(result: &loom_core::ToolResult) -> String {
    match result.content.first() {
        Some(ContentBlock::Text { text }) => text.clone(),
        other => panic!("expected a text content block, got {other:?}"),
    }
}

fn call_ctx(tool_name: &str) -> ToolCallContext {
    ToolCallContext {
        call_id: "call-1".to_string(),
        tool_name: tool_name.to_string(),
        arguments: json!({}),
        cancel: CancellationToken::new(),
    }
}

fn hook_of(set: &loom_script::ExtensionSet) -> Arc<dyn Hook> {
    let hooks = set.hooks();
    assert_eq!(hooks.len(), 1);
    hooks[0].clone()
}

#[tokio::test]
async fn append_entry_from_tools_hook_and_command() {
    let sink = Arc::new(RecordingSink::default());
    let sink_dyn: Arc<dyn EntrySink> = sink.clone();
    let (_dir, host) = host_with_sink(
        r#"
loom.register_tool{
  name = "save",
  execute = function(args, ctx)
    local id = loom.append_entry{
      namespace = args.ns,
      data = { payload = args.payload, list = { 1, 2, 3 }, ok = true },
    }
    return "id=" .. id
  end,
}
loom.register_tool{
  name = "save_default",
  execute = function(args, ctx)
    return loom.append_entry{ data = { note = "default" } }
  end,
}
loom.register_command{
  name = "save_cmd",
  execute = function(args, ctx)
    local id = loom.append_entry{ namespace = "cmd", data = { arg = args } }
    return "cmd:" .. id
  end,
}
loom.on("before_tool_call", function(ev)
  if ev.tool_name == "hooked" then
    loom.append_entry{
      namespace = "hook",
      data = { tool = ev.tool_name, call = ev.tool_call_id },
    }
  end
end)
"#,
        sink_dyn,
    );
    let set = host.current();
    let tools = set.tools();
    let save = tools.iter().find(|t| t.name() == "save").unwrap().clone();
    let save_default = tools
        .iter()
        .find(|t| t.name() == "save_default")
        .unwrap()
        .clone();

    let payload = json!({"a": [1, 2], "b": {"c": "d"}});
    let result = save
        .execute(json!({"ns": "notes", "payload": payload}), tool_ctx("save"))
        .await;
    assert!(!result.is_error);
    assert_eq!(text_of(&result), "id=entry-1");

    let result = save_default
        .execute(json!({}), tool_ctx("save_default"))
        .await;
    assert!(!result.is_error);
    assert_eq!(text_of(&result), "entry-2");

    let hook = hook_of(&set);
    let mut call = call_ctx("hooked");
    assert_eq!(
        hook.before_tool_call(&mut call).await.unwrap(),
        HookDecision::Continue
    );

    let output = set.run_command("save_cmd", "hello").await.unwrap();
    assert_eq!(output.as_deref(), Some("cmd:entry-4"));

    assert_eq!(
        sink.entries(),
        vec![
            (
                "notes".to_string(),
                json!({"payload": payload, "list": [1, 2, 3], "ok": true}),
            ),
            ("extension".to_string(), json!({"note": "default"}),),
            (
                "hook".to_string(),
                json!({"tool": "hooked", "call": "call-1"}),
            ),
            ("cmd".to_string(), json!({"arg": "hello"}),),
        ]
    );
    assert!(set.take_runtime_errors().is_empty());
}

#[tokio::test]
async fn append_entry_without_sink_reports_lua_error() {
    let dir = tempfile::tempdir().unwrap();
    write_script(
        dir.path(),
        "ext.lua",
        r#"
loom.register_tool{
  name = "save",
  execute = function(args, ctx)
    return loom.append_entry{ data = { x = 1 } }
  end,
}
loom.on("before_tool_call", function(ev)
  loom.append_entry{ data = { x = 1 } }
end)
"#,
    );
    let host = ExtensionHost::load_with_layout(
        WorkspaceLayout::new(dir.path(), ".loom"),
        ExtensionOptions::default().with_workspace_trusted(true),
    );
    let set = host.current();
    let tool = set.tools()[0].clone();
    let result = tool.execute(json!({}), tool_ctx("save")).await;
    assert!(result.is_error);
    assert!(text_of(&result).contains("has no session entry sink"));
    let errors = set.take_runtime_errors();
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].source, "tool:save");

    let hook = hook_of(&set);
    let mut call = call_ctx("save");
    let error = hook.before_tool_call(&mut call).await.unwrap_err();
    assert!(error.message.contains("no session entry sink"), "{error:?}");
    let errors = set.take_runtime_errors();
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].source, "hook:before_tool_call");
    assert!(errors[0].message.contains("no session entry sink"));
}

#[tokio::test]
async fn append_entry_validates_arguments() {
    let sink = Arc::new(RecordingSink::default());
    let sink_dyn: Arc<dyn EntrySink> = sink.clone();
    let (_dir, host) = host_with_sink(
        r#"
loom.register_tool{
  name = "bad",
  execute = function(args, ctx)
    if args.mode == "missing_data" then
      return loom.append_entry{ namespace = "ns" }
    end
    if args.mode == "empty_namespace" then
      return loom.append_entry{ namespace = "", data = { x = 1 } }
    end
    if args.mode == "bad_namespace" then
      return loom.append_entry{ namespace = 5, data = { x = 1 } }
    end
    return loom.append_entry("not a table")
  end,
}
"#,
        sink_dyn,
    );
    let set = host.current();
    let tool = set.tools()[0].clone();
    for (mode, needle) in [
        ("missing_data", "`data` is required"),
        ("empty_namespace", "`namespace` must not be empty"),
        ("bad_namespace", "`namespace` must be a string"),
        ("bad_arg", "expected a table argument"),
    ] {
        let result = tool.execute(json!({"mode": mode}), tool_ctx("bad")).await;
        assert!(result.is_error, "mode {mode}");
        assert!(
            text_of(&result).contains(needle),
            "mode {mode}: {}",
            text_of(&result)
        );
        assert_eq!(set.take_runtime_errors().len(), 1);
    }
    assert!(sink.entries().is_empty());
}

#[tokio::test]
async fn append_entry_sink_errors_surface_as_runtime_errors() {
    let sink = Arc::new(FailingSink {
        called: AtomicBool::new(false),
    });
    let sink_dyn: Arc<dyn EntrySink> = sink.clone();
    let (_dir, host) = host_with_sink(
        r#"
loom.register_tool{
  name = "save",
  execute = function(args, ctx)
    return loom.append_entry{ data = { x = 1 } }
  end,
}
loom.on("before_tool_call", function(ev)
  if ev.tool_name == "hooked" then
    loom.append_entry{ data = { x = 1 } }
  end
end)
"#,
        sink_dyn,
    );
    let set = host.current();
    let tool = set.tools()[0].clone();
    let result = tool.execute(json!({}), tool_ctx("save")).await;
    assert!(result.is_error);
    assert!(text_of(&result).contains("disk full"));
    let errors = set.take_runtime_errors();
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].source, "tool:save");
    assert!(errors[0].message.contains("disk full"));

    let hook = hook_of(&set);
    let mut call = call_ctx("hooked");
    let error = hook.before_tool_call(&mut call).await.unwrap_err();
    assert!(error.message.contains("disk full"), "{error:?}");
    let errors = set.take_runtime_errors();
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].source, "hook:before_tool_call");
    assert!(errors[0].message.contains("disk full"));
    assert!(sink.called.load(Ordering::SeqCst));
}

#[tokio::test]
async fn stale_generation_append_entry_is_rejected() {
    let sink = Arc::new(RecordingSink::default());
    let sink_dyn: Arc<dyn EntrySink> = sink.clone();
    let (dir, host) = host_with_sink(
        r#"
loom.register_tool{
  name = "writer",
  execute = function(args, ctx)
    return loom.append_entry{ namespace = "gen", data = { v = 1 } }
  end,
}
loom.register_tool{
  name = "reader",
  execute = function(args, ctx) return "read-ok" end,
}
"#,
        sink_dyn,
    );
    let set_v1 = host.current();
    assert_eq!(set_v1.generation(), 1);
    let old_writer = set_v1
        .tools()
        .into_iter()
        .find(|t| t.name() == "writer")
        .unwrap();
    let old_reader = set_v1
        .tools()
        .into_iter()
        .find(|t| t.name() == "reader")
        .unwrap();
    let result = old_writer.execute(json!({}), tool_ctx("writer")).await;
    assert!(!result.is_error);
    assert_eq!(text_of(&result), "entry-1");
    assert_eq!(sink.entries().len(), 1);

    write_script(
        dir.path(),
        "ext.lua",
        r#"
loom.register_tool{
  name = "writer",
  execute = function(args, ctx)
    return loom.append_entry{ namespace = "gen", data = { v = 2 } }
  end,
}
loom.register_tool{
  name = "reader",
  execute = function(args, ctx) return "read-ok-v2" end,
}
"#,
    );
    assert!(host.reload_if_changed());
    let set_v2 = host.current();
    assert_eq!(set_v2.generation(), 2);

    let result = old_writer.execute(json!({}), tool_ctx("writer")).await;
    assert!(result.is_error);
    assert!(
        text_of(&result).contains("stale extension generation"),
        "{}",
        text_of(&result)
    );
    assert_eq!(sink.entries().len(), 1);
    let errors = set_v1.take_runtime_errors();
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].source, "tool:writer");

    // Old tools that do not write keep working against the old Lua state.
    let result = old_reader.execute(json!({}), tool_ctx("reader")).await;
    assert!(!result.is_error);
    assert_eq!(text_of(&result), "read-ok");

    let new_writer = set_v2
        .tools()
        .into_iter()
        .find(|t| t.name() == "writer")
        .unwrap();
    let result = new_writer.execute(json!({}), tool_ctx("writer")).await;
    assert!(!result.is_error);
    assert_eq!(text_of(&result), "entry-2");
    assert_eq!(
        sink.entries(),
        vec![
            ("gen".to_string(), json!({"v": 1})),
            ("gen".to_string(), json!({"v": 2})),
        ]
    );
}

#[tokio::test]
async fn append_entry_at_load_time_is_not_rejected_as_stale() {
    let sink = Arc::new(RecordingSink::default());
    let sink_dyn: Arc<dyn EntrySink> = sink.clone();
    let (_dir, host) = host_with_sink(
        r#"
local boot_id = loom.append_entry{ namespace = "boot", data = { ok = true } }
loom.register_tool{
  name = "boot_id",
  execute = function() return boot_id end,
}
"#,
        sink_dyn,
    );
    let set = host.current();
    assert!(
        set.load_errors().is_empty(),
        "unexpected load errors: {:?}",
        set.load_errors()
    );
    let tool = set
        .tools()
        .into_iter()
        .find(|t| t.name() == "boot_id")
        .expect("tool registered after load-time append_entry");
    let result = tool.execute(json!({}), tool_ctx("boot_id")).await;
    assert!(!result.is_error);
    assert_eq!(text_of(&result), "entry-1");
    assert_eq!(
        sink.entries(),
        vec![("boot".to_string(), json!({"ok": true}))]
    );
}
