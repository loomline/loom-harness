//! Regression tests for in-flight notification tracking and activity queries.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures::future::BoxFuture;
use loom_core::{
    CancellationToken, ErrorKind, Hook, HookEvent, HookRegistry, LoomError, ReadonlyContext,
};
use loom_session::{EntryId, EntryKind, Session, SessionEntry, SessionStore, SessionSummary};
use loom_tasks::{
    LaunchAuthorityDescriptor, RunningTask, TaskBackend, TaskClocks, TaskExit, TaskId,
    TaskNotifications, TaskOutcome, TaskOutputSink, TaskRegistry, TaskSpec,
};
use loom_testing::MemorySessionStore;
use serde_json::json;
use tokio::sync::{Notify, oneshot};

struct ControllableTask {
    outcome: Arc<Mutex<Option<TaskOutcome>>>,
    done: Arc<Notify>,
}

impl ControllableTask {
    fn new() -> Self {
        Self {
            outcome: Arc::new(Mutex::new(None)),
            done: Arc::new(Notify::new()),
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

impl RunningTask for ControllableTask {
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
        let outcome = Arc::clone(&self.outcome);
        let done = Arc::clone(&self.done);
        Box::pin(async move {
            let mut slot = outcome.lock().unwrap();
            if slot.is_none() {
                *slot = Some(TaskOutcome::Exited(TaskExit::code(0)));
                done.notify_waiters();
            }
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

struct SingleTaskBackend {
    task: Mutex<Option<Arc<ControllableTask>>>,
}

impl TaskBackend for SingleTaskBackend {
    fn spawn(
        &self,
        _spec: TaskSpec,
        _cancel: CancellationToken,
        _output: TaskOutputSink,
    ) -> BoxFuture<'static, Result<Box<dyn RunningTask>, LoomError>> {
        let task = self.task.lock().unwrap().take().expect("task slot");
        Box::pin(async move { Ok(Box::new(ArcTask(task)) as Box<dyn RunningTask>) })
    }
}

struct ArcTask(Arc<ControllableTask>);

impl RunningTask for ArcTask {
    fn wait(&self) -> BoxFuture<'static, Result<TaskOutcome, LoomError>> {
        self.0.wait()
    }

    fn stop(&self) -> BoxFuture<'static, Result<(), LoomError>> {
        self.0.stop()
    }

    fn write_input(&self, data: &[u8]) -> Result<(), LoomError> {
        self.0.write_input(data)
    }

    fn is_interactive(&self) -> bool {
        self.0.is_interactive()
    }
}

struct TaskEndedBarrierHook {
    target_session: String,
    entered: Mutex<Option<oneshot::Sender<()>>>,
    release: Mutex<Option<oneshot::Receiver<()>>>,
}

#[async_trait]
impl Hook for TaskEndedBarrierHook {
    async fn on_event(&self, _ctx: &ReadonlyContext, event: &HookEvent) -> Result<(), LoomError> {
        if let HookEvent::TaskEnded {
            session_id: Some(sid),
            ..
        } = event
            && sid == &self.target_session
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

struct FailingNotificationStore {
    inner: MemorySessionStore,
    fail_notifications: AtomicBool,
}

impl SessionStore for FailingNotificationStore {
    fn create(&self) -> Result<Session, LoomError> {
        self.inner.create()
    }

    fn load(&self, id: &str) -> Result<Session, LoomError> {
        self.inner.load(id)
    }

    fn list(&self) -> Result<Vec<SessionSummary>, LoomError> {
        self.inner.list()
    }

    fn append(&self, id: &str, kind: EntryKind) -> Result<SessionEntry, LoomError> {
        if self.fail_notifications.load(Ordering::SeqCst)
            && matches!(kind, EntryKind::TaskNotification { .. })
        {
            return Err(LoomError::new(
                ErrorKind::Internal,
                "injected notification append failure",
            ));
        }
        self.inner.append(id, kind)
    }

    fn append_from(
        &self,
        id: &str,
        parent_id: &EntryId,
        kind: EntryKind,
    ) -> Result<SessionEntry, LoomError> {
        if self.fail_notifications.load(Ordering::SeqCst)
            && matches!(kind, EntryKind::TaskNotification { .. })
        {
            return Err(LoomError::new(
                ErrorKind::Internal,
                "injected notification append failure",
            ));
        }
        self.inner.append_from(id, parent_id, kind)
    }

    fn set_leaf(&self, id: &str, leaf: &EntryId) -> Result<(), LoomError> {
        self.inner.set_leaf(id, leaf)
    }

    fn fork(&self, id: &str, entry_id: &EntryId) -> Result<Session, LoomError> {
        self.inner.fork(id, entry_id)
    }

    fn delete(&self, id: &str) -> Result<(), LoomError> {
        self.inner.delete(id)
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

#[tokio::test]
async fn pending_activity_bridges_finalize_to_waker_without_idle_gap() {
    let store: Arc<dyn SessionStore> = Arc::new(MemorySessionStore::new());
    let session_id = store.create().unwrap().id;
    let notifications = TaskNotifications::new(Arc::clone(&store));

    let (entered_tx, entered_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    let mut hooks = HookRegistry::new();
    hooks.add(Arc::new(TaskEndedBarrierHook {
        target_session: session_id.clone(),
        entered: Mutex::new(Some(entered_tx)),
        release: Mutex::new(Some(release_rx)),
    }));

    let task = Arc::new(ControllableTask::new());
    let backend = Arc::new(SingleTaskBackend {
        task: Mutex::new(Some(Arc::clone(&task))),
    });
    let registry = TaskRegistry::new(backend)
        .with_hooks(hooks)
        .with_notifications(notifications.clone())
        .with_clocks(TaskClocks {
            spawn_yield_ms: 0,
            ..TaskClocks::default()
        });

    let waker_notified = Arc::new(Notify::new());
    let observed_in_waker = Arc::new(Mutex::new(None::<(usize, usize, bool)>));
    let waker_registry = registry.clone();
    let waker_session = session_id.clone();
    let waker_done = Arc::clone(&waker_notified);
    let waker_observed = Arc::clone(&observed_in_waker);
    let _guard = notifications.register_session_waker(
        &session_id,
        Arc::new(move || {
            let pending_notif = waker_registry.pending_notification_count(&waker_session);
            let pending_wake = waker_registry.pending_wake_count(&waker_session);
            let has_activity = waker_registry.has_pending_activity(&waker_session);
            *waker_observed.lock().unwrap() = Some((pending_notif, pending_wake, has_activity));
            waker_done.notify_one();
        }),
    );

    registry
        .spawn(spec_for(&session_id, "t-bridge"))
        .await
        .unwrap();
    assert_eq!(registry.active_count(&session_id), 1);
    assert!(registry.has_pending_activity(&session_id));

    task.finish(TaskOutcome::Exited(TaskExit::code(0)));
    tokio::time::timeout(Duration::from_secs(2), entered_rx)
        .await
        .expect("TaskEnded hook entered")
        .unwrap();

    // active_count is already 0, but pending_notification_count keeps the
    // session non-idle until the wake input is queued.
    assert_eq!(registry.active_count(&session_id), 0);
    assert_eq!(registry.pending_notification_count(&session_id), 1);
    assert_eq!(registry.pending_wake_count(&session_id), 0);
    assert!(registry.has_pending_activity(&session_id));

    release_tx.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(2), waker_notified.notified())
        .await
        .expect("session waker called");

    // Inside the waker callback, pending_notification_count must already be 0
    // so an idle waker can safely prune once inputs are drained.
    assert_eq!(*observed_in_waker.lock().unwrap(), Some((0, 1, true)));
    assert_eq!(registry.take_wake_inputs(&session_id).len(), 1);
    assert_eq!(registry.pending_notification_count(&session_id), 0);
    assert_eq!(registry.pending_wake_count(&session_id), 0);
    assert!(!registry.has_pending_activity(&session_id));
}

#[tokio::test]
async fn pending_notification_count_clears_when_store_append_fails() {
    let store = Arc::new(FailingNotificationStore {
        inner: MemorySessionStore::new(),
        fail_notifications: AtomicBool::new(true),
    });
    let session_id = store.create().unwrap().id;
    let notifications = TaskNotifications::new(store as Arc<dyn SessionStore>);

    let (entered_tx, entered_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    let mut hooks = HookRegistry::new();
    hooks.add(Arc::new(TaskEndedBarrierHook {
        target_session: session_id.clone(),
        entered: Mutex::new(Some(entered_tx)),
        release: Mutex::new(Some(release_rx)),
    }));

    let task = Arc::new(ControllableTask::new());
    let backend = Arc::new(SingleTaskBackend {
        task: Mutex::new(Some(Arc::clone(&task))),
    });
    let registry = TaskRegistry::new(backend)
        .with_hooks(hooks)
        .with_notifications(notifications)
        .with_clocks(TaskClocks {
            spawn_yield_ms: 0,
            ..TaskClocks::default()
        });

    registry
        .spawn(spec_for(&session_id, "t-fail-append"))
        .await
        .unwrap();
    task.finish(TaskOutcome::Exited(TaskExit::code(0)));
    tokio::time::timeout(Duration::from_secs(2), entered_rx)
        .await
        .expect("TaskEnded hook entered")
        .unwrap();
    assert_eq!(registry.pending_notification_count(&session_id), 1);

    release_tx.send(()).unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < deadline {
        if registry.pending_notification_count(&session_id) == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(registry.pending_notification_count(&session_id), 0);
    assert!(!registry.has_pending_activity(&session_id));
}

#[tokio::test]
async fn pending_notification_count_clears_when_finalize_future_is_cancelled() {
    let store: Arc<dyn SessionStore> = Arc::new(MemorySessionStore::new());
    let session_id = store.create().unwrap().id;
    let notifications = TaskNotifications::new(Arc::clone(&store));

    let (entered_tx, entered_rx) = oneshot::channel();
    let (_release_tx, release_rx) = oneshot::channel();
    let mut hooks = HookRegistry::new();
    hooks.add(Arc::new(TaskEndedBarrierHook {
        target_session: session_id.clone(),
        entered: Mutex::new(Some(entered_tx)),
        release: Mutex::new(Some(release_rx)),
    }));

    let task = Arc::new(ControllableTask::new());
    let backend = Arc::new(SingleTaskBackend {
        task: Mutex::new(Some(Arc::clone(&task))),
    });
    let registry = TaskRegistry::new(backend)
        .with_hooks(hooks)
        .with_notifications(notifications)
        .with_clocks(TaskClocks {
            spawn_yield_ms: 0,
            ..TaskClocks::default()
        });

    registry
        .spawn(spec_for(&session_id, "t-cancel-finalize"))
        .await
        .unwrap();

    let cancel_registry = registry.clone();
    let cancel_session = session_id.clone();
    let handle = tokio::spawn(async move { cancel_registry.cancel_branch(&cancel_session).await });

    tokio::time::timeout(Duration::from_secs(2), entered_rx)
        .await
        .expect("TaskEnded hook entered")
        .unwrap();
    assert_eq!(registry.active_count(&session_id), 0);
    assert_eq!(registry.pending_notification_count(&session_id), 1);
    assert!(registry.has_pending_activity(&session_id));

    handle.abort();
    assert!(handle.await.is_err());

    assert_eq!(registry.pending_notification_count(&session_id), 0);
    assert!(!registry.has_pending_activity(&session_id));
}

#[tokio::test]
async fn pending_notification_count_clears_without_matching_waker_or_owner() {
    let store: Arc<dyn SessionStore> = Arc::new(MemorySessionStore::new());
    let owner = store.create().unwrap().id;
    let session_id = store.create().unwrap().id;
    let notifications = TaskNotifications::new(Arc::clone(&store));
    notifications.set_owner(&owner);

    let task = Arc::new(ControllableTask::new());
    let backend = Arc::new(SingleTaskBackend {
        task: Mutex::new(Some(Arc::clone(&task))),
    });
    let registry = TaskRegistry::new(backend)
        .with_notifications(notifications)
        .with_clocks(TaskClocks {
            spawn_yield_ms: 0,
            ..TaskClocks::default()
        });

    let hits = Arc::new(AtomicUsize::new(0));
    let hits_clone = Arc::clone(&hits);
    let _owner_waker = registry.notifications().unwrap().register_session_waker(
        &owner,
        Arc::new(move || {
            hits_clone.fetch_add(1, Ordering::SeqCst);
        }),
    );

    registry
        .spawn(spec_for(&session_id, "t-no-waker"))
        .await
        .unwrap();
    task.finish(TaskOutcome::Exited(TaskExit::code(0)));

    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < deadline {
        if registry.get(&session_id, "t-no-waker").unwrap().notified {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(registry.get(&session_id, "t-no-waker").unwrap().notified);
    assert_eq!(registry.pending_notification_count(&session_id), 0);
    assert_eq!(registry.pending_wake_count(&session_id), 0);
    assert!(!registry.has_pending_activity(&session_id));
    assert_eq!(hits.load(Ordering::SeqCst), 0);
}
