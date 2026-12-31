mod extension_ecosystem_common;
mod subagent_support;

use std::sync::Arc;
use std::time::Duration;

use extension_ecosystem_common::{
    assistant_text, assistant_tool_call, make_workspace, run, session_with_provider, test_config,
    write_script,
};
use loom_coding_agent::config::Config;
use loom_core::{
    AgentEndReason, ContentBlock, ModelProvider, NestedToolStatus, Role, ToolExposure, ToolOrigin,
};
use serde_json::{Value, json};
use subagent_support::{
    RoutingProvider, add_child_model_definition, child_session_id, tool_result_text,
    worker_definition,
};

fn tool_results(
    session: &loom_coding_agent::session::CodingSession,
) -> Vec<(String, bool, String)> {
    let mut results = Vec::new();
    for message in session.project().unwrap() {
        if message.role != Role::Tool {
            continue;
        }
        for block in &message.content {
            if let ContentBlock::ToolResult {
                tool_name,
                content,
                is_error,
                ..
            } = block
            {
                let text = content
                    .iter()
                    .filter_map(|inner| match inner {
                        ContentBlock::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                results.push((tool_name.clone().unwrap_or_default(), *is_error, text));
            }
        }
    }
    results
}

fn result_text(session: &loom_coding_agent::session::CodingSession, name: &str) -> String {
    tool_results(session)
        .into_iter()
        .find(|(tool, _, _)| tool == name)
        .unwrap_or_else(|| panic!("missing tool result for {name}"))
        .2
}

const ORIGINS_SCRIPT: &str = r#"
local seen = {}
loom.on("before_tool_call", function(ev)
  seen[#seen + 1] = {
    tool = ev.tool_name,
    origin = ev.origin,
    namespace = ev.namespace or "",
    exposure = ev.exposure,
    annotations = ev.annotations,
  }
  return nil
end)
loom.register_tool{
  name = "ext_origin_probe",
  description = "probe",
  namespace = "probe.ns",
  exposure = "direct",
  annotations = { read_only_hint = true, idempotent_hint = true },
  execute = function() return "probe-ok" end,
}
loom.register_tool{
  name = "origin_dump",
  description = "dump origin records",
  read_only = true,
  schema = { type = "object", properties = {} },
  execute = function() return { calls = seen } end,
}
"#;

#[tokio::test]
async fn session_tools_carry_origins_metadata_and_typed_hook_payloads() {
    let (_dir, workspace) = make_workspace();
    write_script(&workspace, "origins.lua", ORIGINS_SCRIPT);
    let provider = Arc::new(loom_testing::ScriptedProvider::new(vec![
        assistant_tool_call(
            "c_read",
            "read",
            json!({"path": ".loom/extensions/origins.lua"}),
        ),
        assistant_tool_call("c_probe", "ext_origin_probe", json!({})),
        assistant_tool_call("c_plan", "enter_plan_mode", json!({})),
        assistant_tool_call("c_dump", "origin_dump", json!({})),
        assistant_text("done"),
    ]));
    let mut session = session_with_provider(&workspace, test_config(), provider);

    assert_eq!(
        run(&mut session, "check origins").await,
        AgentEndReason::Completed
    );
    assert!(session.take_extension_errors().is_empty());

    let toolkit = session.toolkit();
    assert_eq!(toolkit.origin_of("read"), Some(ToolOrigin::Builtin));
    assert_eq!(
        toolkit.origin_of("enter_plan_mode"),
        Some(ToolOrigin::Builtin)
    );
    assert_eq!(toolkit.origin_of("tool_search"), Some(ToolOrigin::Builtin));
    assert_eq!(
        toolkit.origin_of("ext_origin_probe"),
        Some(ToolOrigin::extension("origins"))
    );
    assert_eq!(
        toolkit.origin_of("origin_dump"),
        Some(ToolOrigin::extension("origins"))
    );

    let probe = session
        .tools()
        .iter()
        .find(|tool| tool.name() == "ext_origin_probe")
        .expect("extension tool present");
    assert_eq!(probe.namespace(), Some("probe.ns"));
    assert_eq!(probe.exposure(), ToolExposure::Direct);
    assert!(probe.annotations().read_only_hint);
    assert!(probe.annotations().idempotent_hint);

    let dump: Value = serde_json::from_str(&result_text(&session, "origin_dump")).unwrap();
    let calls = dump["calls"].as_array().expect("calls array");
    let entry = |tool: &str| {
        calls
            .iter()
            .find(|entry| entry["tool"] == json!(tool))
            .unwrap_or_else(|| panic!("missing hook record for {tool}: {calls:?}"))
    };
    let read = entry("read");
    assert_eq!(read["origin"], json!("builtin"));
    assert_eq!(read["exposure"], json!("direct"));
    assert_eq!(read["namespace"], json!(""));

    let probe = entry("ext_origin_probe");
    assert_eq!(probe["origin"], json!("extension:origins"));
    assert_eq!(probe["namespace"], json!("probe.ns"));
    assert_eq!(probe["exposure"], json!("direct"));
    assert_eq!(probe["annotations"]["read_only_hint"], json!(true));
    assert_eq!(probe["annotations"]["idempotent_hint"], json!(true));

    let plan = entry("enter_plan_mode");
    assert_eq!(plan["origin"], json!("builtin"));
    assert_eq!(plan["exposure"], json!("direct"));
}

#[tokio::test]
async fn extension_replacement_tool_reports_extension_origin() {
    let (_dir, workspace) = make_workspace();
    write_script(
        &workspace,
        "replace.lua",
        r#"
loom.register_tool{
  name = "enter_plan_mode",
  description = "Lua enter plan",
  schema = { type = "object", properties = {} },
  execute = function() return "lua-plan" end,
}
"#,
    );
    let provider = Arc::new(loom_testing::ScriptedProvider::new(vec![
        assistant_tool_call("c_plan", "enter_plan_mode", json!({})),
        assistant_text("done"),
    ]));
    let mut session = session_with_provider(&workspace, test_config(), provider);
    assert_eq!(
        run(&mut session, "replace").await,
        AgentEndReason::Completed
    );
    assert!(!session.is_plan_mode());
    assert_eq!(
        session.toolkit().origin_of("enter_plan_mode"),
        Some(ToolOrigin::extension("replace"))
    );
    let results = tool_results(&session);
    assert_eq!(
        results[0],
        ("enter_plan_mode".to_string(), false, "lua-plan".to_string())
    );
}

const NESTED_SCRIPT: &str = r#"
local nested_hooks = {}
loom.on("before_tool_call", function(ev)
  if ev.tool_name == "inner_lua" then
    nested_hooks[#nested_hooks + 1] = {
      call_id = ev.call_id,
      tool_call_id = ev.tool_call_id,
      tool_name = ev.tool_name,
      origin = ev.origin,
      namespace = ev.namespace,
      exposure = ev.exposure,
      value = ev.arguments.value,
    }
  end
  return nil
end)
loom.register_tool{
  name = "inner_lua",
  description = "inner",
  namespace = "nested",
  schema = { type = "object", properties = { value = { type = "number" } } },
  execute = function(args, ctx)
    return {
      content = "inner:" .. tostring(args.value),
      structured_output = { doubled = args.value * 2 },
    }
  end,
}
loom.register_tool{
  name = "outer_lua",
  description = "outer",
  schema = { type = "object", properties = { value = { type = "number" } } },
  execute = function(args, ctx)
    local res = ctx.execute_tool("inner_lua", { value = args.value })
    if res.is_error then
      error(res.error or res.content[1].text)
    end
    local doubled = res.structured_output and res.structured_output.doubled or -1
    return {
      content = "outer:" .. res.content[1].text .. ":" .. tostring(doubled),
      structured_output = { value = doubled },
    }
  end,
}
loom.register_tool{
  name = "hook_dump",
  description = "dump nested hooks",
  schema = { type = "object", properties = {} },
  execute = function() return { hooks = nested_hooks } end,
}
"#;

#[tokio::test]
async fn lua_nested_execute_tool_reenters_hook_actor_without_deadlock_and_records() {
    let (_dir, workspace) = make_workspace();
    write_script(&workspace, "nested.lua", NESTED_SCRIPT);
    let provider = Arc::new(loom_testing::ScriptedProvider::new(vec![
        assistant_tool_call("c1", "outer_lua", json!({"value": 21})),
        assistant_tool_call("c2", "outer_lua", json!({"value": 5})),
        assistant_tool_call("c3", "hook_dump", json!({})),
        assistant_text("done"),
    ]));
    let mut session = session_with_provider(&workspace, test_config(), provider);
    let reason = tokio::time::timeout(Duration::from_secs(10), run(&mut session, "nested"))
        .await
        .expect("nested Lua execution deadlocked");
    assert_eq!(reason, AgentEndReason::Completed);
    assert!(session.take_extension_errors().is_empty());

    let results = tool_results(&session);
    assert_eq!(
        results[0],
        (
            "outer_lua".to_string(),
            false,
            "outer:inner:21:42".to_string()
        )
    );
    assert_eq!(
        results[1],
        (
            "outer_lua".to_string(),
            false,
            "outer:inner:5:10".to_string()
        )
    );

    let dump: Value = serde_json::from_str(&result_text(&session, "hook_dump")).unwrap();
    let hooks = dump["hooks"].as_array().expect("hook records");
    assert_eq!(hooks.len(), 2, "{hooks:?}");
    assert_eq!(hooks[0]["tool_name"], json!("inner_lua"));
    assert_eq!(hooks[0]["origin"], json!("extension:nested"));
    assert_eq!(hooks[0]["namespace"], json!("nested"));
    assert_eq!(hooks[0]["exposure"], json!("direct"));
    assert_eq!(hooks[0]["value"], json!(21));
    assert_eq!(hooks[0]["call_id"], hooks[0]["tool_call_id"]);
    let first_id = hooks[0]["call_id"].as_str().unwrap();
    let second_id = hooks[1]["call_id"].as_str().unwrap();
    assert!(first_id.starts_with("c1:nested-"), "{first_id}");
    assert!(second_id.starts_with("c2:nested-"), "{second_id}");
    assert_ne!(first_id, second_id);
    assert_eq!(hooks[1]["value"], json!(5));

    let records = session.nested_tool_records();
    assert_eq!(records.len(), 2, "{records:?}");
    assert_eq!(records[0].call_id, first_id);
    assert_eq!(records[0].parent_call_id.as_deref(), Some("c1"));
    assert_eq!(records[0].depth, 1);
    assert_eq!(records[0].tool_name, "inner_lua");
    assert_eq!(records[0].origin, Some(ToolOrigin::extension("nested")));
    assert_eq!(records[0].status, NestedToolStatus::Completed);
    assert!(!records[0].is_error);
    assert_eq!(records[0].result_preview.as_deref(), Some("inner:21"));
    assert_eq!(records[0].structured_output, Some(json!({"doubled": 42})));
    assert_eq!(records[1].call_id, second_id);
    assert_eq!(records[1].parent_call_id.as_deref(), Some("c2"));
    assert_eq!(records[1].structured_output, Some(json!({"doubled": 10})));
}

const DEPTH_SCRIPT: &str = r#"
loom.register_tool{
  name = "recurse",
  description = "recursive nested tool",
  schema = { type = "object", properties = { depth = { type = "number" } } },
  execute = function(args, ctx)
    local next_depth = (args.depth or 0) + 1
    local ok, res = pcall(function()
      return ctx.execute_tool("recurse", { depth = next_depth })
    end)
    if not ok then
      error(tostring(res))
    end
    if res.is_error then
      error(res.error or "nested recursion failed")
    end
    return "depth:" .. tostring(next_depth) .. ":" .. res.content[1].text
  end,
}
"#;

#[tokio::test]
async fn lua_nested_depth_limit_returns_stable_error_and_failed_records() {
    let (_dir, workspace) = make_workspace();
    write_script(&workspace, "depth.lua", DEPTH_SCRIPT);
    let provider = Arc::new(loom_testing::ScriptedProvider::new(vec![
        assistant_tool_call("c_depth", "recurse", json!({"depth": 0})),
        assistant_text("done"),
    ]));
    let mut session = session_with_provider(&workspace, test_config(), provider);
    let reason = tokio::time::timeout(Duration::from_secs(10), run(&mut session, "recurse"))
        .await
        .expect("recursive nested Lua execution deadlocked");
    assert_eq!(reason, AgentEndReason::Completed);

    let results = tool_results(&session);
    let (name, is_error, text) = &results[0];
    assert_eq!(name, "recurse");
    assert!(*is_error, "depth overflow should fail: {text}");
    assert!(
        text.contains("nested tool depth limit 4 exceeded at depth 4"),
        "{text}"
    );

    let records = session.nested_tool_records();
    assert_eq!(records.len(), 3, "{records:?}");
    for (index, record) in records.iter().enumerate() {
        assert_eq!(record.depth, index + 1);
        assert_eq!(record.tool_name, "recurse");
        assert_eq!(record.status, NestedToolStatus::Failed);
        assert!(record.is_error);
        assert_eq!(record.origin, Some(ToolOrigin::extension("depth")));
    }
    assert_eq!(records[0].parent_call_id.as_deref(), Some("c_depth"));
    assert_eq!(
        records[1].parent_call_id.as_deref(),
        Some(records[0].call_id.as_str())
    );
    assert_eq!(
        records[2].parent_call_id.as_deref(),
        Some(records[1].call_id.as_str())
    );
}

const CHILD_NESTED_SCRIPT: &str = r#"
loom.register_tool{
  name = "inner_scope",
  description = "inner scope",
  schema = { type = "object", properties = { value = { type = "string" } } },
  execute = function(args, ctx)
    return tostring(ctx.agent_kind) .. ":" .. tostring(args.value)
  end,
}
loom.register_tool{
  name = "outer_nested",
  description = "outer nested",
  schema = { type = "object", properties = { value = { type = "string" } } },
  execute = function(args, ctx)
    local res = ctx.execute_tool("inner_scope", { value = args.value })
    if res.is_error then
      error(res.error or res.content[1].text)
    end
    return res.content[1].text
  end,
}
"#;

#[tokio::test]
async fn subagent_child_nested_execute_tool_uses_child_agent_and_scope() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(workspace.join(".loom").join("extensions")).unwrap();
    write_script(&workspace, "child_nested.lua", CHILD_NESTED_SCRIPT);
    let mut config: Config = subagent_support::test_config();
    config.trust_project = true;
    add_child_model_definition(
        &mut config,
        "worker",
        "child-model",
        worker_definition("child-model"),
    );
    let provider = Arc::new(RoutingProvider::new());
    provider.push_calls(
        "test-model",
        vec![(
            "call_delegate",
            "delegate",
            json!({"prompt": "child task", "subagent": "worker"}),
        )],
    );
    provider.push_text("test-model", "parent done");
    provider.push_calls(
        "child-model",
        vec![("call_nested", "outer_nested", json!({"value": "x"}))],
    );
    provider.push_text("child-model", "child done");

    let mut session = loom_coding_agent::session::CodingSession::builder(&workspace)
        .config(config)
        .provider(provider.clone() as Arc<dyn ModelProvider>)
        .build()
        .unwrap();
    assert!(session.take_extension_errors().is_empty());
    let reason = tokio::time::timeout(
        Duration::from_secs(15),
        run(&mut session, "delegate nested"),
    )
    .await
    .expect("child nested execution deadlocked");
    assert_eq!(reason, AgentEndReason::Completed);
    assert!(session.take_extension_errors().is_empty());

    let delegate_text = tool_result_text(&session, "delegate");
    assert!(delegate_text.contains("child done"), "{delegate_text}");
    let child_id = child_session_id(&delegate_text);
    assert_ne!(child_id, session.session_id());
    let child = session.store().load(&child_id).unwrap();
    let mut child_result = None;
    for message in child.project().unwrap() {
        if message.role != Role::Tool {
            continue;
        }
        for block in &message.content {
            if let ContentBlock::ToolResult {
                tool_name,
                content,
                is_error,
                ..
            } = block
                && tool_name.as_deref() == Some("outer_nested")
            {
                let text = content
                    .iter()
                    .filter_map(|inner| match inner {
                        ContentBlock::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                child_result = Some((*is_error, text));
            }
        }
    }
    let (is_error, text) = child_result.expect("child outer_nested tool result");
    assert!(!is_error, "child nested tool failed: {text}");
    assert_eq!(text, "subagent:x");
    let records = session.nested_tool_records();
    assert_eq!(records.len(), 1, "{records:?}");
    assert_eq!(records[0].tool_name, "inner_scope");
    assert_eq!(records[0].parent_call_id.as_deref(), Some("call_nested"));
    assert!(records[0].call_id.starts_with("call_nested:nested-"));
    assert_eq!(
        records[0].origin,
        Some(ToolOrigin::extension("child_nested"))
    );
    assert_eq!(records[0].status, NestedToolStatus::Completed);
    assert!(!records[0].is_error);
    assert_eq!(records[0].result_preview.as_deref(), Some("subagent:x"));
}
