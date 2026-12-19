use loom_layout::WorkspaceLayout;
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use loom_core::{
    CancellationToken, ContentBlock, ExecutionMode, Hook, HookDecision, HookRegistry, LoomError,
    Message, ModelEvent, ModelParams, ModelProvider, ModelRequest, Tool, ToolAnnotations,
    ToolCallContext, ToolCallPayload, ToolContext, ToolExposure, ToolOrigin, ToolResult, ToolSpec,
};
use loom_ext::{Generation, NestedToolExecutor, NestedToolRequest};
use loom_script::{ExtensionHost, ExtensionOptions};
use serde_json::{Value, json};

fn write_script(workspace: &Path, name: &str, source: &str) {
    let dir = workspace.join(".loom").join("extensions");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(name), source).unwrap();
}

fn host_with_script(
    source: &str,
    executor: Option<Arc<dyn NestedToolExecutor>>,
) -> (tempfile::TempDir, ExtensionHost) {
    let dir = tempfile::tempdir().unwrap();
    write_script(dir.path(), "ext.lua", source);
    let mut options = ExtensionOptions::default().with_workspace_trusted(true);
    if let Some(executor) = executor {
        options = options.with_nested_tool_executor(executor);
    }
    let host = ExtensionHost::load_with_layout(WorkspaceLayout::new(dir.path(), ".loom"), options);
    (dir, host)
}

fn tool_ctx(name: &str, cancel: CancellationToken, nested_depth: usize) -> ToolContext {
    ToolContext {
        call_id: "outer-call".to_string(),
        tool_name: name.to_string(),
        cancel,
        updates: None,
        nested_depth,
    }
}

fn text_of(result: &ToolResult) -> String {
    match result.content.first() {
        Some(ContentBlock::Text { text }) => text.clone(),
        other => panic!("expected text block, got {other:?}"),
    }
}

#[derive(Debug, Clone, PartialEq)]
struct RecordedRequest {
    extension_id: String,
    generation: u64,
    tool_name: String,
    arguments: Value,
    parent_call_id: Option<String>,
    depth: usize,
    cancelled: bool,
}

struct RecordingExecutor {
    requests: Mutex<Vec<RecordedRequest>>,
    result: ToolResult,
}

impl RecordingExecutor {
    fn new(result: ToolResult) -> Arc<Self> {
        Arc::new(Self {
            requests: Mutex::new(Vec::new()),
            result,
        })
    }

    fn requests(&self) -> Vec<RecordedRequest> {
        self.requests.lock().unwrap().clone()
    }
}

#[async_trait]
impl NestedToolExecutor for RecordingExecutor {
    async fn execute_tool(
        &self,
        extension_id: &str,
        generation: Generation,
        request: NestedToolRequest,
    ) -> Result<ToolResult, LoomError> {
        self.requests.lock().unwrap().push(RecordedRequest {
            extension_id: extension_id.to_string(),
            generation: generation.get(),
            tool_name: request.tool_name,
            arguments: request.arguments,
            parent_call_id: request.parent_call_id,
            depth: request.depth,
            cancelled: request.cancel.is_cancelled(),
        });
        Ok(self.result.clone())
    }
}

struct FailingExecutor;

#[async_trait]
impl NestedToolExecutor for FailingExecutor {
    async fn execute_tool(
        &self,
        _extension_id: &str,
        _generation: Generation,
        _request: NestedToolRequest,
    ) -> Result<ToolResult, LoomError> {
        Err(LoomError::tool("tool exploded"))
    }
}

const OUTER_SCRIPT: &str = r#"
loom.register_tool{
  name = "outer",
  execute = function(args, ctx)
    local res = ctx.execute_tool(args.target, args.payload, args.options)
    local out = {
      text = res.content[1].text,
      is_error = res.is_error,
    }
    if res.error ~= nil then out.err = res.error end
    if res.structured_output ~= nil then
      out.answer = res.structured_output.answer
    end
    return out
  end,
}
"#;

#[tokio::test]
async fn execute_tool_forwards_arguments_options_parent_depth_cancel_and_result() {
    let recording = RecordingExecutor::new(ToolResult {
        content: vec![ContentBlock::text("nested-ok")],
        is_error: false,
        error: None,
        structured_output: Some(json!({"answer": 42})),
    });
    let (_dir, host) = host_with_script(
        OUTER_SCRIPT,
        Some(recording.clone() as Arc<dyn NestedToolExecutor>),
    );
    let set = host.current();
    assert!(set.load_errors().is_empty(), "{:?}", set.load_errors());
    let tool = set
        .tools()
        .into_iter()
        .find(|tool| tool.name() == "outer")
        .unwrap();

    let result = tool
        .execute(
            json!({
                "target": "inner.tool",
                "payload": {"x": 1, "nested": {"y": true}},
                "options": {"parent": "explicit-parent"},
            }),
            tool_ctx("outer", CancellationToken::new(), 0),
        )
        .await;
    assert!(!result.is_error, "{}", text_of(&result));
    let output: Value = serde_json::from_str(&text_of(&result)).unwrap();
    assert_eq!(
        output,
        json!({"text": "nested-ok", "is_error": false, "answer": 42})
    );
    let requests = recording.requests();
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert_eq!(request.extension_id, "ext");
    assert_eq!(request.generation, set.generation());
    assert_eq!(request.tool_name, "inner.tool");
    assert_eq!(request.arguments, json!({"x": 1, "nested": {"y": true}}));
    assert_eq!(request.parent_call_id.as_deref(), Some("explicit-parent"));
    assert_eq!(request.depth, 1);
    assert!(!request.cancelled);

    // Without explicit options the active tool call supplies parent and depth.
    let result = tool
        .execute(
            json!({"target": "second", "payload": [1, 2, 3]}),
            tool_ctx("outer", CancellationToken::new(), 3),
        )
        .await;
    assert!(!result.is_error, "{}", text_of(&result));
    let requests = recording.requests();
    let request = &requests[1];
    assert_eq!(request.tool_name, "second");
    assert_eq!(request.arguments, json!([1, 2, 3]));
    assert_eq!(request.parent_call_id.as_deref(), Some("outer-call"));
    assert_eq!(request.depth, 4);
    assert!(!request.cancelled);

    // Cancellation flows from the active tool call through a child token.
    let cancel = CancellationToken::new();
    cancel.cancel();
    let result = tool
        .execute(
            json!({"target": "third", "payload": {}}),
            tool_ctx("outer", cancel, 0),
        )
        .await;
    assert!(!result.is_error, "{}", text_of(&result));
    assert!(recording.requests()[2].cancelled);
}

#[tokio::test]
async fn execute_tool_surfaces_error_results_as_lua_tables() {
    let recording = RecordingExecutor::new(ToolResult {
        content: vec![ContentBlock::text("failed-body")],
        is_error: true,
        error: Some(LoomError::tool("bad")),
        structured_output: Some(json!({"answer": -1})),
    });
    let (_dir, host) =
        host_with_script(OUTER_SCRIPT, Some(recording as Arc<dyn NestedToolExecutor>));
    let set = host.current();
    let tool = set
        .tools()
        .into_iter()
        .find(|tool| tool.name() == "outer")
        .unwrap();
    let result = tool
        .execute(
            json!({"target": "failing", "payload": {}}),
            tool_ctx("outer", CancellationToken::new(), 0),
        )
        .await;
    assert!(!result.is_error, "{}", text_of(&result));
    let output: Value = serde_json::from_str(&text_of(&result)).unwrap();
    assert_eq!(
        output,
        json!({"text": "failed-body", "is_error": true, "err": "bad", "answer": -1})
    );
}

#[tokio::test]
async fn execute_tool_validation_and_host_errors_surface_as_lua_errors() {
    let cases = [
        ("", "must not be empty"),
        ("name", "must be a string"),
        ("name", "options must be a table"),
        ("name", "unknown option `bogus`"),
        ("name", "option `parent` must be a string"),
        ("name", "tool exploded"),
    ];
    let invocations = [
        r#"ctx.execute_tool("")"#,
        r#"ctx.execute_tool(42, {})"#,
        r#"ctx.execute_tool("name", {}, "bad")"#,
        r#"ctx.execute_tool("name", {}, { bogus = true })"#,
        r#"ctx.execute_tool("name", {}, { parent = 5 })"#,
        r#"ctx.execute_tool("name", {}, nil)"#,
    ];
    for ((_, needle), invocation) in cases.into_iter().zip(invocations) {
        let script = format!(
            "loom.register_tool{{ name = \"outer\", execute = function(args, ctx) return {invocation} end }}\n"
        );
        let executor: Arc<dyn NestedToolExecutor> = match needle {
            "tool exploded" => Arc::new(FailingExecutor),
            _ => RecordingExecutor::new(ToolResult::text("ok")),
        };
        let (_dir, host) = host_with_script(&script, Some(executor));
        let set = host.current();
        assert!(set.load_errors().is_empty(), "{:?}", set.load_errors());
        let tool = set
            .tools()
            .into_iter()
            .find(|tool| tool.name() == "outer")
            .unwrap();
        let result = tool
            .execute(json!({}), tool_ctx("outer", CancellationToken::new(), 0))
            .await;
        assert!(
            result.is_error,
            "{invocation}: expected error result, got {}",
            text_of(&result)
        );
        let text = text_of(&result);
        assert!(
            text.contains(needle),
            "{invocation}: expected `{needle}` in `{text}`"
        );
    }

    // A host without a nested-tool executor fails closed with a config error.
    let (_dir, host) = host_with_script(
        r#"
loom.register_tool{
  name = "outer",
  execute = function(args, ctx) return ctx.execute_tool("name", {}) end,
}
"#,
        None,
    );
    let set = host.current();
    let tool = set
        .tools()
        .into_iter()
        .find(|t| t.name() == "outer")
        .unwrap();
    let result = tool
        .execute(json!({}), tool_ctx("outer", CancellationToken::new(), 0))
        .await;
    assert!(result.is_error);
    assert!(
        text_of(&result).contains("no nested tool executor"),
        "{}",
        text_of(&result)
    );
}

fn hook_payload(tool_name: &str, call_id: &str, arguments: Value) -> ToolCallPayload {
    let call = ToolCallContext {
        call_id: call_id.to_string(),
        tool_name: tool_name.to_string(),
        arguments,
        cancel: CancellationToken::new(),
    };
    let spec = ToolSpec {
        name: tool_name.to_string(),
        description: "Nested test tool".to_string(),
        parameters: json!({"type": "object"}),
        timeout: None,
        execution_mode: ExecutionMode::Parallel,
        exposure: ToolExposure::Direct,
        namespace: None,
        default_active: true,
        annotations: ToolAnnotations::default(),
    };
    ToolCallPayload::from_context(&call, spec, Some(ToolOrigin::extension("ext")))
}

fn reentrant_tool_ctx(call_id: &str, tool_name: &str, depth: usize) -> ToolContext {
    ToolContext {
        call_id: call_id.to_string(),
        tool_name: tool_name.to_string(),
        cancel: CancellationToken::new(),
        updates: None,
        nested_depth: depth,
    }
}

struct ReentrantExecutor {
    hook: Arc<OnceLock<Arc<dyn Hook>>>,
    nested_tool: Arc<OnceLock<Arc<dyn Tool>>>,
}

#[async_trait]
impl NestedToolExecutor for ReentrantExecutor {
    async fn execute_tool(
        &self,
        extension_id: &str,
        _generation: Generation,
        request: NestedToolRequest,
    ) -> Result<ToolResult, LoomError> {
        assert_eq!(extension_id, "ext");
        let hook = self.hook.get().expect("hook installed").clone();
        let mut call = hook_payload(
            &request.tool_name,
            "nested-call-1",
            request.arguments.clone(),
        );
        hook.before_tool_call_typed(&mut call).await?;
        let tool = self
            .nested_tool
            .get()
            .expect("nested Lua tool installed")
            .clone();
        let result = tool
            .execute(
                call.arguments,
                reentrant_tool_ctx("nested-call-1", &call.tool_name, request.depth),
            )
            .await;
        Ok(result)
    }
}

const REENTRANT_SCRIPT: &str = r#"
hook_events = {}
loom.on("before_tool_call", function(ev)
  table.insert(hook_events, {
    tool_name = ev.tool_name,
    call_id = ev.call_id,
    tool_call_id = ev.tool_call_id,
    origin = ev.origin,
    exposure = ev.exposure,
  })
  return nil
end)
loom.register_tool{
  name = "inner_lua",
  execute = function(args, ctx)
    return {
      content = "inner:" .. tostring(args.value),
      structured_output = { doubled = args.value * 2 },
    }
  end,
}
loom.register_tool{
  name = "outer_bridge",
  execute = function(args, ctx)
    local res = ctx.execute_tool("inner_lua", { value = args.value })
    return {
      text = res.content[1].text,
      doubled = res.structured_output.doubled,
      is_error = res.is_error,
    }
  end,
}
loom.register_tool{
  name = "dump_hook_events",
  execute = function() return hook_events end,
}
"#;

#[tokio::test]
async fn nested_tool_reentrant_hook_and_tool_callbacks_do_not_deadlock() {
    let hook_slot = Arc::new(OnceLock::new());
    let tool_slot = Arc::new(OnceLock::new());
    let executor = Arc::new(ReentrantExecutor {
        hook: Arc::clone(&hook_slot),
        nested_tool: Arc::clone(&tool_slot),
    });
    let (_dir, host) = host_with_script(
        REENTRANT_SCRIPT,
        Some(executor as Arc<dyn NestedToolExecutor>),
    );
    let set = host.current();
    assert!(set.load_errors().is_empty(), "{:?}", set.load_errors());
    let tools = set.tools();
    let hook = set.hooks().into_iter().next().expect("hook registered");
    assert!(hook_slot.set(hook).is_ok());
    let inner = tools
        .iter()
        .find(|tool| tool.name() == "inner_lua")
        .unwrap()
        .clone();
    assert!(tool_slot.set(inner).is_ok());
    let outer = tools
        .iter()
        .find(|tool| tool.name() == "outer_bridge")
        .unwrap()
        .clone();

    let result = tokio::time::timeout(
        Duration::from_secs(10),
        outer.execute(
            json!({"value": 21}),
            tool_ctx("outer_bridge", CancellationToken::new(), 0),
        ),
    )
    .await
    .expect("nested tool call deadlocked behind the Lua actor");
    assert!(!result.is_error, "{}", text_of(&result));
    let output: Value = serde_json::from_str(&text_of(&result)).unwrap();
    assert_eq!(
        output,
        json!({"text": "inner:21", "doubled": 42, "is_error": false})
    );

    let dump = tools
        .iter()
        .find(|tool| tool.name() == "dump_hook_events")
        .unwrap()
        .clone();
    let events = dump
        .execute(
            json!({}),
            tool_ctx("dump_hook_events", CancellationToken::new(), 0),
        )
        .await;
    assert!(!events.is_error, "{}", text_of(&events));
    let events: Value = serde_json::from_str(&text_of(&events)).unwrap();
    assert_eq!(
        events,
        json!([{
            "tool_name": "inner_lua",
            "call_id": "nested-call-1",
            "tool_call_id": "nested-call-1",
            "origin": "extension:ext",
            "exposure": "direct",
        }])
    );
}

#[tokio::test]
async fn execute_tool_is_available_on_hook_and_command_contexts() {
    let recording = RecordingExecutor::new(ToolResult {
        content: vec![ContentBlock::text("audited")],
        is_error: false,
        error: None,
        structured_output: Some(json!({"answer": 7})),
    });
    let (_dir, host) = host_with_script(
        r#"
hook_result = nil
loom.on("before_tool_call", function(ev, ctx)
  if ev.tool_name == "trigger" then
    local res = ctx.execute_tool("audit_tool", { event = ev.tool_name })
    hook_result = { text = res.content[1].text, answer = res.structured_output.answer }
  end
  return nil
end)
loom.register_tool{
  name = "dump_hook",
  execute = function() return hook_result end,
}
loom.register_command{
  name = "nested_cmd",
  execute = function(args, ctx)
    local res = ctx.execute_tool("cmd_tool", { arg = args })
    return res.content[1].text .. ":" .. args
  end,
}
"#,
        Some(recording.clone() as Arc<dyn NestedToolExecutor>),
    );
    let set = host.current();
    assert!(set.load_errors().is_empty(), "{:?}", set.load_errors());
    let mut registry = HookRegistry::new();
    for hook in set.hooks() {
        registry.add(hook);
    }
    let mut call = hook_payload("trigger", "hook-call", json!({"x": 1}));
    let decision = registry.before_tool_call_typed(&mut call).await.unwrap();
    assert_eq!(decision, HookDecision::Continue);

    let dump = set
        .tools()
        .into_iter()
        .find(|tool| tool.name() == "dump_hook")
        .unwrap();
    let result = dump
        .execute(
            json!({}),
            tool_ctx("dump_hook", CancellationToken::new(), 0),
        )
        .await;
    assert!(!result.is_error, "{}", text_of(&result));
    let output: Value = serde_json::from_str(&text_of(&result)).unwrap();
    assert_eq!(output, json!({"text": "audited", "answer": 7}));

    let command_output = set.run_command("nested_cmd", "hi").await.unwrap();
    assert_eq!(command_output.as_deref(), Some("audited:hi"));

    let requests = recording.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].tool_name, "audit_tool");
    assert_eq!(requests[0].arguments, json!({"event": "trigger"}));
    assert_eq!(requests[0].parent_call_id, None);
    assert_eq!(requests[0].depth, 1);
    assert_eq!(requests[1].tool_name, "cmd_tool");
    assert_eq!(requests[1].arguments, json!({"arg": "hi"}));
    assert_eq!(requests[1].parent_call_id, None);
    assert_eq!(requests[1].depth, 1);
}

struct StreamingProviderExecutor {
    provider: Arc<OnceLock<Arc<dyn ModelProvider>>>,
}

#[async_trait]
impl NestedToolExecutor for StreamingProviderExecutor {
    async fn execute_tool(
        &self,
        _extension_id: &str,
        _generation: Generation,
        _request: NestedToolRequest,
    ) -> Result<ToolResult, LoomError> {
        let provider = self.provider.get().expect("provider installed").clone();
        let mut stream = provider.stream(ModelRequest {
            model: "stream-model".to_string(),
            system: None,
            messages: vec![Message::user("hi")],
            tools: Vec::new(),
            params: ModelParams::default(),
            cancel: CancellationToken::new(),
        });
        let event = stream
            .next()
            .await
            .expect("stream should emit a terminal error event");
        let text = match event {
            ModelEvent::Error(error) => format!("error:{}", error.message),
            other => panic!("expected error event, got {other:?}"),
        };
        Ok(ToolResult::text(text))
    }
}

#[tokio::test]
async fn provider_streams_are_rejected_during_nested_tool_execution() {
    let provider_slot = Arc::new(OnceLock::new());
    let executor = Arc::new(StreamingProviderExecutor {
        provider: Arc::clone(&provider_slot),
    });
    let (_dir, host) = host_with_script(
        r#"
loom.register_provider{
  name = "blocked",
  stream = function(request)
    return {
      { type = "message", role = "assistant", content = { { type = "text", text = "ok" } } },
    }
  end,
}
loom.register_tool{
  name = "outer_stream",
  execute = function(args, ctx)
    local res = ctx.execute_tool("nested", {})
    return res.content[1].text
  end,
}
"#,
        Some(executor as Arc<dyn NestedToolExecutor>),
    );
    let set = host.current();
    assert!(set.load_errors().is_empty(), "{:?}", set.load_errors());
    let provider = set
        .providers()
        .into_iter()
        .find(|(name, _)| name == "blocked")
        .map(|(_, provider)| provider)
        .expect("blocked provider");
    assert!(provider_slot.set(provider).is_ok());
    let outer = set
        .tools()
        .into_iter()
        .find(|tool| tool.name() == "outer_stream")
        .unwrap();
    let result = tokio::time::timeout(
        Duration::from_secs(10),
        outer.execute(
            json!({}),
            tool_ctx("outer_stream", CancellationToken::new(), 0),
        ),
    )
    .await
    .expect("nested provider rejection deadlocked");
    assert!(!result.is_error, "{}", text_of(&result));
    let text = text_of(&result);
    assert!(
        text.contains("provider stream unsupported during nested tool execution"),
        "{text}"
    );
}
