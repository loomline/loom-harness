//! Bounded sub-agent delegation contracts and runtime.

mod budget;
mod contracts;
mod definition;
mod extension;
mod host;
mod isolation;
mod manifest;
mod notifications;
mod runner;
mod runtime;
mod semaphore;
mod settings;
mod tools;

pub use budget::{
    BoundedSubagentPayload, DEFAULT_SUBAGENT_RETURN_BUDGET_CHARS, ReturnBudget, RolloutBudget,
    RolloutBudgetConfig, bound_child_notification, bound_failure_with_diff, bound_subagent_payload,
    bound_subagent_payload_sync,
};
pub use contracts::{
    ChildNotification, ChildNotificationKind, ChildNotificationSink, ChildSessionHandle,
    ChildSessionLauncher, ChildSessionMode, ChildSessionSpec, ChildState, ChildStatus,
    ParentChildRecord, SubAgentEvent, TaskSpawner,
};
pub use definition::{
    SubagentDefinition, SubagentRegistry, merge_subagent_definitions, validate_definition,
};
pub use extension::{
    SUBAGENT_DEFINITION_KIND, decode_subagent_definition, encode_subagent_definition,
    subagent_definitions_from_contributions,
};
pub use host::{
    ChildDerivationOptions, CoordinatorHandler, DerivedChildContext, ParentContext,
    RESPOND_TO_COORDINATOR_TOOL_NAME, RespondToCoordinatorTool, SUBAGENT_EXCLUDED_TOOLS,
    SubagentPermissionSnapshot, derive_child_context,
};
pub use isolation::{
    ChildExtensionIsolation, ChildJobGuard, ChildScopedHeaderHook, ScopedProviderHeadersFn,
};
pub use manifest::{
    ChildContextManifest, ChildReturnEnvelope, ScopedBlobStore, ScopedHandlePolicy,
};
pub use notifications::{
    ADVISORY_WAKE_TURN_LIMIT, ChildEventForwarder, ChildEventSerializer, ChildEventSink,
    MAX_STATUS_TEXT_CHARS, NotificationDelivery, NotificationWakeInput,
    ParentNotificationDispatcher, SubagentNotifications, notification_sink, status_event_sink,
    truncate_status_text,
};
pub use runner::{
    ChildAgentRunner, ChildFinalizeContext, ChildRunEndKind, ChildRunResult, ChildRunSpec,
    SubagentProgress,
};
pub use runtime::{
    BackgroundHandle, SendInputOutcome, SubAgentEventSink, SubagentLimits, SubagentOutcome,
    SubagentRuntime,
};
pub use settings::{
    ChildSessionCleanup, DEFAULT_MAX_BACKGROUND_CHILDREN, SubagentBudgetSettings,
    SubagentDefinitionConfig, SubagentSettings, WorktreeCleanup,
};
pub use tools::{
    DELEGATE_TOOL_NAME, apply_tool_filter, apply_tool_filter_with_delegation_names,
    ensure_toolset_non_empty,
};
