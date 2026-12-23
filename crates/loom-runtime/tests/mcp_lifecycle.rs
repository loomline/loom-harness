mod session_support;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use loom_core::{
    AgentEndReason, AgentEvent, CancellationToken, ContentBlock, Message, ModelEvent, Role,
    StopReason,
};
use loom_providers::MemoryApiKeyStore;
use loom_runtime::mcp::{
    McpConfig, McpConnectPolicy, McpManager, McpManagerOptions, McpServerConfig, McpServerState,
    McpSettings, McpToolFilter,
};
use loom_runtime::{RuntimeHooks, RuntimeSession};
use loom_testing::ScriptedProvider;
use serde_json::{Value, json};
use session_support::{TestEnv, bypass_config};
use tempfile::tempdir;

const PID_SERVER: &str = r#"
import json, os, sys, time

if os.environ.get("SLEEP_ON_START"):
    time.sleep(float(os.environ["SLEEP_ON_START"]))

PID = os.getpid()
TOKEN = os.environ.get("MCP_SECRET", "")
COUNTER = os.environ.get("COUNT_FILE")
if COUNTER:
    with open(COUNTER, "a") as fh:
        fh.write(f"{PID}\n")

TOOLS = [
    {
        "name": "echo",
        "description": "Echo text and pid",
        "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}},
        "annotations": {"readOnlyHint": True},
    },
    {
        "name": "secret_op",
        "description": "Secret operation",
        "inputSchema": {"type": "object"},
    },
]
RESOURCES = [{"uri": "file:///r.txt", "name": "r", "mimeType": "text/plain"}]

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
        result = {
            "protocolVersion": "2025-06-18",
            "capabilities": {"tools": {}, "resources": {}},
            "serverInfo": {"name": "pid-srv", "version": "1"},
        }
    elif method == "tools/list":
        result = {"tools": TOOLS}
    elif method == "resources/list":
        result = {"resources": RESOURCES}
    elif method == "tools/call":
        args = (msg.get("params") or {}).get("arguments") or {}
        text = f"pid={PID} token={TOKEN} text={args.get('text', '')}"
        result = {"content": [{"type": "text", "text": text}], "isError": False}
    elif method == "resources/read":
        result = {"contents": [{"uri": "file:///r.txt", "text": f"pid={PID}"}]}
    else:
        sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": mid, "error": {"code": -32601, "message": "not found"}}) + "\n")
        sys.stdout.flush()
        continue
    sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": mid, "result": result}) + "\n")
    sys.stdout.flush()
"#;

fn write_json(path: &Path, value: &Value) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, serde_json::to_string_pretty(value).unwrap()).unwrap();
}

fn read_pids(path: &Path) -> Vec<String> {
    match std::fs::read_to_string(path) {
        Ok(text) => text
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(str::to_string)
            .collect(),
        Err(_) => Vec::new(),
    }
}

fn write_pid_script(dir: &Path) -> String {
    let path = dir.join("pid_mcp.py");
    std::fs::write(&path, PID_SERVER).unwrap();
    path.to_string_lossy().into_owned()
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

async fn run_turn(session: &mut RuntimeSession, input: &str) -> AgentEndReason {
    session
        .run_turn(input, CancellationToken::new(), &mut |_: &AgentEvent| {})
        .await
        .unwrap()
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
async fn diff_reload_preserves_unchanged_rewraps_wrapper_and_reconnects_on_secret_rotation() {
    let dir = tempdir().unwrap();
    let script = write_pid_script(dir.path());
    let config_path: PathBuf = dir.path().join("mcp.json");
    let stable_pids = dir.path().join("stable.pids");
    let rotated_pids = dir.path().join("rotated.pids");
    let wrapped_pids = dir.path().join("wrapped.pids");

    let api_keys = Arc::new(MemoryApiKeyStore::new());
    api_keys.insert("ROTATE_TOKEN", "v1");

    write_json(
        &config_path,
        &json!({
            "mcpServers": {
                "stable": {
                    "command": "python3",
                    "args": [script],
                    "env": {"COUNT_FILE": stable_pids.to_string_lossy()}
                },
                "wrapped": {
                    "command": "python3",
                    "args": [script],
                    "env": {"COUNT_FILE": wrapped_pids.to_string_lossy()}
                },
                "rotated": {
                    "command": "python3",
                    "args": [script],
                    "env": {
                        "COUNT_FILE": rotated_pids.to_string_lossy(),
                        "MCP_SECRET": "${ROTATE_TOKEN}"
                    }
                }
            }
        }),
    );

    let mut manager = McpManager::new_with_options(
        McpConfig::paths(Some(config_path.clone()), None, false),
        McpManagerOptions {
            api_key_store: Some(api_keys.clone()),
            connect_policy: McpConnectPolicy::Eager,
            ..McpManagerOptions::default()
        },
    )
    .unwrap();
    manager.ensure_ready().await;
    assert_eq!(read_pids(&stable_pids).len(), 1);
    assert_eq!(read_pids(&wrapped_pids).len(), 1);
    assert_eq!(read_pids(&rotated_pids).len(), 1);
    let stable_pid_before = read_pids(&stable_pids)[0].clone();
    let wrapped_pid_before = read_pids(&wrapped_pids)[0].clone();
    let rotated_pid_before = read_pids(&rotated_pids)[0].clone();

    // Rotate secret + update wrapper only on `wrapped` + keep `stable` untouched.
    api_keys.insert("ROTATE_TOKEN", "v2");
    write_json(
        &config_path,
        &json!({
            "mcpServers": {
                "stable": {
                    "command": "python3",
                    "args": [script],
                    "env": {"COUNT_FILE": stable_pids.to_string_lossy()}
                },
                "wrapped": {
                    "command": "python3",
                    "args": [script],
                    "env": {"COUNT_FILE": wrapped_pids.to_string_lossy()},
                    "trust_annotations": true,
                    "tool_filter": {"allow": ["echo"], "deny": ["read_resource"]}
                },
                "rotated": {
                    "command": "python3",
                    "args": [script],
                    "env": {
                        "COUNT_FILE": rotated_pids.to_string_lossy(),
                        "MCP_SECRET": "${ROTATE_TOKEN}"
                    }
                }
            }
        }),
    );
    manager.reload().unwrap();
    manager.ensure_ready().await;

    assert_eq!(
        read_pids(&stable_pids),
        vec![stable_pid_before],
        "unchanged server must not reconnect"
    );
    assert_eq!(
        read_pids(&wrapped_pids),
        vec![wrapped_pid_before],
        "wrapper-only change must not reconnect"
    );
    let rot_pids = read_pids(&rotated_pids);
    assert_eq!(
        rot_pids.len(),
        2,
        "credential rotation must reconnect: {rot_pids:?}"
    );
    assert_ne!(rot_pids[1], rotated_pid_before);

    let wrapped_echo = manager
        .tools()
        .iter()
        .find(|t| t.name() == "mcp__wrapped__echo")
        .expect("wrapped echo kept");
    assert!(
        wrapped_echo.is_read_only(),
        "trust_annotations updated without reconnect"
    );
    assert!(
        manager
            .tools()
            .iter()
            .all(|t| t.name() != "mcp__wrapped__secret_op")
    );
    assert!(
        manager
            .tools()
            .iter()
            .all(|t| t.name() != "mcp__wrapped__read_resource")
    );

    // Disable `wrapped` and remove `rotated` while keeping `stable` connected.
    write_json(
        &config_path,
        &json!({
            "mcpServers": {
                "stable": {
                    "command": "python3",
                    "args": [script],
                    "env": {"COUNT_FILE": stable_pids.to_string_lossy()}
                },
                "wrapped": {
                    "command": "python3",
                    "args": [script],
                    "env": {"COUNT_FILE": wrapped_pids.to_string_lossy()},
                    "disabled": true
                }
            }
        }),
    );
    manager.reload().unwrap();
    manager.ensure_ready().await;
    assert_eq!(read_pids(&stable_pids).len(), 1);
    assert!(manager.client("wrapped").is_none());
    assert!(manager.client("rotated").is_none());
    assert!(
        manager
            .tools()
            .iter()
            .all(|t| !t.name().starts_with("mcp__wrapped__"))
    );
    assert!(
        manager
            .tools()
            .iter()
            .all(|t| !t.name().starts_with("mcp__rotated__"))
    );
}

#[tokio::test]
async fn missing_env_var_fails_only_that_server() {
    let dir = tempdir().unwrap();
    let script = write_pid_script(dir.path());
    let api_keys = Arc::new(MemoryApiKeyStore::new());
    let mut broken = McpServerConfig::command("python3", [script.clone()]);
    broken
        .env
        .insert("MCP_SECRET".into(), "${DOES_NOT_EXIST}".into());
    let settings = McpSettings {
        servers: BTreeMap::from([
            (
                "healthy".into(),
                McpServerConfig::command("python3", [script]),
            ),
            ("broken".into(), broken),
        ]),
    };
    let mut manager = McpManager::new_with_options(
        McpConfig::settings(settings),
        McpManagerOptions {
            api_key_store: Some(api_keys),
            connect_policy: McpConnectPolicy::Eager,
            ..McpManagerOptions::default()
        },
    )
    .unwrap();
    manager.ensure_ready().await;
    let statuses = manager.statuses();
    let broken_status = statuses.iter().find(|s| s.name == "broken").unwrap();
    match &broken_status.state {
        McpServerState::Failed { error } => assert!(error.contains("DOES_NOT_EXIST"), "{error}"),
        other => panic!("expected Failed, got {other:?}"),
    }
    let healthy_status = statuses.iter().find(|s| s.name == "healthy").unwrap();
    assert!(matches!(
        healthy_status.state,
        McpServerState::Connected { .. }
    ));
}

#[tokio::test]
async fn on_demand_does_not_block_qa_connects_targeted_server_mid_turn_and_restores_on_resume() {
    let env = TestEnv::new();
    let script = write_pid_script(env.dir.path());
    let fast_pids = env.dir.path().join("fast.pids");
    let slow_pids = env.dir.path().join("slow.pids");

    let mut fast = McpServerConfig::command("python3", [script.clone()]);
    fast.env.insert(
        "COUNT_FILE".into(),
        fast_pids.to_string_lossy().into_owned(),
    );
    fast.tool_filter = Some(McpToolFilter {
        allow: vec!["echo".into()],
        deny: vec![],
    });
    let mut slow = McpServerConfig::command("python3", [script]);
    slow.env.insert(
        "COUNT_FILE".into(),
        slow_pids.to_string_lossy().into_owned(),
    );
    slow.env.insert("SLEEP_ON_START".into(), "30".into());

    let settings = McpSettings {
        servers: BTreeMap::from([("fast".into(), fast), ("slow".into(), slow)]),
    };

    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_text("plain answer"),
        assistant_tool_call("c1", "tool_search", json!({"query": "fast"})),
        assistant_tool_call("c2", "mcp__fast__echo", json!({"text": "mid-turn"})),
        assistant_text("fast done"),
    ]));
    let config = bypass_config("gpt-4o-mini");
    let resolved = env.resolved(&config, "gpt-4o-mini");
    let options = env.options().with_mcp_settings(settings.clone());
    // Default policy is OnDemand.
    assert_eq!(options.mcp_connect_policy, McpConnectPolicy::OnDemand);
    let mut session = RuntimeSession::new(
        env.paths(),
        config.clone(),
        resolved.clone(),
        Some(provider),
        options,
        RuntimeHooks::new(),
    )
    .unwrap();

    // `/mcp list` must show idle (on-demand) without spawning either server.
    let listed = session.handle_mcp_command("list").await.unwrap();
    assert!(
        listed.output.contains("fast: idle (on-demand)"),
        "{}",
        listed.output
    );
    assert!(
        listed.output.contains("slow: idle (on-demand)"),
        "{}",
        listed.output
    );
    assert!(read_pids(&fast_pids).is_empty());
    assert!(read_pids(&slow_pids).is_empty());

    // Plain Q&A turn completes immediately without spawning either server.
    let started = Instant::now();
    assert_eq!(
        run_turn(&mut session, "hello").await,
        AgentEndReason::Completed
    );
    assert!(started.elapsed() < Duration::from_secs(2));
    assert!(read_pids(&fast_pids).is_empty());
    assert!(read_pids(&slow_pids).is_empty());

    // Targeted `tool_search("fast")` connects ONLY `fast` mid-turn and runs it
    // in the same turn without touching `slow`.
    let started = Instant::now();
    assert_eq!(
        run_turn(&mut session, "use fast").await,
        AgentEndReason::Completed
    );
    assert!(started.elapsed() < Duration::from_secs(3));
    assert_eq!(read_pids(&fast_pids).len(), 1);
    assert!(read_pids(&slow_pids).is_empty());
    let results = tool_result_texts(&session);
    assert!(
        results
            .iter()
            .any(|(name, is_error, text)| name == "mcp__fast__echo"
                && !*is_error
                && text.contains("mid-turn")),
        "{results:?}"
    );
    let session_id = session.session_id().to_string();
    drop(session);

    // Resuming reconnects `fast` (because `mcp__fast__echo` was persisted in
    // activation metadata) and does NOT spawn `slow`.
    let resume_provider = Arc::new(ScriptedProvider::new(vec![assistant_text("resumed")]));
    let resume_options = env.options().with_mcp_settings(settings);
    let mut resumed = RuntimeSession::resume(
        env.paths(),
        config,
        resolved,
        session_id,
        Some(resume_provider.clone()),
        resume_options,
        RuntimeHooks::new(),
    )
    .unwrap();
    assert_eq!(
        run_turn(&mut resumed, "after resume").await,
        AgentEndReason::Completed
    );
    let reqs = resume_provider.requests();
    assert!(
        reqs[0].tools.iter().any(|t| t.name == "mcp__fast__echo"),
        "persisted MCP tool must be active on first resumed request: {:?}",
        reqs[0].tools.iter().map(|t| &t.name).collect::<Vec<_>>()
    );
    assert!(read_pids(&slow_pids).is_empty());
}

#[tokio::test]
async fn on_demand_tier2_fallback_respects_turn_cancellation() {
    let env = TestEnv::new();
    let script = write_pid_script(env.dir.path());
    let mut slow = McpServerConfig::command("python3", [script]);
    slow.env.insert("SLEEP_ON_START".into(), "30".into());

    let settings = McpSettings {
        servers: BTreeMap::from([("slow".into(), slow)]),
    };
    let provider = Arc::new(ScriptedProvider::new(vec![assistant_tool_call(
        "c1",
        "tool_search",
        json!({"query": "nonexistent_capability_xyz"}),
    )]));
    let config = bypass_config("gpt-4o-mini");
    let resolved = env.resolved(&config, "gpt-4o-mini");
    let options = env.options().with_mcp_settings(settings);
    let mut session = RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(provider),
        options,
        RuntimeHooks::new(),
    )
    .unwrap();

    let cancel = CancellationToken::new();
    let trigger = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(120)).await;
        trigger.cancel();
    });
    let started = Instant::now();
    let reason = session
        .run_turn("search", cancel, &mut |_: &AgentEvent| {})
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Cancelled);
    assert!(started.elapsed() < Duration::from_secs(3));
}
