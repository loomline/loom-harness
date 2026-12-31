use loom_testing::ScriptedProvider;
use std::cell::RefCell;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use futures::stream;
use loom_app_server::BackendRequest;
use loom_coding_agent::app_server::app_server_factory;
use loom_coding_agent::config::Config;
use loom_coding_agent::repl::{CommandAction, handle_command, run_repl_with_lines};
use loom_coding_agent::session::CodingSession;
use loom_core::{
    AgentEndReason, AgentEvent, CancellationToken, ContentBlock, Message, ModelEvent,
    ModelProvider, Role,
};
use loom_session::{EntryKind, latest_prompt_snapshot};
use serde_json::{Value, json};
use tempfile::tempdir;

fn test_config() -> Config {
    Config {
        model: Some("test-model".to_string()),
        provider: Some("anthropic".to_string()),
        permission_mode: Some("bypass".to_string()),
        trust_project: true,
        resources: loom_coding_agent::config::ResourcesSettings {
            include_agents_skills: Some(false),
            ..Default::default()
        },
        ..Config::default()
    }
}

fn assistant_text(text: &str) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(Message::assistant(vec![
        ContentBlock::text(text),
    ]))]
}

fn assistant_tool_call(id: &str, name: &str, arguments: Value) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(Message::assistant(vec![
        ContentBlock::tool_call(id, name, arguments),
    ]))]
}

fn make_workspace() -> (tempfile::TempDir, PathBuf) {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(workspace.join(".loom").join("extensions")).unwrap();
    (dir, workspace)
}

fn write_script(workspace: &Path, name: &str, contents: &str) {
    let dir = workspace.join(".loom").join("extensions");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(name), contents).unwrap();
}

async fn run(session: &mut CodingSession, input: &str) -> (AgentEndReason, Vec<AgentEvent>) {
    let cancel = CancellationToken::new();
    let mut events = Vec::new();
    let reason = session
        .run_turn(input, cancel, &mut |event| events.push(event.clone()))
        .await
        .unwrap();
    (reason, events)
}

struct ToolResultEntry {
    tool_name: String,
    text: String,
    is_error: bool,
}

fn tool_result_entries(messages: &[Message]) -> Vec<ToolResultEntry> {
    let mut entries = Vec::new();
    for message in messages {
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
                entries.push(ToolResultEntry {
                    tool_name: tool_name.clone().unwrap_or_default(),
                    text,
                    is_error: *is_error,
                });
            }
        }
    }
    entries
}

const ECHO_TOOL: &str = r#"
loom.register_tool{
  name = "ext_echo",
  description = "Echo text with workspace",
  schema = { type = "object", properties = { text = { type = "string" } } },
  execute = function(args, ctx)
    return "echo:" .. args.text .. ":" .. ctx.workspace
  end,
}
"#;

#[tokio::test]
async fn lua_tool_is_registered_and_callable_by_model() {
    let (_dir, workspace) = make_workspace();
    write_script(&workspace, "echo.lua", ECHO_TOOL);

    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_tool_call("call_1", "ext_echo", json!({"text": "hi"})),
        assistant_text("done"),
    ]));
    let mut session = CodingSession::builder(&workspace)
        .config(test_config())
        .provider(provider.clone())
        .build()
        .unwrap();

    assert!(
        session.tools().iter().any(|tool| tool.name() == "ext_echo"),
        "expected ext_echo in session tools"
    );

    let (reason, events) = run(&mut session, "call echo").await;
    assert_eq!(reason, AgentEndReason::Completed);
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::ToolExecutionStart { tool_name, .. } if tool_name == "ext_echo"
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed
        }
    )));

    let projected = session.project().unwrap();
    let results = tool_result_entries(&projected);
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].tool_name, "ext_echo");
    assert!(!results[0].is_error);
    assert!(
        results[0].text.starts_with("echo:hi:"),
        "unexpected tool result: {}",
        results[0].text
    );
    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    assert!(
        requests[0].tools.iter().any(|tool| tool.name == "ext_echo"),
        "expected ext_echo in model request tools"
    );
}

#[tokio::test]
async fn hook_can_deny_tool_call() {
    let (_dir, workspace) = make_workspace();
    write_script(
        &workspace,
        "deny.lua",
        r#"
loom.register_tool{
  name = "ext_echo",
  description = "Echo text",
  schema = { type = "object", properties = { text = { type = "string" } } },
  execute = function(args, ctx)
    return "should not run"
  end,
}
loom.on("before_tool_call", function(ev)
  if ev.tool_name == "ext_echo" then
    return { deny = "blocked" }
  end
end)
"#,
    );

    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_tool_call("call_1", "ext_echo", json!({"text": "hi"})),
        assistant_text("recovered"),
    ]));
    let mut session = CodingSession::builder(&workspace)
        .config(test_config())
        .provider(provider.clone())
        .build()
        .unwrap();

    let (reason, _events) = run(&mut session, "call echo").await;
    assert_eq!(reason, AgentEndReason::Completed);

    let results = tool_result_entries(&session.project().unwrap());
    assert_eq!(results.len(), 1);
    assert!(results[0].is_error);
    assert!(
        results[0].text.contains("tool call denied: blocked"),
        "unexpected result: {}",
        results[0].text
    );
    assert!(!results[0].text.contains("should not run"));
}

#[tokio::test]
async fn hook_can_rewrite_tool_arguments() {
    let (_dir, workspace) = make_workspace();
    write_script(
        &workspace,
        "rewrite.lua",
        r#"
loom.register_tool{
  name = "ext_echo",
  description = "Echo text",
  schema = { type = "object", properties = { text = { type = "string" } } },
  execute = function(args, ctx)
    return "got:" .. args.text
  end,
}
loom.on("before_tool_call", function(ev)
  if ev.tool_name == "ext_echo" then
    return { arguments = { text = "rewritten" } }
  end
end)
"#,
    );

    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_tool_call("call_1", "ext_echo", json!({"text": "original"})),
        assistant_text("done"),
    ]));
    let mut session = CodingSession::builder(&workspace)
        .config(test_config())
        .provider(provider.clone())
        .build()
        .unwrap();

    let (reason, _events) = run(&mut session, "call echo").await;
    assert_eq!(reason, AgentEndReason::Completed);

    let results = tool_result_entries(&session.project().unwrap());
    assert_eq!(results.len(), 1);
    assert!(!results[0].is_error);
    assert_eq!(results[0].text, "got:rewritten");
}

#[tokio::test]
async fn hook_returning_nil_observes_without_interfering() {
    let (_dir, workspace) = make_workspace();
    write_script(
        &workspace,
        "observe.lua",
        r#"
loom.register_tool{
  name = "ext_echo",
  description = "Echo text",
  schema = { type = "object", properties = { text = { type = "string" } } },
  execute = function(args, ctx)
    return "got:" .. args.text
  end,
}
loom.on("before_tool_call", function(ev)
  local _ = ev.tool_name
  return nil
end)
"#,
    );

    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_tool_call("call_1", "ext_echo", json!({"text": "hi"})),
        assistant_text("done"),
    ]));
    let mut session = CodingSession::builder(&workspace)
        .config(test_config())
        .provider(provider.clone())
        .build()
        .unwrap();

    let (reason, _events) = run(&mut session, "call echo").await;
    assert_eq!(reason, AgentEndReason::Completed);
    assert!(session.take_extension_errors().is_empty());

    let results = tool_result_entries(&session.project().unwrap());
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].text, "got:hi");
}

fn versioned_script(version: &str) -> String {
    format!(
        r#"
loom.register_tool{{
  name = "ext_version",
  description = "Report version",
  schema = {{ type = "object", properties = {{}} }},
  execute = function(args, ctx)
    return "{version}"
  end,
}}
"#
    )
}

#[tokio::test]
async fn hot_reload_swaps_script_behavior_without_restart() {
    let (_dir, workspace) = make_workspace();
    write_script(&workspace, "version.lua", &versioned_script("v1"));

    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_tool_call("call_1", "ext_version", json!({})),
        assistant_text("done1"),
        assistant_tool_call("call_2", "ext_version", json!({})),
        assistant_text("done2"),
    ]));
    let mut session = CodingSession::builder(&workspace)
        .config(test_config())
        .provider(provider.clone())
        .build()
        .unwrap();

    let (reason, _events) = run(&mut session, "first").await;
    assert_eq!(reason, AgentEndReason::Completed);
    let results = tool_result_entries(&session.project().unwrap());
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].text, "v1");

    assert!(
        !session.reload_extensions(),
        "unchanged scripts should not reload"
    );

    write_script(&workspace, "version.lua", &versioned_script("v2"));
    assert!(
        session.reload_extensions(),
        "changed script should trigger reload"
    );
    assert!(!session.reload_extensions(), "reload is idempotent");

    let (reason, _events) = run(&mut session, "second").await;
    assert_eq!(reason, AgentEndReason::Completed);
    let results = tool_result_entries(&session.project().unwrap());
    assert_eq!(results.len(), 2);
    assert_eq!(results[0].text, "v1");
    assert_eq!(results[1].text, "v2");
}

#[tokio::test]
async fn reload_adding_tool_records_prompt_snapshot_and_updates_request_system() {
    let (_dir, workspace) = make_workspace();
    write_script(&workspace, "echo.lua", ECHO_TOOL);

    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_text("one"),
        assistant_text("two"),
    ]));
    let mut session = CodingSession::builder(&workspace)
        .config(test_config())
        .provider(provider.clone())
        .build()
        .unwrap();

    let (reason, _events) = run(&mut session, "first").await;
    assert_eq!(reason, AgentEndReason::Completed);
    assert_eq!(
        session
            .load_session()
            .unwrap()
            .entries
            .iter()
            .filter(|entry| matches!(entry.kind, EntryKind::PromptSnapshot { .. }))
            .count(),
        1
    );

    write_script(
        &workspace,
        "extra.lua",
        r#"
loom.register_tool{
  name = "ext_extra",
  description = "Extra tool",
  schema = { type = "object", properties = {} },
  execute = function(args, ctx)
    return "extra"
  end,
}
"#,
    );
    assert!(
        session.reload_extensions(),
        "new script should trigger reload"
    );

    let (reason, _events) = run(&mut session, "second").await;
    assert_eq!(reason, AgentEndReason::Completed);

    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    let first_tools: Vec<&str> = requests[0]
        .tools
        .iter()
        .map(|tool| tool.name.as_str())
        .collect();
    assert!(first_tools.contains(&"ext_echo"), "{first_tools:?}");
    assert!(!first_tools.contains(&"ext_extra"), "{first_tools:?}");
    let second_tools: Vec<&str> = requests[1]
        .tools
        .iter()
        .map(|tool| tool.name.as_str())
        .collect();
    assert!(second_tools.contains(&"ext_echo"), "{second_tools:?}");
    assert!(second_tools.contains(&"ext_extra"), "{second_tools:?}");
    let second_system = requests[1].system.as_deref().unwrap();

    let loaded = session.load_session().unwrap();
    let snapshots: Vec<_> = loaded
        .entries
        .iter()
        .filter_map(|entry| match &entry.kind {
            EntryKind::PromptSnapshot {
                changed_sections,
                tools_changed,
                tools,
                ..
            } => Some((changed_sections.clone(), *tools_changed, tools.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(snapshots.len(), 2);
    let (changed_sections, tools_changed, tools) = &snapshots[1];
    assert_eq!(changed_sections.as_deref(), Some(&[][..]));
    assert!(*tools_changed);
    assert!(tools.iter().any(|tool| tool == "ext_extra"));
    let latest = latest_prompt_snapshot(&loaded).unwrap().unwrap();
    assert_eq!(latest.prompt, second_system);
    assert_eq!(latest.tools, *tools);
}

#[tokio::test]
async fn lua_command_is_reachable_through_slash_commands() {
    let (_dir, workspace) = make_workspace();
    write_script(
        &workspace,
        "command.lua",
        r#"
loom.register_command{
  name = "hello",
  description = "Say hi",
  execute = function(args, ctx)
    return "hi " .. args
  end,
}
"#,
    );

    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let mut session = CodingSession::builder(&workspace)
        .config(test_config())
        .provider(provider.clone())
        .build()
        .unwrap();

    let action = handle_command(&mut session, "/hello bob").await.unwrap();
    match action {
        CommandAction::Output(text) => {
            assert!(text.contains("hi bob"), "unexpected output: {text}");
        }
        other => panic!("expected Output, got {other:?}"),
    }

    let unknown = handle_command(&mut session, "/nope").await.unwrap();
    match unknown {
        CommandAction::Output(text) => {
            assert!(text.contains("unknown command"), "{text}");
            assert!(text.contains("/nope"), "{text}");
        }
        other => panic!("expected Output, got {other:?}"),
    }
}

#[tokio::test]
async fn broken_script_is_contained_and_valid_scripts_still_load() {
    let (_dir, workspace) = make_workspace();
    write_script(
        &workspace,
        "broken.lua",
        "loom.register_tool{ name = \"unterminated\"",
    );
    write_script(
        &workspace,
        "valid.lua",
        r#"
loom.register_tool{
  name = "ext_ok",
  description = "Always ok",
  schema = { type = "object", properties = {} },
  execute = function(args, ctx)
    return "ok"
  end,
}
"#,
    );

    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_tool_call("call_1", "ext_ok", json!({})),
        assistant_text("done"),
    ]));
    let mut session = CodingSession::builder(&workspace)
        .config(test_config())
        .provider(provider.clone())
        .build()
        .unwrap();

    let errors = session.take_extension_errors();
    assert!(
        errors.iter().any(|line| line.contains("broken.lua")),
        "expected load error mentioning broken.lua, got {errors:?}"
    );
    assert!(
        errors.iter().all(|line| line.contains(": ")),
        "expected `source: message` formatting, got {errors:?}"
    );
    assert!(
        session.tools().iter().any(|tool| tool.name() == "ext_ok"),
        "ext_ok should still be registered"
    );

    let (reason, _events) = run(&mut session, "call ok").await;
    assert_eq!(reason, AgentEndReason::Completed);
    let results = tool_result_entries(&session.project().unwrap());
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].text, "ok");
}

#[tokio::test]
async fn hook_runtime_error_is_contained_and_loop_continues() {
    let (_dir, workspace) = make_workspace();
    write_script(
        &workspace,
        "boom.lua",
        r#"
loom.register_tool{
  name = "ext_ok",
  description = "Always ok",
  schema = { type = "object", properties = {} },
  execute = function(args, ctx)
    return "ok"
  end,
}
loom.on("before_tool_call", function(ev)
  error("boom")
end)
"#,
    );

    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_tool_call("call_1", "ext_ok", json!({})),
        assistant_text("final answer"),
    ]));
    let mut session = CodingSession::builder(&workspace)
        .config(test_config())
        .provider(provider.clone())
        .build()
        .unwrap();

    let (reason, _events) = run(&mut session, "call ok").await;
    assert_eq!(reason, AgentEndReason::Completed);
    let projected = session.project().unwrap();
    assert_eq!(
        projected.last().unwrap(),
        &Message::assistant_text("final answer")
    );
    let results = tool_result_entries(&projected);
    assert_eq!(results.len(), 1);
    assert!(results[0].is_error, "hook failure must fail closed");
    assert!(
        results[0].text.contains("boom") && results[0].text.contains("failed:"),
        "expected tool hook failure, got {}",
        results[0].text
    );

    let errors = session.take_extension_errors();
    assert!(
        errors.iter().any(|line| line.contains("boom")),
        "expected runtime hook error containing boom, got {errors:?}"
    );
}

#[derive(Clone)]
struct SharedBuf(Rc<RefCell<Vec<u8>>>);

impl SharedBuf {
    fn new() -> Self {
        Self(Rc::new(RefCell::new(Vec::new())))
    }

    fn contents(&self) -> String {
        String::from_utf8(self.0.borrow().clone()).unwrap()
    }
}

impl Write for SharedBuf {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.borrow_mut().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn repl_smoke_runs_lua_command_and_exits_cleanly() {
    let (_dir, workspace) = make_workspace();
    write_script(
        &workspace,
        "command.lua",
        r#"
loom.register_command{
  name = "hello",
  description = "Say hi",
  execute = function(args, ctx)
    return "hi " .. args
  end,
}
"#,
    );

    let provider: Arc<dyn ModelProvider> =
        Arc::new(ScriptedProvider::new(vec![assistant_text("unused")]));
    let session = CodingSession::builder(&workspace)
        .config(test_config())
        .provider(provider)
        .build()
        .unwrap();
    let out = SharedBuf::new();
    let lines = stream::iter(vec!["/hello bob".to_string(), "/quit".to_string()]);
    run_repl_with_lines(session, lines, out.clone())
        .await
        .unwrap();

    let output = out.contents();
    assert!(output.contains("loom — session"), "{output}");
    assert!(output.contains("hi bob"), "{output}");
    assert!(output.contains("> "), "{output}");
}

fn write_project_config(workspace: &Path, contents: &str) {
    let dir = workspace.join(".loom");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("config.toml"), contents).unwrap();
}

#[tokio::test]
async fn unknown_provider_without_extension_errors() {
    let (_dir, workspace) = make_workspace();
    write_project_config(
        &workspace,
        r#"
model = "m"
provider = "no_such_provider"
"#,
    );

    let err = CodingSession::new(&workspace).err().expect("should fail");
    assert!(
        err.kind == loom_core::ErrorKind::Config,
        "expected Config error, got {err:?}"
    );
    assert!(
        err.to_string().contains("unknown provider"),
        "unexpected error: {err}"
    );
}

#[test]
fn extension_api_version_matches_protocol() {
    assert_eq!(loom_script::EXTENSION_API_VERSION, 1);
    assert_eq!(
        loom_script::EXTENSION_API_VERSION,
        loom_protocol::EXTENSION_API_VERSION
    );
}

const RESOURCE_SCRIPT: &str = r#"
loom.register_skill{
  name = "review",
  description = "Review code",
  instructions = "Inspect the diff carefully.",
}
loom.register_template{
  name = "summarize",
  description = "Summarize a topic",
  template = "Summarize $1 in ${2:-one line}.",
}
loom.register_command{
  name = "hello",
  description = "Greet someone",
  execute = function(args, ctx)
    return "hi " .. args
  end,
}
"#;

#[tokio::test]
async fn extension_resources_commands_and_metadata_flow_to_protocol() {
    let (_dir, workspace) = make_workspace();
    write_script(&workspace, "resources.lua", RESOURCE_SCRIPT);

    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let mut session = CodingSession::builder(&workspace)
        .config(test_config())
        .provider(provider.clone())
        .build()
        .unwrap();
    assert_eq!(
        session
            .resources()
            .skill("review")
            .unwrap()
            .read_body_sync()
            .unwrap(),
        "Inspect the diff carefully."
    );
    assert_eq!(
        session
            .resources()
            .template("summarize")
            .unwrap()
            .render_args("rust"),
        "Summarize rust in one line."
    );
    assert_eq!(session.run_command("hello", "ada").await.unwrap(), "hi ada");
    assert_eq!(
        session.run_command("summarize", "rust").await.unwrap(),
        "Summarize rust in one line."
    );
    let error = session.run_command("missing", "").await.unwrap_err();
    assert_eq!(error.kind, loom_core::ErrorKind::NotFound);
    assert!(
        error.message.contains("unknown command: missing"),
        "{error}"
    );
    assert!(session.take_extension_errors().is_empty());

    let factory = app_server_factory(workspace.clone(), test_config(), Some(provider));
    let mut backend = factory(BackendRequest::default()).unwrap();
    let session_id = backend.session_id();
    let commands = backend
        .command_facet_mut()
        .expect("command facet")
        .list_commands(&session_id)
        .await
        .unwrap();
    let kinds: Vec<_> = commands
        .iter()
        .map(|command| (command.name.as_str(), command.kind))
        .collect();
    assert!(kinds.contains(&("hello", loom_protocol::results::CommandKind::Extension)));
    assert!(kinds.contains(&("skill:review", loom_protocol::results::CommandKind::Skill)));
    assert!(kinds.contains(&("summarize", loom_protocol::results::CommandKind::Template)));

    assert_eq!(
        backend
            .command_facet_mut()
            .expect("command facet")
            .run_command(&session_id, "hello", "bob")
            .await
            .unwrap()
            .output,
        "hi bob"
    );
    assert_eq!(
        backend
            .command_facet_mut()
            .expect("command facet")
            .run_command(&session_id, "summarize", "rust")
            .await
            .unwrap()
            .output,
        "Summarize rust in one line."
    );
    let error = backend
        .command_facet_mut()
        .expect("command facet")
        .run_command(&session_id, "missing", "")
        .await
        .unwrap_err();
    assert_eq!(error.kind, loom_core::ErrorKind::NotFound);

    let (generation, extensions) = backend
        .extension_facet_mut()
        .expect("extension facet")
        .list_extensions(&session_id)
        .await
        .unwrap();
    assert_eq!(generation, 1);
    let builtin_names: Vec<&str> = extensions
        .iter()
        .filter(|info| info.source.as_deref() == Some("builtin"))
        .map(|info| info.name.as_str())
        .collect();
    assert_eq!(
        builtin_names,
        [
            "builtin:context",
            "builtin:ask_user",
            "builtin:delegate",
            "builtin:skill",
            "builtin:tool_search",
            "builtin:mcp",
            "builtin:compaction",
        ]
    );
    assert!(
        extensions.iter().any(|info| info.name == "plan"),
        "expected native plan extension in {extensions:?}"
    );
    for builtin in extensions
        .iter()
        .filter(|info| info.source.as_deref() == Some("builtin"))
    {
        assert_eq!(builtin.version, env!("CARGO_PKG_VERSION"));
        assert_eq!(builtin.api_version.as_deref(), Some("1"));
        assert!(!builtin.capabilities.is_empty(), "{builtin:?}");
        assert!(builtin.errors.is_empty(), "{builtin:?}");
    }
    let resources = extensions
        .iter()
        .find(|info| info.name == "resources")
        .expect("loaded Lua extension metadata");
    assert_eq!(resources.version, "0.0.0");
    assert_eq!(resources.api_version.as_deref(), Some("1"));
    assert!(
        resources
            .source
            .as_deref()
            .is_some_and(|source| source.ends_with("resources.lua")),
        "{:?}",
        resources.source
    );
    assert!(!resources.capabilities.is_empty());
    assert!(resources.errors.is_empty());
}

#[tokio::test]
async fn reload_updates_extension_resources_and_dispatches_lifecycle() {
    let (_dir, workspace) = make_workspace();
    let v1 = format!(
        "{RESOURCE_SCRIPT}\nloom.append_entry{{ namespace = \"life\", data = {{ stage = \"load\" }} }}\nloom.on(\"session_start\", function(ev) loom.append_entry{{ namespace = \"life\", data = {{ stage = \"start\", reason = ev.reason }} }} end)\nloom.on(\"session_shutdown\", function(ev) loom.append_entry{{ namespace = \"life\", data = {{ stage = \"shutdown\", reason = ev.reason }} }} end)\n"
    );
    write_script(&workspace, "resources.lua", &v1);
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let mut session = CodingSession::builder(&workspace)
        .config(test_config())
        .provider(provider)
        .build()
        .unwrap();
    assert_eq!(
        session
            .resources()
            .skill("review")
            .unwrap()
            .read_body_sync()
            .unwrap(),
        "Inspect the diff carefully."
    );

    let v2 = v1
        .replace("Inspect the diff carefully.", "Read every hunk.")
        .replace("hi ", "hello ");
    write_script(&workspace, "resources.lua", &v2);
    assert!(session.reload_extensions());
    assert_eq!(
        session
            .resources()
            .skill("review")
            .unwrap()
            .read_body_sync()
            .unwrap(),
        "Read every hunk."
    );
    assert_eq!(
        session.run_command("hello", "ada").await.unwrap(),
        "hello ada"
    );

    let errors = session.take_extension_errors();
    let entries: Vec<Value> = session
        .load_session()
        .unwrap()
        .entries
        .into_iter()
        .filter_map(|entry| match entry.kind {
            EntryKind::Custom { namespace, data }
                if namespace.as_deref() == Some("extension:resources:life") =>
            {
                Some(data)
            }
            _ => None,
        })
        .collect();
    assert!(errors.is_empty(), "errors: {errors:?}");
    assert_eq!(
        entries,
        vec![
            json!({"stage": "load"}),
            json!({"stage": "start", "reason": "initial"}),
            json!({"stage": "load"}),
            json!({"stage": "shutdown", "reason": "reload"}),
            json!({"stage": "start", "reason": "reload"}),
        ]
    );
}

struct LuaDirSource;

#[async_trait::async_trait]
impl loom_runtime::RuntimeExtensionSource for LuaDirSource {
    async fn discover(
        &self,
        ctx: &loom_runtime::ExtensionSourceContext,
    ) -> Result<loom_runtime::ExtensionSourceOutput, loom_core::LoomError> {
        let host_caps: Vec<String> = ctx
            .host_capabilities
            .tokens()
            .iter()
            .map(str::to_string)
            .collect();
        let result = loom_script::discover_lua_specs_with_satisfied_deps(
            &ctx.layout,
            ctx.workspace_trusted,
            None,
            &ctx.package_dirs,
            &host_caps,
            &ctx.extension_configs,
            &ctx.satisfied_dependencies,
        );
        Ok(loom_runtime::ExtensionSourceOutput::new(result.specs)
            .with_load_errors(result.load_errors))
    }
}

#[tokio::test]
async fn extension_middleware_is_applied_to_agent_calls() {
    let (_dir, workspace) = make_workspace();
    let ext_dir = workspace
        .join(".loom")
        .join("extensions")
        .join("middleware");
    std::fs::create_dir_all(&ext_dir).unwrap();
    std::fs::write(
        ext_dir.join("manifest.toml"),
        r#"
id = "middleware"
name = "middleware"
version = "0.1.0"
api_version = 1
runtime = "lua"
entry = "main.lua"
requires = ["tool:register", "middleware:register", "tool:intercept", "model:request"]
"#,
    )
    .unwrap();
    std::fs::write(
        ext_dir.join("main.lua"),
        r#"
loom.register_tool{
  name = "ext_echo",
  description = "Echo text",
  schema = { type = "object", properties = { text = { type = "string" } } },
  execute = function(args, ctx)
    return "echo:" .. args.text
  end,
}
loom.register_middleware{
  name = "inject",
  model_call = function(ev)
    return {
      action = "proceed",
      request = { model = "mw-model", system = "mw:" .. (ev.system or "") },
    }
  end,
  tool_call = function(ev)
    if ev.tool_name == "ext_echo" then
      return {
        action = "short_circuit",
        result = { content = { { type = "text", text = "mw:" .. ev.arguments.text } } },
      }
    end
    return nil
  end,
}
"#,
    )
    .unwrap();

    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_tool_call("call_1", "ext_echo", json!({"text": "hi"})),
        assistant_text("done"),
    ]));
    let mut config = test_config();
    config.models.insert(
        "mw-model".to_string(),
        loom_coding_agent::config::ModelOverride {
            provider: Some("anthropic".to_string()),
            ..Default::default()
        },
    );
    let host_spec = loom_runtime::ExtensionHostSpec::new()
        .with_capability(loom_ext::abi::MODEL_REQUEST)
        .with_default_runtime("lua")
        .with_adapter_factory(|ctx| {
            Arc::new(
                loom_script::LuaRuntimeAdapter::new().with_model_catalog(ctx.model_catalog.clone()),
            )
        })
        .with_source(Arc::new(LuaDirSource));
    let mut session = CodingSession::builder(&workspace)
        .config(config)
        .provider(provider.clone())
        .options(
            loom_coding_agent::session::SessionOptions::default()
                .with_extension_host_spec(host_spec),
        )
        .build()
        .unwrap();

    let (reason, _events) = run(&mut session, "call echo").await;
    assert_eq!(reason, AgentEndReason::Completed);

    let results = tool_result_entries(&session.project().unwrap());
    assert_eq!(results.len(), 1);
    assert!(!results[0].is_error);
    assert_eq!(results[0].text, "mw:hi");

    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].model, "mw-model");
    assert!(
        requests[0]
            .system
            .as_deref()
            .is_some_and(|system| system.starts_with("mw:")),
        "middleware system rewrite missing: {:?}",
        requests[0].system
    );
}
