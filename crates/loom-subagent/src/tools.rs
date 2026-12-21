use std::sync::Arc;

use loom_core::Tool;
use loom_core::error::LoomError;

use crate::definition::SubagentDefinition;

/// Conventional name of the delegation tool removed at the depth limit.
pub const DELEGATE_TOOL_NAME: &str = "delegate";

/// Apply a definition's tool policy to a host toolset.
///
/// Exclusions are layered: host `framework_excluded` names (interactive or
/// recursive tools such as `ask_user`) are always removed; `delegate` is
/// removed once the child being assembled is at `depth >= max_depth`; the
/// definition's `disallowed_tools` always wins over its `tools` allowlist.
/// Unknown names in either definition list are simply absent. Original order
/// is preserved.
pub fn apply_tool_filter(
    tools: Vec<Arc<dyn Tool>>,
    definition: &SubagentDefinition,
    depth: usize,
    max_depth: usize,
    framework_excluded: &[&str],
) -> Vec<Arc<dyn Tool>> {
    apply_tool_filter_with_delegation_names(
        tools,
        definition,
        depth,
        max_depth,
        framework_excluded,
        &[DELEGATE_TOOL_NAME],
    )
}

/// Like [`apply_tool_filter`], but the host supplies every tool name that
/// delegates or controls child agents. Those names are removed at
/// `depth >= max_depth`; all other filtering semantics stay identical.
pub fn apply_tool_filter_with_delegation_names(
    tools: Vec<Arc<dyn Tool>>,
    definition: &SubagentDefinition,
    depth: usize,
    max_depth: usize,
    framework_excluded: &[&str],
    delegation_tool_names: &[&str],
) -> Vec<Arc<dyn Tool>> {
    tools
        .into_iter()
        .filter(|tool| {
            let name = tool.name();
            if framework_excluded.contains(&name) {
                return false;
            }
            if depth >= max_depth && delegation_tool_names.contains(&name) {
                return false;
            }
            if definition
                .disallowed_tools
                .iter()
                .any(|excluded| excluded == name)
            {
                return false;
            }
            match &definition.tools {
                Some(allowed) => allowed.iter().any(|candidate| candidate == name),
                None => true,
            }
        })
        .collect()
}

/// Fail a spawn/run with a clear error when a definition leaves no tools.
pub fn ensure_toolset_non_empty(
    definition: &SubagentDefinition,
    tools: &[Arc<dyn Tool>],
) -> Result<(), LoomError> {
    if tools.is_empty() {
        return Err(LoomError::tool(format!(
            "definition `{}` resolved no tools",
            definition.name
        )));
    }
    Ok(())
}
