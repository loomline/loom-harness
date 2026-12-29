mod session_support;

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use loom_core::{
    AgentEndReason, AgentEvent, CancellationToken, ContentBlock, ErrorKind, Message, ModelEvent,
    Role, StopReason, ToolOrigin,
};
use loom_runtime::mcp::{McpConnectPolicy, McpServerConfig, McpServerState, McpSettings};
use loom_runtime::{RuntimeHooks, RuntimeSession, SessionOptions};
use loom_testing::ScriptedProvider;
use serde_json::{Value, json};
use session_support::{TestEnv, bypass_config};

const FAKE_SERVER: &str = include_str!("fixtures/fake_mcp.py");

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

fn write_fake_script(env: &TestEnv) -> String {
    let script = env.dir.path().join("fake_mcp.py");
    std::fs::write(&script, FAKE_SERVER).unwrap();
    script.to_string_lossy().into_owned()
}

fn fake_settings(script: &str, dynamic: bool) -> McpSettings {
    let mut server = McpServerConfig::command("python3", [script]);
    if dynamic {
        server
            .env
            .insert("MCP_DYNAMIC_TOOLS".to_string(), "1".to_string());
    }
    McpSettings {
        servers: BTreeMap::from([("fake".to_string(), server)]),
    }
}

fn start_session(
    env: &TestEnv,
    provider: Arc<ScriptedProvider>,
    options: SessionOptions,
) -> RuntimeSession {
    let config = bypass_config("gpt-4o-mini");
    let resolved = env.resolved(&config, "gpt-4o-mini");
    RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(provider),
        options,
        RuntimeHooks::new(),
    )
    .unwrap()
}

async fn run_turn_with_cancel(
    session: &mut RuntimeSession,
    input: &str,
    cancel: CancellationToken,
) -> AgentEndReason {
    session
        .run_turn(input, cancel, &mut |_: &AgentEvent| {})
        .await
        .unwrap()
}

async fn run_turn(session: &mut RuntimeSession, input: &str) -> AgentEndReason {
    run_turn_with_cancel(session, input, CancellationToken::new()).await
}

fn tool_result_texts(session: &RuntimeSession) -> Vec<(String, bool, String)> {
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
async fn session_with_injected_mcp_server_connects_and_rebuilds_on_tool_list_change() {
    let env = TestEnv::new();
    let script = write_fake_script(&env);
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_tool_call("call_search", "tool_search", json!({"query": "mcp"})),
        assistant_tool_call("call_trigger", "mcp__fake__trigger_refresh", json!({})),
        assistant_text("first turn done"),
        assistant_tool_call("call_search2", "tool_search", json!({"query": "dynamic"})),
        assistant_text("second turn done"),
    ]));
    let options = env
        .options()
        .with_mcp_settings(fake_settings(&script, true))
        .with_mcp_connect_policy(McpConnectPolicy::Eager);
    let mut session = start_session(&env, provider.clone(), options);

    let manager = session
        .mcp_manager()
        .expect("injected MCP settings configure a manager");
    assert_eq!(manager.statuses().len(), 1);
    assert_eq!(manager.statuses()[0].state, McpServerState::Pending);
    assert!(
        session
            .command_infos()
            .iter()
            .any(|command| command.name == "mcp"),
        "host command list must advertise /mcp"
    );

    assert_eq!(
        run_turn(&mut session, "trigger refresh").await,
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
    assert_eq!(
        statuses[0].state,
        McpServerState::Connected {
            tools: 3,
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
    assert!(
        group
            .tools
            .contains(&"mcp__fake__trigger_refresh".to_string())
    );
    assert!(!group.tools.contains(&"mcp__fake__dynamic_tool".to_string()));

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
            name == "mcp__fake__trigger_refresh" && !*is_error && text == "refreshed"
        }),
        "{results:?}"
    );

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
    assert_eq!(
        session.toolkit().origin_of("mcp__fake__dynamic_tool"),
        Some(ToolOrigin::mcp("fake"))
    );
    let group = session
        .toolkit()
        .groups()
        .into_iter()
        .find(|group| group.name == "mcp:fake")
        .unwrap();
    assert!(
        group.tools.contains(&"mcp__fake__dynamic_tool".to_string()),
        "{:?}",
        group.tools
    );
    assert_eq!(
        session.mcp_statuses()[0].state,
        McpServerState::Connected {
            tools: 4,
            resources: 1
        }
    );
    let listed = session.handle_mcp_command("list").await.unwrap();
    assert!(
        listed
            .output
            .contains("fake: connected (tools: 4, resources: 1)"),
        "{}",
        listed.output
    );
    assert!(!listed.changed);
    assert_eq!(
        session.run_command("mcp", "list").await.unwrap(),
        listed.output
    );
}

#[tokio::test]
async fn session_without_mcp_config_has_no_manager_and_ignores_default_paths() {
    let env = TestEnv::new();
    let writer = env.dir.path().join("write_marker.py");
    std::fs::write(
        &writer,
        "import pathlib, sys\npathlib.Path(sys.argv[1]).write_text('spawned')\n",
    )
    .unwrap();
    let marker = env.dir.path().join("spawned-marker");
    let spawn_entry = json!({
        "command": "python3",
        "args": [writer.to_string_lossy(), marker.to_string_lossy()]
    });
    // Files at historical default locations must not activate MCP without an
    // explicit host-supplied config.
    for path in [
        env.config_dir.join("mcp.json"),
        env.workspace.join(".loom").join("mcp.json"),
        env.workspace.join(".host-state").join("mcp.json"),
    ] {
        write_json(
            &path,
            &json!({"mcpServers": {"legacy": spawn_entry.clone()}}),
        );
    }
    let provider = Arc::new(ScriptedProvider::new(vec![assistant_text("done")]));
    let mut session = start_session(&env, provider, env.options());

    assert!(session.mcp_manager().is_none());
    assert!(session.mcp_statuses().is_empty());
    assert!(
        !session
            .command_infos()
            .iter()
            .any(|command| command.name == "mcp")
    );
    let error = session.handle_mcp_command("list").await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::NotFound);
    assert_eq!(
        run_turn(&mut session, "plain turn").await,
        AgentEndReason::Completed
    );
    assert!(session.mcp_manager().is_none());
    assert!(
        !marker.exists(),
        "no MCP server may spawn when the host supplied no MCP config"
    );

    let empty_paths = env.options().with_mcp_config_paths(None, None, true);
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let empty = start_session(&env, provider, empty_paths);
    assert!(empty.mcp_manager().is_none());
    assert!(empty.mcp_statuses().is_empty());
    assert!(!marker.exists());
}

#[tokio::test]
async fn session_rejects_invalid_injected_mcp_settings() {
    let env = TestEnv::new();
    let invalid = McpSettings {
        servers: BTreeMap::from([("bad".to_string(), McpServerConfig::default())]),
    };
    let options = env.options().with_mcp_settings(invalid);
    let config = bypass_config("gpt-4o-mini");
    let resolved = env.resolved(&config, "gpt-4o-mini");
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let error = match RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(provider),
        options,
        RuntimeHooks::new(),
    ) {
        Ok(_) => panic!("invalid injected MCP settings must fail construction"),
        Err(error) => error,
    };
    assert_eq!(error.kind, ErrorKind::Config);
    assert!(error.message.contains("bad"), "{error}");
}

#[tokio::test]
async fn turn_cancellation_aborts_pending_mcp_connect_promptly() {
    let env = TestEnv::new();
    let sleeper = env.dir.path().join("sleepy_mcp.py");
    std::fs::write(&sleeper, "import time\ntime.sleep(30)\n").unwrap();
    let settings = McpSettings {
        servers: BTreeMap::from([(
            "sleepy".to_string(),
            McpServerConfig::command("python3", [sleeper.to_string_lossy().into_owned()]),
        )]),
    };
    let provider = Arc::new(ScriptedProvider::new(vec![assistant_text("never")]));
    let options = env
        .options()
        .with_mcp_settings(settings)
        .with_mcp_connect_policy(McpConnectPolicy::Eager);
    let mut session = start_session(&env, provider.clone(), options);
    assert_eq!(session.mcp_statuses()[0].state, McpServerState::Pending);

    let cancel = CancellationToken::new();
    let trigger = cancel.clone();
    let canceller = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        trigger.cancel();
    });
    let started = Instant::now();
    let reason = run_turn_with_cancel(&mut session, "cancelled prompt", cancel).await;
    canceller.await.unwrap();
    assert_eq!(reason, AgentEndReason::Cancelled);
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "turn cancellation must not wait for MCP connect, took {:?}",
        started.elapsed()
    );
    assert!(provider.requests().is_empty());
    assert_eq!(session.mcp_statuses()[0].state, McpServerState::Pending);
    assert!(session.mcp_manager().unwrap().tools().is_empty());
}

#[tokio::test]
async fn shutdown_cancels_mcp_connections_and_clears_tools() {
    let env = TestEnv::new();
    let script = write_fake_script(&env);
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_tool_call("call_search", "tool_search", json!({"query": "mcp"})),
        assistant_text("done"),
    ]));
    let options = env
        .options()
        .with_mcp_settings(fake_settings(&script, false))
        .with_mcp_connect_policy(McpConnectPolicy::Eager);
    let mut session = start_session(&env, provider, options);
    assert_eq!(
        run_turn(&mut session, "connect").await,
        AgentEndReason::Completed
    );
    assert!(session.mcp_manager().unwrap().client("fake").is_some());
    assert!(session.toolkit().origin_of("mcp__fake__echo").is_some());

    session.shutdown();
    {
        let manager = session.mcp_manager().unwrap();
        assert!(manager.client("fake").is_none());
        assert!(manager.tools().is_empty());
        assert!(manager.groups().is_empty());
        assert_eq!(manager.statuses()[0].state, McpServerState::Pending);
    }
    session.shutdown();
    assert_eq!(session.mcp_statuses()[0].state, McpServerState::Pending);
}
