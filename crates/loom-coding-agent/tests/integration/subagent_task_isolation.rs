use std::sync::{Arc, Mutex};
use std::time::Duration;

use loom_coding_agent::config::{Config, ModelOverride};
use loom_coding_agent::session::CodingSession;
use loom_core::{
    CancellationToken, ModelEvent, ModelProvider, ModelRequest, ModelStream, PendingModelSwitch,
};
use loom_session::EntryKind;
use loom_subagent::{ChildRunSpec, ChildSessionMode, ChildSessionSpec, SubagentToolHost};
use loom_tasks::{LaunchAuthorityDescriptor, TaskSpec, TaskState};
use loom_testing::ScriptedProvider;
use serde_json::json;

use crate::subagent_support::{assistant_calls, assistant_text, test_config, workspace};

#[derive(Clone)]
struct ModelRecordingProvider {
    name: &'static str,
    seen_models: Arc<Mutex<Vec<String>>>,
    reply: String,
}

impl ModelProvider for ModelRecordingProvider {
    fn name(&self) -> &str {
        self.name
    }

    fn stream(&self, request: ModelRequest) -> ModelStream {
        self.seen_models.lock().unwrap().push(request.model.clone());
        let reply = self.reply.clone();
        let mut message = loom_core::Message::assistant_text(reply);
        message.stop_reason = Some(loom_core::StopReason::EndTurn);
        Box::pin(futures::stream::iter(vec![ModelEvent::Message(message)]))
    }
}

#[tokio::test]
async fn resumed_child_preserves_persisted_model_change_and_avoids_redundant_append() {
    let (_dir, ws) = workspace();
    let mut config = test_config();
    config.models.insert(
        "model-b".to_string(),
        ModelOverride {
            provider: Some("openai".to_string()),
            ..Default::default()
        },
    );
    let seen_models = Arc::new(Mutex::new(Vec::new()));
    let provider = Arc::new(ModelRecordingProvider {
        name: "openai",
        seen_models: Arc::clone(&seen_models),
        reply: "ok".to_string(),
    });
    let session = CodingSession::builder(&ws)
        .config(config)
        .provider(provider.clone())
        .build()
        .unwrap();
    let host = session.subagent_host();
    let def = host
        .resolve_definition("general-purpose")
        .unwrap()
        .with_model("openai/test-model");
    let handle = host
        .spawn_child_with_worktree(
            ChildSessionSpec::new(session.session_id().to_string(), ChildSessionMode::Fresh)
                .with_definition(def.clone()),
            false,
        )
        .await
        .unwrap();
    let child_id = handle.child_session_id;
    let store = session.store();

    // First run on spawn-time model.
    host.run_child_with_worktree(
        &ChildRunSpec::new(&child_id, def.clone(), 1, "first", 4, None),
        false,
        CancellationToken::new(),
        None,
    )
    .await
    .unwrap();

    // Simulate a model switch persisted to the child session log.
    store
        .append(
            &child_id,
            EntryKind::ModelChange {
                model: "model-b".to_string(),
                provider: Some("openai".to_string()),
            },
        )
        .unwrap();
    let model_changes_before = store
        .load(&child_id)
        .unwrap()
        .entries
        .iter()
        .filter(|e| matches!(e.kind, EntryKind::ModelChange { .. }))
        .count();

    // Resume must honor the persisted ModelChange ("model-b") and avoid
    // appending a duplicate ModelChange entry.
    seen_models.lock().unwrap().clear();
    host.resume_child_with_worktree(
        &ChildRunSpec::new(&child_id, def, 1, "second", 4, None),
        CancellationToken::new(),
        None,
    )
    .await
    .unwrap();
    assert_eq!(*seen_models.lock().unwrap(), vec!["model-b".to_string()]);
    let model_changes_after = store
        .load(&child_id)
        .unwrap()
        .entries
        .iter()
        .filter(|e| matches!(e.kind, EntryKind::ModelChange { .. }))
        .count();
    assert_eq!(
        model_changes_after, model_changes_before,
        "resuming with matching persisted ModelChange must not append a duplicate entry"
    );
}

#[tokio::test]
async fn child_switch_reuses_existing_model_switch_slot_on_resume() {
    let (_dir, ws) = workspace();
    let mut config = Config {
        model: Some("test-model".to_string()),
        provider: Some("openai".to_string()),
        ..test_config()
    };
    config.models.insert(
        "model-next".to_string(),
        ModelOverride {
            provider: Some("openai".to_string()),
            ..Default::default()
        },
    );
    let seen_models = Arc::new(Mutex::new(Vec::new()));
    let provider_a = Arc::new(ModelRecordingProvider {
        name: "openai",
        seen_models: Arc::clone(&seen_models),
        reply: "from-a".to_string(),
    });
    let provider_b = Arc::new(ModelRecordingProvider {
        name: "openai",
        seen_models: Arc::clone(&seen_models),
        reply: "from-b".to_string(),
    });
    let session = CodingSession::builder(&ws)
        .config(config)
        .provider(provider_a)
        .build()
        .unwrap();
    let host = session.subagent_host();
    let def = host.resolve_definition("general-purpose").unwrap();
    let handle = host
        .delegate_background(
            ChildSessionSpec::new(session.session_id().to_string(), ChildSessionMode::Fresh)
                .with_definition(def),
            "initial",
            false,
            None,
        )
        .await
        .unwrap();
    let child_id = handle.child_session_id;

    // Wait for child to finish to Idle.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        if host
            .runtime()
            .child_status(&child_id)
            .is_some_and(|s| s.state == loom_subagent::ChildState::Idle)
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        host.runtime().child_status(&child_id).unwrap().state,
        loom_subagent::ChildState::Idle
    );

    // Switch model while Idle -> persists ModelChange and queues on existing slot.
    host.request_child_model_switch_with_provider(
        session.session_id(),
        &child_id,
        PendingModelSwitch::new(provider_b, "model-next", Default::default()),
        Some("openai".to_string()),
    )
    .unwrap();
    assert!(
        host.runtime()
            .model_switch_slot(&child_id)
            .is_some_and(|slot| slot.is_pending())
    );

    seen_models.lock().unwrap().clear();
    host.send_message(&child_id, "continue after switch")
        .unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        if !seen_models.lock().unwrap().is_empty()
            && host
                .runtime()
                .child_status(&child_id)
                .is_some_and(|s| s.state == loom_subagent::ChildState::Idle)
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(*seen_models.lock().unwrap(), vec!["model-next".to_string()]);
}

#[tokio::test]
async fn child_subagent_gets_isolated_background_bash_and_task_tools_and_reconciles_orphans() {
    let (_dir, ws) = workspace();
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_calls(vec![(
            "c-bg",
            "bash",
            json!({
                "command": "echo child-bg-ok",
                "run_in_background": true,
                "yield_ms": 5000
            }),
        )]),
        assistant_text("spawned task"),
        assistant_text("orphan checked"),
    ]));
    let session = CodingSession::builder(&ws)
        .config(test_config())
        .provider(provider)
        .build()
        .unwrap();
    let host = session.subagent_host();
    let def = host.resolve_definition("general-purpose").unwrap();
    let handle = host
        .spawn_child_with_worktree(
            ChildSessionSpec::new(session.session_id().to_string(), ChildSessionMode::Fresh)
                .with_definition(def.clone()),
            false,
        )
        .await
        .unwrap();
    let child_id = handle.child_session_id;

    // Derived child must have child-scoped bash + task_* tools (not parent-bound).
    let child_ctx = host.context_for(&child_id).unwrap();
    for tool_name in [
        "bash",
        "task_output",
        "task_input",
        "task_stop",
        "task_list",
    ] {
        assert!(
            child_ctx
                .toolkit
                .active_tools()
                .iter()
                .any(|t| t.name() == tool_name),
            "expected child to have `{tool_name}`"
        );
    }

    // Run child turn so it launches a background bash task under child_id.
    host.run_child_with_worktree(
        &ChildRunSpec::new(&child_id, def.clone(), 1, "run bg task", 4, None),
        false,
        CancellationToken::new(),
        None,
    )
    .await
    .unwrap();

    // Parent task list must NOT see the child's background task; child list MUST.
    let registry = session.task_registry();
    assert!(
        registry.list(session.session_id()).is_empty(),
        "parent must not own child background tasks"
    );
    let child_tasks = registry.list(&child_id);
    assert_eq!(child_tasks.len(), 1, "child must own its background task");
    let task_id = child_tasks[0].id.clone();

    // Wait for the quick shell task to finish and verify TaskNotification was
    // persisted to child_id (not parent).
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        if let Ok(loaded) = session.store().load(&child_id)
            && loaded
                .entries
                .iter()
                .any(|e| matches!(&e.kind, EntryKind::TaskNotification { task_id: tid, .. } if tid == task_id.as_str()))
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let child_session = session.store().load(&child_id).unwrap();
    assert!(child_session.entries.iter().any(|e| matches!(
        &e.kind,
        EntryKind::TaskNotification { task_id: tid, .. } if tid == task_id.as_str()
    )));

    // Seed an orphan Running task record in child_id metadata and confirm
    // resuming reconciles it to Interrupted("resumed").
    let orphan_id = "task-orphan-child";
    let orphan_record = loom_tasks::TaskRecord {
        id: loom_tasks::TaskId::new(orphan_id),
        session_id: child_id.clone(),
        branch_id: None,
        execution: None,
        origin_call_id: None,
        kind: loom_tasks::TaskKind::new("shell"),
        label: "sleep 60".to_string(),
        metadata: Default::default(),
        state: TaskState::Running,
        created_at_ms: 1,
        updated_at_ms: 1,
        finished_at_ms: None,
        clocks: loom_tasks::TaskClocks::default(),
        output: loom_tasks::TaskOutputState::default(),
        authority: LaunchAuthorityDescriptor::new(child_id.clone(), "bash", "abc", 1),
        interactive: false,
        notified: false,
    };
    loom_tasks::persist_task_record(session.store().as_ref(), &child_id, &orphan_record).unwrap();
    host.resume_child_with_worktree(
        &ChildRunSpec::new(&child_id, def, 1, "check orphan", 4, None),
        CancellationToken::new(),
        None,
    )
    .await
    .unwrap();
    let reconciled = session.store().load(&child_id).unwrap();
    let meta_map =
        loom_session::session_metadata(&reconciled, loom_tasks::TASK_RECORD_METADATA_NAMESPACE);
    let meta_val = meta_map.get(orphan_id).expect("orphan metadata persisted");
    let record: loom_tasks::TaskRecord = serde_json::from_value(meta_val.clone()).unwrap();
    assert!(
        matches!(record.state, TaskState::Interrupted { ref reason } if reason == "resumed"),
        "expected orphan Running task to reconcile to Interrupted(\"resumed\"), got {:?}",
        record.state
    );
}

#[tokio::test]
async fn idle_child_keeps_tasks_alive_until_stopped_or_killed() {
    let (_dir, ws) = workspace();
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_text("idle now"),
        assistant_text("woke from task"),
    ]));
    let session = CodingSession::builder(&ws)
        .config(test_config())
        .provider(provider)
        .build()
        .unwrap();
    let host = session.subagent_host();
    let def = host.resolve_definition("general-purpose").unwrap();
    let handle = host
        .delegate_background(
            ChildSessionSpec::new(session.session_id().to_string(), ChildSessionMode::Fresh)
                .with_definition(def),
            "go idle",
            false,
            None,
        )
        .await
        .unwrap();
    let child_id = handle.child_session_id;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        if host
            .runtime()
            .child_status(&child_id)
            .is_some_and(|s| s.state == loom_subagent::ChildState::Idle)
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        host.runtime().child_status(&child_id).unwrap().state,
        loom_subagent::ChildState::Idle
    );

    // Spawn a long-lived background task owned by the Idle child.
    let registry = session.task_registry();
    let spec = TaskSpec::new(
        child_id.clone(),
        "shell",
        "sleep 30",
        loom_coding_agent::tasks::shell_task_payload("sleep 30", Some(ws.clone()), false),
        LaunchAuthorityDescriptor::new(child_id.clone(), "bash", "d1", 1),
    );
    let snap = registry.spawn(spec).await.unwrap();
    assert!(!snap.record.state.is_terminal());

    // Confirm task stays active while child is Idle.
    assert_eq!(registry.active_count(&child_id), 1);

    // Kill child via stop_subtree -> cancels child's background task immediately.
    host.stop_subtree_with_mode(
        session.session_id(),
        &child_id,
        loom_subagent::StopMode::Kill,
    )
    .await
    .unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline {
        if registry.active_count(&child_id) == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        registry.active_count(&child_id),
        0,
        "stopping/killing child must cancel its background tasks"
    );
}

struct TaskEndedBarrierHook {
    parent_session_id: String,
    entered: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    release: Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
}

#[async_trait::async_trait]
impl loom_core::Hook for TaskEndedBarrierHook {
    async fn on_event(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        event: &loom_core::HookEvent,
    ) -> Result<(), loom_core::LoomError> {
        if let loom_core::HookEvent::TaskEnded {
            session_id: Some(sid),
            ..
        } = event
            && sid != &self.parent_session_id
        {
            if let Some(tx) = self.entered.lock().unwrap().take() {
                let _ = tx.send(());
            }
            let rx = self.release.lock().unwrap().take();
            if let Some(rx) = rx {
                let _ = rx.await;
            }
        }
        Ok(())
    }
}

struct BarrierChildProvider {
    turn: std::sync::atomic::AtomicUsize,
    entered_rx: Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
    saw_task_notification_on_resume: Arc<std::sync::atomic::AtomicBool>,
}

impl ModelProvider for BarrierChildProvider {
    fn name(&self) -> &str {
        "openai"
    }

    fn stream(&self, request: ModelRequest) -> ModelStream {
        let turn = self.turn.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        match turn {
            0 => Box::pin(futures::stream::iter(assistant_calls(vec![(
                "c-bg-wake",
                "bash",
                json!({
                    "command": "echo wake-payload",
                    "run_in_background": true,
                    "yield_ms": 0
                }),
            )]))),
            1 => {
                let rx = self.entered_rx.lock().unwrap().take();
                Box::pin(futures::stream::once(async move {
                    if let Some(rx) = rx {
                        let _ = tokio::time::timeout(Duration::from_secs(5), rx)
                            .await
                            .expect("child task must enter TaskEnded before turn completes");
                    }
                    assistant_text("waiting for task")
                        .into_iter()
                        .next()
                        .unwrap()
                }))
            }
            _ => {
                let saw = request.messages.iter().any(|msg| {
                    msg.content.iter().any(|block| {
                        matches!(
                            block,
                            loom_core::ContentBlock::Text { text }
                                if text.contains("wake-payload")
                                    || text.contains("task notification")
                        )
                    })
                });
                if saw {
                    self.saw_task_notification_on_resume
                        .store(true, std::sync::atomic::Ordering::SeqCst);
                }
                Box::pin(futures::stream::iter(assistant_text(
                    "resumed after task wake",
                )))
            }
        }
    }
}

#[tokio::test]
async fn child_task_waker_survives_completion_during_in_flight_task_notification() {
    let (_dir, ws) = workspace();
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    let saw_notification = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let provider = Arc::new(BarrierChildProvider {
        turn: std::sync::atomic::AtomicUsize::new(0),
        entered_rx: Mutex::new(Some(entered_rx)),
        saw_task_notification_on_resume: Arc::clone(&saw_notification),
    });
    let session = CodingSession::builder(&ws)
        .config(test_config())
        .provider(provider)
        .build()
        .unwrap();
    let registry = session.task_registry();
    registry.add_hook(Arc::new(TaskEndedBarrierHook {
        parent_session_id: session.session_id().to_string(),
        entered: Mutex::new(Some(entered_tx)),
        release: Mutex::new(Some(release_rx)),
    }));

    let host = session.subagent_host();
    let def = host.resolve_definition("general-purpose").unwrap();
    let handle = host
        .delegate_background(
            ChildSessionSpec::new(session.session_id().to_string(), ChildSessionMode::Fresh)
                .with_definition(def),
            "spawn background task and stop turn",
            false,
            None,
        )
        .await
        .unwrap();
    let child_id = handle.child_session_id;

    // Wait until turn 1 has completed (so Completed callback already called
    // remove_child_task_waker_if_no_active_tasks while TaskEnded is paused).
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        if host
            .runtime()
            .child_status(&child_id)
            .is_some_and(|s| s.state == loom_subagent::ChildState::Idle)
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        host.runtime().child_status(&child_id).unwrap().state,
        loom_subagent::ChildState::Idle
    );
    assert_eq!(registry.active_count(&child_id), 0);
    assert_eq!(registry.pending_notification_count(&child_id), 1);
    assert!(registry.has_pending_activity(&child_id));

    release_tx.send(()).unwrap();

    // Child must wake up, receive the task notification, and finish turn 2.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let mut woke = false;
    while tokio::time::Instant::now() < deadline {
        if let Ok(loaded) = session.store().load(&child_id)
            && loaded.entries.iter().any(|entry| {
                matches!(
                    &entry.kind,
                    EntryKind::Message { message }
                        if message.content.iter().any(|block| matches!(
                            block,
                            loom_core::ContentBlock::Text { text }
                                if text == "resumed after task wake"
                        ))
                )
            })
            && host
                .runtime()
                .child_status(&child_id)
                .is_some_and(|s| s.state == loom_subagent::ChildState::Idle)
        {
            woke = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        woke,
        "child task waker was dropped during in-flight notification and wake was lost"
    );
    assert!(saw_notification.load(std::sync::atomic::Ordering::SeqCst));
    assert!(!registry.has_pending_activity(&child_id));
    assert_eq!(host.background_active_count(), 0);
}

struct DualTaskSyncHook {
    parent_session_id: String,
    seen: std::sync::atomic::AtomicUsize,
    barrier: Arc<tokio::sync::Barrier>,
}

#[async_trait::async_trait]
impl loom_core::Hook for DualTaskSyncHook {
    async fn on_event(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        event: &loom_core::HookEvent,
    ) -> Result<(), loom_core::LoomError> {
        if let loom_core::HookEvent::TaskEnded {
            session_id: Some(sid),
            ..
        } = event
            && sid != &self.parent_session_id
            && self.seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst) < 2
        {
            let _ = tokio::time::timeout(Duration::from_secs(5), self.barrier.wait()).await;
        }
        Ok(())
    }
}

struct DualWakeChildProvider {
    phase: Arc<std::sync::atomic::AtomicUsize>,
    t12_sentinel: std::path::PathBuf,
    t3_sentinel: std::path::PathBuf,
    saw_t3_notification: Arc<std::sync::atomic::AtomicBool>,
}

impl ModelProvider for DualWakeChildProvider {
    fn name(&self) -> &str {
        "openai"
    }

    fn stream(&self, request: ModelRequest) -> ModelStream {
        let phase = self.phase.load(std::sync::atomic::Ordering::SeqCst);
        let events = match phase {
            0 => {
                self.phase.store(1, std::sync::atomic::Ordering::SeqCst);
                let wait_cmd = |label: &str| {
                    format!(
                        "while [ ! -f '{}' ]; do sleep 0.01; done; echo {label}",
                        self.t12_sentinel.display()
                    )
                };
                assistant_calls(vec![
                    (
                        "c-t1",
                        "bash",
                        json!({
                            "command": wait_cmd("t1-done"),
                            "run_in_background": true,
                            "yield_ms": 0
                        }),
                    ),
                    (
                        "c-t2",
                        "bash",
                        json!({
                            "command": wait_cmd("t2-done"),
                            "run_in_background": true,
                            "yield_ms": 0
                        }),
                    ),
                ])
            }
            1 => {
                self.phase.store(2, std::sync::atomic::Ordering::SeqCst);
                assistant_text("waiting for t1 and t2")
            }
            2 => {
                self.phase.store(3, std::sync::atomic::Ordering::SeqCst);
                let cmd = format!(
                    "while [ ! -f '{}' ]; do sleep 0.01; done; echo t3-wake-payload",
                    self.t3_sentinel.display()
                );
                assistant_calls(vec![(
                    "c-t3",
                    "bash",
                    json!({
                        "command": cmd,
                        "run_in_background": true,
                        "yield_ms": 0
                    }),
                )])
            }
            3 => {
                self.phase.store(4, std::sync::atomic::Ordering::SeqCst);
                assistant_text("waiting for t3")
            }
            _ => {
                let saw_t3 = request.messages.iter().any(|msg| {
                    msg.content.iter().any(|block| {
                        matches!(
                            block,
                            loom_core::ContentBlock::Text { text }
                                if text.contains("t3-wake-payload")
                        )
                    })
                });
                if saw_t3 {
                    self.saw_t3_notification
                        .store(true, std::sync::atomic::Ordering::SeqCst);
                    assistant_text("finished after t3 wake")
                } else {
                    assistant_text("acknowledged follow-up")
                }
            }
        };
        Box::pin(futures::stream::iter(events))
    }
}

#[tokio::test]
async fn dual_concurrent_task_completions_preserve_waker_for_next_background_task() {
    let (_dir, ws) = workspace();
    let t12_sentinel = ws.join("t12.go");
    let t3_sentinel = ws.join("t3.go");
    let phase = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let saw_t3_notification = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let provider = Arc::new(DualWakeChildProvider {
        phase: Arc::clone(&phase),
        t12_sentinel: t12_sentinel.clone(),
        t3_sentinel: t3_sentinel.clone(),
        saw_t3_notification: Arc::clone(&saw_t3_notification),
    });
    let session = CodingSession::builder(&ws)
        .config(test_config())
        .provider(provider)
        .build()
        .unwrap();
    let registry = session.task_registry();
    registry.add_hook(Arc::new(DualTaskSyncHook {
        parent_session_id: session.session_id().to_string(),
        seen: std::sync::atomic::AtomicUsize::new(0),
        barrier: Arc::new(tokio::sync::Barrier::new(2)),
    }));

    let host = session.subagent_host();
    let def = host.resolve_definition("general-purpose").unwrap();
    let handle = host
        .delegate_background(
            ChildSessionSpec::new(session.session_id().to_string(), ChildSessionMode::Fresh)
                .with_definition(def),
            "spawn t1 and t2",
            false,
            None,
        )
        .await
        .unwrap();
    let child_id = handle.child_session_id;

    // Wait for child to go Idle with T1 and T2 running.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        if phase.load(std::sync::atomic::Ordering::SeqCst) == 2
            && host
                .runtime()
                .child_status(&child_id)
                .is_some_and(|s| s.state == loom_subagent::ChildState::Idle)
            && registry.active_count(&child_id) == 2
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(registry.active_count(&child_id), 2);
    assert_eq!(
        host.runtime().child_status(&child_id).unwrap().state,
        loom_subagent::ChildState::Idle
    );

    // Release T1 and T2 together; DualTaskSyncHook aligns their completions.
    std::fs::write(&t12_sentinel, b"go").unwrap();

    // Wait for Turn 2 to spawn T3 and settle back to Idle.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        if phase.load(std::sync::atomic::Ordering::SeqCst) >= 4
            && host
                .runtime()
                .child_status(&child_id)
                .is_some_and(|s| s.state == loom_subagent::ChildState::Idle)
            && registry.active_count(&child_id) == 1
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(phase.load(std::sync::atomic::Ordering::SeqCst) >= 4);
    assert_eq!(registry.active_count(&child_id), 1);

    // Release T3: its completion must still wake Turn 3 and deliver its output.
    std::fs::write(&t3_sentinel, b"go").unwrap();

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let mut woke_t3 = false;
    while tokio::time::Instant::now() < deadline {
        if let Ok(loaded) = session.store().load(&child_id)
            && loaded.entries.iter().any(|entry| {
                matches!(
                    &entry.kind,
                    EntryKind::Message { message }
                        if message.content.iter().any(|block| matches!(
                            block,
                            loom_core::ContentBlock::Text { text }
                                if text == "finished after t3 wake"
                        ))
                )
            })
            && host
                .runtime()
                .child_status(&child_id)
                .is_some_and(|s| s.state == loom_subagent::ChildState::Idle)
        {
            woke_t3 = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        woke_t3,
        "T3 completion must wake Turn 3 after concurrent T1/T2 waker completions"
    );
    assert!(saw_t3_notification.load(std::sync::atomic::Ordering::SeqCst));
    assert!(!registry.has_pending_activity(&child_id));
    assert_eq!(host.background_active_count(), 0);
}
