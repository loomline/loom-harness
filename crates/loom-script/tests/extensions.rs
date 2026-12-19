use loom_testing::ScriptedProvider;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures::StreamExt;
use loom_core::{
    Agent, AgentEndReason, AgentEvent, AgentInput, CancellationToken, ContentBlock,
    ContextTransform, ErrorKind, Hook, HookDecision, HookRegistry, LoomError, Message, ModelEvent,
    ModelParams, ModelProvider, ModelRequest, Role, SystemPrompt, Tool, ToolCallContext,
    ToolContext, ToolDefinition, ToolResult,
};
use loom_layout::WorkspaceLayout;
use loom_script::{
    ExtensionCommandInfo, ExtensionHost, ExtensionOptions, ExtensionSet, extension_dirs,
};
use serde_json::{Value, json};
use tempfile::TempDir;

fn ext_dir(workspace: &Path) -> PathBuf {
    workspace.join(".loom").join("extensions")
}

fn write_script(workspace: &Path, name: &str, source: &str) -> PathBuf {
    let dir = ext_dir(workspace);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(name);
    std::fs::write(&path, source).unwrap();
    path
}

fn host_with_script(source: &str) -> (TempDir, ExtensionHost) {
    let dir = tempfile::tempdir().unwrap();
    write_script(dir.path(), "ext.lua", source);
    let host = ExtensionHost::load_with_options(
        dir.path(),
        None,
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

fn tool_ctx(tool_name: &str, cancel: CancellationToken) -> ToolContext {
    ToolContext {
        call_id: "call-1".to_string(),
        tool_name: tool_name.to_string(),
        cancel,
        updates: None,
        nested_depth: 0,
    }
}

async fn run_tool(tool: &Arc<dyn Tool>, args: Value) -> ToolResult {
    tool.execute(args, tool_ctx(tool.name(), CancellationToken::new()))
        .await
}

fn hook_of(set: &ExtensionSet) -> Arc<dyn Hook> {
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

fn hook_registry(set: &ExtensionSet) -> HookRegistry {
    let mut registry = HookRegistry::new();
    for hook in set.hooks() {
        registry.add(hook);
    }
    registry
}

#[test]
fn config_dirs_and_extension_dirs() {
    let workspace = Path::new("/tmp/ws");
    let config = Path::new("/tmp/cfg");
    let layout = WorkspaceLayout::new(workspace).with_config_dir(config);
    assert_eq!(
        extension_dirs(&layout, true),
        vec![
            PathBuf::from("/tmp/cfg/extensions"),
            PathBuf::from("/tmp/ws/.loom/extensions"),
        ]
    );
    assert_eq!(
        extension_dirs(&layout, false),
        vec![PathBuf::from("/tmp/cfg/extensions")]
    );
    let no_config = WorkspaceLayout::new(workspace);
    assert_eq!(
        extension_dirs(&no_config, true),
        vec![PathBuf::from("/tmp/ws/.loom/extensions")]
    );
    let custom = WorkspaceLayout::new(workspace).with_state_dir_name(".custom");
    assert_eq!(
        extension_dirs(&custom, true),
        vec![PathBuf::from("/tmp/ws/.custom/extensions")]
    );
}

#[tokio::test]
async fn tool_registration_execution_and_results() {
    let (_dir, host) = host_with_script(
        r#"
loom.register_tool{
  name = "echo_tool",
  description = "Echo tool",
  schema = {
    type = "object",
    properties = {
      text = { type = "string" },
      items = { type = "array", items = { type = "integer" } },
    },
    required = { "text" },
  },
  execute = function(args, ctx)
    if ctx.is_cancelled() then return "cancelled" end
    if args.text == "workspace" then return ctx.workspace end
    if args.text == "config" then return tostring(ctx.config_dir) end
    if args.text == "log" then
      ctx.log("one-arg")
      ctx.log("info", "two-arg")
      return "logged"
    end
    if args.text == "error_table" then return { error = "bad thing" } end
    if args.text == "content_err" then return { content = "oops", is_error = true } end
    if args.text == "content_ok" then return { content = "plain" } end
    if args.text == "nil" then return nil end
    if args.text == "table" then return { a = 1, b = "two", arr = { 1, 2 } } end
    if args.text == "num" then return 42 end
    if args.text == "bool" then return true end
    local count = 0
    if args.items then count = #args.items end
    return args.text .. ":" .. count
  end,
}
"#,
    );
    let set = host.current();
    let tools = set.tools();
    assert_eq!(tools.len(), 1);
    let tool = tools[0].clone();
    assert_eq!(tool.name(), "echo_tool");
    assert_eq!(tool.description(), "Echo tool");
    assert_eq!(
        tool.parameters(),
        json!({
            "type": "object",
            "properties": {
                "text": { "type": "string" },
                "items": { "type": "array", "items": { "type": "integer" } },
            },
            "required": ["text"],
        })
    );

    let result = run_tool(&tool, json!({"text": "hi", "items": [1, 2, 3]})).await;
    assert!(!result.is_error);
    assert_eq!(text_of(&result), "hi:3");

    let workspace = _dir.path().to_string_lossy().to_string();
    let result = run_tool(&tool, json!({"text": "workspace"})).await;
    assert_eq!(text_of(&result), workspace);
    let result = run_tool(&tool, json!({"text": "config"})).await;
    assert_eq!(text_of(&result), "nil");
    let result = run_tool(&tool, json!({"text": "log"})).await;
    assert_eq!(text_of(&result), "logged");

    let token = CancellationToken::new();
    let result = tool
        .execute(
            json!({"text": "cancel"}),
            tool_ctx("echo_tool", token.clone()),
        )
        .await;
    assert_eq!(text_of(&result), "cancel:0");
    token.cancel();
    let result = tool
        .execute(
            json!({"text": "cancel"}),
            tool_ctx("echo_tool", token.clone()),
        )
        .await;
    assert_eq!(text_of(&result), "cancelled");
    assert!(!result.is_error);

    let result = run_tool(&tool, json!({"text": "error_table"})).await;
    assert!(result.is_error);
    assert_eq!(text_of(&result), "bad thing");
    let result = run_tool(&tool, json!({"text": "content_err"})).await;
    assert!(result.is_error);
    assert_eq!(text_of(&result), "oops");
    let result = run_tool(&tool, json!({"text": "content_ok"})).await;
    assert!(!result.is_error);
    assert_eq!(text_of(&result), "plain");
    let result = run_tool(&tool, json!({"text": "nil"})).await;
    assert!(!result.is_error);
    assert_eq!(text_of(&result), "");
    let result = run_tool(&tool, json!({"text": "table"})).await;
    assert!(!result.is_error);
    let parsed: Value = serde_json::from_str(&text_of(&result)).unwrap();
    assert_eq!(parsed, json!({"a": 1, "b": "two", "arr": [1, 2]}));
    let result = run_tool(&tool, json!({"text": "num"})).await;
    assert_eq!(text_of(&result), "42");
    let result = run_tool(&tool, json!({"text": "bool"})).await;
    assert_eq!(text_of(&result), "true");
    assert!(set.take_runtime_errors().is_empty());
}

#[tokio::test]
async fn before_and_after_tool_call_hooks() {
    let (_dir, host) = host_with_script(
        r#"
loom.on("before_tool_call", function(ev)
  if ev.tool_name == "rewrite" then
    return { arguments = { path = ev.arguments.path .. "-rewritten" } }
  end
  if ev.tool_name == "whole" then
    return { path = "whole" }
  end
  if ev.tool_name == "rename" then
    return { tool_name = "other", arguments = { x = 1 } }
  end
  if ev.tool_name == "chain" then
    return { arguments = { value = ev.arguments.value .. "1" } }
  end
  if ev.tool_name == "deny_str" then
    return { deny = "nope" }
  end
  if ev.tool_name == "deny_bool" then
    return { deny = true }
  end
  if ev.tool_name == "observe" then
    return nil
  end
end)

loom.on("before_tool_call", function(ev)
  if ev.tool_name == "chain" then
    return { arguments = { value = ev.arguments.value .. "2" } }
  end
end)

loom.on("after_tool_call", function(ev)
  if ev.tool_name == "rewrite" then
    return { content = "rewritten:" .. ev.result.content[1].text }
  end
  if ev.tool_name == "error" then
    return { content = "boom", is_error = true }
  end
  if ev.tool_name == "error_key" then
    return { error = "converted error" }
  end
  if ev.tool_name == "array" then
    return { content = { { type = "text", text = "array text" } }, is_error = false }
  end
  if ev.tool_name == "observe" then
    return nil
  end
end)
"#,
    );
    let set = host.current();
    let hook = hook_of(&set);
    assert_eq!(set.hooks().len(), 1);

    let mut call = call_ctx("rewrite", json!({"path": "a"}));
    assert_eq!(
        hook.before_tool_call(&mut call).await.unwrap(),
        HookDecision::Continue
    );
    assert_eq!(call.arguments, json!({"path": "a-rewritten"}));

    let mut call = call_ctx("whole", json!({"old": true}));
    let decision = hook.before_tool_call(&mut call).await.unwrap();
    assert_eq!(decision, HookDecision::Continue);
    assert_eq!(call.arguments, json!({"path": "whole"}));

    let mut call = call_ctx("rename", json!({}));
    let decision = hook.before_tool_call(&mut call).await.unwrap();
    assert_eq!(decision, HookDecision::Continue);
    assert_eq!(call.tool_name, "other");
    assert_eq!(call.arguments, json!({"x": 1}));

    let mut call = call_ctx("chain", json!({"value": "a"}));
    let decision = hook.before_tool_call(&mut call).await.unwrap();
    assert_eq!(decision, HookDecision::Continue);
    assert_eq!(call.arguments, json!({"value": "a12"}));

    let mut call = call_ctx("deny_str", json!({}));
    assert_eq!(
        hook.before_tool_call(&mut call).await.unwrap(),
        HookDecision::Deny("nope".to_string())
    );
    let mut call = call_ctx("deny_bool", json!({}));
    assert_eq!(
        hook.before_tool_call(&mut call).await.unwrap(),
        HookDecision::Deny("denied by extension".to_string())
    );

    let mut call = call_ctx("observe", json!({"keep": 1}));
    assert_eq!(
        hook.before_tool_call(&mut call).await.unwrap(),
        HookDecision::Continue
    );
    assert_eq!(call.tool_name, "observe");
    assert_eq!(call.arguments, json!({"keep": 1}));

    let call = call_ctx("rewrite", json!({"path": "a"}));
    let mut result = ToolResult::text("orig");
    hook.after_tool_call(&call, &mut result).await.unwrap();
    assert!(!result.is_error);
    assert_eq!(text_of(&result), "rewritten:orig");

    let call = call_ctx("error", json!({}));
    let mut result = ToolResult::text("orig");
    hook.after_tool_call(&call, &mut result).await.unwrap();
    assert!(result.is_error);
    assert_eq!(text_of(&result), "boom");

    let call = call_ctx("error_key", json!({}));
    let mut result = ToolResult::text("orig");
    hook.after_tool_call(&call, &mut result).await.unwrap();
    assert!(result.is_error);
    assert_eq!(text_of(&result), "converted error");

    let call = call_ctx("array", json!({}));
    let mut result = ToolResult::text("orig");
    hook.after_tool_call(&call, &mut result).await.unwrap();
    assert!(!result.is_error);
    assert_eq!(text_of(&result), "array text");

    let call = call_ctx("observe", json!({}));
    let mut result = ToolResult::text("orig");
    hook.after_tool_call(&call, &mut result).await.unwrap();
    assert!(!result.is_error);
    assert_eq!(text_of(&result), "orig");
    assert!(set.take_runtime_errors().is_empty());
}

#[tokio::test]
async fn transform_and_model_hooks() {
    let (_dir, host) = host_with_script(
        r#"
loom.on("transform_input", function(ev)
  if ev.input == "skip" then return nil end
  return "prefix:" .. ev.input
end)

loom.on("transform_context", function(ev)
  if #ev.messages == 0 then return nil end
  return {
    { role = "user", content = { { type = "text", text = "replaced:" .. ev.messages[1].content[1].text } } },
  }
end)

loom.on("before_model_call", function(ev)
  if ev.model == "deny" then return { deny = "not allowed" } end
  if ev.model == "deny_bool" then return { deny = true } end
  if ev.model == "skip" then return nil end
  return {
    model = "changed-model",
    params = { max_tokens = 123, temperature = 0.5 },
    messages = { { role = "system", content = { { type = "text", text = "rewritten system" } } } },
  }
end)

loom.on("after_model_call", function(ev)
  if ev.message.content[1].text == "skip" then return nil end
  return {
    role = "assistant",
    content = { { type = "text", text = "after:" .. ev.message.content[1].text } },
  }
end)
"#,
    );
    let set = host.current();
    let hook = hook_of(&set);

    let mut input = AgentInput::text("hello");
    hook.transform_input(&mut input).await.unwrap();
    assert_eq!(input, AgentInput::text("prefix:hello"));
    let mut input = AgentInput::text("skip");
    hook.transform_input(&mut input).await.unwrap();
    assert_eq!(input, AgentInput::text("skip"));

    let prompt = SystemPrompt::new();
    let tools: &[ToolDefinition] = &[];
    let params = ModelParams::default();
    let mut messages = vec![Message::user("old")];
    let mut context = ContextTransform {
        messages: &mut messages,
        system_prompt: &prompt,
        tools,
        params: &params,
    };
    hook.transform_context(&mut context).await.unwrap();
    assert_eq!(messages, vec![Message::user("replaced:old")]);
    let mut empty: Vec<Message> = Vec::new();
    let mut context = ContextTransform {
        messages: &mut empty,
        system_prompt: &prompt,
        tools,
        params: &params,
    };
    hook.transform_context(&mut context).await.unwrap();
    assert!(empty.is_empty());

    let mut request = ModelRequest {
        model: "orig".to_string(),
        system: None,
        messages: vec![Message::user("hi")],
        tools: vec![],
        params: ModelParams::default(),
        cancel: CancellationToken::new(),
    };
    assert_eq!(
        hook.before_provider_request(&mut request).await.unwrap(),
        HookDecision::Continue
    );
    assert_eq!(request.model, "changed-model");
    assert_eq!(request.params.max_tokens, Some(123));
    assert_eq!(request.params.temperature, Some(0.5));
    assert_eq!(request.messages, vec![Message::system("rewritten system")]);

    let mut deny_request = ModelRequest {
        model: "deny".to_string(),
        system: None,
        messages: vec![],
        tools: vec![],
        params: ModelParams::default(),
        cancel: CancellationToken::new(),
    };
    assert_eq!(
        hook.before_provider_request(&mut deny_request)
            .await
            .unwrap(),
        HookDecision::Deny("not allowed".to_string())
    );
    deny_request.model = "deny_bool".to_string();
    assert_eq!(
        hook.before_provider_request(&mut deny_request)
            .await
            .unwrap(),
        HookDecision::Deny("denied by extension".to_string())
    );
    let mut skip_request = ModelRequest {
        model: "skip".to_string(),
        system: None,
        messages: vec![],
        tools: vec![],
        params: ModelParams::default(),
        cancel: CancellationToken::new(),
    };
    assert_eq!(
        hook.before_provider_request(&mut skip_request)
            .await
            .unwrap(),
        HookDecision::Continue
    );
    assert_eq!(skip_request.model, "skip");

    let mut message = Message::assistant_text("hi");
    hook.after_provider_response(&mut message).await.unwrap();
    assert_eq!(message, Message::assistant_text("after:hi"));
    let mut message = Message::assistant_text("skip");
    hook.after_provider_response(&mut message).await.unwrap();
    assert_eq!(message, Message::assistant_text("skip"));
    assert!(set.take_runtime_errors().is_empty());
}

#[tokio::test]
async fn agent_loop_rewrites_and_denies_tool_calls() {
    let script = r#"
loom.register_tool{
  name = "ext_echo",
  description = "Echo",
  execute = function(args, ctx) return "ran:" .. tostring(args.text) end,
}
loom.on("before_tool_call", function(ev)
  if ev.tool_name == "ext_echo" and ev.arguments.text == "old" then
    return { arguments = { text = "new" } }
  end
end)
"#;
    let (_dir, host) = host_with_script(script);
    let set = host.current();
    let tool = set.tools()[0].clone();
    let scripted = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::tool_call("call-1", "ext_echo", json!({"text": "old"})),
        ]))],
        vec![ModelEvent::Message(Message::assistant_text("done"))],
    ]));
    let provider: Arc<dyn ModelProvider> = scripted.clone();
    let agent = Agent::builder(provider, "mock-model")
        .tool(tool)
        .hooks(hook_registry(&set))
        .build();
    let events: Vec<AgentEvent> = agent
        .run(vec![], "hello", CancellationToken::new())
        .collect()
        .await;
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed
        }
    )));
    let requests = scripted.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].tools.len(), 1);
    assert_eq!(requests[0].tools[0].name, "ext_echo");
    let tool_results: Vec<_> = requests[1]
        .messages
        .iter()
        .flat_map(|message| message.content.iter())
        .filter_map(|block| match block {
            ContentBlock::ToolResult {
                content, is_error, ..
            } => Some((content.clone(), *is_error)),
            _ => None,
        })
        .collect();
    assert_eq!(tool_results.len(), 1);
    assert!(!tool_results[0].1);
    assert_eq!(tool_results[0].0, vec![ContentBlock::text("ran:new")]);

    let deny_script = r#"
loom.register_tool{
  name = "ext_echo",
  description = "Echo",
  execute = function(args, ctx) return "should not run" end,
}
loom.on("before_tool_call", function(ev)
  if ev.tool_name == "ext_echo" then return { deny = "nope" } end
end)
"#;
    let (_deny_dir, deny_host) = host_with_script(deny_script);
    let deny_set = deny_host.current();
    let deny_tool = deny_set.tools()[0].clone();
    let denied_scripted = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::tool_call("call-1", "ext_echo", json!({"text": "old"})),
        ]))],
        vec![ModelEvent::Message(Message::assistant_text("done"))],
    ]));
    let denied_provider: Arc<dyn ModelProvider> = denied_scripted.clone();
    let denied_agent = Agent::builder(denied_provider, "mock-model")
        .tool(deny_tool)
        .hooks(hook_registry(&deny_set))
        .build();
    let denied_events: Vec<AgentEvent> = denied_agent
        .run(vec![], "hello", CancellationToken::new())
        .collect()
        .await;
    assert!(denied_events.iter().any(|event| matches!(
        event,
        AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed
        }
    )));
    let requests = denied_scripted.requests();
    assert_eq!(requests.len(), 2);
    let block = requests[1]
        .messages
        .iter()
        .flat_map(|message| message.content.iter())
        .find_map(|block| match block {
            ContentBlock::ToolResult {
                content, is_error, ..
            } => Some((content.clone(), *is_error)),
            _ => None,
        })
        .unwrap();
    assert!(block.1);
    assert_eq!(block.0, vec![ContentBlock::text("tool call denied: nope")]);
}

#[tokio::test]
async fn commands_run_and_report_errors() {
    let (_dir, host) = host_with_script(
        r#"
loom.register_command{
  name = "greet",
  description = "Greet someone",
  execute = function(args, ctx)
    if args == "where" then return ctx.workspace end
    if args == "empty" then return nil end
    if args == "table" then return { a = 1 } end
    return "hello " .. args
  end,
}
loom.register_command{
  name = "fail",
  description = "Failing command",
  execute = function(args, ctx) error("command exploded") end,
}
"#,
    );
    let set = host.current();
    assert_eq!(
        set.commands(),
        vec![
            ExtensionCommandInfo {
                name: "greet".to_string(),
                description: "Greet someone".to_string(),
            },
            ExtensionCommandInfo {
                name: "fail".to_string(),
                description: "Failing command".to_string(),
            },
        ]
    );
    assert_eq!(
        set.run_command("greet", "bob").await.unwrap(),
        Some("hello bob".to_string())
    );
    assert_eq!(set.run_command("missing", "x").await.unwrap(), None);
    assert_eq!(
        set.run_command("greet", "where").await.unwrap(),
        Some(_dir.path().to_string_lossy().to_string())
    );
    assert_eq!(
        set.run_command("greet", "empty").await.unwrap(),
        Some(String::new())
    );
    let table_output = set.run_command("greet", "table").await.unwrap().unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&table_output).unwrap(),
        json!({"a": 1})
    );
    let error = set.run_command("fail", "").await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::ToolError);
    assert!(
        error
            .to_string()
            .contains("extension command `fail` failed:")
    );
    assert!(error.to_string().contains("command exploded"));
    let runtime_errors = set.take_runtime_errors();
    assert_eq!(runtime_errors.len(), 1);
    assert_eq!(runtime_errors[0].source, "command:fail");
}

#[tokio::test]
async fn providers_stream_events_and_contain_errors() {
    let (_dir, host) = host_with_script(
        r#"
loom.register_provider{
  name = "lua-mock",
  stream = function(request)
    local user = request.messages[1].content[1].text
    return {
      { type = "text_delta", index = 0, delta = "hi" },
      {
        type = "message",
        role = "assistant",
        content = { { type = "text", text = "echo:" .. user .. ":" .. request.model } },
      },
    }
  end,
}
loom.register_provider{
  name = "broken",
  stream = function(request)
    return { { type = "bogus" } }
  end,
}
loom.register_provider{
  name = "err-conv",
  stream = function(request)
    return { { type = "error", error = "provider boom" } }
  end,
}
loom.register_provider{
  name = "raises",
  stream = function(request) error("stream exploded") end,
}
"#,
    );
    let set = host.current();
    let providers = set.providers();
    let names: Vec<String> = providers.iter().map(|(name, _)| name.clone()).collect();
    assert_eq!(names, vec!["lua-mock", "broken", "err-conv", "raises"]);
    for (name, provider) in &providers {
        assert_eq!(provider.name(), name);
    }
    let request = || ModelRequest {
        model: "model-x".to_string(),
        system: None,
        messages: vec![Message::user("there")],
        tools: vec![],
        params: ModelParams::default(),
        cancel: CancellationToken::new(),
    };
    let provider = providers[0].1.clone();
    let events: Vec<ModelEvent> = provider.stream(request()).collect().await;
    assert_eq!(
        events[0],
        ModelEvent::TextDelta {
            index: 0,
            delta: "hi".to_string()
        }
    );
    match &events[1] {
        ModelEvent::Message(message) => {
            assert_eq!(message.role, Role::Assistant);
            assert_eq!(
                message.content,
                vec![ContentBlock::text("echo:there:model-x")]
            );
        }
        other => panic!("expected message event, got {other:?}"),
    }
    assert_eq!(events.len(), 2);

    let broken: Vec<ModelEvent> = providers[1].1.stream(request()).collect().await;
    assert_eq!(broken.len(), 1);
    match &broken[0] {
        ModelEvent::Error(LoomError {
            kind: ErrorKind::Upstream,
            message,
            ..
        }) => {
            assert!(message.contains("invalid model event"));
        }
        other => panic!("expected provider error, got {other:?}"),
    }
    let runtime_errors = set.take_runtime_errors();
    assert_eq!(runtime_errors.len(), 1);
    assert_eq!(runtime_errors[0].source, "provider:broken");

    let convenience: Vec<ModelEvent> = providers[2].1.stream(request()).collect().await;
    assert_eq!(
        convenience,
        vec![ModelEvent::Error(LoomError::provider("provider boom"))]
    );

    let raises: Vec<ModelEvent> = providers[3].1.stream(request()).collect().await;
    assert_eq!(raises.len(), 1);
    match &raises[0] {
        ModelEvent::Error(LoomError {
            kind: ErrorKind::Upstream,
            message,
            ..
        }) => {
            assert!(message.contains("stream exploded"));
        }
        other => panic!("expected provider error, got {other:?}"),
    }
    let runtime_errors = set.take_runtime_errors();
    assert_eq!(runtime_errors.len(), 1);
    assert_eq!(runtime_errors[0].source, "provider:raises");
}

#[tokio::test]
async fn load_errors_are_contained() {
    let dir = tempfile::tempdir().unwrap();
    write_script(
        dir.path(),
        "good.lua",
        r#"
loom.register_tool{
  name = "good_tool",
  description = "Works",
  execute = function(args, ctx) return "good" end,
}
"#,
    );
    write_script(dir.path(), "bad_syntax.lua", "loom.register_tool{ name = ");
    write_script(dir.path(), "malformed_tool.lua", "loom.register_tool{}\n");
    write_script(
        dir.path(),
        "bad_event.lua",
        "loom.on(\"not_an_event\", function() end)\n",
    );
    write_script(
        dir.path(),
        "bad_command.lua",
        "loom.register_command{ name = \"/bad\", execute = function() end }\n",
    );
    write_script(
        dir.path(),
        "partial.lua",
        "loom.register_tool{ name = \"temp\", execute = function() return \"t\" end }\nerror(\"late failure\")\n",
    );
    let host = ExtensionHost::load_with_options(
        dir.path(),
        None,
        ExtensionOptions::default().with_workspace_trusted(true),
    );
    let set = host.current();
    let load_errors = set.load_errors();
    assert_eq!(load_errors.len(), 5, "{load_errors:?}");
    let sources: Vec<_> = load_errors.iter().map(|e| e.source.clone()).collect();
    for name in [
        "bad_syntax.lua",
        "malformed_tool.lua",
        "bad_event.lua",
        "bad_command.lua",
        "partial.lua",
    ] {
        assert!(
            sources.iter().any(|source| source.contains(name)),
            "missing source {name} in {sources:?}"
        );
    }
    assert!(set.commands().is_empty());
    let tools = set.tools();
    let names: Vec<&str> = tools.iter().map(|t| t.name()).collect();
    assert_eq!(names, vec!["good_tool"]);
    let good = tools
        .iter()
        .find(|t| t.name() == "good_tool")
        .unwrap()
        .clone();
    let result = run_tool(&good, json!({})).await;
    assert_eq!(text_of(&result), "good");
    assert!(!set.is_empty());
}

#[tokio::test]
async fn reload_swaps_generation_and_keeps_old_snapshots() {
    let (dir, host) = host_with_script(
        r#"
loom.register_tool{
  name = "version",
  description = "Version",
  execute = function(args, ctx) return "v1" end,
}
"#,
    );
    let set_v1 = host.current();
    assert_eq!(set_v1.generation(), 1);
    let old_tool = set_v1.tools()[0].clone();
    assert_eq!(text_of(&run_tool(&old_tool, json!({})).await), "v1");
    assert!(!host.reload_if_changed());

    write_script(
        dir.path(),
        "ext.lua",
        r#"
loom.register_tool{
  name = "version",
  description = "Version",
  execute = function(args, ctx) return "v2" end,
}
"#,
    );
    assert!(host.reload_if_changed());
    let set_v2 = host.current();
    assert_eq!(set_v2.generation(), 2);
    let new_tool = set_v2.tools()[0].clone();
    assert_eq!(text_of(&run_tool(&new_tool, json!({})).await), "v2");
    assert_eq!(text_of(&run_tool(&old_tool, json!({})).await), "v1");
    assert_eq!(set_v1.generation(), 1);
    assert!(!host.reload_if_changed());

    let forced = host.reload();
    assert_eq!(forced.generation(), 3);
    assert!(
        host.current().tools()[0]
            .execute(json!({}), tool_ctx("version", CancellationToken::new()))
            .await
            .content
            .iter()
            .any(|block| matches!(block, ContentBlock::Text { text } if text == "v2"))
    );

    std::fs::remove_file(ext_dir(dir.path()).join("ext.lua")).unwrap();
    assert!(host.reload_if_changed());
    let set_empty = host.current();
    assert_eq!(set_empty.generation(), 4);
    assert!(set_empty.is_empty());
    assert!(set_empty.tools().is_empty());
    assert!(!host.reload_if_changed());
}

#[tokio::test]
async fn workspace_overrides_user_and_file_order_is_sorted() {
    let root = tempfile::tempdir().unwrap();
    let config_dir = root.path().join("config");
    let workspace = root.path().join("workspace");
    let user_ext = config_dir.join("extensions");
    let ws_ext = ext_dir(&workspace);
    std::fs::create_dir_all(&user_ext).unwrap();
    std::fs::create_dir_all(&ws_ext).unwrap();
    std::fs::write(
        user_ext.join("user.lua"),
        r#"
loom.register_tool{
  name = "shared",
  execute = function() return "user" end,
}
loom.register_tool{
  name = "user_only",
  execute = function() return "u" end,
}
"#,
    )
    .unwrap();
    std::fs::write(
        ws_ext.join("work.lua"),
        r#"
loom.register_tool{
  name = "shared",
  execute = function() return "workspace" end,
}
"#,
    )
    .unwrap();
    std::fs::write(
        ws_ext.join("a.lua"),
        r#"
loom.register_tool{
  name = "ordered",
  execute = function() return "a" end,
}
"#,
    )
    .unwrap();
    std::fs::write(
        ws_ext.join("b.lua"),
        r#"
loom.register_tool{
  name = "ordered",
  execute = function() return "b" end,
}
"#,
    )
    .unwrap();
    let host = ExtensionHost::load_with_options(
        &workspace,
        Some(config_dir),
        ExtensionOptions::default().with_workspace_trusted(true),
    );
    let set = host.current();
    assert!(set.load_errors().is_empty(), "{:?}", set.load_errors());
    let tools = set.tools();
    let names: Vec<&str> = tools.iter().map(|t| t.name()).collect();
    assert_eq!(names, vec!["user_only", "ordered", "shared"]);
    let by_name =
        |name: &str| -> Arc<dyn Tool> { tools.iter().find(|t| t.name() == name).unwrap().clone() };
    assert_eq!(
        text_of(&run_tool(&by_name("shared"), json!({})).await),
        "workspace"
    );
    assert_eq!(
        text_of(&run_tool(&by_name("user_only"), json!({})).await),
        "u"
    );
    assert_eq!(
        text_of(&run_tool(&by_name("ordered"), json!({})).await),
        "b"
    );
}

#[tokio::test]
async fn host_and_set_are_send_and_sync() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<ExtensionHost>();
    assert_send_sync::<ExtensionSet>();
    assert_send_sync::<Arc<ExtensionSet>>();

    let (_dir, host) = host_with_script(
        r#"
loom.register_tool{
  name = "spawned",
  execute = function(args, ctx) return "from-task" end,
}
"#,
    );
    let host = Arc::new(host);
    let set = host.current();
    let tool = set.tools()[0].clone();
    let handle = tokio::spawn(async move {
        let result = tool
            .execute(json!({}), tool_ctx("spawned", CancellationToken::new()))
            .await;
        (
            text_of(&result),
            set.generation(),
            host.current().generation(),
        )
    });
    let (text, gen1, gen2) = handle.await.unwrap();
    assert_eq!(text, "from-task");
    assert_eq!(gen1, 1);
    assert_eq!(gen2, 1);
}

#[test]
fn custom_state_dir_layout_discovers_project_extensions() {
    let dir = tempfile::tempdir().unwrap();
    let ext = dir.path().join(".custom/extensions");
    std::fs::create_dir_all(&ext).unwrap();
    std::fs::write(
        ext.join("ext.lua"),
        r#"loom.register_tool{ name = "custom_tool", description = "custom", schema = { type = "object" }, execute = function(args, ctx) return "custom" end }"#,
    )
    .unwrap();
    let layout = WorkspaceLayout::new(dir.path()).with_state_dir_name(".custom");
    let host = ExtensionHost::load_with_layout(
        layout,
        ExtensionOptions::default().with_workspace_trusted(true),
    );
    let set = host.current();
    assert!(set.load_errors().is_empty(), "{:?}", set.load_errors());
    let names: Vec<String> = set
        .tools()
        .iter()
        .map(|tool| tool.name().to_string())
        .collect();
    assert!(names.contains(&"custom_tool".to_string()), "{names:?}");
    std::fs::create_dir_all(dir.path().join(".loom/extensions")).unwrap();
    std::fs::write(
        dir.path().join(".loom/extensions/ignored.lua"),
        r#"loom.register_tool{ name = "ignored_tool", execute = function() return "" end }"#,
    )
    .unwrap();
    assert!(!host.reload_if_changed());
    assert!(
        !host
            .current()
            .tools()
            .iter()
            .any(|tool| tool.name() == "ignored_tool")
    );
}

#[test]
fn explicit_script_dirs_replace_layout_roots() {
    let dir = tempfile::tempdir().unwrap();
    let default_ext = dir.path().join(".loom/extensions");
    let custom_ext = dir.path().join("custom-scripts");
    std::fs::create_dir_all(&default_ext).unwrap();
    std::fs::create_dir_all(&custom_ext).unwrap();
    std::fs::write(
        default_ext.join("default.lua"),
        r#"loom.register_tool{ name = "default_tool", execute = function() return "" end }"#,
    )
    .unwrap();
    std::fs::write(
        custom_ext.join("custom.lua"),
        r#"loom.register_tool{ name = "explicit_tool", execute = function() return "" end }"#,
    )
    .unwrap();
    let layout = WorkspaceLayout::new(dir.path());
    let host = ExtensionHost::load_with_layout(
        layout,
        ExtensionOptions::default()
            .with_workspace_trusted(true)
            .with_script_dirs(vec![custom_ext]),
    );
    let set = host.current();
    assert!(set.load_errors().is_empty(), "{:?}", set.load_errors());
    let names: Vec<String> = set
        .tools()
        .iter()
        .map(|tool| tool.name().to_string())
        .collect();
    assert_eq!(names, vec!["explicit_tool"]);
}
