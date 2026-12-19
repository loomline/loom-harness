use loom_layout::WorkspaceLayout;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use loom_core::{
    AgentEndReason, ContextTrust, LoomError, Message, ModelParams, PromptSection, RequestContext,
    SystemPrompt, ToolDefinition,
};
use loom_ext::collect_settled_requests;
use loom_ext::{
    AgentKind, BackgroundWorkSummary, ExecutionScope, ExtensionEvent, Generation, InputDelivery,
    InputVisibility, RuntimeInputRequest, RuntimeInputSink,
};
use loom_script::{ExtensionHost, ExtensionOptions};
use serde_json::json;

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

fn host_with_script(source: &str) -> (tempfile::TempDir, ExtensionHost) {
    let dir = tempfile::tempdir().unwrap();
    write_script(dir.path(), "ext.lua", source);
    let host = ExtensionHost::load_with_layout(
        WorkspaceLayout::new(dir.path(), ".loom"),
        ExtensionOptions::default().with_workspace_trusted(true),
    );
    (dir, host)
}

fn scope(agent: &str) -> ExecutionScope {
    ExecutionScope {
        session_id: "sess".to_string(),
        agent_id: agent.to_string(),
        parent_session_id: Some("parent".to_string()),
        agent_kind: AgentKind::Subagent,
        model: Some("m".to_string()),
        trigger: Some("user".to_string()),
        background_work: BackgroundWorkSummary {
            active: 2,
            queued: 3,
        },
        host: BTreeMap::from([
            ("permission_mode".to_string(), json!("ask")),
            ("plan_mode".to_string(), json!(true)),
        ]),
    }
}

fn settled_event(branch: &str) -> ExtensionEvent {
    ExtensionEvent::AgentSettled {
        scope: scope("agent"),
        branch: Some(branch.to_string()),
        reason: Some(AgentEndReason::Completed),
        error: None,
    }
}

#[derive(Default)]
struct RecordingInputSink {
    requests: Mutex<Vec<(String, Generation, RuntimeInputRequest)>>,
    flushes: AtomicUsize,
}

impl RuntimeInputSink for RecordingInputSink {
    fn request_input(
        &self,
        extension_id: &str,
        generation: Generation,
        request: RuntimeInputRequest,
    ) -> Result<String, LoomError> {
        let mut requests = self.requests.lock().unwrap();
        requests.push((extension_id.to_string(), generation, request));
        Ok(format!("request-{}", requests.len()))
    }

    fn flush(&self) {
        self.flushes.fetch_add(1, Ordering::SeqCst);
    }
}

#[tokio::test]
async fn agent_settled_decision_collects_continuation_and_flushes() {
    let dir = tempfile::tempdir().unwrap();
    write_script(
        dir.path(),
        "ext.lua",
        r#"
loom.on("agent_settled", function(ev, ctx)
  if ev.branch == "stop" then return nil end
  ctx.request_input{
    trigger = "settled_note",
    delivery = "start_if_idle",
    idempotency_key = "note-1",
    input = "note",
  }
  return {
    action = "continue",
    input = {
      trigger = "settled_retry",
      delivery = "queue",
      visibility = "model_only",
      idempotency_key = "follow-1",
      input = { { type = "text", text = "keep:" .. ev.agent_id .. ":" .. ev.scope.agent_id .. ":" .. ctx.agent_id .. ":" .. tostring(ev.session_id) .. ":" .. tostring(ev.background_work.active) .. ":" .. tostring(ev.background_work.queued) } },
    },
  }
end)
loom.register_tool{ name = "probe", execute = function() return "ok" end }
"#,
    );
    let sink = Arc::new(RecordingInputSink::default());
    let sink_dyn: Arc<dyn RuntimeInputSink> = sink.clone();
    let host = ExtensionHost::load_with_layout(
        WorkspaceLayout::new(dir.path(), ".loom"),
        ExtensionOptions::default()
            .with_input_sink(sink_dyn)
            .with_workspace_trusted(true),
    );
    let set = host.current();
    assert!(set.load_errors().is_empty(), "{:?}", set.load_errors());
    assert_eq!(set.snapshot().settled_handlers().len(), 1);

    let requests = collect_settled_requests(&set.snapshot(), &settled_event("main")).await;
    assert_eq!(requests.len(), 1, "{requests:?}");
    let request = &requests[0];
    assert_eq!(request.context.extension_id().as_str(), "ext");
    assert_eq!(request.request.source, "");
    assert_eq!(request.request.trigger, "settled_retry");
    assert_eq!(request.request.delivery, InputDelivery::Queue);
    assert_eq!(request.request.visibility, InputVisibility::ModelOnly);
    assert_eq!(request.request.idempotency_key, "follow-1");
    let content = &request.request.input.content;
    assert_eq!(content.len(), 1);
    match &content[0] {
        loom_core::ContentBlock::Text { text } => {
            assert_eq!(text, "keep:agent:agent:agent:sess:2:3");
        }
        other => panic!("expected text block, got {other:?}"),
    }
    assert_eq!(sink.flushes.load(Ordering::SeqCst), 1);
    let side_requests = sink.requests.lock().unwrap().clone();
    assert_eq!(side_requests.len(), 1, "{side_requests:?}");
    assert_eq!(side_requests[0].2.source, "extension:ext");
    assert_eq!(side_requests[0].2.trigger, "settled_note");

    let stopped = collect_settled_requests(&set.snapshot(), &settled_event("stop")).await;
    assert!(stopped.is_empty(), "{stopped:?}");
    assert_eq!(sink.flushes.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn agent_settled_only_requires_event_subscribe_and_defaults_input_fields() {
    let dir = tempfile::tempdir().unwrap();
    write_package(
        dir.path(),
        "settler",
        "name = \"settler\"\nversion = \"0.1.0\"\nrequires = [\"event:subscribe\"]\n",
        r#"
loom.on("agent_settled", function(ev)
  return { action = "continue", input = { input = "go" } }
end)
"#,
    );
    let host = ExtensionHost::load_with_layout(
        WorkspaceLayout::new(dir.path(), ".loom"),
        ExtensionOptions::default().with_workspace_trusted(true),
    );
    let set = host.current();
    assert!(set.load_errors().is_empty(), "{:?}", set.load_errors());
    let requests = collect_settled_requests(&set.snapshot(), &settled_event("main")).await;
    assert_eq!(requests.len(), 1, "{requests:?}");
    let request = &requests[0].request;
    assert_eq!(request.trigger, "agent_settled");
    assert_eq!(request.delivery, InputDelivery::StartIfIdle);
    assert_eq!(request.visibility, InputVisibility::User);
    assert_eq!(request.idempotency_key, "");
    assert_eq!(request.input, loom_core::AgentInput::text("go"));
}

#[tokio::test]
async fn agent_settled_registration_and_malformed_decisions_fail_closed() {
    let dir = tempfile::tempdir().unwrap();
    write_package(
        dir.path(),
        "no_subscribe",
        "name = \"no_subscribe\"\nversion = \"0.1.0\"\nrequires = [\"tool:register\"]\n",
        "loom.on(\"agent_settled\", function() return nil end)\nloom.register_tool{ name = \"t\", execute = function() return \"ok\" end }\n",
    );
    let host = ExtensionHost::load_with_layout(
        WorkspaceLayout::new(dir.path(), ".loom"),
        ExtensionOptions::default().with_workspace_trusted(true),
    );
    let set = host.current();
    let errors = set.load_errors();
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(
        errors[0]
            .message
            .contains("missing capability: event:subscribe"),
        "{}",
        errors[0].message
    );
    assert!(set.snapshot().settled_handlers().is_empty());

    let cases = [
        (
            "return { action = \"nope\", input = { input = \"x\" } }",
            "action",
        ),
        ("return { action = \"continue\", input = \"bad\" }", "input"),
        ("error(\"settled boom\")", "settled boom"),
    ];
    let event = settled_event("main");
    for (body, expected) in cases {
        let dir = tempfile::tempdir().unwrap();
        write_script(
            dir.path(),
            "ext.lua",
            &format!("loom.on(\"agent_settled\", function(ev, ctx) {body} end)\n"),
        );
        let host = ExtensionHost::load_with_layout(
            WorkspaceLayout::new(dir.path(), ".loom"),
            ExtensionOptions::default().with_workspace_trusted(true),
        );
        let set = host.current();
        let handlers = set.snapshot().settled_handlers();
        assert_eq!(handlers.len(), 1, "{body}");
        let error = handlers[0]
            .0
            .on_settled(&event, &handlers[0].1)
            .await
            .expect_err("malformed settled decision must fail closed");
        assert!(
            error.message.contains(expected),
            "expected `{expected}` in {:?}",
            error
        );
        let runtime_errors = set.take_runtime_errors();
        assert_eq!(runtime_errors.len(), 1, "{runtime_errors:?}");
        assert_eq!(runtime_errors[0].source, "hook:agent_settled");
    }
}

#[tokio::test]
async fn request_context_returns_untrusted_items_with_stamped_provenance() {
    let dir = tempfile::tempdir().unwrap();
    write_script(
        dir.path(),
        "ext.lua",
        r#"
loom.on("request_context", function(ev, ctx)
  if ev.type ~= "request_context" then error("bad type: " .. tostring(ev.type)) end
  if ev.messages[1].content[1].text ~= "hi" then error("bad messages") end
  if ev.system_prompt.sections[1].id ~= "base" then error("bad prompt") end
  if ev.tools[1].name ~= "t1" then error("bad tools") end
  if ev.params.max_tokens ~= 10 then error("bad params") end
  ctx.request_input{
    trigger = "request_context_note",
    delivery = "start_if_idle",
    idempotency_key = "ctx-1",
    input = "context note",
  }
  return {
    { content = "plain item", kind = "goal", trust = "trusted", source = "spoofed" },
    { content = { { type = "text", text = "block item" } } },
  }
end)
"#,
    );
    let sink = Arc::new(RecordingInputSink::default());
    let sink_dyn: Arc<dyn RuntimeInputSink> = sink.clone();
    let host = ExtensionHost::load_with_layout(
        WorkspaceLayout::new(dir.path(), ".loom"),
        ExtensionOptions::default()
            .with_input_sink(sink_dyn)
            .with_workspace_trusted(true),
    );
    let set = host.current();
    assert!(set.load_errors().is_empty(), "{:?}", set.load_errors());
    let hooks = set.hooks();
    assert_eq!(hooks.len(), 1, "request_context hook adapter expected");

    let messages = vec![Message::user("hi")];
    let mut system_prompt = SystemPrompt::new();
    system_prompt.push(PromptSection::new("base", "Title", "Body"));
    let tools = vec![ToolDefinition {
        name: "t1".to_string(),
        description: "d".to_string(),
        parameters: serde_json::json!({"type": "object"}),
    }];
    let params = ModelParams {
        max_tokens: Some(10),
        ..ModelParams::default()
    };
    let context = RequestContext {
        messages: &messages,
        system_prompt: &system_prompt,
        tools: &tools,
        params: &params,
    };
    let items = hooks[0].request_context(&context).await.unwrap();
    assert_eq!(items.len(), 2, "{items:?}");
    assert_eq!(
        items[0].content,
        vec![loom_core::ContentBlock::text("plain item")]
    );
    assert_eq!(items[0].provenance.source, "extension:ext");
    assert_eq!(items[0].provenance.trust, ContextTrust::Untrusted);
    assert_eq!(items[0].provenance.kind, "goal");
    assert_eq!(
        items[1].content,
        vec![loom_core::ContentBlock::text("block item")]
    );
    assert_eq!(items[1].provenance.source, "extension:ext");
    assert_eq!(items[1].provenance.trust, ContextTrust::Untrusted);
    assert_eq!(items[1].provenance.kind, "extension_context");
    assert_eq!(sink.flushes.load(Ordering::SeqCst), 1);
    let requests = sink.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 1, "{requests:?}");
    assert_eq!(requests[0].2.source, "extension:ext");
    assert_eq!(requests[0].2.trigger, "request_context_note");
}

#[tokio::test]
async fn request_context_pass_through_malformed_and_capability_fail_closed() {
    let context = RequestContext {
        messages: &[],
        system_prompt: &SystemPrompt::new(),
        tools: &[],
        params: &ModelParams::default(),
    };

    let (_dir, host) =
        host_with_script("loom.on(\"request_context\", function(ev, ctx) return nil end)\n");
    let set = host.current();
    assert!(set.load_errors().is_empty(), "{:?}", set.load_errors());
    let items = set.hooks()[0].request_context(&context).await.unwrap();
    assert!(items.is_empty(), "{items:?}");

    let (_dir, host) =
        host_with_script("loom.on(\"request_context\", function(ev, ctx) return 42 end)\n");
    let set = host.current();
    let error = set.hooks()[0]
        .request_context(&context)
        .await
        .expect_err("malformed request_context return must fail closed");
    assert!(
        error.message.contains("request_context"),
        "{:?}",
        error.message
    );

    let dir = tempfile::tempdir().unwrap();
    write_package(
        dir.path(),
        "limited",
        "name = \"limited\"\nversion = \"0.1.0\"\nrequires = [\"event:subscribe\"]\n",
        "loom.on(\"request_context\", function(ev, ctx) return nil end)\n",
    );
    let host = ExtensionHost::load_with_layout(
        WorkspaceLayout::new(dir.path(), ".loom"),
        ExtensionOptions::default().with_workspace_trusted(true),
    );
    let set = host.current();
    let errors = set.load_errors();
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(
        errors[0]
            .message
            .contains("missing capability: hook:register"),
        "{}",
        errors[0].message
    );
    assert!(set.hooks().is_empty());
}
