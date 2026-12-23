#![allow(dead_code)]

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures::channel::oneshot;
use futures::future::BoxFuture;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use loom_core::{CancellationToken, ErrorKind, LoomError};
use loom_subagent::{
    ChildAgentRunner, ChildFinalizeContext, ChildNotification, ChildNotificationSink,
    ChildRunEndKind, ChildRunResult, ChildRunSpec, ChildSessionHandle, ChildSessionLauncher,
    ChildSessionMode, ChildSessionSpec, SubAgentEvent, SubAgentEventSink, SubagentLimits,
    SubagentProgress, SubagentRuntime, TaskSpawner,
};

pub struct TokioSpawner;

impl TaskSpawner for TokioSpawner {
    fn spawn(&self, future: BoxFuture<'static, ()>) {
        tokio::spawn(future);
    }
}

pub struct DoneSignal {
    count: Mutex<usize>,
    cv: Condvar,
}

impl DoneSignal {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            count: Mutex::new(0),
            cv: Condvar::new(),
        })
    }

    pub fn increment(&self) {
        let mut count = self.count.lock().unwrap();
        *count += 1;
        self.cv.notify_all();
    }

    pub fn wait_for(&self, target: usize) {
        let mut count = self.count.lock().unwrap();
        while *count < target {
            count = self.cv.wait(count).unwrap();
        }
    }
}

pub struct SignalingSpawner {
    pub done: Arc<DoneSignal>,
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

pub struct CapturingSpawner {
    future: Mutex<Option<BoxFuture<'static, ()>>>,
}

impl CapturingSpawner {
    pub fn new() -> Self {
        Self {
            future: Mutex::new(None),
        }
    }

    pub fn take(&self) -> BoxFuture<'static, ()> {
        self.future
            .lock()
            .unwrap()
            .take()
            .expect("spawner did not capture a future")
    }
}

impl TaskSpawner for CapturingSpawner {
    fn spawn(&self, future: BoxFuture<'static, ()>) {
        *self.future.lock().unwrap() = Some(future);
    }
}

pub struct IdLauncher {
    spawns: AtomicUsize,
}

impl IdLauncher {
    pub fn new() -> Self {
        Self {
            spawns: AtomicUsize::new(0),
        }
    }

    pub fn spawns(&self) -> usize {
        self.spawns.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl ChildSessionLauncher for IdLauncher {
    async fn spawn_child(&self, spec: ChildSessionSpec) -> Result<ChildSessionHandle, LoomError> {
        let index = self.spawns.fetch_add(1, Ordering::SeqCst) + 1;
        Ok(ChildSessionHandle {
            child_session_id: format!("child-{index}"),
            mode: spec.mode,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FinalizeRecord {
    pub child_session_id: String,
    pub definition: String,
    pub depth: usize,
    pub kind: ChildRunEndKind,
    pub has_result: bool,
    pub final_text: Option<String>,
}

struct FinalizeBlock {
    reached: std::sync::mpsc::Sender<()>,
    release: std::sync::mpsc::Receiver<()>,
}

#[derive(Default)]
pub struct FinalizerControl {
    pub records: Mutex<Vec<FinalizeRecord>>,
    diff: Mutex<Option<String>>,
    panic: AtomicBool,
    block: Mutex<Option<FinalizeBlock>>,
}

impl FinalizerControl {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn records(&self) -> Vec<FinalizeRecord> {
        self.records.lock().unwrap().clone()
    }

    pub fn set_diff(&self, diff: &str) {
        *self.diff.lock().unwrap() = Some(diff.to_string());
    }

    pub fn set_panic(&self) {
        self.panic.store(true, Ordering::SeqCst);
    }

    pub fn set_block(&self) -> (std::sync::mpsc::Receiver<()>, std::sync::mpsc::Sender<()>) {
        let (reached_tx, reached_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        *self.block.lock().unwrap() = Some(FinalizeBlock {
            reached: reached_tx,
            release: release_rx,
        });
        (reached_rx, release_tx)
    }
}

pub struct RecordingRunner {
    control: Arc<FinalizerControl>,
    run_results: Mutex<VecDeque<Result<ChildRunResult, LoomError>>>,
    resume_results: Mutex<VecDeque<Result<ChildRunResult, LoomError>>>,
    wait_for_cancel: bool,
    pending: bool,
    gate: Mutex<Option<oneshot::Receiver<()>>>,
    entered: Mutex<Option<UnboundedSender<bool>>>,
    calls: Mutex<Vec<(bool, String)>>,
    tokens: Mutex<Vec<CancellationToken>>,
    steers: Mutex<Vec<(String, String)>>,
    steer_ok: bool,
}

impl RecordingRunner {
    pub fn new(control: Arc<FinalizerControl>) -> Self {
        Self {
            control,
            run_results: Mutex::new(VecDeque::new()),
            resume_results: Mutex::new(VecDeque::new()),
            wait_for_cancel: false,
            pending: false,
            gate: Mutex::new(None),
            entered: Mutex::new(None),
            calls: Mutex::new(Vec::new()),
            tokens: Mutex::new(Vec::new()),
            steers: Mutex::new(Vec::new()),
            steer_ok: true,
        }
    }

    pub fn run_result(mut self, result: Result<ChildRunResult, LoomError>) -> Self {
        self.run_results.get_mut().unwrap().push_back(result);
        self
    }

    pub fn resume_result(mut self, result: Result<ChildRunResult, LoomError>) -> Self {
        self.resume_results.get_mut().unwrap().push_back(result);
        self
    }

    pub fn waiting_cancel(mut self) -> Self {
        self.wait_for_cancel = true;
        self
    }

    pub fn pending(mut self) -> Self {
        self.pending = true;
        self
    }

    pub fn gate(mut self, gate: oneshot::Receiver<()>) -> Self {
        self.gate.get_mut().unwrap().replace(gate);
        self
    }

    pub fn with_entered(mut self, tx: UnboundedSender<bool>) -> Self {
        self.entered.get_mut().unwrap().replace(tx);
        self
    }

    pub fn steer_returns(mut self, ok: bool) -> Self {
        self.steer_ok = ok;
        self
    }

    pub fn calls(&self) -> Vec<(bool, String)> {
        self.calls.lock().unwrap().clone()
    }

    pub fn steer_calls(&self) -> Vec<(String, String)> {
        self.steers.lock().unwrap().clone()
    }
}

#[async_trait]
impl ChildAgentRunner for RecordingRunner {
    async fn run_child(
        &self,
        spec: ChildRunSpec,
        cancel: CancellationToken,
        _progress: Option<SubagentProgress>,
    ) -> Result<ChildRunResult, LoomError> {
        self.tokens.lock().unwrap().push(cancel.clone());
        self.calls
            .lock()
            .unwrap()
            .push((false, spec.prompt.clone()));
        if let Some(tx) = self.entered.lock().unwrap().take() {
            let _ = tx.send(false);
        }
        if self.wait_for_cancel {
            cancel.cancelled().await;
            return Err(LoomError::cancel());
        }
        if self.pending {
            futures::future::pending::<()>().await;
        }
        let gate = self.gate.lock().unwrap().take();
        if let Some(gate) = gate {
            let _ = gate.await;
        }
        self.run_results
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| {
                Err(LoomError::new(
                    ErrorKind::Internal,
                    "runner script exhausted",
                ))
            })
    }

    async fn resume_child(
        &self,
        spec: ChildRunSpec,
        cancel: CancellationToken,
        _progress: Option<SubagentProgress>,
    ) -> Result<ChildRunResult, LoomError> {
        self.tokens.lock().unwrap().push(cancel);
        self.calls.lock().unwrap().push((true, spec.prompt.clone()));
        if let Some(tx) = self.entered.lock().unwrap().take() {
            let _ = tx.send(true);
        }
        self.resume_results
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| {
                Err(LoomError::new(
                    ErrorKind::Internal,
                    "runner script exhausted",
                ))
            })
    }

    fn steer_child(&self, child_session_id: &str, input: &str) -> Result<bool, LoomError> {
        self.steers
            .lock()
            .unwrap()
            .push((child_session_id.to_string(), input.to_string()));
        Ok(self.steer_ok)
    }

    fn finalize_child(&self, context: ChildFinalizeContext<'_>) -> Option<String> {
        self.control.records.lock().unwrap().push(FinalizeRecord {
            child_session_id: context.child_session_id.to_string(),
            definition: context.definition.name.clone(),
            depth: context.depth,
            kind: context.kind,
            has_result: context.result.is_some(),
            final_text: context.result.map(|result| result.final_text.clone()),
        });
        if let Some(block) = self.control.block.lock().unwrap().take() {
            let _ = block.reached.send(());
            let _ = block.release.recv();
        }
        if self.control.panic.load(Ordering::SeqCst) {
            panic!("finalizer exploded");
        }
        self.control.diff.lock().unwrap().clone()
    }
}

pub fn runtime_with(limits: SubagentLimits) -> SubagentRuntime {
    SubagentRuntime::with_spawner(limits, Arc::new(TokioSpawner))
}

pub fn fresh_spec() -> ChildSessionSpec {
    ChildSessionSpec::new("parent-1", ChildSessionMode::Fresh).with_name("worker")
}

pub fn completed(text: &str, diff: Option<&str>) -> ChildRunResult {
    ChildRunResult::new(text).with_diff_summary(diff.map(str::to_string))
}

pub fn notification_channel() -> (UnboundedReceiver<ChildNotification>, ChildNotificationSink) {
    let (tx, rx) = unbounded_channel();
    let sink: ChildNotificationSink = Arc::new(move |notification| {
        let _ = tx.send(notification);
    });
    (rx, sink)
}

pub fn event_recorder() -> (Arc<Mutex<Vec<SubAgentEvent>>>, SubAgentEventSink) {
    let events = Arc::new(Mutex::new(Vec::new()));
    let recorded = events.clone();
    let sink: SubAgentEventSink = Arc::new(move |event| recorded.lock().unwrap().push(event));
    (events, sink)
}

pub fn event_channel() -> (UnboundedReceiver<SubAgentEvent>, SubAgentEventSink) {
    let (tx, rx) = unbounded_channel();
    let sink: SubAgentEventSink = Arc::new(move |event| {
        let _ = tx.send(event);
    });
    (rx, sink)
}

pub async fn recv_notification(rx: &mut UnboundedReceiver<ChildNotification>) -> ChildNotification {
    tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .expect("timed out waiting for notification")
        .expect("notification channel closed")
}

pub async fn recv_event(rx: &mut UnboundedReceiver<SubAgentEvent>) -> SubAgentEvent {
    tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .expect("timed out waiting for event")
        .expect("event channel closed")
}
