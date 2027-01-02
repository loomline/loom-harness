//! Rust embedding facade over the loom harness crates.
//!
//! This crate is a thin composition layer: it wires [`loom_runtime`] sessions
//! and the [`loom_app_server`] host behind [`EmbeddingBuilder`] without taking
//! ownership of any contract. It never depends on the reference CLI crate;
//! hosts provide their own config, hooks, tools, prompt text, and policy.
//!
//! ```no_run
//! # use std::sync::Arc;
//! # use loom_embed::{EmbeddingBuilder, RuntimeConfig};
//! # async fn demo(provider: Arc<dyn loom_core::ModelProvider>) -> Result<(), loom_core::LoomError> {
//! let config = RuntimeConfig {
//!     model: Some("my-model".to_string()),
//!     provider: Some("openai".to_string()),
//!     ..RuntimeConfig::default()
//! };
//! let mut session = EmbeddingBuilder::new("/path/to/workspace")
//!     .with_config(config)
//!     .with_state_dir_name(".my-host")
//!     .with_config_dir("/path/to/config")
//!     .with_provider(provider)
//!     .build_session()?;
//! let _reason = session.run_prompt("hello").await?;
//! # Ok(())
//! # }
//! ```

pub mod builder;
#[cfg(feature = "app-server")]
mod builder_server;
pub mod execution_contributor;
pub mod session;
#[cfg(feature = "app-server")]
pub mod ui_bridge;

#[cfg(feature = "app-server")]
pub use builder::ServerConfigHook;
pub use builder::{Embedding, EmbeddingBuilder, ExtensionHostOption, SessionPersistenceMode};
pub use execution_contributor::{ExecutionAttachContext, ExecutionBackends, ExecutionContributor};
pub use session::{EmbeddedSession, TurnRequest};
#[cfg(feature = "app-server")]
pub use ui_bridge::{ExtUiBrokerAdapter, ext_document_to_wire};

#[cfg(feature = "app-server")]
pub use loom_app_server::{
    AsyncBackendFactory, BackendCapabilities, BackendFactory, BackendRequest,
    ExtensionUiBroker as HostExtensionUiBroker, ServerConfig, SessionOwnershipRegistry, WakeInput,
    sync_backend_factory,
};
pub use loom_artifacts::BlobStore;
#[cfg(feature = "collab")]
pub use loom_collab;
pub use loom_core::{
    AgentEndReason, AgentEvent, AgentInput, CancellationToken, ErrorKind, LoomError,
    ModelCallRewrite, ModelCallRewriteValidator, ModelProvider, ObservabilityRecord,
    ObservabilitySink, model_request_gate_digest, sync_model_rewrite_validator,
};
pub use loom_ext::abi::*;
#[cfg(feature = "extensions")]
pub use loom_ext_host::CompositeExtensionHost;
#[cfg(feature = "mcp")]
pub use loom_mcp::OAuthTokenStore;
pub use loom_protocol::{ModelSummary, WorkspaceInfo};
pub use loom_providers::{
    ApiKeyStore, AuthProvider, CREDENTIAL_REFRESH_MIDDLEWARE_NAME, CatalogCacheState,
    CatalogRefreshOutcome, CatalogSource, CredentialRefreshMiddleware, CredentialStore,
    EnvApiKeyStore, MemoryApiKeyStore, MemoryCredentialStore, ModelCapabilities, ModelCatalog,
    ModelInfo, ModelRef, PromptCachingMode, ProviderAuthSpec, ProviderConfig, ProviderFactory,
    ProviderSpec, TokenEstimate, TransportConfig, WireAdapter, WireApi,
};
pub use loom_resources::{
    BoundedSkillLoadCache, BundleManifestOptions, DEFAULT_MAX_SKILL_FILE_BYTES,
    DEFAULT_SKILL_BODY_MAX_BYTES, DEFAULT_SKILL_BUNDLE_MAX_BYTES,
    DEFAULT_SKILLS_METADATA_MAX_BYTES, DefaultResourceLoader, DefaultSkillIndexRenderer,
    FileIntegrity, InlineSkillInput, MAX_MANIFEST_ENTRIES, MAX_MANIFEST_FILE_BYTES,
    MAX_MANIFEST_FILES, MAX_MANIFEST_INHERIT_DEPTH, MAX_MANIFEST_SCAN_DEPTH, ManifestFailurePolicy,
    ManifestSpec, ResourceDiagnostic, ResourceDiagnosticCode, ResourceDiagnosticSeverity,
    ResourceLoadOptions, ResourceLoadRequest, ResourceLoader, ResourceSet, ResourceSnapshot,
    ResourceSnapshotHandle, ResourceSource, Skill, SkillBodyProvider, SkillBodyReader,
    SkillBodySource, SkillBuilder, SkillCacheKey, SkillDefinition, SkillDirSpec,
    SkillIndexRenderer, SkillLoadCache, SkillOrigin, SkillOriginScope, SkillRootLayout,
    SkillRootSpec, SkillSourceLocation, SkillTool, SkillTrust, SkillsMetadataRender, Theme,
    VerifiedSkillBodyReader, collect_ancestor_skill_roots, load_resources_with_options,
};
#[cfg(feature = "packages")]
pub use loom_runtime::PackageValidator;
pub use loom_runtime::SessionEventSink;
pub use loom_runtime::session::ShutdownHook;
pub use loom_runtime::{
    AnthropicTokenCounter, AsyncShutdownHook, CatalogModelResolver, Clock, CommandContext,
    CommandExecution, CommandExecutionOutcome, CommandHandler, CommandRegistry, CommandSpec,
    ContextHooks, DEFAULT_ASYNC_SHUTDOWN_HOOK_TIMEOUT, DiagnosticSnapshot, HeuristicTokenCounter,
    HostUiDescriptorsProvider, InMemoryObservabilitySink, JsonlObservabilitySink, LifecycleHooks,
    LiveModelRewriteState, ModelResolveRequest, ModelResolver, ModelRewritePolicy, PermissionHooks,
    PermissionOverlay, PermissionOverlayChain, PermissionOverlayFn, PromptAndSkillsHooks,
    ProviderAuthConfig, ProviderBuildRequest, ProviderTimeoutConfig, ResolvedCommandCatalog,
    ResourceReloadPolicy, ResourceReloadReport, RuntimeCommandHandler, RuntimeConfig, RuntimeHooks,
    RuntimeModelRewriteContext, RuntimeSession, SessionAttachContext, SessionContribution,
    SessionContributor, SessionEventSink as EventSink, SessionOptions, SessionPaths,
    SessionServices, SharedSlot, SkillsRuntimeConfig, StatelessCommandAdapter, SystemClock,
    TokenCounter, ToolHooks, UiAndCommandHooks, UserInputSlot, attach_session_contributors,
    attach_session_contributors_with_timeout, build_catalog_with_base, build_skill_tool,
    build_skill_tool_from_handle, cleanup_contributions_reverse, is_reserved_skill_prefix,
    merge_contributions_into_hooks, options_api_key_store, resolve_model_rewrite_validator,
    runtime_model_rewrite_validator, validate_providers_with_factory,
};
#[cfg(feature = "app-server")]
pub use loom_runtime::{
    AppServerFactoryBuilder, ApprovalRecorderWrapper, RuntimeSessionBackend,
    apply_approval_recorder_wrappers, model_list_summaries,
};
#[cfg(feature = "extensions")]
pub use loom_runtime::{
    ExtensionHostSpec, RuntimeExtensionController, RuntimeSubagentService, SessionHandoffCallback,
    SubagentControlPort,
};
#[cfg(feature = "mcp")]
pub use loom_runtime::{McpConfig, McpConnectPolicy, McpSettings};
#[cfg(all(feature = "extensions", feature = "collab"))]
pub use loom_runtime::{RuntimeBoardService, RuntimeMilestoneArtifactsService};
pub use loom_session::{
    AsyncFileSessionStore, DEFAULT_WRITER_QUEUE_CAPACITY, FileSessionStore, SessionStore,
    Summarizer,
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
#[cfg(feature = "tools")]
pub use loom_tools::{
    BaseToolsConfig, BashTool, EditTool, FsBackend, FsError, FsMetadata, FsWriteOptions,
    GlobRequest, GlobTool, GrepRequest, GrepTool, ImageProcessingConfig, LocalFsBackend,
    LocalShellBackend, LocalWalkSearchBackend, ReadTool, SearchBackend, ShellBackend,
    ShellExecOutput, ShellExecRequest, ShellOutputSink, ShellStream, WriteTool, base_tool_groups,
    base_tools,
};
