//! Bounded sub-agent delegation contracts and runtime.

mod approval;
mod budget;
mod contracts;
mod define_subagent_tool;
mod definition;
mod definition_parse;
mod delegation_tools;
mod discovery;
mod discovery_paths;
mod execution_spec;
mod extension;
mod gate_hooks;
mod host;
mod isolation;
mod manifest;
mod messaging;
mod notifications;
mod overrides;
mod reconciliation;
mod runner;
mod runtime;
mod semaphore;
mod settings;
mod tools;
mod workflow;

pub use approval::{ChildApprovalCleanupHook, ChildKillCleanupHook, NarrowedChildApprovalGuard};
pub use budget::{
    BoundedSubagentPayload, DEFAULT_SUBAGENT_RETURN_BUDGET_CHARS, ForegroundEnvelopeOptions,
    ReturnBudget, RolloutBudget, RolloutBudgetConfig, bound_child_notification,
    bound_failure_with_diff, bound_subagent_payload, bound_subagent_payload_sync,
    bound_untrusted_failure_with_diff, finalize_foreground_outcome, fit_spilled_subagent_payload,
};
pub use contracts::{
    ChildNotification, ChildNotificationKind, ChildNotificationSink, ChildPhase,
    ChildSessionHandle, ChildSessionLauncher, ChildSessionMode, ChildSessionSpec, ChildState,
    ChildStatus, ChildSummary, ParentChildRecord, PauseReason, StopMode, SubAgentEvent,
    TaskSpawner,
};
pub use define_subagent_tool::{DEFINE_SUBAGENT_TOOL_NAME, DefineSubagentTool};
pub use definition::{
    DefinitionSource, LoadedDefinition, MAX_SUBAGENT_NAME_LEN, MIN_SUBAGENT_NAME_LEN, ResolvedRule,
    SubagentDefinition, SubagentDependencies, SubagentRegistry, merge_subagent_definitions,
    validate_definition, validate_definition_name,
};
pub use definition_parse::{
    DefinitionDiagnostic, DiagnosticSeverity, ParseOptions, ParsedSubagentFile,
    estimate_prompt_tokens, parse_subagent_markdown,
};
pub use delegation_tools::{
    ChildMessageDeliveryOptions, DelegateTool, LIST_SUBAGENTS_TOOL_NAME, ListSubagentsTool,
    RuntimeSubagentToolHost, SEND_MESSAGE_TOOL_NAME, STOP_SUBAGENT_TOOL_NAME, SendMessageTool,
    StopSubagentTool, SubagentToolHost, prepare_child_to_parent_message,
};
pub use discovery::{
    AgentsManifest, DEFAULT_AGENTS_MANIFEST_FILENAME, DiscoveryConfig, DiscoveryReport,
    ShadowedDefinition, discover_subagents,
};
pub use execution_spec::{
    ChildBrokerGatedPolicy, ChildExecutionSpec, ChildLineage, ChildServiceGrants, build_agent_path,
    enforce_child_broker_grant, narrow_context_budget, narrow_spec_context_budget,
};
pub use extension::{
    SUBAGENT_DEFINITION_KIND, decode_subagent_definition, encode_subagent_definition,
    subagent_definitions_from_contributions,
};
pub use gate_hooks::{
    BUILTIN_GATE_PRIORITY, ResumeGateDecision, SpawnGateDecision, SubagentGateHook,
    SubagentSpawnPatch, apply_spawn_patch,
};
pub use host::{
    ChildDerivationOptions, DerivedChildContext, ParentContext, PlanAskPredicate,
    SubagentPermissionSnapshot, ToolRewriter, derive_child_context, mode_restrictiveness,
};
pub use isolation::{
    ChildExtensionIsolation, ChildJobGuard, ChildScopedHeaderHook, ScopedProviderHeadersFn,
};
pub use manifest::{
    BLOB_GRANT_RECORD, BlobPutObserver, ChildContextManifest, ChildReturnEnvelope,
    SUBAGENT_CUSTOM_NAMESPACE, ScopedBlobStore, ScopedHandleContent, ScopedHandlePolicy,
    ScopedHandleReader, allow_user_media_artifacts, authorize_context_refs_fail_closed,
    blob_grant_entry_kind, derive_delegated_handle_policy, make_granting_blob_put_observer,
    persist_blob_grant_entry, seed_policy_from_child_session,
};
pub use messaging::ChildCapabilityProfile;
pub use notifications::{
    ADVISORY_WAKE_TURN_LIMIT, ChildEventForwarder, ChildEventSerializer, ChildEventSink,
    MAX_STATUS_TEXT_CHARS, NotificationDelivery, NotificationWakeInput,
    ParentNotificationDispatcher, SubagentNotifications, notification_sink, status_event_sink,
    truncate_status_text,
};
pub use overrides::{SubagentOverride, apply_overrides};
pub use reconciliation::{
    reconcile_orphan_running_children, reconstruct_rollout_budget_from_sessions,
};
pub use runner::{
    ChildAgentRunner, ChildFinalizeContext, ChildRunEndKind, ChildRunResult, ChildRunSpec,
    SubagentProgress, is_agent_input_empty, split_agent_input,
};
pub use runtime::{
    BackgroundCallbacks, BackgroundHandle, ChildExecution, ChildResumeSetup, ChildTarget,
    ForegroundCallbacks, ForegroundEventSink, ModelSwitchOutcome, ParentBlobStoreResolver,
    ParentSpillObserver, SendInputOutcome, SubAgentEventSink, SubagentLifecycleObserver,
    SubagentLimits, SubagentOutcome, SubagentRuntime, SubagentRuntimeBuilder, TrackedChildMeta,
};
pub use settings::{
    ChildSessionCleanup, DEFAULT_MAX_BACKGROUND_CHILDREN, DEFAULT_SUBAGENT_MAX_DEPTH,
    DEFAULT_SUBAGENT_TIMEOUT_MS, HARD_MAX_SUBAGENT_DEPTH, SubagentBudgetSettings,
    SubagentDefinitionConfig, SubagentSettings, WorktreeCleanup, resolve_timeout_ms,
};
pub use tools::{
    DELEGATE_TOOL_NAME, McpToolMetadata, McpToolMetadataResolver, apply_tool_filter,
    apply_tool_filter_with_delegation_names, apply_tool_filter_with_options,
    ensure_toolset_non_empty,
};
pub use workflow::{
    ParallelOptions, ParallelResult, PipelineOptions, PipelineResult, PipelineStage,
    SubagentWorkflowExecutor, WorkflowExecutor, WorkflowItemOutcome, WorkflowTaskSpec,
};
