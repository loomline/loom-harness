//! Coding-agent workflow discovery and execution helpers over
//! `loom_script::workflow`.
//!
//! Keeps `.agents/workflows` and `<config_dir>/workflows` path policies in
//! `loom-coding-agent` so `loom-script` stays free of application-specific
//! default paths.

#[cfg(feature = "scripting")]
use std::path::{Component, Path, PathBuf};
#[cfg(feature = "scripting")]
use std::sync::Arc;

#[cfg(feature = "scripting")]
use loom_core::LoomError;
#[cfg(feature = "scripting")]
use loom_script::workflow::{
    LuaWorkflowRunner, WorkflowDiscoveryConfig, WorkflowDiscoveryReport, WorkflowRunRequest,
    WorkflowRunResult, discover_workflows,
};
#[cfg(feature = "scripting")]
use loom_subagent::{SubagentToolHost, SubagentWorkflowExecutor, WorkflowExecutor};

#[cfg(feature = "scripting")]
use crate::config::{Config, detect_git_repo_root};

/// Workspace-relative directory scanned for project Lua workflows when
/// `config.trust_project` is true.
pub const WORKSPACE_WORKFLOWS_SUBDIR: &str = ".agents/workflows";

/// Global config-relative directory scanned for user Lua workflows.
pub const GLOBAL_WORKFLOWS_SUBDIR: &str = "workflows";

#[cfg(feature = "scripting")]
fn package_workflow_entries(package_dirs: &[PathBuf]) -> Vec<(String, PathBuf)> {
    let mut entries = Vec::new();
    for dir in package_dirs {
        let Ok(manifest_raw) = std::fs::read_to_string(dir.join("manifest.toml")) else {
            continue;
        };
        let Ok(manifest) = loom_ext::abi::parse_abi_manifest_toml(&manifest_raw) else {
            continue;
        };
        for relative in &manifest.workflows {
            let rel = Path::new(relative);
            if rel.is_absolute()
                || rel.components().any(|component| {
                    matches!(
                        component,
                        Component::ParentDir | Component::RootDir | Component::Prefix(_)
                    )
                })
            {
                continue;
            }
            entries.push((manifest.name.clone(), dir.join(rel)));
        }
    }
    entries
}

/// Build the [`WorkflowDiscoveryConfig`] for coding-agent paths: workspace
/// `.agents/workflows` (trust-gated), global `<config_dir>/workflows`, and
/// `workflows` entries declared by active materialized packages.
#[cfg(feature = "scripting")]
pub fn coding_workflow_discovery_config(
    workspace: &Path,
    config_dir: &Path,
    config: &Config,
    package_dirs: &[PathBuf],
) -> WorkflowDiscoveryConfig {
    let repo_root = detect_git_repo_root(workspace);
    WorkflowDiscoveryConfig {
        workspace_dirs: vec![workspace.join(WORKSPACE_WORKFLOWS_SUBDIR)],
        global_dirs: vec![config_dir.join(GLOBAL_WORKFLOWS_SUBDIR)],
        package_entries: package_workflow_entries(package_dirs),
        trust_project: config.trust_project,
        repo_root,
    }
}

/// Statically discover workflows from workspace `.agents/workflows`, global
/// `<config_dir>/workflows`, and active package `workflows` entries without
/// executing any Lua code.
#[cfg(feature = "scripting")]
pub fn discover_coding_workflows(
    workspace: &Path,
    config_dir: &Path,
    config: &Config,
    package_dirs: &[PathBuf],
) -> WorkflowDiscoveryReport {
    let discovery_config =
        coding_workflow_discovery_config(workspace, config_dir, config, package_dirs);
    discover_workflows(&discovery_config)
}

/// Execute a workflow request through [`SubagentWorkflowExecutor`] and
/// [`LuaWorkflowRunner`].
#[cfg(feature = "scripting")]
pub async fn run_coding_workflow(
    host: Arc<dyn SubagentToolHost>,
    request: WorkflowRunRequest,
) -> Result<WorkflowRunResult, LoomError> {
    let executor: Arc<dyn WorkflowExecutor> = Arc::new(SubagentWorkflowExecutor::new(host));
    LuaWorkflowRunner::new().run(executor, request).await
}
