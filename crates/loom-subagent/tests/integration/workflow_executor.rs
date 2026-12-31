use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use loom_core::cancellation::CancellationToken;
use loom_core::error::{ErrorKind, LoomError};
use loom_subagent::{
    BackgroundHandle, ChildAgentRunner, ChildReturnEnvelope, ChildRunResult, ChildRunSpec,
    ChildSessionHandle, ChildSessionLauncher, ChildSessionMode, ChildSessionSpec, ChildSummary,
    ParallelOptions, PipelineOptions, PipelineStage, RuntimeSubagentToolHost, SendInputOutcome,
    SubagentDefinition, SubagentLimits, SubagentOutcome, SubagentProgress, SubagentRegistry,
    SubagentRuntime, SubagentToolHost, SubagentWorkflowExecutor, WorkflowExecutor,
    WorkflowTaskSpec,
};
use tokio::sync::{Barrier, Notify};

#[derive(Default)]
struct FakeWorkflowHost {
    definitions: HashMap<String, SubagentDefinition>,
    behaviors: HashMap<String, Behavior>,
    active: AtomicUsize,
    max_active: AtomicUsize,
    sibling_saw_cancel: AtomicBool,
}

enum Behavior {
    CompleteAfter {
        delay: Duration,
        output: String,
    },
    FailAfter {
        delay: Duration,
        message: String,
    },
    WaitForCancelThenFail {
        saw_cancel: Arc<AtomicBool>,
    },
    BarrierComplete {
        barrier: Arc<Barrier>,
        output: String,
    },
    WaitForeverNotify {
        started: Arc<Notify>,
        saw_cancel: Arc<AtomicBool>,
    },
}

impl FakeWorkflowHost {
    fn with_def(mut self, name: &str) -> Self {
        self.definitions
            .insert(name.to_string(), SubagentDefinition::named(name));
        self
    }

    fn with_behavior(mut self, id: &str, behavior: Behavior) -> Self {
        self.behaviors.insert(id.to_string(), behavior);
        self
    }
}

#[async_trait]
impl SubagentToolHost for FakeWorkflowHost {
    fn definitions(&self) -> Vec<SubagentDefinition> {
        self.definitions.values().cloned().collect()
    }

    fn resolve_definition(&self, name: &str) -> Result<SubagentDefinition, LoomError> {
        self.definitions.get(name).cloned().ok_or_else(|| {
            LoomError::new(ErrorKind::NotFound, format!("unknown subagent `{name}`"))
        })
    }

    fn parent_session_id(&self) -> String {
        "parent-1".to_string()
    }

    async fn delegate_foreground(
        &self,
        spec: ChildSessionSpec,
        prompt: &str,
        cancel: CancellationToken,
        _progress: Option<SubagentProgress>,
    ) -> Result<SubagentOutcome, LoomError> {
        let current = self.active.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_active.fetch_max(current, Ordering::SeqCst);
        let key = spec.name.clone().unwrap_or_else(|| prompt.to_string());
        let behavior = self.behaviors.get(&key);

        let result = match behavior {
            Some(Behavior::CompleteAfter { delay, output }) => {
                tokio::select! {
                    _ = tokio::time::sleep(*delay) => {
                        let envelope = ChildReturnEnvelope::new(format!("child-{key}"), output)
                            .with_definition(&spec.definition.name);
                        Ok(SubagentOutcome {
                            child_session_id: format!("child-{key}"),
                            result: ChildRunResult::new(output).with_envelope(envelope),
                        })
                    }
                    _ = cancel.cancelled() => {
                        self.sibling_saw_cancel.store(true, Ordering::SeqCst);
                        Err(LoomError::new(ErrorKind::Cancelled, "cancelled"))
                    }
                }
            }
            Some(Behavior::FailAfter { delay, message }) => {
                tokio::time::sleep(*delay).await;
                Err(LoomError::new(ErrorKind::ToolError, message.clone()))
            }
            Some(Behavior::WaitForCancelThenFail { saw_cancel }) => {
                cancel.cancelled().await;
                saw_cancel.store(true, Ordering::SeqCst);
                Err(LoomError::new(ErrorKind::Cancelled, "sibling cancelled"))
            }
            Some(Behavior::BarrierComplete { barrier, output }) => {
                barrier.wait().await;
                Ok(SubagentOutcome {
                    child_session_id: format!("child-{key}"),
                    result: ChildRunResult::new(output),
                })
            }
            Some(Behavior::WaitForeverNotify {
                started,
                saw_cancel,
            }) => {
                started.notify_waiters();
                cancel.cancelled().await;
                saw_cancel.store(true, Ordering::SeqCst);
                Err(LoomError::new(ErrorKind::Cancelled, "cancelled by caller"))
            }
            None => Ok(SubagentOutcome {
                child_session_id: format!("child-{key}"),
                result: ChildRunResult::new(format!("ok:{prompt}")),
            }),
        };

        self.active.fetch_sub(1, Ordering::SeqCst);
        result
    }

    async fn delegate_background(
        &self,
        _spec: ChildSessionSpec,
        _prompt: &str,
        _progress: Option<SubagentProgress>,
    ) -> Result<BackgroundHandle, LoomError> {
        Err(LoomError::new(ErrorKind::InvalidRequest, "unused"))
    }

    async fn send_message(
        &self,
        _caller_session_id: &str,
        _target_session_id: &str,
        _text: &str,
        _steer: bool,
    ) -> Result<SendInputOutcome, LoomError> {
        Err(LoomError::new(ErrorKind::InvalidRequest, "unused"))
    }

    async fn stop_subtree(
        &self,
        _caller_session_id: &str,
        _child_session_id: &str,
    ) -> Result<Vec<String>, LoomError> {
        Err(LoomError::new(ErrorKind::InvalidRequest, "unused"))
    }

    fn list_subagents(&self, _caller_session_id: &str) -> Vec<ChildSummary> {
        Vec::new()
    }
}

#[tokio::test]
async fn run_parallel_executes_concurrently_and_preserves_order() {
    let barrier = Arc::new(Barrier::new(3));
    let host = Arc::new(
        FakeWorkflowHost::default()
            .with_def("worker")
            .with_behavior(
                "slow",
                Behavior::BarrierComplete {
                    barrier: Arc::clone(&barrier),
                    output: "first".to_string(),
                },
            )
            .with_behavior(
                "mid",
                Behavior::BarrierComplete {
                    barrier: Arc::clone(&barrier),
                    output: "second".to_string(),
                },
            )
            .with_behavior(
                "fast",
                Behavior::BarrierComplete {
                    barrier,
                    output: "third".to_string(),
                },
            ),
    );
    let executor = SubagentWorkflowExecutor::new(host.clone());

    let result = executor
        .run_parallel(
            "parent-1",
            1,
            vec![
                WorkflowTaskSpec::new("worker", "a").with_id("slow"),
                WorkflowTaskSpec::new("worker", "b").with_id("mid"),
                WorkflowTaskSpec::new("worker", "c").with_id("fast"),
            ],
            ParallelOptions::default(),
            CancellationToken::new(),
        )
        .await
        .expect("parallel run succeeds");

    assert!(result.all_succeeded);
    assert!(!result.cancelled);
    assert_eq!(host.max_active.load(Ordering::SeqCst), 3);
    assert_eq!(result.items.len(), 3);
    assert_eq!(result.items[0].id.as_deref(), Some("slow"));
    assert_eq!(result.items[0].index, 0);
    assert_eq!(result.items[0].output.as_deref(), Some("first"));
    assert_eq!(result.items[1].id.as_deref(), Some("mid"));
    assert_eq!(result.items[1].index, 1);
    assert_eq!(result.items[1].output.as_deref(), Some("second"));
    assert_eq!(result.items[2].id.as_deref(), Some("fast"));
    assert_eq!(result.items[2].index, 2);
    assert_eq!(result.items[2].output.as_deref(), Some("third"));
}

#[tokio::test]
async fn run_parallel_non_fail_fast_keeps_sibling_results() {
    let host = Arc::new(
        FakeWorkflowHost::default()
            .with_def("worker")
            .with_behavior(
                "boom",
                Behavior::FailAfter {
                    delay: Duration::from_millis(10),
                    message: "task failed".to_string(),
                },
            )
            .with_behavior(
                "survivor",
                Behavior::CompleteAfter {
                    delay: Duration::from_millis(60),
                    output: "survived".to_string(),
                },
            ),
    );
    let executor = SubagentWorkflowExecutor::new(host.clone());

    let result = executor
        .run_parallel(
            "parent-1",
            1,
            vec![
                WorkflowTaskSpec::new("worker", "fail").with_id("boom"),
                WorkflowTaskSpec::new("worker", "ok").with_id("survivor"),
            ],
            ParallelOptions::default(), // fail_fast = false
            CancellationToken::new(),
        )
        .await
        .expect("non-fail-fast returns ParallelResult");

    assert!(!result.all_succeeded);
    assert!(!result.cancelled);
    assert!(!host.sibling_saw_cancel.load(Ordering::SeqCst));
    assert!(!result.items[0].ok);
    assert_eq!(
        result.items[0].error.as_ref().map(|e| e.kind),
        Some(ErrorKind::ToolError)
    );
    assert!(result.items[1].ok);
    assert_eq!(result.items[1].output.as_deref(), Some("survived"));
    assert!(result.items[1].envelope.is_some());
}

#[tokio::test]
async fn run_parallel_fail_fast_cancels_siblings_immediately() {
    let saw_cancel = Arc::new(AtomicBool::new(false));
    let host = Arc::new(
        FakeWorkflowHost::default()
            .with_def("worker")
            .with_behavior(
                "boom",
                Behavior::FailAfter {
                    delay: Duration::from_millis(15),
                    message: "early failure".to_string(),
                },
            )
            .with_behavior(
                "sibling",
                Behavior::WaitForCancelThenFail {
                    saw_cancel: Arc::clone(&saw_cancel),
                },
            ),
    );
    let executor = SubagentWorkflowExecutor::new(host);

    let result = tokio::time::timeout(
        Duration::from_secs(2),
        executor.run_parallel(
            "parent-1",
            1,
            vec![
                WorkflowTaskSpec::new("worker", "fail").with_id("boom"),
                WorkflowTaskSpec::new("worker", "wait").with_id("sibling"),
            ],
            ParallelOptions::new().with_fail_fast(true),
            CancellationToken::new(),
        ),
    )
    .await
    .expect("fail_fast completes quickly")
    .expect("returns ParallelResult");

    assert!(!result.all_succeeded);
    assert!(!result.cancelled);
    assert!(saw_cancel.load(Ordering::SeqCst));
    assert!(!result.items[0].ok);
    assert!(!result.items[1].ok);
    assert_eq!(
        result.items[1].error.as_ref().map(|e| e.kind),
        Some(ErrorKind::Cancelled)
    );
}

#[tokio::test]
async fn run_parallel_caller_cancellation_cascades_to_children() {
    let started = Arc::new(Notify::new());
    let saw_cancel = Arc::new(AtomicBool::new(false));
    let host = Arc::new(
        FakeWorkflowHost::default()
            .with_def("worker")
            .with_behavior(
                "t1",
                Behavior::WaitForeverNotify {
                    started: Arc::clone(&started),
                    saw_cancel: Arc::clone(&saw_cancel),
                },
            ),
    );
    let executor = SubagentWorkflowExecutor::new(host);
    let cancel = CancellationToken::new();
    let cancel_clone = cancel.clone();

    let notified = started.notified();
    let handle = tokio::spawn(async move {
        executor
            .run_parallel(
                "parent-1",
                1,
                vec![WorkflowTaskSpec::new("worker", "wait").with_id("t1")],
                ParallelOptions::default(),
                cancel_clone,
            )
            .await
    });

    notified.await;
    cancel.cancel();

    let result = tokio::time::timeout(Duration::from_secs(2), handle)
        .await
        .expect("finishes promptly on cancel")
        .expect("task joins")
        .expect("returns ParallelResult");

    assert!(result.cancelled);
    assert!(!result.all_succeeded);
    assert!(saw_cancel.load(Ordering::SeqCst));
    assert_eq!(
        result.items[0].error.as_ref().map(|e| e.kind),
        Some(ErrorKind::Cancelled)
    );
}

#[tokio::test]
async fn run_pipeline_stops_on_failure_when_fail_fast_and_continues_otherwise() {
    let host = Arc::new(
        FakeWorkflowHost::default()
            .with_def("worker")
            .with_behavior(
                "bad",
                Behavior::FailAfter {
                    delay: Duration::from_millis(5),
                    message: "stage failed".to_string(),
                },
            ),
    );
    let executor = SubagentWorkflowExecutor::new(host);

    let stopped = executor
        .run_pipeline(
            "parent-1",
            1,
            vec![
                PipelineStage::Single(WorkflowTaskSpec::new("worker", "step1").with_id("ok1")),
                PipelineStage::Single(WorkflowTaskSpec::new("worker", "step2").with_id("bad")),
                PipelineStage::Single(WorkflowTaskSpec::new("worker", "step3").with_id("ok3")),
            ],
            PipelineOptions::default(), // fail_fast = true
            CancellationToken::new(),
        )
        .await
        .expect("pipeline returns result");
    assert!(!stopped.completed);
    assert!(!stopped.cancelled);
    assert_eq!(stopped.stages.len(), 2);

    let continued = executor
        .run_pipeline(
            "parent-1",
            1,
            vec![
                PipelineStage::Single(WorkflowTaskSpec::new("worker", "step1").with_id("ok1")),
                PipelineStage::Parallel {
                    tasks: vec![
                        WorkflowTaskSpec::new("worker", "branch-a").with_id("bad"),
                        WorkflowTaskSpec::new("worker", "branch-b").with_id("ok2"),
                    ],
                    options: ParallelOptions::default(),
                },
                PipelineStage::Single(WorkflowTaskSpec::new("worker", "step3").with_id("ok3")),
            ],
            PipelineOptions::new().with_fail_fast(false),
            CancellationToken::new(),
        )
        .await
        .expect("pipeline continues when fail_fast=false");
    assert!(continued.completed);
    assert_eq!(continued.stages.len(), 3);
    assert!(!continued.stages[1].all_succeeded);
    assert!(continued.stages[2].all_succeeded);
}

struct StubLauncher(AtomicUsize);

#[async_trait]
impl ChildSessionLauncher for StubLauncher {
    async fn spawn_child(&self, _spec: ChildSessionSpec) -> Result<ChildSessionHandle, LoomError> {
        let id = self.0.fetch_add(1, Ordering::SeqCst);
        Ok(ChildSessionHandle {
            child_session_id: format!("runtime-child-{id}"),
            mode: ChildSessionMode::Fresh,
        })
    }
}

struct StubRunner;

#[async_trait]
impl ChildAgentRunner for StubRunner {
    async fn run_child(
        &self,
        spec: ChildRunSpec,
        _cancel: CancellationToken,
        _progress: Option<SubagentProgress>,
    ) -> Result<ChildRunResult, LoomError> {
        Ok(ChildRunResult::new(format!("done:{}", spec.prompt)))
    }
}

#[tokio::test]
async fn subagent_workflow_executor_runs_through_runtime_tool_host() {
    let runtime = Arc::new(SubagentRuntime::new(SubagentLimits::new(2, 4)));
    let mut registry = SubagentRegistry::new();
    registry
        .register(SubagentDefinition::named("worker"))
        .expect("register worker");
    let host = Arc::new(RuntimeSubagentToolHost::new(
        runtime,
        Arc::new(StubLauncher(AtomicUsize::new(0))),
        Arc::new(StubRunner),
        registry,
        "root-session",
        Arc::new(|_| {}),
    ));
    let executor = SubagentWorkflowExecutor::new(host);

    let result = executor
        .run_parallel(
            "root-session",
            1,
            vec![
                WorkflowTaskSpec::new("worker", "task-a").with_id("a"),
                WorkflowTaskSpec::new("worker", "task-b").with_id("b"),
                WorkflowTaskSpec::new("worker", "task-c").with_id("c"),
            ],
            ParallelOptions::default(),
            CancellationToken::new(),
        )
        .await
        .expect("runtime-backed workflow succeeds");

    assert!(result.all_succeeded);
    assert_eq!(result.items.len(), 3);
    assert!(
        result.items[0]
            .output
            .as_deref()
            .is_some_and(|text| text.contains("done:task-a"))
    );
    assert!(result.items[0].envelope.is_some());
}
