//! Session-built built-in extension snapshot assembly, including host-stamped
//! MCP tool origins.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use loom_core::ModelProvider;
use loom_resources::ResourceSet;
use loom_session::SessionStore;
use loom_subagent::RolloutBudget;
use tokio::sync::Mutex as AsyncMutex;

use crate::builtins::{BuiltinInputs, BuiltinSet, McpBuiltin, build_builtins};
use crate::config::{Config, ResolvedModel};
use crate::mcp::McpManager;
use crate::permission::PlanModeState;
use crate::session::SessionServices;
use crate::session_build::UserInputSlot;
use crate::subagent::SubagentHost;

#[allow(clippy::too_many_arguments)]
pub(super) fn construct_builtins(
    workspace: &Path,
    config: &Config,
    resources: &Arc<ResourceSet>,
    user_input_slot: &UserInputSlot,
    subagent: &SubagentHost,
    mcp: &Arc<AsyncMutex<McpManager>>,
    mcp_dirty: &Arc<AtomicBool>,
    provider: &Arc<dyn ModelProvider>,
    resolved: &ResolvedModel,
    store: &Arc<dyn SessionStore>,
    session_id: &str,
    plan: &PlanModeState,
    budget: &Option<Arc<RolloutBudget>>,
    services: &SessionServices,
) -> BuiltinSet {
    let (tools, tool_origins, groups) = {
        let manager = futures::executor::block_on(mcp.lock());
        let tool_origins = manager
            .tools_with_origins()
            .into_iter()
            .map(|(tool, origin)| (tool.name().to_string(), origin))
            .collect();
        (
            manager.tools().to_vec(),
            tool_origins,
            manager.groups().to_vec(),
        )
    };
    build_builtins(BuiltinInputs {
        workspace: workspace.to_path_buf(),
        config_dir: services.config_dir().to_path_buf(),
        plan: plan.clone(),
        session_id: session_id.to_string(),
        resources: resources.clone(),
        user_input: user_input_slot.clone(),
        subagent: subagent.clone(),
        mcp: McpBuiltin {
            manager: mcp.clone(),
            dirty: mcp_dirty.clone(),
            tools,
            tool_origins,
            groups,
        },
        provider: provider.clone(),
        resolved: resolved.clone(),
        store: store.clone(),
        config: config.clone(),
        budget: budget.clone(),
        blob_store: services.blob_store(),
        summarizer: services.injected_summarizer(),
    })
}
