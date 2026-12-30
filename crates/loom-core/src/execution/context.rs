use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::Value;

use crate::artifact::ArtifactRef;
use crate::cancellation::CancellationToken;
use crate::message::{AgentInput, ToolResult};

use super::control::{Deadline, ExecutionControl, TraceContext};
use super::identity::CommitSeq;
use super::identity::{ExecutionFrame, ExecutionRef, ExecutionTrigger, InvocationIdentity};
use super::services::{ExecutionServices, NoopExecutionServices};
use super::state::{
    EffectCollector, ExecutionEffects, NoopStateAccessor, StateAccessor, StateDelta, StateKey,
    StateScope,
};

/// Execution metadata carried inside [`ModelRequest`](crate::provider::ModelRequest).
///
/// Replaces the legacy standalone `ModelRequest.cancel` field so there is
/// exactly one cancellation carrier per model attempt.
#[derive(Clone)]
pub struct ModelAttemptContext {
    pub execution: ExecutionRef,
    pub model_call_id: String,
    pub attempt: u32,
    pub cancel: CancellationToken,
    pub deadline: Option<Deadline>,
    pub trace: TraceContext,
}

impl fmt::Debug for ModelAttemptContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ModelAttemptContext")
            .field("execution", &self.execution)
            .field("model_call_id", &self.model_call_id)
            .field("attempt", &self.attempt)
            .field("cancelled", &self.cancel.is_cancelled())
            .field("deadline", &self.deadline)
            .field("trace", &self.trace)
            .finish()
    }
}

impl Default for ModelAttemptContext {
    fn default() -> Self {
        Self {
            execution: ExecutionRef::default(),
            model_call_id: String::new(),
            attempt: 1,
            cancel: CancellationToken::new(),
            deadline: None,
            trace: TraceContext::new(),
        }
    }
}

impl ModelAttemptContext {
    pub fn new(
        execution: ExecutionRef,
        model_call_id: impl Into<String>,
        attempt: u32,
        cancel: CancellationToken,
    ) -> Self {
        Self {
            execution,
            model_call_id: model_call_id.into(),
            attempt,
            cancel,
            deadline: None,
            trace: TraceContext::new(),
        }
    }

    pub fn from_cancel(cancel: CancellationToken) -> Self {
        Self {
            cancel,
            ..Self::default()
        }
    }

    /// Derive the next retry attempt preserving `execution` and `model_call_id`.
    pub fn next_attempt(&self) -> Self {
        Self {
            execution: self.execution.clone(),
            model_call_id: self.model_call_id.clone(),
            attempt: self.attempt.saturating_add(1),
            cancel: self.cancel.clone(),
            deadline: self.deadline,
            trace: self.trace.clone(),
        }
    }

    pub fn frame(&self) -> ExecutionFrame {
        ExecutionFrame::ModelAttempt {
            model_call_id: self.model_call_id.clone(),
            attempt: self.attempt,
        }
    }

    pub fn with_deadline(mut self, deadline: Option<Deadline>) -> Self {
        self.deadline = deadline;
        self
    }

    pub fn with_trace(mut self, trace: TraceContext) -> Self {
        self.trace = trace;
        self
    }
}

/// Immutable capability-scoped view for instruction providers, projectors, and
/// hooks.
///
/// Deliberately exposes no state mutation or suspension methods while carrying
/// execution lineage, frame, read-only state, services, trace metadata, and
/// cooperative cancellation.
#[derive(Clone)]
pub struct ReadonlyContext {
    identity: InvocationIdentity,
    execution: ExecutionRef,
    frame: ExecutionFrame,
    state: Arc<dyn StateAccessor>,
    services: Arc<dyn ExecutionServices>,
    trace: TraceContext,
    cancel: CancellationToken,
}

impl fmt::Debug for ReadonlyContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ReadonlyContext")
            .field("identity", &self.identity)
            .field("execution", &self.execution)
            .field("frame", &self.frame)
            .field("service", &self.services.service_name())
            .field("trace", &self.trace)
            .field("cancelled", &self.cancel.is_cancelled())
            .finish()
    }
}

impl Default for ReadonlyContext {
    fn default() -> Self {
        Self::from_cancel(CancellationToken::new())
    }
}

impl ReadonlyContext {
    pub fn from_cancel(cancel: CancellationToken) -> Self {
        InvocationContext::minimal(cancel).readonly(ExecutionFrame::Invocation)
    }

    pub fn identity(&self) -> &InvocationIdentity {
        &self.identity
    }

    pub fn execution(&self) -> ExecutionRef {
        self.execution.clone()
    }

    pub fn frame(&self) -> &ExecutionFrame {
        &self.frame
    }

    pub fn cancel(&self) -> &CancellationToken {
        &self.cancel
    }

    pub fn with_frame(&self, frame: ExecutionFrame) -> Self {
        let mut next = self.clone();
        next.frame = frame;
        next
    }

    pub fn with_execution(&self, execution: ExecutionRef, frame: ExecutionFrame) -> Self {
        let mut next = self.clone();
        next.execution = execution;
        next.frame = frame;
        next
    }

    pub fn get_state(&self, key: &StateKey) -> Option<Value> {
        self.state.get(key)
    }

    pub fn state_revision(&self, scope: StateScope) -> CommitSeq {
        self.state.revision(scope)
    }

    pub fn services(&self) -> &Arc<dyn ExecutionServices> {
        &self.services
    }

    pub fn trace(&self) -> &TraceContext {
        &self.trace
    }
}

/// Capability-scoped view for hooks, callbacks, middleware, and commands.
///
/// Mutations are buffered inside the private [`EffectCollector`] overlay. Tool-only
/// capabilities (`request_confirmation`, `request_credential`,
/// `request_user_input`) are deliberately absent from this type.
#[derive(Clone)]
pub struct Context {
    invocation: Arc<InvocationContext>,
    frame: ExecutionFrame,
    execution: ExecutionRef,
    effects: EffectCollector,
    cancel: CancellationToken,
    deadline: Option<Deadline>,
}

impl fmt::Debug for Context {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Context")
            .field("execution", &self.execution)
            .field("frame", &self.frame)
            .field("effects", &self.effects)
            .field("cancelled", &self.cancel.is_cancelled())
            .finish()
    }
}

impl Context {
    pub fn execution_ref(&self) -> &ExecutionRef {
        &self.execution
    }

    pub fn identity(&self) -> &InvocationIdentity {
        self.invocation.identity()
    }

    pub fn frame(&self) -> &ExecutionFrame {
        &self.frame
    }

    pub fn cancel(&self) -> &CancellationToken {
        &self.cancel
    }

    pub fn deadline(&self) -> Option<Deadline> {
        self.deadline
    }

    pub fn trace(&self) -> &TraceContext {
        &self.invocation.control.trace
    }

    pub fn services(&self) -> &Arc<dyn ExecutionServices> {
        &self.invocation.services
    }

    pub fn readonly(&self) -> ReadonlyContext {
        ReadonlyContext {
            identity: self.invocation.identity.clone(),
            execution: self.execution.clone(),
            frame: self.frame.clone(),
            state: Arc::clone(&self.invocation.state),
            services: Arc::clone(&self.invocation.services),
            trace: self.invocation.control.trace.clone(),
            cancel: self.cancel.clone(),
        }
    }

    pub fn get_state(&self, key: &StateKey) -> Option<Value> {
        self.effects.get(key)
    }

    pub fn state_revision(&self, scope: StateScope) -> CommitSeq {
        self.effects.revision(scope)
    }

    pub fn record_state_delta(&self, delta: StateDelta) {
        self.effects.record_delta(delta);
    }

    pub fn record_artifact(&self, artifact: ArtifactRef) {
        self.effects.record_artifact(artifact);
    }

    pub fn request_end_invocation(&self) {
        self.effects.request_end_invocation();
    }

    /// Register a callback invoked with the final post-middleware,
    /// post-`after_tool_call` [`ToolResult`] only when this operation settles
    /// cleanly (never on timeout, cancellation, panic, suspension, or hook error).
    pub fn on_result_delivered(&self, callback: impl FnOnce(&ToolResult) + Send + 'static) {
        self.effects.on_result_delivered(callback);
    }

    pub fn take_effects(&self) -> ExecutionEffects {
        self.effects.take_effects()
    }

    pub fn discard_effects(&self) {
        self.effects.discard();
    }

    pub(crate) fn collector(&self) -> &EffectCollector {
        &self.effects
    }
}

/// Invocation-scoped execution context consumed by the core agent loop to
/// derive capability-scoped views.
#[derive(Clone)]
pub struct InvocationContext {
    identity: InvocationIdentity,
    control: ExecutionControl,
    services: Arc<dyn ExecutionServices>,
    state: Arc<dyn StateAccessor>,
    initial_input: AgentInput,
    op_counter: Arc<AtomicU64>,
}

impl fmt::Debug for InvocationContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InvocationContext")
            .field("identity", &self.identity)
            .field("control", &self.control)
            .field("service", &self.services.service_name())
            .finish()
    }
}

impl InvocationContext {
    pub fn new(
        identity: InvocationIdentity,
        control: ExecutionControl,
        services: Arc<dyn ExecutionServices>,
        state: Arc<dyn StateAccessor>,
        initial_input: AgentInput,
    ) -> Self {
        Self {
            identity,
            control,
            services,
            state,
            initial_input,
            op_counter: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Minimal invocation context for callers that supply only a cancellation
    /// token.
    pub fn minimal(cancel: CancellationToken) -> Self {
        Self::new(
            InvocationIdentity::root("default", "agent", "inv-0", ExecutionTrigger::UserInput),
            ExecutionControl::new(cancel),
            Arc::new(NoopExecutionServices),
            Arc::new(NoopStateAccessor),
            AgentInput::default(),
        )
    }

    /// Clone with a replacement cancellation token while retaining identity,
    /// services, state snapshot, and operation counter.
    pub fn with_cancel(&self, cancel: CancellationToken) -> Self {
        let mut control = self.control.clone();
        control.cancel = cancel;
        Self {
            identity: self.identity.clone(),
            control,
            services: Arc::clone(&self.services),
            state: Arc::clone(&self.state),
            initial_input: self.initial_input.clone(),
            op_counter: Arc::clone(&self.op_counter),
        }
    }

    pub fn identity(&self) -> &InvocationIdentity {
        &self.identity
    }

    pub fn control(&self) -> &ExecutionControl {
        &self.control
    }

    pub fn execution_ref(&self) -> ExecutionRef {
        self.identity.to_execution_ref()
    }

    pub fn services(&self) -> &Arc<dyn ExecutionServices> {
        &self.services
    }

    pub fn state(&self) -> &Arc<dyn StateAccessor> {
        &self.state
    }

    pub fn initial_input(&self) -> &AgentInput {
        &self.initial_input
    }

    pub fn next_operation_id(&self) -> String {
        let seq = self.op_counter.fetch_add(1, Ordering::Relaxed) + 1;
        format!("{}-op-{seq}", self.identity.invocation_id)
    }

    pub fn readonly(&self, frame: ExecutionFrame) -> ReadonlyContext {
        self.readonly_with_cancel(frame, self.control.cancel.clone())
    }

    pub fn readonly_with_cancel(
        &self,
        frame: ExecutionFrame,
        cancel: CancellationToken,
    ) -> ReadonlyContext {
        ReadonlyContext {
            identity: self.identity.clone(),
            execution: self.execution_ref(),
            frame,
            state: Arc::clone(&self.state),
            services: Arc::clone(&self.services),
            trace: self.control.trace.clone(),
            cancel,
        }
    }

    pub fn context(&self, frame: ExecutionFrame) -> Context {
        let execution = self.execution_ref();
        let effects = EffectCollector::new(Arc::clone(&self.state));
        Context {
            invocation: Arc::new(self.clone()),
            frame,
            execution,
            effects,
            cancel: self.control.cancel.clone(),
            deadline: self.control.deadline,
        }
    }

    pub fn model_attempt(
        &self,
        model_call_id: impl Into<String>,
        attempt: u32,
        cancel: CancellationToken,
    ) -> ModelAttemptContext {
        ModelAttemptContext {
            execution: self.execution_ref(),
            model_call_id: model_call_id.into(),
            attempt,
            cancel,
            deadline: self.control.deadline,
            trace: self.control.trace.clone(),
        }
    }

    /// Derive a [`Context`] bound to a specific operation identity and
    /// isolated overlay collector.
    pub fn operation_context(
        &self,
        execution: ExecutionRef,
        frame: ExecutionFrame,
        cancel: CancellationToken,
        deadline: Option<Deadline>,
    ) -> Context {
        let effects = EffectCollector::new(Arc::clone(&self.state));
        let merged_deadline = match (self.control.deadline, deadline) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        Context {
            invocation: Arc::new(self.clone()),
            frame,
            execution,
            effects,
            cancel,
            deadline: merged_deadline,
        }
    }
}
