//! Phase 5B contract tests for `loom-tasks`.

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures::future::BoxFuture;
use loom_core::{
    CancellationToken, ErrorKind, Hook, HookEvent, HookRegistry, LoomError, Tool, ToolContext,
};
use loom_session::{EntryKind, SessionStore, session_metadata};
use loom_tasks::{
    LaunchAuthorityDescriptor, RunningTask, TASK_RECORD_METADATA_NAMESPACE, TaskBackend,
    TaskCancelReason, TaskClocks, TaskControlAction, TaskControlAuthorizer, TaskError, TaskExit,
    TaskId, TaskInputTool, TaskLimits, TaskListTool, TaskNotifications, TaskOutcome,
    TaskOutputBuffer, TaskOutputSink, TaskOutputTool, TaskRecord, TaskRegistry, TaskSpawner,
    TaskSpec, TaskState, TaskStopTool, TaskTimeoutKind, persist_task_record,
    reconcile_orphan_running_tasks,
};
use loom_testing::{MemoryBlobStore, MemorySessionStore};
use serde_json::json;
use tokio::sync::Notify;

struct ScriptedTaskHandle {
    outcome: Arc<Mutex<Option<TaskOutcome>>>,
    done: Arc<Notify>,
    stopped: Arc<AtomicBool>,
    interactive: bool,
    inputs: Arc<Mutex<Vec<Vec<u8>>>>,
    output: TaskOutputSink,
}

impl ScriptedTaskHandle {
    fn new(output: TaskOutputSink, interactive: bool) -> Self {
        Self {
            outcome: Arc::new(Mutex::new(None)),
            done: Arc::new(Notify::new()),
            stopped: Arc::new(AtomicBool::new(false)),
            interactive,
            inputs: Arc::new(Mutex::new(Vec::new())),
            output,
        }
    }

    fn finish(&self, outcome: TaskOutcome) {
        let mut slot = self.outcome.lock().unwrap();
        if slot.is_none() {
            *slot = Some(outcome);
            self.done.notify_waiters();
        }
    }
}

impl RunningTask for ScriptedTaskHandle {
    fn wait(&self) -> BoxFuture<'static, Result<TaskOutcome, LoomError>> {
        let outcome = Arc::clone(&self.outcome);
        let done = Arc::clone(&self.done);
        Box::pin(async move {
            loop {
                let notified = done.notified();
                if let Some(value) = outcome.lock().unwrap().clone() {
                    return Ok(value);
                }
                notified.await;
            }
        })
    }

    fn stop(&self) -> BoxFuture<'static, Result<(), LoomError>> {
        let stopped = Arc::clone(&self.stopped);
        let outcome = Arc::clone(&self.outcome);
        let done = Arc::clone(&self.done);
        Box::pin(async move {
            stopped.store(true, Ordering::SeqCst);
            let mut slot = outcome.lock().unwrap();
            if slot.is_none() {
                *slot = Some(TaskOutcome::Cancelled(TaskCancelReason::Requested));
                done.notify_waiters();
            }
            Ok(())
        })
    }

    fn write_input(&self, data: &[u8]) -> Result<(), LoomError> {
        if !self.interactive {
            return Err(LoomError::new(ErrorKind::InvalidRequest, "not interactive"));
        }
        self.inputs.lock().unwrap().push(data.to_vec());
        self.output.push(b"echo:");
        self.output.push(data);
        Ok(())
    }

    fn is_interactive(&self) -> bool {
        self.interactive
    }
}

type SpawnFn = Arc<
    dyn Fn(
            TaskSpec,
            CancellationToken,
            TaskOutputSink,
        ) -> BoxFuture<'static, Result<Box<dyn RunningTask>, LoomError>>
        + Send
        + Sync,
>;

struct ClosureBackend {
    spawn_fn: SpawnFn,
}

impl ClosureBackend {
    fn new(
        f: impl Fn(
            TaskSpec,
            CancellationToken,
            TaskOutputSink,
        ) -> BoxFuture<'static, Result<Box<dyn RunningTask>, LoomError>>
        + Send
        + Sync
        + 'static,
    ) -> Self {
        Self {
            spawn_fn: Arc::new(f),
        }
    }
}

impl TaskBackend for ClosureBackend {
    fn spawn(
        &self,
        spec: TaskSpec,
        cancel: CancellationToken,
        output: TaskOutputSink,
    ) -> BoxFuture<'static, Result<Box<dyn RunningTask>, LoomError>> {
        (self.spawn_fn)(spec, cancel, output)
    }
}

fn spec_for(session_id: &str, id: &str, label: &str) -> TaskSpec {
    TaskSpec::new(
        session_id,
        "job",
        label,
        json!({ "op": label }),
        LaunchAuthorityDescriptor::new(session_id, "job_runner", "digest-1", 1),
    )
    .with_id(TaskId::new(id))
}

#[test]
fn state_machine_terminal_flags() {
    assert!(!TaskState::Queued.is_terminal());
    assert!(!TaskState::Running.is_terminal());
    assert!(TaskState::Exited(TaskExit::ok()).is_terminal());
    assert!(TaskState::Failed(TaskError::new("boom")).is_terminal());
    assert!(
        TaskState::Cancelled {
            reason: TaskCancelReason::Requested
        }
        .is_terminal()
    );
    assert!(
        TaskState::TimedOut {
            kind: TaskTimeoutKind::Idle
        }
        .is_terminal()
    );
    assert!(
        TaskState::Interrupted {
            reason: "resumed".to_string()
        }
        .is_terminal()
    );
}

#[tokio::test]
async fn spawn_yield_returns_inline_for_fast_and_handle_for_slow() {
    let backend = Arc::new(ClosureBackend::new(|spec, _cancel, output| {
        Box::pin(async move {
            let handle = ScriptedTaskHandle::new(output.clone(), false);
            if spec.label == "fast" {
                output.push_str("done-fast");
                handle.finish(TaskOutcome::Exited(TaskExit::code(0)));
            } else {
                output.push_str("starting");
            }
            Ok(Box::new(handle) as Box<dyn RunningTask>)
        })
    }));
    let registry = TaskRegistry::new(backend).with_clocks(TaskClocks {
        spawn_yield_ms: 80,
        default_wait_ms: 50,
        idle_timeout_ms: None,
        max_lifetime_ms: None,
        retention_ttl_ms: 60_000,
    });

    let fast = registry
        .spawn(spec_for("s1", "t-fast", "fast"))
        .await
        .unwrap();
    assert_eq!(fast.record.state, TaskState::Exited(TaskExit::code(0)));
    assert_eq!(fast.output, "done-fast");

    let slow = registry
        .spawn(spec_for("s1", "t-slow", "slow"))
        .await
        .unwrap();
    assert_eq!(slow.record.state, TaskState::Running);
    assert_eq!(slow.output, "starting");
    assert_eq!(registry.active_count("s1"), 1);

    registry.shutdown().await;
    assert_eq!(registry.active_count("s1"), 0);
}

#[tokio::test]
async fn incremental_output_wait_window_and_bounded_buffer() {
    let mut buf = TaskOutputBuffer::new(10);
    buf.push(b"0123456789ABCDEF");
    assert_eq!(buf.total_bytes(), 16);
    assert_eq!(buf.omitted_bytes(), 6);
    assert!(buf.is_truncated());

    let (chunk, next, omitted, truncated) = buf.read_from(0, Some(100));
    assert_eq!(chunk, "01234BCDEF");
    assert_eq!(next, 16);
    assert_eq!(omitted, 6);
    assert!(truncated);

    let sink_slot: Arc<Mutex<Option<TaskOutputSink>>> = Arc::new(Mutex::new(None));
    let sink_capture = Arc::clone(&sink_slot);
    let backend = Arc::new(ClosureBackend::new(move |_spec, _cancel, output| {
        *sink_capture.lock().unwrap() = Some(output.clone());
        let handle = ScriptedTaskHandle::new(output, false);
        Box::pin(async move { Ok(Box::new(handle) as Box<dyn RunningTask>) })
    }));
    let registry = TaskRegistry::new(backend).with_clocks(TaskClocks {
        spawn_yield_ms: 0,
        default_wait_ms: 500,
        idle_timeout_ms: None,
        max_lifetime_ms: None,
        retention_ttl_ms: 60_000,
    });

    registry
        .spawn(spec_for("s1", "t-wait", "wait"))
        .await
        .unwrap();
    let writer = sink_slot.lock().unwrap().clone().unwrap();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(30)).await;
        writer.push_str("delayed-chunk");
    });

    let read = registry
        .read_output("s1", "t-wait", Some(0), Some(500), None)
        .await
        .unwrap();
    assert_eq!(read.output, "delayed-chunk");
    assert_eq!(read.next_cursor, 13);
    assert!(!read.is_terminal);

    registry.shutdown().await;
}

#[tokio::test]
async fn idle_and_lifetime_timeouts_and_retention_ttl_prune() {
    let now = Arc::new(AtomicU64::new(1_000));
    let now_clock = Arc::clone(&now);
    let backend = Arc::new(ClosureBackend::new(|spec, _cancel, output| {
        let label = spec.label.clone();
        let handle = ScriptedTaskHandle::new(output.clone(), false);
        if label == "noisy" {
            tokio::spawn(async move {
                loop {
                    output.push_str("tick");
                    tokio::time::sleep(Duration::from_millis(15)).await;
                }
            });
        }
        Box::pin(async move { Ok(Box::new(handle) as Box<dyn RunningTask>) })
    }));
    let registry = TaskRegistry::new(backend)
        .with_clock(move || now_clock.load(Ordering::SeqCst))
        .with_clocks(TaskClocks {
            spawn_yield_ms: 0,
            default_wait_ms: 20,
            idle_timeout_ms: Some(60),
            max_lifetime_ms: None,
            retention_ttl_ms: 500,
        });

    registry
        .spawn(spec_for("s1", "t-idle", "quiet"))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(120)).await;
    let idle_rec = registry.get("s1", "t-idle").unwrap();
    assert_eq!(
        idle_rec.state,
        TaskState::TimedOut {
            kind: TaskTimeoutKind::Idle
        }
    );

    let mut lifetime_spec = spec_for("s1", "t-life", "noisy");
    lifetime_spec.clocks = Some(TaskClocks {
        spawn_yield_ms: 0,
        default_wait_ms: 20,
        idle_timeout_ms: Some(500),
        max_lifetime_ms: Some(80),
        retention_ttl_ms: 500,
    });
    registry.spawn(lifetime_spec).await.unwrap();
    tokio::time::sleep(Duration::from_millis(150)).await;
    let life_rec = registry.get("s1", "t-life").unwrap();
    assert_eq!(
        life_rec.state,
        TaskState::TimedOut {
            kind: TaskTimeoutKind::Lifetime
        }
    );

    assert_eq!(registry.prune_expired(), 0);
    now.store(1_600, Ordering::SeqCst);
    assert_eq!(registry.prune_expired(), 2);
    assert!(registry.list("s1").is_empty());
}

struct DroppingSpawner;

impl TaskSpawner for DroppingSpawner {
    fn spawn(&self, future: BoxFuture<'static, ()>) {
        // Immediately drop without polling to verify RAII finalize-once guard.
        drop(future);
    }
}

#[tokio::test]
async fn dropped_supervisor_future_finalizes_once() {
    let backend = Arc::new(ClosureBackend::new(|_spec, _cancel, output| {
        let handle = ScriptedTaskHandle::new(output, false);
        Box::pin(async move { Ok(Box::new(handle) as Box<dyn RunningTask>) })
    }));
    let registry = TaskRegistry::new(backend)
        .with_spawner(Arc::new(DroppingSpawner))
        .with_clocks(TaskClocks {
            spawn_yield_ms: 0,
            default_wait_ms: 10,
            idle_timeout_ms: None,
            max_lifetime_ms: None,
            retention_ttl_ms: 60_000,
        });

    let snap = registry
        .spawn(spec_for("s1", "t-drop", "drop"))
        .await
        .unwrap();
    assert!(snap.record.state.is_terminal());
    assert!(matches!(snap.record.state, TaskState::Failed(_)));
}

#[tokio::test]
async fn notification_spills_at_6k_and_wakes_only_owner() {
    let store: Arc<dyn SessionStore> = Arc::new(MemorySessionStore::new());
    let blobs = Arc::new(MemoryBlobStore::new());
    let owner = store.create().unwrap().id;
    let other = store.create().unwrap().id;

    let wake_count = Arc::new(AtomicUsize::new(0));
    let wake_counter = Arc::clone(&wake_count);
    let notifications = TaskNotifications::new(Arc::clone(&store)).with_blob_store(blobs);
    notifications.set_owner(owner.clone());
    notifications.set_waker(Some(Arc::new(move || {
        wake_counter.fetch_add(1, Ordering::SeqCst);
    })));

    let backend = Arc::new(ClosureBackend::new(|_spec, _cancel, output| {
        let big = "x".repeat(8_000);
        output.push_str(&big);
        let handle = ScriptedTaskHandle::new(output, false);
        handle.finish(TaskOutcome::Exited(TaskExit::code(0)));
        Box::pin(async move { Ok(Box::new(handle) as Box<dyn RunningTask>) })
    }));

    let registry = TaskRegistry::new(backend)
        .with_notifications(notifications.clone())
        .with_limits(TaskLimits {
            notification_max_chars: 6_000,
            ..TaskLimits::default()
        })
        .with_clocks(TaskClocks {
            spawn_yield_ms: 200,
            ..TaskClocks::default()
        });

    registry
        .spawn(spec_for(&other, "t-other", "other"))
        .await
        .unwrap();
    assert_eq!(wake_count.load(Ordering::SeqCst), 0);
    assert!(notifications.take_wake_inputs(&other).is_empty());
    assert!(notifications.take_wake_inputs(&owner).is_empty());

    let other_session = store.load(&other).unwrap();
    let other_entry = other_session
        .entries
        .iter()
        .find_map(|entry| match &entry.kind {
            EntryKind::TaskNotification {
                task_id,
                text,
                artifact_ref,
                ..
            } => Some((task_id.clone(), text.clone(), artifact_ref.clone())),
            _ => None,
        })
        .expect("persisted task notification for other session");
    assert_eq!(other_entry.0, "t-other");
    assert!(other_entry.1.chars().count() <= 6_000);
    assert!(other_entry.2.is_some());

    registry
        .spawn(spec_for(&owner, "t-owner", "owner"))
        .await
        .unwrap();
    assert_eq!(wake_count.load(Ordering::SeqCst), 1);
    assert!(registry.take_wake_inputs(&other).is_empty());
    assert_eq!(registry.take_wake_inputs(&owner).len(), 1);
}

#[tokio::test]
async fn shared_registry_isolates_wake_queues_across_sessions() {
    let store: Arc<dyn SessionStore> = Arc::new(MemorySessionStore::new());
    let s1 = store.create().unwrap().id;
    let s2 = store.create().unwrap().id;
    let notifications = TaskNotifications::new(Arc::clone(&store));
    let backend = Arc::new(ClosureBackend::new(|_spec, _cancel, output| {
        let handle = ScriptedTaskHandle::new(output, false);
        handle.finish(TaskOutcome::Exited(TaskExit::code(0)));
        Box::pin(async move { Ok(Box::new(handle) as Box<dyn RunningTask>) })
    }));
    let registry = TaskRegistry::new(backend)
        .with_notifications(notifications)
        .with_clocks(TaskClocks {
            spawn_yield_ms: 200,
            ..TaskClocks::default()
        });
    registry.spawn(spec_for(&s1, "t-s1", "one")).await.unwrap();
    registry.spawn(spec_for(&s2, "t-s2", "two")).await.unwrap();
    assert_eq!(registry.pending_wake_count(&s1), 1);
    assert_eq!(registry.pending_wake_count(&s2), 1);
    let w1 = registry.take_wake_inputs(&s1);
    assert_eq!(w1.len(), 1);
    assert_eq!(registry.pending_wake_count(&s1), 0);
    assert_eq!(registry.pending_wake_count(&s2), 1);
    let w2 = registry.take_wake_inputs(&s2);
    assert_eq!(w2.len(), 1);
    assert_eq!(registry.pending_wake_count(&s2), 0);
}

struct DenyInputAuthorizer;

impl TaskControlAuthorizer for DenyInputAuthorizer {
    fn authorize(
        &self,
        _caller_session_id: &str,
        _record: &TaskRecord,
        action: &TaskControlAction,
    ) -> Result<(), LoomError> {
        if matches!(action, TaskControlAction::SendInput { .. }) {
            return Err(LoomError::new(ErrorKind::Permission, "input policy denied"));
        }
        Ok(())
    }
}

#[tokio::test]
async fn cross_session_and_authorizer_fail_closed() {
    let backend = Arc::new(ClosureBackend::new(|_spec, _cancel, output| {
        let handle = ScriptedTaskHandle::new(output, true);
        Box::pin(async move { Ok(Box::new(handle) as Box<dyn RunningTask>) })
    }));
    let registry = TaskRegistry::new(backend)
        .with_authorizer(Arc::new(DenyInputAuthorizer))
        .with_clocks(TaskClocks {
            spawn_yield_ms: 0,
            ..TaskClocks::default()
        });

    registry
        .spawn(spec_for("s1", "t-auth", "auth"))
        .await
        .unwrap();

    let err = registry.send_input("s2", "t-auth", b"hi").unwrap_err();
    assert_eq!(err.kind, ErrorKind::Permission);

    let err = registry.send_input("s1", "t-auth", b"hi").unwrap_err();
    assert_eq!(err.kind, ErrorKind::Permission);

    let err = registry.stop("s2", "t-auth").await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::Permission);

    let stopped = registry.stop("s1", "t-auth").await.unwrap();
    assert_eq!(
        stopped.record.state,
        TaskState::Cancelled {
            reason: TaskCancelReason::Requested
        }
    );
}

struct RecordingHook {
    events: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl Hook for RecordingHook {
    async fn on_event(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        event: &HookEvent,
    ) -> Result<(), LoomError> {
        let label = match event {
            HookEvent::TaskSpawned { task_id, .. } => format!("spawned:{task_id}"),
            HookEvent::TaskProgress { task_id, .. } => format!("progress:{task_id}"),
            HookEvent::TaskEnded {
                task_id, status, ..
            } => format!("ended:{task_id}:{status}"),
            _ => return Ok(()),
        };
        self.events.lock().unwrap().push(label);
        // Errors on Notify hooks must be isolated and swallowed.
        Err(LoomError::new(ErrorKind::Internal, "hook failure"))
    }
}

#[tokio::test]
async fn task_hooks_emit_and_isolate_errors() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let mut hooks = HookRegistry::new();
    hooks.add(Arc::new(RecordingHook {
        events: Arc::clone(&events),
    }));
    let backend = Arc::new(ClosureBackend::new(|_spec, _cancel, output| {
        output.push_str("hello");
        let handle = ScriptedTaskHandle::new(output, false);
        handle.finish(TaskOutcome::Exited(TaskExit::code(0)));
        Box::pin(async move { Ok(Box::new(handle) as Box<dyn RunningTask>) })
    }));
    let registry = TaskRegistry::new(backend)
        .with_hooks(hooks)
        .with_clocks(TaskClocks {
            spawn_yield_ms: 200,
            ..TaskClocks::default()
        });

    let snap = registry
        .spawn(spec_for("s1", "t-hook", "hook"))
        .await
        .unwrap();
    assert!(snap.record.state.is_terminal());

    let seen = events.lock().unwrap().clone();
    assert!(seen.iter().any(|e| e == "spawned:t-hook"), "{seen:?}");
    assert!(seen.iter().any(|e| e == "ended:t-hook:exited"), "{seen:?}");
}

#[tokio::test]
async fn restart_orphan_reconciliation_is_idempotent() {
    let store: Arc<dyn SessionStore> = Arc::new(MemorySessionStore::new());
    let session_id = store.create().unwrap().id;
    let record = TaskRecord {
        id: TaskId::new("t-orphan"),
        session_id: session_id.clone(),
        branch_id: None,
        execution: None,
        origin_call_id: None,
        kind: loom_tasks::TaskKind::new("job"),
        label: "orphan".to_string(),
        metadata: Default::default(),
        state: TaskState::Running,
        created_at_ms: 1,
        updated_at_ms: 1,
        finished_at_ms: None,
        clocks: TaskClocks::default(),
        output: Default::default(),
        authority: LaunchAuthorityDescriptor::new(&session_id, "job", "d", 1),
        interactive: false,
        notified: false,
    };
    persist_task_record(store.as_ref(), &session_id, &record).unwrap();

    let first = reconcile_orphan_running_tasks(store.as_ref(), &session_id).unwrap();
    assert_eq!(first, vec![TaskId::new("t-orphan")]);

    let loaded = store.load(&session_id).unwrap();
    let persisted = session_metadata(&loaded, TASK_RECORD_METADATA_NAMESPACE);
    let updated: TaskRecord = serde_json::from_value(persisted["t-orphan"].clone()).unwrap();
    assert_eq!(
        updated.state,
        TaskState::Interrupted {
            reason: "resumed".to_string()
        }
    );

    let second = reconcile_orphan_running_tasks(store.as_ref(), &session_id).unwrap();
    assert!(second.is_empty());
}

#[tokio::test]
async fn generic_control_tools_end_to_end_and_annotations() {
    let backend = Arc::new(ClosureBackend::new(|_spec, _cancel, output| {
        output.push_str("boot ");
        let handle = ScriptedTaskHandle::new(output, true);
        Box::pin(async move { Ok(Box::new(handle) as Box<dyn RunningTask>) })
    }));
    let registry = Arc::new(TaskRegistry::new(backend).with_clocks(TaskClocks {
        spawn_yield_ms: 0,
        default_wait_ms: 50,
        ..TaskClocks::default()
    }));

    registry
        .spawn(spec_for("s1", "t-tool", "tool"))
        .await
        .unwrap();

    let output_tool = TaskOutputTool::new(Arc::clone(&registry), "s1").with_name("custom_output");
    let input_tool = TaskInputTool::new(Arc::clone(&registry), "s1");
    let stop_tool = TaskStopTool::new(Arc::clone(&registry), "s1");
    let list_tool = TaskListTool::new(Arc::clone(&registry), "s1");

    assert_eq!(output_tool.name(), "custom_output");
    assert!(output_tool.annotations().read_only_hint);
    assert!(list_tool.annotations().read_only_hint);
    assert!(!input_tool.annotations().read_only_hint);
    assert!(!stop_tool.annotations().read_only_hint);
    assert_eq!(
        input_tool.execution_mode(),
        loom_core::ExecutionMode::Sequential
    );
    assert_eq!(
        stop_tool.execution_mode(),
        loom_core::ExecutionMode::Sequential
    );

    let text_of = |res: &loom_core::ToolResult| -> String {
        res.content
            .iter()
            .filter_map(|b| match b {
                loom_core::ContentBlock::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    };

    let list_res = list_tool
        .execute(
            json!({}),
            ToolContext::new("c1", "task_list", CancellationToken::new()),
        )
        .await;
    assert!(!list_res.is_error);
    assert!(text_of(&list_res).contains("t-tool"));

    let in_res = input_tool
        .execute(
            json!({ "task_id": "t-tool", "text": "ping" }),
            ToolContext::new("c2", "task_input", CancellationToken::new()),
        )
        .await;
    assert!(!in_res.is_error);

    let out_res = output_tool
        .execute(
            json!({ "task_id": "t-tool", "cursor": 0, "wait_ms": 20 }),
            ToolContext::new("c3", "custom_output", CancellationToken::new()),
        )
        .await;
    assert!(!out_res.is_error);
    assert!(text_of(&out_res).contains("boot echo:ping"));

    let stop_res = stop_tool
        .execute(
            json!({ "task_id": "t-tool" }),
            ToolContext::new("c4", "task_stop", CancellationToken::new()),
        )
        .await;
    assert!(!stop_res.is_error);
    assert!(text_of(&stop_res).contains("cancelled"));
}

#[tokio::test]
async fn read_output_caps_extreme_wait_ms_without_panicking() {
    let sink_slot: Arc<Mutex<Option<TaskOutputSink>>> = Arc::new(Mutex::new(None));
    let sink_capture = Arc::clone(&sink_slot);
    let backend = Arc::new(ClosureBackend::new(move |_spec, _cancel, output| {
        *sink_capture.lock().unwrap() = Some(output.clone());
        let handle = ScriptedTaskHandle::new(output, false);
        Box::pin(async move { Ok(Box::new(handle) as Box<dyn RunningTask>) })
    }));
    let registry = TaskRegistry::new(backend).with_clocks(TaskClocks {
        spawn_yield_ms: 0,
        default_wait_ms: 50,
        idle_timeout_ms: None,
        max_lifetime_ms: None,
        retention_ttl_ms: 60_000,
    });
    let snap = registry
        .spawn(TaskSpec::new(
            "s-max-wait",
            "job",
            "max-wait",
            json!({}),
            LaunchAuthorityDescriptor::new("s-max-wait", "test", "d1", 1),
        ))
        .await
        .unwrap();
    assert!(snap.output.is_empty());
    assert!(!snap.record.state.is_terminal());
    let writer = sink_slot.lock().unwrap().clone().unwrap();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(30)).await;
        writer.push_str("late-ready");
    });
    // No unread bytes exist at cursor 0, so read_output enters the wait branch
    // where an uncapped u64::MAX Duration would overflow Instant::add.
    let read = tokio::time::timeout(
        Duration::from_secs(2),
        registry.read_output(
            "s-max-wait",
            snap.record.id.as_str(),
            Some(0),
            Some(u64::MAX),
            None,
        ),
    )
    .await
    .expect("read_output must wake once output arrives")
    .unwrap();
    assert_eq!(read.output, "late-ready");
    assert!(!read.is_terminal);
    let _ = registry.stop("s-max-wait", snap.record.id.as_str()).await;
}

#[tokio::test]
async fn shutdown_session_clears_pending_wake_inputs() {
    let store: Arc<dyn SessionStore> = Arc::new(MemorySessionStore::new());
    let session_id = store.create().unwrap().id;
    let notifications = TaskNotifications::new(Arc::clone(&store));
    let backend = Arc::new(ClosureBackend::new(|_spec, _cancel, output| {
        let handle = ScriptedTaskHandle::new(output, false);
        handle.finish(TaskOutcome::Exited(TaskExit::code(0)));
        Box::pin(async move { Ok(Box::new(handle) as Box<dyn RunningTask>) })
    }));
    let registry = TaskRegistry::new(backend)
        .with_notifications(notifications)
        .with_clocks(TaskClocks {
            spawn_yield_ms: 200,
            ..TaskClocks::default()
        });
    registry
        .spawn(TaskSpec::new(
            &session_id,
            "job",
            "done",
            json!({}),
            LaunchAuthorityDescriptor::new(&session_id, "test", "d1", 1),
        ))
        .await
        .unwrap();
    assert_eq!(registry.pending_wake_count(&session_id), 1);

    registry.shutdown_session(&session_id);
    assert_eq!(registry.pending_wake_count(&session_id), 0);
    assert!(registry.take_wake_inputs(&session_id).is_empty());
}

#[tokio::test]
async fn cancel_branch_cancels_only_target_session_with_branch_changed_and_notifies() {
    let store: Arc<dyn SessionStore> = Arc::new(MemorySessionStore::new());
    let s1 = store.create().unwrap().id;
    let s2 = store.create().unwrap().id;

    let events = Arc::new(Mutex::new(Vec::new()));
    let mut hooks = HookRegistry::new();
    hooks.add(Arc::new(RecordingHook {
        events: Arc::clone(&events),
    }));

    let notifications = TaskNotifications::new(Arc::clone(&store));
    let backend = Arc::new(ClosureBackend::new(|spec, _cancel, output| {
        let handle = ScriptedTaskHandle::new(output, false);
        if spec.label == "already-done" {
            handle.finish(TaskOutcome::Exited(TaskExit::code(0)));
        }
        Box::pin(async move { Ok(Box::new(handle) as Box<dyn RunningTask>) })
    }));
    let registry = TaskRegistry::new(backend)
        .with_hooks(hooks)
        .with_notifications(notifications)
        .with_clocks(TaskClocks {
            spawn_yield_ms: 50,
            default_wait_ms: 50,
            ..TaskClocks::default()
        });

    registry
        .spawn(spec_for(&s1, "t-s1-done", "already-done"))
        .await
        .unwrap();
    registry
        .spawn(spec_for(&s1, "t-s1-live", "live"))
        .await
        .unwrap();
    registry
        .spawn(spec_for(&s2, "t-s2-live", "live"))
        .await
        .unwrap();

    let cancelled = registry.cancel_branch(&s1).await;
    assert_eq!(cancelled, 1);

    let s1_live = registry.get(&s1, "t-s1-live").unwrap();
    assert_eq!(
        s1_live.state,
        TaskState::Cancelled {
            reason: TaskCancelReason::BranchChanged
        }
    );
    assert!(s1_live.notified);

    let s1_done = registry.get(&s1, "t-s1-done").unwrap();
    assert_eq!(s1_done.state, TaskState::Exited(TaskExit::code(0)));

    let s2_live = registry.get(&s2, "t-s2-live").unwrap();
    assert_eq!(s2_live.state, TaskState::Running);

    let seen = events.lock().unwrap().clone();
    assert!(
        seen.iter().any(|e| e == "ended:t-s1-live:cancelled"),
        "{seen:?}"
    );

    let loaded_s1 = store.load(&s1).unwrap();
    let branch_notice = loaded_s1
        .entries
        .iter()
        .find_map(|entry| match &entry.kind {
            EntryKind::TaskNotification {
                task_id,
                kind,
                summary,
                ..
            } if task_id == "t-s1-live" => Some((kind.clone(), summary.clone())),
            _ => None,
        });
    let (kind, summary) = branch_notice.expect("persisted branch cancel notification");
    assert!(kind.ends_with(":cancelled"), "{kind}");
    assert_eq!(summary.as_deref(), Some("cancelled: branch_changed"));

    assert_eq!(registry.cancel_branch(&s1).await, 0);
    registry.shutdown().await;
}

#[tokio::test]
async fn set_authorizer_replaces_authorizer_after_construction() {
    let backend = Arc::new(ClosureBackend::new(|_spec, _cancel, output| {
        let handle = ScriptedTaskHandle::new(output, true);
        Box::pin(async move { Ok(Box::new(handle) as Box<dyn RunningTask>) })
    }));
    let registry = TaskRegistry::new(backend).with_clocks(TaskClocks {
        spawn_yield_ms: 0,
        ..TaskClocks::default()
    });
    registry
        .spawn(spec_for("s1", "t-swap", "swap"))
        .await
        .unwrap();

    registry.send_input("s1", "t-swap", b"before").unwrap();
    registry.set_authorizer(Some(Arc::new(DenyInputAuthorizer)));
    let denied = registry.send_input("s1", "t-swap", b"after").unwrap_err();
    assert_eq!(denied.kind, ErrorKind::Permission);

    registry.set_authorizer(None);
    registry.send_input("s1", "t-swap", b"cleared").unwrap();
    registry.shutdown().await;
}

#[test]
fn reconcile_orphan_running_task_entries_is_pure_and_idempotent() {
    let store: Arc<dyn SessionStore> = Arc::new(MemorySessionStore::new());
    let session_id = store.create().unwrap().id;
    let record = TaskRecord {
        id: TaskId::new("t-pure"),
        session_id: session_id.clone(),
        branch_id: None,
        execution: None,
        origin_call_id: None,
        kind: loom_tasks::TaskKind::new("job"),
        label: "pure".to_string(),
        metadata: Default::default(),
        state: TaskState::Queued,
        created_at_ms: 1,
        updated_at_ms: 1,
        finished_at_ms: None,
        clocks: TaskClocks::default(),
        output: Default::default(),
        authority: LaunchAuthorityDescriptor::new(&session_id, "job", "d", 1),
        interactive: false,
        notified: false,
    };
    persist_task_record(store.as_ref(), &session_id, &record).unwrap();

    let before = store.load(&session_id).unwrap();
    let (ids, entries) = loom_tasks::reconcile_orphan_running_task_entries(&before).unwrap();
    assert_eq!(ids, vec![TaskId::new("t-pure")]);
    assert_eq!(entries.len(), 1);
    // Pure helper performs zero store writes.
    assert_eq!(
        store.load(&session_id).unwrap().entries.len(),
        before.entries.len()
    );

    for entry in entries {
        store.append(&session_id, entry).unwrap();
    }
    let after = store.load(&session_id).unwrap();
    let (ids2, entries2) = loom_tasks::reconcile_orphan_running_task_entries(&after).unwrap();
    assert!(ids2.is_empty());
    assert!(entries2.is_empty());
}

#[tokio::test]
async fn cancel_branch_sync_cancels_active_tasks_with_branch_changed() {
    let store: Arc<dyn SessionStore> = Arc::new(MemorySessionStore::new());
    let s1 = store.create().unwrap().id;
    let notifications = TaskNotifications::new(Arc::clone(&store));
    let backend = Arc::new(ClosureBackend::new(|_spec, _cancel, output| {
        let handle = ScriptedTaskHandle::new(output, false);
        Box::pin(async move { Ok(Box::new(handle) as Box<dyn RunningTask>) })
    }));
    let registry = TaskRegistry::new(backend)
        .with_notifications(notifications)
        .with_clocks(TaskClocks {
            spawn_yield_ms: 0,
            ..TaskClocks::default()
        });
    registry
        .spawn(spec_for(&s1, "t-sync-cancel", "sync"))
        .await
        .unwrap();

    assert_eq!(registry.cancel_branch_sync(&s1), 1);
    for _ in 0..50 {
        if registry
            .get(&s1, "t-sync-cancel")
            .unwrap()
            .state
            .is_terminal()
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        registry.get(&s1, "t-sync-cancel").unwrap().state,
        TaskState::Cancelled {
            reason: TaskCancelReason::BranchChanged
        }
    );
    assert_eq!(registry.active_count(&s1), 0);
}

fn register_counter(
    notifications: &TaskNotifications,
    session_id: &str,
) -> (Arc<AtomicUsize>, loom_tasks::TaskWakerGuard) {
    let hits = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&hits);
    let guard = notifications.register_session_waker(
        session_id,
        Arc::new(move || {
            counter.fetch_add(1, Ordering::SeqCst);
        }),
    );
    (hits, guard)
}

fn has_task_notification(store: &dyn SessionStore, session_id: &str, target: &str) -> bool {
    store.load(session_id).unwrap().entries.iter().any(
        |e| matches!(&e.kind, EntryKind::TaskNotification { task_id, .. } if task_id == target),
    )
}

#[tokio::test]
async fn multi_session_wakers_route_persist_before_wake_and_isolate_queues() {
    let store: Arc<dyn SessionStore> = Arc::new(MemorySessionStore::new());
    let (root, child) = (store.create().unwrap().id, store.create().unwrap().id);
    let notifications = TaskNotifications::new(Arc::clone(&store));
    let (root_wakes, _root_guard) = register_counter(&notifications, &root);
    let (child_wakes, child_seen_persisted) = (
        Arc::new(AtomicUsize::new(0)),
        Arc::new(AtomicBool::new(false)),
    );
    let (c_count, c_seen, s_ref, n_ref, c_id) = (
        Arc::clone(&child_wakes),
        Arc::clone(&child_seen_persisted),
        Arc::clone(&store),
        notifications.clone(),
        child.clone(),
    );
    let _child_guard = notifications.register_session_waker(
        &child,
        Arc::new(move || {
            // Re-entering store and notifications proves locks are released before wake.
            if has_task_notification(s_ref.as_ref(), &c_id, "t-child")
                && n_ref.pending_wake_count(&c_id) == 1
            {
                c_seen.store(true, Ordering::SeqCst);
            }
            c_count.fetch_add(1, Ordering::SeqCst);
        }),
    );

    let done = TaskState::Exited(TaskExit::code(0));
    notifications
        .deliver(&root, "t-root", "job", &done, None, "root-out")
        .await
        .unwrap();
    assert_eq!(root_wakes.load(Ordering::SeqCst), 1);
    assert_eq!(child_wakes.load(Ordering::SeqCst), 0);
    notifications
        .deliver(&child, "t-child", "job", &done, None, "child-out")
        .await
        .unwrap();
    assert_eq!(root_wakes.load(Ordering::SeqCst), 1);
    assert_eq!(child_wakes.load(Ordering::SeqCst), 1);
    assert!(child_seen_persisted.load(Ordering::SeqCst));
    assert!(has_task_notification(store.as_ref(), &root, "t-root"));
    assert!(!has_task_notification(store.as_ref(), &root, "t-child"));
    assert!(!has_task_notification(store.as_ref(), &child, "t-root"));
    assert_eq!(notifications.take_wake_inputs(&child).len(), 1);
    assert_eq!(notifications.pending_wake_count(&root), 1);
    assert_eq!(notifications.take_wake_inputs(&root).len(), 1);
}

#[tokio::test]
async fn dropping_older_waker_guard_preserves_newer_registration() {
    let store: Arc<dyn SessionStore> = Arc::new(MemorySessionStore::new());
    let session = store.create().unwrap().id;
    let notifications = TaskNotifications::new(Arc::clone(&store));
    let (first_hits, g1) = register_counter(&notifications, &session);
    let (second_hits, _g2) = register_counter(&notifications, &session);
    assert_ne!(g1.id(), _g2.id());
    drop(g1);

    let done = TaskState::Exited(TaskExit::code(0));
    notifications
        .deliver(&session, "t-1", "job", &done, None, "ok")
        .await
        .unwrap();
    assert_eq!(first_hits.load(Ordering::SeqCst), 0);
    assert_eq!(second_hits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn dropping_active_waker_guard_stops_wake_but_still_persists() {
    let store: Arc<dyn SessionStore> = Arc::new(MemorySessionStore::new());
    let (owner, child) = (store.create().unwrap().id, store.create().unwrap().id);
    let notifications = TaskNotifications::new(Arc::clone(&store));
    notifications.set_owner(&owner);
    let (hits, guard) = register_counter(&notifications, &child);

    let done = TaskState::Exited(TaskExit::code(0));
    notifications
        .deliver(&child, "t-before", "job", &done, None, "before")
        .await
        .unwrap();
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    assert_eq!(notifications.pending_wake_count(&child), 1);
    notifications.clear_wake_inputs(&child);
    assert_eq!(notifications.pending_wake_count(&child), 0);

    guard.unregister();
    notifications
        .deliver(&child, "t-after", "job", &done, None, "after")
        .await
        .unwrap();
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    assert_eq!(notifications.pending_wake_count(&child), 0);
    assert!(has_task_notification(store.as_ref(), &child, "t-after"));
}
