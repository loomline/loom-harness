//! Secondary-host integration tests for Slice 2a harness contracts:
//! - Deadlock-free permit-yielding foreground nesting (depth-5 chain + 4x1 fan-out)
//! - Unified foreground + background lifecycle states (`Running -> Idle -> wake -> Killed`)
//! - `ErrorKind::QuotaExhausted -> Paused(QuotaExhausted)` distinct from `RolloutBudget`
//! - `stop_subagent(mode=interrupt)` vs `stop_subagent(mode=kill)`
//! - `before_spawn` narrowing / widening rejection / panic fail-closed + `before_resume` denial
//! - Confused-deputy defense: capability dominance & same-tree confinement on peer messaging
//! - Mid-run model switch on active & paused children
//! - Approval cleanup callbacks on `Kill` and `Interrupt` + `NarrowedChildApprovalGuard`

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use loom_core::{
    Agent, AgentEvent, CancellationToken, ConfirmationOutcome, ContentBlock, ErrorKind,
    ExecutionMode, GrantScope, LoomError, Message, ModelEvent, ModelParams, ModelProvider,
    ModelRequest, ModelSwitchSlot, PendingModelSwitch, PermissionMode, Tool, ToolContext,
    ToolResult,
};
use loom_subagent::{
    BackgroundCallbacks, ChildAgentRunner, ChildExecution, ChildPhase, ChildRunResult,
    ChildRunSpec, ChildSessionHandle, ChildSessionLauncher, ChildSessionMode, ChildSessionSpec,
    ChildState, ChildTarget, ForegroundCallbacks, ModelSwitchOutcome, NarrowedChildApprovalGuard,
    PauseReason, ResumeGateDecision, RolloutBudget, RolloutBudgetConfig, RuntimeSubagentToolHost,
    SendInputOutcome, SpawnGateDecision, StopMode, SubagentDefinition, SubagentGateHook,
    SubagentLimits, SubagentProgress, SubagentRegistry, SubagentRuntime, SubagentSpawnPatch,
    SubagentToolHost, TaskSpawner,
};
use serde_json::{Value, json};

struct TokioSpawner;
impl TaskSpawner for TokioSpawner {
    fn spawn(&self, future: futures::future::BoxFuture<'static, ()>) {
        tokio::spawn(future);
    }
}

struct SeqLauncher(AtomicUsize);
impl SeqLauncher {
    fn new() -> Self {
        Self(AtomicUsize::new(0))
    }
}

#[async_trait]
impl ChildSessionLauncher for SeqLauncher {
    async fn spawn_child(&self, spec: ChildSessionSpec) -> Result<ChildSessionHandle, LoomError> {
        let n = self.0.fetch_add(1, Ordering::SeqCst) + 1;
        let prefix = spec.name.as_deref().unwrap_or("child");
        Ok(ChildSessionHandle {
            child_session_id: format!("{prefix}-{n}"),
            mode: spec.mode,
        })
    }
}

struct NestedRunner {
    runtime: Arc<SubagentRuntime>,
    launcher: Arc<SeqLauncher>,
    target_depth: usize,
    fan_out_at_depth_1: usize,
}

#[async_trait]
impl ChildAgentRunner for NestedRunner {
    async fn run_child(
        &self,
        spec: ChildRunSpec,
        cancel: CancellationToken,
        _progress: Option<SubagentProgress>,
    ) -> Result<ChildRunResult, LoomError> {
        if spec.depth >= self.target_depth {
            tokio::time::sleep(Duration::from_millis(15)).await;
            return Ok(ChildRunResult::new(format!("leaf-{}", spec.depth)));
        }
        let next_depth = spec.depth + 1;
        let def = SubagentDefinition::named("worker").with_max_turns(5);
        if spec.depth == 1 && self.fan_out_at_depth_1 > 1 {
            let mut handles = Vec::new();
            for i in 0..self.fan_out_at_depth_1 {
                let rt = self.runtime.clone();
                let launcher = self.launcher.clone();
                let runner = Arc::new(NestedRunner {
                    runtime: rt.clone(),
                    launcher: launcher.clone(),
                    target_depth: self.target_depth,
                    fan_out_at_depth_1: 1,
                });
                let child_spec =
                    ChildSessionSpec::new(&spec.child_session_id, ChildSessionMode::Fresh)
                        .with_name(format!("g{i}"))
                        .with_definition(def.clone())
                        .with_depth(next_depth);
                let c = cancel.clone();
                let d = def.clone();
                handles.push(tokio::spawn(async move {
                    rt.delegate_with_definition(
                        ChildExecution::new(launcher.as_ref(), runner.as_ref()),
                        child_spec,
                        "subtask",
                        ChildTarget::new(&d, next_depth),
                        c,
                        ForegroundCallbacks::default(),
                    )
                    .await
                }));
            }
            for h in handles {
                let res = h.await.unwrap()?;
                assert!(res.result.final_text.contains("leaf-"));
            }
            return Ok(ChildRunResult::new(format!("fanout-{}", spec.depth)));
        }
        let child_spec = ChildSessionSpec::new(&spec.child_session_id, ChildSessionMode::Fresh)
            .with_name(format!("d{next_depth}"))
            .with_definition(def.clone())
            .with_depth(next_depth);
        let outcome = self
            .runtime
            .delegate_with_definition(
                ChildExecution::new(self.launcher.as_ref(), self),
                child_spec,
                "nested",
                ChildTarget::new(&def, next_depth),
                cancel,
                ForegroundCallbacks::default(),
            )
            .await?;
        Ok(ChildRunResult::new(format!(
            "d{}->{}",
            spec.depth, outcome.result.final_text
        )))
    }
}

#[tokio::test]
async fn depth_5_foreground_chain_and_4x1_fanout_do_not_deadlock() {
    // 1. Depth-5 chain under max_concurrent = 4, max_depth = 10.
    let runtime = Arc::new(SubagentRuntime::new(
        SubagentLimits::new(4, 10).with_max_depth(10),
    ));
    let launcher = Arc::new(SeqLauncher::new());
    let runner = NestedRunner {
        runtime: runtime.clone(),
        launcher: launcher.clone(),
        target_depth: 5,
        fan_out_at_depth_1: 1,
    };
    let def = SubagentDefinition::named("worker").with_max_turns(5);
    let spec = ChildSessionSpec::new("root", ChildSessionMode::Fresh)
        .with_name("d1")
        .with_definition(def.clone())
        .with_depth(1);
    let outcome = tokio::time::timeout(
        Duration::from_secs(5),
        runtime.delegate_with_definition(
            ChildExecution::new(launcher.as_ref(), &runner),
            spec,
            "chain",
            ChildTarget::new(&def, 1),
            CancellationToken::new(),
            ForegroundCallbacks::default(),
        ),
    )
    .await
    .expect("depth-5 foreground chain must not deadlock")
    .unwrap();
    assert_eq!(outcome.result.final_text, "d1->d2->d3->d4->leaf-5");
    // Foreground children are tracked in the unified child table!
    let listed = runtime.list_children(Some("root"));
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].state, ChildState::Idle);
    assert_eq!(listed[0].phase, ChildPhase::Finished);

    // 2. 4 parallel depth-1 foreground children each spawning 1 foreground grandchild.
    let runtime = Arc::new(SubagentRuntime::new(
        SubagentLimits::new(4, 10).with_max_depth(10),
    ));
    let launcher = Arc::new(SeqLauncher::new());
    let mut tasks = Vec::new();
    for i in 0..4 {
        let rt = runtime.clone();
        let l = launcher.clone();
        tasks.push(tokio::spawn(async move {
            let r = NestedRunner {
                runtime: rt.clone(),
                launcher: l.clone(),
                target_depth: 2,
                fan_out_at_depth_1: 1,
            };
            let def = SubagentDefinition::named("worker");
            let spec = ChildSessionSpec::new("root", ChildSessionMode::Fresh)
                .with_name(format!("p{i}"))
                .with_definition(def.clone())
                .with_depth(1);
            rt.delegate_with_definition(
                ChildExecution::new(l.as_ref(), &r),
                spec,
                "fanout",
                ChildTarget::new(&def, 1),
                CancellationToken::new(),
                ForegroundCallbacks::default(),
            )
            .await
        }));
    }
    tokio::time::timeout(Duration::from_secs(5), async {
        for task in tasks {
            let outcome = task.await.unwrap().unwrap();
            assert_eq!(outcome.result.final_text, "d1->leaf-2");
        }
    })
    .await
    .expect("4x1 parallel foreground nesting must not deadlock");
}

#[tokio::test]
async fn lifecycle_running_idle_wake_killed_and_cleanup_hooks() {
    let runtime = Arc::new(SubagentRuntime::with_spawner(
        SubagentLimits::new(4, 10).with_max_depth(4),
        Arc::new(TokioSpawner),
    ));
    let approval_cleaned = Arc::new(Mutex::new(Vec::<String>::new()));
    let kill_cleaned = Arc::new(Mutex::new(Vec::<String>::new()));
    {
        let ac = approval_cleaned.clone();
        runtime
            .add_approval_cleanup_hook(Arc::new(move |id| ac.lock().unwrap().push(id.to_string())));
        let kc = kill_cleaned.clone();
        runtime.add_kill_cleanup_hook(Arc::new(move |id| kc.lock().unwrap().push(id.to_string())));
    }

    struct WakeRunner {
        resumed: AtomicUsize,
    }
    #[async_trait]
    impl ChildAgentRunner for WakeRunner {
        async fn run_child(
            &self,
            _spec: ChildRunSpec,
            _cancel: CancellationToken,
            _progress: Option<SubagentProgress>,
        ) -> Result<ChildRunResult, LoomError> {
            Ok(ChildRunResult::new("initial done"))
        }
        async fn resume_child(
            &self,
            spec: ChildRunSpec,
            _cancel: CancellationToken,
            _progress: Option<SubagentProgress>,
        ) -> Result<ChildRunResult, LoomError> {
            self.resumed.fetch_add(1, Ordering::SeqCst);
            Ok(ChildRunResult::new(format!("woke: {}", spec.prompt)))
        }
    }

    let runner = Arc::new(WakeRunner {
        resumed: AtomicUsize::new(0),
    });
    let launcher = Arc::new(SeqLauncher::new());
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let sink = Arc::new(move |n| {
        let _ = tx.send(n);
    });
    let mut reg = SubagentRegistry::new();
    reg.register(SubagentDefinition::named("worker")).unwrap();
    let host =
        RuntimeSubagentToolHost::new(runtime.clone(), launcher, runner.clone(), reg, "root", sink);

    let spec = ChildSessionSpec::new("root", ChildSessionMode::Fresh)
        .with_definition(SubagentDefinition::named("worker"))
        .with_depth(1);
    let handle = host.delegate_background(spec, "start", None).await.unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .unwrap()
        .unwrap();
    let status = runtime.child_status(&handle.child_session_id).unwrap();
    assert_eq!(status.state, ChildState::Idle);
    assert_eq!(status.phase, ChildPhase::Finished);

    // Authorized message auto-wakes an Idle child.
    let outcome = host
        .send_message("root", &handle.child_session_id, "follow up", false)
        .await
        .unwrap();
    assert_eq!(outcome, SendInputOutcome::Resumed);
    let woke_note = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(woke_note.text, "woke: follow up");
    assert_eq!(runner.resumed.load(Ordering::SeqCst), 1);

    // Kill permanently terminates and fires both approval and kill cleanups.
    let killed = host
        .stop_subtree_with_mode("root", &handle.child_session_id, StopMode::Kill)
        .await
        .unwrap();
    assert_eq!(killed, vec![handle.child_session_id.clone()]);
    assert_eq!(
        runtime
            .child_status(&handle.child_session_id)
            .unwrap()
            .state,
        ChildState::Killed
    );
    assert_eq!(
        *approval_cleaned.lock().unwrap(),
        vec![handle.child_session_id.clone()]
    );
    assert_eq!(
        *kill_cleaned.lock().unwrap(),
        vec![handle.child_session_id.clone()]
    );

    // Killed rejects message, resume, and model switch with session_killed.
    let msg_err = host
        .send_message("root", &handle.child_session_id, "nope", false)
        .await
        .unwrap_err();
    assert_eq!(msg_err.kind, ErrorKind::InvalidRequest);
    assert_eq!(msg_err.details.unwrap()["reason"], "session_killed");

    struct DummyProvider;
    impl ModelProvider for DummyProvider {
        fn name(&self) -> &str {
            "dummy"
        }
        fn stream(&self, _req: ModelRequest) -> loom_core::ModelStream {
            Box::pin(futures::stream::empty())
        }
    }
    let switch_err = runtime
        .request_model_switch(
            "root",
            &handle.child_session_id,
            PendingModelSwitch::new(Arc::new(DummyProvider), "m2", ModelParams::default()),
        )
        .unwrap_err();
    assert_eq!(switch_err.kind, ErrorKind::InvalidRequest);
    assert_eq!(switch_err.details.unwrap()["reason"], "session_killed");

    runtime.shutdown();
}

#[tokio::test]
async fn interrupt_vs_kill_cleanup_semantics() {
    let runtime = Arc::new(SubagentRuntime::with_spawner(
        SubagentLimits::new(2, 5).with_max_depth(2),
        Arc::new(TokioSpawner),
    ));
    let approval_cleaned = Arc::new(Mutex::new(Vec::<String>::new()));
    let kill_cleaned = Arc::new(Mutex::new(Vec::<String>::new()));
    {
        let ac = approval_cleaned.clone();
        runtime
            .add_approval_cleanup_hook(Arc::new(move |id| ac.lock().unwrap().push(id.to_string())));
        let kc = kill_cleaned.clone();
        runtime.add_kill_cleanup_hook(Arc::new(move |id| kc.lock().unwrap().push(id.to_string())));
    }

    struct BlockingRunner;
    #[async_trait]
    impl ChildAgentRunner for BlockingRunner {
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

    let launcher = Arc::new(SeqLauncher::new());
    let handle = runtime
        .delegate_background(
            launcher,
            Arc::new(BlockingRunner),
            ChildSessionSpec::new("root", ChildSessionMode::Fresh),
            "block",
            ChildTarget::new(&SubagentDefinition::named("worker"), 1),
            BackgroundCallbacks::new(Arc::new(|_| {})),
        )
        .await
        .unwrap();

    runtime
        .stop_subtree_with_mode(&handle.child_session_id, StopMode::Interrupt)
        .unwrap();
    assert_eq!(
        runtime
            .child_status(&handle.child_session_id)
            .unwrap()
            .state,
        ChildState::Interrupted
    );
    assert_eq!(
        *approval_cleaned.lock().unwrap(),
        vec![handle.child_session_id.clone()]
    );
    assert!(
        kill_cleaned.lock().unwrap().is_empty(),
        "interrupt must not run kill/worktree cleanup"
    );

    runtime
        .stop_subtree_with_mode(&handle.child_session_id, StopMode::Kill)
        .unwrap();
    assert_eq!(
        runtime
            .child_status(&handle.child_session_id)
            .unwrap()
            .state,
        ChildState::Killed
    );
    assert_eq!(*kill_cleaned.lock().unwrap(), vec![handle.child_session_id]);
    runtime.shutdown();
}

#[tokio::test]
async fn quota_exhausted_pauses_distinct_from_rollout_budget_and_wakes_on_model_switch() {
    let runtime = Arc::new(SubagentRuntime::with_spawner(
        SubagentLimits::new(2, 5).with_max_depth(2),
        Arc::new(TokioSpawner),
    ));
    struct QuotaRunner {
        fail_with_budget: bool,
    }
    #[async_trait]
    impl ChildAgentRunner for QuotaRunner {
        async fn run_child(
            &self,
            _spec: ChildRunSpec,
            _cancel: CancellationToken,
            _progress: Option<SubagentProgress>,
        ) -> Result<ChildRunResult, LoomError> {
            if self.fail_with_budget {
                let budget = RolloutBudget::new(RolloutBudgetConfig::new(1, true)).unwrap();
                budget.record_units(10.0);
                budget.check_exhausted()?;
                unreachable!()
            }
            Err(LoomError::new(
                ErrorKind::QuotaExhausted,
                "credit balance is too low",
            ))
        }
        async fn resume_child(
            &self,
            _spec: ChildRunSpec,
            _cancel: CancellationToken,
            _progress: Option<SubagentProgress>,
        ) -> Result<ChildRunResult, LoomError> {
            Ok(ChildRunResult::new("resumed on new model"))
        }
    }

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let sink = Arc::new(move |n| {
        let _ = tx.send(n);
    });
    let launcher = Arc::new(SeqLauncher::new());

    let h_quota = runtime
        .delegate_background(
            launcher.clone(),
            Arc::new(QuotaRunner {
                fail_with_budget: false,
            }),
            ChildSessionSpec::new("root", ChildSessionMode::Fresh).with_name("quota"),
            "go",
            ChildTarget::new(&SubagentDefinition::named("worker"), 1),
            BackgroundCallbacks::new(sink.clone()),
        )
        .await
        .unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        runtime
            .child_status(&h_quota.child_session_id)
            .unwrap()
            .state,
        ChildState::Paused {
            reason: PauseReason::QuotaExhausted
        }
    );

    let h_budget = runtime
        .delegate_background(
            launcher,
            Arc::new(QuotaRunner {
                fail_with_budget: true,
            }),
            ChildSessionSpec::new("root", ChildSessionMode::Fresh).with_name("budget"),
            "go",
            ChildTarget::new(&SubagentDefinition::named("worker"), 1),
            BackgroundCallbacks::new(sink),
        )
        .await
        .unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        runtime
            .child_status(&h_budget.child_session_id)
            .unwrap()
            .state,
        ChildState::Failed,
        "local RolloutBudget exhaustion must not enter Paused(QuotaExhausted)"
    );

    // Model switch wakes quota-paused child and invokes on_applied once.
    struct DummyProvider;
    impl ModelProvider for DummyProvider {
        fn name(&self) -> &str {
            "backup"
        }
        fn stream(&self, _req: ModelRequest) -> loom_core::ModelStream {
            Box::pin(futures::stream::empty())
        }
    }
    let applied_count = Arc::new(AtomicUsize::new(0));
    let ac = applied_count.clone();
    let outcome = runtime
        .request_model_switch(
            "root",
            &h_quota.child_session_id,
            PendingModelSwitch::new(
                Arc::new(DummyProvider),
                "backup-model",
                ModelParams::default(),
            )
            .with_on_applied(Arc::new(move |model| {
                assert_eq!(model, "backup-model");
                ac.fetch_add(1, Ordering::SeqCst);
            })),
        )
        .unwrap();
    assert_eq!(outcome, ModelSwitchOutcome::AppliedAndWoke);
    let woke = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(woke.text, "resumed on new model");
    assert_eq!(applied_count.load(Ordering::SeqCst), 1);
    assert_eq!(
        runtime
            .child_status(&h_quota.child_session_id)
            .unwrap()
            .state,
        ChildState::Idle
    );
    runtime.shutdown();
}

#[tokio::test]
async fn gate_hooks_narrow_reject_widening_isolate_panics_and_gate_resume() {
    struct StaticGate {
        spawn: SpawnGateDecision,
        resume: ResumeGateDecision,
        panic_spawn: bool,
    }
    #[async_trait]
    impl SubagentGateHook for StaticGate {
        async fn before_spawn(
            &self,
            _spec: &ChildSessionSpec,
            _def: &SubagentDefinition,
            _prompt: &str,
            _cancel: &CancellationToken,
        ) -> Result<SpawnGateDecision, LoomError> {
            if self.panic_spawn {
                panic!("boom");
            }
            Ok(self.spawn.clone())
        }
        async fn before_resume(
            &self,
            _id: &str,
            _spec: &ChildSessionSpec,
            _text: &str,
            _cancel: &CancellationToken,
        ) -> Result<ResumeGateDecision, LoomError> {
            Ok(self.resume.clone())
        }
    }

    struct EchoRunner;
    #[async_trait]
    impl ChildAgentRunner for EchoRunner {
        async fn run_child(
            &self,
            spec: ChildRunSpec,
            _cancel: CancellationToken,
            _progress: Option<SubagentProgress>,
        ) -> Result<ChildRunResult, LoomError> {
            Ok(ChildRunResult::new(format!(
                "max_turns={} ro={}",
                spec.max_turns, spec.definition.read_only
            )))
        }
    }

    // 1. Narrowing patch succeeds and constrains max_turns & read_only.
    let rt = SubagentRuntime::new(SubagentLimits::new(2, 10));
    rt.add_gate_hook(Arc::new(StaticGate {
        spawn: SpawnGateDecision::Narrow(SubagentSpawnPatch {
            read_only: Some(true),
            max_turns: Some(3),
            ..SubagentSpawnPatch::default()
        }),
        resume: ResumeGateDecision::Allow,
        panic_spawn: false,
    }));
    let out = rt
        .delegate_with_definition(
            ChildExecution::new(&SeqLauncher::new(), &EchoRunner),
            ChildSessionSpec::new("root", ChildSessionMode::Fresh),
            "work",
            ChildTarget::new(&SubagentDefinition::named("worker").with_max_turns(8), 1),
            CancellationToken::new(),
            ForegroundCallbacks::default(),
        )
        .await
        .unwrap();
    assert_eq!(out.result.final_text, "max_turns=3 ro=true");

    // 2. Widening patch fails closed with Permission.
    let rt = SubagentRuntime::new(SubagentLimits::new(2, 10));
    rt.add_gate_hook(Arc::new(StaticGate {
        spawn: SpawnGateDecision::Narrow(SubagentSpawnPatch {
            max_turns: Some(20),
            ..SubagentSpawnPatch::default()
        }),
        resume: ResumeGateDecision::Allow,
        panic_spawn: false,
    }));
    let err = rt
        .delegate_with_definition(
            ChildExecution::new(&SeqLauncher::new(), &EchoRunner),
            ChildSessionSpec::new("root", ChildSessionMode::Fresh),
            "work",
            ChildTarget::new(&SubagentDefinition::named("worker").with_max_turns(5), 1),
            CancellationToken::new(),
            ForegroundCallbacks::default(),
        )
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Permission);

    // 3. Panicking gate hook fails closed with Permission.
    let rt = SubagentRuntime::new(SubagentLimits::new(2, 10));
    rt.add_gate_hook(Arc::new(StaticGate {
        spawn: SpawnGateDecision::Allow,
        resume: ResumeGateDecision::Allow,
        panic_spawn: true,
    }));
    let err = rt
        .delegate(
            &SeqLauncher::new(),
            &EchoRunner,
            ChildSessionSpec::new("root", ChildSessionMode::Fresh),
            "work",
            CancellationToken::new(),
            ForegroundCallbacks::default(),
        )
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Permission);

    // 4. before_resume denial blocks waking an idle child.
    let rt = Arc::new(SubagentRuntime::with_spawner(
        SubagentLimits::new(2, 5).with_max_depth(2),
        Arc::new(TokioSpawner),
    ));
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let handle = rt
        .delegate_background(
            Arc::new(SeqLauncher::new()),
            Arc::new(EchoRunner),
            ChildSessionSpec::new("root", ChildSessionMode::Fresh),
            "start",
            ChildTarget::new(&SubagentDefinition::named("worker"), 1),
            BackgroundCallbacks::new(Arc::new(move |n| {
                let _ = tx.send(n);
            })),
        )
        .await
        .unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .unwrap()
        .unwrap();
    rt.add_gate_hook(Arc::new(StaticGate {
        spawn: SpawnGateDecision::Allow,
        resume: ResumeGateDecision::Deny("paused by policy".into()),
        panic_spawn: false,
    }));
    let err = rt.send_input(&handle.child_session_id, "wake").unwrap_err();
    assert_eq!(err.kind, ErrorKind::Permission);
    assert!(err.message.contains("paused by policy"));
    rt.shutdown();
}

#[tokio::test]
async fn confused_deputy_defense_and_cross_tree_denial() {
    let runtime = Arc::new(SubagentRuntime::with_spawner(
        SubagentLimits::new(4, 5).with_max_depth(2),
        Arc::new(TokioSpawner),
    ));
    struct HoldRunner;
    #[async_trait]
    impl ChildAgentRunner for HoldRunner {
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
    let launcher = Arc::new(SeqLauncher::new());
    let runner = Arc::new(HoldRunner);
    let ro_def = SubagentDefinition::named("reader")
        .with_read_only(true)
        .with_permission_mode(PermissionMode::new("default"));
    let rw_def = SubagentDefinition::named("writer")
        .with_read_only(false)
        .with_permission_mode(PermissionMode::new("default"));
    let rw2_def = SubagentDefinition::named("writer2")
        .with_read_only(false)
        .with_permission_mode(PermissionMode::new("default"));
    let other_def = SubagentDefinition::named("other-tree")
        .with_read_only(false)
        .with_permission_mode(PermissionMode::new("default"));

    let ro = runtime
        .delegate_background(
            launcher.clone(),
            runner.clone(),
            ChildSessionSpec::new("root-a", ChildSessionMode::Fresh).with_name("ro"),
            "go",
            ChildTarget::new(&ro_def, 1),
            BackgroundCallbacks::new(Arc::new(|_| {})),
        )
        .await
        .unwrap();
    let rw = runtime
        .delegate_background(
            launcher.clone(),
            runner.clone(),
            ChildSessionSpec::new("root-a", ChildSessionMode::Fresh).with_name("rw"),
            "go",
            ChildTarget::new(&rw_def, 1),
            BackgroundCallbacks::new(Arc::new(|_| {})),
        )
        .await
        .unwrap();
    let rw2 = runtime
        .delegate_background(
            launcher.clone(),
            runner.clone(),
            ChildSessionSpec::new("root-a", ChildSessionMode::Fresh).with_name("rw2"),
            "go",
            ChildTarget::new(&rw2_def, 1),
            BackgroundCallbacks::new(Arc::new(|_| {})),
        )
        .await
        .unwrap();
    let other = runtime
        .delegate_background(
            launcher,
            runner,
            ChildSessionSpec::new("root-b", ChildSessionMode::Fresh).with_name("other"),
            "go",
            ChildTarget::new(&other_def, 1),
            BackgroundCallbacks::new(Arc::new(|_| {})),
        )
        .await
        .unwrap();

    // Without grant, peers cannot message each other.
    assert_eq!(
        runtime
            .authorize_message(&rw.child_session_id, &rw2.child_session_id)
            .unwrap_err()
            .kind,
        ErrorKind::Permission
    );
    // Grant ro -> rw: MUST STILL fail capability dominance!
    runtime
        .grant_peer_messaging("root-a", &ro.child_session_id, &rw.child_session_id)
        .unwrap();
    assert_eq!(
        runtime
            .authorize_message(&ro.child_session_id, &rw.child_session_id)
            .unwrap_err()
            .kind,
        ErrorKind::Permission
    );
    // Direct child -> parent reply stays allowed even for read-only child.
    assert!(
        runtime
            .authorize_message(&ro.child_session_id, "root-a")
            .is_ok()
    );

    // Equal-privilege peer grant succeeds.
    runtime
        .grant_peer_messaging("root-a", &rw.child_session_id, &rw2.child_session_id)
        .unwrap();
    assert!(
        runtime
            .authorize_message(&rw.child_session_id, &rw2.child_session_id)
            .is_ok()
    );

    // Cross-tree grant and unknown target fail closed.
    assert_eq!(
        runtime
            .grant_peer_messaging("root-a", &rw.child_session_id, &other.child_session_id)
            .unwrap_err()
            .kind,
        ErrorKind::Permission
    );
    assert_eq!(
        runtime
            .authorize_message(&rw.child_session_id, "unknown-id")
            .unwrap_err()
            .kind,
        ErrorKind::Permission
    );

    runtime.shutdown();
}

#[test]
fn mid_run_model_switch_and_narrowed_approval_guard() {
    struct ProviderA;
    impl ModelProvider for ProviderA {
        fn name(&self) -> &str {
            "a"
        }
        fn stream(&self, _req: ModelRequest) -> loom_core::ModelStream {
            Box::pin(futures::stream::iter(vec![ModelEvent::Message(
                Message::assistant(vec![ContentBlock::tool_call("c1", "switch", json!({}))]),
            )]))
        }
    }
    struct ProviderB(Arc<AtomicBool>);
    impl ModelProvider for ProviderB {
        fn name(&self) -> &str {
            "b"
        }
        fn stream(&self, req: ModelRequest) -> loom_core::ModelStream {
            assert_eq!(req.model, "model-b");
            self.0.store(true, Ordering::SeqCst);
            Box::pin(futures::stream::iter(vec![ModelEvent::Message(
                Message::assistant(vec![ContentBlock::text("ok")]),
            )]))
        }
    }
    struct SwitchTool {
        slot: ModelSwitchSlot,
        b: Arc<dyn ModelProvider>,
        tool_done: Arc<AtomicBool>,
    }
    #[async_trait]
    impl Tool for SwitchTool {
        fn name(&self) -> &str {
            "switch"
        }
        fn description(&self) -> &str {
            "switch"
        }
        fn parameters(&self) -> Value {
            json!({"type": "object"})
        }
        fn execution_mode(&self) -> ExecutionMode {
            ExecutionMode::Sequential
        }
        async fn execute(&self, _args: Value, _ctx: ToolContext) -> ToolResult {
            self.slot.request_switch(PendingModelSwitch::new(
                self.b.clone(),
                "model-b",
                ModelParams::default(),
            ));
            self.tool_done.store(true, Ordering::SeqCst);
            ToolResult::text("switched")
        }
    }

    let tool_done = Arc::new(AtomicBool::new(false));
    let called_b = Arc::new(AtomicBool::new(false));
    let slot = ModelSwitchSlot::new();
    let agent = Agent::builder(Arc::new(ProviderA), "model-a")
        .model_switch(slot.clone())
        .tool(Arc::new(SwitchTool {
            slot,
            b: Arc::new(ProviderB(called_b.clone())),
            tool_done: tool_done.clone(),
        }))
        .build();
    let (mut run, _) = agent.start(vec![], "go", CancellationToken::new()).unwrap();
    let events: Vec<AgentEvent> =
        futures::executor::block_on(async { run.by_ref().collect().await });
    assert!(tool_done.load(Ordering::SeqCst));
    assert!(called_b.load(Ordering::SeqCst));
    assert!(matches!(events.last(), Some(AgentEvent::AgentEnd { .. })));

    struct NoopBroker;
    #[async_trait]
    impl loom_core::PermissionBroker for NoopBroker {
        async fn request_approval(
            &self,
            _req: &loom_core::PermissionRequest,
        ) -> loom_core::PermissionDecision {
            loom_core::PermissionDecision::allow()
        }
    }
    let guard = NarrowedChildApprovalGuard::new("child-42", Arc::new(NoopBroker));
    let sanitized = guard.sanitize_outcome(ConfirmationOutcome::Approved {
        grant_id: None,
        scope: GrantScope::Persistent {
            rule: "Bash(*)".into(),
            destination: "user".into(),
        },
    });
    assert!(matches!(
        sanitized,
        ConfirmationOutcome::Approved {
            scope: GrantScope::Once,
            ..
        }
    ));
}
