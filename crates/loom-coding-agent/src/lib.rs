pub mod app_server;
pub mod approval;
pub mod artifacts;
pub mod attachments;
mod budget;
pub mod builtin_policy;
pub mod builtins;
pub mod commands;
pub mod compaction;
pub mod config;
pub mod context_files;
pub mod cost;
pub mod ext_commands;
mod extension_host;
pub mod extensions;
pub mod frontend;
pub mod host;
pub mod mcp;
pub mod media;
pub mod packages;
pub mod permission;
pub(crate) mod permission_modes;
pub mod prompt;
pub mod session;
mod session_build;
pub use session_build::{SESSIONS_SUBDIR, sessions_dir};
pub mod subagent;
pub mod tasks;
pub mod tools;
pub mod workflows;

pub use app_server::{
    CodingSessionBackend, app_server_factory, app_server_factory_async_with_registry,
    app_server_factory_with_options, model_list_summaries,
};
pub use approval::{
    ApprovalRequest, ChannelPermissionBroker, ChannelUserInputBroker, UserInputRequest,
};
pub use builtin_policy::{
    BUILTIN_POLICY, BuiltinDisableSet, BuiltinKind, BuiltinPolicyEntry,
    allows_external_registration, is_builtin, is_disableable, is_replaceable, policy_entry,
    validate_builtin_policy,
};
pub use config::Config;
pub use frontend::{ext_cli, headless, render, repl};
pub use host::{ExecutionAttachContext, ExecutionBackends, ExecutionContributor, HostContributor};
pub use permission::{CodingPermissionPolicy, CodingPermissionSnapshot, PlanModeState};
pub use session::{
    Clock, CodingSession, ExtensionHostOption, SessionEventSink, SessionOptions, SessionServices,
    SteerHandle, SystemClock, build_system_prompt, build_system_prompt_sections,
};
pub use subagent::{
    ADVISORY_WAKE_TURN_LIMIT, SendMessageOutcome, SubagentContext, SubagentHost,
    SubagentNotifications,
};
