//! Built-in coding-agent extension metadata and capability tool names.
//!
//! Session tools, hooks, middleware, and command handlers are wired directly
//! through the coding host runtime seams; this module keeps the protocol
//! metadata for the built-in extension layer and the tool capability list used
//! for package validation.

use loom_protocol::results::ExtensionInfo;
use loom_resources::ResourceSet;

pub mod abi;

pub use abi::{
    CODING_PLAN_READ_CAP, CODING_PLAN_SERVICE, CODING_PLAN_WRITE_CAP, CodingBuiltinExtension,
    CodingPlanInputPredicate, CodingPlanService, PLAN_MODE_ACTIVE_CODE, coding_builtin_adapter,
};

pub(crate) const BUILTIN_SOURCE: &str = "builtin";
pub(crate) const BUILTIN_GENERATION: u64 = 1;

pub(crate) const MCP_COMMAND_DESCRIPTION: &str =
    "Inspect and manage MCP servers: list, add, remove, disable, enable, reload";

fn builtin_info(name: &str, capabilities: &[&str]) -> ExtensionInfo {
    ExtensionInfo {
        name: format!("{BUILTIN_SOURCE}:{name}"),
        version: env!("CARGO_PKG_VERSION").to_string(),
        source: Some(BUILTIN_SOURCE.to_string()),
        api_version: Some(loom_ext::abi::ABI_API_VERSION.to_string()),
        capabilities: capabilities
            .iter()
            .map(|token| (*token).to_string())
            .collect(),
        errors: Vec::new(),
    }
}

/// Protocol metadata for the built-in extension layer, in registration order.
pub(crate) fn builtin_extension_infos() -> Vec<ExtensionInfo> {
    vec![
        builtin_info("context", &[loom_ext::abi::HOOK_REGISTER]),
        builtin_info(
            "plan",
            &[loom_ext::abi::TOOL_REGISTER, loom_ext::abi::HOOK_REGISTER],
        ),
        builtin_info("ask_user", &[loom_ext::abi::TOOL_REGISTER]),
        builtin_info("delegate", &[loom_ext::abi::TOOL_REGISTER]),
        builtin_info("skill", &[loom_ext::abi::TOOL_REGISTER]),
        builtin_info("tool_search", &[loom_ext::abi::TOOL_REGISTER]),
        builtin_info(
            "mcp",
            &[
                loom_ext::abi::TOOL_REGISTER,
                loom_ext::abi::COMMAND_REGISTER,
            ],
        ),
        builtin_info("compaction", &[loom_ext::abi::MIDDLEWARE_REGISTER]),
    ]
}

/// Tool names exposed to package capability checks, including the built-in
/// extension tools and the skill tool when skills are available.
pub(crate) fn capability_tool_names(resources: &ResourceSet) -> Vec<String> {
    let mut tools = [
        "read",
        "write",
        "edit",
        "bash",
        "glob",
        "grep",
        "enter_plan_mode",
        "exit_plan_mode",
        "ask_user",
        "delegate",
        "send_message",
        "stop_subagent",
        "context_read",
        "context_search",
        "tool_search",
    ]
    .into_iter()
    .map(String::from)
    .collect::<Vec<_>>();
    if !resources.skills.is_empty() && resources.has_model_invocable_skills() {
        tools.push("skill".to_string());
    }
    tools
}
