//! Embedded Lua extension adapter for loom-harness.
//!
//! Scripts are trusted code (there is no sandbox). [`LuaRuntimeAdapter`]
//! implements [`loom_ext::abi::RuntimeAdapter`] by loading each Lua extension
//! into its own isolated OS thread and `mlua::Lua` VM with zero shared mutable
//! Lua globals across extensions. All host mutations, reads, UI requests,
//! jobs, and nested tool executions flow through the host's
//! [`loom_ext::abi::HostServiceRouter`].
//!
//! # Discovery and capabilities
//!
//! [`discover_lua_specs`] discovers top-level `*.lua` files and packages
//! (directories containing `manifest.toml`) in [`extension_dirs`]: the layout's
//! user config extensions directory first, then its project state extensions
//! directory when the workspace is trusted, sorted within each directory,
//! skipping symbolic links. Explicit `package_dirs` load after script
//! directories. Manifest parsing, API-version checks, and capability grants
//! come from `loom_ext::abi`; this adapter implements
//! [`EXTENSION_API_VERSION`] (`1`).
//!
//! # Lua surface
//!
//! Every loaded script receives a per-extension global `loom` table:
//!
//! - Registrations (during load): `loom.register_tool`,
//!   `loom.register_command`, `loom.register_provider`,
//!   `loom.register_middleware`, `loom.register_skill`,
//!   `loom.register_template`, `loom.register_subagent`, `loom.register_slot`,
//!   and `loom.on(event, fn)`.
//! - Host-service bridges: `loom.append_entry`, `loom.append_content`,
//!   `loom.set_state`, `loom.json`, `loom.model`, `loom.models`, `loom.jobs`,
//!   `loom.bus`, `loom.ephemeral`, `loom.cache`, and `loom.ui`.
//!
//! Callback contexts (`ctx`) expose scope metadata (`session_id`, `agent_id`,
//! `parent_session_id`, `agent_kind`, `model`, `trigger`, `background_work`,
//! `host`, `scope`), paths (`workspace`, `config_dir`, `extension_dir`),
//! validated `config`, `is_cancelled()`, `emit_update(value)`, `log(...)`, and
//! router-backed helpers (`append_entry`, `read_entries`, `session`,
//! `request_input`, `execute_tool`, `invoke`, UI helpers, session-control
//! helpers, and job helpers).

mod convert;
mod decision;
pub mod isolated;
mod json_api;
mod syntax;
mod thread_bridge;
mod tool;
mod tool_meta;
pub mod workflow;

use std::path::PathBuf;
use std::time::Duration;

use loom_layout::WorkspaceLayout;

pub use isolated::{
    LuaAdapterGeneration, LuaDiscoveryResult, LuaRuntimeAdapter, discover_lua_specs,
    discover_lua_specs_in_dirs, discover_lua_specs_in_dirs_with_satisfied_deps,
    discover_lua_specs_with_satisfied_deps,
};
pub use loom_subagent::SubagentDefinition;
pub use syntax::{LuaPackageValidator, validate_lua_file, validate_lua_syntax};
pub use workflow::{
    DEFAULT_WORKFLOWS_MANIFEST_FILENAME, LuaWorkflowRunner, WorkflowDescriptor, WorkflowDiagnostic,
    WorkflowDiagnosticSeverity, WorkflowDiscoveryConfig, WorkflowDiscoveryReport,
    WorkflowRunRequest, WorkflowRunResult, WorkflowSource, discover_workflows,
};

/// Default upper bound for one Lua callback invocation.
pub const DEFAULT_CALLBACK_TIMEOUT: Duration = Duration::from_secs(30);

/// Extension API version implemented by this runtime (matches
/// `loom_ext::abi::ABI_API_VERSION`).
pub const EXTENSION_API_VERSION: u32 = loom_ext::abi::ABI_API_VERSION;

/// Script directories in load order: the layout's user config extensions
/// directory (when configured), then the project state extensions directory
/// when the workspace is trusted. Missing directories are skipped while
/// loading.
pub fn extension_dirs(layout: &WorkspaceLayout, workspace_trusted: bool) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(config_dir) = layout.user_extensions_dir() {
        dirs.push(config_dir);
    }
    if workspace_trusted {
        dirs.push(layout.extensions_dir());
    }
    dirs
}
