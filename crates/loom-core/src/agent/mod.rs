use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};

use futures::StreamExt;
use tracing::Instrument;

use crate::cancellation::CancellationToken;
use crate::error::{ErrorKind, LoomError};
use crate::execution::{
    EffectCommitPort, InvocationContext, OperationCommitPort, OperationIntentRecord,
    OperationOutcomeRecord, OperationOutcomeStatus, SuspensionRequest, ToolResumeContext,
    canonical_arguments_digest, merge_batch_effects,
};
use crate::hooks::{Hook, HookRegistry};
use crate::message::{AgentInput, Message, ToolResult};
use crate::middleware::{Middleware, MiddlewareRegistry};
use crate::permission::{PermissionBroker, PermissionMode, PermissionPolicy};
use crate::projector::{
    DEFAULT_MAX_COMPACTION_REPROJECTIONS, IdentityRequestProjector, RequestProjector,
};
use crate::prompt::SystemPrompt;
use crate::provider::{ModelParams, ModelProvider};
use crate::run::{RunControl, RunHandle, SteerHandle};
use crate::tool::{Tool, ToolOrigin, ToolUpdateSender};
use crate::tool_exec::{
    ApprovedCall, PreflightOutcome, ToolExec, ToolOutcome, coerce_and_validate, execute_tool_call,
    preflight_tool_call,
};
use crate::toolkit::Toolkit;

mod loop_helpers;
mod loop_model_attempt;
mod loop_prep;
mod loop_runner;
mod loop_settle;
mod model_switch;

pub use model_switch::{ModelSwitchSlot, PendingModelSwitch};

/// Configuration for an [`Agent`]. `Debug` is omitted because policies and
/// brokers are trait objects.
#[derive(Clone)]
pub struct AgentConfig {
    pub model: String,
    pub params: ModelParams,
    pub max_turns: Option<usize>,
    pub max_compaction_reprojections: usize,
    pub system_prompt: SystemPrompt,
    pub permission_mode: PermissionMode,
    pub permission_policy: Option<Arc<dyn PermissionPolicy>>,
    pub permission_broker: Option<Arc<dyn PermissionBroker>>,
    /// When `true` and no synchronous [`PermissionBroker`] is installed,
    /// `Ask` decisions from preflight hooks/policy and `model.request` emit
    /// durable [`SuspensionRequest::ConfirmationRequired`] suspensions instead
    /// of failing closed with a bare permission denial.
    pub durable_confirmations: bool,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            model: String::new(),
            params: ModelParams::default(),
            max_turns: None,
            max_compaction_reprojections: DEFAULT_MAX_COMPACTION_REPROJECTIONS,
            system_prompt: SystemPrompt::default(),
            permission_mode: PermissionMode::default(),
            permission_policy: None,
            permission_broker: None,
            durable_confirmations: false,
        }
    }
}

/// A pi-style minimal agent blueprint: provider + tools + hooks + middleware.
///
/// Each call to [`Agent::start`] produces a dedicated `(RunHandle, SteerHandle)`
/// pair. Only one run may be active at a time on an `Agent` (or its clones).
#[derive(Clone)]
pub struct Agent {
    pub(crate) provider: Arc<dyn ModelProvider>,
    pub(crate) tools: Vec<Arc<dyn Tool>>,
    pub(crate) toolkit: Option<Toolkit>,
    pub(crate) active_turn_toolkit: Arc<RwLock<Option<Toolkit>>>,
    pub(crate) hooks: HookRegistry,
    pub(crate) middlewares: MiddlewareRegistry,
    pub(crate) projector: Arc<dyn RequestProjector>,
    pub(crate) invocation_context: Option<InvocationContext>,
    pub(crate) operation_commit: Option<Arc<dyn OperationCommitPort>>,
    pub(crate) effect_commit: Option<Arc<dyn EffectCommitPort>>,
    pub(crate) model_switch: Option<ModelSwitchSlot>,
    pub(crate) config: AgentConfig,
    in_flight: Arc<AtomicBool>,
}

/// Builder for [`Agent`].
#[derive(Clone)]
pub struct AgentBuilder {
    provider: Arc<dyn ModelProvider>,
    model: String,
    tools: Vec<Arc<dyn Tool>>,
    toolkit: Option<Toolkit>,
    hooks: HookRegistry,
    middlewares: MiddlewareRegistry,
    projector: Arc<dyn RequestProjector>,
    invocation_context: Option<InvocationContext>,
    operation_commit: Option<Arc<dyn OperationCommitPort>>,
    effect_commit: Option<Arc<dyn EffectCommitPort>>,
    model_switch: Option<ModelSwitchSlot>,
    params: ModelParams,
    max_turns: Option<usize>,
    max_compaction_reprojections: usize,
    system_prompt: SystemPrompt,
    permission_mode: PermissionMode,
    permission_policy: Option<Arc<dyn PermissionPolicy>>,
    permission_broker: Option<Arc<dyn PermissionBroker>>,
    durable_confirmations: bool,
}

impl AgentBuilder {
    pub fn tool(mut self, tool: Arc<dyn Tool>) -> Self {
        self.tools.push(tool);
        self
    }

    pub fn tools(mut self, tools: impl IntoIterator<Item = Arc<dyn Tool>>) -> Self {
        self.tools.extend(tools);
        self
    }

    /// When set, the toolkit owns tool visibility and execution and takes
    /// precedence over `tool`/`tools` if both are configured.
    pub fn toolkit(mut self, toolkit: Toolkit) -> Self {
        self.toolkit = Some(toolkit);
        self
    }

    pub fn permission_mode(mut self, mode: PermissionMode) -> Self {
        self.permission_mode = mode;
        self
    }

    pub fn permission_policy(mut self, policy: Arc<dyn PermissionPolicy>) -> Self {
        self.permission_policy = Some(policy);
        self
    }

    pub fn permission_broker(mut self, broker: Arc<dyn PermissionBroker>) -> Self {
        self.permission_broker = Some(broker);
        self
    }

    /// Enable or disable durable [`SuspensionRequest::ConfirmationRequired`]
    /// suspensions when no synchronous [`PermissionBroker`] is installed.
    pub fn durable_confirmations(mut self, enabled: bool) -> Self {
        self.durable_confirmations = enabled;
        self
    }

    pub fn hook(mut self, hook: Arc<dyn Hook>) -> Self {
        self.hooks.add(hook);
        self
    }

    pub fn hooks(mut self, hooks: HookRegistry) -> Self {
        self.hooks = hooks;
        self
    }

    pub fn middleware(mut self, middleware: Arc<dyn Middleware>) -> Self {
        self.middlewares.add(middleware);
        self
    }

    pub fn middlewares(mut self, middlewares: MiddlewareRegistry) -> Self {
        self.middlewares = middlewares;
        self
    }

    pub fn params(mut self, params: ModelParams) -> Self {
        self.params = params;
        self
    }

    pub fn max_turns(mut self, max_turns: usize) -> Self {
        self.max_turns = Some(max_turns);
        self
    }

    pub fn max_compaction_reprojections(mut self, limit: usize) -> Self {
        self.max_compaction_reprojections = limit;
        self
    }

    /// Install a custom zero-I/O [`RequestProjector`] invoked at the start of
    /// every model attempt (initial call and compaction re-projections).
    pub fn projector(mut self, projector: Arc<dyn RequestProjector>) -> Self {
        self.projector = projector;
        self
    }

    /// Attach an [`InvocationContext`] supplying invocation identity, control
    /// metadata, state snapshot, and services.
    pub fn invocation_context(mut self, ctx: InvocationContext) -> Self {
        self.invocation_context = Some(ctx);
        self
    }

    /// Attach an [`OperationCommitPort`] for write-ahead batch intent and
    /// per-call outcome commits at the loop boundary.
    pub fn operation_commit_port(mut self, port: Arc<dyn OperationCommitPort>) -> Self {
        self.operation_commit = Some(port);
        self
    }

    /// Attach an [`EffectCommitPort`] invoked with deterministically merged
    /// batch effects after each tool batch finishes or suspends.
    pub fn effect_commit_port(mut self, port: Arc<dyn EffectCommitPort>) -> Self {
        self.effect_commit = Some(port);
        self
    }

    /// Attach a [`ModelSwitchSlot`] checked at the start of every turn before
    /// assembling the model request.
    pub fn model_switch(mut self, slot: ModelSwitchSlot) -> Self {
        self.model_switch = Some(slot);
        self
    }

    pub fn system_prompt(mut self, system_prompt: SystemPrompt) -> Self {
        self.system_prompt = system_prompt;
        self
    }

    pub fn build(self) -> Agent {
        Agent {
            provider: self.provider,
            tools: self.tools,
            toolkit: self.toolkit,
            active_turn_toolkit: Arc::new(RwLock::new(None)),
            hooks: self.hooks,
            middlewares: self.middlewares,
            projector: self.projector,
            invocation_context: self.invocation_context,
            operation_commit: self.operation_commit,
            effect_commit: self.effect_commit,
            model_switch: self.model_switch,
            config: AgentConfig {
                model: self.model,
                params: self.params,
                max_turns: self.max_turns,
                max_compaction_reprojections: self.max_compaction_reprojections,
                system_prompt: self.system_prompt,
                permission_mode: self.permission_mode,
                permission_policy: self.permission_policy,
                permission_broker: self.permission_broker,
                durable_confirmations: self.durable_confirmations,
            },
            in_flight: Arc::new(AtomicBool::new(false)),
        }
    }
}

/// Parameters for executing a single resumed tool call via
/// [`Agent::execute_resumed_tool`].
pub struct ResumedToolRequest {
    pub call_id: String,
    pub tool_name: String,
    pub arguments: serde_json::Value,
    pub execution: crate::execution::ExecutionRef,
    pub resume: ToolResumeContext,
    pub cancel: CancellationToken,
    pub updates: Option<ToolUpdateSender>,
}

/// Outcome of executing a single resumed tool call via
/// [`Agent::execute_resumed_tool`].
#[derive(Debug, Clone)]
pub enum ResumedToolOutcome {
    Completed { result: ToolResult },
    Suspended { request: SuspensionRequest },
    Cancelled,
}

impl Agent {
    pub fn builder(provider: Arc<dyn ModelProvider>, model: impl Into<String>) -> AgentBuilder {
        AgentBuilder {
            provider,
            model: model.into(),
            tools: Vec::new(),
            toolkit: None,
            hooks: HookRegistry::new(),
            middlewares: MiddlewareRegistry::new(),
            projector: Arc::new(IdentityRequestProjector),
            invocation_context: None,
            operation_commit: None,
            effect_commit: None,
            model_switch: None,
            params: ModelParams::default(),
            max_turns: None,
            max_compaction_reprojections: DEFAULT_MAX_COMPACTION_REPROJECTIONS,
            system_prompt: SystemPrompt::default(),
            permission_mode: PermissionMode::default(),
            permission_policy: None,
            permission_broker: None,
            durable_confirmations: false,
        }
    }

    pub fn new(
        provider: Arc<dyn ModelProvider>,
        tools: Vec<Arc<dyn Tool>>,
        hooks: HookRegistry,
        config: AgentConfig,
    ) -> Self {
        Self {
            provider,
            tools,
            toolkit: None,
            active_turn_toolkit: Arc::new(RwLock::new(None)),
            hooks,
            middlewares: MiddlewareRegistry::new(),
            projector: Arc::new(IdentityRequestProjector),
            invocation_context: None,
            operation_commit: None,
            effect_commit: None,
            model_switch: None,
            config,
            in_flight: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Current model parameters, for callers that derive a specialized agent.
    pub fn params(&self) -> &ModelParams {
        &self.config.params
    }

    /// Clone this agent with fresh per-run state so derived agents do not
    /// share `in_flight` or `active_turn_toolkit` guards with the parent.
    fn derive(&self) -> Agent {
        let mut derived = self.clone();
        derived.in_flight = Arc::new(AtomicBool::new(false));
        derived.active_turn_toolkit = Arc::new(RwLock::new(None));
        derived
    }

    /// Clone this agent with replacement model parameters.
    pub fn with_params(&self, params: ModelParams) -> Agent {
        let mut derived = self.derive();
        derived.config.params = params;
        derived
    }

    /// Clone this agent with durable confirmation suspensions enabled or disabled.
    pub fn with_durable_confirmations(&self, enabled: bool) -> Agent {
        let mut derived = self.derive();
        derived.config.durable_confirmations = enabled;
        derived
    }

    /// Clone this agent wired to a turn-boundary [`ModelSwitchSlot`].
    pub fn with_model_switch(&self, slot: ModelSwitchSlot) -> Agent {
        let mut derived = self.derive();
        derived.model_switch = Some(slot);
        derived
    }

    /// Borrow the [`ModelSwitchSlot`] attached to this agent, if any.
    pub fn model_switch_slot(&self) -> Option<&ModelSwitchSlot> {
        self.model_switch.as_ref()
    }

    /// Snapshot of the most recent `model_call` [`MiddlewareReport`] recorded
    /// by this agent's middleware registry, if any.
    pub fn last_middleware_report(&self) -> Option<crate::middleware::MiddlewareReport> {
        self.middlewares.last_report()
    }

    /// Clone this agent wired to a per-invocation [`InvocationContext`] and
    /// optional write-ahead operation / effect commit ports.
    pub fn with_execution_context(
        &self,
        invocation: InvocationContext,
        operation_commit: Option<Arc<dyn OperationCommitPort>>,
        effect_commit: Option<Arc<dyn EffectCommitPort>>,
    ) -> Agent {
        let mut derived = self.derive();
        derived.invocation_context = Some(invocation);
        derived.operation_commit = operation_commit;
        derived.effect_commit = effect_commit;
        derived
    }

    /// Clone this agent with one additional tool registered either in its
    /// toolkit (preserving group activation state) or its plain tool list.
    pub fn with_additional_tool(&self, tool: Arc<dyn Tool>) -> Agent {
        let mut derived = self.derive();
        match &mut derived.toolkit {
            Some(toolkit) => derived.toolkit = Some(toolkit.with_tool(tool)),
            None => derived.tools.push(tool),
        }
        derived
    }

    /// Clone this agent with `tool` installed in place of any existing tools
    /// with the same name (or appended when the name is unused), whether the
    /// agent uses a toolkit or a plain tool list.
    pub fn with_replaced_tool(&self, tool: Arc<dyn Tool>) -> Agent {
        let mut derived = self.derive();
        match &mut derived.toolkit {
            Some(toolkit) => derived.toolkit = Some(toolkit.with_replaced_tool(tool)),
            None => {
                let name = tool.name().to_string();
                let mut tools = Vec::with_capacity(derived.tools.len() + 1);
                let mut replaced = false;
                for existing in derived.tools {
                    if existing.name() == name {
                        if !replaced {
                            tools.push(tool.clone());
                            replaced = true;
                        }
                    } else {
                        tools.push(existing);
                    }
                }
                if !replaced {
                    tools.push(tool);
                }
                derived.tools = tools;
            }
        }
        derived
    }

    /// Origin stamped for `name`, if the tool is registered.
    pub fn tool_origin(&self, name: &str) -> Option<ToolOrigin> {
        if let Some(toolkit) = &self.toolkit {
            return toolkit.origin_of(name);
        }
        self.tools
            .iter()
            .any(|tool| tool.name() == name)
            .then_some(ToolOrigin::Builtin)
    }

    /// Borrow the hook registry attached to this agent.
    pub fn hook_registry(&self) -> &HookRegistry {
        &self.hooks
    }

    /// Borrow the middleware registry attached to this agent.
    pub fn middleware_registry(&self) -> &MiddlewareRegistry {
        &self.middlewares
    }

    /// Execute one tool through the normal pipeline (coercion/validation,
    /// typed hooks, permission policy/broker, middleware, timeout, cancel and
    /// panic isolation, after hooks) against all registered tools including
    /// Hidden ones. Cancellation returns an error; preflight and denial
    /// failures return `Ok(ToolResult)`.
    pub async fn execute_nested_tool(
        &self,
        tool_name: &str,
        arguments: serde_json::Value,
        call_id: Option<String>,
        depth: usize,
        cancel: CancellationToken,
    ) -> Result<ToolResult, LoomError> {
        let active_toolkit = self
            .active_turn_toolkit
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let (tools, origins) = match active_toolkit.as_ref().or(self.toolkit.as_ref()) {
            Some(toolkit) => {
                let pairs = toolkit.nested_tools_with_origins();
                let mut tools = Vec::with_capacity(pairs.len());
                let mut origins = HashMap::with_capacity(pairs.len());
                for (tool, origin) in pairs {
                    origins.insert(tool.name().to_string(), origin);
                    tools.push(tool);
                }
                (tools, origins)
            }
            None => (self.tools.clone(), HashMap::new()),
        };
        let call_id = call_id.unwrap_or_else(|| format!("nested-{tool_name}"));
        let invocation = self
            .invocation_context
            .as_ref()
            .map(|ctx| ctx.with_cancel(cancel.clone()))
            .unwrap_or_else(|| InvocationContext::minimal(cancel.clone()));
        let op_exec = invocation
            .execution_ref()
            .for_nested_operation(invocation.next_operation_id());
        let exec = ToolExec {
            tools,
            origins,
            hooks: self.hooks.clone(),
            middlewares: self.middlewares.clone(),
            config: self.config.clone(),
            cancel: cancel.clone(),
            nested_depth: depth,
            invocation,
            operation_commit: self.operation_commit.clone(),
            effect_commit: self.effect_commit.clone(),
            resume_contexts: HashMap::new(),
        };
        match preflight_tool_call(
            &exec,
            call_id,
            tool_name.to_string(),
            arguments,
            None,
            &op_exec,
        )
        .await
        {
            PreflightOutcome::Cancelled => Err(LoomError::cancel()),
            PreflightOutcome::Abort { error } => Err(error),
            PreflightOutcome::Result { mut result } => {
                crate::tool_failure::finalize_preflight_result(&mut result);
                Ok(result)
            }
            PreflightOutcome::Suspend { request, .. } => {
                let mut result = ToolResult::error_kind(
                    ErrorKind::Permission,
                    format!(
                        "tool call denied: approval required: {}",
                        match &request {
                            SuspensionRequest::ConfirmationRequired { reason, .. } => {
                                reason.as_str()
                            }
                            _ => "confirmation required",
                        }
                    ),
                );
                crate::tool_failure::finalize_preflight_result(&mut result);
                Ok(result)
            }
            PreflightOutcome::Execute {
                tool,
                call,
                approved,
                ..
            } => match execute_tool_call(exec, tool, call, None, op_exec, 1, approved).await {
                ToolOutcome::Cancelled => Err(LoomError::cancel()),
                ToolOutcome::Done {
                    result,
                    post_delivery,
                    ..
                } => {
                    let result = *result;
                    post_delivery.run(&result);
                    Ok(result)
                }
            },
        }
    }

    /// Execute a single resumed tool call with its pre-validated
    /// [`ToolResumeContext`], preserving the original `execution` and
    /// `operation_id` while running schema validation, TOCTOU digest checks,
    /// tool-call middleware, timeout/cancel/panic isolation, and durable
    /// intent/outcome/effect commits.
    pub async fn execute_resumed_tool(
        &self,
        request: ResumedToolRequest,
    ) -> Result<ResumedToolOutcome, LoomError> {
        let ResumedToolRequest {
            call_id,
            tool_name,
            mut arguments,
            execution,
            resume,
            cancel,
            updates,
        } = request;
        let (tools, origins) = match self.toolkit.as_ref() {
            Some(toolkit) => {
                let pairs = toolkit.active_tools_with_origins();
                let mut tools = Vec::with_capacity(pairs.len());
                let mut origins = HashMap::with_capacity(pairs.len());
                for (tool, origin) in pairs {
                    origins.insert(tool.name().to_string(), origin);
                    tools.push(tool);
                }
                (tools, origins)
            }
            None => (self.tools.clone(), HashMap::new()),
        };
        let Some(tool) = tools.iter().find(|t| t.name() == tool_name).cloned() else {
            let mut result = ToolResult::error_kind(
                ErrorKind::InvalidRequest,
                format!("unknown tool: {tool_name}"),
            );
            crate::tool_failure::finalize_preflight_result(&mut result);
            return Ok(ResumedToolOutcome::Completed { result });
        };
        let pre_digest = canonical_arguments_digest(&arguments);
        if let Some(result) = coerce_and_validate(&tool, &tool_name, &mut arguments) {
            return Ok(ResumedToolOutcome::Completed { result });
        }
        let digest = canonical_arguments_digest(&arguments);
        if digest != pre_digest {
            return Err(LoomError::new(
                ErrorKind::Conflict,
                format!(
                    "resumed tool `{tool_name}` arguments changed during schema validation (argument digest mismatch)"
                ),
            )
            .with_retryable(false)
            .with_details(serde_json::json!({
                "code": "argument_digest_mismatch",
                "expected": pre_digest,
                "actual": digest,
            })));
        }
        let attempt = resume.attempt;
        let approved = ApprovedCall {
            tool_name: tool_name.clone(),
            digest: digest.clone(),
        };
        if let Some(port) = &self.operation_commit {
            port.commit_intents(vec![OperationIntentRecord {
                execution: execution.clone(),
                tool_call_id: call_id.clone(),
                tool_name: tool_name.clone(),
                source_ordinal: 0,
                attempt,
                argument_digest: digest,
                arguments: Some(arguments.clone()),
                policy_fingerprint: None,
                extension_generation: None,
                replay_safety: tool.replay_safety(),
            }])
            .await?;
        }
        let invocation = self
            .invocation_context
            .as_ref()
            .map(|ctx| ctx.with_cancel(cancel.clone()))
            .unwrap_or_else(|| InvocationContext::minimal(cancel.clone()));
        let mut resume_contexts = HashMap::new();
        resume_contexts.insert(call_id.clone(), resume);
        let exec = ToolExec {
            tools,
            origins,
            hooks: self.hooks.clone(),
            middlewares: self.middlewares.clone(),
            config: self.config.clone(),
            cancel: cancel.clone(),
            nested_depth: 0,
            invocation,
            operation_commit: self.operation_commit.clone(),
            effect_commit: self.effect_commit.clone(),
            resume_contexts,
        };
        let call_ctx = crate::hooks::ToolCallContext::new(
            call_id.clone(),
            tool_name.clone(),
            arguments,
            cancel.child_token(),
        );
        match execute_tool_call(
            exec,
            tool,
            call_ctx,
            updates,
            execution.clone(),
            attempt,
            approved,
        )
        .await
        {
            ToolOutcome::Cancelled => {
                if let Some(port) = &self.operation_commit {
                    port.commit_outcome(OperationOutcomeRecord {
                        execution,
                        tool_call_id: call_id,
                        tool_name,
                        attempt,
                        status: OperationOutcomeStatus::Cancelled,
                        result: None,
                        error_kind: Some(ErrorKind::Cancelled),
                        artifacts: Vec::new(),
                        suspension: None,
                    })
                    .await?;
                }
                Ok(ResumedToolOutcome::Cancelled)
            }
            ToolOutcome::Done {
                result,
                effects,
                post_delivery,
            } => {
                let result = *result;
                let effects = *effects;
                let suspended_req = effects.suspension.clone();
                let is_suspended = suspended_req.is_some();
                if let Some(port) = &self.operation_commit {
                    let status = if is_suspended {
                        OperationOutcomeStatus::Interrupted {
                            outcome_unknown: false,
                        }
                    } else {
                        match result.error_kind_of() {
                            Some(
                                ErrorKind::Permission
                                | ErrorKind::PolicyUnavailable
                                | ErrorKind::ToolUnavailable
                                | ErrorKind::ApprovalTimeout
                                | ErrorKind::UserRejected
                                | ErrorKind::SuspensionExpired,
                            ) => OperationOutcomeStatus::Denied,
                            Some(ErrorKind::Cancelled) => OperationOutcomeStatus::Cancelled,
                            Some(ErrorKind::ToolTimeout) => OperationOutcomeStatus::TimedOut,
                            _ => OperationOutcomeStatus::Completed,
                        }
                    };
                    let artifacts = if is_suspended {
                        Vec::new()
                    } else {
                        effects.artifacts.clone()
                    };
                    port.commit_outcome(OperationOutcomeRecord {
                        execution: execution.clone(),
                        tool_call_id: call_id,
                        tool_name,
                        attempt,
                        status,
                        result: if is_suspended {
                            None
                        } else {
                            Some(result.clone())
                        },
                        error_kind: if is_suspended {
                            None
                        } else {
                            result.error_kind_of()
                        },
                        artifacts,
                        suspension: suspended_req.clone(),
                    })
                    .await?;
                }
                let merged = merge_batch_effects(std::slice::from_ref(&effects))?;
                let should_commit = !merged.state.is_empty()
                    || !merged.artifacts.is_empty()
                    || !merged.suspensions.is_empty();
                if should_commit && let Some(effect_port) = &self.effect_commit {
                    effect_port.commit_effects(execution, merged).await?;
                }
                if let Some(request) = suspended_req {
                    Ok(ResumedToolOutcome::Suspended { request })
                } else {
                    post_delivery.run(&result);
                    Ok(ResumedToolOutcome::Completed { result })
                }
            }
        }
    }

    /// Starts a run on this agent, returning a dedicated `(RunHandle, SteerHandle)`.
    ///
    /// Rejects concurrent runs on the same `Agent` (or clones sharing its
    /// in-flight guard) with [`ErrorKind::InvalidRequest`]. Dropping the
    /// returned [`RunHandle`] synchronously cancels the run, closes steering
    /// acceptance, and releases the in-flight guard.
    pub fn start(
        &self,
        context: Vec<Message>,
        input: impl Into<AgentInput>,
        cancel: CancellationToken,
    ) -> Result<(RunHandle, SteerHandle), LoomError> {
        self.start_with_resume(context, input, HashMap::new(), cancel)
    }

    /// Variant of [`Self::start`] carrying pre-resolved [`ToolResumeContext`]
    /// entries keyed by `tool_call_id`.
    pub fn start_with_resume(
        &self,
        context: Vec<Message>,
        input: impl Into<AgentInput>,
        resume_contexts: HashMap<String, ToolResumeContext>,
        cancel: CancellationToken,
    ) -> Result<(RunHandle, SteerHandle), LoomError> {
        if self
            .in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                "agent is already running",
            ));
        }
        let agent = self.clone();
        let in_flight = Arc::clone(&self.in_flight);
        let run_cancel = cancel.child_token();
        let control = Arc::new(RunControl::new(run_cancel.clone()));
        let steering = SteerHandle::new();
        let steering_for_stream = steering.clone();
        let control_for_stream = Arc::clone(&control);
        let input: AgentInput = input.into();
        let run_span = tracing::debug_span!(
            "agent.run",
            model = %agent.config.model,
            provider = %agent.provider.name(),
        );
        let mut inner = loop_runner::run_agent_loop(
            agent,
            context,
            input,
            resume_contexts,
            run_cancel,
            control_for_stream,
            steering_for_stream,
        );

        let stream = Box::pin(async_stream::stream! {
            while let Some(envelope) = inner.next().instrument(run_span.clone()).await {
                yield envelope;
            }
        });
        Ok((
            RunHandle::new(stream, control, steering.clone(), in_flight),
            steering,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::ModelEvent;
    use crate::provider::{ModelRequest, ModelStream};
    use async_trait::async_trait;

    struct DummyProvider;

    impl ModelProvider for DummyProvider {
        fn name(&self) -> &str {
            "dummy"
        }

        fn stream(&self, _request: ModelRequest) -> ModelStream {
            Box::pin(futures::stream::iter(vec![ModelEvent::Message(
                Message::assistant_text("ok"),
            )]))
        }
    }

    struct DummyTool(&'static str);

    #[async_trait]
    impl Tool for DummyTool {
        fn name(&self) -> &str {
            self.0
        }

        fn description(&self) -> &str {
            "dummy"
        }

        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }

        async fn execute(
            &self,
            _args: serde_json::Value,
            _ctx: crate::tool::ToolContext,
        ) -> ToolResult {
            ToolResult::text("ok")
        }
    }

    #[test]
    fn all_with_derivations_isolate_per_run_guards() {
        let base = Agent::builder(Arc::new(DummyProvider), "model")
            .tool(Arc::new(DummyTool("t")))
            .build();
        base.in_flight.store(true, Ordering::Release);
        *base.active_turn_toolkit.write().unwrap() = Some(Toolkit::new(vec![], vec![]));

        let derived_agents = [
            base.with_params(ModelParams::default()),
            base.with_durable_confirmations(true),
            base.with_model_switch(ModelSwitchSlot::new()),
            base.with_execution_context(
                InvocationContext::minimal(CancellationToken::new()),
                None,
                None,
            ),
            base.with_additional_tool(Arc::new(DummyTool("extra"))),
            base.with_replaced_tool(Arc::new(DummyTool("t"))),
        ];

        for (idx, derived) in derived_agents.iter().enumerate() {
            assert!(
                !Arc::ptr_eq(&derived.in_flight, &base.in_flight),
                "derivation {idx} shared in_flight guard"
            );
            assert!(
                !derived.in_flight.load(Ordering::Acquire),
                "derivation {idx} inherited active in_flight flag"
            );
            assert!(
                !Arc::ptr_eq(&derived.active_turn_toolkit, &base.active_turn_toolkit),
                "derivation {idx} shared active_turn_toolkit"
            );
            assert!(
                derived.active_turn_toolkit.read().unwrap().is_none(),
                "derivation {idx} inherited active_turn_toolkit"
            );
        }
    }
}
