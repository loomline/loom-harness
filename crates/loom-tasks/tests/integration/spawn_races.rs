//! Regression tests for `TaskRegistry::spawn` concurrency and cancellation races.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures::future::BoxFuture;
use loom_core::{
    CancellationToken, ErrorKind, Hook, HookEvent, HookRegistry, LoomError, ReadonlyContext,
};
use loom_tasks::{
    LaunchAuthorityDescriptor, RunningTask, TaskBackend, TaskCancelReason, TaskClocks, TaskId,
    TaskLimits, TaskOutcome, TaskOutputSink, TaskRegistry, TaskSpec, TaskState,
};
use serde_json::json;
use tokio::sync::{Notify, oneshot};

struct StoppableTask {
    stopped: Arc<AtomicBool>,
    stopped_notify: Arc<Notify>,
    done: Arc<Notify>,
}

impl StoppableTask {
    fn new() -> (Self, Arc<AtomicBool>, Arc<Notify>) {
        let stopped = Arc::new(AtomicBool::new(false));
        let stopped_notify = Arc::new(Notify::new());
        let done = Arc::new(Notify::new());
        (
            Self {
                stopped: Arc::clone(&stopped),
                stopped_notify: Arc::clone(&stopped_notify),
                done,
            },
            stopped,
            stopped_notify,
        )
    }
}

impl RunningTask for StoppableTask {
    fn wait(&self) -> BoxFuture<'static, Result<TaskOutcome, LoomError>> {
        let done = Arc::clone(&self.done);
        Box::pin(async move {
            done.notified().await;
            Ok(TaskOutcome::Cancelled(TaskCancelReason::Requested))
        })
    }

    fn stop(&self) -> BoxFuture<'static, Result<(), LoomError>> {
        let stopped = Arc::clone(&self.stopped);
        let stopped_notify = Arc::clone(&self.stopped_notify);
        let done = Arc::clone(&self.done);
        Box::pin(async move {
            stopped.store(true, Ordering::SeqCst);
            stopped_notify.notify_one();
            done.notify_waiters();
            Ok(())
        })
    }

    fn write_input(&self, _data: &[u8]) -> Result<(), LoomError> {
        Ok(())
    }

    fn is_interactive(&self) -> bool {
        false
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

fn spec_for(session_id: &str, id: &str) -> TaskSpec {
    TaskSpec::new(
        session_id,
        "job",
        id,
        json!({}),
        LaunchAuthorityDescriptor::new(session_id, "runner", "d", 1),
    )
    .with_id(TaskId::new(id))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_spawn_respects_max_live_per_session() {
    let backend = Arc::new(ClosureBackend::new(|_spec, _cancel, _output| {
        Box::pin(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            let (task, _, _) = StoppableTask::new();
            Ok(Box::new(task) as Box<dyn RunningTask>)
        })
    }));
    let registry = TaskRegistry::new(backend)
        .with_limits(TaskLimits {
            max_live_per_session: 1,
            ..TaskLimits::default()
        })
        .with_clocks(TaskClocks {
            spawn_yield_ms: 0,
            ..TaskClocks::default()
        });

    let (r1, r2, r3, r4) = tokio::join!(
        registry.spawn(spec_for("s1", "t-1")),
        registry.spawn(spec_for("s1", "t-2")),
        registry.spawn(spec_for("s1", "t-3")),
        registry.spawn(spec_for("s1", "t-4")),
    );
    let results = [r1, r2, r3, r4];
    let ok_count = results.iter().filter(|r| r.is_ok()).count();
    let err_count = results
        .iter()
        .filter(|r| matches!(r, Err(err) if err.kind == ErrorKind::InvalidRequest))
        .count();
    assert_eq!(ok_count, 1);
    assert_eq!(err_count, 3);
    assert_eq!(registry.active_count("s1"), 1);
    registry.shutdown().await;
}

struct SpawnedFlagHook {
    spawned_count: Arc<AtomicUsize>,
}

#[async_trait]
impl Hook for SpawnedFlagHook {
    async fn on_event(&self, _ctx: &ReadonlyContext, event: &HookEvent) -> Result<(), LoomError> {
        if matches!(event, HookEvent::TaskSpawned { .. }) {
            self.spawned_count.fetch_add(1, Ordering::SeqCst);
        }
        Ok(())
    }
}

#[tokio::test]
async fn stop_during_backend_spawn_preserves_cancelled_and_stops_handle() {
    let (entered_tx, entered_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    let entered_tx = Arc::new(Mutex::new(Some(entered_tx)));
    let release_rx = Arc::new(Mutex::new(Some(release_rx)));
    let (task, stopped, _stopped_notify) = StoppableTask::new();
    let task_slot = Arc::new(Mutex::new(Some(task)));

    let backend = Arc::new(ClosureBackend::new(move |_spec, _cancel, _output| {
        let entered_tx = Arc::clone(&entered_tx);
        let release_rx = Arc::clone(&release_rx);
        let task_slot = Arc::clone(&task_slot);
        Box::pin(async move {
            if let Some(tx) = entered_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            let rx = release_rx.lock().unwrap().take();
            if let Some(rx) = rx {
                let _ = rx.await;
            }
            let task = task_slot.lock().unwrap().take().unwrap();
            Ok(Box::new(task) as Box<dyn RunningTask>)
        })
    }));
    let spawned_count = Arc::new(AtomicUsize::new(0));
    let mut hooks = HookRegistry::new();
    hooks.add(Arc::new(SpawnedFlagHook {
        spawned_count: Arc::clone(&spawned_count),
    }));
    let registry = TaskRegistry::new(backend)
        .with_hooks(hooks)
        .with_clocks(TaskClocks {
            spawn_yield_ms: 0,
            ..TaskClocks::default()
        });

    let spawn_registry = registry.clone();
    let spawn_task =
        tokio::spawn(async move { spawn_registry.spawn(spec_for("s1", "t-race")).await });

    entered_rx.await.expect("backend.spawn must be entered");
    let stop_snap = registry.stop("s1", "t-race").await.unwrap();
    assert_eq!(
        stop_snap.record.state,
        TaskState::Cancelled {
            reason: TaskCancelReason::Requested
        }
    );
    release_tx.send(()).unwrap();

    let err = spawn_task.await.unwrap().unwrap_err();
    assert_eq!(err.kind, ErrorKind::Cancelled);
    assert!(stopped.load(Ordering::SeqCst));
    assert_eq!(spawned_count.load(Ordering::SeqCst), 0);
    assert_eq!(
        registry.get("s1", "t-race").unwrap().state,
        TaskState::Cancelled {
            reason: TaskCancelReason::Requested
        }
    );
    assert_eq!(registry.active_count("s1"), 0);
}

#[tokio::test]
async fn dropping_spawn_future_mid_backend_spawn_cancels_and_finalizes() {
    let (entered_tx, entered_rx) = oneshot::channel();
    let entered_tx = Arc::new(Mutex::new(Some(entered_tx)));
    let captured_cancel: Arc<Mutex<Option<CancellationToken>>> = Arc::new(Mutex::new(None));
    let captured_for_backend = Arc::clone(&captured_cancel);

    let backend = Arc::new(ClosureBackend::new(move |_spec, cancel, _output| {
        *captured_for_backend.lock().unwrap() = Some(cancel);
        let entered_tx = Arc::clone(&entered_tx);
        Box::pin(async move {
            if let Some(tx) = entered_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            futures::future::pending::<Result<Box<dyn RunningTask>, LoomError>>().await
        })
    }));
    let registry = TaskRegistry::new(backend).with_clocks(TaskClocks {
        spawn_yield_ms: 0,
        ..TaskClocks::default()
    });

    let spawn_registry = registry.clone();
    let handle =
        tokio::spawn(async move { spawn_registry.spawn(spec_for("s1", "t-drop-backend")).await });

    entered_rx.await.expect("backend.spawn must be entered");
    handle.abort();
    assert!(handle.await.is_err());

    assert!(
        captured_cancel
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .is_cancelled()
    );
    assert_eq!(registry.active_count("s1"), 0);
    assert!(matches!(
        registry.get("s1", "t-drop-backend").unwrap().state,
        TaskState::Cancelled { .. }
    ));
}

struct BlockingSpawnedHook {
    entered_tx: Mutex<Option<oneshot::Sender<()>>>,
}

#[async_trait]
impl Hook for BlockingSpawnedHook {
    async fn on_event(&self, _ctx: &ReadonlyContext, event: &HookEvent) -> Result<(), LoomError> {
        if matches!(event, HookEvent::TaskSpawned { .. }) {
            if let Some(tx) = self.entered_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            futures::future::pending::<()>().await;
        }
        Ok(())
    }
}

#[tokio::test]
async fn dropping_spawn_future_mid_task_spawned_hook_stops_handle_and_finalizes() {
    let (task, stopped, stopped_notify) = StoppableTask::new();
    let task_slot = Arc::new(Mutex::new(Some(task)));
    let backend = Arc::new(ClosureBackend::new(move |_spec, _cancel, _output| {
        let task = task_slot.lock().unwrap().take().unwrap();
        Box::pin(async move { Ok(Box::new(task) as Box<dyn RunningTask>) })
    }));
    let (entered_tx, entered_rx) = oneshot::channel();
    let mut hooks = HookRegistry::new();
    hooks.add(Arc::new(BlockingSpawnedHook {
        entered_tx: Mutex::new(Some(entered_tx)),
    }));
    let registry = TaskRegistry::new(backend)
        .with_hooks(hooks)
        .with_clocks(TaskClocks {
            spawn_yield_ms: 0,
            ..TaskClocks::default()
        });

    let spawn_registry = registry.clone();
    let handle =
        tokio::spawn(async move { spawn_registry.spawn(spec_for("s1", "t-drop-hook")).await });

    entered_rx.await.expect("TaskSpawned hook must be entered");
    handle.abort();
    assert!(handle.await.is_err());

    tokio::time::timeout(Duration::from_secs(2), stopped_notify.notified())
        .await
        .expect("running.stop() must be invoked when spawn future drops mid-hook");
    assert!(stopped.load(Ordering::SeqCst));
    assert_eq!(registry.active_count("s1"), 0);
    assert!(matches!(
        registry.get("s1", "t-drop-hook").unwrap().state,
        TaskState::Cancelled { .. }
    ));
}
