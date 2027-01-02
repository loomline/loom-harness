use std::fs;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use loom_core::cancellation::CancellationToken;
use loom_core::error::{ErrorKind, LoomError};
use loom_script::{
    LuaWorkflowRunner, WorkflowDiagnosticSeverity, WorkflowDiscoveryConfig, WorkflowRunRequest,
    WorkflowSource, discover_workflows,
};
use loom_subagent::{
    ChildReturnEnvelope, ParallelOptions, ParallelResult, PipelineOptions, PipelineResult,
    PipelineStage, WorkflowExecutor, WorkflowItemOutcome, WorkflowTaskSpec,
};
use serde_json::json;
use tempfile::tempdir;
use tokio::sync::Barrier;

struct TestExecutor {
    active: AtomicUsize,
    max_active: AtomicUsize,
    barrier: Option<Arc<Barrier>>,
    saw_cancel: Arc<AtomicBool>,
}

impl TestExecutor {
    fn new() -> Self {
        Self {
            active: AtomicUsize::new(0),
            max_active: AtomicUsize::new(0),
            barrier: None,
            saw_cancel: Arc::new(AtomicBool::new(false)),
        }
    }

    fn with_barrier(barrier: Arc<Barrier>) -> Self {
        Self {
            active: AtomicUsize::new(0),
            max_active: AtomicUsize::new(0),
            barrier: Some(barrier),
            saw_cancel: Arc::new(AtomicBool::new(false)),
        }
    }
}

#[async_trait]
impl WorkflowExecutor for TestExecutor {
    async fn run_parallel(
        &self,
        _parent_session_id: &str,
        _depth: usize,
        tasks: Vec<WorkflowTaskSpec>,
        options: ParallelOptions,
        cancel: CancellationToken,
    ) -> Result<ParallelResult, LoomError> {
        let group_cancel = cancel.child_token();
        let futs = tasks.into_iter().enumerate().map(|(index, task)| {
            let task_cancel = group_cancel.child_token();
            let group_cancel = group_cancel.clone();
            async move {
                let cur = self.active.fetch_add(1, Ordering::SeqCst) + 1;
                self.max_active.fetch_max(cur, Ordering::SeqCst);

                let outcome = if task.prompt.starts_with("fail:") {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    if options.fail_fast {
                        group_cancel.cancel();
                    }
                    WorkflowItemOutcome {
                        id: task.id,
                        index,
                        subagent: task.subagent,
                        ok: false,
                        child_session_id: None,
                        output: None,
                        envelope: None,
                        error: Some(LoomError::new(ErrorKind::ToolError, task.prompt)),
                    }
                } else if task.prompt.starts_with("wait:") {
                    task_cancel.cancelled().await;
                    self.saw_cancel.store(true, Ordering::SeqCst);
                    WorkflowItemOutcome {
                        id: task.id,
                        index,
                        subagent: task.subagent,
                        ok: false,
                        child_session_id: None,
                        output: None,
                        envelope: None,
                        error: Some(LoomError::new(ErrorKind::Cancelled, "cancelled")),
                    }
                } else {
                    if let Some(barrier) = &self.barrier {
                        barrier.wait().await;
                    }
                    let output = format!("{}::{}", task.subagent, task.prompt);
                    let envelope =
                        ChildReturnEnvelope::new(format!("child-{index}"), output.clone())
                            .with_definition(&task.subagent);
                    WorkflowItemOutcome {
                        id: task.id,
                        index,
                        subagent: task.subagent,
                        ok: true,
                        child_session_id: Some(format!("child-{index}")),
                        output: Some(output),
                        envelope: Some(envelope),
                        error: None,
                    }
                };

                self.active.fetch_sub(1, Ordering::SeqCst);
                outcome
            }
        });

        let items = futures::future::join_all(futs).await;
        let all_succeeded = items.iter().all(|i| i.ok);
        Ok(ParallelResult {
            items,
            all_succeeded,
            cancelled: cancel.is_cancelled(),
        })
    }

    async fn run_pipeline(
        &self,
        parent_session_id: &str,
        depth: usize,
        stages: Vec<PipelineStage>,
        options: PipelineOptions,
        cancel: CancellationToken,
    ) -> Result<PipelineResult, LoomError> {
        let mut out = Vec::new();
        for stage in stages {
            let (tasks, opts) = match stage {
                PipelineStage::Single(task) => (vec![task], ParallelOptions::default()),
                PipelineStage::Parallel { tasks, options } => (tasks, options),
            };
            let res = self
                .run_parallel(parent_session_id, depth, tasks, opts, cancel.clone())
                .await?;
            let ok = res.all_succeeded;
            out.push(res);
            if options.fail_fast && !ok {
                return Ok(PipelineResult {
                    stages: out,
                    completed: false,
                    cancelled: cancel.is_cancelled(),
                });
            }
        }
        Ok(PipelineResult {
            stages: out,
            completed: true,
            cancelled: cancel.is_cancelled(),
        })
    }
}

#[test]
fn lazy_discovery_does_not_execute_lua_and_enforces_trust_and_precedence() {
    let dir = tempdir().unwrap();
    let pkg_dir = dir.path().join("pkg");
    let global_dir = dir.path().join("global");
    let ws_dir = dir.path().join("workspace");
    fs::create_dir_all(&pkg_dir).unwrap();
    fs::create_dir_all(&global_dir).unwrap();
    fs::create_dir_all(&ws_dir).unwrap();

    // Must never execute during discovery.
    fs::write(
        global_dir.join("explosive.lua"),
        r#"-- @name explosive
-- @description must not run at discovery time
-- @timeout_ms 120000
error("must not execute at discovery")
"#,
    )
    .unwrap();

    // Shared name overridden across Package -> Global -> Workspace.
    fs::write(
        pkg_dir.join("shared.lua"),
        "-- @name shared\n-- @description from package\nreturn 'pkg'\n",
    )
    .unwrap();
    fs::write(
        global_dir.join("shared.lua"),
        "-- @name shared\n-- @description from global\nreturn 'global'\n",
    )
    .unwrap();
    fs::write(
        ws_dir.join("shared.lua"),
        "-- @name shared\n-- @description from workspace\nreturn 'ws'\n",
    )
    .unwrap();
    fs::write(
        ws_dir.join("manifest_wf.lua"),
        "error('never run during discovery')\n",
    )
    .unwrap();
    fs::write(
        ws_dir.join("workflows.json"),
        serde_json::to_string_pretty(&json!([
            {
                "name": "manifest-flow",
                "description": "from manifest",
                "entry": "manifest_wf.lua",
                "timeout_ms": 90000,
                "parameters": { "type": "object" }
            },
            {
                "name": "bad-*",
                "description": "wildcard forbidden",
                "entry": "manifest_wf.lua"
            },
            {
                "name": "escape-entry",
                "description": "escape forbidden",
                "entry": "../global/explosive.lua"
            }
        ]))
        .unwrap(),
    )
    .unwrap();

    // Untrusted workspace: workspace workflows are ignored with Ignored diagnostic.
    let untrusted = discover_workflows(&WorkflowDiscoveryConfig {
        workspace_dirs: vec![ws_dir.clone()],
        global_dirs: vec![global_dir.clone()],
        package_entries: vec![("demo-pkg".to_string(), pkg_dir.clone())],
        trust_project: false,
        repo_root: Some(dir.path().to_path_buf()),
    });
    let explosive = untrusted.find("explosive").expect("explosive discovered");
    assert_eq!(explosive.description, "must not run at discovery time");
    assert_eq!(explosive.timeout_ms, Some(120_000));
    let shared_untrusted = untrusted.find("shared").expect("shared discovered");
    assert_eq!(shared_untrusted.source, WorkflowSource::Global);
    assert!(untrusted.find("manifest-flow").is_none());
    assert!(
        untrusted
            .diagnostics
            .iter()
            .any(|d| d.severity == WorkflowDiagnosticSeverity::Ignored
                && d.name.as_deref() == Some("manifest-flow"))
    );
    assert!(
        untrusted
            .diagnostics
            .iter()
            .any(|d| d.severity == WorkflowDiagnosticSeverity::Error
                && d.name.as_deref() == Some("bad-*"))
    );

    // Trusted workspace overrides global and package.
    let trusted = discover_workflows(&WorkflowDiscoveryConfig {
        workspace_dirs: vec![ws_dir],
        global_dirs: vec![global_dir],
        package_entries: vec![("demo-pkg".to_string(), pkg_dir)],
        trust_project: true,
        repo_root: Some(dir.path().to_path_buf()),
    });
    let shared_trusted = trusted.find("shared").expect("shared discovered");
    assert_eq!(shared_trusted.source, WorkflowSource::Workspace);
    assert_eq!(shared_trusted.description, "from workspace");
    let manifest_wf = trusted.find("manifest-flow").expect("manifest workflow");
    assert_eq!(manifest_wf.timeout_ms, Some(90_000));
    assert_eq!(manifest_wf.source, WorkflowSource::Workspace);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn runner_parallel_runs_concurrently_on_host_runtime_and_preserves_order() {
    let barrier = Arc::new(Barrier::new(3));
    let executor = Arc::new(TestExecutor::with_barrier(barrier));
    let runner = LuaWorkflowRunner::new();

    let script = r#"
        local encoded = loom.json.encode({ target = workflow.input.target })
        local decoded = loom.json.decode(encoded)
        local res = loom.parallel({
            { id = "a", subagent = "worker", prompt = "one-" .. decoded.target },
            { id = "b", subagent = "worker", prompt = "two-" .. decoded.target },
            { id = "c", subagent = "worker", prompt = "three-" .. decoded.target },
        })
        return {
            all_succeeded = res.all_succeeded,
            order = { res.items[1].id, res.items[2].id, res.items[3].id },
            outputs = { res.items[1].output, res.items[2].output, res.items[3].output },
            envelope_def = res.items[1].envelope.definition,
            sandbox_clean = (io == nil and os == nil and package == nil and debug == nil and loadfile == nil and dofile == nil),
        }
    "#;

    let result = runner
        .run(
            executor.clone(),
            WorkflowRunRequest::inline("fanout", script, "parent-session")
                .with_input(json!({ "target": "alpha" })),
        )
        .await
        .expect("workflow succeeds");

    assert_eq!(executor.max_active.load(Ordering::SeqCst), 3);
    assert_eq!(result.stage_results.len(), 1);
    assert_eq!(result.output["all_succeeded"], true);
    assert_eq!(result.output["order"], json!(["a", "b", "c"]));
    assert_eq!(
        result.output["outputs"],
        json!([
            "worker::one-alpha",
            "worker::two-alpha",
            "worker::three-alpha"
        ])
    );
    assert_eq!(result.output["envelope_def"], "worker");
    assert_eq!(result.output["sandbox_clean"], true);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn runner_parallel_non_fail_fast_vs_fail_fast_and_caller_cancel() {
    let executor = Arc::new(TestExecutor::new());
    let runner = LuaWorkflowRunner::new();

    // Default fail_fast = false keeps sibling output.
    let non_ff = runner
        .run(
            executor.clone(),
            WorkflowRunRequest::inline(
                "non-ff",
                r#"
                return loom.parallel({
                    { id = "bad", subagent = "worker", prompt = "fail:boom" },
                    { id = "good", subagent = "worker", prompt = "ok" },
                })
                "#,
                "parent",
            ),
        )
        .await
        .expect("non-fail-fast completes");
    assert_eq!(non_ff.output["all_succeeded"], false);
    assert_eq!(non_ff.output["items"][0]["ok"], false);
    assert_eq!(non_ff.output["items"][1]["ok"], true);
    assert_eq!(non_ff.output["items"][1]["output"], "worker::ok");

    // fail_fast = true cancels waiting sibling.
    let ff_exec = Arc::new(TestExecutor::new());
    let ff = runner
        .run(
            ff_exec.clone(),
            WorkflowRunRequest::inline(
                "ff",
                r#"
                return loom.parallel({
                    { id = "bad", subagent = "worker", prompt = "fail:early" },
                    { id = "wait", subagent = "worker", prompt = "wait:sibling" },
                }, { fail_fast = true })
                "#,
                "parent",
            ),
        )
        .await
        .expect("fail_fast completes");
    assert!(ff_exec.saw_cancel.load(Ordering::SeqCst));
    assert_eq!(ff.output["all_succeeded"], false);
    assert_eq!(ff.output["items"][1]["error"]["kind"], "cancelled");

    // Caller cancel cascades into workflow execution.
    let cancel_exec = Arc::new(TestExecutor::new());
    let cancel_exec_task = Arc::clone(&cancel_exec);
    let cancel = CancellationToken::new();
    let cancel_clone = cancel.clone();
    let task = tokio::spawn(async move {
        runner
            .run(
                cancel_exec_task,
                WorkflowRunRequest::inline(
                    "cancelled",
                    r#"
                    return loom.parallel({
                        { id = "wait", subagent = "worker", prompt = "wait:caller" },
                    })
                    "#,
                    "parent",
                )
                .with_cancel(cancel_clone),
            )
            .await
    });
    tokio::time::sleep(Duration::from_millis(30)).await;
    cancel.cancel();
    let err = tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .expect("joins promptly")
        .expect("task ok")
        .expect_err("caller cancel returns Cancelled error");
    assert_eq!(err.kind, ErrorKind::Cancelled);
    assert!(cancel_exec.saw_cancel.load(Ordering::SeqCst));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn runner_pipeline_mixes_tasks_parallel_and_lua_branching_functions() {
    let executor = Arc::new(TestExecutor::new());
    let runner = LuaWorkflowRunner::new();

    let script = r#"
        local pipe = loom.pipeline({
            { id = "impl", subagent = "coder", prompt = "implement " .. workflow.input.feature },
            {
                parallel = {
                    { id = "rev-a", subagent = "reviewer", prompt = "review style" },
                    { id = "rev-b", subagent = "reviewer", prompt = "review tests" },
                },
            },
            function(prev, ctx)
                if ctx.input.needs_fix then
                    return { id = "fix", subagent = "coder", prompt = "fix " .. prev.items[1].output }
                end
                return nil
            end,
            function(prev, ctx)
                return { summary = "verified", prev_ok = prev.all_succeeded, stage = ctx.stage_index }
            end,
        })
        return pipe
    "#;

    let with_fix = runner
        .run(
            executor.clone(),
            WorkflowRunRequest::inline("boost", script, "parent")
                .with_input(json!({ "feature": "auth", "needs_fix": true })),
        )
        .await
        .expect("pipeline with fix succeeds");
    assert_eq!(with_fix.output["completed"], true);
    assert_eq!(with_fix.stage_results.len(), 3);
    assert_eq!(with_fix.output["stages"][2]["items"][0]["id"], "fix");
    assert_eq!(with_fix.output["output"]["summary"], "verified");

    let skipped_fix = runner
        .run(
            executor,
            WorkflowRunRequest::inline("boost", script, "parent")
                .with_input(json!({ "feature": "auth", "needs_fix": false })),
        )
        .await
        .expect("pipeline skipping fix succeeds");
    assert_eq!(skipped_fix.output["completed"], true);
    assert_eq!(skipped_fix.stage_results.len(), 2);
    assert_eq!(skipped_fix.output["output"]["prev_ok"], true);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn runner_timeout_terminates_pure_lua_infinite_loop() {
    let executor = Arc::new(TestExecutor::new());
    let runner = LuaWorkflowRunner::new();

    let err = runner
        .run(
            executor,
            WorkflowRunRequest::inline("spin", "while true do end", "parent").with_timeout_ms(80),
        )
        .await
        .expect_err("infinite loop times out");
    assert_eq!(err.kind, ErrorKind::Timeout);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn runner_pipeline_default_fail_fast_stops_on_first_failure() {
    let executor = Arc::new(TestExecutor::new());
    let runner = LuaWorkflowRunner::new();

    let res = runner
        .run(
            executor,
            WorkflowRunRequest::inline(
                "ff-pipe",
                r#"
                return loom.pipeline({
                    { id = "s1", subagent = "worker", prompt = "ok-1" },
                    { id = "s2", subagent = "worker", prompt = "fail:boom" },
                    { id = "s3", subagent = "worker", prompt = "ok-3" },
                })
                "#,
                "parent",
            ),
        )
        .await
        .expect("pipeline returns structured failure");
    assert_eq!(res.output["completed"], false);
    assert_eq!(res.stage_results.len(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn runner_loads_discovered_file_lazily_and_honors_descriptor_timeout() {
    let dir = tempdir().unwrap();
    let wf_path = dir.path().join("lazy.lua");
    fs::write(
        &wf_path,
        "-- @name lazy\n-- @description disk workflow\n-- @timeout_ms 60\nwhile true do end\n",
    )
    .unwrap();
    let report = discover_workflows(&WorkflowDiscoveryConfig {
        global_dirs: vec![dir.path().to_path_buf()],
        ..Default::default()
    });
    let desc = report.find("lazy").expect("discovered").clone();
    assert_eq!(desc.timeout_ms, Some(60));

    let runner = LuaWorkflowRunner::new();
    let err = runner
        .run(
            Arc::new(TestExecutor::new()),
            WorkflowRunRequest::new(desc, "parent"),
        )
        .await
        .expect_err("descriptor timeout triggers");
    assert_eq!(err.kind, ErrorKind::Timeout);
}

#[cfg(unix)]
#[test]
fn discovery_rejects_symlinks_escaping_root() {
    let outside = tempdir().unwrap();
    let outside_file = outside.path().join("secret.lua");
    fs::write(&outside_file, "-- @name secret\nreturn 1\n").unwrap();

    let ws = tempdir().unwrap();
    let link = ws.path().join("link.lua");
    std::os::unix::fs::symlink(&outside_file, &link).unwrap();

    let report = discover_workflows(&WorkflowDiscoveryConfig {
        workspace_dirs: vec![ws.path().to_path_buf()],
        trust_project: true,
        repo_root: Some(ws.path().to_path_buf()),
        ..Default::default()
    });
    assert!(report.workflows.is_empty());
    assert!(!report.diagnostics.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn runner_enforces_hardened_sandbox_without_coroutines_bytecode_or_unbounded_memory() {
    let executor = Arc::new(TestExecutor::new());
    let runner = LuaWorkflowRunner::new();

    let script = r#"
        local bc_fn, bc_err = load("\x1bLua\x54\x00")
        local mode_b_fn, mode_b_err = load("return 1", "x", "b")
        local mode_bt_fn, mode_bt_err = load("return 1", "x", "bt")
        local text_fn, text_err = load("return 2 + 2")
        local text_ok = text_fn ~= nil and text_fn() == 4
        local alloc_ok, alloc_err = pcall(string.rep, "a", 128 * 1024 * 1024)
        return {
            coroutine_nil = coroutine == nil,
            os_nil = os == nil,
            package_nil = package == nil,
            string_dump_nil = string.dump == nil,
            bytecode_blocked = bc_fn == nil and type(bc_err) == "string",
            mode_b_blocked = mode_b_fn == nil and type(mode_b_err) == "string",
            mode_bt_blocked = mode_bt_fn == nil and type(mode_bt_err) == "string",
            text_load_works = text_ok and text_err == nil,
            oversized_alloc_blocked = not alloc_ok and type(alloc_err) == "string",
        }
    "#;

    let result = runner
        .run(
            executor,
            WorkflowRunRequest::inline("sandbox-check", script, "parent-session"),
        )
        .await
        .expect("workflow probe succeeds");

    for key in [
        "coroutine_nil",
        "os_nil",
        "package_nil",
        "string_dump_nil",
        "bytecode_blocked",
        "mode_b_blocked",
        "mode_bt_blocked",
        "text_load_works",
        "oversized_alloc_blocked",
    ] {
        assert_eq!(
            result.output[key],
            json!(true),
            "expected {key} == true: {}",
            result.output
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn runner_cancel_terminates_pure_lua_infinite_loop() {
    let executor = Arc::new(TestExecutor::new());
    let runner = LuaWorkflowRunner::new();
    let cancel = CancellationToken::new();
    let trigger = cancel.clone();
    let task = tokio::spawn(async move {
        runner
            .run(
                executor,
                WorkflowRunRequest::inline("spin-cancel", "while true do end", "parent")
                    .with_cancel(cancel),
            )
            .await
    });
    tokio::time::sleep(Duration::from_millis(25)).await;
    trigger.cancel();
    let err = tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .expect("workflow must terminate promptly on cancel")
        .expect("join ok")
        .expect_err("cancelled workflow returns error");
    assert_eq!(err.kind, ErrorKind::Cancelled);
}
