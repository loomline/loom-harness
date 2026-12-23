//! Integration tests for background shell tasks, process-group teardown, and
//! `/tasks` command in `loom-coding-agent`.

use std::sync::Arc;
use std::time::Duration;

use loom_coding_agent::tasks::{BackgroundBashTool, ShellTaskBackend};
use loom_coding_agent::{CodingSession, Config};
use loom_core::{CancellationToken, Tool, ToolContext};
use loom_tasks::{TaskClocks, TaskOutputTool, TaskRegistry, TaskStopTool};
use loom_testing::ScriptedProvider;
use serde_json::json;

#[cfg(unix)]
fn is_process_alive(pid: i32) -> bool {
    let rc = unsafe { libc::kill(pid, 0) };
    if rc == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[tokio::test]
async fn shell_task_incremental_output_and_foreground_fallback() {
    let ws = tempfile::tempdir().unwrap();
    let backend = Arc::new(ShellTaskBackend::new(ws.path()));
    let registry = Arc::new(TaskRegistry::new(backend).with_clocks(TaskClocks {
        spawn_yield_ms: 20,
        default_wait_ms: 200,
        idle_timeout_ms: None,
        max_lifetime_ms: Some(10_000),
        retention_ttl_ms: 60_000,
    }));
    let session_slot = Arc::new(std::sync::Mutex::new("sess-1".to_string()));
    let bash = BackgroundBashTool::new(ws.path(), Arc::clone(&registry), Arc::clone(&session_slot));
    let output_tool =
        TaskOutputTool::new(Arc::clone(&registry), "").with_session_id_slot(session_slot);

    let fg = bash
        .execute(
            json!({ "command": "echo hello-fg" }),
            ToolContext::new("fg-1", "bash", CancellationToken::new()),
        )
        .await;
    assert!(!fg.is_error);
    let fg_text: String = fg
        .content
        .iter()
        .filter_map(|b| match b {
            loom_core::ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(fg_text.contains("hello-fg"));

    let bg = bash
        .execute(
            json!({
                "command": "echo line-1; sleep 0.15; echo line-2",
                "run_in_background": true,
                "yield_ms": 20
            }),
            ToolContext::new("bg-1", "bash", CancellationToken::new()),
        )
        .await;
    assert!(!bg.is_error);
    let structured = bg.structured_output.expect("structured output");
    let task_id = structured["task_id"].as_str().unwrap().to_string();

    let mut combined = structured["output"].as_str().unwrap_or("").to_string();
    let mut cursor = structured["next_cursor"].as_u64().unwrap_or(0);
    for _ in 0..20 {
        let out = output_tool
            .execute(
                json!({ "task_id": task_id, "cursor": cursor, "wait_ms": 150 }),
                ToolContext::new("out", "task_output", CancellationToken::new()),
            )
            .await;
        assert!(!out.is_error);
        let data = out.structured_output.unwrap();
        combined.push_str(data["output"].as_str().unwrap_or(""));
        cursor = data["next_cursor"].as_u64().unwrap_or(cursor);
        if data["is_terminal"].as_bool() == Some(true) {
            break;
        }
    }
    assert!(combined.contains("line-1"), "{combined}");
    assert!(combined.contains("line-2"), "{combined}");
}

#[cfg(unix)]
#[tokio::test]
async fn task_stop_kills_child_and_grandchild_process_group() {
    let ws = tempfile::tempdir().unwrap();
    let pid_file = ws.path().join("grandchild.pid");
    let backend = Arc::new(ShellTaskBackend::new(ws.path()));
    let registry = Arc::new(TaskRegistry::new(backend).with_clocks(TaskClocks {
        spawn_yield_ms: 0,
        default_wait_ms: 100,
        idle_timeout_ms: None,
        max_lifetime_ms: Some(30_000),
        retention_ttl_ms: 60_000,
    }));
    let session_slot = Arc::new(std::sync::Mutex::new("sess-pg".to_string()));
    let bash = BackgroundBashTool::new(ws.path(), Arc::clone(&registry), Arc::clone(&session_slot));
    let stop_tool = TaskStopTool::new(Arc::clone(&registry), "").with_session_id_slot(session_slot);

    let cmd = format!("(sleep 30 & echo $! > \"{}\"; wait)", pid_file.display());
    let bg = bash
        .execute(
            json!({
                "command": cmd,
                "run_in_background": true,
                "yield_ms": 1
            }),
            ToolContext::new("pg-1", "bash", CancellationToken::new()),
        )
        .await;
    assert!(!bg.is_error);
    let task_id = bg.structured_output.unwrap()["task_id"]
        .as_str()
        .unwrap()
        .to_string();

    let mut grandchild_pid: Option<i32> = None;
    for _ in 0..50 {
        if let Ok(raw) = std::fs::read_to_string(&pid_file)
            && let Ok(pid) = raw.trim().parse::<i32>()
        {
            grandchild_pid = Some(pid);
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let grandchild_pid = grandchild_pid.expect("grandchild pid written");
    assert!(is_process_alive(grandchild_pid));

    let stop_res = stop_tool
        .execute(
            json!({ "task_id": task_id }),
            ToolContext::new("pg-stop", "task_stop", CancellationToken::new()),
        )
        .await;
    assert!(!stop_res.is_error);

    let mut died = false;
    for _ in 0..50 {
        if !is_process_alive(grandchild_pid) {
            died = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(died, "grandchild pid {grandchild_pid} should be terminated");
}

#[tokio::test]
async fn tasks_command_lists_active_and_stops_background_task() {
    let ws = tempfile::tempdir().unwrap();
    let config = Config {
        model: Some("claude-sonnet-4-5".to_string()),
        provider: Some("anthropic".to_string()),
        ..Config::default()
    };
    let mut session = CodingSession::new_with_provider(
        ws.path(),
        config,
        Arc::new(ScriptedProvider::new(vec![])),
    )
    .unwrap();

    let empty = session.run_command("tasks", "").await.unwrap();
    assert!(empty.contains("no background tasks"), "{empty}");

    let bash = session
        .toolkit()
        .all_tools_with_origins()
        .into_iter()
        .find_map(|(tool, _)| (tool.name() == "bash").then_some(tool))
        .expect("bash tool registered");
    let bg = bash
        .execute(
            json!({
                "command": "sleep 30",
                "run_in_background": true,
                "yield_ms": 1
            }),
            ToolContext::new("cmd-bg", "bash", CancellationToken::new()),
        )
        .await;
    assert!(!bg.is_error);
    let task_id = bg.structured_output.unwrap()["task_id"]
        .as_str()
        .unwrap()
        .to_string();

    let listed = session.run_command("tasks", "list").await.unwrap();
    assert!(listed.contains(&task_id), "{listed}");

    let stopped = session
        .run_command("tasks", &format!("stop {task_id}"))
        .await
        .unwrap();
    assert!(stopped.contains("cancelled"), "{stopped}");
}
