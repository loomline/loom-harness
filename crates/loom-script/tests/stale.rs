use loom_layout::WorkspaceLayout;
use std::path::Path;
use std::sync::{Arc, Mutex};

use loom_core::{CancellationToken, ContentBlock, LoomError, ToolContext, ToolResult};
use loom_script::{EntrySink, ExtensionHost, ExtensionOptions};
use serde_json::{Value, json};

fn write_script(workspace: &Path, name: &str, source: &str) {
    let dir = workspace.join(".loom").join("extensions");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(name), source).unwrap();
}

#[derive(Default)]
struct RecordingSink {
    entries: Mutex<Vec<(String, Value)>>,
}

impl EntrySink for RecordingSink {
    fn append_entry(&self, namespace: &str, data: Value) -> Result<String, LoomError> {
        let mut entries = self.entries.lock().unwrap();
        entries.push((namespace.to_string(), data));
        Ok(format!("entry-{}", entries.len()))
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

const V1: &str = r#"
local calls = {
  register_tool = function()
    loom.register_tool{ name = "late_tool", execute = function() return "late" end }
  end,
  register_command = function()
    loom.register_command{ name = "late_cmd", execute = function() return "late" end }
  end,
  register_provider = function()
    loom.register_provider{ name = "late_provider", stream = function() return {} end }
  end,
  register_hook = function()
    loom.on("before_tool_call", function() return { deny = "late" } end)
  end,
  register_event = function()
    loom.on("agent_start", function() end)
  end,
  register_middleware = function()
    loom.register_middleware{ tool_call = function() end }
  end,
  register_skill = function()
    loom.register_skill{ name = "late_skill", instructions = "late" }
  end,
  register_template = function()
    loom.register_template{ name = "late_template", template = "late" }
  end,
  register_subagent = function()
    loom.register_subagent{ name = "late_subagent" }
  end,
  append_entry = function()
    loom.append_entry{ namespace = "late", data = { late = true } }
  end,
}

loom.register_tool{
  name = "stale_probe",
  execute = function(args, ctx)
    local ok, err = pcall(calls[args.op])
    if ok then return "unexpected success: " .. tostring(args.op) end
    return tostring(err)
  end,
}
"#;

#[tokio::test]
async fn stale_generation_rejects_every_host_mutating_operation() {
    let dir = tempfile::tempdir().unwrap();
    write_script(dir.path(), "ext.lua", V1);
    let sink = Arc::new(RecordingSink::default());
    let sink_dyn: Arc<dyn EntrySink> = sink.clone();
    let host = ExtensionHost::load_with_layout(
        WorkspaceLayout::new(dir.path(), ".loom"),
        ExtensionOptions::default()
            .with_entry_sink(sink_dyn)
            .with_workspace_trusted(true),
    );
    let set_v1 = host.current();
    let old_tool = set_v1
        .tools()
        .into_iter()
        .find(|tool| tool.name() == "stale_probe")
        .expect("stale_probe tool")
        .clone();

    write_script(
        dir.path(),
        "ext.lua",
        r#"
loom.register_tool{
  name = "current_probe",
  execute = function() return "v2" end,
}
"#,
    );
    assert!(host.reload_if_changed());
    let set_v2 = host.current();
    assert_eq!(set_v2.generation(), 2);

    for op in [
        "register_tool",
        "register_command",
        "register_provider",
        "register_hook",
        "register_event",
        "register_middleware",
        "register_skill",
        "register_template",
        "register_subagent",
        "append_entry",
    ] {
        let result = old_tool
            .execute(json!({"op": op}), tool_ctx("stale_probe"))
            .await;
        assert!(!result.is_error, "{op}: {}", text_of(&result));
        let text = text_of(&result);
        assert!(
            text.contains("stale extension generation"),
            "{op}: expected stale error, got {text}"
        );
        assert!(!text.contains("unexpected success"), "{op}: {text}");
    }

    let tools: Vec<String> = set_v2
        .tools()
        .into_iter()
        .map(|tool| tool.name().to_string())
        .collect();
    assert_eq!(tools, vec!["current_probe".to_string()]);
    assert!(set_v2.commands().is_empty());
    assert!(set_v2.providers().is_empty());
    assert!(set_v2.middlewares().is_empty());
    assert!(set_v2.skills().is_empty());
    assert!(set_v2.templates().is_empty());
    assert!(set_v2.subagents().is_empty());
    assert!(set_v2.hooks().is_empty());
    assert!(sink.entries.lock().unwrap().is_empty());

    // The script catches each stale error with `pcall`, so it becomes a tool
    // result rather than an uncaught runtime error; the old actor stays alive
    // and reachable for in-flight work.
    assert_eq!(old_tool.name(), "stale_probe");
}
