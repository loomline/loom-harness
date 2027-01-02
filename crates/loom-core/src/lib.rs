//! Core contracts and pi-style agent loop for loom-harness.
//!
//! Libraries in this workspace only *emit* tracing spans and events; they
//! never install a subscriber or exporter. Hosts decide filtering and where
//! spans are exported (e.g. an OTel bridge).

pub mod agent;
pub mod artifact;
mod assistant;
pub mod cancellation;
pub mod error;
mod error_records;
pub mod event;
pub mod execution;
mod guard;
pub mod hooks;
pub mod interaction;
pub mod loadout;
pub mod message;
pub mod middleware;
pub mod nested_tool;
pub mod normalize;
pub mod observability;
pub mod permission;
pub mod projector;
pub mod prompt;
pub mod provider;
pub mod retry;
pub mod run;
pub mod streaming_json;
pub mod timing;
pub mod tool;
mod tool_batch;
mod tool_batch_types;
mod tool_delegate;
mod tool_exec;
mod tool_failure;
mod tool_preflight;
pub mod tool_validate;
pub mod toolkit;
mod toolkit_migrate;
pub mod toolkit_search;

pub use agent::{
    Agent, AgentBuilder, AgentConfig, ModelSwitchSlot, PendingModelSwitch, ResumedToolOutcome,
    ResumedToolRequest,
};
pub use artifact::ArtifactRef;
pub use cancellation::CancellationToken;
pub use error::{ErrorInfo, ErrorKind, ErrorPhase, LoomError};
pub use error_records::{
    ErrorDisposition, ErrorVisibility, FailureOrigin, FailureRecord, MAX_FAILURE_HINT_CHARS,
    MAX_FAILURE_MESSAGE_CHARS, SideEffectState, ToolFailure,
};
pub use event::{
    AgentEndReason, AgentEvent, CompactionOutcome, CompactionTrigger, MessageDelta, ModelEvent,
    RetryOutcome,
};
pub use execution::{
    AgentEventEnvelope, CommitSeq, Context, Deadline, DrainSignal, EffectCollector,
    EffectCommitPort, ExecutionBudget, ExecutionBudgetHandle, ExecutionControl, ExecutionEffects,
    ExecutionEnvelope, ExecutionFrame, ExecutionRef, ExecutionServices, ExecutionTrigger,
    InvocationContext, InvocationIdentity, MAX_BAGGAGE_ENTRIES, MAX_BAGGAGE_KEY_LEN,
    MAX_BAGGAGE_VALUE_LEN, MAX_TRACEPARENT_LEN, MemoryStateAccessor, MergedBatchEffects,
    ModelAttemptContext, NoopExecutionServices, NoopOperationCommitPort, NoopStateAccessor,
    OperationCommitPort, OperationIntentRecord, OperationKind, OperationOutcomeRecord,
    OperationOutcomeStatus, ReadonlyContext, ReplaySafety, StateAccessor, StateDelta, StateKey,
    StateOperation, StateScope, SuspensionHeader, SuspensionRequest, SuspensionResolutionEntry,
    ToolResumeContext, TraceContext, canonical_arguments_digest, canonical_json,
    merge_batch_effects, sha256_hex,
};
pub use hooks::{
    ContextItem, ContextTransform, DEFAULT_HOOK_QUARANTINE_STRIKES, DEFAULT_MAX_CONTINUATIONS,
    Hook, HookAuditRecord, HookDispatchKind, HookDispatchSummary, HookDispatchTarget, HookEvent,
    HookFailurePolicy, HookMatcher, HookPoint, HookRegistration, HookRegistry, HookSubscription,
    InputClaimOutcome, InputClaimed, MAX_AUDIT_RECORDS, MAX_BOUNDARY_ENTRIES_PER_BATCH,
    MAX_BOUNDARY_ENTRY_BYTES, ModelSelectionAction, ModelSelectionContext, PendingBoundaryEntry,
    ProviderHeaderContext, RequestContext, ToolCallContext, ToolCallPayload, ToolGate,
    ToolResultAction, TurnControl, TurnEndAction, Verdict, validate_boundary_entries,
};
pub use interaction::{
    InteractionKind, InteractionResolution, PendingInteraction, UserInputBroker, UserInputQuestion,
};
pub use loadout::{ToolDescriptor, ToolLoadout};
pub use message::{
    AgentInput, ContentBlock, ContextTrust, MediaKind, MediaSource, Message, MessageProvenance,
    Role, StopReason, ToolResult, Usage,
};
pub use middleware::{
    BoxFuture, DEFAULT_COMPACTION_MAX_NEXT_CALLS, DEFAULT_MODEL_CALL_MAX_NEXT_CALLS,
    DEFAULT_SYSTEM_PROMPT_MAX_NEXT_CALLS, DEFAULT_TOOL_CALL_MAX_NEXT_CALLS, Middleware,
    MiddlewareContext, MiddlewarePoint, MiddlewareRegistration, MiddlewareRegistry,
    MiddlewareReport, ModelCallRewrite, ModelCallRewriteValidator, Next, NextBudget, StreamMode,
    model_request_gate_digest, next_limit_error, sync_model_rewrite_validator,
};
pub use nested_tool::{
    DEFAULT_MAX_NESTED_TOOL_DEPTH, DEFAULT_MAX_NESTED_TOOL_RECORDS, DEFAULT_NESTED_PREVIEW_CHARS,
    NestedCallParent, NestedToolCall, NestedToolCallRecord, NestedToolLimits, NestedToolRequest,
    NestedToolStatus, NestedToolTracker, ensure_not_cancelled,
};
pub use normalize::{
    normalize_ephemeral_tail, normalize_ephemeral_tail_with_meta, normalize_request_messages,
};
pub use observability::{
    ObservabilityRecord, ObservabilitySink, REDACTED_VALUE, SPAN_AGENT_INVOCATION, SPAN_AGENT_STEP,
    SPAN_EXTENSION_CALLBACK, SPAN_HOOK_DISPATCH, SPAN_MIDDLEWARE_CALL, SPAN_MODEL_ATTEMPT,
    SPAN_MODEL_CALL, SPAN_SESSION_COMMIT, SPAN_SUBAGENT_INVOCATION, SPAN_TASK_RUN, SPAN_TOOL_CALL,
    is_sensitive_key, redact_json, redact_text,
};
pub use permission::{
    ApprovalAuditEvent, ApprovalMode, ApprovalReason, ConfirmationOutcome, DecisionSource,
    GrantScope, PermissionBroker, PermissionDecision, PermissionMode, PermissionPolicy,
    PermissionRequest,
};
pub use projector::{
    DEFAULT_MAX_COMPACTION_REPROJECTIONS, IdentityRequestProjector, ProjectionInput,
    RequestProjector,
};
pub use prompt::{PromptDiff, PromptSection, SystemPrompt};
pub use provider::{
    EphemeralItemMeta, ModelParams, ModelProvider, ModelRequest, ModelStream, ThinkingConfig,
    ToolChoice,
};
pub use retry::{RetryConfig, RetryMiddleware, backoff_delay, retry_with_backoff};
pub use run::{RunHandle, SteerHandle};
pub use streaming_json::{StreamingJsonParser, parse_partial_json};
pub use timing::{TIMING_TARGET, TurnTiming};
pub use tool::{
    ConfirmationPrompt, CredentialPrompt, ExecutionMode, ResultCompactability, SuspensionOptions,
    Tool, ToolAnnotations, ToolContext, ToolDefinition, ToolExposure, ToolOrigin, ToolScope,
    ToolSpec, ToolUpdateSender, UserInputPrompt, parse_tool_args, schema_for,
};
pub use tool_validate::{coerce_tool_arguments, validate_tool_arguments};
pub use toolkit::{SearchOutcome, ToolGroup, Toolkit};
pub use toolkit_search::{DEFAULT_TOOL_SEARCH_LIMIT, MAX_TOOL_SEARCH_LIMIT, tokenize_search_terms};

#[doc(hidden)]
pub use serde_json as __serde_json;
