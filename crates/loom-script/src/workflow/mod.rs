//! Lazy workflow discovery and ephemeral on-demand Lua workflow runner.
//!
//! Workflows execute outside `LuaRuntimeAdapter`'s long-lived extension VM:
//! each invocation spawns a short-lived sandboxed `mlua::Lua` VM, dispatches
//! concurrent subagent fan-outs onto the host Tokio runtime via a
//! language-agnostic [`loom_subagent::WorkflowExecutor`], and drops the VM as
//! soon as execution completes.

mod discovery;
mod runner;

pub use discovery::{
    DEFAULT_WORKFLOWS_MANIFEST_FILENAME, WorkflowDescriptor, WorkflowDiagnostic,
    WorkflowDiagnosticSeverity, WorkflowDiscoveryConfig, WorkflowDiscoveryReport, WorkflowSource,
    discover_workflows,
};
pub use runner::{LuaWorkflowRunner, WorkflowRunRequest, WorkflowRunResult};
