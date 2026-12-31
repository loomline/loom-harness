//! Secondary-host proof for Phase 5B (`loom-tasks`) without
//! `loom-coding-agent`: enable with a custom non-shell backend, replace tools
//! and authorizer, verify wake/idle semantics, and disable completely.

use std::sync::{Arc, Mutex};

use futures::future::BoxFuture;
use loom_core::{CancellationToken, ErrorKind, LoomError, Tool, ToolContext};
use loom_embed::{EmbeddingBuilder, RuntimeConfig};
use loom_session::SessionStore;
use loom_tasks::{
    LaunchAuthorityDescriptor, RunningTask, TaskBackend, TaskCancelReason, TaskClocks,
    TaskControlAction, TaskControlAuthorizer, TaskExit, TaskId, TaskListTool, TaskNotifications,
    TaskOutcome, TaskOutputSink, TaskOutputTool, TaskRecord, TaskRegistry, TaskSpec,
};
use loom_testing::{MemoryBlobStore, MemorySessionStore, ScriptedProvider};
use serde_json::json;
use tokio::sync::Notify;

struct NonShellTask {
    outcome: Arc<Mutex<Option<TaskOutcome>>>,
    done: Arc<Notify>,
}

impl RunningTask for NonShellTask {
    fn wait(&self) -> BoxFuture<'static, Result<TaskOutcome, LoomError>> {
        let outcome = Arc::clone(&self.outcome);
        let done = Arc::clone(&self.done);
        Box::pin(async move {
            loop {
                let notified = done.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if let Some(value) = outcome.lock().unwrap().clone() {
                    return Ok(value);
                }
                notified.await;
            }
        })
    }

    fn stop(&self) -> BoxFuture<'static, Result<(), LoomError>> {
        let outcome = Arc::clone(&self.outcome);
        let done = Arc::clone(&self.done);
        Box::pin(async move {
            let mut slot = outcome.lock().unwrap();
            if slot.is_none() {
                *slot = Some(TaskOutcome::Cancelled(TaskCancelReason::Requested));
                done.notify_waiters();
            }
            Ok(())
        })
    }
}

struct FakeJobBackend;

impl TaskBackend for FakeJobBackend {
    fn spawn(
        &self,
        spec: TaskSpec,
        _cancel: CancellationToken,
        output: TaskOutputSink,
    ) -> BoxFuture<'static, Result<Box<dyn RunningTask>, LoomError>> {
        Box::pin(async move {
            let outcome = Arc::new(Mutex::new(None));
            let done = Arc::new(Notify::new());
            if spec.payload.get("complete_now").and_then(|v| v.as_bool()) == Some(true) {
                output.push_str("secondary-job-ok");
                *outcome.lock().unwrap() = Some(TaskOutcome::Exited(TaskExit::code(0)));
                done.notify_waiters();
            }
            Ok(Box::new(NonShellTask { outcome, done }) as Box<dyn RunningTask>)
        })
    }
}

struct StrictAuthorizer;

impl TaskControlAuthorizer for StrictAuthorizer {
    fn authorize(
        &self,
        _caller_session_id: &str,
        _record: &TaskRecord,
        action: &TaskControlAction,
    ) -> Result<(), LoomError> {
        if matches!(action, TaskControlAction::Stop) {
            return Err(LoomError::new(ErrorKind::Permission, "stop blocked"));
        }
        Ok(())
    }
}

fn runtime_config() -> RuntimeConfig {
    RuntimeConfig {
        model: Some("test-model".to_string()),
        provider: Some("test-provider".to_string()),
        ..RuntimeConfig::default()
    }
}

#[tokio::test]
async fn secondary_host_enables_replaces_and_disables_tasks() {
    let store: Arc<dyn SessionStore> = Arc::new(MemorySessionStore::new());
    let blobs: Arc<dyn loom_embed::BlobStore> = Arc::new(MemoryBlobStore::new());
    let provider = Arc::new(ScriptedProvider::new(vec![]));

    // 1. Disabled: zero registry, zero wake inputs, session idle.
    let mut disabled = EmbeddingBuilder::in_memory()
        .with_config(runtime_config())
        .with_session_store(Arc::clone(&store))
        .with_blob_store(Arc::clone(&blobs))
        .with_provider(provider.clone())
        .build_session()
        .unwrap();
    assert!(disabled.session().task_registry().is_none());
    assert!(disabled.session().is_session_idle());
    assert!(disabled.take_wake_inputs().is_empty());

    // 2. Enabled with custom non-shell backend and replaced authorizer/tools.
    let notifications = TaskNotifications::new(Arc::clone(&store)).with_blob_store(blobs.clone());
    let registry = Arc::new(
        TaskRegistry::new(Arc::new(FakeJobBackend))
            .with_notifications(notifications.clone())
            .with_authorizer(Arc::new(StrictAuthorizer))
            .with_clocks(TaskClocks {
                spawn_yield_ms: 100,
                default_wait_ms: 50,
                ..TaskClocks::default()
            }),
    );

    let mut enabled = EmbeddingBuilder::in_memory()
        .with_config(runtime_config())
        .with_session_store(Arc::clone(&store))
        .with_blob_store(blobs)
        .with_provider(provider)
        .with_task_registry(Arc::clone(&registry))
        .build_session()
        .unwrap();

    let session_id = enabled.session_id().to_string();
    notifications.set_store(enabled.session().store());
    notifications.set_owner(session_id.clone());

    let done_spec = TaskSpec::new(
        &session_id,
        "secondary",
        "completed-job",
        json!({ "complete_now": true }),
        LaunchAuthorityDescriptor::new(&session_id, "secondary_tool", "d1", 1),
    )
    .with_id(TaskId::new("sec-done"));
    let snap = registry.spawn(done_spec).await.unwrap();
    assert!(snap.record.state.is_terminal());

    let wakes = enabled.take_wake_inputs();
    assert_eq!(wakes.len(), 1);

    let output_tool = TaskOutputTool::new(Arc::clone(&registry), &session_id).with_name("job_out");
    let list_tool = TaskListTool::new(Arc::clone(&registry), &session_id).with_name("job_list");
    assert_eq!(output_tool.name(), "job_out");
    assert_eq!(list_tool.name(), "job_list");

    let out = output_tool
        .execute(
            json!({ "task_id": "sec-done" }),
            ToolContext::new("c1", "job_out", CancellationToken::new()),
        )
        .await;
    assert!(!out.is_error);
    let out_text: String = out
        .content
        .iter()
        .filter_map(|b| match b {
            loom_core::ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(out_text.contains("secondary-job-ok"));

    // Running task marks session non-idle and strict authorizer blocks stop.
    let live_spec = TaskSpec::new(
        &session_id,
        "secondary",
        "live-job",
        json!({ "complete_now": false }),
        LaunchAuthorityDescriptor::new(&session_id, "secondary_tool", "d2", 1),
    )
    .with_id(TaskId::new("sec-live"));
    registry.spawn(live_spec).await.unwrap();
    assert!(!enabled.session().is_session_idle());
    let denied = registry.stop(&session_id, "sec-live").await.unwrap_err();
    assert_eq!(denied.kind, ErrorKind::Permission);

    // Dropping/shutting down the session cancels its active tasks.
    enabled.session_mut().shutdown();
    assert_eq!(registry.active_count(&session_id), 0);
}

#[derive(Default)]
struct CustomExternalBackgroundHook {
    waker: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    branch_changes: Mutex<Vec<(String, Option<String>)>>,
    resume_calls: Mutex<Vec<String>>,
}

impl CustomExternalBackgroundHook {
    fn fire_wake(&self) {
        let waker = self.waker.lock().unwrap().clone();
        if let Some(waker) = waker {
            waker();
        }
    }
}

impl loom_runtime::session::BackgroundInputHook for CustomExternalBackgroundHook {
    fn set_wake_notifier(&self, notifier: Option<Arc<dyn Fn() + Send + Sync>>) {
        *self.waker.lock().unwrap() = notifier;
    }

    fn on_branch_changed(&self, session_id: &str, new_head: Option<&str>) {
        self.branch_changes
            .lock()
            .unwrap()
            .push((session_id.to_string(), new_head.map(ToOwned::to_owned)));
    }

    fn on_resume(
        &self,
        session_id: &str,
        session: &loom_session::Session,
    ) -> Result<Vec<loom_session::EntryKind>, LoomError> {
        self.resume_calls
            .lock()
            .unwrap()
            .push(session_id.to_string());
        let existing = loom_session::session_metadata(session, "custom_ext");
        if existing.contains_key("reconciled") {
            return Ok(Vec::new());
        }
        Ok(vec![loom_session::EntryKind::SessionMetadata {
            namespace: "custom_ext".to_string(),
            key: "reconciled".to_string(),
            value: json!({ "status": "interrupted" }),
        }])
    }
}

#[tokio::test]
async fn external_host_custom_background_hook_receives_waker_resume_and_branch_callbacks() {
    use loom_runtime::catalog::{ResolvedModel, build_catalog};
    use loom_runtime::session::RuntimeHooks;
    use loom_runtime::{RuntimeSession, SessionOptions, SessionPaths};
    use std::sync::atomic::{AtomicUsize, Ordering};

    let ws = tempfile::tempdir().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(MemorySessionStore::new());
    let blobs: Arc<dyn loom_embed::BlobStore> = Arc::new(MemoryBlobStore::new());
    let provider: Arc<dyn loom_core::ModelProvider> = Arc::new(ScriptedProvider::new(vec![vec![
        loom_core::ModelEvent::Message(loom_core::Message::assistant(vec![
            loom_core::ContentBlock::text("branch summary"),
        ])),
    ]]));
    let config = RuntimeConfig {
        model: Some("test-model".to_string()),
        provider: Some("test-provider".to_string()),
        ..RuntimeConfig::default()
    };
    let catalog = build_catalog(&config);
    let model_info = loom_providers::ModelInfo::new(
        "test-model",
        "test-provider",
        loom_providers::ModelCapabilities::default(),
    );
    let resolved = ResolvedModel {
        provider: "test-provider".to_string(),
        model: "test-model".to_string(),
        base_url: None,
        params: loom_core::ModelParams::default(),
        info: model_info,
    };
    let _ = catalog;

    let session_a = store.create().unwrap().id;
    let first_entry = store
        .append(
            &session_a,
            loom_session::EntryKind::Message {
                message: loom_core::Message::user("root"),
            },
        )
        .unwrap();
    let second_entry = store
        .append(
            &session_a,
            loom_session::EntryKind::Message {
                message: loom_core::Message::user("child"),
            },
        )
        .unwrap();
    let session_b = store.create().unwrap().id;

    // Pure cold read never invokes on_resume or writes entries.
    let before_entries = store.load(&session_a).unwrap().entries.len();
    let _ = RuntimeSession::read_only(store.as_ref(), &session_a).unwrap();
    assert_eq!(
        store.load(&session_a).unwrap().entries.len(),
        before_entries
    );

    let custom_hook = Arc::new(CustomExternalBackgroundHook::default());
    let hooks = RuntimeHooks::new().with_background_input_hook(custom_hook.clone());
    let options = SessionOptions::default()
        .with_session_store(Arc::clone(&store))
        .with_blob_store(blobs);
    let paths = SessionPaths::new(ws.path(), ".sec-host");

    let (mut session, _report) = RuntimeSession::resume_load(loom_runtime::ResumeLoadRequest {
        paths,
        config,
        resolved_model: resolved,
        session_id: session_a.clone(),
        provider: Some(provider),
        options,
        hooks,
        takeover: false,
    })
    .unwrap();

    // on_resume ran and its returned entry was committed atomically.
    assert_eq!(
        custom_hook.resume_calls.lock().unwrap().clone(),
        vec![session_a.clone()]
    );
    let loaded_a = store.load(&session_a).unwrap();
    assert_eq!(
        loom_session::session_metadata(&loaded_a, "custom_ext").get("reconciled"),
        Some(&json!({ "status": "interrupted" }))
    );

    // set_wake_notifier forwards to the external BackgroundInputHook.
    let wake_hits = Arc::new(AtomicUsize::new(0));
    let wake_counter = Arc::clone(&wake_hits);
    session.set_wake_notifier(Arc::new(move || {
        wake_counter.fetch_add(1, Ordering::SeqCst);
    }));
    custom_hook.fire_wake();
    assert_eq!(wake_hits.load(Ordering::SeqCst), 1);

    // switch_leaf, fork, and switch_session all invoke on_branch_changed.
    let _ = session.switch_leaf(&first_entry.id, false).await.unwrap();
    let _ = session.switch_leaf(&second_entry.id, false).await.unwrap();
    let _ = session.fork(&first_entry.id).await.unwrap();
    session.switch_session(&session_b).await.unwrap();

    let changes = custom_hook.branch_changes.lock().unwrap().clone();
    assert_eq!(changes.len(), 4, "{changes:?}");
    assert_eq!(changes[0], (session_a.clone(), Some(first_entry.id)));
    assert_eq!(changes[1], (session_a.clone(), Some(second_entry.id)));
    assert_eq!(changes[2].0, session_a);
    assert!(changes[2].1.is_some());
    assert_eq!(changes[3], (session_a, None));
}

#[tokio::test]
async fn runtime_session_wires_task_waker_resume_reconciliation_and_branch_cancel() {
    use loom_runtime::catalog::ResolvedModel;
    use loom_runtime::session::RuntimeHooks;
    use loom_runtime::{RuntimeSession, SessionOptions, SessionPaths};
    use std::sync::atomic::{AtomicUsize, Ordering};

    let ws = tempfile::tempdir().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(MemorySessionStore::new());
    let blobs: Arc<dyn loom_embed::BlobStore> = Arc::new(MemoryBlobStore::new());
    let provider: Arc<dyn loom_core::ModelProvider> = Arc::new(ScriptedProvider::new(vec![vec![
        loom_core::ModelEvent::Message(loom_core::Message::assistant(vec![
            loom_core::ContentBlock::text("branch summary"),
        ])),
    ]]));
    let config = runtime_config();
    let resolved = ResolvedModel {
        provider: "test-provider".to_string(),
        model: "test-model".to_string(),
        base_url: None,
        params: loom_core::ModelParams::default(),
        info: loom_providers::ModelInfo::new(
            "test-model",
            "test-provider",
            loom_providers::ModelCapabilities::default(),
        ),
    };

    let session_a = store.create().unwrap().id;
    let root_entry = store
        .append(
            &session_a,
            loom_session::EntryKind::Message {
                message: loom_core::Message::user("root"),
            },
        )
        .unwrap();
    let branch_entry = store
        .append(
            &session_a,
            loom_session::EntryKind::Message {
                message: loom_core::Message::user("tip"),
            },
        )
        .unwrap();
    let session_b = store.create().unwrap().id;

    // Seed an orphan running task record on session_a.
    let orphan = TaskRecord {
        id: TaskId::new("sec-orphan"),
        session_id: session_a.clone(),
        branch_id: None,
        execution: None,
        origin_call_id: None,
        kind: loom_tasks::TaskKind::new("secondary"),
        label: "orphan".to_string(),
        metadata: Default::default(),
        state: loom_tasks::TaskState::Running,
        created_at_ms: 1,
        updated_at_ms: 1,
        finished_at_ms: None,
        clocks: TaskClocks::default(),
        output: Default::default(),
        authority: LaunchAuthorityDescriptor::new(&session_a, "secondary_tool", "d", 1),
        interactive: false,
        notified: false,
    };
    loom_tasks::persist_task_record(store.as_ref(), &session_a, &orphan).unwrap();

    let notifications = TaskNotifications::new(Arc::clone(&store)).with_blob_store(blobs.clone());
    let registry = Arc::new(
        TaskRegistry::new(Arc::new(FakeJobBackend))
            .with_notifications(notifications)
            .with_clocks(TaskClocks {
                spawn_yield_ms: 100,
                default_wait_ms: 50,
                ..TaskClocks::default()
            }),
    );

    // Pure cold read does not reconcile orphan task records.
    let _ = RuntimeSession::read_only(store.as_ref(), &session_a).unwrap();
    let after_read = store.load(&session_a).unwrap();
    let read_rec: TaskRecord =
        serde_json::from_value(
            loom_session::session_metadata(&after_read, loom_tasks::TASK_RECORD_METADATA_NAMESPACE)
                ["sec-orphan"]
                .clone(),
        )
        .unwrap();
    assert_eq!(read_rec.state, loom_tasks::TaskState::Running);

    let options = SessionOptions::default()
        .with_session_store(Arc::clone(&store))
        .with_blob_store(blobs)
        .with_task_registry(Arc::clone(&registry));
    let paths = SessionPaths::new(ws.path(), ".sec-host");

    let (mut session, _report) = RuntimeSession::resume_load(loom_runtime::ResumeLoadRequest {
        paths,
        config,
        resolved_model: resolved,
        session_id: session_a.clone(),
        provider: Some(provider),
        options,
        hooks: RuntimeHooks::new(),
        takeover: false,
    })
    .unwrap();

    let after_resume = store.load(&session_a).unwrap();
    let reconciled: TaskRecord =
        serde_json::from_value(
            loom_session::session_metadata(
                &after_resume,
                loom_tasks::TASK_RECORD_METADATA_NAMESPACE,
            )["sec-orphan"]
                .clone(),
        )
        .unwrap();
    assert_eq!(
        reconciled.state,
        loom_tasks::TaskState::Interrupted {
            reason: "resumed".to_string()
        }
    );

    // RuntimeSession::set_wake_notifier wires TaskNotifications waker directly.
    let wake_hits = Arc::new(AtomicUsize::new(0));
    let wake_counter = Arc::clone(&wake_hits);
    session.set_wake_notifier(Arc::new(move || {
        wake_counter.fetch_add(1, Ordering::SeqCst);
    }));
    registry
        .spawn(
            TaskSpec::new(
                &session_a,
                "secondary",
                "wake-job",
                json!({ "complete_now": true }),
                LaunchAuthorityDescriptor::new(&session_a, "secondary_tool", "d-wake", 1),
            )
            .with_id(TaskId::new("sec-wake")),
        )
        .await
        .unwrap();
    assert_eq!(wake_hits.load(Ordering::SeqCst), 1);

    // switch_leaf cancels running task with BranchChanged.
    registry
        .spawn(
            TaskSpec::new(
                &session_a,
                "secondary",
                "leaf-job",
                json!({ "complete_now": false }),
                LaunchAuthorityDescriptor::new(&session_a, "secondary_tool", "d-leaf", 1),
            )
            .with_id(TaskId::new("sec-leaf")),
        )
        .await
        .unwrap();
    let _ = session.switch_leaf(&root_entry.id, false).await.unwrap();
    assert_eq!(
        registry.get(&session_a, "sec-leaf").unwrap().state,
        loom_tasks::TaskState::Cancelled {
            reason: TaskCancelReason::BranchChanged
        }
    );

    // switch_session cancels departing session's task with BranchChanged.
    let _ = session.switch_leaf(&branch_entry.id, false).await.unwrap();
    registry
        .spawn(
            TaskSpec::new(
                &session_a,
                "secondary",
                "switch-job",
                json!({ "complete_now": false }),
                LaunchAuthorityDescriptor::new(&session_a, "secondary_tool", "d-sw", 1),
            )
            .with_id(TaskId::new("sec-switch")),
        )
        .await
        .unwrap();
    session.switch_session(&session_b).await.unwrap();
    assert_eq!(
        registry.get(&session_a, "sec-switch").unwrap().state,
        loom_tasks::TaskState::Cancelled {
            reason: TaskCancelReason::BranchChanged
        }
    );
}
