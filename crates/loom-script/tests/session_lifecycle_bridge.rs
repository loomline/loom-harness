use loom_layout::WorkspaceLayout;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use loom_core::{CancellationToken, ContentBlock, LoomError, Tool, ToolContext, ToolResult};
use loom_ext::{
    Generation, RuntimeInputRequest, RuntimeInputSink, SessionControlSink, SessionMutation,
    check_session_mutation,
};
use loom_script::{ExtensionHost, ExtensionOptions, ExtensionSet};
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

async fn run_named_tool(set: &ExtensionSet, name: &str) -> String {
    let tool: Arc<dyn Tool> = set
        .tools()
        .into_iter()
        .find(|tool| tool.name() == name)
        .unwrap_or_else(|| panic!("missing tool {name}"));
    let result = tool.execute(json!({}), tool_ctx(name)).await;
    assert!(!result.is_error, "{}", text_of(&result));
    text_of(&result)
}

#[derive(Default)]
struct RecordingInputSink {
    flushes: AtomicUsize,
    requests: Mutex<Vec<(String, Generation, RuntimeInputRequest)>>,
}

impl RuntimeInputSink for RecordingInputSink {
    fn request_input(
        &self,
        extension_id: &str,
        generation: Generation,
        request: RuntimeInputRequest,
    ) -> Result<String, LoomError> {
        self.requests
            .lock()
            .unwrap()
            .push((extension_id.to_string(), generation, request));
        Ok("request-1".to_string())
    }

    fn flush(&self) {
        self.flushes.fetch_add(1, Ordering::SeqCst);
    }
}

#[tokio::test]
async fn session_mutation_hooks_continue_veto_and_fail_closed() {
    let dir = tempfile::tempdir().unwrap();
    write_script(
        dir.path(),
        "ext.lua",
        r#"
seen_events = {}
loom.on("session_before_switch", function(ev, ctx)
  seen_events.switch = ev
  if ev.target_entry_id == "veto-target" then return { veto = "blocked switch" } end
  if ev.target_entry_id == "deny-target" then return { deny = "denied switch" } end
  if ev.target_entry_id == "action-target" then
    return { action = "veto", reason = "action blocked" }
  end
  if ev.target_entry_id == "empty-target" then return { veto = 5 } end
  if ev.target_entry_id == "blank-target" then return { veto = "" } end
  if ev.target_entry_id == "bad-action" then return { action = "continue" } end
  if ev.target_entry_id == "action-no-reason" then return { action = "veto" } end
  if ev.target_entry_id == "bad-type" then return "nope" end
  if ev.target_entry_id == "true-target" then return true end
  if ev.target_entry_id == "empty-table" then return {} end
  if ev.target_entry_id == "flush-target" then
    ctx.request_input{ delivery = "queue", input = "flush me" }
    return nil
  end
  return false
end)
loom.on("session_before_fork", function(ev, ctx)
  seen_events.fork = ev
end)
loom.on("session_before_tree", function(ev, ctx)
  seen_events.tree = ev
  return { veto = "tree blocked" }
end)
loom.register_tool{
  name = "seen_events",
  execute = function()
    local function show(ev)
      if not ev then return "nil" end
      return tostring(ev.type) .. ":" .. tostring(ev.target_entry_id) .. ":" .. tostring(ev.from_entry_id)
    end
    return table.concat({
      show(seen_events.switch),
      show(seen_events.fork),
      show(seen_events.tree),
    }, "|")
  end,
}
"#,
    );
    let input_sink = Arc::new(RecordingInputSink::default());
    let input_dyn: Arc<dyn RuntimeInputSink> = input_sink.clone();
    let host = ExtensionHost::load_with_layout(
        WorkspaceLayout::new(dir.path(), ".loom"),
        ExtensionOptions::default()
            .with_input_sink(input_dyn)
            .with_workspace_trusted(true),
    );
    let set = host.current();
    assert!(set.load_errors().is_empty(), "{:?}", set.load_errors());
    let snapshot = set.snapshot();
    let switch = |target: &str| SessionMutation::Switch {
        target_entry_id: target.to_string(),
    };

    check_session_mutation(&snapshot, &switch("ok"))
        .await
        .unwrap();
    assert_eq!(input_sink.flushes.load(Ordering::SeqCst), 1);

    let error = check_session_mutation(&snapshot, &switch("veto-target"))
        .await
        .unwrap_err();
    assert!(
        error.message.contains("blocked switch"),
        "{}",
        error.message
    );
    assert!(error.message.contains("ext"), "{}", error.message);

    let error = check_session_mutation(&snapshot, &switch("deny-target"))
        .await
        .unwrap_err();
    assert!(error.message.contains("denied switch"), "{}", error.message);

    let error = check_session_mutation(&snapshot, &switch("action-target"))
        .await
        .unwrap_err();
    assert!(
        error.message.contains("action blocked"),
        "{}",
        error.message
    );

    let error = check_session_mutation(&snapshot, &switch("action-no-reason"))
        .await
        .unwrap_err();
    assert!(error.message.contains("reason"), "{}", error.message);

    let error = check_session_mutation(&snapshot, &switch("empty-target"))
        .await
        .unwrap_err();
    assert!(
        error.message.contains("expected non-empty string"),
        "{}",
        error.message
    );

    let error = check_session_mutation(&snapshot, &switch("blank-target"))
        .await
        .unwrap_err();
    assert!(
        error.message.contains("must not be empty"),
        "{}",
        error.message
    );

    let error = check_session_mutation(&snapshot, &switch("bad-action"))
        .await
        .unwrap_err();
    assert!(
        error.message.contains("invalid session mutation `action`"),
        "{}",
        error.message
    );

    let error = check_session_mutation(&snapshot, &switch("bad-type"))
        .await
        .unwrap_err();
    assert!(
        error.message.contains("expected table or nil"),
        "{}",
        error.message
    );

    for target in ["true-target", "empty-table"] {
        let error = check_session_mutation(&snapshot, &switch(target))
            .await
            .unwrap_err();
        assert!(
            error
                .message
                .contains("extension hook `session_before_switch` failed"),
            "{target}: {}",
            error.message
        );
    }

    let flushes_before = input_sink.flushes.load(Ordering::SeqCst);
    check_session_mutation(&snapshot, &switch("flush-target"))
        .await
        .unwrap();
    assert_eq!(
        input_sink.flushes.load(Ordering::SeqCst),
        flushes_before + 1
    );
    assert_eq!(input_sink.requests.lock().unwrap().len(), 1);

    check_session_mutation(
        &snapshot,
        &SessionMutation::Fork {
            from_entry_id: "entry-9".to_string(),
        },
    )
    .await
    .unwrap();

    let error = check_session_mutation(
        &snapshot,
        &SessionMutation::Tree {
            target_entry_id: "entry-3".to_string(),
        },
    )
    .await
    .unwrap_err();
    assert!(error.message.contains("tree blocked"), "{}", error.message);

    let seen = run_named_tool(&set, "seen_events").await;
    assert_eq!(
        seen,
        "session_before_switch:flush-target:nil|session_before_fork:nil:entry-9|session_before_tree:entry-3:nil"
    );

    let errors = set.take_runtime_errors();
    assert!(
        errors
            .iter()
            .any(|error| error.source == "hook:session_before_switch"
                && error.message.contains("invalid session mutation")),
        "{errors:?}"
    );
}

#[derive(Default)]
struct RecordingSessionSink {
    calls: Mutex<Vec<String>>,
    idle: AtomicBool,
}

impl RecordingSessionSink {
    fn push(&self, call: String) {
        self.calls.lock().unwrap().push(call);
    }
}

impl SessionControlSink for RecordingSessionSink {
    fn is_idle(&self) -> bool {
        self.push("is_idle".to_string());
        self.idle.load(Ordering::SeqCst)
    }

    fn wait_for_idle(&self, timeout: Duration) -> bool {
        self.push(format!("wait_for_idle:{}", timeout.as_millis()));
        self.idle.load(Ordering::SeqCst)
    }

    fn abort(&self, extension: &str, generation: Generation) -> Result<(), LoomError> {
        self.push(format!("abort:{extension}:{}", generation.get()));
        Ok(())
    }

    fn compact(
        &self,
        extension: &str,
        generation: Generation,
        instructions: Option<&str>,
    ) -> Result<(), LoomError> {
        self.push(format!(
            "compact:{extension}:{}:{}",
            generation.get(),
            instructions.unwrap_or("<none>")
        ));
        Ok(())
    }

    fn fork(
        &self,
        extension: &str,
        generation: Generation,
        entry_id: Option<&str>,
    ) -> Result<(), LoomError> {
        self.push(format!(
            "fork:{extension}:{}:{}",
            generation.get(),
            entry_id.unwrap_or("<none>")
        ));
        Ok(())
    }

    fn switch_session(
        &self,
        extension: &str,
        generation: Generation,
        session_id: &str,
    ) -> Result<(), LoomError> {
        self.push(format!(
            "switch_session:{extension}:{}:{session_id}",
            generation.get()
        ));
        Ok(())
    }

    fn navigate_tree(
        &self,
        extension: &str,
        generation: Generation,
        entry_id: &str,
    ) -> Result<(), LoomError> {
        self.push(format!(
            "navigate_tree:{extension}:{}:{entry_id}",
            generation.get()
        ));
        Ok(())
    }

    fn reload(&self, extension: &str, generation: Generation) -> Result<(), LoomError> {
        self.push(format!("reload:{extension}:{}", generation.get()));
        Ok(())
    }

    fn shutdown(&self, extension: &str, generation: Generation) -> Result<(), LoomError> {
        self.push(format!("shutdown:{extension}:{}", generation.get()));
        Ok(())
    }
}

#[tokio::test]
async fn ctx_session_operations_delegate_and_validate_arguments() {
    let dir = tempfile::tempdir().unwrap();
    write_script(
        dir.path(),
        "ext.lua",
        r#"
loom.register_tool{
  name = "session_ops",
  execute = function(args, ctx)
    local vals = {
      tostring(ctx.is_idle()),
      tostring(ctx.wait_for_idle(250)),
      tostring(ctx.wait_for_idle()),
      tostring(ctx.abort()),
      tostring(ctx.compact("summarize")),
      tostring(ctx.compact()),
      tostring(ctx.fork("entry-2")),
      tostring(ctx.fork()),
      tostring(ctx.switch_session("sess-2")),
      tostring(ctx.navigate_tree("entry-3")),
      tostring(ctx.reload()),
      tostring(ctx.shutdown()),
    }
    local function try(fn)
      local ok, err = pcall(fn)
      return ok and "OK" or tostring(err)
    end
    local errs = {
      try(function() return ctx.wait_for_idle(0) end),
      try(function() return ctx.wait_for_idle(-1) end),
      try(function() return ctx.wait_for_idle(1.5) end),
      try(function() return ctx.wait_for_idle("100") end),
      try(function() return ctx.compact(5) end),
      try(function() return ctx.fork(true) end),
      try(function() return ctx.switch_session() end),
      try(function() return ctx.navigate_tree(7) end),
    }
    return table.concat(vals, ",") .. "|" .. table.concat(errs, "~")
  end,
}
loom.register_command{
  name = "base_probe",
  execute = function(args, ctx)
    return tostring(ctx.is_idle()) .. ":" .. tostring(ctx.abort())
  end,
}
"#,
    );
    let sink = Arc::new(RecordingSessionSink::default());
    sink.idle.store(true, Ordering::SeqCst);
    let sink_dyn: Arc<dyn SessionControlSink> = sink.clone();
    let host = ExtensionHost::load_with_layout(
        WorkspaceLayout::new(dir.path(), ".loom"),
        ExtensionOptions::default()
            .with_session_control_sink(sink_dyn)
            .with_workspace_trusted(true),
    );
    let set = host.current();
    assert!(set.load_errors().is_empty(), "{:?}", set.load_errors());

    let output = run_named_tool(&set, "session_ops").await;
    let (values, errors) = output.split_once('|').expect("value/error separator");
    assert_eq!(
        values,
        "true,true,true,true,true,true,true,true,true,true,true,true"
    );
    let errors: Vec<&str> = errors.split('~').collect();
    assert_eq!(errors.len(), 8, "{output}");
    assert!(errors[0].contains("positive integer"), "{}", errors[0]);
    assert!(errors[1].contains("positive integer"), "{}", errors[1]);
    assert!(errors[2].contains("positive integer"), "{}", errors[2]);
    assert!(
        errors[3].contains("timeout_ms must be a number"),
        "{}",
        errors[3]
    );
    assert!(
        errors[4].contains("instructions must be a string"),
        "{}",
        errors[4]
    );
    assert!(
        errors[5].contains("entry_id must be a string"),
        "{}",
        errors[5]
    );
    assert!(errors[6].contains("session_id"), "{}", errors[6]);
    assert!(
        errors[7].contains("entry_id must be a string"),
        "{}",
        errors[7]
    );
    assert_eq!(
        sink.calls.lock().unwrap().clone(),
        vec![
            "is_idle".to_string(),
            "wait_for_idle:250".to_string(),
            "wait_for_idle:5000".to_string(),
            "abort:ext:1".to_string(),
            "compact:ext:1:summarize".to_string(),
            "compact:ext:1:<none>".to_string(),
            "fork:ext:1:entry-2".to_string(),
            "fork:ext:1:<none>".to_string(),
            "switch_session:ext:1:sess-2".to_string(),
            "navigate_tree:ext:1:entry-3".to_string(),
            "reload:ext:1".to_string(),
            "shutdown:ext:1".to_string(),
        ]
    );

    sink.calls.lock().unwrap().clear();
    let command = set
        .run_command("base_probe", "")
        .await
        .unwrap()
        .expect("command output");
    assert_eq!(command, "true:true");
    assert_eq!(
        sink.calls.lock().unwrap().clone(),
        vec!["is_idle".to_string(), "abort:ext:1".to_string()]
    );
}

#[tokio::test]
async fn session_control_capability_missing_sink_and_stale_fail_closed() {
    let dir = tempfile::tempdir().unwrap();
    write_package(
        dir.path(),
        "limited",
        "name = \"limited\"\nversion = \"0.1.0\"\nrequires = [\"tool:register\"]\n",
        r#"
loom.register_tool{
  name = "probe",
  execute = function(args, ctx)
    local function try(fn)
      local ok, err = pcall(fn)
      return ok and "OK" or tostring(err)
    end
    return table.concat({
      try(function() return ctx.is_idle() end),
      try(function() return ctx.wait_for_idle(10) end),
      try(function() return ctx.abort() end),
      try(function() return ctx.compact() end),
      try(function() return ctx.fork() end),
      try(function() return ctx.switch_session("s") end),
      try(function() return ctx.navigate_tree("e") end),
      try(function() return ctx.reload() end),
      try(function() return ctx.shutdown() end),
    }, "|")
  end,
}
"#,
    );
    write_script(
        dir.path(),
        "nostink.lua",
        r#"
loom.register_tool{
  name = "no_sink",
  execute = function(args, ctx)
    local ok, err = pcall(function() return ctx.abort() end)
    return tostring(ok) .. ":" .. tostring(err)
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
    let output = run_named_tool(&set, "probe").await;
    for part in output.split('|') {
        assert!(
            part.contains("missing capability: session:control"),
            "{part}"
        );
    }
    let output = run_named_tool(&set, "no_sink").await;
    assert!(output.starts_with("false:"), "{output}");
    assert!(
        output.contains("extension `nostink` has no session control sink"),
        "{output}"
    );

    // Stale generation contexts reject session control before touching the sink.
    let dir2 = tempfile::tempdir().unwrap();
    write_script(
        dir2.path(),
        "ext.lua",
        r#"
loom.register_tool{
  name = "old",
  execute = function(args, ctx)
    local ok, err = pcall(function() return ctx.is_idle() end)
    return tostring(ok) .. ":" .. tostring(err)
  end,
}
"#,
    );
    let sink = Arc::new(RecordingSessionSink::default());
    let sink_dyn: Arc<dyn SessionControlSink> = sink.clone();
    let host = ExtensionHost::load_with_layout(
        WorkspaceLayout::new(dir2.path(), ".loom"),
        ExtensionOptions::default()
            .with_session_control_sink(sink_dyn)
            .with_workspace_trusted(true),
    );
    let old_tool = host
        .current()
        .tools()
        .into_iter()
        .find(|tool| tool.name() == "old")
        .unwrap();
    write_script(
        dir2.path(),
        "ext.lua",
        r#"loom.register_tool{ name = "new", execute = function() return "v2" end }"#,
    );
    host.reload();
    let result = old_tool.execute(json!({}), tool_ctx("old")).await;
    let text = text_of(&result);
    assert!(text.starts_with("false:"), "{text}");
    assert!(text.contains("stale extension generation"), "{text}");
    assert!(sink.calls.lock().unwrap().is_empty());
}
