//! Language-agnostic workflow execution contracts and [`SubagentWorkflowExecutor`].
//!
//! Workflows coordinate concurrent (`run_parallel`) and sequential (`run_pipeline`)
//! subagent delegations without coupling `loom-subagent` to any scripting
//! language or async runtime executor.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures::future::{Either, join_all};
use loom_artifacts::parse_context_handle_ref;
use loom_core::cancellation::CancellationToken;
use loom_core::error::{ErrorKind, LoomError};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::contracts::{ChildSessionMode, ChildSessionSpec};
use crate::delegation_tools::SubagentToolHost;
use crate::manifest::{ChildContextManifest, ChildReturnEnvelope};

fn brief_name(prompt: &str) -> String {
    let collapsed = prompt.split_whitespace().collect::<Vec<_>>().join(" ");
    let truncated: String = collapsed.chars().take(48).collect();
    if truncated.is_empty() {
        "workflow-task".to_string()
    } else {
        truncated
    }
}

fn default_true() -> bool {
    true
}

/// Declarative specification for one subagent invocation inside a workflow.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct WorkflowTaskSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub subagent: String,
    pub prompt: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub context_refs: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub constraints: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub completion_criteria: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub return_contract: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub return_budget: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub metadata: BTreeMap<String, Value>,
}

impl WorkflowTaskSpec {
    pub fn new(subagent: impl Into<String>, prompt: impl Into<String>) -> Self {
        Self {
            subagent: subagent.into(),
            prompt: prompt.into(),
            ..Self::default()
        }
    }

    pub fn with_id(mut self, id: impl Into<String>) -> Self {
        self.id = Some(id.into());
        self
    }

    pub fn with_context_refs(mut self, refs: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.context_refs = refs.into_iter().map(Into::into).collect();
        self
    }

    pub fn with_constraints(
        mut self,
        constraints: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        self.constraints = constraints.into_iter().map(Into::into).collect();
        self
    }

    pub fn with_completion_criteria(
        mut self,
        criteria: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        self.completion_criteria = criteria.into_iter().map(Into::into).collect();
        self
    }

    pub fn with_return_contract(mut self, contract: impl Into<String>) -> Self {
        self.return_contract = Some(contract.into());
        self
    }

    pub fn with_return_budget(mut self, budget: usize) -> Self {
        self.return_budget = Some(budget);
        self
    }

    pub fn with_timeout_ms(mut self, timeout_ms: u64) -> Self {
        self.timeout_ms = Some(timeout_ms);
        self
    }

    pub fn with_metadata(mut self, metadata: BTreeMap<String, Value>) -> Self {
        self.metadata = metadata;
        self
    }

    pub fn with_meta(mut self, key: impl Into<String>, value: Value) -> Self {
        self.metadata.insert(key.into(), value);
        self
    }
}

/// Options controlling one parallel workflow fan-out.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParallelOptions {
    /// When `true`, the first task failure cancels sibling tasks immediately.
    /// Defaults to `false` so independent branches finish and report results.
    #[serde(default)]
    pub fail_fast: bool,
    /// Optional wall-clock timeout for the whole parallel batch in milliseconds.
    /// `None` or `Some(0)` disables the batch timeout.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
}

impl ParallelOptions {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_fail_fast(mut self, fail_fast: bool) -> Self {
        self.fail_fast = fail_fast;
        self
    }

    pub fn with_timeout_ms(mut self, timeout_ms: u64) -> Self {
        self.timeout_ms = Some(timeout_ms);
        self
    }
}

/// Outcome of one task inside a [`ParallelResult`], preserving input ordering.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkflowItemOutcome {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub index: usize,
    pub subagent: String,
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub envelope: Option<ChildReturnEnvelope>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<LoomError>,
}

/// Result of executing a parallel batch of tasks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ParallelResult {
    pub items: Vec<WorkflowItemOutcome>,
    pub all_succeeded: bool,
    pub cancelled: bool,
}

/// One sequential stage inside a [`WorkflowExecutor::run_pipeline`] call.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PipelineStage {
    Single(WorkflowTaskSpec),
    Parallel {
        tasks: Vec<WorkflowTaskSpec>,
        #[serde(default)]
        options: ParallelOptions,
    },
}

/// Options controlling sequential pipeline execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PipelineOptions {
    /// When `true` (default), stop after the first failing stage.
    #[serde(default = "default_true")]
    pub fail_fast: bool,
    /// Optional wall-clock timeout for the whole pipeline in milliseconds.
    /// `None` or `Some(0)` disables the pipeline timeout.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
}

impl Default for PipelineOptions {
    fn default() -> Self {
        Self {
            fail_fast: true,
            timeout_ms: None,
        }
    }
}

impl PipelineOptions {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_fail_fast(mut self, fail_fast: bool) -> Self {
        self.fail_fast = fail_fast;
        self
    }

    pub fn with_timeout_ms(mut self, timeout_ms: u64) -> Self {
        self.timeout_ms = Some(timeout_ms);
        self
    }
}

/// Result of executing a sequential pipeline.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PipelineResult {
    pub stages: Vec<ParallelResult>,
    pub completed: bool,
    pub cancelled: bool,
}

/// Object-safe backend executing parallel and pipelined subagent workflows.
#[async_trait]
pub trait WorkflowExecutor: Send + Sync {
    async fn run_parallel(
        &self,
        parent_session_id: &str,
        depth: usize,
        tasks: Vec<WorkflowTaskSpec>,
        options: ParallelOptions,
        cancel: CancellationToken,
    ) -> Result<ParallelResult, LoomError>;

    async fn run_pipeline(
        &self,
        parent_session_id: &str,
        depth: usize,
        stages: Vec<PipelineStage>,
        options: PipelineOptions,
        cancel: CancellationToken,
    ) -> Result<PipelineResult, LoomError>;
}

/// Default [`WorkflowExecutor`] delegating through a [`SubagentToolHost`].
///
/// Concurrent execution uses `futures::future::join_all` so `loom-subagent`
/// stays runtime-agnostic, and every task runs through
/// `host.delegate_foreground`, automatically honoring `SubagentRuntime`
/// semaphore limits and permit-yielding.
pub struct SubagentWorkflowExecutor {
    host: Arc<dyn SubagentToolHost>,
}

impl SubagentWorkflowExecutor {
    pub fn new(host: Arc<dyn SubagentToolHost>) -> Self {
        Self { host }
    }

    pub fn host(&self) -> &Arc<dyn SubagentToolHost> {
        &self.host
    }

    async fn execute_one_task(
        &self,
        parent_session_id: &str,
        depth: usize,
        index: usize,
        task: WorkflowTaskSpec,
        group_cancel: CancellationToken,
        fail_fast: bool,
    ) -> WorkflowItemOutcome {
        let task_cancel = group_cancel.child_token();
        let task_id = task.id.clone();
        let subagent = task.subagent.clone();

        let result = run_task_inner(
            self.host.as_ref(),
            parent_session_id,
            depth,
            task,
            &task_cancel,
        )
        .await;
        match result {
            Ok((child_session_id, output, envelope)) => WorkflowItemOutcome {
                id: task_id,
                index,
                subagent,
                ok: true,
                child_session_id: Some(child_session_id),
                output: Some(output),
                envelope,
                error: None,
            },
            Err(error) => {
                if fail_fast {
                    group_cancel.cancel();
                }
                WorkflowItemOutcome {
                    id: task_id,
                    index,
                    subagent,
                    ok: false,
                    child_session_id: None,
                    output: None,
                    envelope: None,
                    error: Some(error),
                }
            }
        }
    }
}

async fn run_task_inner(
    host: &dyn SubagentToolHost,
    parent_session_id: &str,
    depth: usize,
    task: WorkflowTaskSpec,
    task_cancel: &CancellationToken,
) -> Result<(String, String, Option<ChildReturnEnvelope>), LoomError> {
    if task_cancel.is_cancelled() {
        return Err(LoomError::new(
            ErrorKind::Cancelled,
            "workflow task cancelled",
        ));
    }
    let subagent_name = task.subagent.trim();
    if subagent_name.is_empty() {
        return Err(LoomError::new(
            ErrorKind::InvalidRequest,
            "workflow task requires a non-empty `subagent` name",
        ));
    }
    if task.prompt.trim().is_empty() {
        return Err(LoomError::new(
            ErrorKind::InvalidRequest,
            "workflow task prompt must not be empty",
        ));
    }
    let mut definition = host.resolve_definition(subagent_name)?;
    if task.timeout_ms.is_some() {
        definition.timeout_ms = task.timeout_ms;
    }

    let mut parsed_refs = Vec::with_capacity(task.context_refs.len());
    for raw_handle in &task.context_refs {
        parsed_refs.push(parse_context_handle_ref(raw_handle)?);
    }

    let mut manifest = ChildContextManifest::new(&task.prompt)
        .with_context_refs(parsed_refs)
        .with_constraints(task.constraints)
        .with_completion_criteria(task.completion_criteria);
    if let Some(contract) = task.return_contract {
        manifest = manifest.with_return_contract(contract);
    }
    if let Some(budget) = task.return_budget {
        manifest = manifest.with_return_budget(budget);
    }

    let display_name = task
        .id
        .clone()
        .filter(|id| !id.trim().is_empty())
        .unwrap_or_else(|| brief_name(&task.prompt));
    let spec = ChildSessionSpec::new(parent_session_id, ChildSessionMode::Fresh)
        .with_name(display_name)
        .with_definition(definition)
        .with_depth(depth)
        .with_context_manifest(manifest);

    let per_task_timeout = task.timeout_ms.filter(|&ms| ms > 0);
    let delegate_fut = host.delegate_foreground(spec, &task.prompt, task_cancel.clone(), None);
    let cancelled_fut = task_cancel.cancelled();
    futures::pin_mut!(delegate_fut);
    futures::pin_mut!(cancelled_fut);

    let outcome = match per_task_timeout {
        Some(ms) => {
            let delay = futures_timer::Delay::new(Duration::from_millis(ms));
            futures::pin_mut!(delay);
            let cancel_or_delay = futures::future::select(cancelled_fut, delay);
            match futures::future::select(delegate_fut, cancel_or_delay).await {
                Either::Left((res, _)) => res?,
                Either::Right((Either::Left(_), _)) => {
                    return Err(LoomError::new(
                        ErrorKind::Cancelled,
                        "workflow task cancelled",
                    ));
                }
                Either::Right((Either::Right(_), _)) => {
                    task_cancel.cancel();
                    return Err(LoomError::new(
                        ErrorKind::Timeout,
                        format!("workflow task timed out after {ms}ms"),
                    ));
                }
            }
        }
        None => match futures::future::select(delegate_fut, cancelled_fut).await {
            Either::Left((res, _)) => res?,
            Either::Right(_) => {
                return Err(LoomError::new(
                    ErrorKind::Cancelled,
                    "workflow task cancelled",
                ));
            }
        },
    };

    Ok((
        outcome.child_session_id,
        outcome.result.final_text,
        outcome.result.envelope,
    ))
}

fn remaining_timeout_ms(deadline: Option<Instant>, stage_timeout_ms: Option<u64>) -> Option<u64> {
    let stage = stage_timeout_ms.filter(|&ms| ms > 0);
    let from_deadline = deadline.map(|at| {
        at.saturating_duration_since(Instant::now())
            .as_millis()
            .min(u64::MAX as u128) as u64
    });
    match (from_deadline, stage) {
        (Some(rem), Some(stage_ms)) => Some(rem.min(stage_ms)),
        (Some(rem), None) => Some(rem),
        (None, Some(stage_ms)) => Some(stage_ms),
        (None, None) => None,
    }
}

#[async_trait]
impl WorkflowExecutor for SubagentWorkflowExecutor {
    async fn run_parallel(
        &self,
        parent_session_id: &str,
        depth: usize,
        tasks: Vec<WorkflowTaskSpec>,
        options: ParallelOptions,
        cancel: CancellationToken,
    ) -> Result<ParallelResult, LoomError> {
        if tasks.is_empty() {
            return Ok(ParallelResult {
                items: Vec::new(),
                all_succeeded: true,
                cancelled: cancel.is_cancelled(),
            });
        }

        let group_cancel = cancel.child_token();
        let futs = tasks.into_iter().enumerate().map(|(index, task)| {
            let group_cancel = group_cancel.clone();
            self.execute_one_task(
                parent_session_id,
                depth,
                index,
                task,
                group_cancel,
                options.fail_fast,
            )
        });

        let batch_fut = join_all(futs);
        let items = match options.timeout_ms.filter(|&ms| ms > 0) {
            Some(ms) => {
                futures::pin_mut!(batch_fut);
                let delay = futures_timer::Delay::new(Duration::from_millis(ms));
                futures::pin_mut!(delay);
                match futures::future::select(batch_fut, delay).await {
                    Either::Left((items, _)) => items,
                    Either::Right(_) => {
                        group_cancel.cancel();
                        return Err(LoomError::new(
                            ErrorKind::Timeout,
                            format!("parallel workflow timed out after {ms}ms"),
                        ));
                    }
                }
            }
            None => batch_fut.await,
        };

        let all_succeeded = items.iter().all(|item| item.ok);
        let cancelled = cancel.is_cancelled();
        Ok(ParallelResult {
            items,
            all_succeeded,
            cancelled,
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
        if stages.is_empty() {
            return Ok(PipelineResult {
                stages: Vec::new(),
                completed: true,
                cancelled: cancel.is_cancelled(),
            });
        }

        let pipeline_cancel = cancel.child_token();
        let deadline = options
            .timeout_ms
            .filter(|&ms| ms > 0)
            .map(|ms| Instant::now() + Duration::from_millis(ms));
        let mut results = Vec::with_capacity(stages.len());
        let mut completed = true;
        let mut cancelled = false;

        for stage in stages {
            if pipeline_cancel.is_cancelled() {
                cancelled = true;
                completed = false;
                break;
            }
            if let Some(at) = deadline
                && Instant::now() >= at
            {
                pipeline_cancel.cancel();
                return Err(LoomError::new(
                    ErrorKind::Timeout,
                    format!(
                        "pipeline workflow timed out after {}ms",
                        options.timeout_ms.unwrap_or(0)
                    ),
                ));
            }
            let (tasks, mut stage_opts) = match stage {
                PipelineStage::Single(task) => (vec![task], ParallelOptions::default()),
                PipelineStage::Parallel { tasks, options } => (tasks, options),
            };
            stage_opts.timeout_ms = remaining_timeout_ms(deadline, stage_opts.timeout_ms);
            if let Some(at) = deadline
                && stage_opts.timeout_ms == Some(0)
                && Instant::now() >= at
            {
                pipeline_cancel.cancel();
                return Err(LoomError::new(
                    ErrorKind::Timeout,
                    format!(
                        "pipeline workflow timed out after {}ms",
                        options.timeout_ms.unwrap_or(0)
                    ),
                ));
            }

            let stage_result = match self
                .run_parallel(
                    parent_session_id,
                    depth,
                    tasks,
                    stage_opts,
                    pipeline_cancel.clone(),
                )
                .await
            {
                Ok(res) => res,
                Err(err) if err.kind == ErrorKind::Cancelled || cancel.is_cancelled() => {
                    cancelled = true;
                    completed = false;
                    break;
                }
                Err(err) => return Err(err),
            };

            let stage_ok = stage_result.all_succeeded;
            let stage_cancelled = stage_result.cancelled;
            results.push(stage_result);

            if stage_cancelled {
                cancelled = true;
                completed = false;
                break;
            }
            if options.fail_fast && !stage_ok {
                completed = false;
                break;
            }
        }

        Ok(PipelineResult {
            stages: results,
            completed,
            cancelled,
        })
    }
}
