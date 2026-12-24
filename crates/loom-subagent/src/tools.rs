use std::sync::Arc;

use loom_core::Tool;
use loom_core::error::LoomError;

use crate::definition::SubagentDefinition;

/// Conventional name of the delegation tool removed at the depth limit.
pub const DELEGATE_TOOL_NAME: &str = "delegate";

/// Original MCP identity and annotation-trust metadata supplied by a host
/// resolver so `loom-subagent` stays free of `loom-mcp`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpToolMetadata {
    pub server_name: String,
    pub remote_name: String,
    pub annotations_trusted: bool,
}

impl McpToolMetadata {
    pub fn new(
        server_name: impl Into<String>,
        remote_name: impl Into<String>,
        annotations_trusted: bool,
    ) -> Self {
        Self {
            server_name: server_name.into(),
            remote_name: remote_name.into(),
            annotations_trusted,
        }
    }

    pub fn selector(&self) -> String {
        format!("mcp__{}__{}", self.server_name, self.remote_name)
    }
}

/// Resolver returning original MCP metadata for a tool, if it originates from
/// an MCP server.
pub type McpToolMetadataResolver<'a> = dyn Fn(&dyn Tool) -> Option<McpToolMetadata> + Sync + 'a;

/// Apply a definition's tool policy to a host toolset.
///
/// Exclusions are layered: host `framework_excluded` names (interactive or
/// host-restricted tools) are always removed; `delegate` is removed once the
/// child being assembled is at `depth >= max_depth`; the definition's
/// `disallowed_tools` always wins over its `tools` allowlist; `read_only`
/// filters by `ToolAnnotations::read_only_hint`. Unknown names in either
/// definition list are simply absent. Original order is preserved.
pub fn apply_tool_filter(
    tools: Vec<Arc<dyn Tool>>,
    definition: &SubagentDefinition,
    depth: usize,
    max_depth: usize,
    framework_excluded: &[&str],
) -> Vec<Arc<dyn Tool>> {
    apply_tool_filter_with_options(
        tools,
        definition,
        depth,
        max_depth,
        framework_excluded,
        &[DELEGATE_TOOL_NAME],
        None,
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
    apply_tool_filter_with_options(
        tools,
        definition,
        depth,
        max_depth,
        framework_excluded,
        delegation_tool_names,
        None,
    )
}

/// Full tool filter supporting both `mcp__<server>__<tool>` selector matching
/// against original `(server_name, remote_name)` metadata and `read_only`
/// filtering by `ToolAnnotations::read_only_hint` (excluding untrusted MCP
/// tools lacking `annotations_trusted`).
pub fn apply_tool_filter_with_options(
    tools: Vec<Arc<dyn Tool>>,
    definition: &SubagentDefinition,
    depth: usize,
    max_depth: usize,
    framework_excluded: &[&str],
    delegation_tool_names: &[&str],
    mcp_metadata: Option<&McpToolMetadataResolver<'_>>,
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
            let meta = mcp_metadata.and_then(|resolve| resolve(tool.as_ref()));
            if definition
                .disallowed_tools
                .iter()
                .any(|excluded| selector_matches(excluded, name, meta.as_ref()))
            {
                return false;
            }
            if definition.read_only {
                if let Some(mcp) = &meta
                    && !mcp.annotations_trusted
                {
                    return false;
                }
                if !tool.annotations().read_only_hint {
                    return false;
                }
            }
            match &definition.tools {
                Some(allowed) => allowed
                    .iter()
                    .any(|candidate| selector_matches(candidate, name, meta.as_ref())),
                None => true,
            }
        })
        .collect()
}

fn selector_matches(selector: &str, tool_name: &str, meta: Option<&McpToolMetadata>) -> bool {
    if selector == tool_name {
        return true;
    }
    meta.is_some_and(|mcp| mcp.selector() == selector)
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
