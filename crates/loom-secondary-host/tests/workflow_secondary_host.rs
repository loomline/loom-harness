//! Secondary-host verification for `loom_subagent::WorkflowExecutor` and
//! `SubagentWorkflowExecutor` without `loom-coding-agent` or `loom-script`.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use loom_core::cancellation::CancellationToken;
use loom_core::error::{ErrorKind, LoomError};
use loom_subagent::{
    BackgroundHandle, ChildRunResult, ChildSessionSpec, ChildSummary, ParallelOptions,
    PipelineOptions, PipelineStage, SendInputOutcome, SubagentDefinition, SubagentOutcome,
    SubagentProgress, SubagentToolHost, SubagentWorkflowExecutor, WorkflowExecutor,
    WorkflowTaskSpec,
};

struct SecondaryWorkflowHost {
    sibling_cancelled: Arc<AtomicBool>,
}

#[async_trait]
impl SubagentToolHost for SecondaryWorkflowHost {
    fn definitions(&self) -> Vec<SubagentDefinition> {
        vec![SubagentDefinition::named("assistant")]
    }

    fn resolve_definition(&self, name: &str) -> Result<SubagentDefinition, LoomError> {
        if name == "assistant" {
            Ok(SubagentDefinition::named("assistant"))
        } else {
            Err(LoomError::new(
                ErrorKind::NotFound,
                format!("unknown definition `{name}`"),
            ))
        }
    }

    fn parent_session_id(&self) -> String {
        "secondary-parent".to_string()
    }

    async fn delegate_foreground(
        &self,
        spec: ChildSessionSpec,
        prompt: &str,
        cancel: CancellationToken,
        _progress: Option<SubagentProgress>,
    ) -> Result<SubagentOutcome, LoomError> {
        if prompt == "fail" {
            tokio::time::sleep(Duration::from_millis(10)).await;
            return Err(LoomError::new(ErrorKind::ToolError, "synthetic failure"));
        }
        if prompt == "slow" {
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(5)) => {}
                _ = cancel.cancelled() => {
                    self.sibling_cancelled.store(true, Ordering::SeqCst);
                    return Err(LoomError::new(ErrorKind::Cancelled, "cancelled"));
                }
            }
        }
        Ok(SubagentOutcome {
            child_session_id: format!("sec-{}", spec.name.unwrap_or_default()),
            result: ChildRunResult::new(format!("handled:{prompt}")),
        })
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
async fn secondary_host_runs_language_agnostic_parallel_and_pipeline_workflows() {
    let sibling_cancelled = Arc::new(AtomicBool::new(false));
    let host = Arc::new(SecondaryWorkflowHost {
        sibling_cancelled: Arc::clone(&sibling_cancelled),
    });
    let executor: Arc<dyn WorkflowExecutor> = Arc::new(SubagentWorkflowExecutor::new(host));

    // Non-fail-fast parallel fan-out keeps successful sibling results.
    let parallel = executor
        .run_parallel(
            "secondary-parent",
            1,
            vec![
                WorkflowTaskSpec::new("assistant", "ok-1").with_id("one"),
                WorkflowTaskSpec::new("assistant", "fail").with_id("two"),
                WorkflowTaskSpec::new("assistant", "ok-3").with_id("three"),
            ],
            ParallelOptions::default(),
            CancellationToken::new(),
        )
        .await
        .expect("parallel ok");
    assert!(!parallel.all_succeeded);
    assert!(parallel.items[0].ok);
    assert_eq!(parallel.items[0].output.as_deref(), Some("handled:ok-1"));
    assert!(!parallel.items[1].ok);
    assert!(parallel.items[2].ok);
    assert_eq!(parallel.items[2].output.as_deref(), Some("handled:ok-3"));

    // fail_fast cancels slow sibling immediately.
    let fail_fast = executor
        .run_parallel(
            "secondary-parent",
            1,
            vec![
                WorkflowTaskSpec::new("assistant", "fail").with_id("boom"),
                WorkflowTaskSpec::new("assistant", "slow").with_id("slow"),
            ],
            ParallelOptions::new().with_fail_fast(true),
            CancellationToken::new(),
        )
        .await
        .expect("fail_fast ok");
    assert!(!fail_fast.all_succeeded);
    assert!(sibling_cancelled.load(Ordering::SeqCst));

    // Pipeline stops cleanly on failure when fail_fast is enabled.
    let pipeline = executor
        .run_pipeline(
            "secondary-parent",
            1,
            vec![
                PipelineStage::Single(WorkflowTaskSpec::new("assistant", "ok-1").with_id("s1")),
                PipelineStage::Single(WorkflowTaskSpec::new("assistant", "fail").with_id("s2")),
                PipelineStage::Single(WorkflowTaskSpec::new("assistant", "ok-3").with_id("s3")),
            ],
            PipelineOptions::default(),
            CancellationToken::new(),
        )
        .await
        .expect("pipeline ok");
    assert!(!pipeline.completed);
    assert_eq!(pipeline.stages.len(), 2);
}
