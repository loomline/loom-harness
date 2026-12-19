use loom_layout::WorkspaceLayout;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use loom_core::{
    CancellationToken, HookEvent, Tool, ToolCallContext, ToolCallNext, ToolContext, ToolResult,
};
use loom_ext::{
    AgentKind, BackgroundWorkSummary, ExecutionScope, ExtensionEvent, SessionStartReason,
};
use loom_script::{ExtensionHost, ExtensionOptions, ExtensionSet};
use serde_json::json;

fn write_script(workspace: &Path, name: &str, source: &str) {
    let dir = workspace.join(".loom").join("extensions");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(name), source).unwrap();
}

fn text_of(result: &ToolResult) -> String {
    match result.content.first() {
        Some(loom_core::ContentBlock::Text { text }) => text.clone(),
        other => panic!("expected text block, got {other:?}"),
    }
}

fn scope(session: &str, agent: &str) -> ExecutionScope {
    ExecutionScope {
        session_id: session.to_string(),
        agent_id: agent.to_string(),
        parent_session_id: Some("parent-scoped".to_string()),
        agent_kind: AgentKind::Subagent,
        model: Some("model-s".to_string()),
        trigger: Some("user".to_string()),
        background_work: BackgroundWorkSummary {
            active: 4,
            queued: 5,
        },
        host: BTreeMap::from([
            ("permission_mode".to_string(), json!("ask")),
            ("plan_mode".to_string(), json!(true)),
        ]),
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

fn tool_call(name: &str) -> ToolCallContext {
    ToolCallContext {
        call_id: "call-1".to_string(),
        tool_name: name.to_string(),
        arguments: json!({}),
        cancel: CancellationToken::new(),
    }
}

fn tool_next() -> ToolCallNext {
    Box::new(|_call| Box::pin(async { ToolResult::text("ok") }))
}

async fn call_tool(tools: &[Arc<dyn Tool>], name: &str) -> String {
    let tool = tools
        .iter()
        .find(|tool| tool.name() == name)
        .unwrap_or_else(|| panic!("missing tool {name}"));
    let result = tool.execute(json!({}), tool_ctx(name)).await;
    assert!(!result.is_error, "{}", text_of(&result));
    text_of(&result)
}

fn tool_names(tools: &[Arc<dyn Tool>]) -> Vec<String> {
    tools.iter().map(|tool| tool.name().to_string()).collect()
}

const EXT1: &str = r#"
scope_seen = ""
mw_seen = ""
loom.register_tool{
  name = "tool_a",
  execute = function(args, ctx)
    return "a:" .. tostring(ctx.agent_id) .. ":" .. tostring(ctx.scope and ctx.scope.session_id) .. ":" .. tostring(ctx.session_id)
  end,
}
loom.register_tool{
  name = "shared",
  execute = function(args, ctx) return "first:" .. tostring(ctx.agent_id) end,
}
loom.register_tool{
  name = "describe",
  execute = function(args, ctx)
    return table.concat({
      tostring(ctx.session_id),
      tostring(ctx.agent_id),
      tostring(ctx.parent_session_id),
      tostring(ctx.agent_kind),
      tostring(ctx.model),
      tostring(ctx.permission_mode),
      tostring(ctx.plan_mode),
      tostring(ctx.trigger),
      tostring(ctx.background_work.active),
      tostring(ctx.background_work.queued),
      tostring(ctx.scope.session_id),
      tostring(ctx.scope.agent_id),
      tostring(ctx.scope and ctx.scope.host and ctx.scope.host.permission_mode),
      tostring(ctx.scope and ctx.scope.host and ctx.scope.host.plan_mode),
    }, "|")
  end,
}
loom.register_tool{
  name = "seen",
  execute = function() return scope_seen .. "||" .. mw_seen end,
}
loom.on("before_tool_call", function(ev, ctx)
  scope_seen = tostring(ctx.agent_id) .. ":" .. tostring(ctx.session_id) .. ":" .. tostring(ctx.scope and ctx.scope.agent_id)
end)
loom.register_middleware{
  name = "mw1",
  tool_call = function(ev, ctx)
    mw_seen = tostring(ctx.agent_id) .. ":" .. tostring(ctx.session_id)
  end,
}
"#;

const EXT2: &str = r#"
scope_seen2 = ""
mw_seen2 = ""
loom.register_tool{
  name = "shared",
  execute = function(args, ctx) return "second:" .. tostring(ctx.agent_id) end,
}
loom.register_tool{
  name = "seen2",
  execute = function() return scope_seen2 .. "||" .. mw_seen2 end,
}
loom.on("before_tool_call", function(ev, ctx)
  scope_seen2 = tostring(ctx.agent_id) .. ":" .. tostring(ctx.session_id) .. ":" .. tostring(ctx.scope and ctx.scope.agent_id)
end)
loom.register_middleware{
  name = "mw2",
  tool_call = function(ev, ctx)
    mw_seen2 = tostring(ctx.agent_id) .. ":" .. tostring(ctx.session_id)
  end,
}
"#;

#[tokio::test]
async fn scoped_views_rebuild_tools_hooks_and_middlewares_with_scope() {
    let dir = tempfile::tempdir().unwrap();
    write_script(dir.path(), "ext1.lua", EXT1);
    write_script(dir.path(), "ext2.lua", EXT2);
    let host = ExtensionHost::load_with_layout(
        WorkspaceLayout::new(dir.path(), ".loom"),
        ExtensionOptions::default().with_workspace_trusted(true),
    );
    let set = host.current();
    assert!(set.load_errors().is_empty(), "{:?}", set.load_errors());

    let unscoped_tools = set.tools();
    let expected_names = vec![
        "tool_a".to_string(),
        "describe".to_string(),
        "seen".to_string(),
        "shared".to_string(),
        "seen2".to_string(),
    ];
    assert_eq!(tool_names(&unscoped_tools), expected_names);
    assert_eq!(call_tool(&unscoped_tools, "tool_a").await, "a:nil:nil:nil");
    assert_eq!(call_tool(&unscoped_tools, "shared").await, "second:nil");

    let unscoped_hooks = set.hooks();
    assert_eq!(unscoped_hooks.len(), 2, "one LuaHook per extension");
    for hook in &unscoped_hooks {
        let mut call = tool_call("any");
        hook.before_tool_call(&mut call).await.unwrap();
    }
    let unscoped_middlewares = set.middlewares();
    assert_eq!(
        unscoped_middlewares.len(),
        2,
        "one middleware per extension"
    );
    for middleware in &unscoped_middlewares {
        let _ = middleware.tool_call(tool_call("any"), tool_next()).await;
    }
    assert_eq!(
        call_tool(&unscoped_tools, "seen").await,
        "nil:nil:nil||nil:nil"
    );
    assert_eq!(
        call_tool(&unscoped_tools, "seen2").await,
        "nil:nil:nil||nil:nil"
    );

    let scoped = set.scoped(scope("sess-scoped", "scoped-agent"));
    let scoped_tools = scoped.tools();
    assert_eq!(tool_names(&scoped_tools), expected_names);
    assert_eq!(
        call_tool(&scoped_tools, "tool_a").await,
        "a:scoped-agent:sess-scoped:sess-scoped"
    );
    assert_eq!(
        call_tool(&scoped_tools, "shared").await,
        "second:scoped-agent"
    );
    assert_eq!(
        call_tool(&scoped_tools, "describe").await,
        "sess-scoped|scoped-agent|parent-scoped|subagent|model-s|nil|nil|user|4|5|sess-scoped|scoped-agent|ask|true"
    );
    let scoped_hooks = scoped.hooks();
    assert_eq!(scoped_hooks.len(), 2);
    for hook in &scoped_hooks {
        let mut call = tool_call("any");
        hook.before_tool_call(&mut call).await.unwrap();
    }
    let scoped_middlewares = scoped.middlewares();
    assert_eq!(scoped_middlewares.len(), 2);
    for middleware in &scoped_middlewares {
        let _ = middleware.tool_call(tool_call("any"), tool_next()).await;
    }
    assert_eq!(
        call_tool(&scoped_tools, "seen").await,
        "scoped-agent:sess-scoped:scoped-agent||scoped-agent:sess-scoped"
    );
    assert_eq!(
        call_tool(&scoped_tools, "seen2").await,
        "scoped-agent:sess-scoped:scoped-agent||scoped-agent:sess-scoped"
    );

    // Scoped views never mutate the unscoped generation context.
    assert_eq!(call_tool(&unscoped_tools, "tool_a").await, "a:nil:nil:nil");
}

const EVENT_SCRIPT: &str = r#"
event_seen = ""
session_seen = ""
loom.on("agent_start", function(ev, ctx)
  event_seen = table.concat({
    tostring(ev.type),
    tostring(ev.session_id),
    tostring(ev.agent_id),
    tostring(ev.scope and ev.scope.session_id),
    tostring(ev.scope and ev.scope.agent_id),
    tostring(ctx.session_id),
    tostring(ctx.agent_id),
    tostring(ctx.scope and ctx.scope.session_id),
  }, "|")
end)
loom.on("session_start", function(ev, ctx)
  session_seen = table.concat({
    tostring(ev.session_id),
    tostring(ev.agent_id),
    tostring(ev.scope and ev.scope.agent_id),
    tostring(ctx.agent_id),
    tostring(ctx.scope and ctx.scope.agent_id),
  }, "|")
end)
loom.register_tool{ name = "event_seen", execute = function() return event_seen end }
loom.register_tool{ name = "session_seen", execute = function() return session_seen end }
"#;

#[tokio::test]
async fn event_dispatch_scopes_payload_and_context() {
    let dir = tempfile::tempdir().unwrap();
    write_script(dir.path(), "ext.lua", EVENT_SCRIPT);
    let host = ExtensionHost::load_with_layout(
        WorkspaceLayout::new(dir.path(), ".loom"),
        ExtensionOptions::default()
            .with_workspace_trusted(true)
            .with_session_id("sess-a-core")
            .with_scope(scope("sess-a", "agent-a")),
    );
    let set = host.current();
    assert!(set.load_errors().is_empty(), "{:?}", set.load_errors());
    let tools = set.tools();
    assert_eq!(
        call_tool(&tools, "session_seen").await,
        "sess-a-core|agent-a|agent-a|agent-a|agent-a"
    );

    let hooks = set.hooks();
    assert_eq!(hooks.len(), 1, "event dispatch hook expected");
    hooks[0].on_event(&HookEvent::AgentStart).await.unwrap();
    assert_eq!(
        call_tool(&tools, "event_seen").await,
        "agent_start|sess-a|agent-a|sess-a|agent-a|sess-a|agent-a|sess-a"
    );

    let scoped_b = set.scoped(scope("sess-b", "agent-b"));
    let scoped_hooks = scoped_b.hooks();
    assert_eq!(scoped_hooks.len(), 1);
    scoped_hooks[0]
        .on_event(&HookEvent::AgentStart)
        .await
        .unwrap();
    assert_eq!(
        call_tool(&scoped_b.tools(), "event_seen").await,
        "agent_start|sess-b|agent-b|sess-b|agent-b|sess-b|agent-b|sess-b"
    );
}

#[tokio::test]
async fn regular_event_handle_flattens_nested_event_scope() {
    let dir = tempfile::tempdir().unwrap();
    write_script(dir.path(), "ext.lua", EVENT_SCRIPT);
    let host = ExtensionHost::load_with_layout(
        WorkspaceLayout::new(dir.path(), ".loom"),
        ExtensionOptions::default().with_workspace_trusted(true),
    );
    let set = host.current();
    set.snapshot()
        .notify_event(&ExtensionEvent::SessionStart {
            reason: SessionStartReason::Reload,
            session_id: Some("nested-id".to_string()),
            scope: Some(scope("sess-c", "agent-c")),
        })
        .await
        .unwrap();
    assert_eq!(
        call_tool(&set.tools(), "session_seen").await,
        "nested-id|agent-c|agent-c|nil|nil"
    );
}

#[test]
fn settled_handlers_make_set_non_empty() {
    let dir = tempfile::tempdir().unwrap();
    write_script(
        dir.path(),
        "ext.lua",
        "loom.on(\"agent_settled\", function(ev) return nil end)\n",
    );
    let host = ExtensionHost::load_with_layout(
        WorkspaceLayout::new(dir.path(), ".loom"),
        ExtensionOptions::default().with_workspace_trusted(true),
    );
    let set: Arc<ExtensionSet> = host.current();
    assert!(set.load_errors().is_empty(), "{:?}", set.load_errors());
    assert!(set.tools().is_empty());
    assert!(set.hooks().is_empty());
    assert!(set.middlewares().is_empty());
    assert_eq!(set.snapshot().settled_handlers().len(), 1);
    assert!(!set.is_empty());
}

const COMMAND_SCRIPT: &str = r#"
loom.register_command{
  name = "scope_cmd",
  execute = function(args, ctx)
    return table.concat({
      tostring(ctx.session_id),
      tostring(ctx.agent_id),
      tostring(ctx.plan_mode),
      tostring(ctx.scope and ctx.scope.host and ctx.scope.host.plan_mode),
    }, "|")
  end,
}
"#;

#[tokio::test]
async fn scoped_command_execution_uses_current_scope() {
    let dir = tempfile::tempdir().unwrap();
    write_script(dir.path(), "cmd.lua", COMMAND_SCRIPT);
    let host = ExtensionHost::load_with_layout(
        WorkspaceLayout::new(dir.path(), ".loom"),
        ExtensionOptions::default().with_workspace_trusted(true),
    );
    let set = host.current();
    let output = set
        .run_command_scoped("scope_cmd", "", scope("sess-cmd", "agent-cmd"))
        .await
        .unwrap()
        .expect("command output");
    assert_eq!(output, "sess-cmd|agent-cmd|nil|true");
}
