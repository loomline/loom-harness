use loom_layout::WorkspaceLayout;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use loom_core::{
    AgentInput, CancellationToken, ContentBlock, HookDecision, LoomError, Message, Tool,
    ToolCallContext, ToolContext,
};
use loom_ext::{
    ExtensionReadEntry, ExtensionStateLevel, ExtensionStateStatus, Generation, InputDelivery,
    InputVisibility, ModelCompleteRequest, ModelJobSink, RuntimeInputRequest, RuntimeInputSink,
};
use loom_script::{EntrySink, ExtensionHost, ExtensionOptions, ExtensionSet};
use serde_json::{Value, json};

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

fn tool_ctx(tool_name: &str) -> ToolContext {
    ToolContext {
        call_id: "call-1".to_string(),
        tool_name: tool_name.to_string(),
        cancel: CancellationToken::new(),
        updates: None,
        nested_depth: 0,
    }
}

fn text_of(result: &loom_core::ToolResult) -> String {
    match result.content.first() {
        Some(ContentBlock::Text { text }) => text.clone(),
        other => panic!("expected text block, got {other:?}"),
    }
}

async fn run_named_tool(set: &ExtensionSet, name: &str) -> loom_core::ToolResult {
    let tool: Arc<dyn Tool> = set
        .tools()
        .into_iter()
        .find(|tool| tool.name() == name)
        .unwrap_or_else(|| panic!("missing tool {name}"));
    tool.execute(json!({}), tool_ctx(name)).await
}

type StateEntry = (String, String, Value, Option<ExtensionStateStatus>);
type ReadCall = (String, Option<String>, Option<String>);

#[derive(Default)]
struct FullEntrySink {
    entries: Mutex<Vec<(String, String, Value)>>,
    states: Mutex<Vec<StateEntry>>,
    read_calls: Mutex<Vec<ReadCall>>,
    reads: Mutex<Vec<ExtensionReadEntry>>,
    message_calls: Mutex<Vec<String>>,
    messages: Mutex<Vec<Message>>,
    seq: AtomicUsize,
}

impl FullEntrySink {
    fn next_id(&self, prefix: &str) -> String {
        let n = self.seq.fetch_add(1, Ordering::SeqCst) + 1;
        format!("{prefix}-{n}")
    }
}

impl EntrySink for FullEntrySink {
    fn append_entry(&self, namespace: &str, data: Value) -> Result<String, LoomError> {
        self.append_extension_entry("legacy", namespace, data)
    }

    fn append_extension_entry(
        &self,
        extension: &str,
        namespace: &str,
        data: Value,
    ) -> Result<String, LoomError> {
        self.entries
            .lock()
            .unwrap()
            .push((extension.to_string(), namespace.to_string(), data));
        Ok(self.next_id("entry"))
    }

    fn append_state(
        &self,
        extension: &str,
        key: &str,
        value: Value,
        status: Option<ExtensionStateStatus>,
    ) -> Result<String, LoomError> {
        self.states
            .lock()
            .unwrap()
            .push((extension.to_string(), key.to_string(), value, status));
        Ok(self.next_id("state"))
    }

    fn read_entries(
        &self,
        extension: &str,
        namespace: Option<&str>,
        after: Option<&str>,
    ) -> Result<Vec<ExtensionReadEntry>, LoomError> {
        self.read_calls.lock().unwrap().push((
            extension.to_string(),
            namespace.map(str::to_string),
            after.map(str::to_string),
        ));
        Ok(self.reads.lock().unwrap().clone())
    }

    fn session_messages(&self, extension: &str) -> Result<Vec<Message>, LoomError> {
        self.message_calls
            .lock()
            .unwrap()
            .push(extension.to_string());
        Ok(self.messages.lock().unwrap().clone())
    }
}

#[tokio::test]
async fn set_state_read_entries_and_session_messages_bridge() {
    let dir = tempfile::tempdir().unwrap();
    write_script(
        dir.path(),
        "ext.lua",
        r#"
loom.register_tool{
  name = "state_ops",
  execute = function(args, ctx)
    local id1 = loom.set_state{
      key = "goal",
      value = { step = 1 },
      status = { text = "running", level = "warning" },
    }
    local id2 = loom.set_state{ key = "plain", value = "v" }
    local entries = ctx.read_entries{ namespace = "notes", after = "e0" }
    local msgs = ctx.session.messages()
    return table.concat({
      id1, id2,
      tostring(#entries),
      entries[1].type, entries[1].key, tostring(entries[1].value.step),
      entries[1].status.text, entries[1].status.level,
      entries[2].type, entries[2].namespace, entries[2].data.text,
      tostring(#msgs), msgs[1].role, msgs[1].content[1].text,
    }, "|")
  end,
}
"#,
    );
    let sink = Arc::new(FullEntrySink::default());
    *sink.reads.lock().unwrap() = vec![
        ExtensionReadEntry::State {
            entry_id: "e1".to_string(),
            key: "goal".to_string(),
            revision: 2,
            value: json!({"step": 4}),
            status: Some(ExtensionStateStatus {
                text: "running".to_string(),
                level: ExtensionStateLevel::Warning,
            }),
        },
        ExtensionReadEntry::Custom {
            entry_id: "e2".to_string(),
            namespace: "notes".to_string(),
            data: json!({"text": "hello"}),
        },
    ];
    *sink.messages.lock().unwrap() = vec![Message::user("verify")];
    let sink_dyn: Arc<dyn EntrySink> = sink.clone();
    let host = ExtensionHost::load_with_layout(
        WorkspaceLayout::new(dir.path(), ".loom"),
        ExtensionOptions::default()
            .with_entry_sink(sink_dyn)
            .with_workspace_trusted(true),
    );
    let set = host.current();
    assert!(set.load_errors().is_empty(), "{:?}", set.load_errors());
    let result = run_named_tool(&set, "state_ops").await;
    assert!(!result.is_error, "{}", text_of(&result));
    assert_eq!(
        text_of(&result),
        "state-1|state-2|2|state|goal|4|running|warning|custom|notes|hello|1|user|verify"
    );
    let states = sink.states.lock().unwrap().clone();
    assert_eq!(states.len(), 2, "{states:?}");
    assert_eq!(states[0].0, "ext");
    assert_eq!(states[0].1, "goal");
    assert_eq!(states[0].2, json!({"step": 1}));
    assert_eq!(
        states[0].3,
        Some(ExtensionStateStatus {
            text: "running".to_string(),
            level: ExtensionStateLevel::Warning,
        })
    );
    assert_eq!(states[1].1, "plain");
    assert_eq!(states[1].2, json!("v"));
    assert_eq!(states[1].3, None);
    assert_eq!(
        sink.read_calls.lock().unwrap().clone(),
        vec![(
            "ext".to_string(),
            Some("notes".to_string()),
            Some("e0".to_string())
        )]
    );
    assert_eq!(
        sink.message_calls.lock().unwrap().clone(),
        vec!["ext".to_string()]
    );
}

#[test]
fn state_and_read_validation_and_capabilities_fail_closed() {
    let dir = tempfile::tempdir().unwrap();
    write_package(
        dir.path(),
        "limited",
        "name = \"limited\"\nversion = \"0.1.0\"\nrequires = [\"tool:register\"]\n",
        r#"
loom.register_tool{
  name = "validate",
  execute = function(args, ctx)
    local function try(fn)
      local ok, err = pcall(fn)
      return ok and "OK" or tostring(err)
    end
    return table.concat({
      try(function() loom.set_state{ key = "", value = 1 } end),
      try(function() loom.set_state{ key = "k" } end),
      try(function() loom.set_state{ key = "k", value = 1, status = 5 } end),
      try(function() loom.set_state{ key = "k", value = 1, status = { text = "x" } } end),
      try(function() loom.set_state{ key = "k", value = 1, status = { text = "x", level = "fatal" } } end),
      try(function() return ctx.read_entries{ after = 5 } end),
      try(function() return ctx.read_entries{ namespace = 5 } end),
      try(function() return loom.set_state{ key = "k", value = 1 } end),
      try(function() return ctx.read_entries{} end),
      try(function() return ctx.session.messages() end),
    }, "|")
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
    let result = futures::executor::block_on(run_named_tool(&set, "validate"));
    let text = text_of(&result);
    let parts: Vec<&str> = text.split('|').collect();
    assert_eq!(parts.len(), 10, "{text}");
    assert!(parts[0].contains("state key"), "{}", parts[0]);
    assert!(parts[1].contains("value"), "{}", parts[1]);
    assert!(parts[2].contains("status"), "{}", parts[2]);
    assert!(parts[3].contains("status"), "{}", parts[3]);
    assert!(parts[4].contains("status"), "{}", parts[4]);
    assert!(parts[5].contains("after"), "{}", parts[5]);
    assert!(parts[6].contains("namespace"), "{}", parts[6]);
    assert!(
        parts[7].contains("missing capability: state:write"),
        "{}",
        parts[7]
    );
    assert!(
        parts[8].contains("missing capability: session:read"),
        "{}",
        parts[8]
    );
    assert!(
        parts[9].contains("missing capability: session:read"),
        "{}",
        parts[9]
    );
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
async fn request_input_bridge_stamps_source_and_flushes_after_callbacks() {
    let dir = tempfile::tempdir().unwrap();
    write_script(
        dir.path(),
        "ext.lua",
        r#"
loom.register_tool{
  name = "ask",
  execute = function(args, ctx)
    local id1 = ctx.request_input{
      trigger = "manual",
      delivery = "steer",
      visibility = "model_only",
      idempotency_key = "k1",
      input = "continue please",
    }
    local id2 = ctx.request_input{
      delivery = "queue",
      input = { { type = "text", text = "blocks" } },
    }
    return id1 .. "," .. id2
  end,
}
loom.register_command{
  name = "ask_cmd",
  execute = function(args, ctx)
    return ctx.request_input{ delivery = "start_if_idle", idempotency_key = "", input = "" }
  end,
}
loom.on("before_tool_call", function(ev, ctx)
  if ev.tool_name == "hooked" then
    ctx.request_input{ trigger = "hook", delivery = "start_if_idle", idempotency_key = "h", input = "from hook" }
  end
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

    let result = run_named_tool(&set, "ask").await;
    assert_eq!(text_of(&result), "request-1,request-2");
    assert_eq!(sink.flushes.load(Ordering::SeqCst), 1);

    let output = set.run_command("ask_cmd", "").await.unwrap();
    assert_eq!(output.as_deref(), Some("request-3"));
    assert_eq!(sink.flushes.load(Ordering::SeqCst), 2);

    let hooks = set.hooks();
    assert_eq!(hooks.len(), 1, "hook adapter expected");
    let mut call = ToolCallContext {
        call_id: "call-h".to_string(),
        tool_name: "hooked".to_string(),
        arguments: json!({}),
        cancel: CancellationToken::new(),
    };
    let decision = hooks[0].before_tool_call(&mut call).await.unwrap();
    assert_eq!(decision, HookDecision::Continue);
    assert_eq!(sink.flushes.load(Ordering::SeqCst), 3);

    let requests = sink.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 4, "{requests:?}");
    for (extension, generation, _) in &requests {
        assert_eq!(extension, "ext");
        assert_eq!(generation.get(), 1);
    }
    let req1 = &requests[0].2;
    assert_eq!(req1.source, "extension:ext");
    assert_eq!(req1.trigger, "manual");
    assert_eq!(req1.delivery, InputDelivery::Steer);
    assert_eq!(req1.visibility, InputVisibility::ModelOnly);
    assert_eq!(req1.idempotency_key, "k1");
    assert_eq!(req1.input, AgentInput::text("continue please"));

    let req2 = &requests[1].2;
    assert_eq!(req2.source, "extension:ext");
    assert_eq!(req2.trigger, "");
    assert_eq!(req2.delivery, InputDelivery::Queue);
    assert_eq!(req2.visibility, InputVisibility::User);
    assert_eq!(req2.idempotency_key, "");
    assert_eq!(
        req2.input,
        AgentInput::new(vec![ContentBlock::text("blocks")])
    );

    let req3 = &requests[2].2;
    assert_eq!(req3.delivery, InputDelivery::StartIfIdle);
    assert_eq!(req3.trigger, "");
    assert_eq!(req3.input, AgentInput::text(""));

    let req4 = &requests[3].2;
    assert_eq!(req4.trigger, "hook");
    assert_eq!(req4.delivery, InputDelivery::StartIfIdle);
    assert_eq!(req4.idempotency_key, "h");
    assert_eq!(req4.input, AgentInput::text("from hook"));
}

#[tokio::test]
async fn request_input_validation_and_capability_fail_closed() {
    let dir = tempfile::tempdir().unwrap();
    write_package(
        dir.path(),
        "limited",
        "name = \"limited\"\nversion = \"0.1.0\"\nrequires = [\"tool:register\"]\n",
        r#"
loom.register_tool{
  name = "invalid_inputs",
  execute = function(args, ctx)
    local function try(fn)
      local ok, err = pcall(fn)
      return ok and "OK" or tostring(err)
    end
    return table.concat({
      try(function() return ctx.request_input{ input = "x" } end),
      try(function() return ctx.request_input{ delivery = "bogus", input = "x" } end),
      try(function() return ctx.request_input{ delivery = "steer", visibility = "nope", input = "x" } end),
      try(function() return ctx.request_input{ delivery = "steer" } end),
      try(function() return ctx.request_input{ delivery = "steer", idempotency_key = 5, input = "x" } end),
      try(function() return ctx.request_input{ delivery = "steer", trigger = 5, input = "x" } end),
      try(function() return ctx.request_input{ delivery = "steer", input = 5 } end),
      try(function() return ctx.request_input{ delivery = "steer", input = "x" } end),
    }, "|")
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
    let result = run_named_tool(&set, "invalid_inputs").await;
    let text = text_of(&result);
    let parts: Vec<&str> = text.split('|').collect();
    assert_eq!(parts.len(), 8, "{text}");
    assert!(parts[0].contains("delivery"), "{}", parts[0]);
    assert!(parts[1].contains("delivery"), "{}", parts[1]);
    assert!(parts[2].contains("visibility"), "{}", parts[2]);
    assert!(parts[3].contains("input"), "{}", parts[3]);
    assert!(parts[4].contains("idempotency_key"), "{}", parts[4]);
    assert!(parts[5].contains("trigger"), "{}", parts[5]);
    assert!(parts[6].contains("input"), "{}", parts[6]);
    assert!(
        parts[7].contains("missing capability: turn:request"),
        "{}",
        parts[7]
    );
}

#[derive(Default)]
struct RecordingModelSink {
    submitted: Mutex<Vec<(String, Generation, ModelCompleteRequest)>>,
    cancelled: Mutex<Vec<(String, Generation, String)>>,
}

impl ModelJobSink for RecordingModelSink {
    fn submit_model_complete(
        &self,
        extension_id: &str,
        generation: Generation,
        request: ModelCompleteRequest,
    ) -> Result<String, LoomError> {
        let mut submitted = self.submitted.lock().unwrap();
        submitted.push((extension_id.to_string(), generation, request));
        Ok(format!("job-{}", submitted.len()))
    }

    fn cancel_job(
        &self,
        extension_id: &str,
        generation: Generation,
        job_id: &str,
    ) -> Result<bool, LoomError> {
        self.cancelled.lock().unwrap().push((
            extension_id.to_string(),
            generation,
            job_id.to_string(),
        ));
        Ok(job_id == "job-1")
    }
}

#[tokio::test]
async fn model_complete_and_jobs_cancel_bridge() {
    let dir = tempfile::tempdir().unwrap();
    write_script(
        dir.path(),
        "ext.lua",
        r#"
loom.register_tool{
  name = "model_ops",
  execute = function(args, ctx)
    local id = loom.model.complete{
      purpose = "goal.verifier",
      system = "sys",
      messages = { { role = "user", content = { { type = "text", text = "verify" } } } },
      max_tokens = 64,
    }
    local c1 = loom.jobs.cancel("job-1")
    local c2 = loom.jobs.cancel("job-x")
    return id .. ":" .. tostring(c1) .. ":" .. tostring(c2)
  end,
}
loom.register_tool{
  name = "model_validate",
  execute = function(args, ctx)
    local function try(fn)
      local ok, err = pcall(fn)
      return ok and "OK" or tostring(err)
    end
    local msgs = { { role = "user", content = {} } }
    return table.concat({
      try(function() loom.model.complete{ messages = msgs } end),
      try(function() loom.model.complete{ purpose = "", messages = msgs } end),
      try(function() loom.model.complete{ purpose = "p" } end),
      try(function() loom.model.complete{ purpose = "p", messages = {} } end),
      try(function() loom.model.complete{ purpose = "p", messages = msgs, max_tokens = 0 } end),
      try(function() loom.model.complete{ purpose = "p", messages = msgs, max_tokens = "64" } end),
      try(function() loom.model.complete{ purpose = "p", messages = msgs, system = 5 } end),
      try(function() loom.jobs.cancel(5) end),
      try(function() loom.jobs.cancel("") end),
    }, "|")
  end,
}
"#,
    );
    let sink = Arc::new(RecordingModelSink::default());
    let sink_dyn: Arc<dyn ModelJobSink> = sink.clone();
    let host = ExtensionHost::load_with_layout(
        WorkspaceLayout::new(dir.path(), ".loom"),
        ExtensionOptions::default()
            .with_model_job_sink(sink_dyn)
            .with_workspace_trusted(true),
    );
    let set = host.current();
    assert!(set.load_errors().is_empty(), "{:?}", set.load_errors());
    let result = run_named_tool(&set, "model_ops").await;
    assert_eq!(text_of(&result), "job-1:true:false");
    let submitted = sink.submitted.lock().unwrap().clone();
    assert_eq!(submitted.len(), 1, "{submitted:?}");
    assert_eq!(submitted[0].0, "ext");
    assert_eq!(submitted[0].1.get(), 1);
    let request = &submitted[0].2;
    assert_eq!(request.purpose, "goal.verifier");
    assert_eq!(request.system.as_deref(), Some("sys"));
    assert_eq!(request.messages, vec![Message::user("verify")]);
    assert_eq!(request.max_tokens, Some(64));
    let cancelled = sink.cancelled.lock().unwrap().clone();
    assert_eq!(cancelled.len(), 2);
    assert_eq!(
        cancelled[0],
        ("ext".to_string(), Generation::new(1), "job-1".to_string())
    );
    assert_eq!(cancelled[1].2, "job-x");

    let result = run_named_tool(&set, "model_validate").await;
    let text = text_of(&result);
    let parts: Vec<&str> = text.split('|').collect();
    assert_eq!(parts.len(), 9, "{text}");
    assert!(parts[0].contains("purpose"), "{}", parts[0]);
    assert!(parts[1].contains("purpose"), "{}", parts[1]);
    assert!(parts[2].contains("messages"), "{}", parts[2]);
    assert!(parts[3].contains("messages"), "{}", parts[3]);
    assert!(parts[4].contains("max_tokens"), "{}", parts[4]);
    assert!(parts[5].contains("max_tokens"), "{}", parts[5]);
    assert!(parts[6].contains("system"), "{}", parts[6]);
    assert!(parts[7].to_lowercase().contains("job"), "{}", parts[7]);
    assert!(parts[8].to_lowercase().contains("job"), "{}", parts[8]);
}

#[tokio::test]
async fn model_job_capability_fails_closed() {
    let dir = tempfile::tempdir().unwrap();
    write_package(
        dir.path(),
        "limited",
        "name = \"limited\"\nversion = \"0.1.0\"\nrequires = [\"tool:register\"]\n",
        r#"
loom.register_tool{
  name = "model_limited",
  execute = function(args, ctx)
    local function try(fn)
      local ok, err = pcall(fn)
      return ok and "OK" or tostring(err)
    end
    return try(function()
      return loom.model.complete{
        purpose = "p",
        messages = { { role = "user", content = { { type = "text", text = "x" } } } },
      }
    end) .. "|" .. try(function() return loom.jobs.cancel("job-1") end)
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
    let result = run_named_tool(&set, "model_limited").await;
    let text = text_of(&result);
    let parts: Vec<&str> = text.split('|').collect();
    assert_eq!(parts.len(), 2, "{text}");
    assert!(
        parts[0].contains("missing capability: model:call"),
        "{}",
        parts[0]
    );
    assert!(
        parts[1].contains("missing capability: model:call"),
        "{}",
        parts[1]
    );
}

#[tokio::test]
async fn stale_generation_rejects_state_and_runtime_bridges() {
    let dir = tempfile::tempdir().unwrap();
    let source = |marker: &str| {
        format!(
            r#"
loom.register_tool{{
  name = "stale_ops",
  execute = function(args, ctx)
    local function try(fn)
      local ok, err = pcall(fn)
      return ok and "OK" or tostring(err)
    end
    local msgs = {{ {{ role = "user", content = {{}} }} }}
    return table.concat({{
      try(function() return loom.set_state{{ key = "k", value = "{marker}" }} end),
      try(function() return ctx.request_input{{ delivery = "steer", input = "x" }} end),
      try(function() return loom.model.complete{{ purpose = "p", messages = msgs }} end),
    }}, "|")
  end,
}}
"#
        )
    };
    write_script(dir.path(), "ext.lua", &source("v1"));
    let sink = Arc::new(FullEntrySink::default());
    let input = Arc::new(RecordingInputSink::default());
    let model = Arc::new(RecordingModelSink::default());
    let sink_dyn: Arc<dyn EntrySink> = sink;
    let input_dyn: Arc<dyn RuntimeInputSink> = input.clone();
    let model_dyn: Arc<dyn ModelJobSink> = model.clone();
    let host = ExtensionHost::load_with_layout(
        WorkspaceLayout::new(dir.path(), ".loom"),
        ExtensionOptions::default()
            .with_entry_sink(sink_dyn)
            .with_input_sink(input_dyn)
            .with_model_job_sink(model_dyn)
            .with_workspace_trusted(true),
    );
    let v1 = host.current();
    write_script(dir.path(), "ext.lua", &source("v2"));
    assert!(host.reload_if_changed());
    let result = run_named_tool(&v1, "stale_ops").await;
    let text = text_of(&result);
    let parts: Vec<&str> = text.split('|').collect();
    assert_eq!(parts.len(), 3, "{text}");
    for part in parts {
        assert!(
            part.contains("stale extension generation"),
            "expected stale error, got {part}"
        );
    }
    assert!(input.requests.lock().unwrap().is_empty());
    assert!(model.submitted.lock().unwrap().is_empty());
}
