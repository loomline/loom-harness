use loom_layout::WorkspaceLayout;
use std::path::Path;
use std::time::Duration;

use loom_core::{
    CancellationToken, ContentBlock, ErrorKind, ExecutionMode, HookDecision, HookRegistry,
    ToolAnnotations, ToolCallContext, ToolCallPayload, ToolContext, ToolExposure, ToolOrigin,
    ToolResult, ToolResultAction, ToolSpec,
};
use loom_script::{ExtensionHost, ExtensionOptions, ExtensionSet};
use serde_json::{Value, json};

fn write_script(workspace: &Path, name: &str, source: &str) {
    let dir = workspace.join(".loom").join("extensions");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(name), source).unwrap();
}

fn host_with_script(source: &str) -> (tempfile::TempDir, ExtensionHost) {
    let dir = tempfile::tempdir().unwrap();
    write_script(dir.path(), "ext.lua", source);
    let host = ExtensionHost::load_with_layout(
        WorkspaceLayout::new(dir.path(), ".loom"),
        ExtensionOptions::default().with_workspace_trusted(true),
    );
    (dir, host)
}

fn hook_registry(set: &ExtensionSet) -> HookRegistry {
    let mut registry = HookRegistry::new();
    for hook in set.hooks() {
        registry.add(hook);
    }
    registry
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

fn payload(args: Value) -> ToolCallPayload {
    let call = ToolCallContext {
        call_id: "call-9".to_string(),
        tool_name: "demo_tool".to_string(),
        arguments: args,
        cancel: CancellationToken::new(),
    };
    let spec = ToolSpec {
        name: "demo_tool".to_string(),
        description: "Demo tool".to_string(),
        parameters: json!({"type": "object", "properties": {"x": {"type": "integer"}}}),
        timeout: Some(Duration::from_millis(1500)),
        execution_mode: ExecutionMode::Sequential,
        exposure: ToolExposure::Deferred,
        namespace: Some("demo".to_string()),
        default_active: false,
        annotations: ToolAnnotations {
            read_only_hint: true,
            destructive_hint: false,
            idempotent_hint: true,
            open_world_hint: true,
            file_edit_hint: true,
            shell_command_arg: Some("cmd".to_string()),
            path_arg: None,
        },
    };
    ToolCallPayload::from_context(&call, spec, Some(ToolOrigin::Builtin))
}

async fn dump_value(set: &ExtensionSet, tool_name: &str, args: Value) -> Value {
    let tool = set
        .tools()
        .into_iter()
        .find(|tool| tool.name() == tool_name)
        .unwrap_or_else(|| panic!("missing tool {tool_name}"));
    let result = tool.execute(args, tool_ctx(tool_name)).await;
    assert!(!result.is_error, "{}", text_of(&result));
    serde_json::from_str(&text_of(&result)).unwrap()
}

const BEFORE_SCRIPT: &str = r#"
recorded = nil
loom.on("before_tool_call", function(ev)
  recorded = {
    type = ev.type,
    call_id = ev.call_id,
    tool_call_id = ev.tool_call_id,
    tool_name = ev.tool_name,
    arguments = ev.arguments,
    origin = ev.origin,
    namespace = ev.namespace,
    exposure = ev.exposure,
    annotations = ev.annotations,
    spec = ev.spec,
  }
  local mode = ev.arguments.mode
  if mode == "rewrite" then
    return { arguments = { rewritten = true } }
  elseif mode == "rename" then
    return { tool_name = "renamed", arguments = { renamed = true } }
  elseif mode == "whole" then
    return { whole = true }
  elseif mode == "deny" then
    return { deny = "no" }
  elseif mode == "decision_deny" then
    return { decision = "deny", reason = "blocked" }
  end
  return nil
end)
loom.register_tool{
  name = "dump_before",
  execute = function() return recorded end,
}
"#;

#[tokio::test]
async fn typed_before_hook_receives_metadata_and_applies_rewrites() {
    let (_dir, host) = host_with_script(BEFORE_SCRIPT);
    let set = host.current();
    assert!(set.load_errors().is_empty(), "{:?}", set.load_errors());
    let registry = hook_registry(&set);

    let mut call = payload(json!({"mode": "rewrite", "x": 1}));
    let decision = registry.before_tool_call_typed(&mut call).await.unwrap();
    assert!(matches!(decision, HookDecision::Continue));
    assert_eq!(call.arguments, json!({"rewritten": true}));
    assert_eq!(call.tool_name, "demo_tool");

    let recorded = dump_value(&set, "dump_before", json!({})).await;
    assert_eq!(recorded["type"], json!("before_tool_call"));
    assert_eq!(recorded["call_id"], json!("call-9"));
    assert_eq!(recorded["tool_call_id"], json!("call-9"));
    assert_eq!(recorded["tool_name"], json!("demo_tool"));
    assert_eq!(recorded["arguments"], json!({"mode": "rewrite", "x": 1}));
    assert_eq!(recorded["origin"], json!("builtin"));
    assert_eq!(recorded["namespace"], json!("demo"));
    assert_eq!(recorded["exposure"], json!("deferred"));
    assert_eq!(
        recorded["annotations"],
        json!({
            "read_only_hint": true,
            "destructive_hint": false,
            "idempotent_hint": true,
            "open_world_hint": true,
            "file_edit_hint": true,
            "shell_command_arg": "cmd",
            "path_arg": null,
        })
    );
    assert_eq!(recorded["spec"]["name"], json!("demo_tool"));
    assert_eq!(recorded["spec"]["description"], json!("Demo tool"));
    assert_eq!(recorded["spec"]["namespace"], json!("demo"));
    assert_eq!(recorded["spec"]["exposure"], json!("deferred"));
    assert_eq!(recorded["spec"]["execution_mode"], json!("sequential"));
    assert_eq!(recorded["spec"]["default_active"], json!(false));
    assert_eq!(recorded["spec"]["timeout_ms"], json!(1500));
    assert_eq!(recorded["spec"]["parameters"]["type"], json!("object"));
    assert_eq!(
        recorded["spec"]["annotations"]["read_only_hint"],
        json!(true)
    );
    assert_eq!(
        recorded["spec"]["annotations"]["open_world_hint"],
        json!(true)
    );
    assert_eq!(
        recorded["spec"]["annotations"]["file_edit_hint"],
        json!(true)
    );
    assert_eq!(
        recorded["spec"]["annotations"]["shell_command_arg"],
        json!("cmd")
    );

    let mut renamed = payload(json!({"mode": "rename"}));
    let decision = registry.before_tool_call_typed(&mut renamed).await.unwrap();
    assert!(matches!(decision, HookDecision::Continue));
    assert_eq!(renamed.tool_name, "renamed");
    assert_eq!(renamed.arguments, json!({"renamed": true}));

    let mut whole = payload(json!({"mode": "whole"}));
    let decision = registry.before_tool_call_typed(&mut whole).await.unwrap();
    assert!(matches!(decision, HookDecision::Continue));
    assert_eq!(whole.arguments, json!({"whole": true}));

    let mut deny = payload(json!({"mode": "deny"}));
    let decision = registry.before_tool_call_typed(&mut deny).await.unwrap();
    assert_eq!(decision, HookDecision::Deny("no".to_string()));

    let mut decision_deny = payload(json!({"mode": "decision_deny"}));
    let decision = registry
        .before_tool_call_typed(&mut decision_deny)
        .await
        .unwrap();
    assert_eq!(decision, HookDecision::Deny("blocked".to_string()));
}

const AFTER_SCRIPT: &str = r#"
recorded_after = nil
loom.on("after_tool_call", function(ev)
  recorded_after = {
    type = ev.type,
    call_id = ev.call_id,
    tool_call_id = ev.tool_call_id,
    tool_name = ev.tool_name,
    arguments = ev.arguments,
    origin = ev.origin,
    namespace = ev.namespace,
    exposure = ev.exposure,
    annotations = ev.annotations,
    spec_name = ev.spec.name,
    spec_namespace = ev.spec.namespace,
    spec_exposure = ev.spec.exposure,
    spec_read_only = ev.spec.annotations.read_only_hint,
    result = ev.result,
  }
  local case = ev.arguments.case
  if case == "replace" then
    return { replace = { content = "changed", structured_output = { ok = true }, is_error = false } }
  elseif case == "structured" then
    return { structured_output = { count = 2 } }
  elseif case == "error" then
    return { replace = { error = "nope", structured_output = { code = 3 } } }
  elseif case == "block" then
    return { block = "policy" }
  elseif case == "is_error" then
    return { content = "bad", is_error = true }
  elseif case == "bad_block" then
    return { block = 1 }
  elseif case == "bad_replace_field" then
    return { replace = { mystery = 1 } }
  elseif case == "bad_replace_type" then
    return { replace = "nope" }
  elseif case == "bad_result" then
    return { content = { foo = "bar" }, is_error = false }
  elseif case == "bad_decision" then
    return { decision = "deny", reason = "no" }
  end
  return nil
end)
loom.register_tool{
  name = "dump_after",
  execute = function() return recorded_after end,
}
"#;

#[tokio::test]
async fn typed_after_hook_receives_metadata_and_replaces_results() {
    let (_dir, host) = host_with_script(AFTER_SCRIPT);
    let set = host.current();
    assert!(set.load_errors().is_empty(), "{:?}", set.load_errors());
    let registry = hook_registry(&set);

    let mut result = ToolResult::text("original");
    result.structured_output = Some(json!({"old": 1}));
    let call = payload(json!({"case": "replace"}));
    registry
        .after_tool_call_typed(&call, &mut result)
        .await
        .unwrap();
    assert_eq!(text_of(&result), "changed");
    assert!(!result.is_error);
    assert!(result.error.is_none());
    assert_eq!(result.structured_output, Some(json!({"ok": true})));

    let recorded = dump_value(&set, "dump_after", json!({})).await;
    assert_eq!(recorded["type"], json!("after_tool_call"));
    assert_eq!(recorded["call_id"], json!("call-9"));
    assert_eq!(recorded["tool_call_id"], json!("call-9"));
    assert_eq!(recorded["tool_name"], json!("demo_tool"));
    assert_eq!(recorded["origin"], json!("builtin"));
    assert_eq!(recorded["namespace"], json!("demo"));
    assert_eq!(recorded["exposure"], json!("deferred"));
    assert_eq!(
        recorded["annotations"],
        json!({
            "read_only_hint": true,
            "destructive_hint": false,
            "idempotent_hint": true,
            "open_world_hint": true,
            "file_edit_hint": true,
            "shell_command_arg": "cmd",
            "path_arg": null,
        })
    );
    assert_eq!(recorded["spec_name"], json!("demo_tool"));
    assert_eq!(recorded["spec_namespace"], json!("demo"));
    assert_eq!(recorded["spec_exposure"], json!("deferred"));
    assert_eq!(recorded["spec_read_only"], json!(true));
    assert_eq!(recorded["arguments"], json!({"case": "replace"}));
    assert_eq!(recorded["result"]["content"][0]["text"], json!("original"));
    assert_eq!(recorded["result"]["structured_output"]["old"], json!(1));

    let mut result = ToolResult::text("keep");
    result.structured_output = Some(json!({"old": 1}));
    let call = payload(json!({"case": "structured"}));
    registry
        .after_tool_call_typed(&call, &mut result)
        .await
        .unwrap();
    assert_eq!(text_of(&result), "keep");
    assert!(!result.is_error);
    assert_eq!(result.structured_output, Some(json!({"count": 2})));

    let mut result = ToolResult::text("original");
    let call = payload(json!({"case": "error"}));
    registry
        .after_tool_call_typed(&call, &mut result)
        .await
        .unwrap();
    assert!(result.is_error);
    assert_eq!(result.error.as_ref().unwrap().message, "nope");
    assert_eq!(result.structured_output, Some(json!({"code": 3})));

    let mut result = ToolResult::text("original");
    let call = payload(json!({"case": "is_error"}));
    registry
        .after_tool_call_typed(&call, &mut result)
        .await
        .unwrap();
    assert_eq!(text_of(&result), "bad");
    assert!(result.is_error);
    let error = result.error.as_ref().unwrap();
    assert_eq!(error.kind, ErrorKind::ToolError);
    assert_eq!(error.message, "bad");

    let mut result = ToolResult::text("original");
    let call = payload(json!({"case": "block"}));
    let hook = set.hooks()[0].clone();
    let action = hook
        .after_tool_call_action(&call, &mut result)
        .await
        .unwrap();
    assert_eq!(action, ToolResultAction::Block("policy".to_string()));
    assert_eq!(text_of(&result), "original");

    let mut result = ToolResult::text("original");
    registry
        .after_tool_call_typed(&call, &mut result)
        .await
        .unwrap();
    assert!(result.is_error);
    let error = result.error.as_ref().unwrap();
    assert_eq!(error.kind, ErrorKind::Permission);
    assert_eq!(error.message, "tool result blocked: policy");
}

#[tokio::test]
async fn malformed_typed_after_results_fail_closed() {
    let (_dir, host) = host_with_script(AFTER_SCRIPT);
    let set = host.current();
    let registry = hook_registry(&set);
    let cases = [
        ("bad_block", "block"),
        ("bad_replace_field", "mystery"),
        ("bad_replace_type", "replace"),
        ("bad_result", "invalid ToolResult"),
        ("bad_decision", "cannot deny"),
    ];
    for (case, needle) in cases {
        let mut result = ToolResult::text("original");
        let call = payload(json!({"case": case}));
        let error = match registry.after_tool_call_typed(&call, &mut result).await {
            Ok(()) => panic!("{case}: expected failure"),
            Err(error) => error,
        };
        assert!(
            error.message.contains(needle),
            "{case}: expected `{needle}` in `{}`",
            error.message
        );
        assert!(
            error.message.contains("after_tool_call"),
            "{case}: unexpected error: {}",
            error.message
        );
    }
}

#[tokio::test]
async fn lua_tool_structured_output_is_preserved_on_results() {
    let (_dir, host) = host_with_script(
        r#"
loom.register_tool{
  name = "structured_ok",
  execute = function() return { content = "ok", structured_output = { answer = 42 } } end,
}
loom.register_tool{
  name = "structured_error",
  execute = function() return { error = "boom", structured_output = { why = "bad" } } end,
}
loom.register_tool{
  name = "structured_fallback",
  execute = function() return { structured_output = { x = 1 } } end,
}
loom.register_tool{
  name = "structured_scalar",
  execute = function() return "plain" end,
}
"#,
    );
    let set = host.current();
    assert!(set.load_errors().is_empty(), "{:?}", set.load_errors());
    let tools = set.tools();
    async fn call(tools: &[std::sync::Arc<dyn loom_core::Tool>], name: &str) -> ToolResult {
        let tool = tools
            .iter()
            .find(|tool| tool.name() == name)
            .unwrap_or_else(|| panic!("missing tool {name}"));
        tool.execute(json!({}), tool_ctx(name)).await
    }

    let ok = call(&tools, "structured_ok").await;
    assert_eq!(text_of(&ok), "ok");
    assert!(!ok.is_error);
    assert_eq!(ok.structured_output, Some(json!({"answer": 42})));

    let error = call(&tools, "structured_error").await;
    assert!(error.is_error);
    assert_eq!(error.error.as_ref().unwrap().message, "boom");
    assert_eq!(error.structured_output, Some(json!({"why": "bad"})));

    let fallback = call(&tools, "structured_fallback").await;
    assert!(!fallback.is_error);
    assert!(text_of(&fallback).contains("structured_output"));
    assert_eq!(fallback.structured_output, Some(json!({"x": 1})));

    let scalar = call(&tools, "structured_scalar").await;
    assert_eq!(text_of(&scalar), "plain");
    assert!(scalar.structured_output.is_none());
}
