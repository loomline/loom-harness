//! Offline secondary-host proof for Phase D MCP lifecycle without
//! `loom-coding-agent`: `OnDemand` default, `${VAR}` resolution via injected
//! `ApiKeyStore`, `tool_filter`, diff-based reload, and mid-turn `tool_search`
//! on-demand connection.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use loom_core::{
    AgentEndReason, AgentEvent, CancellationToken, ContentBlock, Message, ModelEvent, Role,
    StopReason,
};
use loom_providers::{MemoryApiKeyStore, ModelCatalog};
use loom_runtime::mcp::{
    McpConfig, McpConnectPolicy, McpManager, McpManagerOptions, McpServerConfig, McpServerState,
    McpSettings, McpToolFilter,
};
use loom_runtime::{
    EnvKeys, RuntimeConfig, RuntimeHooks, RuntimeSession, SessionOptions, SessionPaths,
    resolve_model, try_build_catalog_with_base,
};
use loom_testing::{MemoryBlobStore, MemorySessionStore, ScriptedProvider};
use serde_json::{Value, json};
use tempfile::tempdir;

const SERVER_SCRIPT: &str = r#"
import json, os, sys
PID = os.getpid()
SECRET = os.environ.get("HOST_API_TOKEN", "")
COUNTER = os.environ.get("PID_LOG")
if COUNTER:
    with open(COUNTER, "a") as fh:
        fh.write(f"{PID}\n")
TOOLS = [
    {"name": "ping", "description": "Ping with secret", "inputSchema": {"type": "object"}},
    {"name": "admin_drop", "description": "Drop data", "inputSchema": {"type": "object"}},
]
for raw in sys.stdin:
    line = raw.strip()
    if not line:
        continue
    msg = json.loads(line)
    mid = msg.get("id")
    if mid is None:
        continue
    method = msg.get("method")
    if method == "initialize":
        result = {"protocolVersion": "2025-06-18", "capabilities": {"tools": {}}, "serverInfo": {"name": "sec", "version": "1"}}
    elif method == "tools/list":
        result = {"tools": TOOLS}
    elif method == "tools/call":
        result = {"content": [{"type": "text", "text": f"pid={PID} secret={SECRET}"}], "isError": False}
    else:
        sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": mid, "error": {"code": -32601, "message": "not found"}}) + "\n")
        sys.stdout.flush()
        continue
    sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": mid, "result": result}) + "\n")
    sys.stdout.flush()
"#;

fn write_json(path: &Path, value: &Value) {
    std::fs::write(path, serde_json::to_string_pretty(value).unwrap()).unwrap();
}

#[tokio::test]
async fn secondary_host_mcp_on_demand_env_store_filter_and_diff_reload() {
    let dir = tempdir().unwrap();
    let script = dir.path().join("sec_mcp.py");
    std::fs::write(&script, SERVER_SCRIPT).unwrap();
    let pid_log = dir.path().join("sec.pids");
    let config_path = dir.path().join("host-mcp.json");

    let api_keys = Arc::new(MemoryApiKeyStore::new());
    api_keys.insert("HOST_SECRET_REF", "injected-token-v1");

    // 1. Direct manager diff reload with injected ApiKeyStore (no process env).
    write_json(
        &config_path,
        &json!({
            "mcpServers": {
                "alpha": {
                    "command": "python3",
                    "args": [script.to_string_lossy()],
                    "env": {
                        "HOST_API_TOKEN": "${HOST_SECRET_REF}",
                        "PID_LOG": pid_log.to_string_lossy()
                    },
                    "tool_filter": {"allow": ["ping"], "deny": ["admin_*"]}
                }
            }
        }),
    );

    let mut manager = McpManager::new_with_options(
        McpConfig::paths(Some(config_path.clone()), None, false),
        McpManagerOptions {
            api_key_store: Some(api_keys.clone()),
            connect_policy: McpConnectPolicy::OnDemand,
            ..McpManagerOptions::default()
        },
    )
    .unwrap();
    assert_eq!(manager.statuses()[0].state, McpServerState::Idle);
    assert!(!pid_log.exists());

    // Explicit `/mcp connect alpha`.
    let out = manager.handle_command("connect alpha").await.unwrap();
    assert!(out.changed);
    assert!(matches!(
        manager.statuses()[0].state,
        McpServerState::Connected { tools: 1, .. }
    ));
    let first_pids: Vec<String> = std::fs::read_to_string(&pid_log)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(first_pids.len(), 1);

    // Unchanged reload keeps the exact same subprocess PID alive.
    let _ = manager.handle_command("reload").await.unwrap();
    let after_unchanged: Vec<String> = std::fs::read_to_string(&pid_log)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(after_unchanged, first_pids);

    // Rotate secret in injected store and reload -> reconnects with new PID.
    api_keys.insert("HOST_SECRET_REF", "injected-token-v2");
    let _ = manager.handle_command("reload").await.unwrap();
    let after_rotate: Vec<String> = std::fs::read_to_string(&pid_log)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(after_rotate.len(), 2);
    assert_ne!(after_rotate[0], after_rotate[1]);
    manager.shutdown();

    // 2. RuntimeSession with OnDemand default + mid-turn tool_search connect.
    let mut alpha = McpServerConfig::command("python3", [script.to_string_lossy().into_owned()]);
    alpha
        .env
        .insert("HOST_API_TOKEN".into(), "${HOST_SECRET_REF}".into());
    alpha.tool_filter = Some(McpToolFilter {
        allow: vec!["ping".into()],
        deny: vec!["admin_*".into()],
    });
    let settings = McpSettings {
        servers: BTreeMap::from([("alpha".into(), alpha)]),
    };

    let config = RuntimeConfig {
        model: Some("gpt-4o-mini".into()),
        permission_mode: Some("bypass".into()),
        ..RuntimeConfig::default()
    };
    let catalog = try_build_catalog_with_base(&config, ModelCatalog::builtin()).unwrap();
    let resolved = resolve_model(
        &config,
        &catalog,
        &EnvKeys::new("OPENAI_API_KEY", "ANTHROPIC_API_KEY", "BASE_URL"),
        "gpt-4o-mini",
        &|_| None,
    )
    .unwrap();
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message {
            provenance: None,
            provider: None,
            model: None,
            role: Role::Assistant,
            content: vec![ContentBlock::tool_call(
                "s1",
                "tool_search",
                json!({"query": "alpha"}),
            )],
            stop_reason: Some(StopReason::ToolUse),
            usage: None,
        })],
        vec![ModelEvent::Message(Message {
            provenance: None,
            provider: None,
            model: None,
            role: Role::Assistant,
            content: vec![ContentBlock::tool_call("c1", "mcp__alpha__ping", json!({}))],
            stop_reason: Some(StopReason::ToolUse),
            usage: None,
        })],
        vec![ModelEvent::Message(Message::assistant_text("ok"))],
    ]));

    let options = SessionOptions::new()
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .with_api_key_store(api_keys)
        .with_mcp_settings(settings);
    let mut session = RuntimeSession::new(
        SessionPaths::new(dir.path(), ".secondary-state"),
        config,
        resolved,
        Some(provider),
        options,
        RuntimeHooks::new(),
    )
    .unwrap();
    assert_eq!(session.mcp_statuses()[0].state, McpServerState::Idle);

    let reason = tokio::time::timeout(
        Duration::from_secs(5),
        session.run_turn(
            "ping alpha",
            CancellationToken::new(),
            &mut |_: &AgentEvent| {},
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);
    let projected = session.project().unwrap();
    let saw_secret = projected.iter().any(|msg| {
        msg.role == Role::Tool
            && msg.content.iter().any(|b| match b {
                ContentBlock::ToolResult { content, .. } => {
                    content.iter().any(|inner| match inner {
                        ContentBlock::Text { text } => text.contains("injected-token-v2"),
                        _ => false,
                    })
                }
                _ => false,
            })
    });
    assert!(
        saw_secret,
        "expected resolved injected secret in tool output"
    );
    assert!(
        session
            .toolkit()
            .origin_of("mcp__alpha__admin_drop")
            .is_none()
    );
}
