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
    let mut session = CodingSession::builder(ws.path())
        .config(config)
        .provider(Arc::new(ScriptedProvider::new(vec![])))
        .build()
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

#[tokio::test]
async fn host_task_notification_spills_oversized_output_to_session_blob_store() {
    let ws = tempfile::tempdir().unwrap();
    let blobs = Arc::new(loom_testing::MemoryBlobStore::new());
    let config = Config {
        model: Some("claude-sonnet-4-5".to_string()),
        provider: Some("anthropic".to_string()),
        ..Config::default()
    };
    let options = loom_coding_agent::SessionOptions::default().with_blob_store(blobs.clone());
    let session = CodingSession::builder(ws.path())
        .config(config)
        .provider(Arc::new(ScriptedProvider::new(vec![])))
        .options(options)
        .build()
        .unwrap();
    let session_id = session.session_id().to_string();

    let oversized = "z".repeat(loom_tasks::DEFAULT_NOTIFICATION_MAX_CHARS + 500);
    let artifact_ref = session
        .task_registry()
        .notifications()
        .expect("task notifications wired")
        .deliver(
            &session_id,
            "t-spill",
            "shell",
            &loom_tasks::TaskState::Exited(loom_tasks::TaskExit::code(0)),
            Some("exit code 0".to_string()),
            &oversized,
        )
        .await
        .unwrap();
    let artifact = artifact_ref.expect("oversized task output must spill to blob store");
    let stored_len = loom_artifacts::BlobStore::len(blobs.as_ref(), &artifact)
        .await
        .unwrap();
    assert_eq!(stored_len, oversized.len() as u64);

    let loaded = session.store().load(&session_id).unwrap();
    let persisted_ref = loaded.entries.iter().find_map(|entry| match &entry.kind {
        loom_session::EntryKind::TaskNotification {
            task_id,
            artifact_ref,
            ..
        } if task_id == "t-spill" => artifact_ref.clone(),
        _ => None,
    });
    assert_eq!(persisted_ref, Some(artifact));
}

#[tokio::test]
async fn host_task_authorizer_enforces_live_deny_rules_and_plan_mode() {
    let ws = tempfile::tempdir().unwrap();
    let config = Config {
        model: Some("claude-sonnet-4-5".to_string()),
        provider: Some("anthropic".to_string()),
        ..Config::default()
    };
    let mut session = CodingSession::builder(ws.path())
        .config(config)
        .provider(Arc::new(ScriptedProvider::new(vec![])))
        .build()
        .unwrap();
    let session_id = session.session_id().to_string();

    let bash = session
        .toolkit()
        .all_tools_with_origins()
        .into_iter()
        .find_map(|(tool, _)| (tool.name() == "bash").then_some(tool))
        .expect("bash tool registered");
    let bg = bash
        .execute(
            json!({
                "command": "cat",
                "run_in_background": true,
                "interactive": true,
                "yield_ms": 1
            }),
            ToolContext::new("auth-bg", "bash", CancellationToken::new()),
        )
        .await;
    assert!(!bg.is_error);
    let task_id = bg.structured_output.unwrap()["task_id"]
        .as_str()
        .unwrap()
        .to_string();

    // Baseline default mode allows direct control after spawn.
    session
        .task_registry()
        .send_input(&session_id, &task_id, b"ok\n")
        .unwrap();

    // Active plan mode blocks mutating task_input fail-closed.
    session.set_plan_mode(true);
    let plan_denied = session
        .task_registry()
        .send_input(&session_id, &task_id, b"in-plan\n")
        .unwrap_err();
    assert_eq!(plan_denied.kind, loom_core::ErrorKind::Permission);
    session.set_plan_mode(false);

    // Adding a live deny rule blocks task_input fail-closed.
    session
        .add_permission_rule(loom_policy::PermissionRule::new(
            "task_input",
            loom_core::PermissionDecision::deny("blocked by test"),
        ))
        .unwrap();
    let denied = session
        .task_registry()
        .send_input(&session_id, &task_id, b"blocked\n")
        .unwrap_err();
    assert_eq!(denied.kind, loom_core::ErrorKind::Permission);

    // Explicit deny rule on task_stop blocks stop fail-closed.
    session
        .add_permission_rule(loom_policy::PermissionRule::new(
            "task_stop",
            loom_core::PermissionDecision::deny("stop blocked by test"),
        ))
        .unwrap();
    let stop_denied = session
        .task_registry()
        .stop(&session_id, &task_id)
        .await
        .unwrap_err();
    assert_eq!(stop_denied.kind, loom_core::ErrorKind::Permission);

    // Shutdown cleans up the background task.
    session.task_registry().shutdown_session(&session_id);
}

#[tokio::test]
async fn host_wake_notifier_forwards_to_both_subagents_and_background_tasks() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let ws = tempfile::tempdir().unwrap();
    let config = Config {
        model: Some("claude-sonnet-4-5".to_string()),
        provider: Some("anthropic".to_string()),
        ..Config::default()
    };
    let session = CodingSession::builder(ws.path())
        .config(config)
        .provider(Arc::new(ScriptedProvider::new(vec![])))
        .build()
        .unwrap();
    let session_id = session.session_id().to_string();

    let wake_hits = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&wake_hits);
    session.set_wake_notifier(Arc::new(move || {
        counter.fetch_add(1, Ordering::SeqCst);
    }));

    // 1. Background task notification wakes the session.
    session
        .task_registry()
        .notifications()
        .expect("task notifications wired")
        .deliver(
            &session_id,
            "t-wake",
            "shell",
            &loom_tasks::TaskState::Exited(loom_tasks::TaskExit::code(0)),
            Some("done".to_string()),
            "ok",
        )
        .await
        .unwrap();
    assert_eq!(wake_hits.load(Ordering::SeqCst), 1);

    // 2. Subagent notification wakes the same session through BackgroundInputHook.
    session
        .notifications()
        .deliver(
            &session_id,
            loom_session::SubagentNotificationKind::Completed,
            "child-1",
            None,
            "subagent ok",
        )
        .unwrap();
    assert_eq!(wake_hits.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn host_resume_reconciles_orphan_running_tasks() {
    let ws = tempfile::tempdir().unwrap();
    let store: Arc<dyn loom_session::SessionStore> =
        Arc::new(loom_testing::MemorySessionStore::new());
    let config = Config {
        model: Some("claude-sonnet-4-5".to_string()),
        provider: Some("anthropic".to_string()),
        ..Config::default()
    };
    let options = loom_coding_agent::SessionOptions::default().with_session_store(store.clone());
    let session = CodingSession::builder(ws.path())
        .config(config.clone())
        .provider(Arc::new(ScriptedProvider::new(vec![])))
        .options(options.clone())
        .build()
        .unwrap();
    let session_id = session.session_id().to_string();
    drop(session);

    let orphan = loom_tasks::TaskRecord {
        id: loom_tasks::TaskId::new("t-host-orphan"),
        session_id: session_id.clone(),
        branch_id: None,
        execution: None,
        origin_call_id: None,
        kind: loom_tasks::TaskKind::new("shell"),
        label: "sleep 30".to_string(),
        metadata: Default::default(),
        state: loom_tasks::TaskState::Running,
        created_at_ms: 1,
        updated_at_ms: 1,
        finished_at_ms: None,
        clocks: TaskClocks::default(),
        output: Default::default(),
        authority: loom_tasks::LaunchAuthorityDescriptor::new(&session_id, "bash", "d1", 1),
        interactive: false,
        notified: false,
    };
    loom_tasks::persist_task_record(store.as_ref(), &session_id, &orphan).unwrap();

    let _resumed = CodingSession::builder(ws.path())
        .config(config)
        .provider(Arc::new(ScriptedProvider::new(vec![])))
        .options(options)
        .resume(&session_id)
        .build()
        .unwrap();

    let loaded = store.load(&session_id).unwrap();
    let reconciled: loom_tasks::TaskRecord = serde_json::from_value(
        loom_session::session_metadata(&loaded, loom_tasks::TASK_RECORD_METADATA_NAMESPACE)
            ["t-host-orphan"]
            .clone(),
    )
    .unwrap();
    assert_eq!(
        reconciled.state,
        loom_tasks::TaskState::Interrupted {
            reason: "resumed".to_string()
        }
    );
}

#[tokio::test]
async fn host_switch_leaf_cancels_running_background_tasks_with_branch_changed() {
    let ws = tempfile::tempdir().unwrap();
    let config = Config {
        model: Some("claude-sonnet-4-5".to_string()),
        provider: Some("anthropic".to_string()),
        ..Config::default()
    };
    let mut session = CodingSession::builder(ws.path())
        .config(config)
        .provider(Arc::new(ScriptedProvider::new(vec![])))
        .build()
        .unwrap();
    let session_id = session.session_id().to_string();
    let root_entry = session
        .store()
        .append(
            &session_id,
            loom_session::EntryKind::Message {
                message: loom_core::Message::user("before-branch"),
            },
        )
        .unwrap();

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
            ToolContext::new("branch-bg", "bash", CancellationToken::new()),
        )
        .await;
    assert!(!bg.is_error);
    let task_id = bg.structured_output.unwrap()["task_id"]
        .as_str()
        .unwrap()
        .to_string();

    let _ = session.switch_leaf(&root_entry.id, false).await.unwrap();
    assert_eq!(
        session
            .task_registry()
            .get(&session_id, &task_id)
            .unwrap()
            .state,
        loom_tasks::TaskState::Cancelled {
            reason: loom_tasks::TaskCancelReason::BranchChanged
        }
    );
}
