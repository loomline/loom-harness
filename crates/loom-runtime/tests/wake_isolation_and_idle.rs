//! Acceptance tests for multi-session wake isolation and `is_session_idle`
//! reflecting host `BackgroundInputHook` state.

mod session_support;

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use loom_app_server::WakeInput;
use loom_core::AgentInput;
use loom_ext::abi::BackgroundWorkSummary;
use loom_runtime::session::BackgroundInputHook;
use loom_runtime::{RuntimeHooks, RuntimeSession};
use loom_tasks::{
    LaunchAuthorityDescriptor, RunningTask, TaskBackend, TaskExit, TaskId, TaskNotifications,
    TaskOutcome, TaskOutputSink, TaskRegistry, TaskSpec,
};
use loom_testing::ScriptedProvider;
use serde_json::json;
use session_support::{TestEnv, bypass_config};

struct SessionScopedBgHook {
    active: AtomicUsize,
    queued_by_session: Mutex<HashMap<String, Vec<WakeInput>>>,
}

impl SessionScopedBgHook {
    fn new() -> Self {
        Self {
            active: AtomicUsize::new(0),
            queued_by_session: Mutex::new(HashMap::new()),
        }
    }

    fn set_active(&self, count: usize) {
        self.active.store(count, Ordering::SeqCst);
    }

    fn push_wake(&self, session_id: &str, text: &str) {
        self.queued_by_session
            .lock()
            .unwrap()
            .entry(session_id.to_string())
            .or_default()
            .push(WakeInput::new(AgentInput::text(text)));
    }
}

impl BackgroundInputHook for SessionScopedBgHook {
    fn summary(&self) -> BackgroundWorkSummary {
        let queued = self
            .queued_by_session
            .lock()
            .unwrap()
            .values()
            .map(Vec::len)
            .sum();
        BackgroundWorkSummary {
            active: self.active.load(Ordering::SeqCst),
            queued,
        }
    }

    fn summary_for_session(&self, session_id: &str) -> BackgroundWorkSummary {
        let queued = self
            .queued_by_session
            .lock()
            .unwrap()
            .get(session_id)
            .map_or(0, Vec::len);
        BackgroundWorkSummary {
            active: self.active.load(Ordering::SeqCst),
            queued,
        }
    }

    fn take_wake_inputs(&self, session_id: &str) -> Vec<WakeInput> {
        self.queued_by_session
            .lock()
            .unwrap()
            .remove(session_id)
            .unwrap_or_default()
    }
}

struct InstantTask {
    done: bool,
}

impl RunningTask for InstantTask {
    fn wait(
        &self,
    ) -> futures::future::BoxFuture<'static, Result<TaskOutcome, loom_core::LoomError>> {
        let done = self.done;
        Box::pin(async move {
            if done {
                Ok(TaskOutcome::Exited(TaskExit::code(0)))
            } else {
                std::future::pending().await
            }
        })
    }

    fn stop(&self) -> futures::future::BoxFuture<'static, Result<(), loom_core::LoomError>> {
        Box::pin(async { Ok(()) })
    }
}

struct InstantBackend;

impl TaskBackend for InstantBackend {
    fn spawn(
        &self,
        _spec: TaskSpec,
        _cancel: loom_core::CancellationToken,
        output: TaskOutputSink,
    ) -> futures::future::BoxFuture<'static, Result<Box<dyn RunningTask>, loom_core::LoomError>>
    {
        output.push_str("done");
        Box::pin(async { Ok(Box::new(InstantTask { done: true }) as Box<dyn RunningTask>) })
    }
}

#[tokio::test]
async fn shared_task_registry_and_background_hook_isolate_wakes_per_session() {
    let env = TestEnv::new();
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let store = env.options().session_store.clone().unwrap();
    let notifications = TaskNotifications::new(Arc::clone(&store));
    let registry = Arc::new(
        TaskRegistry::new(Arc::new(InstantBackend))
            .with_notifications(notifications)
            .with_clocks(loom_tasks::TaskClocks {
                spawn_yield_ms: 200,
                ..loom_tasks::TaskClocks::default()
            }),
    );
    let bg = Arc::new(SessionScopedBgHook::new());

    let make_session = || {
        let options = env
            .options()
            .with_acquire_writer_lease(false)
            .with_task_registry(Arc::clone(&registry));
        let bg_dyn: Arc<dyn BackgroundInputHook> = bg.clone();
        let hooks = RuntimeHooks::default().with_background_input_hook(bg_dyn);
        let config = bypass_config("gpt-4o-mini");
        let resolved = env.resolved(&config, "gpt-4o-mini");
        RuntimeSession::new(
            env.paths(),
            config,
            resolved,
            Some(provider.clone()),
            options,
            hooks,
        )
        .unwrap()
    };

    let session_a = make_session();
    let session_b = make_session();
    let id_a = session_a.session_id().to_string();
    let id_b = session_b.session_id().to_string();
    assert_ne!(id_a, id_b);

    registry
        .spawn(
            TaskSpec::new(
                &id_a,
                "job",
                "a-job",
                json!({}),
                LaunchAuthorityDescriptor::new(&id_a, "tool", "d1", 1),
            )
            .with_id(TaskId::new("task-a")),
        )
        .await
        .unwrap();
    registry
        .spawn(
            TaskSpec::new(
                &id_b,
                "job",
                "b-job",
                json!({}),
                LaunchAuthorityDescriptor::new(&id_b, "tool", "d2", 1),
            )
            .with_id(TaskId::new("task-b")),
        )
        .await
        .unwrap();
    bg.push_wake(&id_a, "bg-for-a");
    bg.push_wake(&id_b, "bg-for-b");

    // Draining B must never consume A's task or background wake inputs.
    let wakes_b = session_b.take_wake_inputs();
    assert_eq!(wakes_b.len(), 2);
    assert!(
        wakes_b
            .iter()
            .any(|w| format!("{:?}", w.input).contains("task-b"))
    );
    assert!(
        wakes_b
            .iter()
            .any(|w| format!("{:?}", w.input).contains("bg-for-b"))
    );
    assert!(
        wakes_b
            .iter()
            .all(|w| !format!("{:?}", w.input).contains("task-a")
                && !format!("{:?}", w.input).contains("bg-for-a"))
    );

    let wakes_a = session_a.take_wake_inputs();
    assert_eq!(wakes_a.len(), 2);
    assert!(
        wakes_a
            .iter()
            .any(|w| format!("{:?}", w.input).contains("task-a"))
    );
    assert!(
        wakes_a
            .iter()
            .any(|w| format!("{:?}", w.input).contains("bg-for-a"))
    );
}

#[tokio::test]
async fn is_session_idle_reflects_background_input_hook_activity() {
    let env = TestEnv::new();
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let bg = Arc::new(SessionScopedBgHook::new());
    let bg_dyn: Arc<dyn BackgroundInputHook> = bg.clone();
    let hooks = RuntimeHooks::default().with_background_input_hook(bg_dyn);
    let config = bypass_config("gpt-4o-mini");
    let resolved = env.resolved(&config, "gpt-4o-mini");
    let session = RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(provider),
        env.options(),
        hooks,
    )
    .unwrap();
    let sid = session.session_id().to_string();

    assert!(session.is_session_idle());
    bg.set_active(1);
    assert!(!session.is_session_idle());
    bg.set_active(0);
    assert!(session.is_session_idle());
    bg.push_wake(&sid, "pending");
    assert!(!session.is_session_idle());
    let _ = session.take_wake_inputs();
    assert!(session.is_session_idle());
}

#[tokio::test]
async fn shared_background_hook_summary_for_session_isolates_idle_state() {
    let env = TestEnv::new();
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let bg = Arc::new(SessionScopedBgHook::new());
    let make_session = || {
        let bg_dyn: Arc<dyn BackgroundInputHook> = bg.clone();
        let hooks = RuntimeHooks::default().with_background_input_hook(bg_dyn);
        let config = bypass_config("gpt-4o-mini");
        let resolved = env.resolved(&config, "gpt-4o-mini");
        RuntimeSession::new(
            env.paths(),
            config,
            resolved,
            Some(provider.clone()),
            env.options().with_acquire_writer_lease(false),
            hooks,
        )
        .unwrap()
    };

    let session_a = make_session();
    let session_b = make_session();
    let id_a = session_a.session_id().to_string();
    bg.push_wake(&id_a, "only-for-a");

    assert!(!session_a.is_session_idle());
    assert_eq!(session_a.background_work_summary().queued, 1);
    assert!(session_b.is_session_idle());
    assert_eq!(session_b.background_work_summary().queued, 0);
}
