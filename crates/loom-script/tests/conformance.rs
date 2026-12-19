//! Conformance checks for Lua extension secondary-development surfaces:
//! reload generations, scoped child attribution, mock UI broker, in-memory
//! session persistence, scripted model jobs, and protocol capability parsing.

use loom_layout::WorkspaceLayout;
use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use futures::StreamExt;
use loom_core::{
    CancellationToken, ContentBlock, LoomError, Message, ModelEvent, ModelParams, ModelProvider,
    ModelRequest, Tool, ToolCallContext, ToolCallNext, ToolContext, ToolResult,
};
use loom_ext::{
    AgentKind, BackgroundWorkSummary, EntrySink, ExecutionScope, ExtensionStateLevel,
    ExtensionStateStatus, ExtensionUiAction, ExtensionUiResponse, Generation, InputVisibility,
    JobInfo, JobStatus, ModelCompleteRequest, ModelJobSink, RuntimeInputRequest, RuntimeInputSink,
};
use loom_protocol::{
    InitializeParams, PROTOCOL_VERSION, UiSlot, methods, parse_client_ui_capabilities,
};
use loom_script::{ExtensionHost, ExtensionOptions, ExtensionSet};
use loom_session::entry::{
    EntryKind, ExtensionInputVisibility, ExtensionStateLevel as SessionStateLevel,
    ExtensionStateStatus as SessionStateStatus,
};
use loom_session::store::SessionStore;
use loom_testing::{MemorySessionStore, MockUiBroker, MockUiCall, ScriptedProvider};
use serde_json::{Value, json};

fn write_script(workspace: &Path, name: &str, source: &str) {
    let dir = workspace.join(".loom").join("extensions");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(name), source).unwrap();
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

async fn run_named_tool(set: &ExtensionSet, name: &str, args: Value) -> String {
    let tool: Arc<dyn Tool> = set
        .tools()
        .into_iter()
        .find(|tool| tool.name() == name)
        .unwrap_or_else(|| panic!("missing tool {name}"));
    let result = tool.execute(args, tool_ctx(name)).await;
    assert!(!result.is_error, "{}", text_of(&result));
    text_of(&result)
}

fn child_scope() -> ExecutionScope {
    ExecutionScope {
        session_id: "child-session".to_string(),
        agent_id: "child-agent".to_string(),
        parent_session_id: Some("parent-child".to_string()),
        agent_kind: AgentKind::Subagent,
        model: Some("child-model".to_string()),
        trigger: Some("subagent".to_string()),
        background_work: BackgroundWorkSummary {
            active: 2,
            queued: 1,
        },
        host: BTreeMap::from([
            ("permission_mode".to_string(), json!("ask")),
            ("plan_mode".to_string(), json!(true)),
        ]),
    }
}

#[tokio::test]
async fn script_generation_reload_leaves_old_tool_stale() {
    let dir = tempfile::tempdir().unwrap();
    write_script(
        dir.path(),
        "ext.lua",
        r#"
loom.register_tool{
  name = "version",
  execute = function(args, ctx)
    if args.stale then
      local ok, err = pcall(function()
        loom.register_command{ name = "late", execute = function() return "late" end }
      end)
      if ok then return "unexpected success" end
      return tostring(err)
    end
    return "v1"
  end,
}
"#,
    );
    let host = ExtensionHost::load_with_layout(
        WorkspaceLayout::new(dir.path(), ".loom"),
        ExtensionOptions::default().with_workspace_trusted(true),
    );
    let set_v1 = host.current();
    assert!(
        set_v1.load_errors().is_empty(),
        "{:?}",
        set_v1.load_errors()
    );
    assert_eq!(set_v1.generation(), 1);
    let old_tool = set_v1
        .tools()
        .into_iter()
        .find(|tool| tool.name() == "version")
        .expect("v1 version tool");
    assert_eq!(
        text_of(&old_tool.execute(json!({}), tool_ctx("version")).await),
        "v1"
    );

    write_script(
        dir.path(),
        "ext.lua",
        r#"
loom.register_tool{
  name = "version",
  execute = function() return "v2" end,
}
"#,
    );
    assert!(host.reload_if_changed());
    let set_v2 = host.current();
    assert_eq!(set_v2.generation(), 2);
    assert!(
        set_v2.load_errors().is_empty(),
        "{:?}",
        set_v2.load_errors()
    );

    let stale = text_of(
        &old_tool
            .execute(json!({ "stale": true }), tool_ctx("version"))
            .await,
    );
    assert!(
        stale.contains("stale extension generation"),
        "expected stale error, got {stale}"
    );
    assert!(!stale.contains("unexpected success"), "{stale}");
    assert_eq!(run_named_tool(&set_v2, "version", json!({})).await, "v2");
    assert_eq!(set_v1.generation(), 1);
    assert!(set_v1.tools().len() == 1, "old snapshot remains readable");
}

#[tokio::test]
async fn script_child_scope_reaches_tools_hooks_middleware_and_commands() {
    let dir = tempfile::tempdir().unwrap();
    write_script(
        dir.path(),
        "ext.lua",
        r#"
seen_hook = ""
seen_mw = ""
loom.register_tool{
  name = "who",
  execute = function(args, ctx)
    return table.concat({
      tostring(ctx.session_id),
      tostring(ctx.agent_id),
      tostring(ctx.parent_session_id),
      tostring(ctx.agent_kind),
      tostring(ctx.model),
      tostring(ctx.scope and ctx.scope.host and ctx.scope.host.permission_mode),
      tostring(ctx.scope and ctx.scope.host and ctx.scope.host.plan_mode),
      tostring(ctx.trigger),
      tostring(ctx.background_work.active),
      tostring(ctx.background_work.queued),
      tostring(ctx.scope and ctx.scope.session_id),
    }, "|")
  end,
}
loom.register_tool{
  name = "seen",
  execute = function() return seen_hook .. "||" .. seen_mw end,
}
loom.register_command{
  name = "who_cmd",
  execute = function(args, ctx)
    return table.concat({
      tostring(ctx.session_id),
      tostring(ctx.agent_id),
      tostring(ctx.parent_session_id),
      tostring(ctx.agent_kind),
    }, "|")
  end,
}
loom.on("before_tool_call", function(ev, ctx)
  seen_hook = table.concat({
    tostring(ctx.session_id),
    tostring(ctx.agent_id),
    tostring(ctx.parent_session_id),
    tostring(ctx.agent_kind),
    tostring(ctx.scope and ctx.scope.host and ctx.scope.host.plan_mode),
    tostring(ctx.scope and ctx.scope.agent_id),
  }, ":")
end)
loom.register_middleware{
  name = "mw",
  tool_call = function(ev, ctx)
    seen_mw = tostring(ctx.session_id) .. ":" .. tostring(ctx.agent_id)
  end,
}
"#,
    );
    let host = ExtensionHost::load_with_layout(
        WorkspaceLayout::new(dir.path(), ".loom"),
        ExtensionOptions::default().with_workspace_trusted(true),
    );
    let set = host.current();
    assert!(set.load_errors().is_empty(), "{:?}", set.load_errors());

    let scoped = set.scoped(child_scope());
    let scoped_tools = scoped.tools();
    let result = scoped_tools
        .iter()
        .find(|tool| tool.name() == "who")
        .expect("who tool")
        .execute(json!({}), tool_ctx("who"))
        .await;
    assert!(!result.is_error, "{}", text_of(&result));
    assert_eq!(
        text_of(&result),
        "child-session|child-agent|parent-child|subagent|child-model|ask|true|subagent|2|1|child-session"
    );

    let mut call = ToolCallContext {
        call_id: "call-1".to_string(),
        tool_name: "who".to_string(),
        arguments: json!({}),
        cancel: CancellationToken::new(),
    };
    for hook in scoped.hooks() {
        hook.before_tool_call(&mut call).await.unwrap();
    }
    for middleware in scoped.middlewares() {
        let next: ToolCallNext = Box::new(|_call| Box::pin(async { ToolResult::text("ok") }));
        let _ = middleware.tool_call(call.clone(), next).await;
    }
    let seen = scoped_tools
        .iter()
        .find(|tool| tool.name() == "seen")
        .expect("seen tool")
        .execute(json!({}), tool_ctx("seen"))
        .await;
    assert!(!seen.is_error, "{}", text_of(&seen));
    assert_eq!(
        text_of(&seen),
        "child-session:child-agent:parent-child:subagent:true:child-agent||child-session:child-agent"
    );
    assert_eq!(
        set.run_command_scoped("who_cmd", "", child_scope())
            .await
            .unwrap()
            .as_deref(),
        Some("child-session|child-agent|parent-child|subagent")
    );
}

#[tokio::test]
async fn script_ui_commands_use_mock_ui_broker() {
    let dir = tempfile::tempdir().unwrap();
    write_script(
        dir.path(),
        "ext.lua",
        r#"
loom.register_command{
  name = "confirm",
  execute = function(args, ctx)
    local response = ctx.request_ui{
      title = "Confirm",
      body = { { type = "confirm", id = "ok", label = "Proceed?" } },
    }
    return response.action .. "|" .. tostring(response.values.ok)
  end,
}
loom.register_command{
  name = "show_only",
  execute = function(args, ctx)
    local handle = ctx.show_ui{
      title = "Notice",
      body = { { type = "text", text = "hello" } },
    }
    return handle.request_id .. "|" .. tostring(handle.generation)
  end,
}
"#,
    );
    let broker = MockUiBroker::new();
    broker.push_response(ExtensionUiResponse {
        action: ExtensionUiAction::Submitted,
        values: BTreeMap::from([("ok".to_string(), json!(true))]),
    });
    let host = ExtensionHost::load_with_layout(
        WorkspaceLayout::new(dir.path(), ".loom"),
        ExtensionOptions::default()
            .with_ui_broker(Arc::new(broker.clone()))
            .with_workspace_trusted(true),
    );
    let set = host.current();
    assert!(set.load_errors().is_empty(), "{:?}", set.load_errors());

    assert_eq!(
        set.run_command("confirm", "").await.unwrap().as_deref(),
        Some("submitted|true")
    );
    assert_eq!(
        set.run_command("show_only", "").await.unwrap().as_deref(),
        Some("ui-2|1")
    );
    let calls = broker.calls();
    assert_eq!(calls.len(), 3, "{calls:?}");
    assert!(matches!(calls[0], MockUiCall::Show(_)));
    assert!(matches!(calls[1], MockUiCall::Wait(_)));
    assert!(matches!(calls[2], MockUiCall::Show(_)));
    let handles = broker.handles();
    assert_eq!(handles.len(), 2);
    assert_eq!(handles[0].request_id, "ui-1");
    assert_eq!(handles[0].extension, "ext");
    let document = broker.document(&handles[0]).unwrap();
    assert_eq!(document.title.as_deref(), Some("Confirm"));
    assert_eq!(document.body.len(), 1);
    assert_eq!(
        broker.documents().get("ui-2").unwrap().title.as_deref(),
        Some("Notice")
    );
    assert!(set.take_runtime_errors().is_empty());
}

fn to_session_level(level: ExtensionStateLevel) -> SessionStateLevel {
    match level {
        ExtensionStateLevel::Info => SessionStateLevel::Info,
        ExtensionStateLevel::Warning => SessionStateLevel::Warning,
        ExtensionStateLevel::Error => SessionStateLevel::Error,
        ExtensionStateLevel::Success => SessionStateLevel::Success,
    }
}

#[derive(Clone)]
struct SessionBridgeSink {
    store: MemorySessionStore,
    session_id: String,
    owners: Arc<Mutex<HashMap<String, String>>>,
}

impl SessionBridgeSink {
    fn new(store: MemorySessionStore, session_id: &str) -> Self {
        Self {
            store,
            session_id: session_id.to_string(),
            owners: Arc::new(Mutex::new(HashMap::new())),
        }
    }
}

impl EntrySink for SessionBridgeSink {
    fn append_entry(&self, namespace: &str, data: Value) -> Result<String, LoomError> {
        self.append_extension_entry("legacy", namespace, data)
    }

    fn append_extension_entry(
        &self,
        extension: &str,
        namespace: &str,
        data: Value,
    ) -> Result<String, LoomError> {
        let entry = self.store.append(
            &self.session_id,
            EntryKind::Custom {
                data,
                namespace: Some(namespace.to_string()),
            },
        )?;
        self.owners
            .lock()
            .unwrap()
            .insert(entry.id.clone(), extension.to_string());
        Ok(entry.id)
    }

    fn append_state(
        &self,
        extension: &str,
        key: &str,
        value: Value,
        status: Option<ExtensionStateStatus>,
    ) -> Result<String, LoomError> {
        let status = status.map(|status| SessionStateStatus {
            text: status.text,
            level: to_session_level(status.level),
        });
        let entry = self.store.append(
            &self.session_id,
            EntryKind::ExtensionState {
                extension: extension.to_string(),
                key: key.to_string(),
                value,
                status,
            },
        )?;
        Ok(entry.id)
    }
}

impl RuntimeInputSink for SessionBridgeSink {
    fn request_input(
        &self,
        extension_id: &str,
        _generation: Generation,
        request: RuntimeInputRequest,
    ) -> Result<String, LoomError> {
        let visibility = match request.visibility {
            InputVisibility::User => ExtensionInputVisibility::User,
            InputVisibility::ModelOnly => ExtensionInputVisibility::ModelOnly,
        };
        let entry = self.store.append(
            &self.session_id,
            EntryKind::ExtensionInput {
                extension: extension_id.to_string(),
                source: request.source,
                trigger: request.trigger,
                visibility,
                idempotency_key: request.idempotency_key,
                message: request.input.to_user_message(),
            },
        )?;
        Ok(entry.id)
    }
}

#[tokio::test]
async fn script_memory_session_bridge_persists_entries_state_and_input() {
    let dir = tempfile::tempdir().unwrap();
    write_script(
        dir.path(),
        "ext.lua",
        r#"
loom.register_tool{
  name = "persist",
  execute = function(args, ctx)
    local custom = loom.append_entry{
      namespace = "notes",
      data = { text = "memo" },
    }
    local state = loom.set_state{
      key = "goal",
      value = { step = 2 },
      status = { text = "running", level = "warning" },
    }
    local input = ctx.request_input{
      trigger = "goal",
      delivery = "queue",
      visibility = "model_only",
      idempotency_key = "key-1",
      input = "continue",
    }
    return custom .. "|" .. state .. "|" .. input
  end,
}
"#,
    );
    let store = MemorySessionStore::new();
    let session = store.create().unwrap();
    let sink = SessionBridgeSink::new(store.clone(), &session.id);
    let host = ExtensionHost::load_with_layout(
        WorkspaceLayout::new(dir.path(), ".loom"),
        ExtensionOptions::default()
            .with_entry_sink(Arc::new(sink.clone()))
            .with_input_sink(Arc::new(sink))
            .with_workspace_trusted(true),
    );
    let set = host.current();
    assert!(set.load_errors().is_empty(), "{:?}", set.load_errors());
    assert_eq!(
        run_named_tool(&set, "persist", json!({})).await,
        "entry-1|entry-2|entry-3"
    );
    let entries = store.entries(&session.id).unwrap();
    assert_eq!(entries.len(), 3);
    match &entries[0].kind {
        EntryKind::Custom { data, namespace } => {
            assert_eq!(namespace.as_deref(), Some("notes"));
            assert_eq!(data, &json!({ "text": "memo" }));
        }
        other => panic!("expected custom entry, got {other:?}"),
    }
    match &entries[1].kind {
        EntryKind::ExtensionState {
            extension,
            key,
            value,
            status,
        } => {
            assert_eq!(extension, "ext");
            assert_eq!(key, "goal");
            assert_eq!(value, &json!({ "step": 2 }));
            let status = status.as_ref().unwrap();
            assert_eq!(status.text, "running");
            assert_eq!(status.level, SessionStateLevel::Warning);
        }
        other => panic!("expected state entry, got {other:?}"),
    }
    match &entries[2].kind {
        EntryKind::ExtensionInput {
            extension,
            source,
            trigger,
            visibility,
            idempotency_key,
            message,
        } => {
            assert_eq!(extension, "ext");
            assert_eq!(source, "extension:ext");
            assert_eq!(trigger, "goal");
            assert_eq!(*visibility, ExtensionInputVisibility::ModelOnly);
            assert_eq!(idempotency_key, "key-1");
            assert_eq!(message, &Message::user("continue"));
        }
        other => panic!("expected input entry, got {other:?}"),
    }
}

struct ProviderJobSink {
    provider: Arc<ScriptedProvider>,
    requests: Mutex<Vec<ModelCompleteRequest>>,
    jobs: Mutex<BTreeMap<String, JobInfo>>,
    next: AtomicUsize,
}

impl ProviderJobSink {
    fn new(provider: Arc<ScriptedProvider>) -> Self {
        Self {
            provider,
            requests: Mutex::new(Vec::new()),
            jobs: Mutex::new(BTreeMap::new()),
            next: AtomicUsize::new(0),
        }
    }
}

impl ModelJobSink for ProviderJobSink {
    fn submit_model_complete(
        &self,
        extension_id: &str,
        generation: Generation,
        request: ModelCompleteRequest,
    ) -> Result<String, LoomError> {
        let index = self.next.fetch_add(1, Ordering::SeqCst) + 1;
        let job_id = format!("job-{index}");
        self.requests.lock().unwrap().push(request.clone());
        let model_request = ModelRequest {
            model: "scripted".to_string(),
            system: request.system.clone(),
            messages: request.messages.clone(),
            tools: Vec::new(),
            params: ModelParams {
                max_tokens: request.max_tokens,
                ..Default::default()
            },
            cancel: CancellationToken::new(),
        };
        let provider = Arc::clone(&self.provider);
        let events = futures::executor::block_on(async move {
            provider.stream(model_request).collect::<Vec<_>>().await
        });
        let mut result = None;
        let mut error = None;
        for event in events {
            match event {
                ModelEvent::Message(message) => result = Some(message),
                ModelEvent::Error(err) => error = Some(err),
                _ => {}
            }
        }
        let status = if result.is_some() {
            JobStatus::Completed
        } else {
            JobStatus::Failed
        };
        let job = JobInfo {
            job_id: job_id.clone(),
            extension_id: extension_id.to_string(),
            generation,
            session_id: "session-1".to_string(),
            branch: None,
            purpose: request.purpose,
            idempotency_key: request.idempotency_key,
            status,
            result,
            error,
        };
        self.jobs.lock().unwrap().insert(job_id.clone(), job);
        Ok(job_id)
    }

    fn cancel_job(
        &self,
        _extension_id: &str,
        _generation: Generation,
        _job_id: &str,
    ) -> Result<bool, LoomError> {
        Ok(false)
    }

    fn job_status(
        &self,
        _extension_id: &str,
        _generation: Generation,
        job_id: &str,
    ) -> Result<Option<JobInfo>, LoomError> {
        Ok(self.jobs.lock().unwrap().get(job_id).cloned())
    }

    fn list_jobs(
        &self,
        _extension_id: &str,
        _generation: Generation,
    ) -> Result<Vec<JobInfo>, LoomError> {
        Ok(self.jobs.lock().unwrap().values().cloned().collect())
    }
}

#[tokio::test]
async fn script_model_job_runs_through_scripted_provider() {
    let dir = tempfile::tempdir().unwrap();
    write_script(
        dir.path(),
        "ext.lua",
        r#"
loom.register_tool{
  name = "complete",
  execute = function(args, ctx)
    local id = loom.model.complete{
      purpose = "summary",
      system = "be brief",
      messages = { { role = "user", content = { { type = "text", text = "hi" } } } },
      max_tokens = 64,
      idempotency_key = "job-key",
    }
    local status = loom.jobs.status(id)
    return table.concat({
      id,
      tostring(status.status),
      tostring(status.purpose),
      tostring(status.result.content[1].text),
    }, "|")
  end,
}
"#,
    );
    let provider = Arc::new(ScriptedProvider::named(
        "scripted",
        vec![vec![ModelEvent::Message(Message::assistant_text(
            "summary result",
        ))]],
    ));
    let sink = Arc::new(ProviderJobSink::new(Arc::clone(&provider)));
    let host = ExtensionHost::load_with_layout(
        WorkspaceLayout::new(dir.path(), ".loom"),
        ExtensionOptions::default()
            .with_model_job_sink(sink.clone())
            .with_workspace_trusted(true),
    );
    let set = host.current();
    assert!(set.load_errors().is_empty(), "{:?}", set.load_errors());
    assert_eq!(
        run_named_tool(&set, "complete", json!({})).await,
        "job-1|completed|summary|summary result"
    );
    let recorded = sink.requests.lock().unwrap().clone();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].purpose, "summary");
    assert_eq!(recorded[0].system.as_deref(), Some("be brief"));
    assert_eq!(recorded[0].messages.len(), 1);
    assert_eq!(recorded[0].max_tokens, Some(64));
    assert_eq!(recorded[0].idempotency_key.as_deref(), Some("job-key"));
    let provider_requests = provider.requests();
    assert_eq!(provider_requests.len(), 1);
    assert_eq!(provider_requests[0].model, "scripted");
    assert_eq!(provider_requests[0].system.as_deref(), Some("be brief"));
    assert_eq!(provider_requests[0].messages, vec![Message::user("hi")]);
    assert_eq!(provider_requests[0].params.max_tokens, Some(64));
    assert_eq!(provider.remaining_responses(), 0);
    let job = sink.jobs.lock().unwrap().get("job-1").cloned().unwrap();
    assert_eq!(job.status, JobStatus::Completed);
    assert_eq!(job.result, Some(Message::assistant_text("summary result")));
    assert_eq!(job.extension_id, "ext");
    assert_eq!(job.generation, Generation::new(1));
}

#[test]
fn script_protocol_capability_negotiation_roundtrip() {
    let raw = json!({
        "client_info": { "name": "script-client", "version": "0.1.0" },
        "protocol_version": PROTOCOL_VERSION,
        "capabilities": {
            "extension_ui": {
                "slots": ["status", "render"],
                "rich_ui": true,
                "ui_resources": true
            }
        }
    });
    let params: InitializeParams = serde_json::from_value(raw).unwrap();
    assert_eq!(params.protocol_version, 1);
    assert_eq!(PROTOCOL_VERSION, 1);
    let caps = parse_client_ui_capabilities(params.capabilities.as_ref()).unwrap();
    assert!(caps.supports_slot(UiSlot::Status));
    assert!(caps.supports_render());
    assert!(caps.supports_resources());
    assert!(!caps.supports_slot(UiSlot::Widget));
    assert!(methods::ALL.contains(&"initialize"));
    assert!(methods::ALL.contains(&"session/prompt"));
    assert!(methods::ALL.contains(&"extension/ui/resolve"));
    assert_eq!(
        serde_json::to_value(&params).unwrap()["protocol_version"],
        json!(1)
    );
}
