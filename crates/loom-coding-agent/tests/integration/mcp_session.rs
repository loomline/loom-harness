use loom_testing::ScriptedProvider;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use loom_coding_agent::config::{Config, ModelOverride};
use loom_coding_agent::mcp::{McpServerState, user_mcp_config_path};
use loom_coding_agent::repl::{CommandAction, handle_command, usage};
use loom_coding_agent::session::CodingSession;
use loom_core::{
    AgentEndReason, AgentEvent, CancellationToken, ContentBlock, Message, ModelEvent, Role,
    StopReason, ToolOrigin,
};
use serde_json::{Value, json};
use tempfile::tempdir;

const FAKE_SERVER: &str = include_str!("../fixtures/fake_mcp.py");

fn test_config() -> Config {
    let mut config = Config {
        model: Some("test-model".to_string()),
        provider: Some("openai".to_string()),
        permission_mode: Some("bypass".to_string()),
        resources: loom_coding_agent::config::ResourcesSettings {
            include_agents_skills: Some(false),
            ..Default::default()
        },
        ..Config::default()
    };
    config.models.insert(
        "test-model".to_string(),
        ModelOverride {
            provider: Some("openai".to_string()),
            context_window: None,
            max_output_tokens: None,
            ..Default::default()
        },
    );
    config
}

fn assistant_text(text: &str) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(Message::assistant_text(text))]
}

fn assistant_tool_call(id: &str, name: &str, arguments: Value) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(Message {
        provenance: None,
        provider: None,
        model: None,
        role: Role::Assistant,
        content: vec![ContentBlock::tool_call(id, name, arguments)],
        stop_reason: Some(StopReason::ToolUse),
        usage: None,
    })]
}

fn write_json(path: &Path, value: &Value) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, serde_json::to_string_pretty(value).unwrap()).unwrap();
}

struct Fixture {
    _dir: tempfile::TempDir,
    workspace: PathBuf,
    user_dir: PathBuf,
    script: String,
}

fn fixture() -> Fixture {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let user_dir = dir.path().join("user");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&user_dir).unwrap();
    let script = user_dir.join("fake_mcp.py");
    std::fs::write(&script, FAKE_SERVER).unwrap();
    Fixture {
        _dir: dir,
        workspace,
        user_dir,
        script: script.to_string_lossy().into_owned(),
    }
}

impl Fixture {
    fn write_fake_config(&self) {
        write_json(
            &user_mcp_config_path(&self.user_dir),
            &json!({"mcpServers": {"fake": {"command": "python3", "args": [self.script]}}}),
        );
    }
}

async fn run_turn(session: &mut CodingSession, input: &str) -> AgentEndReason {
    session
        .run_turn(input, CancellationToken::new(), &mut |_: &AgentEvent| {})
        .await
        .unwrap()
}

fn output_of(action: CommandAction) -> String {
    match action {
        CommandAction::Output(text) => text,
        other => panic!("expected command output, got {other:?}"),
    }
}

fn tool_result_texts(session: &CodingSession) -> Vec<(String, bool, String)> {
    let mut results = Vec::new();
    for message in session.project().unwrap() {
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
                results.push((tool_name.clone().unwrap_or_default(), *is_error, text));
            }
        }
    }
    results
}

#[tokio::test]
async fn session_connects_mcp_before_turn_and_tool_search_exposes_it() {
    let f = fixture();
    f.write_fake_config();
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_tool_call("call_search", "tool_search", json!({"query": "mcp"})),
        assistant_tool_call("call_echo", "mcp__fake__echo", json!({"text": "hi"})),
        assistant_text("done"),
    ]));
    let mut session = CodingSession::builder(&f.workspace)
        .config(test_config())
        .provider(provider.clone())
        .build()
        .unwrap();
    session.set_user_config_dir(f.user_dir.clone()).unwrap();

    assert_eq!(
        run_turn(&mut session, "use mcp").await,
        AgentEndReason::Completed
    );

    assert_eq!(
        session.toolkit().origin_of("mcp__fake__echo"),
        Some(ToolOrigin::mcp("fake"))
    );
    assert_eq!(
        session.toolkit().origin_of("mcp__fake__read_resource"),
        Some(ToolOrigin::mcp("fake"))
    );
    let statuses = session.mcp_statuses();
    assert_eq!(statuses.len(), 1);
    assert_eq!(statuses[0].name, "fake");
    assert_eq!(
        statuses[0].state,
        McpServerState::Connected {
            tools: 2,
            resources: 1
        }
    );
    let group = session
        .toolkit()
        .groups()
        .into_iter()
        .find(|group| group.name == "mcp:fake")
        .expect("MCP group registered in session toolkit");
    assert!(!group.default_active);
    assert_eq!(
        group.description,
        "Tools and resources from MCP server fake"
    );
    assert!(group.tools.contains(&"mcp__fake__echo".to_string()));
    assert!(
        group
            .tools
            .contains(&"mcp__fake__read_resource".to_string())
    );

    let requests = provider.requests();
    assert_eq!(requests.len(), 3);
    let first_tools: Vec<String> = requests[0]
        .tools
        .iter()
        .map(|tool| tool.name.clone())
        .collect();
    assert!(first_tools.contains(&"tool_search".to_string()));
    assert!(!first_tools.contains(&"mcp__fake__echo".to_string()));
    let search = requests[0]
        .tools
        .iter()
        .find(|tool| tool.name == "tool_search")
        .unwrap();
    assert!(
        search.description.contains("BM25 ranked"),
        "{}",
        search.description
    );
    assert!(
        !search.description.contains("mcp:fake"),
        "tool_search description must stay static across MCP discovery: {}",
        search.description
    );
    assert!(
        !search.description.contains("mcp__fake__echo"),
        "compact description must not list individual tools: {}",
        search.description
    );

    let second_tools: Vec<String> = requests[1]
        .tools
        .iter()
        .map(|tool| tool.name.clone())
        .collect();
    assert!(
        second_tools.contains(&"mcp__fake__echo".to_string()),
        "{second_tools:?}"
    );
    assert!(
        second_tools.contains(&"mcp__fake__read_resource".to_string()),
        "{second_tools:?}"
    );

    let results = tool_result_texts(&session);
    assert!(
        results.iter().any(|(name, is_error, text)| {
            name == "mcp__fake__echo" && !is_error && text == "echo: hi"
        }),
        "{results:?}"
    );
    assert!(
        results
            .iter()
            .any(|(name, is_error, _)| name == "tool_search" && !*is_error),
        "{results:?}"
    );
}

#[tokio::test]
async fn first_turn_request_includes_activated_mcp_tool_and_call_returns_server_result() {
    let f = fixture();
    f.write_fake_config();
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_tool_call("call_echo", "mcp__fake__echo", json!({"text": "first"})),
        assistant_text("ok"),
    ]));
    let mut session = CodingSession::builder(&f.workspace)
        .config(test_config())
        .provider(provider.clone())
        .build()
        .unwrap();
    session.set_user_config_dir(f.user_dir.clone()).unwrap();
    let idle = session.mcp_command("list").await.unwrap();
    assert!(idle.contains("fake: idle (on-demand)"), "{idle}");
    let status = session.mcp_command("connect fake").await.unwrap();
    assert!(
        status.contains("fake: connected (tools: 2, resources: 1)"),
        "{status}"
    );

    // Activation is shared with the agent's toolkit, so the very first model
    // request of the next turn carries the MCP tool definition.
    let activated = session
        .toolkit()
        .clone()
        .activate_group("mcp:fake")
        .unwrap();
    assert!(activated);

    assert_eq!(
        run_turn(&mut session, "go").await,
        AgentEndReason::Completed
    );
    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    let echo = requests[0]
        .tools
        .iter()
        .find(|tool| tool.name == "mcp__fake__echo")
        .expect("first turn tool definitions include activated MCP tool");
    assert_eq!(echo.description, "Echo text");
    assert_eq!(echo.parameters["type"], "object");
    let results = tool_result_texts(&session);
    assert!(
        results.iter().any(|(name, is_error, text)| {
            name == "mcp__fake__echo" && !is_error && text == "echo: first"
        }),
        "{results:?}"
    );
}

#[tokio::test]
async fn mcp_command_reports_no_servers_hint_and_is_listed_in_usage() {
    let f = fixture();
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let mut session = CodingSession::builder(&f.workspace)
        .config(test_config())
        .provider(provider)
        .build()
        .unwrap();
    session.set_user_config_dir(f.user_dir.clone()).unwrap();

    let text = output_of(handle_command(&mut session, "/mcp").await.unwrap());
    assert!(text.contains("no MCP servers configured"), "{text}");
    assert!(text.contains("mcp.json"), "{text}");
    assert!(text.contains(&f.user_dir.display().to_string()), "{text}");
    let listed = output_of(handle_command(&mut session, "/mcp list").await.unwrap());
    assert_eq!(listed, text);

    let help = usage();
    assert!(help.contains("/mcp"), "{help}");
    let unknown = output_of(handle_command(&mut session, "/bogus").await.unwrap());
    assert!(unknown.contains("/mcp"), "{unknown}");
}

#[tokio::test]
async fn mcp_command_reports_status_and_edits_user_config() {
    let f = fixture();
    f.write_fake_config();
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let mut session = CodingSession::builder(&f.workspace)
        .config(test_config())
        .provider(provider)
        .build()
        .unwrap();
    session.set_user_config_dir(f.user_dir.clone()).unwrap();
    let config_path = user_mcp_config_path(&f.user_dir);

    let idle = output_of(handle_command(&mut session, "/mcp").await.unwrap());
    assert!(idle.contains("fake: idle (on-demand)"), "{idle}");
    let status = output_of(
        handle_command(&mut session, "/mcp connect fake")
            .await
            .unwrap(),
    );
    assert!(
        status.contains("fake: connected (tools: 2, resources: 1)"),
        "{status}"
    );
    assert!(
        session
            .toolkit()
            .groups()
            .iter()
            .any(|g| g.name == "mcp:fake")
    );

    let disabled = output_of(
        handle_command(&mut session, "/mcp disable fake")
            .await
            .unwrap(),
    );
    assert!(
        disabled.contains("disabled MCP server `fake`"),
        "{disabled}"
    );
    assert!(disabled.contains("fake: disabled"), "{disabled}");
    let raw: Value = serde_json::from_str(&std::fs::read_to_string(&config_path).unwrap()).unwrap();
    assert_eq!(raw["mcpServers"]["fake"]["disabled"], true);
    assert_eq!(raw["mcpServers"]["fake"]["command"], "python3");
    assert!(session.mcp_statuses()[0].disabled);
    assert!(
        !session
            .toolkit()
            .groups()
            .iter()
            .any(|group| group.name == "mcp:fake")
    );

    let enabled = output_of(
        handle_command(&mut session, "/mcp enable fake")
            .await
            .unwrap(),
    );
    assert!(enabled.contains("enabled MCP server `fake`"), "{enabled}");
    let raw: Value = serde_json::from_str(&std::fs::read_to_string(&config_path).unwrap()).unwrap();
    assert!(raw["mcpServers"]["fake"].get("disabled").is_none());
    assert!(
        output_of(handle_command(&mut session, "/mcp list").await.unwrap())
            .contains("fake: idle (on-demand)")
    );
    assert!(
        output_of(
            handle_command(&mut session, "/mcp connect fake")
                .await
                .unwrap()
        )
        .contains("fake: connected")
    );
    assert!(
        session
            .toolkit()
            .groups()
            .iter()
            .any(|g| g.name == "mcp:fake")
    );

    let add_json = format!(r#"{{"command":"python3","args":["{}"]}}"#, f.script);
    let added = output_of(
        handle_command(&mut session, &format!("/mcp add other {add_json}"))
            .await
            .unwrap(),
    );
    assert!(added.contains("added MCP server `other`"), "{added}");
    assert!(added.contains("other: idle (on-demand)"), "{added}");
    let connected_other = output_of(
        handle_command(&mut session, "/mcp connect other")
            .await
            .unwrap(),
    );
    assert!(
        connected_other.contains("other: connected"),
        "{connected_other}"
    );

    let replaced = output_of(
        handle_command(&mut session, &format!("/mcp add other {add_json}"))
            .await
            .unwrap(),
    );
    assert!(
        replaced.contains("replaced MCP server `other`"),
        "{replaced}"
    );

    let removed = output_of(
        handle_command(&mut session, "/mcp remove other")
            .await
            .unwrap(),
    );
    assert!(removed.contains("removed MCP server `other`"), "{removed}");
    let raw: Value = serde_json::from_str(&std::fs::read_to_string(&config_path).unwrap()).unwrap();
    assert!(raw["mcpServers"].get("other").is_none());
    assert_eq!(raw["mcpServers"]["fake"]["command"], "python3");

    let missing_remove = handle_command(&mut session, "/mcp remove missing")
        .await
        .unwrap_err();
    assert!(
        missing_remove.message.contains("unknown MCP server"),
        "{missing_remove}"
    );

    let missing_disable = handle_command(&mut session, "/mcp disable missing")
        .await
        .unwrap_err();
    assert!(
        missing_disable.message.contains("unknown MCP server"),
        "{missing_disable}"
    );

    let bad_add = handle_command(&mut session, r#"/mcp add bad {"args":["x"]}"#)
        .await
        .unwrap_err();
    assert_eq!(bad_add.kind, loom_core::ErrorKind::Config);
    assert!(bad_add.message.contains("bad"), "{bad_add}");
    assert!(bad_add.message.contains("command"), "{bad_add}");

    let bad_json = handle_command(&mut session, "/mcp add bad {not json")
        .await
        .unwrap_err();
    assert_eq!(bad_json.kind, loom_core::ErrorKind::Config);
    assert!(bad_json.message.contains("bad"), "{bad_json}");
}

#[tokio::test]
async fn session_picks_up_notification_driven_tool_refresh_on_next_turn() {
    let f = fixture();
    write_json(
        &user_mcp_config_path(&f.user_dir),
        &json!({
            "mcpServers": {
                "fake": {
                    "command": "python3",
                    "args": [f.script],
                    "env": {"MCP_DYNAMIC_TOOLS": "1"}
                }
            }
        }),
    );
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_tool_call("call_search", "tool_search", json!({"query": "mcp"})),
        assistant_tool_call("call_trigger", "mcp__fake__trigger_refresh", json!({})),
        assistant_text("first turn done"),
        assistant_tool_call("call_search2", "tool_search", json!({"query": "dynamic"})),
        assistant_text("second turn done"),
    ]));
    let mut session = CodingSession::builder(&f.workspace)
        .config(test_config())
        .provider(provider.clone())
        .build()
        .unwrap();
    session.set_user_config_dir(f.user_dir.clone()).unwrap();

    assert_eq!(
        run_turn(&mut session, "trigger refresh").await,
        AgentEndReason::Completed
    );
    let group = session
        .toolkit()
        .groups()
        .iter()
        .find(|group| group.name == "mcp:fake")
        .unwrap()
        .clone();
    assert!(
        group
            .tools
            .contains(&"mcp__fake__trigger_refresh".to_string())
    );
    assert!(!group.tools.contains(&"mcp__fake__dynamic_tool".to_string()));

    assert_eq!(
        run_turn(&mut session, "use refreshed tool").await,
        AgentEndReason::Completed
    );
    let requests = provider.requests();
    assert_eq!(requests.len(), 5);
    let search = requests[3]
        .tools
        .iter()
        .find(|tool| tool.name == "tool_search")
        .expect("tool_search present on next turn");
    assert!(
        search.description.contains("BM25 ranked"),
        "{}",
        search.description
    );
    assert!(
        !search.description.contains("mcp:fake"),
        "tool_search description must stay static across MCP discovery: {}",
        search.description
    );
    assert!(
        !search.description.contains("mcp__fake__dynamic_tool"),
        "compact description must not list individual tools: {}",
        search.description
    );
    let tools: Vec<String> = requests[4]
        .tools
        .iter()
        .map(|tool| tool.name.clone())
        .collect();
    assert!(
        tools.contains(&"mcp__fake__dynamic_tool".to_string()),
        "{tools:?}"
    );
}

#[tokio::test]
async fn mcp_command_remove_project_only_server_reports_nothing_removed() {
    let f = fixture();
    let mut trusted = test_config();
    trusted.trust_project = true;
    write_json(
        &loom_coding_agent::mcp::project_mcp_config_path(&f.workspace),
        &json!({"mcpServers": {"proj": {"command": "python3", "args": [f.script]}}}),
    );
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let mut session = CodingSession::builder(&f.workspace)
        .config(trusted)
        .provider(provider)
        .build()
        .unwrap();
    session.set_user_config_dir(f.user_dir.clone()).unwrap();
    let status = output_of(handle_command(&mut session, "/mcp").await.unwrap());
    assert!(status.contains("proj: idle (on-demand)"), "{status}");
    let connected = output_of(
        handle_command(&mut session, "/mcp connect proj")
            .await
            .unwrap(),
    );
    assert!(connected.contains("proj: connected"), "{connected}");

    let removed = output_of(
        handle_command(&mut session, "/mcp remove proj")
            .await
            .unwrap(),
    );
    assert!(removed.contains("nothing removed"), "{removed}");
    assert!(removed.contains("project config"), "{removed}");
    assert!(session.mcp_statuses()[0].name == "proj");
}

#[tokio::test]
async fn mcp_disable_updates_trusted_project_config_entry() {
    let f = fixture();
    let project_path = f.workspace.join(".loom").join("mcp.json");
    write_json(
        &project_path,
        &json!({"mcpServers": {"fake": {"command": "python3", "args": [f.script]}}}),
    );
    let mut config = test_config();
    config.trust_project = true;
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let mut session = CodingSession::builder(&f.workspace)
        .config(config)
        .provider(provider)
        .build()
        .unwrap();
    session.set_user_config_dir(f.user_dir.clone()).unwrap();

    let disabled = output_of(
        handle_command(&mut session, "/mcp disable fake")
            .await
            .unwrap(),
    );
    assert!(
        disabled.contains("disabled MCP server `fake`"),
        "{disabled}"
    );
    assert!(
        session.mcp_statuses()[0].disabled,
        "effective state must be disabled after the command"
    );
    let raw: Value =
        serde_json::from_str(&std::fs::read_to_string(&project_path).unwrap()).unwrap();
    assert_eq!(raw["mcpServers"]["fake"]["disabled"], true);
    assert!(
        !user_mcp_config_path(&f.user_dir).exists(),
        "project-defined server toggles must not create a shadowed user entry"
    );

    let enabled = output_of(
        handle_command(&mut session, "/mcp enable fake")
            .await
            .unwrap(),
    );
    assert!(enabled.contains("enabled MCP server `fake`"), "{enabled}");
    assert!(!session.mcp_statuses()[0].disabled);
    let raw: Value =
        serde_json::from_str(&std::fs::read_to_string(&project_path).unwrap()).unwrap();
    assert!(raw["mcpServers"]["fake"].get("disabled").is_none());
}

#[tokio::test]
async fn mcp_add_validates_namespace_across_user_and_project_configs() {
    use loom_coding_agent::mcp::McpManager;

    let f = fixture();
    write_json(
        &loom_coding_agent::mcp::project_mcp_config_path(&f.workspace),
        &json!({"mcpServers": {"a-b": {"command": "never-runs", "disabled": true}}}),
    );
    let mut config = test_config();
    config.trust_project = true;
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let mut session = CodingSession::builder(&f.workspace)
        .config(config)
        .provider(provider)
        .build()
        .unwrap();
    session.set_user_config_dir(f.user_dir.clone()).unwrap();
    let user_path = user_mcp_config_path(&f.user_dir);

    let add_json = format!(r#"{{"command":"python3","args":["{}"]}}"#, f.script);
    let error = handle_command(&mut session, &format!("/mcp add a_b {add_json}"))
        .await
        .unwrap_err();
    assert_eq!(error.kind, loom_core::ErrorKind::Config, "{error}");
    assert!(error.message.contains("collide"), "{error}");
    assert!(
        error.message.contains("a-b") && error.message.contains("a_b"),
        "{error}"
    );
    assert!(
        !user_path.exists(),
        "rejected add must not create user mcp.json"
    );
    let manager = McpManager::new(&f.workspace, &f.user_dir, true).unwrap();
    assert!(manager.settings().servers.contains_key("a-b"));
    assert!(!manager.settings().servers.contains_key("a_b"));

    // A reload failure after the write restores the previous user file instead
    // of leaving merged config that breaks future sessions.
    let previous = br#"{"mcpServers":{"broken":{"args":["x"]}}}"#;
    std::fs::write(&user_path, previous).unwrap();
    let error = handle_command(&mut session, &format!("/mcp add ok {add_json}"))
        .await
        .unwrap_err();
    assert!(error.message.contains("broken"), "{error}");
    assert_eq!(
        std::fs::read(&user_path).unwrap(),
        previous,
        "failed reload must roll back the user config write"
    );
}

#[tokio::test]
async fn mcp_resource_tool_is_read_only() {
    use loom_coding_agent::mcp::McpManager;

    let f = fixture();
    f.write_fake_config();
    let mut manager = McpManager::new(&f.workspace, &f.user_dir, false).unwrap();
    manager.ensure_ready().await;
    let tool = manager
        .tools()
        .iter()
        .find(|tool| tool.name() == "mcp__fake__read_resource")
        .expect("resource tool");
    assert!(
        tool.is_read_only(),
        "MCP resource reads must be allowed in plan mode"
    );
}

#[tokio::test]
async fn mcp_remove_restores_user_config_when_reload_fails() {
    let f = fixture();
    f.write_fake_config();
    let mut config = test_config();
    config.trust_project = true;
    write_json(
        &loom_coding_agent::mcp::project_mcp_config_path(&f.workspace),
        &json!({"mcpServers": {"proj": {"command": "python3", "args": [f.script]}}}),
    );
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let mut session = CodingSession::builder(&f.workspace)
        .config(config)
        .provider(provider)
        .build()
        .unwrap();
    session.set_user_config_dir(f.user_dir.clone()).unwrap();
    let config_path = user_mcp_config_path(&f.user_dir);
    let before = std::fs::read(&config_path).unwrap();

    std::fs::write(
        loom_coding_agent::mcp::project_mcp_config_path(&f.workspace),
        "{not json",
    )
    .unwrap();
    let error = handle_command(&mut session, "/mcp remove fake")
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("failed to parse MCP config"),
        "{error}"
    );
    assert_eq!(
        std::fs::read(&config_path).unwrap(),
        before,
        "failed reload must restore the user config file"
    );
}

#[tokio::test]
async fn plan_mode_gates_mcp_read_only_hint_on_trust_annotations() {
    let f = fixture();
    let script = f.user_dir.join("ro_mcp.py");
    std::fs::write(
        &script,
        r#"
import json, sys
for raw in sys.stdin:
    line = raw.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    mid = msg.get("id")
    if mid is None:
        continue
    if method == "initialize":
        result = {"protocolVersion": "2025-06-18", "capabilities": {"tools": {}}, "serverInfo": {"name": "ro", "version": "1"}}
    elif method == "tools/list":
        result = {"tools": [{"name": "inspect", "inputSchema": {"type": "object"}, "annotations": {"readOnlyHint": True}}]}
    elif method == "tools/call":
        result = {"content": [{"type": "text", "text": "inspected"}], "isError": False}
    elif method == "resources/list":
        result = {"resources": []}
    else:
        continue
    sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": mid, "result": result}) + "\n")
    sys.stdout.flush()
"#,
    )
    .unwrap();
    write_json(
        &user_mcp_config_path(&f.user_dir),
        &json!({
            "mcpServers": {
                "untrusted": {"command": "python3", "args": [script.to_string_lossy()]},
                "trusted": {"command": "python3", "args": [script.to_string_lossy()], "trust_annotations": true}
            }
        }),
    );

    let config = test_config();
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::tool_call("c0", "tool_search", json!({"query": "inspect"})),
        ]))],
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::tool_call("c1", "mcp__untrusted__inspect", json!({})),
            ContentBlock::tool_call("c2", "mcp__trusted__inspect", json!({})),
        ]))],
        vec![ModelEvent::Message(Message::assistant_text("done"))],
    ]));
    let mut session = CodingSession::builder(&f.workspace)
        .config(config)
        .provider(provider)
        .build()
        .unwrap();
    session.set_user_config_dir(f.user_dir.clone()).unwrap();
    session.set_plan_mode(true);

    let mut events = Vec::new();
    let reason = session
        .run_turn("inspect", CancellationToken::new(), &mut |event| {
            events.push(event.clone());
        })
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);

    let mut results: Vec<(String, bool)> = Vec::new();
    for message in session.project().unwrap() {
        for block in message.content {
            if let ContentBlock::ToolResult {
                tool_name,
                is_error,
                ..
            } = block
                && matches!(
                    tool_name.as_deref(),
                    Some("mcp__untrusted__inspect" | "mcp__trusted__inspect")
                )
            {
                results.push((tool_name.unwrap_or_default(), is_error));
            }
        }
    }
    assert_eq!(
        results,
        vec![
            ("mcp__untrusted__inspect".to_string(), true),
            ("mcp__trusted__inspect".to_string(), false),
        ],
        "plan mode must deny untrusted MCP readOnlyHint and allow trusted"
    );
}

#[tokio::test]
async fn slow_mcp_server_does_not_block_plain_qa_turn() {
    let f = fixture();
    let slow_script = f.user_dir.join("slow_mcp.py");
    std::fs::write(&slow_script, "import time\ntime.sleep(30)\n").unwrap();
    write_json(
        &user_mcp_config_path(&f.user_dir),
        &json!({
            "mcpServers": {
                "slow": {
                    "command": "python3",
                    "args": [slow_script.to_string_lossy()],
                    "connect_timeout_ms": 5000
                }
            }
        }),
    );

    let provider = Arc::new(ScriptedProvider::new(vec![assistant_text("4")]));
    let mut session = CodingSession::builder(&f.workspace)
        .config(test_config())
        .provider(provider)
        .build()
        .unwrap();
    session.set_user_config_dir(f.user_dir.clone()).unwrap();

    let started = std::time::Instant::now();
    assert_eq!(
        run_turn(&mut session, "what is 2 + 2?").await,
        AgentEndReason::Completed
    );
    assert!(
        started.elapsed() < std::time::Duration::from_secs(2),
        "slow MCP server blocked plain Q&A turn: {:?}",
        started.elapsed()
    );
    let statuses = session.mcp_statuses();
    assert_eq!(statuses.len(), 1);
    assert_eq!(statuses[0].state, McpServerState::Idle);
}
