use loom_layout::WorkspaceLayout;
use std::path::Path;

use loom_core::{
    AgentInput, CancellationToken, ContentBlock, Hook, Message, Tool, ToolCallContext, ToolContext,
    ToolResult,
};
use loom_script::{ExtensionHost, ExtensionOptions, ExtensionSet};
use serde_json::{Value, json};
use tempfile::TempDir;

fn ext_dir(workspace: &Path) -> std::path::PathBuf {
    workspace.join(".loom").join("extensions")
}

fn write_script(workspace: &Path, name: &str, source: &str) {
    let dir = ext_dir(workspace);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(name), source).unwrap();
}

fn host_with_script(source: &str) -> (TempDir, ExtensionHost) {
    let dir = tempfile::tempdir().unwrap();
    write_script(dir.path(), "ext.lua", source);
    let host = ExtensionHost::load_with_layout(
        WorkspaceLayout::new(dir.path(), ".loom"),
        ExtensionOptions::default().with_workspace_trusted(true),
    );
    (dir, host)
}

fn text_of(result: &ToolResult) -> String {
    match result.content.first() {
        Some(ContentBlock::Text { text }) => text.clone(),
        other => panic!("expected a text content block, got {other:?}"),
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

async fn run_tool(tool: &std::sync::Arc<dyn Tool>, args: Value) -> ToolResult {
    tool.execute(args, tool_ctx(tool.name())).await
}

fn hook_of(set: &ExtensionSet) -> std::sync::Arc<dyn Hook> {
    let hooks = set.hooks();
    assert_eq!(hooks.len(), 1);
    hooks[0].clone()
}

fn call_ctx(tool_name: &str, arguments: Value) -> ToolCallContext {
    ToolCallContext {
        call_id: "call-1".to_string(),
        tool_name: tool_name.to_string(),
        arguments,
        cancel: CancellationToken::new(),
    }
}

#[tokio::test]
async fn runtime_errors_are_contained() {
    let (_dir, host) = host_with_script(
        r#"
loom.register_tool{
  name = "boom",
  description = "Fails at runtime",
  execute = function(args, ctx) error("kaboom") end,
}
loom.register_tool{
  name = "ok",
  description = "Still works",
  execute = function(args, ctx) return "alive" end,
}
loom.on("before_tool_call", function(ev)
  if ev.tool_name == "malformed" then return 42 end
  error("hook exploded")
end)
loom.on("transform_input", function(ev) return 99 end)
loom.on("after_tool_call", function(ev) return "garbage" end)
loom.on("after_model_call", function(ev) return { role = "bogus", content = {} } end)
"#,
    );
    let set = host.current();
    let tools = set.tools();
    let boom = tools.iter().find(|t| t.name() == "boom").unwrap().clone();
    let ok = tools.iter().find(|t| t.name() == "ok").unwrap().clone();
    let result = run_tool(&boom, json!({})).await;
    assert!(result.is_error);
    assert!(text_of(&result).contains("kaboom"));
    let errors = set.take_runtime_errors();
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].source, "tool:boom");
    assert!(set.take_runtime_errors().is_empty());
    let result = run_tool(&ok, json!({})).await;
    assert_eq!(text_of(&result), "alive");

    let hook = hook_of(&set);
    let mut call = call_ctx("ok", json!({}));
    let error = hook.before_tool_call(&mut call).await.unwrap_err();
    assert!(error.message.contains("hook exploded"), "{error:?}");
    let errors = set.take_runtime_errors();
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].source, "hook:before_tool_call");
    let mut call = call_ctx("malformed", json!({}));
    let error = hook.before_tool_call(&mut call).await.unwrap_err();
    assert!(
        error.message.contains("expected table, nil, or false"),
        "{error:?}"
    );
    let errors = set.take_runtime_errors();
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].source, "hook:before_tool_call");

    let mut input = AgentInput::text("same");
    let error = hook.transform_input(&mut input).await.unwrap_err();
    assert!(
        error.message.contains("expected string or nil"),
        "{error:?}"
    );
    assert_eq!(input, AgentInput::text("same"));
    let errors = set.take_runtime_errors();
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].source, "hook:transform_input");

    let call = call_ctx("ok", json!({}));
    let mut result = ToolResult::text("unchanged");
    let error = hook.after_tool_call(&call, &mut result).await.unwrap_err();
    assert!(
        error.message.contains("expected table, nil, or false"),
        "{error:?}"
    );
    assert_eq!(text_of(&result), "unchanged");
    let errors = set.take_runtime_errors();
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].source, "hook:after_tool_call");

    let mut message = Message::assistant_text("unchanged");
    let error = hook
        .after_provider_response(&mut message)
        .await
        .unwrap_err();
    assert!(error.message.contains("invalid message"), "{error:?}");
    assert_eq!(message, Message::assistant_text("unchanged"));
    let errors = set.take_runtime_errors();
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].source, "hook:after_model_call");

    // The host remains usable after contained errors.
    assert_eq!(text_of(&run_tool(&ok, json!({})).await), "alive");
}
