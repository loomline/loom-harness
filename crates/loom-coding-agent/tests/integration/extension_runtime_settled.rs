use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use loom_coding_agent::config::Config;
use loom_coding_agent::session::CodingSession;
use loom_core::{
    AgentEndReason, AgentEvent, CancellationToken, ContentBlock, Message, ModelEvent, ModelProvider,
};
use loom_protocol::ExtensionStateSnapshot;
use loom_session::{EntryKind, ExtensionInputVisibility};
use loom_testing::ScriptedProvider;
use serde_json::{Value, json};
use tempfile::tempdir;

const TIMEOUT: Duration = Duration::from_secs(2);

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

fn make_workspace() -> (tempfile::TempDir, PathBuf) {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(workspace.join(".loom").join("extensions")).unwrap();
    (dir, workspace)
}

fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, content).unwrap();
}

fn write_script(workspace: &Path, name: &str, contents: &str) {
    write_file(
        &workspace.join(".loom").join("extensions").join(name),
        contents,
    );
}

fn write_package(workspace: &Path, name: &str, manifest: &str, source: &str) {
    let dir = workspace.join(".loom").join("extensions").join(name);
    write_file(&dir.join("manifest.toml"), manifest);
    write_file(&dir.join("main.lua"), source);
}

fn session_with_provider(workspace: &Path, provider: Arc<dyn ModelProvider>) -> CodingSession {
    CodingSession::builder(workspace)
        .config(test_config())
        .provider(provider)
        .build()
        .unwrap()
}

fn empty_provider() -> Arc<dyn ModelProvider> {
    Arc::new(ScriptedProvider::new(Vec::new()))
}

fn extension_inputs(
    session: &CodingSession,
) -> Vec<(
    String,
    String,
    String,
    ExtensionInputVisibility,
    String,
    Message,
)> {
    session
        .load_session()
        .unwrap()
        .entries
        .into_iter()
        .filter_map(|entry| match entry.kind {
            EntryKind::ExtensionInput {
                extension,
                source,
                trigger,
                visibility,
                idempotency_key,
                message,
            } => Some((
                extension,
                source,
                trigger,
                visibility,
                idempotency_key,
                message,
            )),
            _ => None,
        })
        .collect()
}

async fn wait_state_update(session: &CodingSession, key: &str) -> ExtensionStateSnapshot {
    let deadline = tokio::time::Instant::now() + TIMEOUT;
    loop {
        if let Some(found) = session
            .take_extension_state_updates()
            .into_iter()
            .find(|update| update.key == key)
        {
            return found;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!("state update `{key}` was not delivered");
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

fn assistant_tool_call(id: &str, name: &str, arguments: Value) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(Message {
        provenance: None,
        provider: None,
        model: None,
        role: loom_core::Role::Assistant,
        content: vec![ContentBlock::tool_call(id, name, arguments)],
        stop_reason: Some(loom_core::StopReason::ToolUse),
        usage: None,
    })]
}

fn assistant_text(text: &str) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(Message::assistant_text(text))]
}

#[tokio::test]
async fn settled_continuation_admits_model_only_input_and_emits_result() {
    let (_dir, workspace) = make_workspace();
    write_script(
        &workspace,
        "settler.lua",
        r#"
loom.on("agent_settled", function(ev, ctx)
  if ev.trigger ~= "user" then return nil end
  return {
    action = "continue",
    input = {
      trigger = "auto_continue",
      delivery = "start_if_idle",
      visibility = "model_only",
      idempotency_key = "cont-1",
      input = "continue after settle",
    },
  }
end)
loom.on("extension_input_result", function(ev)
  loom.set_state{
    key = "last_result",
    value = {
      request_id = ev.request_id,
      outcome = ev.outcome,
      reason = ev.reason,
      trigger = ev.trigger,
      scope_trigger = ev.scope and ev.scope.trigger or nil,
    },
  }
end)
"#,
    );
    let mut session = session_with_provider(&workspace, empty_provider());
    assert!(session.take_extension_errors().is_empty());

    let skipped = session
        .dispatch_settled("other", Some(AgentEndReason::Completed), None)
        .await
        .unwrap();
    assert_eq!(skipped, 0);
    assert!(session.take_extension_wake_inputs().is_empty());

    let admitted = session
        .dispatch_settled("user", Some(AgentEndReason::Completed), None)
        .await
        .unwrap();
    assert_eq!(admitted, 1);

    let inputs = extension_inputs(&session);
    assert_eq!(inputs.len(), 1);
    let (extension, source, trigger, visibility, key, message) = &inputs[0];
    assert_eq!(extension, "settler");
    assert_eq!(source, "extension:settler");
    assert_eq!(trigger, "auto_continue");
    assert_eq!(*visibility, ExtensionInputVisibility::ModelOnly);
    assert_eq!(key, "cont-1");
    assert_eq!(
        message.content,
        vec![ContentBlock::text("continue after settle")]
    );

    let wake = session.take_extension_wake_inputs();
    assert_eq!(wake.len(), 1);
    assert!(wake[0].entry_backed);
    assert!(wake[0].reserved_slot);
    assert!(!wake[0].queue_only);
    assert!(
        wake[0].input.is_empty(),
        "model-only wake inputs hide their content from the user"
    );

    let update = wait_state_update(&session, "last_result").await;
    assert_eq!(update.extension, "settler");
    assert_eq!(update.value["outcome"], "started");
    assert!(update.value.get("reason").is_none_or(Value::is_null));
    assert_eq!(update.value["trigger"], "user");
    assert_eq!(update.value["scope_trigger"], "user");
    assert!(
        update.value["request_id"]
            .as_str()
            .unwrap()
            .starts_with("req-")
    );
    assert!(session.take_extension_errors().is_empty());
}

#[tokio::test]
async fn settled_continuation_without_idempotency_key_is_refused() {
    let (_dir, workspace) = make_workspace();
    write_script(
        &workspace,
        "keyless.lua",
        r#"
loom.on("agent_settled", function(ev)
  return {
    action = "continue",
    input = {
      trigger = "auto_continue",
      delivery = "start_if_idle",
      input = "missing key",
    },
  }
end)
loom.on("extension_input_result", function(ev)
  loom.set_state{
    key = "last_result",
    value = { outcome = ev.outcome, reason = ev.reason },
  }
end)
"#,
    );
    let mut session = session_with_provider(&workspace, empty_provider());
    assert!(session.take_extension_errors().is_empty());

    let admitted = session
        .dispatch_settled("user", Some(AgentEndReason::Completed), None)
        .await
        .unwrap();
    assert_eq!(admitted, 0);
    assert!(session.take_extension_wake_inputs().is_empty());
    assert!(extension_inputs(&session).is_empty());

    let update = wait_state_update(&session, "last_result").await;
    assert_eq!(update.value["outcome"], "refused");
    assert_eq!(update.value["reason"], "invalid_input");
    assert!(session.take_extension_errors().is_empty());
}

#[tokio::test]
async fn settled_continuation_from_unprivileged_package_is_refused() {
    let (_dir, workspace) = make_workspace();
    write_package(
        &workspace,
        "limited",
        "name = \"limited\"\nversion = \"0.1.0\"\nrequires = [\"event:subscribe\", \"state:write\"]\n",
        r#"
loom.on("agent_settled", function(ev)
  return {
    action = "continue",
    input = {
      trigger = "auto_continue",
      delivery = "start_if_idle",
      idempotency_key = "limited-1",
      input = "needs turn:request",
    },
  }
end)
loom.on("extension_input_result", function(ev)
  loom.set_state{
    key = "last_result",
    value = { outcome = ev.outcome, reason = ev.reason },
  }
end)
"#,
    );
    write_script(
        &workspace,
        "listener.lua",
        r#"
loom.on("extension_input_result", function(ev)
  loom.set_state{
    key = "sibling_result",
    value = { outcome = ev.outcome, reason = ev.reason },
  }
end)
"#,
    );
    let mut session = session_with_provider(&workspace, empty_provider());
    assert!(session.take_extension_errors().is_empty());

    let admitted = session
        .dispatch_settled("user", Some(AgentEndReason::Completed), None)
        .await
        .unwrap();
    assert_eq!(admitted, 0);
    assert!(session.take_extension_wake_inputs().is_empty());
    assert!(extension_inputs(&session).is_empty());

    let update = wait_state_update(&session, "last_result").await;
    assert_eq!(update.extension, "limited");
    assert_eq!(update.value["outcome"], "refused");
    assert_eq!(update.value["reason"], "capability_denied");
    assert!(
        !session
            .take_extension_state_updates()
            .iter()
            .any(|u| u.key == "sibling_result"),
        "capability refusal must target only the refusing extension"
    );
    assert!(session.take_extension_errors().is_empty());
}

#[tokio::test]
async fn malformed_settled_decision_fails_closed_and_records_hook_error() {
    let (_dir, workspace) = make_workspace();
    write_script(
        &workspace,
        "bad.lua",
        r#"
loom.on("agent_settled", function(ev)
  return { action = "nope", input = { input = "x" } }
end)
"#,
    );
    let mut session = session_with_provider(&workspace, empty_provider());
    assert!(session.take_extension_errors().is_empty());

    let admitted = session
        .dispatch_settled("user", Some(AgentEndReason::Completed), None)
        .await
        .unwrap();
    assert_eq!(admitted, 0);
    assert!(session.take_extension_wake_inputs().is_empty());
    assert!(extension_inputs(&session).is_empty());

    let errors = session.take_extension_errors();
    assert!(
        errors
            .iter()
            .any(|error| error.contains("hook:agent_settled")),
        "expected agent_settled hook error, got {errors:?}"
    );
}

#[tokio::test]
async fn session_passes_stripped_extension_configs_to_scripts() {
    let (_dir, workspace) = make_workspace();
    write_package(
        &workspace,
        "cfg",
        "name = \"cfg\"\nversion = \"0.1.0\"\nrequires = [\"tool:register\"]\nconfig_schema = \"config.schema.json\"\n",
        r#"
loom.register_tool{
  name = "get_config",
  description = "Report extension config",
  schema = { type = "object", properties = {} },
  execute = function(args, ctx)
    return tostring(ctx.config.greeting)
      .. "|"
      .. tostring(ctx.config.count)
      .. "|"
      .. tostring(ctx.config.enabled)
  end,
}
"#,
    );
    write_file(
        &workspace
            .join(".loom")
            .join("extensions")
            .join("cfg")
            .join("config.schema.json"),
        r#"{"type":"object","properties":{"greeting":{"type":"string"},"count":{"type":"integer"}}}"#,
    );
    let mut config = test_config();
    config.extensions.insert(
        "cfg".to_string(),
        json!({"greeting": "hello", "count": 2, "enabled": true}),
    );
    let provider: Arc<dyn ModelProvider> = Arc::new(ScriptedProvider::new(vec![
        assistant_tool_call("call-cfg", "get_config", json!({})),
        assistant_text("done"),
    ]));
    let mut session = CodingSession::builder(&workspace)
        .config(config)
        .provider(provider)
        .build()
        .unwrap();
    assert!(session.take_extension_errors().is_empty());

    let cancel = CancellationToken::new();
    let reason = session
        .run_turn("read config", cancel, &mut |_: &AgentEvent| {})
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);
    let result = session
        .project()
        .unwrap()
        .into_iter()
        .filter(|message| message.role == loom_core::Role::Tool)
        .flat_map(|message| message.content)
        .find_map(|block| match block {
            ContentBlock::ToolResult {
                tool_name: Some(name),
                content,
                ..
            } if name == "get_config" => Some(
                content
                    .into_iter()
                    .filter_map(|inner| match inner {
                        ContentBlock::Text { text } => Some(text),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
            ),
            _ => None,
        })
        .expect("get_config tool result");
    assert_eq!(result, "hello|2|nil");
}

#[tokio::test]
async fn shared_user_input_pending_flag_refuses_start_if_idle_from_tool() {
    let (_dir, workspace) = make_workspace();
    write_script(
        &workspace,
        "pending.lua",
        r#"
loom.register_tool{
  name = "probe_input",
  description = "Request extension input during a turn",
  schema = { type = "object", properties = {} },
  execute = function(args, ctx)
    ctx.request_input{
      trigger = "probe",
      delivery = "start_if_idle",
      idempotency_key = "probe-1",
      input = "probe",
    }
    return "ok"
  end,
}
loom.on("extension_input_result", function(ev)
  loom.set_state{
    key = "probe_result",
    value = { outcome = ev.outcome, reason = ev.reason },
  }
end)
"#,
    );
    let provider: Arc<dyn ModelProvider> = Arc::new(ScriptedProvider::new(vec![
        assistant_tool_call("call-1", "probe_input", json!({})),
        assistant_text("done"),
    ]));
    let mut session = session_with_provider(&workspace, provider);
    assert!(session.take_extension_errors().is_empty());
    session.set_extension_user_input_pending_flag(Arc::new(AtomicBool::new(true)));

    let cancel = CancellationToken::new();
    let reason = session
        .run_turn("run probe", cancel, &mut |_: &AgentEvent| {})
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);

    let update = wait_state_update(&session, "probe_result").await;
    assert_eq!(update.value["outcome"], "refused");
    assert_eq!(update.value["reason"], "pending_user_input");
    assert!(extension_inputs(&session).is_empty());
    assert!(session.take_extension_wake_inputs().is_empty());
    assert!(session.take_extension_errors().is_empty());
}

struct ScriptedThenPending {
    responses: std::sync::Mutex<std::collections::VecDeque<Vec<ModelEvent>>>,
}

impl ModelProvider for ScriptedThenPending {
    fn name(&self) -> &str {
        "scripted-then-pending"
    }

    fn stream(&self, request: loom_core::ModelRequest) -> loom_core::ModelStream {
        // Tool-less auxiliary model jobs stay pending; only agent turns with
        // tools consume the scripted responses.
        if request.tools.is_empty() {
            return Box::pin(futures::stream::pending());
        }
        let next = self.responses.lock().unwrap().pop_front();
        match next {
            Some(events) => Box::pin(futures::stream::iter(events)),
            None => Box::pin(futures::stream::pending()),
        }
    }
}

#[tokio::test]
async fn noop_extension_reload_keeps_model_job_alive_but_real_reload_cancels_it() {
    let (_dir, workspace) = make_workspace();
    let script = r#"
loom.register_tool{
  name = "start_verify",
  description = "Start an auxiliary model job",
  schema = { type = "object", properties = {} },
  execute = function(args, ctx)
    return loom.model.complete{
      purpose = "goal.verifier",
      messages = {
        { role = "user", content = { { type = "text", text = "verify" } } },
      },
    }
  end,
}
loom.on("model_complete", function(ev)
  loom.set_state{
    key = "job_result",
    value = { job_id = ev.job_id, status = ev.status },
  }
end)
"#;
    write_script(&workspace, "pending_job.lua", script);
    let provider: Arc<dyn ModelProvider> = Arc::new(ScriptedThenPending {
        responses: std::sync::Mutex::new(std::collections::VecDeque::from([
            assistant_tool_call("call-job", "start_verify", json!({})),
            assistant_text("started"),
        ])),
    });
    let mut session = session_with_provider(&workspace, provider);
    assert!(session.take_extension_errors().is_empty());

    let cancel = CancellationToken::new();
    let reason = session
        .run_turn("start the job", cancel, &mut |_: &AgentEvent| {})
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);

    // A reload check that finds no changed files must not cancel the job.
    assert!(!session.try_reload_extensions().unwrap());
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(
        session
            .take_extension_state_updates()
            .iter()
            .all(|update| update.key != "job_result"),
        "no-op reload must not cancel pending model jobs"
    );

    // A real generation reload cancels jobs bound to the old generation.
    write_script(
        &workspace,
        "pending_job.lua",
        &format!("{script}\n-- changed"),
    );
    assert!(session.try_reload_extensions().unwrap());
    let update = wait_state_update(&session, "job_result").await;
    assert_eq!(update.value["status"], "cancelled");
}
