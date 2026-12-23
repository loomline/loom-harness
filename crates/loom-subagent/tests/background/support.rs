use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures::channel::oneshot;
use futures::future::BoxFuture;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use loom_core::{CancellationToken, ErrorKind, LoomError};
use loom_subagent::{
    ChildAgentRunner, ChildNotification, ChildNotificationSink, ChildRunResult, ChildRunSpec,
    ChildSessionHandle, ChildSessionLauncher, ChildSessionMode, ChildSessionSpec, SubAgentEvent,
    SubAgentEventSink, SubagentDefinition, SubagentLimits, SubagentProgress, SubagentRuntime,
    TaskSpawner,
};

pub(crate) struct TokioSpawner;

impl TaskSpawner for TokioSpawner {
    fn spawn(&self, future: BoxFuture<'static, ()>) {
        tokio::spawn(future);
    }
}

pub(crate) fn runtime_with(limits: SubagentLimits) -> SubagentRuntime {
    SubagentRuntime::with_spawner(limits, Arc::new(TokioSpawner))
}

pub(crate) struct IdLauncher {
    spawns: AtomicUsize,
    specs: Mutex<Vec<ChildSessionSpec>>,
}

impl IdLauncher {
    pub(crate) fn new() -> Self {
        Self {
            spawns: AtomicUsize::new(0),
            specs: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn spawns(&self) -> usize {
        self.spawns.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl ChildSessionLauncher for IdLauncher {
    async fn spawn_child(&self, spec: ChildSessionSpec) -> Result<ChildSessionHandle, LoomError> {
        let index = self.spawns.fetch_add(1, Ordering::SeqCst) + 1;
        let mode = spec.mode;
        self.specs.lock().unwrap().push(spec);
        Ok(ChildSessionHandle {
            child_session_id: format!("child-{index}"),
            mode,
        })
    }
}

#[derive(Clone, Debug)]
pub(crate) struct CallRecord {
    pub(crate) resumed: bool,
    pub(crate) child_session_id: String,
    pub(crate) prompt: String,
    pub(crate) definition: SubagentDefinition,
    pub(crate) depth: usize,
    pub(crate) max_turns: usize,
    pub(crate) timeout_ms: Option<u64>,
}

impl CallRecord {
    fn from_spec(spec: &ChildRunSpec, resumed: bool) -> Self {
        Self {
            resumed,
            child_session_id: spec.child_session_id.clone(),
            prompt: spec.prompt.clone(),
            definition: spec.definition.clone(),
            depth: spec.depth,
            max_turns: spec.max_turns,
            timeout_ms: spec.timeout_ms,
        }
    }
}

pub(crate) struct ControlledRunner {
    child_results: Mutex<VecDeque<Result<ChildRunResult, LoomError>>>,
    resume_results: Mutex<VecDeque<Result<ChildRunResult, LoomError>>>,
    pub(crate) child_calls: Mutex<Vec<CallRecord>>,
    pub(crate) resume_calls: Mutex<Vec<CallRecord>>,
    pub(crate) steers: Mutex<Vec<(String, String)>>,
    steer_ok: bool,
    gates: Mutex<VecDeque<oneshot::Receiver<()>>>,
    tokens: Mutex<Vec<CancellationToken>>,
    entered_tx: Option<UnboundedSender<CallRecord>>,
    wait_for_cancel: bool,
}

impl ControlledRunner {
    pub(crate) fn new() -> Self {
        Self {
            child_results: Mutex::new(VecDeque::new()),
            resume_results: Mutex::new(VecDeque::new()),
            child_calls: Mutex::new(Vec::new()),
            resume_calls: Mutex::new(Vec::new()),
            steers: Mutex::new(Vec::new()),
            steer_ok: true,
            gates: Mutex::new(VecDeque::new()),
            tokens: Mutex::new(Vec::new()),
            entered_tx: None,
            wait_for_cancel: false,
        }
    }

    pub(crate) fn child_result(mut self, result: Result<ChildRunResult, LoomError>) -> Self {
        self.child_results.get_mut().unwrap().push_back(result);
        self
    }

    pub(crate) fn resume_result(mut self, result: Result<ChildRunResult, LoomError>) -> Self {
        self.resume_results.get_mut().unwrap().push_back(result);
        self
    }

    pub(crate) fn gate(mut self, gate: oneshot::Receiver<()>) -> Self {
        self.gates.get_mut().unwrap().push_back(gate);
        self
    }

    pub(crate) fn steer_returns(mut self, ok: bool) -> Self {
        self.steer_ok = ok;
        self
    }

    pub(crate) fn waiting_cancel(mut self) -> Self {
        self.wait_for_cancel = true;
        self
    }

    pub(crate) fn with_entered(mut self, tx: UnboundedSender<CallRecord>) -> Self {
        self.entered_tx = Some(tx);
        self
    }

    pub(crate) fn token(&self, index: usize) -> CancellationToken {
        self.tokens.lock().unwrap()[index].clone()
    }
}

#[async_trait]
impl ChildAgentRunner for ControlledRunner {
    async fn run_child(
        &self,
        spec: ChildRunSpec,
        cancel: CancellationToken,
        _progress: Option<SubagentProgress>,
    ) -> Result<ChildRunResult, LoomError> {
        let record = CallRecord::from_spec(&spec, false);
        self.tokens.lock().unwrap().push(cancel.clone());
        self.child_calls.lock().unwrap().push(record.clone());
        if let Some(tx) = &self.entered_tx {
            let _ = tx.send(record);
        }
        if self.wait_for_cancel {
            cancel.cancelled().await;
            return Err(LoomError::cancel());
        }
        let gate = self.gates.lock().unwrap().pop_front();
        if let Some(gate) = gate {
            let _ = gate.await;
        }
        self.child_results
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
        let record = CallRecord::from_spec(&spec, true);
        self.tokens.lock().unwrap().push(cancel);
        self.resume_calls.lock().unwrap().push(record.clone());
        if let Some(tx) = &self.entered_tx {
            let _ = tx.send(record);
        }
        let gate = self.gates.lock().unwrap().pop_front();
        if let Some(gate) = gate {
            let _ = gate.await;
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
}

pub(crate) fn completed(text: &str, diff: Option<&str>) -> ChildRunResult {
    ChildRunResult {
        final_text: text.to_string(),
        diff_summary: diff.map(str::to_string),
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

pub(crate) async fn recv_notification(
    rx: &mut UnboundedReceiver<ChildNotification>,
) -> ChildNotification {
    tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .expect("timed out waiting for notification")
        .expect("notification channel closed")
}

pub(crate) async fn recv_event(rx: &mut UnboundedReceiver<SubAgentEvent>) -> SubAgentEvent {
    tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .expect("timed out waiting for event")
        .expect("event channel closed")
}

pub(crate) fn fresh_spec() -> ChildSessionSpec {
    ChildSessionSpec::new("parent-1", ChildSessionMode::Fresh).with_name("worker")
}
