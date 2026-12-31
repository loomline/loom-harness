use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use loom_coding_agent::mcp::{McpManager, McpServerState, user_mcp_config_path};
use loom_coding_agent::tools::toolkit_with_tool_search;
use loom_core::{CancellationToken, ExecutionMode, ToolContext, Toolkit};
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
    write_json(
        &user_mcp_config_path(&f.user_dir),
        &json!({"mcpServers": {"fake": fake_server_entry(&f.script)}}),
    );
    let mut manager =
        McpManager::new_with_timeout(&f.workspace, &f.user_dir, false, Duration::from_secs(5))
            .unwrap();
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
        .unwrap();
    let result = echo
        .execute(json!({"text": "hi"}), ctx("mcp__fake__echo"))
        .await;
    assert!(!result.is_error);
    assert_eq!(text_content(&result.content), "echo: hi");
    // The remote tool name stays unprefixed on the wire.
    let remote_name_hint = echo.description();
    assert_eq!(remote_name_hint, "Echo text");

    let fail = manager
        .tools()
        .iter()
        .find(|tool| tool.name() == "mcp__fake__fail")
        .unwrap();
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
        .unwrap();
    let description = resource_tool.description();
    assert!(description.contains("file:///notes.txt"), "{description}");
    assert!(description.contains("notes"), "{description}");
    assert!(description.contains("Demo notes"), "{description}");
    assert!(description.contains("`uri`"), "{description}");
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

    let missing = resource_tool
        .execute(
            json!({"uri": "file:///missing"}),
            ctx("mcp__fake__read_resource"),
        )
        .await;
    assert!(missing.is_error);
    assert!(
        text_content(&missing.content).contains("resource not found"),
        "{:?}",
        missing.content
    );

    let bad_args = resource_tool
        .execute(json!({}), ctx("mcp__fake__read_resource"))
        .await;
    assert!(bad_args.is_error);
}

#[tokio::test]
async fn tool_search_activates_default_inactive_mcp_group() {
    let f = fixture();
    write_json(
        &user_mcp_config_path(&f.user_dir),
        &json!({"mcpServers": {"fake": fake_server_entry(&f.script)}}),
    );
    let mut manager =
        McpManager::new_with_timeout(&f.workspace, &f.user_dir, false, Duration::from_secs(5))
            .unwrap();
    manager.ensure_ready().await;

    let toolkit = toolkit_with_tool_search(manager.tools().to_vec(), manager.groups().to_vec());
    let active_names = |toolkit: &Toolkit| -> Vec<String> {
        toolkit
            .active_definitions()
            .into_iter()
            .map(|definition| definition.name)
            .collect()
    };
    let before = active_names(&toolkit);
    assert!(before.contains(&"tool_search".to_string()), "{before:?}");
    assert!(
        !before.iter().any(|name| name.starts_with("mcp__")),
        "{before:?}"
    );

    let search = toolkit
        .all_tools()
        .into_iter()
        .find(|tool| tool.name() == "tool_search")
        .expect("tool_search is injected for groups");
    let result = search
        .execute(json!({"query": "mcp"}), ctx("tool_search"))
        .await;
    assert!(!result.is_error);
    let text = text_content(&result.content);
    assert!(text.contains("mcp:fake"), "{text}");
    assert!(text.contains("mcp__fake__echo"), "{text}");

    let after = active_names(&toolkit);
    assert!(after.contains(&"mcp__fake__echo".to_string()), "{after:?}");
    assert!(
        after.contains(&"mcp__fake__read_resource".to_string()),
        "{after:?}"
    );
}

#[tokio::test]
async fn resource_list_failure_keeps_server_connected_without_resource_tool() {
    let f = fixture();
    write_json(
        &user_mcp_config_path(&f.user_dir),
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
        McpManager::new_with_timeout(&f.workspace, &f.user_dir, false, Duration::from_secs(5))
            .unwrap();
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
    assert_eq!(
        manager.groups()[0].tools,
        vec!["mcp__fake__echo".to_string(), "mcp__fake__fail".to_string()]
    );
}

#[tokio::test]
async fn failing_server_is_recorded_without_breaking_healthy_server() {
    let f = fixture();
    write_json(
        &user_mcp_config_path(&f.user_dir),
        &json!({
            "mcpServers": {
                "broken": {"command": "/nonexistent/loom-mcp-server-binary"},
                "fake": fake_server_entry(&f.script)
            }
        }),
    );
    let mut manager =
        McpManager::new_with_timeout(&f.workspace, &f.user_dir, false, Duration::from_secs(5))
            .unwrap();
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
    let mut manager =
        McpManager::new_with_timeout(&f.workspace, &f.user_dir, false, Duration::from_secs(5))
            .unwrap();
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
    assert_eq!(
        manager.statuses()[0].state,
        McpServerState::Connected {
            tools: 3,
            resources: 1
        }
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
async fn idle_list_changed_notification_refreshes_tools_without_request() {
    let f = fixture();
    let script = f.user_dir.join("idle_refresh_mcp.py");
    std::fs::write(
        &script,
        r#"
import json
import sys
import threading
import time

refreshed = False
started = False

def emit_later():
    global refreshed
    time.sleep(0.1)
    refreshed = True
    sys.stdout.write(json.dumps({"jsonrpc": "2.0", "method": "notifications/tools/list_changed", "params": {"reason": "idle"}}) + "\n")
    sys.stdout.flush()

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
        result = {
            "protocolVersion": "2025-06-18",
            "capabilities": {"tools": {}, "resources": {}},
            "serverInfo": {"name": "idle-mcp", "version": "1.0.0"},
        }
    elif method == "tools/list":
        tools = [{"name": "echo", "description": "Echo", "inputSchema": {"type": "object"}}]
        if refreshed:
            tools.append({"name": "dynamic_tool", "description": "Added while idle", "inputSchema": {"type": "object"}})
        result = {"tools": tools}
    elif method == "resources/list":
        result = {"resources": []}
        if not started:
            started = True
            threading.Thread(target=emit_later, daemon=True).start()
    else:
        sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": mid, "error": {"code": -32601, "message": "method not found"}}) + "\n")
        sys.stdout.flush()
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
                "idle": {
                    "command": "python3",
                    "args": [script.to_string_lossy()]
                }
            }
        }),
    );
    let mut manager =
        McpManager::new_with_timeout(&f.workspace, &f.user_dir, false, Duration::from_secs(5))
            .unwrap();
    assert!(manager.ensure_ready().await);
    let initial: Vec<String> = manager
        .tools()
        .iter()
        .map(|tool| tool.name().to_string())
        .collect();
    assert!(
        !initial.contains(&"mcp__idle__dynamic_tool".to_string()),
        "{initial:?}"
    );

    // The server emits list_changed after a delay with no client request in
    // flight; the background reader must deliver it to the manager listener.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        manager.ensure_ready().await,
        "idle notification refresh must report changed"
    );
    let names: Vec<String> = manager
        .tools()
        .iter()
        .map(|tool| tool.name().to_string())
        .collect();
    assert!(
        names.contains(&"mcp__idle__dynamic_tool".to_string()),
        "{names:?}"
    );
    assert!(!manager.ensure_ready().await);
}

#[tokio::test]
async fn refresh_failure_keeps_previous_tools_and_surfaces_last_error_in_status() {
    let f = fixture();
    let flaky = f.user_dir.join("flaky_mcp.py");
    std::fs::write(
        &flaky,
        r#"
import json
import sys

list_calls = 0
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
        result = {
            "protocolVersion": "2025-06-18",
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "flaky", "version": "1"},
        }
    elif method == "tools/list":
        list_calls += 1
        if list_calls == 1:
            result = {
                "tools": [
                    {"name": "alpha", "description": "Alpha", "inputSchema": {"type": "object"}},
                    {"name": "trigger", "description": "Trigger", "inputSchema": {"type": "object"}},
                ]
            }
        else:
            sys.stdout.write(json.dumps({
                "jsonrpc": "2.0",
                "id": mid,
                "error": {"code": -32603, "message": "refresh failed"},
            }) + "\n")
            sys.stdout.flush()
            continue
    elif method == "resources/list":
        sys.stdout.write(json.dumps({
            "jsonrpc": "2.0",
            "id": mid,
            "error": {"code": -32601, "message": "resources not supported"},
        }) + "\n")
        sys.stdout.flush()
        continue
    elif method == "tools/call":
        if msg["params"]["name"] == "trigger":
            sys.stdout.write(json.dumps({
                "jsonrpc": "2.0",
                "method": "notifications/tools/list_changed",
            }) + "\n")
            sys.stdout.flush()
            result = {"content": [{"type": "text", "text": "triggered"}], "isError": False}
        else:
            sys.stdout.write(json.dumps({
                "jsonrpc": "2.0",
                "id": mid,
                "error": {"code": -32602, "message": "unknown tool"},
            }) + "\n")
            sys.stdout.flush()
            continue
    else:
        sys.stdout.write(json.dumps({
            "jsonrpc": "2.0",
            "id": mid,
            "error": {"code": -32601, "message": "method not found"},
        }) + "\n")
        sys.stdout.flush()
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
                "flaky": {
                    "command": "python3",
                    "args": [flaky.to_string_lossy()]
                }
            }
        }),
    );
    let mut manager =
        McpManager::new_with_timeout(&f.workspace, &f.user_dir, false, Duration::from_secs(5))
            .unwrap();
    assert!(manager.ensure_ready().await);
    let trigger = manager
        .tools()
        .iter()
        .find(|tool| tool.name() == "mcp__flaky__trigger")
        .unwrap()
        .clone();
    let result = trigger.execute(json!({}), ctx("mcp__flaky__trigger")).await;
    assert!(!result.is_error, "{:?}", result.content);

    assert!(!manager.ensure_ready().await);
    let names: Vec<String> = manager
        .tools()
        .iter()
        .map(|tool| tool.name().to_string())
        .collect();
    assert!(
        names.contains(&"mcp__flaky__alpha".to_string()),
        "{names:?}"
    );
    let status = &manager.statuses()[0];
    assert_eq!(
        status.state,
        McpServerState::Connected {
            tools: 2,
            resources: 0
        }
    );
    assert_eq!(
        status.last_error.as_deref(),
        Some("mcp error -32603: refresh failed")
    );
    let text = manager.status_text();
    assert!(
        text.contains("flaky: connected (tools: 2, resources: 0)"),
        "{text}"
    );
    assert!(
        text.contains("last error: mcp error -32603: refresh failed"),
        "{text}"
    );
    assert!(!manager.ensure_ready().await);
}

#[tokio::test]
async fn hung_server_connect_is_bounded_by_timeout_constant() {
    let f = fixture();
    let sleeper = f.user_dir.join("sleepy_mcp.py");
    std::fs::write(&sleeper, "import time\ntime.sleep(30)\n").unwrap();
    write_json(
        &user_mcp_config_path(&f.user_dir),
        &json!({
            "mcpServers": {
                "sleepy": {
                    "command": "python3",
                    "args": [sleeper.to_string_lossy()]
                }
            }
        }),
    );
    assert!(loom_coding_agent::mcp::MCP_CONNECT_TIMEOUT >= Duration::from_secs(5));
    let mut manager =
        McpManager::new_with_timeout(&f.workspace, &f.user_dir, false, Duration::from_millis(200))
            .unwrap();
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
async fn manager_sanitizes_bounds_and_deduplicates_mcp_tool_names() {
    let f = fixture();
    write_json(
        &user_mcp_config_path(&f.user_dir),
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
        McpManager::new_with_timeout(&f.workspace, &f.user_dir, false, Duration::from_secs(5))
            .unwrap();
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
    // The synthetic resource tool and a remote `read_resource` tool must both
    // exist under distinct names.
    let read_resource_tools: Vec<&String> = names
        .iter()
        .filter(|n| n.contains("read_resource"))
        .collect();
    assert_eq!(read_resource_tools.len(), 2, "{names:?}");

    let dotted = manager
        .tools()
        .iter()
        .find(|tool| tool.name() == "mcp__fake__dot_tool")
        .unwrap()
        .clone();
    let result = dotted.execute(json!({}), ctx("mcp__fake__dot_tool")).await;
    assert!(!result.is_error);
    assert_eq!(text_content(&result.content), "called: dot.tool");
}

#[tokio::test]
async fn manager_rejects_servers_with_colliding_tool_namespaces() {
    let f = fixture();
    write_json(
        &user_mcp_config_path(&f.user_dir),
        &json!({
            "mcpServers": {
                "a-b": fake_server_entry(&f.script),
                "a_b": fake_server_entry(&f.script)
            }
        }),
    );
    let err = match McpManager::new_with_timeout(
        &f.workspace,
        &f.user_dir,
        false,
        Duration::from_secs(5),
    ) {
        Ok(_) => panic!("expected namespace collision to be rejected"),
        Err(err) => err,
    };
    assert!(err.message.contains("namespace"), "{}", err.message);
}
