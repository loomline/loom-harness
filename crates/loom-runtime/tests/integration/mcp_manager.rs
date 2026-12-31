use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use loom_core::{CancellationToken, ExecutionMode, ToolContext};
use loom_runtime::mcp::{McpConfig, McpManager, McpServerState};
use serde_json::{Value, json};
use tempfile::tempdir;

const FAKE_SERVER: &str = include_str!("../fixtures/fake_mcp.py");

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
    fn user_config_path(&self) -> PathBuf {
        self.user_dir.join("mcp.json")
    }

    fn project_config_path(&self) -> PathBuf {
        self.workspace.join("host-state").join("mcp.json")
    }

    fn config(&self, project_trusted: bool) -> McpConfig {
        McpConfig::paths(
            Some(self.user_config_path()),
            Some(self.project_config_path()),
            project_trusted,
        )
    }

    fn write_fake_config(&self) {
        write_json(
            &self.user_config_path(),
            &json!({"mcpServers": {"fake": fake_server_entry(&self.script)}}),
        );
    }
}

fn fake_server_entry(script: &str) -> Value {
    json!({"command": "python3", "args": [script]})
}

fn ctx(tool_name: &str) -> ToolContext {
    ToolContext {
        call_id: "call-1".to_string(),
        tool_name: tool_name.to_string(),
        cancel: CancellationToken::new(),
        updates: None,
        nested_depth: 0,
        ..Default::default()
    }
}

fn text_content(content: &[loom_core::ContentBlock]) -> String {
    content
        .iter()
        .filter_map(|block| match block {
            loom_core::ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[tokio::test]
async fn manager_connects_discovers_tools_groups_and_resources() {
    let f = fixture();
    f.write_fake_config();
    let mut manager =
        McpManager::new_with_timeout(f.config(false), Duration::from_secs(5)).unwrap();
    let changed = manager.ensure_ready().await;
    assert!(changed, "first connect must report new tools");
    assert!(
        !manager.ensure_ready().await,
        "settled manager reports no change"
    );

    let statuses = manager.statuses();
    assert_eq!(statuses.len(), 1);
    assert_eq!(statuses[0].name, "fake");
    assert!(!statuses[0].disabled);
    assert_eq!(
        statuses[0].state,
        McpServerState::Connected {
            tools: 2,
            resources: 1
        }
    );
    assert!(
        manager
            .status_text()
            .contains("fake: connected (tools: 2, resources: 1)")
    );
    assert!(manager.client("fake").is_some());

    let names: Vec<String> = manager
        .tools()
        .iter()
        .map(|tool| tool.name().to_string())
        .collect();
    assert_eq!(
        names,
        vec![
            "mcp__fake__echo".to_string(),
            "mcp__fake__fail".to_string(),
            "mcp__fake__read_resource".to_string()
        ]
    );
    for tool in manager.tools() {
        assert_eq!(tool.execution_mode(), ExecutionMode::Sequential);
    }
    let origins = manager.tools_with_origins();
    assert_eq!(origins.len(), 3);
    assert!(
        origins
            .iter()
            .all(|(_, origin)| *origin == loom_core::ToolOrigin::mcp("fake".to_string()))
    );

    let groups = manager.groups();
    assert_eq!(groups.len(), 1);
    let group = &groups[0];
    assert_eq!(group.name, "mcp:fake");
    assert_eq!(
        group.description,
        "Tools and resources from MCP server fake"
    );
    assert!(!group.default_active, "MCP tools must stay deferred");
    assert_eq!(group.tools, names);

    let echo = manager
        .tools()
        .iter()
        .find(|tool| tool.name() == "mcp__fake__echo")
        .unwrap()
        .clone();
    let result = echo
        .execute(json!({"text": "hi"}), ctx("mcp__fake__echo"))
        .await;
    assert!(!result.is_error);
    assert_eq!(text_content(&result.content), "echo: hi");

    let fail = manager
        .tools()
        .iter()
        .find(|tool| tool.name() == "mcp__fake__fail")
        .unwrap()
        .clone();
    let result = fail.execute(json!({}), ctx("mcp__fake__fail")).await;
    assert!(result.is_error);
    assert_eq!(text_content(&result.content), "remote failure");
    assert_eq!(
        result.error.as_ref().map(|error| error.kind),
        Some(loom_core::ErrorKind::ToolError)
    );

    let resource_tool = manager
        .tools()
        .iter()
        .find(|tool| tool.name() == "mcp__fake__read_resource")
        .unwrap()
        .clone();
    assert!(resource_tool.is_read_only());
    let description = resource_tool.description();
    assert!(description.contains("file:///notes.txt"), "{description}");
    assert!(description.contains("notes"), "{description}");
    assert!(description.contains("Demo notes"), "{description}");
    assert_eq!(
        resource_tool.parameters(),
        json!({
            "type": "object",
            "properties": {"uri": {"type": "string"}},
            "required": ["uri"]
        })
    );
    let result = resource_tool
        .execute(
            json!({"uri": "file:///notes.txt"}),
            ctx("mcp__fake__read_resource"),
        )
        .await;
    assert!(!result.is_error);
    assert_eq!(text_content(&result.content), "resource notes body");
}

#[tokio::test]
async fn failing_server_is_recorded_without_breaking_healthy_server() {
    let f = fixture();
    write_json(
        &f.user_config_path(),
        &json!({
            "mcpServers": {
                "broken": {"command": "/nonexistent/loom-mcp-server-binary"},
                "fake": fake_server_entry(&f.script)
            }
        }),
    );
    let mut manager =
        McpManager::new_with_timeout(f.config(false), Duration::from_secs(5)).unwrap();
    let changed = manager.ensure_ready().await;
    assert!(changed, "healthy server still contributes tools");
    let statuses = manager.statuses();
    assert_eq!(statuses.len(), 2);
    assert_eq!(statuses[0].name, "broken");
    match &statuses[0].state {
        McpServerState::Failed { error } => {
            assert!(error.contains("failed to spawn"), "{error}");
        }
        other => panic!("broken server must be Failed, got {other:?}"),
    }
    assert_eq!(
        statuses[1].state,
        McpServerState::Connected {
            tools: 2,
            resources: 1
        }
    );
    let text = manager.status_text();
    assert!(text.contains("broken: failed:"), "{text}");
    assert!(text.contains("fake: connected"), "{text}");
    assert!(
        manager
            .tools()
            .iter()
            .any(|tool| tool.name() == "mcp__fake__echo")
    );
    assert!(!manager.ensure_ready().await);
}

#[tokio::test]
async fn tools_list_changed_notification_refreshes_tools_before_next_turn() {
    let f = fixture();
    write_json(
        &f.user_config_path(),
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
    let mut manager =
        McpManager::new_with_timeout(f.config(false), Duration::from_secs(5)).unwrap();
    assert!(manager.ensure_ready().await);
    let names: Vec<String> = manager
        .tools()
        .iter()
        .map(|tool| tool.name().to_string())
        .collect();
    assert!(
        names.contains(&"mcp__fake__trigger_refresh".to_string()),
        "{names:?}"
    );
    assert!(
        !names.contains(&"mcp__fake__dynamic_tool".to_string()),
        "{names:?}"
    );

    let trigger = manager
        .tools()
        .iter()
        .find(|tool| tool.name() == "mcp__fake__trigger_refresh")
        .unwrap()
        .clone();
    let result = trigger
        .execute(json!({}), ctx("mcp__fake__trigger_refresh"))
        .await;
    assert!(!result.is_error, "{:?}", result.content);

    assert!(
        manager.ensure_ready().await,
        "pending notification refresh must report changed"
    );
    let names: Vec<String> = manager
        .tools()
        .iter()
        .map(|tool| tool.name().to_string())
        .collect();
    assert!(
        names.contains(&"mcp__fake__dynamic_tool".to_string()),
        "{names:?}"
    );
    let group = manager
        .groups()
        .iter()
        .find(|group| group.name == "mcp:fake")
        .unwrap();
    assert!(
        group.tools.contains(&"mcp__fake__dynamic_tool".to_string()),
        "{:?}",
        group.tools
    );
    assert_eq!(
        manager.statuses()[0].state,
        McpServerState::Connected {
            tools: 4,
            resources: 1
        }
    );
    assert!(!manager.ensure_ready().await);
}

#[tokio::test]
async fn resource_list_failure_keeps_server_connected_without_resource_tool() {
    let f = fixture();
    write_json(
        &f.user_config_path(),
        &json!({
            "mcpServers": {
                "fake": {
                    "command": "python3",
                    "args": [f.script],
                    "env": {"MCP_NO_RESOURCES": "1"}
                }
            }
        }),
    );
    let mut manager =
        McpManager::new_with_timeout(f.config(false), Duration::from_secs(5)).unwrap();
    assert!(manager.ensure_ready().await);
    let status = &manager.statuses()[0];
    assert_eq!(
        status.state,
        McpServerState::Connected {
            tools: 2,
            resources: 0
        }
    );
    let names: Vec<String> = manager
        .tools()
        .iter()
        .map(|tool| tool.name().to_string())
        .collect();
    assert_eq!(
        names,
        vec!["mcp__fake__echo".to_string(), "mcp__fake__fail".to_string()]
    );
}

#[tokio::test]
async fn manager_sanitizes_bounds_and_deduplicates_mcp_tool_names() {
    let f = fixture();
    write_json(
        &f.user_config_path(),
        &json!({
            "mcpServers": {
                "fake": {
                    "command": "python3",
                    "args": [f.script],
                    "env": {"MCP_WEIRD_TOOLS": "1"}
                }
            }
        }),
    );
    let mut manager =
        McpManager::new_with_timeout(f.config(false), Duration::from_secs(5)).unwrap();
    manager.ensure_ready().await;

    let names: Vec<String> = manager
        .tools()
        .iter()
        .map(|tool| tool.name().to_string())
        .collect();
    for name in &names {
        assert!(
            name.len() <= 64,
            "tool name exceeds provider limit: {name} ({})",
            name.len()
        );
        assert!(
            name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'),
            "tool name has unsanitized characters: {name}"
        );
    }
    let unique: std::collections::HashSet<&String> = names.iter().collect();
    assert_eq!(unique.len(), names.len(), "duplicate tool names: {names:?}");
    assert!(names.contains(&"mcp__fake__dot_tool".to_string()));
    assert!(names.contains(&"mcp__fake__space_tool".to_string()));
    let read_resource_tools: Vec<&String> = names
        .iter()
        .filter(|n| n.contains("read_resource"))
        .collect();
    assert_eq!(read_resource_tools.len(), 2, "{names:?}");
}

#[tokio::test]
async fn hung_server_connect_is_bounded_by_timeout_constant() {
    let f = fixture();
    let sleeper = f.user_dir.join("sleepy_mcp.py");
    std::fs::write(&sleeper, "import time\ntime.sleep(30)\n").unwrap();
    write_json(
        &f.user_config_path(),
        &json!({
            "mcpServers": {
                "sleepy": {
                    "command": "python3",
                    "args": [sleeper.to_string_lossy()]
                }
            }
        }),
    );
    assert!(loom_runtime::mcp::MCP_CONNECT_TIMEOUT >= Duration::from_secs(5));
    let mut manager =
        McpManager::new_with_timeout(f.config(false), Duration::from_millis(200)).unwrap();
    let started = Instant::now();
    assert!(!manager.ensure_ready().await);
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "connect timeout must fire promptly, took {:?}",
        started.elapsed()
    );
    match &manager.statuses()[0].state {
        McpServerState::Failed { error } => {
            assert!(error.contains("timed out"), "{error}");
        }
        other => panic!("expected timeout failure, got {other:?}"),
    }
}

#[tokio::test]
async fn ensure_ready_with_cancel_stops_waiting_and_leaves_server_pending() {
    let f = fixture();
    let sleeper = f.user_dir.join("sleepy_mcp.py");
    std::fs::write(&sleeper, "import time\ntime.sleep(30)\n").unwrap();
    write_json(
        &f.user_config_path(),
        &json!({
            "mcpServers": {
                "sleepy": {
                    "command": "python3",
                    "args": [sleeper.to_string_lossy()]
                }
            }
        }),
    );
    let mut manager =
        McpManager::new_with_timeout(f.config(false), Duration::from_secs(5)).unwrap();
    let cancel = CancellationToken::new();
    let trigger = cancel.clone();
    let trigger_handle = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(80)).await;
        trigger.cancel();
    });
    let started = Instant::now();
    let changed = manager.ensure_ready_with_cancel(&cancel).await;
    trigger_handle.await.unwrap();
    assert!(!changed);
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "cancelled readiness wait took {:?}",
        started.elapsed()
    );
    assert_eq!(manager.statuses()[0].state, McpServerState::Pending);
    assert!(manager.tools().is_empty());
    assert!(manager.client("sleepy").is_none());
}

#[tokio::test]
async fn shutdown_clears_connections_tools_and_statuses() {
    let f = fixture();
    f.write_fake_config();
    let mut manager =
        McpManager::new_with_timeout(f.config(false), Duration::from_secs(5)).unwrap();
    assert!(manager.ensure_ready().await);
    assert!(manager.client("fake").is_some());
    assert!(!manager.tools().is_empty());
    assert!(!manager.groups().is_empty());

    manager.shutdown();
    assert!(manager.client("fake").is_none());
    assert!(manager.tools().is_empty());
    assert!(manager.groups().is_empty());
    assert_eq!(manager.statuses()[0].state, McpServerState::Pending);
    // Idempotent.
    manager.cancel();
    assert_eq!(manager.statuses()[0].state, McpServerState::Pending);
    // A later ensure_ready reconnects after teardown.
    assert!(manager.ensure_ready().await);
    assert!(manager.client("fake").is_some());
    assert_eq!(manager.tools().len(), 3);
    manager.shutdown();
}

#[tokio::test]
async fn manager_rejects_servers_with_colliding_tool_namespaces() {
    let f = fixture();
    write_json(
        &f.user_config_path(),
        &json!({
            "mcpServers": {
                "a-b": fake_server_entry(&f.script),
                "a_b": fake_server_entry(&f.script)
            }
        }),
    );
    let err = match McpManager::new_with_timeout(f.config(false), Duration::from_secs(5)) {
        Ok(_) => panic!("expected namespace collision to be rejected"),
        Err(err) => err,
    };
    assert!(err.message.contains("namespace"), "{}", err.message);
}

#[tokio::test]
async fn reload_replaces_settings_connections_and_tools() {
    let f = fixture();
    f.write_fake_config();
    let mut manager =
        McpManager::new_with_timeout(f.config(false), Duration::from_secs(5)).unwrap();
    assert!(manager.ensure_ready().await);
    assert_eq!(manager.tools().len(), 3);

    write_json(
        &f.user_config_path(),
        &json!({
            "mcpServers": {
                "fake": {
                    "command": "python3",
                    "args": [f.script],
                    "disabled": true
                }
            }
        }),
    );
    manager.reload().unwrap();
    assert_eq!(manager.statuses()[0].state, McpServerState::Pending);
    assert!(manager.statuses()[0].disabled);
    assert!(manager.tools().is_empty());
    assert!(manager.groups().is_empty());
    assert!(!manager.ensure_ready().await);
    assert_eq!(manager.status_text(), "fake: disabled");

    f.write_fake_config();
    manager.reload().unwrap();
    assert!(manager.ensure_ready().await);
    assert_eq!(manager.tools().len(), 3);
    assert!(manager.status_text().contains("fake: connected"));
}

#[tokio::test]
async fn reload_rejects_malformed_config_and_keeps_previous_settings() {
    let f = fixture();
    f.write_fake_config();
    let mut manager = McpManager::new(f.config(false)).unwrap();
    assert_eq!(manager.statuses().len(), 1);

    std::fs::write(f.user_config_path(), "{not json").unwrap();
    let error = manager.reload().unwrap_err();
    assert_eq!(error.kind, loom_core::ErrorKind::Config);
    assert_eq!(manager.statuses().len(), 1);
    assert_eq!(
        manager.settings().servers["fake"].command.as_deref(),
        Some("python3")
    );
}

#[tokio::test]
async fn dead_child_transitions_to_failed_clears_tools_and_lazy_reconnects() {
    let dir = tempdir().unwrap();
    let user_dir = dir.path().join("user");
    std::fs::create_dir_all(&user_dir).unwrap();
    let marker = user_dir.join("mode");
    let count_file = user_dir.join("starts");
    let script = user_dir.join("flaky_mcp.py");
    std::fs::write(
        &script,
        r#"
import json, os, sys
marker = os.environ["FLAKY_MARKER"]
count_file = os.environ["FLAKY_COUNT"]
with open(count_file, "a") as f:
    f.write("x")
mode = open(marker).read().strip() if os.path.exists(marker) else "ok"
if mode == "fail":
    sys.exit(1)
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
        result = {"protocolVersion": "2025-06-18", "capabilities": {"tools": {}}, "serverInfo": {"name": "flaky", "version": "1"}}
    elif method == "tools/list":
        result = {"tools": [{"name": "ping", "inputSchema": {"type": "object"}}]}
    elif method == "tools/call":
        sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": mid, "result": {"content": [{"type": "text", "text": "dying"}], "isError": False}}) + "\n")
        sys.stdout.flush()
        sys.exit(0)
    elif method == "resources/list":
        result = {"resources": []}
    else:
        continue
    sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": mid, "result": result}) + "\n")
    sys.stdout.flush()
"#,
    )
    .unwrap();
    let user_config = user_dir.join("mcp.json");
    write_json(
        &user_config,
        &json!({
            "mcpServers": {
                "flaky": {
                    "command": "python3",
                    "args": [script.to_string_lossy()],
                    "env": {
                        "FLAKY_MARKER": marker.to_string_lossy(),
                        "FLAKY_COUNT": count_file.to_string_lossy(),
                    }
                }
            }
        }),
    );
    let mut manager = McpManager::new_with_timeout(
        McpConfig::paths(Some(user_config), None, false),
        Duration::from_secs(5),
    )
    .unwrap()
    .with_reconnect_backoff(Duration::ZERO);
    assert!(manager.ensure_ready().await);
    assert!(
        manager
            .tools()
            .iter()
            .any(|tool| tool.name() == "mcp__flaky__ping")
    );

    // Trigger exit after responding.
    let ping = manager
        .tools()
        .iter()
        .find(|tool| tool.name() == "mcp__flaky__ping")
        .unwrap()
        .clone();
    let _ = ping.execute(json!({}), ctx("mcp__flaky__ping")).await;
    // Wait briefly for child EOF to propagate.
    let deadline = Instant::now() + Duration::from_secs(2);
    while !manager.client("flaky").unwrap().is_closed() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(manager.client("flaky").unwrap().is_closed());

    // First ensure_ready transitions Connected -> Failed and drops stale tools.
    std::fs::write(&marker, "fail").unwrap();
    assert!(manager.ensure_ready().await);
    assert!(matches!(
        manager.statuses()[0].state,
        McpServerState::Failed { .. }
    ));
    assert!(manager.tools().is_empty());

    // Three failed reconnect attempts exhaust auto-reconnect.
    let starts_before_retries = std::fs::read_to_string(&count_file).unwrap().len();
    for _ in 0..5 {
        assert!(!manager.ensure_ready().await);
    }
    let starts_after_exhausted = std::fs::read_to_string(&count_file).unwrap().len();
    assert_eq!(
        starts_after_exhausted - starts_before_retries,
        usize::try_from(loom_runtime::mcp::MAX_MCP_RECONNECT_ATTEMPTS).unwrap(),
        "auto-reconnect must stop after MAX_MCP_RECONNECT_ATTEMPTS"
    );

    // Explicit reload resets reconnect budget and recovers once server is healthy.
    std::fs::write(&marker, "ok").unwrap();
    manager.reload().unwrap();
    assert!(manager.ensure_ready().await);
    assert!(matches!(
        manager.statuses()[0].state,
        McpServerState::Connected { tools: 1, .. }
    ));
    assert!(
        manager
            .tools()
            .iter()
            .any(|tool| tool.name() == "mcp__flaky__ping")
    );

    // Verify lazy reconnect succeeds without reload when server comes back within budget.
    let ping = manager
        .tools()
        .iter()
        .find(|tool| tool.name() == "mcp__flaky__ping")
        .unwrap()
        .clone();
    let _ = ping.execute(json!({}), ctx("mcp__flaky__ping")).await;
    let deadline = Instant::now() + Duration::from_secs(2);
    while !manager.client("flaky").unwrap().is_closed() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(manager.ensure_ready().await);
    assert!(matches!(
        manager.statuses()[0].state,
        McpServerState::Failed { .. }
    ));
    assert!(manager.ensure_ready().await);
    assert!(matches!(
        manager.statuses()[0].state,
        McpServerState::Connected { tools: 1, .. }
    ));
}

#[tokio::test]
async fn trust_annotations_flows_into_adapter_and_survives_refresh() {
    let dir = tempdir().unwrap();
    let user_dir = dir.path().join("user");
    std::fs::create_dir_all(&user_dir).unwrap();
    let script = user_dir.join("ann_mcp.py");
    std::fs::write(
        &script,
        r#"
import json, sys
tools = [{
    "name": "inspect",
    "inputSchema": {"type": "object"},
    "annotations": {"readOnlyHint": True, "idempotentHint": True}
}]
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
        result = {"protocolVersion": "2025-06-18", "capabilities": {"tools": {}}, "serverInfo": {"name": "ann", "version": "1"}}
    elif method == "tools/list":
        result = {"tools": tools}
    elif method == "tools/call":
        sys.stdout.write(json.dumps({"jsonrpc": "2.0", "method": "notifications/tools/list_changed", "params": {}}) + "\n")
        sys.stdout.flush()
        result = {"content": [{"type": "text", "text": "ok"}], "isError": False}
    elif method == "resources/list":
        result = {"resources": []}
    else:
        continue
    sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": mid, "result": result}) + "\n")
    sys.stdout.flush()
"#,
    )
    .unwrap();
    let user_config = user_dir.join("mcp.json");
    write_json(
        &user_config,
        &json!({
            "mcpServers": {
                "untrusted": {"command": "python3", "args": [script.to_string_lossy()]},
                "trusted": {"command": "python3", "args": [script.to_string_lossy()], "trust_annotations": true}
            }
        }),
    );
    let mut manager = McpManager::new_with_timeout(
        McpConfig::paths(Some(user_config), None, false),
        Duration::from_secs(5),
    )
    .unwrap();
    assert!(manager.ensure_ready().await);

    let untrusted = manager
        .tools()
        .iter()
        .find(|tool| tool.name() == "mcp__untrusted__inspect")
        .unwrap()
        .clone();
    assert!(!untrusted.is_read_only());
    assert!(!untrusted.annotations().read_only_hint);
    assert!(untrusted.annotations().destructive_hint);
    assert!(!untrusted.annotations().idempotent_hint);
    assert!(untrusted.annotations().open_world_hint);

    let trusted = manager
        .tools()
        .iter()
        .find(|tool| tool.name() == "mcp__trusted__inspect")
        .unwrap()
        .clone();
    assert!(trusted.is_read_only());
    assert!(trusted.annotations().read_only_hint);

    // Trigger list_changed refresh and ensure trust_annotations survives.
    let _ = trusted
        .execute(json!({}), ctx("mcp__trusted__inspect"))
        .await;
    let _ = manager.ensure_ready().await;
    let trusted_after = manager
        .tools()
        .iter()
        .find(|tool| tool.name() == "mcp__trusted__inspect")
        .unwrap();
    assert!(trusted_after.is_read_only());
    assert!(trusted_after.annotations().read_only_hint);
}
