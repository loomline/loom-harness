//! Ephemeral on-demand Lua workflow runner.
//!
//! Each [`LuaWorkflowRunner::run`] invocation compiles and executes its script
//! inside a brand-new sandboxed `mlua::Lua` VM on a short-lived blocking thread
//! (`tokio::task::spawn_blocking`), runs concurrent subagent fan-outs on the
//! host Tokio runtime via [`tokio::runtime::Handle`], and drops the VM
//! immediately when the workflow finishes.
//!
//! Because workflows do not share `LuaRuntimeAdapter`'s long-lived extension
//! VM or its 30-second synchronous callback cap, long-running multi-agent
//! orchestrations can run until completion, workflow timeout, or cancellation.

use std::cell::RefCell;
use std::fs;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use loom_core::cancellation::CancellationToken;
use loom_core::error::{ErrorKind, LoomError};
use loom_subagent::{ParallelOptions, ParallelResult, WorkflowExecutor, WorkflowTaskSpec};
use mlua::{Function, HookTriggers, Lua, Table, Value as LuaValue, VmState};
use serde_json::{Map, Value as JsonValue};

use crate::convert::{field, json_to_lua, lua_to_json};
use crate::json_api::install_json;
use crate::workflow::discovery::{WorkflowDescriptor, WorkflowSource};

const WORKFLOW_HOOK_INTERVAL: u32 = 1_024;

/// Request to execute one workflow script through [`LuaWorkflowRunner`].
#[derive(Debug, Clone)]
pub struct WorkflowRunRequest {
    pub descriptor: WorkflowDescriptor,
    /// Optional inline Lua source overriding reading `descriptor.entry_path`.
    pub inline_source: Option<String>,
    pub parent_session_id: String,
    pub depth: usize,
    pub input: JsonValue,
    /// Workflow-scoped timeout in milliseconds. `None` falls back to
    /// `descriptor.timeout_ms`; `Some(0)` disables the timeout completely.
    pub timeout_ms: Option<u64>,
    pub cancel: CancellationToken,
}

impl WorkflowRunRequest {
    pub fn new(descriptor: WorkflowDescriptor, parent_session_id: impl Into<String>) -> Self {
        Self {
            descriptor,
            inline_source: None,
            parent_session_id: parent_session_id.into(),
            depth: 1,
            input: JsonValue::Object(Map::new()),
            timeout_ms: None,
            cancel: CancellationToken::new(),
        }
    }

    /// Build a request for an inline Lua script (useful for tests and embedded hosts).
    pub fn inline(
        name: impl Into<String>,
        source: impl Into<String>,
        parent_session_id: impl Into<String>,
    ) -> Self {
        let name = name.into();
        let descriptor = WorkflowDescriptor {
            name: name.clone(),
            description: String::new(),
            entry_path: PathBuf::from(format!("<inline:{name}>")),
            source: WorkflowSource::Global,
            timeout_ms: None,
            parameters: None,
        };
        Self {
            descriptor,
            inline_source: Some(source.into()),
            parent_session_id: parent_session_id.into(),
            depth: 1,
            input: JsonValue::Object(Map::new()),
            timeout_ms: None,
            cancel: CancellationToken::new(),
        }
    }

    pub fn with_depth(mut self, depth: usize) -> Self {
        self.depth = depth;
        self
    }

    pub fn with_input(mut self, input: JsonValue) -> Self {
        self.input = input;
        self
    }

    pub fn with_timeout_ms(mut self, timeout_ms: u64) -> Self {
        self.timeout_ms = Some(timeout_ms);
        self
    }

    pub fn with_cancel(mut self, cancel: CancellationToken) -> Self {
        self.cancel = cancel;
        self
    }
}

/// Result returned when an ephemeral Lua workflow completes.
#[derive(Debug, Clone, PartialEq)]
pub struct WorkflowRunResult {
    pub output: JsonValue,
    pub stage_results: Vec<ParallelResult>,
}

/// Runs Lua workflows in disposable sandboxed VMs backed by a host
/// [`WorkflowExecutor`] and Tokio runtime handle.
#[derive(Clone, Default)]
pub struct LuaWorkflowRunner {
    handle: Option<tokio::runtime::Handle>,
}

impl LuaWorkflowRunner {
    pub fn new() -> Self {
        Self { handle: None }
    }

    /// Bind the runner explicitly to a multi-threaded host Tokio runtime handle.
    pub fn with_handle(handle: tokio::runtime::Handle) -> Self {
        Self {
            handle: Some(handle),
        }
    }

    /// Execute `request` on a short-lived blocking thread with a fresh Lua VM.
    ///
    /// Note: because the blocking thread invokes `handle.block_on(...)` to
    /// drive concurrent [`WorkflowExecutor`] futures, the host runtime should
    /// be multi-threaded (`rt-multi-thread`).
    pub async fn run(
        &self,
        executor: Arc<dyn WorkflowExecutor>,
        request: WorkflowRunRequest,
    ) -> Result<WorkflowRunResult, LoomError> {
        let handle = self
            .handle
            .clone()
            .unwrap_or_else(tokio::runtime::Handle::current);
        let source = load_workflow_source(&request)?;
        let exec_handle = handle.clone();
        let workflow_name = request.descriptor.name.clone();
        handle
            .spawn_blocking(move || {
                execute_workflow_blocking(exec_handle, executor, request, source)
            })
            .await
            .map_err(|err| {
                LoomError::new(
                    ErrorKind::Internal,
                    format!("workflow `{workflow_name}` worker task failed: {err}"),
                )
            })?
    }
}

fn load_workflow_source(request: &WorkflowRunRequest) -> Result<String, LoomError> {
    if let Some(inline) = &request.inline_source {
        return Ok(inline.clone());
    }
    let path = &request.descriptor.entry_path;
    let meta = fs::symlink_metadata(path).map_err(|err| {
        LoomError::new(
            ErrorKind::NotFound,
            format!(
                "workflow `{}` entry `{}` unavailable: {err}",
                request.descriptor.name,
                path.display()
            ),
        )
    })?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(LoomError::new(
            ErrorKind::Permission,
            format!(
                "workflow `{}` entry `{}` must be a regular non-symlink file",
                request.descriptor.name,
                path.display()
            ),
        ));
    }
    fs::read_to_string(path).map_err(|err| {
        LoomError::new(
            ErrorKind::Internal,
            format!(
                "failed to read workflow `{}` at `{}`: {err}",
                request.descriptor.name,
                path.display()
            ),
        )
    })
}

fn effective_timeout_ms(request_ms: Option<u64>, descriptor_ms: Option<u64>) -> Option<u64> {
    match request_ms.or(descriptor_ms) {
        Some(0) | None => None,
        Some(ms) => Some(ms),
    }
}

fn create_sandboxed_lua() -> Result<Lua, LoomError> {
    let lua = crate::thread_bridge::create_sandboxed_lua().map_err(|err| {
        LoomError::new(
            ErrorKind::Internal,
            format!("failed to create workflow Lua VM: {err}"),
        )
    })?;
    let globals = lua.globals();
    for forbidden in ["os", "package"] {
        let _ = globals.set(forbidden, LuaValue::Nil);
    }
    Ok(lua)
}

#[derive(Clone)]
struct WorkflowBridge {
    handle: tokio::runtime::Handle,
    executor: Arc<dyn WorkflowExecutor>,
    parent_session_id: String,
    depth: usize,
    cancel: CancellationToken,
    deadline: Option<Instant>,
    workflow_timeout_ms: Option<u64>,
    timed_out: Arc<AtomicBool>,
    fatal_error: Rc<RefCell<Option<LoomError>>>,
    stage_results: Rc<RefCell<Vec<ParallelResult>>>,
}

impl WorkflowBridge {
    fn check_active(&self) -> mlua::Result<()> {
        if let Some(at) = self.deadline
            && Instant::now() >= at
        {
            self.timed_out.store(true, Ordering::Release);
            self.cancel.cancel();
            let err = LoomError::new(
                ErrorKind::Timeout,
                timeout_message(self.workflow_timeout_ms),
            );
            *self.fatal_error.borrow_mut() = Some(err.clone());
            return Err(mlua::Error::RuntimeError(err.message));
        }
        if self.cancel.is_cancelled() {
            let err = LoomError::new(ErrorKind::Cancelled, "workflow cancelled");
            *self.fatal_error.borrow_mut() = Some(err.clone());
            return Err(mlua::Error::RuntimeError(err.message));
        }
        Ok(())
    }

    fn execute_parallel(
        &self,
        tasks: Vec<WorkflowTaskSpec>,
        mut options: ParallelOptions,
        extra_deadline: Option<Instant>,
    ) -> mlua::Result<ParallelResult> {
        self.check_active()?;
        let effective_deadline = match (self.deadline, extra_deadline) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        if let Some(at) = effective_deadline {
            let remaining = at
                .saturating_duration_since(Instant::now())
                .as_millis()
                .min(u64::MAX as u128) as u64;
            options.timeout_ms = Some(match options.timeout_ms.filter(|&ms| ms > 0) {
                Some(stage_ms) => remaining.min(stage_ms),
                None => remaining,
            });
        }

        let is_pipeline_only_timeout = match (self.deadline, extra_deadline) {
            (Some(workflow_at), Some(pipeline_at)) => pipeline_at < workflow_at,
            (None, Some(_)) => true,
            _ => false,
        };
        let executor = Arc::clone(&self.executor);
        let parent_id = self.parent_session_id.clone();
        let depth = self.depth;
        let workflow_cancel = self.cancel.clone();
        let stage_cancel = self.cancel.child_token();
        let timed_out = Arc::clone(&self.timed_out);
        let workflow_timeout_ms = self.workflow_timeout_ms;

        let result = self.handle.block_on(async move {
            let fut =
                executor.run_parallel(&parent_id, depth, tasks, options, stage_cancel.clone());
            tokio::pin!(fut);
            if let Some(at) = effective_deadline {
                let sleep = tokio::time::sleep_until(tokio::time::Instant::from_std(at));
                tokio::pin!(sleep);
                tokio::select! {
                    res = &mut fut => res,
                    _ = &mut sleep => {
                        stage_cancel.cancel();
                        if is_pipeline_only_timeout {
                            Err(LoomError::new(
                                ErrorKind::Timeout,
                                "pipeline timed out".to_string(),
                            ))
                        } else {
                            workflow_cancel.cancel();
                            timed_out.store(true, Ordering::Release);
                            Err(LoomError::new(
                                ErrorKind::Timeout,
                                timeout_message(workflow_timeout_ms),
                            ))
                        }
                    }
                }
            } else {
                fut.await
            }
        });

        match result {
            Ok(parallel_result) => {
                self.stage_results
                    .borrow_mut()
                    .push(parallel_result.clone());
                Ok(parallel_result)
            }
            Err(err) => {
                // Only treat a timeout as fatal when the workflow-level deadline
                // actually expired; catchable stage-level `loom.parallel` or
                // `loom.pipeline` timeouts must not poison `fatal_error`.
                let is_fatal_timeout =
                    err.kind == ErrorKind::Timeout && self.timed_out.load(Ordering::Acquire);
                if is_fatal_timeout || err.kind == ErrorKind::Cancelled {
                    *self.fatal_error.borrow_mut() = Some(err.clone());
                }
                Err(mlua::Error::RuntimeError(err.message))
            }
        }
    }
}

fn timeout_message(timeout_ms: Option<u64>) -> String {
    match timeout_ms {
        Some(ms) => format!("workflow timed out after {ms} ms"),
        None => "workflow timed out".to_string(),
    }
}

fn execute_workflow_blocking(
    handle: tokio::runtime::Handle,
    executor: Arc<dyn WorkflowExecutor>,
    request: WorkflowRunRequest,
    source: String,
) -> Result<WorkflowRunResult, LoomError> {
    let workflow_name = request.descriptor.name.clone();
    let timeout_ms = effective_timeout_ms(request.timeout_ms, request.descriptor.timeout_ms);
    let deadline = timeout_ms.map(|ms| Instant::now() + Duration::from_millis(ms));
    let workflow_cancel = request.cancel.child_token();
    let timed_out = Arc::new(AtomicBool::new(false));
    let fatal_error: Rc<RefCell<Option<LoomError>>> = Rc::new(RefCell::new(None));
    let stage_results: Rc<RefCell<Vec<ParallelResult>>> = Rc::new(RefCell::new(Vec::new()));

    let lua = create_sandboxed_lua()?;

    let hook_cancel = workflow_cancel.clone();
    let hook_timed_out = Arc::clone(&timed_out);
    lua.set_hook(
        HookTriggers::new().every_nth_instruction(WORKFLOW_HOOK_INTERVAL),
        move |_lua, _debug| {
            if hook_cancel.is_cancelled() {
                return Err(mlua::Error::RuntimeError("workflow cancelled".to_string()));
            }
            if let Some(at) = deadline
                && Instant::now() >= at
            {
                hook_timed_out.store(true, Ordering::Release);
                hook_cancel.cancel();
                return Err(mlua::Error::RuntimeError(timeout_message(timeout_ms)));
            }
            Ok(VmState::Continue)
        },
    );

    let bridge = WorkflowBridge {
        handle,
        executor,
        parent_session_id: request.parent_session_id,
        depth: request.depth,
        cancel: workflow_cancel.clone(),
        deadline,
        workflow_timeout_ms: timeout_ms,
        timed_out: Arc::clone(&timed_out),
        fatal_error: Rc::clone(&fatal_error),
        stage_results: Rc::clone(&stage_results),
    };

    let loom = lua
        .create_table()
        .map_err(|err| LoomError::new(ErrorKind::Internal, err.to_string()))?;
    install_json(&lua, &loom)
        .map_err(|err| LoomError::new(ErrorKind::Internal, err.to_string()))?;

    let parallel_fn = create_parallel_fn(&lua, bridge.clone())
        .map_err(|err| LoomError::new(ErrorKind::Internal, err.to_string()))?;
    let input_lua = json_to_lua(&lua, &request.input)
        .map_err(|err| LoomError::new(ErrorKind::Internal, err.to_string()))?;
    let pipeline_fn = create_pipeline_fn(&lua, bridge, input_lua.clone())
        .map_err(|err| LoomError::new(ErrorKind::Internal, err.to_string()))?;

    loom.set("parallel", parallel_fn.clone())
        .map_err(|err| LoomError::new(ErrorKind::Internal, err.to_string()))?;
    loom.set("pipeline", pipeline_fn.clone())
        .map_err(|err| LoomError::new(ErrorKind::Internal, err.to_string()))?;

    let workflow = lua
        .create_table()
        .map_err(|err| LoomError::new(ErrorKind::Internal, err.to_string()))?;
    workflow
        .set("name", request.descriptor.name.as_str())
        .map_err(|err| LoomError::new(ErrorKind::Internal, err.to_string()))?;
    workflow
        .set("description", request.descriptor.description.as_str())
        .map_err(|err| LoomError::new(ErrorKind::Internal, err.to_string()))?;
    workflow
        .set("input", input_lua)
        .map_err(|err| LoomError::new(ErrorKind::Internal, err.to_string()))?;
    workflow
        .set("parallel", parallel_fn)
        .map_err(|err| LoomError::new(ErrorKind::Internal, err.to_string()))?;
    workflow
        .set("pipeline", pipeline_fn)
        .map_err(|err| LoomError::new(ErrorKind::Internal, err.to_string()))?;
    let json_table: Table = loom
        .get("json")
        .map_err(|err| LoomError::new(ErrorKind::Internal, err.to_string()))?;
    workflow
        .set("json", json_table)
        .map_err(|err| LoomError::new(ErrorKind::Internal, err.to_string()))?;

    let globals = lua.globals();
    globals
        .set("loom", loom)
        .map_err(|err| LoomError::new(ErrorKind::Internal, err.to_string()))?;
    globals
        .set("workflow", workflow)
        .map_err(|err| LoomError::new(ErrorKind::Internal, err.to_string()))?;

    let chunk_name = format!("@workflow:{workflow_name}");
    let eval_result: mlua::Result<LuaValue> = lua.load(&source).set_name(&chunk_name).eval();

    let output = match eval_result {
        Ok(value) => {
            if timed_out.load(Ordering::Acquire) {
                return Err(LoomError::new(
                    ErrorKind::Timeout,
                    timeout_message(timeout_ms),
                ));
            }
            if request.cancel.is_cancelled() {
                return Err(LoomError::new(ErrorKind::Cancelled, "workflow cancelled"));
            }
            lua_to_json(value).map_err(|msg| {
                LoomError::new(
                    ErrorKind::Internal,
                    format!("workflow `{workflow_name}` returned non-JSON value: {msg}"),
                )
            })?
        }
        Err(err) => {
            if let Some(fatal) = fatal_error.borrow().clone() {
                return Err(fatal);
            }
            if timed_out.load(Ordering::Acquire) || deadline.is_some_and(|at| Instant::now() >= at)
            {
                return Err(LoomError::new(
                    ErrorKind::Timeout,
                    timeout_message(timeout_ms),
                ));
            }
            if request.cancel.is_cancelled() {
                return Err(LoomError::new(ErrorKind::Cancelled, "workflow cancelled"));
            }
            return Err(LoomError::new(
                ErrorKind::Internal,
                format!("workflow `{workflow_name}` failed: {err}"),
            ));
        }
    };

    let stages = stage_results.borrow().clone();
    drop(lua);

    Ok(WorkflowRunResult {
        output,
        stage_results: stages,
    })
}

fn create_parallel_fn(lua: &Lua, bridge: WorkflowBridge) -> mlua::Result<Function> {
    lua.create_function(
        move |lua: &Lua, (specs_val, opts_val): (LuaValue, Option<LuaValue>)| {
            let tasks = parse_task_array(specs_val, "loom.parallel")?;
            let options = parse_parallel_options(opts_val, "loom.parallel")?;
            let result = bridge.execute_parallel(tasks, options, None)?;
            parallel_result_to_lua(lua, &result)
        },
    )
}

fn create_pipeline_fn(
    lua: &Lua,
    bridge: WorkflowBridge,
    workflow_input: LuaValue,
) -> mlua::Result<Function> {
    lua.create_function(
        move |lua: &Lua, (stages_val, opts_val): (LuaValue, Option<LuaValue>)| {
            let LuaValue::Table(stages_table) = stages_val else {
                return Err(mlua::Error::RuntimeError(
                    "loom.pipeline: expected an array table of stages".to_string(),
                ));
            };
            let (fail_fast, pipeline_timeout_ms) = parse_pipeline_options(opts_val)?;
            let pipeline_deadline =
                pipeline_timeout_ms.map(|ms| Instant::now() + Duration::from_millis(ms));
            let stage_count = stages_table.raw_len();
            let pipeline_stages_lua = lua.create_table()?;
            let mut recorded_stage_idx = 0usize;
            let mut prev = LuaValue::Nil;
            let mut completed = true;
            let mut cancelled = false;

            for i in 1..=stage_count {
                bridge.check_active()?;
                if let Some(at) = pipeline_deadline
                    && Instant::now() >= at
                {
                    return Err(mlua::Error::RuntimeError(format!(
                        "pipeline timed out after {} ms",
                        pipeline_timeout_ms.unwrap_or(0)
                    )));
                }
                let entry: LuaValue = stages_table.raw_get(i)?;
                let resolved_stage = match entry {
                    LuaValue::Function(func) => {
                        let ctx = lua.create_table()?;
                        ctx.set("input", workflow_input.clone())?;
                        ctx.set("stage_index", i)?;
                        ctx.set("stages", pipeline_stages_lua.clone())?;
                        let returned: LuaValue = func.call((prev.clone(), ctx))?;
                        match returned {
                            LuaValue::Nil => continue,
                            LuaValue::Table(tbl)
                                if !matches!(field(&tbl, "parallel"), LuaValue::Nil)
                                    || !matches!(field(&tbl, "subagent"), LuaValue::Nil) =>
                            {
                                LuaValue::Table(tbl)
                            }
                            other => {
                                prev = other;
                                continue;
                            }
                        }
                    }
                    other => other,
                };

                let (tasks, options) = parse_pipeline_stage_table(resolved_stage, i)?;
                let stage_res = bridge.execute_parallel(tasks, options, pipeline_deadline)?;
                let stage_lua = parallel_result_to_lua(lua, &stage_res)?;
                recorded_stage_idx += 1;
                pipeline_stages_lua.raw_set(recorded_stage_idx, stage_lua.clone())?;
                prev = stage_lua;

                if stage_res.cancelled {
                    cancelled = true;
                    completed = false;
                    break;
                }
                if fail_fast && !stage_res.all_succeeded {
                    completed = false;
                    break;
                }
            }

            let out = lua.create_table()?;
            out.set("completed", completed)?;
            out.set("cancelled", cancelled)?;
            out.set("stages", pipeline_stages_lua)?;
            out.set("output", prev)?;
            Ok(out)
        },
    )
}

fn parse_pipeline_options(opts_val: Option<LuaValue>) -> mlua::Result<(bool, Option<u64>)> {
    let Some(opts_val) = opts_val else {
        return Ok((true, None));
    };
    if matches!(opts_val, LuaValue::Nil) {
        return Ok((true, None));
    }
    let LuaValue::Table(tbl) = opts_val else {
        return Err(mlua::Error::RuntimeError(
            "loom.pipeline: options must be a table".to_string(),
        ));
    };
    let fail_fast = match field(&tbl, "fail_fast") {
        LuaValue::Nil => true,
        LuaValue::Boolean(b) => b,
        other => {
            return Err(mlua::Error::RuntimeError(format!(
                "loom.pipeline: options.fail_fast must be a boolean, got {}",
                other.type_name()
            )));
        }
    };
    let timeout_ms = parse_optional_u64(&tbl, "timeout_ms", "loom.pipeline: options")?;
    Ok((fail_fast, timeout_ms.filter(|&ms| ms > 0)))
}

fn parse_pipeline_stage_table(
    val: LuaValue,
    stage_index: usize,
) -> mlua::Result<(Vec<WorkflowTaskSpec>, ParallelOptions)> {
    let LuaValue::Table(tbl) = val else {
        return Err(mlua::Error::RuntimeError(format!(
            "loom.pipeline: stage {stage_index} must be a task table, parallel table, or function"
        )));
    };
    let parallel_field = field(&tbl, "parallel");
    if !matches!(parallel_field, LuaValue::Nil) {
        let tasks = parse_task_array(parallel_field, "loom.pipeline.parallel")?;
        let options = parse_parallel_options(Some(LuaValue::Table(tbl)), "loom.pipeline.parallel")?;
        return Ok((tasks, options));
    }
    let task = parse_task_spec(&tbl, &format!("loom.pipeline stage {stage_index}"))?;
    Ok((vec![task], ParallelOptions::default()))
}

fn parse_parallel_options(
    opts_val: Option<LuaValue>,
    label: &str,
) -> mlua::Result<ParallelOptions> {
    let Some(opts_val) = opts_val else {
        return Ok(ParallelOptions::default());
    };
    if matches!(opts_val, LuaValue::Nil) {
        return Ok(ParallelOptions::default());
    }
    let LuaValue::Table(tbl) = opts_val else {
        return Err(mlua::Error::RuntimeError(format!(
            "{label}: options must be a table"
        )));
    };
    let fail_fast = match field(&tbl, "fail_fast") {
        LuaValue::Nil => false,
        LuaValue::Boolean(b) => b,
        other => {
            return Err(mlua::Error::RuntimeError(format!(
                "{label}: fail_fast must be a boolean, got {}",
                other.type_name()
            )));
        }
    };
    let timeout_ms = parse_optional_u64(&tbl, "timeout_ms", label)?;
    Ok(ParallelOptions {
        fail_fast,
        timeout_ms,
    })
}

fn parse_task_array(val: LuaValue, label: &str) -> mlua::Result<Vec<WorkflowTaskSpec>> {
    let LuaValue::Table(tbl) = val else {
        return Err(mlua::Error::RuntimeError(format!(
            "{label}: expected an array table of task specs"
        )));
    };
    let len = tbl.raw_len();
    if len == 0 {
        if tbl.pairs::<LuaValue, LuaValue>().next().is_some() {
            return Err(mlua::Error::RuntimeError(format!(
                "{label}: expected an array table of task specs, not a map"
            )));
        }
        return Ok(Vec::new());
    }
    let mut tasks = Vec::with_capacity(len);
    for i in 1..=len {
        let item: LuaValue = tbl.raw_get(i)?;
        let LuaValue::Table(task_tbl) = item else {
            return Err(mlua::Error::RuntimeError(format!(
                "{label}: task {i} must be a table"
            )));
        };
        tasks.push(parse_task_spec(&task_tbl, &format!("{label} task {i}"))?);
    }
    Ok(tasks)
}

fn parse_task_spec(tbl: &Table, label: &str) -> mlua::Result<WorkflowTaskSpec> {
    let subagent = parse_required_string(tbl, "subagent", label)?;
    let prompt = parse_required_string(tbl, "prompt", label)?;
    let id = parse_optional_string(tbl, "id", label)?;
    let context_refs = parse_string_vec(tbl, "context_refs", label)?;
    let constraints = parse_string_vec(tbl, "constraints", label)?;
    let completion_criteria = parse_string_vec(tbl, "completion_criteria", label)?;
    let return_contract = parse_optional_string(tbl, "return_contract", label)?;
    let return_budget = parse_optional_u64(tbl, "return_budget", label)?.map(|v| v as usize);
    let timeout_ms = parse_optional_u64(tbl, "timeout_ms", label)?;
    let metadata = match field(tbl, "metadata") {
        LuaValue::Nil => Default::default(),
        LuaValue::Table(meta_tbl) => {
            let json = lua_to_json(LuaValue::Table(meta_tbl))
                .map_err(|err| mlua::Error::RuntimeError(format!("{label}.metadata: {err}")))?;
            match json {
                JsonValue::Object(map) => map.into_iter().collect(),
                _ => {
                    return Err(mlua::Error::RuntimeError(format!(
                        "{label}.metadata must be a key-value table"
                    )));
                }
            }
        }
        other => {
            return Err(mlua::Error::RuntimeError(format!(
                "{label}.metadata must be a table, got {}",
                other.type_name()
            )));
        }
    };
    Ok(WorkflowTaskSpec {
        id,
        subagent,
        prompt,
        context_refs,
        constraints,
        completion_criteria,
        return_contract,
        return_budget,
        timeout_ms,
        metadata,
    })
}

fn parse_required_string(tbl: &Table, key: &str, label: &str) -> mlua::Result<String> {
    match field(tbl, key) {
        LuaValue::String(s) => {
            let text = s.to_string_lossy();
            if text.trim().is_empty() {
                Err(mlua::Error::RuntimeError(format!(
                    "{label}.{key} must not be empty"
                )))
            } else {
                Ok(text)
            }
        }
        other => Err(mlua::Error::RuntimeError(format!(
            "{label}.{key} must be a non-empty string, got {}",
            other.type_name()
        ))),
    }
}

fn parse_optional_string(tbl: &Table, key: &str, label: &str) -> mlua::Result<Option<String>> {
    match field(tbl, key) {
        LuaValue::Nil => Ok(None),
        LuaValue::String(s) => Ok(Some(s.to_string_lossy())),
        other => Err(mlua::Error::RuntimeError(format!(
            "{label}.{key} must be a string, got {}",
            other.type_name()
        ))),
    }
}

fn parse_optional_u64(tbl: &Table, key: &str, label: &str) -> mlua::Result<Option<u64>> {
    match field(tbl, key) {
        LuaValue::Nil => Ok(None),
        LuaValue::Integer(i) if i >= 0 => Ok(Some(i as u64)),
        LuaValue::Number(n) if n.is_finite() && n >= 0.0 && n.fract() == 0.0 => Ok(Some(n as u64)),
        other => Err(mlua::Error::RuntimeError(format!(
            "{label}.{key} must be a non-negative integer, got {}",
            other.type_name()
        ))),
    }
}

fn parse_string_vec(tbl: &Table, key: &str, label: &str) -> mlua::Result<Vec<String>> {
    match field(tbl, key) {
        LuaValue::Nil => Ok(Vec::new()),
        LuaValue::Table(arr) => {
            let len = arr.raw_len();
            let mut out = Vec::with_capacity(len);
            for i in 1..=len {
                let item: LuaValue = arr.raw_get(i)?;
                match item {
                    LuaValue::String(s) => out.push(s.to_string_lossy()),
                    other => {
                        return Err(mlua::Error::RuntimeError(format!(
                            "{label}.{key}[{i}] must be a string, got {}",
                            other.type_name()
                        )));
                    }
                }
            }
            Ok(out)
        }
        other => Err(mlua::Error::RuntimeError(format!(
            "{label}.{key} must be an array of strings, got {}",
            other.type_name()
        ))),
    }
}

fn parallel_result_to_lua(lua: &Lua, result: &ParallelResult) -> mlua::Result<LuaValue> {
    let out = lua.create_table()?;
    out.set("all_succeeded", result.all_succeeded)?;
    out.set("cancelled", result.cancelled)?;
    let items = lua.create_table_with_capacity(result.items.len(), 0)?;
    for (i, item) in result.items.iter().enumerate() {
        let tbl = lua.create_table()?;
        if let Some(id) = &item.id {
            tbl.set("id", id.as_str())?;
        }
        tbl.set("index", item.index + 1)?;
        tbl.set("subagent", item.subagent.as_str())?;
        tbl.set("ok", item.ok)?;
        if let Some(child_id) = &item.child_session_id {
            tbl.set("child_session_id", child_id.as_str())?;
        }
        if let Some(output) = &item.output {
            tbl.set("output", output.as_str())?;
        }
        if let Some(envelope) = &item.envelope {
            let json = serde_json::to_value(envelope).map_err(|err| {
                mlua::Error::RuntimeError(format!("failed to encode envelope: {err}"))
            })?;
            tbl.set("envelope", json_to_lua(lua, &json)?)?;
        }
        if let Some(error) = &item.error {
            let json = serde_json::to_value(error).map_err(|err| {
                mlua::Error::RuntimeError(format!("failed to encode error: {err}"))
            })?;
            tbl.set("error", json_to_lua(lua, &json)?)?;
        }
        items.raw_set(i + 1, tbl)?;
    }
    out.set("items", items)?;
    Ok(LuaValue::Table(out))
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use loom_subagent::{PipelineOptions, PipelineResult, PipelineStage, WorkflowItemOutcome};

    struct SlowThenFastExecutor;

    #[async_trait]
    impl WorkflowExecutor for SlowThenFastExecutor {
        async fn run_parallel(
            &self,
            _parent_session_id: &str,
            _depth: usize,
            tasks: Vec<WorkflowTaskSpec>,
            _options: ParallelOptions,
            cancel: CancellationToken,
        ) -> Result<ParallelResult, LoomError> {
            if tasks.iter().any(|t| t.prompt == "slow") {
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_secs(5)) => {}
                    () = cancel.cancelled() => {
                        return Err(LoomError::new(ErrorKind::Cancelled, "stage cancelled"));
                    }
                }
            }
            assert!(
                !cancel.is_cancelled(),
                "workflow token must stay uncancelled after a caught pipeline timeout"
            );
            Ok(ParallelResult {
                all_succeeded: true,
                cancelled: false,
                items: tasks
                    .into_iter()
                    .enumerate()
                    .map(|(index, task)| WorkflowItemOutcome {
                        id: task.id,
                        index,
                        subagent: task.subagent,
                        ok: true,
                        child_session_id: None,
                        output: Some("recovered".to_string()),
                        envelope: None,
                        error: None,
                    })
                    .collect(),
            })
        }

        async fn run_pipeline(
            &self,
            _parent_session_id: &str,
            _depth: usize,
            _stages: Vec<PipelineStage>,
            _options: PipelineOptions,
            _cancel: CancellationToken,
        ) -> Result<PipelineResult, LoomError> {
            unreachable!("LuaWorkflowRunner drives stages via run_parallel")
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pipeline_timeout_is_catchable_and_preserves_workflow_cancellation_token() {
        let runner = LuaWorkflowRunner::new();
        let script = r#"
local ok, err = pcall(function()
  return loom.pipeline({
    { subagent = "worker", prompt = "slow" },
  }, { timeout_ms = 50 })
end)
if ok then
  error("expected pipeline timeout error")
end
local next_res = loom.parallel({
  { subagent = "worker", prompt = "fast" },
})
return { caught = true, recovered = next_res.items[1].output }
"#;
        let result = runner
            .run(
                Arc::new(SlowThenFastExecutor),
                WorkflowRunRequest::inline("catch-pipeline-timeout", script, "sess-wf")
                    .with_timeout_ms(5_000),
            )
            .await
            .expect("workflow should recover after catching pipeline timeout");
        assert_eq!(result.output["caught"], serde_json::json!(true));
        assert_eq!(result.output["recovered"], serde_json::json!("recovered"));
    }

    struct StageTimeoutExecutor;

    #[async_trait]
    impl WorkflowExecutor for StageTimeoutExecutor {
        async fn run_parallel(
            &self,
            _parent_session_id: &str,
            _depth: usize,
            _tasks: Vec<WorkflowTaskSpec>,
            options: ParallelOptions,
            _cancel: CancellationToken,
        ) -> Result<ParallelResult, LoomError> {
            let ms = options.timeout_ms.unwrap_or(50);
            Err(LoomError::new(
                ErrorKind::Timeout,
                format!("parallel stage timed out after {ms} ms"),
            ))
        }

        async fn run_pipeline(
            &self,
            _parent_session_id: &str,
            _depth: usize,
            _stages: Vec<PipelineStage>,
            _options: PipelineOptions,
            _cancel: CancellationToken,
        ) -> Result<PipelineResult, LoomError> {
            unreachable!("LuaWorkflowRunner drives stages via run_parallel")
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn caught_parallel_stage_timeout_does_not_poison_later_error() {
        let runner = LuaWorkflowRunner::new();
        let script = r#"
local ok, err = pcall(loom.parallel, {
  { subagent = "worker", prompt = "slow" },
}, { timeout_ms = 50 })
assert(not ok, "expected stage timeout error")
error("later failure")
"#;
        let err = runner
            .run(
                Arc::new(StageTimeoutExecutor),
                WorkflowRunRequest::inline("catch-parallel-timeout", script, "sess-wf")
                    .with_timeout_ms(5_000),
            )
            .await
            .expect_err("later Lua error must surface");
        assert_eq!(err.kind, ErrorKind::Internal);
        assert!(
            err.message.contains("later failure"),
            "caught parallel timeout poisoned fatal_error: {err:?}"
        );
    }
}
