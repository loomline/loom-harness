use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use loom_core::{CancellationToken, ContentBlock, ToolContext, ToolResult};
use loom_ext::abi::{
    COMMAND_REGISTER, EVENT_SUBSCRIBE, HOOK_REGISTER, HostServiceRouter, MIDDLEWARE_REGISTER,
    PROVIDER_REGISTER, RuntimeAdapter, SESSION_WRITE, SKILL_REGISTER, SUBAGENT_REGISTER,
    ServiceCall, ServiceError, TEMPLATE_REGISTER, TOOL_REGISTER,
};
use loom_layout::WorkspaceLayout;
use loom_script::{LuaRuntimeAdapter, discover_lua_specs};
use serde_json::{Value, json};

fn write_script(workspace: &Path, name: &str, source: &str) {
    let dir = workspace.join(".loom").join("extensions");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(name), source).unwrap();
}

#[derive(Default)]
struct RecordingRouter {
    entries: Mutex<Vec<(String, Value)>>,
}

#[async_trait]
impl HostServiceRouter for RecordingRouter {
    async fn invoke(&self, call: ServiceCall) -> Result<Value, ServiceError> {
        if call.service == "session_log" && call.method == "append_entry" {
            let mut entries = self.entries.lock().unwrap();
            let ns = call
                .params
                .get("namespace")
                .and_then(Value::as_str)
                .unwrap_or("extension")
                .to_string();
            let data = call.params.get("data").cloned().unwrap_or(Value::Null);
            entries.push((ns, data));
            return Ok(json!(format!("entry-{}", entries.len())));
        }
        Ok(json!({ "ok": true }))
    }

    fn supports_service(&self, _service: &str) -> bool {
        true
    }

    fn service_names(&self) -> Vec<String> {
        vec!["session_log".to_string()]
    }
}

fn all_caps() -> BTreeSet<String> {
    [
        TOOL_REGISTER,
        COMMAND_REGISTER,
        PROVIDER_REGISTER,
        HOOK_REGISTER,
        EVENT_SUBSCRIBE,
        MIDDLEWARE_REGISTER,
        SKILL_REGISTER,
        TEMPLATE_REGISTER,
        SUBAGENT_REGISTER,
        SESSION_WRITE,
    ]
    .into_iter()
    .map(str::to_string)
    .collect()
}

fn tool_ctx(tool_name: &str) -> ToolContext {
    ToolContext {
        call_id: "call-1".to_string(),
        tool_name: tool_name.to_string(),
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
}

loom.register_tool{
  name = "late_probe",
  execute = function(args)
    local ok, err = pcall(calls[args.op])
    if ok then return "unexpected success: " .. tostring(args.op) end
    return tostring(err)
  end,
}
"#;

#[tokio::test]
async fn post_load_registrations_and_shutdown_generation_are_rejected() {
    let dir = tempfile::tempdir().unwrap();
    write_script(dir.path(), "ext.lua", V1);
    let caps = all_caps();
    let cap_list: Vec<String> = caps.iter().cloned().collect();
    let discovered = discover_lua_specs(
        &WorkspaceLayout::new(dir.path(), ".loom"),
        true,
        None,
        &[],
        &cap_list,
        &BTreeMap::new(),
    );
    assert!(
        discovered.load_errors.is_empty(),
        "{:?}",
        discovered.load_errors
    );

    let router = Arc::new(RecordingRouter::default());
    let adapter = LuaRuntimeAdapter::new();
    let gen1 = adapter
        .load_generation(loom_ext::abi::LoadGenerationRequest::new(
            1,
            discovered.specs.to_vec(),
            caps.clone(),
            router.clone(),
        ))
        .await
        .unwrap();
    assert!(gen1.load_errors().is_empty(), "{:?}", gen1.load_errors());
    let old_tool = gen1
        .contributions()
        .tools()
        .find(|t| t.tool.name() == "late_probe")
        .expect("late_probe tool")
        .tool
        .clone();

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
    ] {
        let result = old_tool
            .execute(json!({ "op": op }), tool_ctx("late_probe"))
            .await;
        assert!(!result.is_error, "{op}: {}", text_of(&result));
        let text = text_of(&result);
        assert!(
            text.contains("while extension scripts are loading"),
            "{op}: expected load-time error, got {text}"
        );
    }

    gen1.shutdown(Duration::from_millis(200)).await.unwrap();
    let after_shutdown = old_tool
        .execute(json!({ "op": "register_tool" }), tool_ctx("late_probe"))
        .await;
    assert!(after_shutdown.is_error, "expected error after shutdown");
    let text = text_of(&after_shutdown);
    assert!(
        text.contains("stale extension generation"),
        "expected stale generation error after shutdown, got {text}"
    );
    assert!(router.entries.lock().unwrap().is_empty());
}
