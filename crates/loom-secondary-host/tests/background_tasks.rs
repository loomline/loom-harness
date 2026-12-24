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
