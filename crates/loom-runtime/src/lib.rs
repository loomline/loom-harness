//! Generic host foundations for session-oriented agent applications.
//!
//! The crate provides reusable, host-parameterized pieces extracted from Loom's
//! reference application: explicit session paths, injectable session services,
//! generic runtime config layering, model catalog/provider assembly, context
//! file loading, prompt assembly, tool overlay, middleware ordering, and
//! permission policy seams. Hosts supply all application names, state/config
//! locations, default models, env keys, and policy callbacks; the runtime
//! never reads process env/home state, applies application defaults, or embeds
//! an extension script host.

#[cfg(feature = "app-server")]
pub mod app_server;
#[cfg(feature = "app-server")]
mod app_server_approval;
#[cfg(feature = "app-server")]
mod app_server_authorizer;
#[cfg(feature = "app-server")]
mod app_server_complete;
#[cfg(feature = "app-server")]
mod app_server_factory;
#[cfg(feature = "app-server")]
mod app_server_model_switch;
#[cfg(all(feature = "app-server", feature = "tasks"))]
mod app_server_tasks;
#[cfg(feature = "app-server")]
mod app_server_ui;
pub mod catalog;
mod catalog_ext;
mod catalog_overlay;
pub mod config;
pub mod context;
pub mod context_files;
pub mod execution;
#[cfg(feature = "app-server")]
pub mod extension_ui;
pub mod extensions;
#[cfg(feature = "mcp")]
pub mod mcp;
pub mod media;
pub mod middleware;
pub mod model_rewrite;
pub mod observability;
pub mod paths;
pub mod permission;
pub mod permission_grants;
pub mod prompt;
pub mod provider;
pub mod resolver;
pub mod services;
pub mod session;
pub mod summarizer;
pub mod token_counter;
pub mod tools;
pub mod trust;

#[cfg(feature = "app-server")]
pub use app_server::{
    RuntimeSessionBackend, app_server_factory, app_server_factory_async,
    app_server_factory_async_with_approval_recorder, app_server_factory_async_with_default_model,
    app_server_factory_with_approval_recorder, app_server_factory_with_default_model,
    model_list_summaries, model_list_summaries_with_config,
};
#[cfg(feature = "app-server")]
pub use app_server_authorizer::PolicyPrivilegedActionAuthorizer;
pub use catalog::{
    EnvKeys, ResolvedModel, apply_persisted_model, build_catalog, build_catalog_with_base,
    extension_catalog_models_from_contributions, fallback_model_info, infer_provider_from_id,
    lookup_model_for_provider, no_env, parse_extension_catalog_model, resolve_catalog_model_info,
    resolve_catalog_model_info_with_provider, resolve_definition_model,
    resolve_definition_model_with_providers, resolve_explicit_model, resolve_model,
    resolve_requested_model, resolved_thinking, split_model_reference, try_build_catalog,
    try_build_catalog_with_base, try_build_catalog_with_extensions, validate_providers,
    validate_providers_with_factory,
};
pub use config::{
    CompactionSettings, DEFAULT_MAX_CONTEXT_IMAGES, DEFAULT_READ_MAX_IMAGE_BASE64_BYTES,
    DEFAULT_READ_MAX_IMAGE_BYTES, DEFAULT_READ_MAX_IMAGE_DIMENSION, FALLBACK_CONTEXT_WINDOW,
    FALLBACK_MAX_OUTPUT_TOKENS, MediaSettings, ModelOverride, PermissionRuleConfig,
    PermissionsSettings, ProviderAuthConfig, ProviderModelConfig, ProviderSettings,
    ProviderTimeoutConfig, RetrySettings, RuntimeConfig, ToolsSettings, load_config_file,
    load_config_layers, load_layered_toml, merge_params,
};
pub use context::{
    AnchorState, CAPABILITY_HEALTH_KIND, CAPABILITY_HEALTH_SOURCE, CacheMissEvent,
    CapabilityHealthHook, CapabilityHealthSnapshot, ClockFn, CompactedView,
    ContextEpochSwitchEvent, ContextReport, ContextReportObserver, DefaultProvenanceFormatter,
    ERROR_EVIDENCE_KIND, ERROR_EVIDENCE_SOURCE_TRUSTED, EpochSwitchReason, EpochUsageAnchor,
    ErrorEvidenceConfig, ErrorEvidenceStore, FailureLoopConfig, FailureLoopGuard, FailureLoopState,
    FailureLoopStats, FrozenOverrideKey, LoopEscalation, PRIORITY_CAPABILITY_HEALTH,
    PRIORITY_ERROR_EVIDENCE, PRIORITY_LOOP_GUARD, ProjectionCommitMiddleware, ProjectionLedger,
    ProvenanceFormatter, RuntimeErrorEvidenceHook, RuntimeRequestHook, RuntimeRequestProjector,
    S0Evaluation, S3BudgetConfig, S3BudgetGate, S3GateStats, deterministic_session_cache_key,
    priority_for_provenance, report_to_protocol_events, sha256_hex, system_prompt_digest,
    tool_definition_digest, tool_schema_digest,
};
pub use context_files::{
    ContextFileEntry, ContextFilePolicy, ContextFileStrategy, DEFAULT_CONTEXT_MAX_BYTES,
    LoadedContext, LoadedContextSection, load_context_files, load_context_sections,
};
pub use execution::{
    HostStateBackend, InvocationStateStore, LeasedSessionStore, RuntimeEffectCommitPort,
    RuntimeExecutionServices, RuntimeOperationCommitPort, RuntimeStateAccessor, SharedWriterLease,
};
#[cfg(feature = "app-server")]
pub use extension_ui::{ExtensionUiSlot, extension_ui_slot};
#[cfg(all(feature = "extensions", feature = "app-server"))]
pub use extensions::RuntimeUiBrokerBridge;
#[cfg(feature = "extensions")]
pub use extensions::{
    CompositeRuntimeSource, ExtensionAdapterFactory, ExtensionHostSpec, ExtensionSourceContext,
    ExtensionSourceOutput, InMemoryRuntimeSource, JOB_RECORD_KIND, ModelControlRequest,
    ModelControlSnapshot, ModelRuntimeContext, QueuedControlRequest, QueuedModelControlRequest,
    RuntimeExtensionController, RuntimeExtensionControllerBuilder, RuntimeExtensionSource,
    RuntimeInputAdmitter, RuntimeJobExecutor, RuntimeModelControlService, RuntimeNestedToolService,
    RuntimeSessionControlService, RuntimeSessionLogService, RuntimeSubagentService,
    SessionHandoffCallback, SubagentControlPort, UsageObserver, abi_services,
    build_model_complete_sink, default_host_capabilities, recover_abandoned_jobs,
    scope_turn_callback,
};
#[cfg(feature = "packages")]
pub use extensions::{
    InstalledPackage, PackageDiagnostic, PackageLayer, PackageLayerOptions, build_package_manager,
    discover_installed_packages, discover_package_layer, package_manager_config,
};
pub use extensions::{
    ResourceMergeOptions, ResourcePolicyFn, merge_resource_sets, merge_resources,
    merge_resources_blocking,
};
#[cfg(all(feature = "extensions", feature = "collab"))]
pub use extensions::{RuntimeBoardService, RuntimeMilestoneArtifactsService};
#[cfg(feature = "packages")]
pub use loom_packages::PackageValidator;
pub use loom_providers::CacheRetention;
pub use loom_providers::ProviderFactory;
pub use loom_providers::{
    CREDENTIAL_REFRESH_MIDDLEWARE_NAME, CatalogSource, CredentialRefreshMiddleware,
    CredentialStore, ModelRef, PromptCachingMode, TransportConfig,
};
#[cfg(feature = "tasks")]
pub use loom_tasks::{
    LaunchAuthorityDescriptor, RunningTask, TASK_INPUT_TOOL_NAME, TASK_LIST_TOOL_NAME,
    TASK_OUTPUT_TOOL_NAME, TASK_RECORD_METADATA_NAMESPACE, TASK_STOP_TOOL_NAME, TaskBackend,
    TaskCancelReason, TaskClocks, TaskControlAction, TaskControlAuthorizer, TaskError, TaskExit,
    TaskId, TaskInputTool, TaskKind, TaskLimits, TaskListTool, TaskNotifications, TaskOutcome,
    TaskOutputBuffer, TaskOutputRead, TaskOutputSink, TaskOutputState, TaskOutputTool, TaskRecord,
    TaskRegistry, TaskSnapshot, TaskSpawner, TaskSpec, TaskState, TaskStopTool, TaskSummary,
    TaskTimeoutKind, TaskWakeInput, TokioTaskSpawner, persist_task_record,
    reconcile_orphan_running_tasks,
};
#[cfg(feature = "mcp")]
pub use mcp::{
    FileOAuthTokenStore, MCP_COMMAND_DESCRIPTION, MCP_CONNECT_TIMEOUT, McpCommandOutcome,
    McpConfig, McpConnectPolicy, McpLazyLoader, McpManager, McpManagerOptions, McpServerConfig,
    McpServerState, McpServerStatus, McpSettings, McpToolFilter, ResolvedServerCredentials,
    add_user_server, format_statuses, load_mcp_config, load_mcp_file, remove_user_server,
    resolve_env_refs, resolve_server_credentials, set_user_server_disabled, validate_server_config,
    validate_server_names,
};
pub use media::{
    DEFAULT_MAX_MEDIA_BYTES, MediaMiddleware, resolve_messages, resolve_messages_with_limit,
};
pub use middleware::{
    MiddlewareLayer, MiddlewareSlot, MiddlewareStack, order_middlewares,
    order_middlewares_for_point, order_middlewares_for_point_with_rank,
};
pub use model_rewrite::{
    LiveModelRewriteState, ModelRewritePolicy, RuntimeModelRewriteContext,
    resolve_model_rewrite_validator, runtime_model_rewrite_validator,
};
pub use observability::{DiagnosticSnapshot, InMemoryObservabilitySink, JsonlObservabilitySink};
pub use paths::SessionPaths;
pub use permission::{
    OverlayPermissionPolicy, PermissionOverlay, PermissionOverlayChain, PermissionOverlayFn,
    PermissionPolicySnapshot, always_allow_rule, scoped_always_allow_rules,
    scoped_always_allow_rules_checked,
};
pub use permission_grants::{
    ApprovalAuditObserver, FileGrantStore, GrantRecorder, GrantStore, MemoryGrantStore,
    SessionGrantCache, SessionGrantKey,
};
pub use prompt::{PromptParts, build_prompt};
pub use provider::{
    DEFAULT_UNCONFIGURED_MESSAGE, ProviderBuildRequest, RequestHeaderBridge,
    UNCONFIGURED_PROVIDER_NAME, UnconfiguredProvider, build_provider, build_provider_with_auth,
    effective_cache_retention, effective_prompt_cache, is_missing_credentials_error,
};
pub use resolver::{CatalogModelResolver, ModelResolveRequest, ModelResolver};
pub use services::{
    Clock, DEFAULT_MAX_SETTLED_WAKE_CONTINUATIONS, DEFAULT_SESSIONS_SUBDIR, SessionEventSink,
    SessionOptions, SessionServices, SystemClock, UserInputSlot, options_api_key_store,
    session_services,
};
pub use session::build_policy::LivePermissionSource;
#[cfg(feature = "app-server")]
pub use session::{ApprovalRecorderWrapper, apply_approval_recorder_wrappers};
pub use session::{
    AsyncShutdownHook, CacheClearingCompactionHandler, CommandContext, CommandExecution,
    CommandExecutionOutcome, CommandHandler, CommandHandlerFn, CommandRegistry, CommandSpec,
    ContextUsage, ContinuationPolicy, DEFAULT_ASYNC_SHUTDOWN_HOOK_TIMEOUT,
    HostUiDescriptorsProvider, PromptAssembler, PromptContext, ReadSnapshot, RecoveryMode,
    ResolvedCommandCatalog, ResourceReloadPolicy, ResourceReloadReport, ResumeReport,
    RuntimeCommandHandler, RuntimeCompactionHandler, RuntimeHooks, RuntimeSession,
    ScopeMetadataProvider, SecurityErasureReport, SecurityErasureRequest, SessionAttachContext,
    SessionContribution, SessionContributor, SessionHooks, SessionStatus, SkillsRuntimeConfig,
    StatelessCommandAdapter, SteerHandle, SuspensionResumePlan, TOOLKIT_ACTIVATION_KEY,
    TOOLKIT_METADATA_NAMESPACE, attach_session_contributors,
    attach_session_contributors_with_timeout, build_skill_tool, build_skill_tool_from_handle,
    cleanup_contributions_reverse, is_reserved_skill_prefix, latest_relevant_usage,
    latest_relevant_usage_and_delta, merge_contributions_into_hooks, should_compact_for_threshold,
};
pub use summarizer::{ProviderSummarizer, SummarizerCachePrefix, render_transcript};
pub use token_counter::{AnthropicTokenCounter, HeuristicTokenCounter, TokenCounter};
pub use tools::{
    AllowAllToolPolicy, ContextHandleRef, ContextReadTool, ContextSearchTool, ContextToolsConfig,
    DefaultBm25ToolSearchIndex, HandleAccessPolicy, LazyGroupLoadOutcome, LazyGroupLoader,
    ToolOverlay, ToolOverlayPolicy, ToolSearchIndex, overlay_tools,
};
pub use trust::{ProjectTrustStore, RevokeResult, TrustEntry, TrustUpdate, parent_folder};
