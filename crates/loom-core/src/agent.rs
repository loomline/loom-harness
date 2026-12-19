use std::collections::{HashMap, VecDeque};
use std::panic::AssertUnwindSafe;
use std::sync::{Arc, Mutex};

use futures::future::Either;
use futures::{FutureExt, StreamExt};
use tracing::Instrument;

use crate::assistant::PartialAssistant;
use crate::cancellation::CancellationToken;
use crate::error::{ErrorKind, ErrorPhase, LoomError};
use crate::event::{AgentEndReason, AgentEvent, ModelEvent};
use crate::guard::{guard_hook, guard_sync, guarded, panic_error};
use crate::hooks::{ContextTransform, Hook, HookDecision, HookEvent, HookRegistry, RequestContext};
use crate::message::{AgentInput, ContentBlock, Message, Role, StopReason, ToolResult};
use crate::middleware::{Middleware, MiddlewareRegistry};
use crate::permission::{PermissionBroker, PermissionMode, PermissionPolicy};
use crate::prompt::SystemPrompt;
use crate::provider::{ModelParams, ModelProvider, ModelRequest, ModelStream};
use crate::tool::{Tool, ToolDefinition, ToolOrigin};
use crate::tool_batch::{ToolBatchEvent, ToolCallSpec, run_tool_batch};
use crate::tool_exec::{
    PreflightOutcome, ToolExec, ToolOutcome, execute_tool_call, preflight_tool_call,
};
use crate::toolkit::Toolkit;

/// Stream of events emitted by an [`Agent`] run.
pub type AgentRun = futures::stream::BoxStream<'static, AgentEvent>;

/// Configuration for an [`Agent`]. `Debug` is omitted because policies and
/// brokers are trait objects.
#[derive(Clone, Default)]
pub struct AgentConfig {
    pub model: String,
    pub params: ModelParams,
    pub max_turns: Option<usize>,
    pub system_prompt: SystemPrompt,
    pub permission_mode: PermissionMode,
    pub permission_policy: Option<Arc<dyn PermissionPolicy>>,
    pub permission_broker: Option<Arc<dyn PermissionBroker>>,
}

/// Queue of user inputs injected between turns (pi-style steering).
#[derive(Clone, Default)]
pub struct SteeringQueue {
    inner: Arc<Mutex<VecDeque<AgentInput>>>,
}

impl SteeringQueue {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&self, input: impl Into<AgentInput>) {
        let mut queue = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        queue.push_back(input.into());
    }

    pub fn drain_all(&self) -> Vec<AgentInput> {
        let mut queue = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        queue.drain(..).collect()
    }

    pub fn is_empty(&self) -> bool {
        let queue = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        queue.is_empty()
    }
}

/// A pi-style minimal agent loop: provider stream + tools + hooks + steering.
#[derive(Clone)]
pub struct Agent {
    provider: Arc<dyn ModelProvider>,
    tools: Vec<Arc<dyn Tool>>,
    toolkit: Option<Toolkit>,
    hooks: HookRegistry,
    middlewares: MiddlewareRegistry,
    config: AgentConfig,
    steering: SteeringQueue,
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
    params: ModelParams,
    max_turns: Option<usize>,
    system_prompt: SystemPrompt,
    permission_mode: PermissionMode,
    permission_policy: Option<Arc<dyn PermissionPolicy>>,
    permission_broker: Option<Arc<dyn PermissionBroker>>,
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

    pub fn system_prompt(mut self, system_prompt: SystemPrompt) -> Self {
        self.system_prompt = system_prompt;
        self
    }

    pub fn build(self) -> Agent {
        Agent {
            provider: self.provider,
            tools: self.tools,
            toolkit: self.toolkit,
            hooks: self.hooks,
            middlewares: self.middlewares,
            config: AgentConfig {
                model: self.model,
                params: self.params,
                max_turns: self.max_turns,
                system_prompt: self.system_prompt,
                permission_mode: self.permission_mode,
                permission_policy: self.permission_policy,
                permission_broker: self.permission_broker,
            },
            steering: SteeringQueue::new(),
        }
    }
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
            params: ModelParams::default(),
            max_turns: None,
            system_prompt: SystemPrompt::default(),
            permission_mode: PermissionMode::default(),
            permission_policy: None,
            permission_broker: None,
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
            hooks,
            middlewares: MiddlewareRegistry::new(),
            config,
            steering: SteeringQueue::new(),
        }
    }

    pub fn steer(&self, input: impl Into<AgentInput>) {
        self.steering.push(input);
    }

    /// Current model parameters, for callers that derive a specialized agent.
    pub fn params(&self) -> &ModelParams {
        &self.config.params
    }

    /// Clone this agent with replacement model parameters.
    pub fn with_params(&self, params: ModelParams) -> Agent {
        let mut derived = self.clone();
        derived.config.params = params;
        derived
    }

    /// Clone this agent with one additional tool registered either in its
    /// toolkit (preserving group activation state) or its plain tool list.
    pub fn with_additional_tool(&self, tool: Arc<dyn Tool>) -> Agent {
        let mut derived = self.clone();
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
        let mut derived = self.clone();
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
            return toolkit.origin_of(name).cloned();
        }
        self.tools
            .iter()
            .any(|tool| tool.name() == name)
            .then_some(ToolOrigin::Builtin)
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
        let (tools, origins) = match &self.toolkit {
            Some(toolkit) => {
                let pairs = toolkit.all_tools_with_origins();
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
        let exec = ToolExec {
            tools,
            origins,
            hooks: self.hooks.clone(),
            middlewares: self.middlewares.clone(),
            config: self.config.clone(),
            cancel: cancel.clone(),
            nested_depth: depth,
        };
        match preflight_tool_call(&exec, call_id, tool_name.to_string(), arguments).await {
            PreflightOutcome::Cancelled => Err(LoomError::cancel()),
            PreflightOutcome::Result { result } => Ok(result),
            PreflightOutcome::Execute { tool, call, .. } => {
                match execute_tool_call(exec, tool, call, None).await {
                    ToolOutcome::Cancelled => Err(LoomError::cancel()),
                    ToolOutcome::Done { result } => Ok(result),
                }
            }
        }
    }

    /// Lazily runs the loop; the returned stream drives execution when polled.
    pub fn run(
        &self,
        context: Vec<Message>,
        input: impl Into<AgentInput>,
        cancel: CancellationToken,
    ) -> AgentRun {
        let agent = self.clone();
        let mut input: AgentInput = input.into();
        // Libraries only emit spans; the host installs any subscriber/exporter.
        // `debug_span!` keeps default filtering quiet so embedding hosts are
        // not flooded unless they opt in.
        let run_span = tracing::debug_span!(
            "agent.run",
            model = %agent.config.model,
            provider = %agent.provider.name(),
        );
        let mut inner = Box::pin(async_stream::stream! {
            let Agent {
                provider,
                tools,
                toolkit,
                hooks,
                middlewares,
                config,
                steering,
            } = agent;
            // With no middleware registered the stream definitely comes from
            // the provider; otherwise a poll panic may originate in a
            // middleware-returned stream, so keep the attribution neutral.
            let stream_owner = if middlewares.is_empty() {
                "model provider"
            } else {
                "model stream"
            };

            yield AgentEvent::AgentStart;
            if let Err(e) = guard_hook(hooks.emit(&HookEvent::AgentStart)).await {
                let _ = guard_hook(
                    hooks.emit(&HookEvent::AgentEnd {
                        reason: AgentEndReason::Error,
                    }),
                )
                .await;
                yield AgentEvent::Error { error: e };
                yield AgentEvent::AgentEnd { reason: AgentEndReason::Error };
                return;
            }

            if let Err(e) = guard_hook(hooks.transform_input(&mut input)).await {
                let _ = guard_hook(
                    hooks.emit(&HookEvent::AgentEnd {
                        reason: AgentEndReason::Error,
                    }),
                )
                .await;
                yield AgentEvent::Error { error: e };
                yield AgentEvent::AgentEnd { reason: AgentEndReason::Error };
                return;
            }

            let mut messages = context;
            let mut initial_message = if !input.is_empty() {
                let message = input.to_user_message();
                messages.push(message.clone());
                Some(message)
            } else {
                None
            };
            let mut pending_user_events: Vec<Message> = Vec::new();
            let mut undelivered_steers: Vec<AgentInput> = Vec::new();

            let mut turn: usize = 0;
            let mut assistant: Option<PartialAssistant> = None;
            let mut turn_open = false;
            let mut open_turn = 0usize;
            let mut turn_end_hook_attempted = false;

            let end_reason = 'run: loop {
                if cancel.is_cancelled() {
                    break 'run AgentEndReason::Cancelled;
                }
                if let Some(max) = config.max_turns
                    && turn >= max
                {
                    break 'run AgentEndReason::MaxTurns;
                }
                turn += 1;
                let turn_span = tracing::debug_span!("agent.turn", turn);
                // Drain steering only once the turn is committed to run; if a
                // later setup step aborts this turn, the inputs are re-queued
                // in the cleanup below instead of being lost.
                if turn > 1 {
                    for input in steering.drain_all() {
                        let message = input.to_user_message();
                        messages.push(message.clone());
                        pending_user_events.push(message);
                        undelivered_steers.push(input);
                    }
                }

                // System prompt is assembled fresh per turn: config sections,
                // hook mutation, middleware wrapping, then rendered for the wire.
                let mut prompt = config.system_prompt.clone();
                if let Err(e) = guard_hook(hooks.on_system_prompt(&mut prompt.sections))
                    .instrument(turn_span.clone())
                    .await
                {
                    yield AgentEvent::Error { error: e };
                    break 'run AgentEndReason::Error;
                }
                let prompt = match guarded(
                    ErrorPhase::Middleware,
                    "middleware",
                    middlewares.run_system_prompt(prompt, |prompt| Box::pin(async move { prompt })),
                )
                .instrument(turn_span.clone())
                .await
                {
                    Ok(Ok(prompt)) => prompt,
                    Ok(Err(error)) | Err(error) => {
                        yield AgentEvent::Error { error };
                        break 'run AgentEndReason::Error;
                    }
                };
                let turn_toolkit = match &toolkit {
                    Some(toolkit) => {
                        let mut loadout = match guard_sync(ErrorPhase::Tool, "tool loadout", || {
                            toolkit.loadout()
                        }) {
                            Ok(loadout) => loadout,
                            Err(error) => {
                                yield AgentEvent::Error { error };
                                break 'run AgentEndReason::Error;
                            }
                        };
                        if let Err(e) = guard_hook(hooks.tool_loadout(&mut loadout))
                            .instrument(turn_span.clone())
                            .await
                        {
                            yield AgentEvent::Error { error: e };
                            break 'run AgentEndReason::Error;
                        }
                        match guard_sync(ErrorPhase::Tool, "tool loadout", || {
                            toolkit.apply_loadout(loadout)
                        }) {
                            Ok(toolkit) => Some(toolkit),
                            Err(error) => {
                                yield AgentEvent::Error { error };
                                break 'run AgentEndReason::Error;
                            }
                        }
                    }
                    None => None,
                };
                let tool_definitions = match &turn_toolkit {
                    Some(toolkit) => {
                        match guard_sync(ErrorPhase::Tool, "tool definitions", || {
                            toolkit.active_definitions()
                        }) {
                            Ok(definitions) => definitions,
                            Err(error) => {
                                yield AgentEvent::Error { error };
                                break 'run AgentEndReason::Error;
                            }
                        }
                    }
                    None => {
                        match guard_sync(ErrorPhase::Tool, "tool definitions", || {
                            tools
                                .iter()
                                .map(|t| ToolDefinition::from(&t.spec()))
                                .collect::<Vec<_>>()
                        }) {
                            Ok(definitions) => definitions,
                            Err(error) => {
                                yield AgentEvent::Error { error };
                                break 'run AgentEndReason::Error;
                            }
                        }
                    }
                };
                // Context transforms see the complete assembled context and may
                // mutate the working transcript; prompt sections, tools, and
                // params stay visible read-only.
                let mut context = ContextTransform {
                    messages: &mut messages,
                    system_prompt: &prompt,
                    tools: &tool_definitions,
                    params: &config.params,
                };
                if let Err(e) = guard_hook(hooks.transform_context(&mut context))
                    .instrument(turn_span.clone())
                    .await
                {
                    yield AgentEvent::Error { error: e };
                    break 'run AgentEndReason::Error;
                }
                let rendered_system = prompt.render();
                if let Err(e) = guard_hook(
                    hooks.emit(&HookEvent::SystemPromptAssembled {
                        prompt: rendered_system.clone(),
                    }),
                )
                .instrument(turn_span.clone())
                .await
                {
                    yield AgentEvent::Error { error: e };
                    break 'run AgentEndReason::Error;
                }

                // Provider-bound message copy: convert_to_llm rewrites only what
                // the model sees and never mutates the working transcript.
                let mut request_messages = messages.clone();
                let request_context = RequestContext {
                    messages: &messages,
                    system_prompt: &prompt,
                    tools: &tool_definitions,
                    params: &config.params,
                };
                let context_items = match guard_hook(hooks.request_context(&request_context))
                    .instrument(turn_span.clone())
                    .await
                {
                    Ok(items) => items,
                    Err(e) => {
                        yield AgentEvent::Error { error: e };
                        break 'run AgentEndReason::Error;
                    }
                };
                for item in context_items {
                    request_messages.push(
                        Message::new(Role::User, item.content).with_provenance(item.provenance),
                    );
                }
                if let Err(e) = guard_hook(hooks.convert_to_llm(&mut request_messages))
                    .instrument(turn_span.clone())
                    .await
                {
                    yield AgentEvent::Error { error: e };
                    break 'run AgentEndReason::Error;
                }
                let mut request = ModelRequest {
                    model: config.model.clone(),
                    system: if rendered_system.is_empty() {
                        None
                    } else {
                        Some(rendered_system)
                    },
                    messages: request_messages,
                    tools: tool_definitions,
                    params: config.params.clone(),
                    cancel: cancel.clone(),
                };

                match guard_hook(hooks.before_provider_request(&mut request))
                    .instrument(turn_span.clone())
                    .await
                {
                    Ok(HookDecision::Continue) => {}
                    Ok(HookDecision::Deny(reason)) => {
                        yield AgentEvent::Error {
                            error: model_call_denied(&reason),
                        };
                        break 'run AgentEndReason::Error;
                    }
                    // Model calls have no approval channel; fail closed.
                    Ok(HookDecision::Ask(reason)) => {
                        yield AgentEvent::Error {
                            error: model_call_denied(&reason),
                        };
                        break 'run AgentEndReason::Error;
                    }
                    Err(e) => {
                        yield AgentEvent::Error { error: e };
                        break 'run AgentEndReason::Error;
                    }
                }

                yield AgentEvent::TurnStart { turn };
                turn_open = true;
                open_turn = turn;
                turn_end_hook_attempted = false;
                if let Err(e) = guard_hook(hooks.emit(&HookEvent::TurnStart { turn }))
                    .instrument(turn_span.clone())
                    .await
                {
                    yield AgentEvent::Error { error: e };
                    break 'run AgentEndReason::Error;
                }
                if turn == 1 {
                    if let Some(message) = initial_message.take() {
                        yield AgentEvent::MessageStart {
                            message: message.clone(),
                        };
                        yield AgentEvent::MessageEnd { message };
                    }
                } else {
                    for message in std::mem::take(&mut pending_user_events) {
                        yield AgentEvent::MessageStart {
                            message: message.clone(),
                        };
                        yield AgentEvent::MessageEnd { message };
                    }
                }
                undelivered_steers.clear();
                assistant = Some(PartialAssistant::default());
                yield AgentEvent::MessageStart {
                    message: Message::assistant(Vec::new()),
                };
                if let Err(e) = guard_hook(hooks.emit(&HookEvent::ModelCallStart {
                    model: request.model.clone(),
                }))
                .instrument(turn_span.clone())
                .await
                {
                    yield AgentEvent::Error { error: e };
                    break 'run AgentEndReason::Error;
                }

                let assistant = {
                    let model_span = tracing::debug_span!(
                        parent: &turn_span,
                        "model.call",
                        model = %request.model,
                        error = tracing::field::Empty,
                    );
                    let provider_for_call = provider.clone();
                let call_fut = middlewares.run_model_call(request, move |req| {
                    let provider = provider_for_call.clone();
                    Box::pin(async move {
                        // Provider panics are contained here (sync construction)
                        // or in next_or_cancel (stream polling) and surface as a
                        // terminal stream error with phase Stream.
                        match guarded(
                            ErrorPhase::Stream,
                            "model provider",
                            async move { provider.stream(req) },
                        )
                        .await
                        {
                            Ok(stream) => stream,
                            Err(error) => {
                                let stream: ModelStream = Box::pin(futures::stream::once(
                                    async move { ModelEvent::Error(error) },
                                ));
                                stream
                            }
                        }
                    })
                });
                let guarded_call = guarded(ErrorPhase::Middleware, "middleware", call_fut);
                let mut guarded_call = Box::pin(guarded_call);
                let cancel_fut = cancel.cancelled();
                futures::pin_mut!(cancel_fut);
                let mut model_stream = match futures::future::select(
                    guarded_call.as_mut().instrument(model_span.clone()),
                    cancel_fut,
                )
                .await
                {
                    Either::Left((Ok(stream), _)) => stream,
                    Either::Left((Err(error), _)) => {
                        record_model_error(&model_span, &error);
                        yield AgentEvent::Error { error };
                        break 'run AgentEndReason::Error;
                    }
                    Either::Right((_, _)) => break 'run AgentEndReason::Cancelled,
                };

                'stream: loop {
                    match next_or_cancel(&mut model_stream, &cancel, stream_owner)
                        .instrument(model_span.clone())
                        .await
                    {
                        NextEvent::Cancelled => break 'run AgentEndReason::Cancelled,
                        NextEvent::Panicked(error) => {
                            record_model_error(&model_span, &error);
                            yield AgentEvent::Error { error };
                            break 'run AgentEndReason::Error;
                        }
                        NextEvent::Ended => {
                            let error = LoomError::provider(
                                "model stream ended without terminal message",
                            );
                            record_model_error(&model_span, &error);
                            yield AgentEvent::Error { error };
                            break 'run AgentEndReason::Error;
                        }
                        NextEvent::Event(event) => match event {
                            ModelEvent::Message(mut msg) => {
                                if let Some(partial) = assistant.as_mut() {
                                    *partial = PartialAssistant::from_message(&msg);
                                }
                                if let Err(e) = guard_hook(hooks.after_provider_response(&mut msg))
                                    .instrument(turn_span.clone())
                                    .await
                                {
                                    yield AgentEvent::Error { error: e };
                                    break 'run AgentEndReason::Error;
                                }
                                if let Some(partial) = assistant.as_mut() {
                                    *partial = PartialAssistant::from_message(&msg);
                                }
                                if let Err(e) = guard_hook(hooks.emit(&HookEvent::ModelCallEnd {
                                    message: msg.clone(),
                                }))
                                .instrument(turn_span.clone())
                                .await
                                {
                                    yield AgentEvent::Error { error: e };
                                    break 'run AgentEndReason::Error;
                                }
                                messages.push(msg.clone());
                                yield AgentEvent::MessageEnd {
                                    message: msg.clone(),
                                };
                                assistant = None;
                                break 'stream msg;
                            }
                            ModelEvent::Error(error) => {
                                if error.kind == ErrorKind::Cancelled {
                                    break 'run AgentEndReason::Cancelled;
                                }
                                record_model_error(&model_span, &error);
                                yield AgentEvent::Error { error };
                                break 'run AgentEndReason::Error;
                            }
                            ModelEvent::RetryStart {
                                attempt,
                                delay_ms,
                                reason,
                            } => {
                                yield AgentEvent::RetryStart {
                                    attempt,
                                    delay_ms,
                                    reason,
                                };
                            }
                            ModelEvent::RetryEnd { attempt, outcome } => {
                                yield AgentEvent::RetryEnd { attempt, outcome };
                            }
                            ModelEvent::CompactionStart { trigger } => {
                                yield AgentEvent::CompactionStart { trigger };
                            }
                            ModelEvent::CompactionEnd {
                                trigger,
                                outcome,
                                error,
                            } => {
                                yield AgentEvent::CompactionEnd {
                                    trigger,
                                    outcome,
                                    error,
                                };
                            }
                            ModelEvent::ContextReplaced { messages: replacement } => {
                                messages = replacement;
                            }
                            other => {
                                if let Some(delta) = other.to_delta() {
                                    if let Some(partial) = assistant.as_mut() {
                                        partial.apply(&delta);
                                    }
                                    yield AgentEvent::MessageUpdate { delta };
                                }
                            }
                        },
                    }
                }
                };

                let tool_calls: Vec<ToolCallSpec> = assistant
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        ContentBlock::ToolCall {
                            id,
                            name,
                            arguments,
                        } => Some(ToolCallSpec {
                            id: id.clone(),
                            name: name.clone(),
                            arguments: arguments.clone(),
                        }),
                        _ => None,
                    })
                    .collect();
                let has_tool_calls = !tool_calls.is_empty();

                if cancel.is_cancelled() && !has_tool_calls {
                    break 'run AgentEndReason::Cancelled;
                }

                if has_tool_calls {
                    // Snapshot active tools once per batch so every call sees a
                    // consistent set; tool_search activations apply next turn.
                    let (active_tools, origins): (Vec<Arc<dyn Tool>>, HashMap<_, _>) =
                        match &turn_toolkit {
                            Some(toolkit) => {
                                match guard_sync(ErrorPhase::Tool, "active tools", || {
                                    toolkit.active_tools_with_origins()
                                }) {
                                    Ok(pairs) => {
                                        let mut active_tools =
                                            Vec::with_capacity(pairs.len());
                                        let mut origins = HashMap::with_capacity(pairs.len());
                                        for (tool, origin) in pairs {
                                            origins.insert(tool.name().to_string(), origin);
                                            active_tools.push(tool);
                                        }
                                        (active_tools, origins)
                                    }
                                    Err(error) => {
                                        yield AgentEvent::Error { error };
                                        break 'run AgentEndReason::Error;
                                    }
                                }
                            }
                            None => (tools.clone(), HashMap::new()),
                        };
                    let exec = ToolExec {
                        tools: active_tools,
                        origins,
                        hooks: hooks.clone(),
                        middlewares: middlewares.clone(),
                        config: config.clone(),
                        cancel: cancel.clone(),
                        nested_depth: 0,
                    };
                    let mut batch = run_tool_batch(
                        exec,
                        tool_calls,
                        assistant.stop_reason.clone(),
                        turn_span.clone(),
                    );
                    let batch_result = loop {
                        match batch.next().await {
                            Some(ToolBatchEvent::Event(event)) => yield event,
                            Some(ToolBatchEvent::Done { blocks }) => break Ok((blocks, None)),
                            Some(ToolBatchEvent::Cancelled { blocks }) => {
                                break Ok((blocks, Some(AgentEndReason::Cancelled)));
                            }
                            Some(ToolBatchEvent::Failed { error, blocks }) => {
                                break Err((error, blocks));
                            }
                            None => {
                                let error = LoomError::new(
                                    crate::error::ErrorKind::Internal,
                                    "tool batch stream ended without a result",
                                );
                                yield AgentEvent::Error { error };
                                break 'run AgentEndReason::Error;
                            }
                        }
                    };
                    let (blocks, end_reason) = match batch_result {
                        Ok((blocks, reason)) => (blocks, reason),
                        Err((error, blocks)) => {
                            if !blocks.is_empty() {
                                let message = Message::tool_results(blocks);
                                messages.push(message.clone());
                                yield AgentEvent::MessageStart {
                                    message: message.clone(),
                                };
                                yield AgentEvent::MessageEnd { message };
                            }
                            yield AgentEvent::Error { error };
                            break 'run AgentEndReason::Error;
                        }
                    };
                    if !blocks.is_empty() {
                        let message = Message::tool_results(blocks);
                        messages.push(message.clone());
                        yield AgentEvent::MessageStart {
                            message: message.clone(),
                        };
                        yield AgentEvent::MessageEnd { message };
                    }
                    if let Some(reason) = end_reason {
                        break 'run reason;
                    }
                }

                turn_end_hook_attempted = true;
                if let Err(e) = guard_hook(hooks.emit(&HookEvent::TurnEnd { turn }))
                    .instrument(turn_span.clone())
                    .await
                {
                    yield AgentEvent::Error { error: e };
                    break 'run AgentEndReason::Error;
                }
                turn_open = false;
                yield AgentEvent::TurnEnd { turn };

                if has_tool_calls || !steering.is_empty() {
                    continue 'run;
                }

                break 'run AgentEndReason::Completed;
            };

            // Steering drained for an aborted turn setup is still pending work.
            for input in undelivered_steers.drain(..) {
                steering.push(input);
            }
            if let Some(partial) = assistant.take() {
                let stop_reason = match &end_reason {
                    AgentEndReason::Cancelled => StopReason::Cancelled,
                    _ => StopReason::Error,
                };
                let message = partial.finish(stop_reason);
                messages.push(message.clone());
                yield AgentEvent::MessageEnd { message };
            }
            if turn_open {
                if !turn_end_hook_attempted
                    && let Err(e) =
                        guard_hook(hooks.emit(&HookEvent::TurnEnd { turn: open_turn })).await
                {
                    yield AgentEvent::Error { error: e };
                }
                yield AgentEvent::TurnEnd { turn: open_turn };
            }

            match guard_hook(hooks.emit(&HookEvent::AgentEnd {
                reason: end_reason.clone(),
            }))
            .await
            {
                Ok(()) => yield AgentEvent::AgentEnd { reason: end_reason },
                Err(e) => {
                    yield AgentEvent::Error { error: e };
                    yield AgentEvent::AgentEnd {
                        reason: AgentEndReason::Error,
                    };
                }
            }
        });

        // The loop body is an `async_stream::stream!`; instrument the boxed
        // stream at each poll instead of holding a span guard across awaits.
        Box::pin(async_stream::stream! {
            while let Some(event) = inner.next().instrument(run_span.clone()).await {
                yield event;
            }
        })
    }
}

fn model_call_denied(reason: &str) -> LoomError {
    // A deliberate hook denial is a policy failure, not a transient provider
    // error; classifying it as retryable would make callers retry a refusal.
    LoomError::new(
        ErrorKind::Permission,
        format!("model call denied: {reason}"),
    )
}

fn record_model_error(span: &tracing::Span, error: &LoomError) {
    span.record("error", true);
    let _enter = span.enter();
    tracing::debug!(error = %error, "model call failed");
}

enum NextEvent {
    Event(ModelEvent),
    Ended,
    Cancelled,
    Panicked(LoomError),
}

async fn next_or_cancel(
    stream: &mut ModelStream,
    cancel: &CancellationToken,
    what: &str,
) -> NextEvent {
    // When cancellation is already requested, still drain the lifecycle
    // notices a middleware may have queued to explain it (for example
    // `RetryEnd(Cancelled)` after `RetryStart`) so the event stream never
    // leaves a start event unbalanced. Everything else ends the run.
    if cancel.is_cancelled() {
        let next_fut = AssertUnwindSafe(stream.next()).catch_unwind();
        futures::pin_mut!(next_fut);
        return match next_fut.now_or_never() {
            Some(Ok(Some(event @ ModelEvent::RetryEnd { .. })))
            | Some(Ok(Some(event @ ModelEvent::CompactionEnd { .. }))) => NextEvent::Event(event),
            Some(Err(payload)) => {
                NextEvent::Panicked(panic_error(ErrorPhase::Stream, what, payload))
            }
            _ => NextEvent::Cancelled,
        };
    }
    let next_fut = AssertUnwindSafe(stream.next()).catch_unwind();
    futures::pin_mut!(next_fut);
    let cancel_fut = cancel.cancelled();
    futures::pin_mut!(cancel_fut);
    match futures::future::select(next_fut, cancel_fut).await {
        Either::Left((result, _)) => match result {
            Ok(Some(event)) => {
                if !cancel.is_cancelled() {
                    return NextEvent::Event(event);
                }
                match event {
                    // Keep lifecycle closures balanced when cancellation races
                    // a terminal notice; the next poll drains or cancels.
                    ModelEvent::RetryEnd { .. } | ModelEvent::CompactionEnd { .. } => {
                        NextEvent::Event(event)
                    }
                    // Cancellation that arrived while the stream was in flight
                    // wins over the interrupted error, matching `retry.rs`.
                    ModelEvent::Error(_) => NextEvent::Cancelled,
                    other => NextEvent::Event(other),
                }
            }
            Ok(None) => {
                if cancel.is_cancelled() {
                    NextEvent::Cancelled
                } else {
                    NextEvent::Ended
                }
            }
            Err(payload) => NextEvent::Panicked(panic_error(ErrorPhase::Stream, what, payload)),
        },
        Either::Right((_, _)) => NextEvent::Cancelled,
    }
}
