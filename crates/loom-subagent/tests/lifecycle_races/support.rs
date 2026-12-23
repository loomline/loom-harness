use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures::channel::oneshot;
use futures::future::BoxFuture;
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

use loom_core::{CancellationToken, LoomError};
use loom_subagent::{
    ChildAgentRunner, ChildNotification, ChildNotificationSink, ChildRunResult, ChildRunSpec,
    ChildSessionHandle, ChildSessionLauncher, ChildSessionMode, ChildSessionSpec, SubAgentEvent,
    SubAgentEventSink, SubagentLimits, SubagentProgress, SubagentRuntime, TaskSpawner,
};

struct TokioSpawner;

impl TaskSpawner for TokioSpawner {
    fn spawn(&self, future: BoxFuture<'static, ()>) {
        tokio::spawn(future);
    }
}

pub(crate) struct DoneSignal {
    count: Mutex<usize>,
    cv: Condvar,
}

impl DoneSignal {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            count: Mutex::new(0),
            cv: Condvar::new(),
        })
    }

    fn increment(&self) {
        let mut count = self.count.lock().unwrap();
        *count += 1;
        self.cv.notify_all();
    }

    pub(crate) fn wait_for(&self, target: usize) {
        let mut count = self.count.lock().unwrap();
        while *count < target {
            count = self.cv.wait(count).unwrap();
        }
    }
}

pub(crate) struct SignalingSpawner {
    pub(crate) done: Arc<DoneSignal>,
}

impl TaskSpawner for SignalingSpawner {
    fn spawn(&self, future: BoxFuture<'static, ()>) {
        let done = self.done.clone();
        std::thread::spawn(move || {
            futures::executor::block_on(future);
            done.increment();
        });
    }
}

pub(crate) struct TestLauncher {
    child_id: String,
    spawns: AtomicUsize,
    aborts: Mutex<Vec<String>>,
    spawn_gate: Mutex<Option<oneshot::Receiver<()>>>,
    spawn_entered: Mutex<Option<oneshot::Sender<()>>>,
}

impl TestLauncher {
    pub(crate) fn new(child_id: &str) -> Self {
        Self {
            child_id: child_id.to_string(),
            spawns: AtomicUsize::new(0),
            aborts: Mutex::new(Vec::new()),
            spawn_gate: Mutex::new(None),
            spawn_entered: Mutex::new(None),
        }
    }

    pub(crate) fn with_gate(
        child_id: &str,
        gate: oneshot::Receiver<()>,
        entered: oneshot::Sender<()>,
    ) -> Self {
        Self {
            spawn_gate: Mutex::new(Some(gate)),
            spawn_entered: Mutex::new(Some(entered)),
            ..Self::new(child_id)
        }
    }

    pub(crate) fn spawns(&self) -> usize {
        self.spawns.load(Ordering::SeqCst)
    }

    pub(crate) fn aborts(&self) -> Vec<String> {
        self.aborts.lock().unwrap().clone()
    }
}

#[async_trait]
impl ChildSessionLauncher for TestLauncher {
    async fn spawn_child(&self, spec: ChildSessionSpec) -> Result<ChildSessionHandle, LoomError> {
        self.spawns.fetch_add(1, Ordering::SeqCst);
        if let Some(entered) = self.spawn_entered.lock().unwrap().take() {
            let _ = entered.send(());
        }
        let gate = self.spawn_gate.lock().unwrap().take();
        if let Some(gate) = gate {
            let _ = gate.await;
        }
        Ok(ChildSessionHandle {
            child_session_id: self.child_id.clone(),
            mode: spec.mode,
        })
    }

    async fn abort_child(&self, child_session_id: &str) -> Result<(), LoomError> {
        self.aborts
            .lock()
            .unwrap()
            .push(child_session_id.to_string());
        Ok(())
    }
}

pub(crate) fn runtime_with(limits: SubagentLimits) -> SubagentRuntime {
    SubagentRuntime::with_spawner(limits, Arc::new(TokioSpawner))
}

pub(crate) fn fresh_spec() -> ChildSessionSpec {
    ChildSessionSpec::new("parent-1", ChildSessionMode::Fresh).with_name("worker")
}

pub(crate) fn completed(text: &str) -> ChildRunResult {
    ChildRunResult {
        final_text: text.to_string(),
        diff_summary: None,
    }
}

pub(crate) fn notification_channel() -> (UnboundedReceiver<ChildNotification>, ChildNotificationSink)
{
    let (tx, rx) = unbounded_channel();
    let sink: ChildNotificationSink = Arc::new(move |notification| {
        let _ = tx.send(notification);
    });
    (rx, sink)
}

pub(crate) fn event_channel() -> (UnboundedReceiver<SubAgentEvent>, SubAgentEventSink) {
    let (tx, rx) = unbounded_channel();
    let sink: SubAgentEventSink = Arc::new(move |event| {
        let _ = tx.send(event);
    });
    (rx, sink)
}

pub(crate) fn event_recorder() -> (Arc<Mutex<Vec<SubAgentEvent>>>, SubAgentEventSink) {
    let events = Arc::new(Mutex::new(Vec::new()));
    let recorded = events.clone();
    let sink: SubAgentEventSink = Arc::new(move |event| recorded.lock().unwrap().push(event));
    (events, sink)
}

pub(crate) async fn recv_event(rx: &mut UnboundedReceiver<SubAgentEvent>) -> SubAgentEvent {
    tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .expect("timed out waiting for event")
        .expect("event channel closed")
}

pub(crate) struct WaitingRunner;

#[async_trait]
impl ChildAgentRunner for WaitingRunner {
    async fn run_child(
        &self,
        _spec: ChildRunSpec,
        cancel: CancellationToken,
        _progress: Option<SubagentProgress>,
    ) -> Result<ChildRunResult, LoomError> {
        cancel.cancelled().await;
        Err(LoomError::cancel())
    }
}

pub(crate) struct ScriptedRunner {
    child: Mutex<Option<Result<ChildRunResult, LoomError>>>,
    resume: Mutex<Option<Result<ChildRunResult, LoomError>>>,
    pub(crate) resume_calls: AtomicUsize,
}

impl ScriptedRunner {
    pub(crate) fn new(
        child: Result<ChildRunResult, LoomError>,
        resume: Result<ChildRunResult, LoomError>,
    ) -> Self {
        Self {
            child: Mutex::new(Some(child)),
            resume: Mutex::new(Some(resume)),
            resume_calls: AtomicUsize::new(0),
        }
    }
}

#[async_trait]
impl ChildAgentRunner for ScriptedRunner {
    async fn run_child(
        &self,
        _spec: ChildRunSpec,
        _cancel: CancellationToken,
        _progress: Option<SubagentProgress>,
    ) -> Result<ChildRunResult, LoomError> {
        self.child.lock().unwrap().take().unwrap()
    }

    async fn resume_child(
        &self,
        _spec: ChildRunSpec,
        _cancel: CancellationToken,
        _progress: Option<SubagentProgress>,
    ) -> Result<ChildRunResult, LoomError> {
        self.resume_calls.fetch_add(1, Ordering::SeqCst);
        self.resume.lock().unwrap().take().unwrap()
    }
}
