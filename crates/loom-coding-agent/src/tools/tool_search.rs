use std::collections::BTreeSet;
use std::sync::Arc;

use async_trait::async_trait;
use loom_core::{
    ExecutionMode, Tool, ToolAnnotations, ToolContext, ToolExposure, ToolGroup, ToolOrigin,
    ToolResult, Toolkit, parse_tool_args,
};
use serde::Deserialize;
use serde_json::{Value, json};

/// Tool that activates deferred tools and [`ToolGroup`]s by keyword.
pub struct ToolSearchTool {
    description: String,
    toolkit: Toolkit,
}

fn searchable_namespaces(toolkit: &Toolkit) -> Vec<String> {
    let mut namespaces: BTreeSet<String> = BTreeSet::new();
    for tool in toolkit.all_tools() {
        if tool.exposure() == ToolExposure::Hidden {
            continue;
        }
        if let Some(namespace) = tool.namespace() {
            namespaces.insert(namespace.to_string());
        }
    }
    namespaces.into_iter().collect()
}

fn deferred_tool_lines(toolkit: &Toolkit) -> Vec<String> {
    toolkit
        .all_tools()
        .into_iter()
        .filter(|tool| tool.exposure() == ToolExposure::Deferred)
        .map(|tool| format!("- {}: {}", tool.name(), tool.description()))
        .collect()
}

fn has_searchable_deferred_tool(toolkit: &Toolkit) -> bool {
    toolkit
        .all_tools()
        .iter()
        .any(|tool| tool.exposure() == ToolExposure::Deferred)
}

impl ToolSearchTool {
    pub fn new(toolkit: Toolkit) -> Self {
        let mut description = format!(
            "Activate on-demand tool groups by keyword. Matched groups become available on the next turn.\nAvailable groups:\n{}",
            toolkit.groups_metadata()
        );
        let namespaces = searchable_namespaces(&toolkit);
        if !namespaces.is_empty() {
            description.push_str("\nAvailable namespaces:\n");
            for namespace in namespaces {
                description.push_str(&format!("- {namespace}\n"));
            }
            if description.ends_with('\n') {
                description.pop();
            }
        }
        let deferred = deferred_tool_lines(&toolkit);
        if !deferred.is_empty() {
            description.push_str("\nAvailable deferred tools:\n");
            description.push_str(&deferred.join("\n"));
        }
        Self {
            description,
            toolkit,
        }
    }
}

/// Build a toolkit and, when it has groups or Deferred tools and no existing
/// `tool_search` tool, inject the coding-agent tool search implementation.
pub fn toolkit_with_tool_search(tools: Vec<Arc<dyn Tool>>, groups: Vec<ToolGroup>) -> Toolkit {
    let tools_with_origins = tools
        .into_iter()
        .map(|tool| (tool, ToolOrigin::Builtin))
        .collect();
    toolkit_with_tool_search_with_origins(tools_with_origins, groups)
}

/// [`toolkit_with_tool_search`] preserving host-stamped tool origins.
pub fn toolkit_with_tool_search_with_origins(
    tools: Vec<(Arc<dyn Tool>, ToolOrigin)>,
    groups: Vec<ToolGroup>,
) -> Toolkit {
    toolkit_with_tool_search_with_origins_policy(tools, groups, true)
}

/// [`toolkit_with_tool_search_with_origins`] with an explicit switch for the
/// host-injected `tool_search` tool so `[builtins] disabled` can remove it
/// without removing the tool groups themselves.
pub fn toolkit_with_tool_search_with_origins_policy(
    tools: Vec<(Arc<dyn Tool>, ToolOrigin)>,
    groups: Vec<ToolGroup>,
    inject_search: bool,
) -> Toolkit {
    let toolkit = Toolkit::new_with_origins(tools, groups);
    if !inject_search {
        return toolkit;
    }
    let has_search = toolkit
        .all_tools()
        .iter()
        .any(|tool| tool.name() == "tool_search");
    if has_search || (toolkit.groups().is_empty() && !has_searchable_deferred_tool(&toolkit)) {
        return toolkit;
    }
    let search = Arc::new(ToolSearchTool::new(toolkit.clone()));
    toolkit.with_tool_origin(search, ToolOrigin::Builtin)
}

#[derive(Deserialize)]
struct ToolSearchArgs {
    query: String,
}

fn display_matches(matches: &[String]) -> String {
    if matches.is_empty() {
        "none".to_string()
    } else {
        matches.join(", ")
    }
}

#[async_trait]
impl Tool for ToolSearchTool {
    fn name(&self) -> &str {
        "tool_search"
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "description": "Keywords naming a tool group or capability to activate"
                }
            },
            "required": ["query"]
        })
    }

    fn execution_mode(&self) -> ExecutionMode {
        // Activation mutates shared toolkit state, so serialize any batch
        // that contains a search.
        ExecutionMode::Sequential
    }

    fn annotations(&self) -> ToolAnnotations {
        ToolAnnotations {
            read_only_hint: true,
            ..ToolAnnotations::default()
        }
    }

    fn is_read_only(&self) -> bool {
        // Activation only changes what is visible to the model, not workspace
        // or external state, so it should not require approval.
        true
    }

    fn is_concurrency_safe(&self) -> bool {
        false
    }

    async fn execute(&self, args: Value, _ctx: ToolContext) -> ToolResult {
        let args: ToolSearchArgs = match parse_tool_args(args) {
            Ok(args) => args,
            Err(err) => return err,
        };
        let outcome = self.toolkit.search_and_activate(&args.query);
        if outcome.matched_groups.is_empty()
            && outcome.matched_namespaces.is_empty()
            && outcome.matched_tools.is_empty()
        {
            let available: Vec<&str> = self
                .toolkit
                .groups()
                .iter()
                .map(|group| group.name.as_str())
                .collect();
            let available = if available.is_empty() {
                "(none)".to_string()
            } else {
                available.join(", ")
            };
            let mut message = format!("no tool groups matched; available groups: {available}");
            let namespaces = searchable_namespaces(&self.toolkit);
            if !namespaces.is_empty() {
                message.push_str(&format!(
                    "\navailable namespaces: {}",
                    namespaces.join(", ")
                ));
            }
            let deferred: Vec<String> = self
                .toolkit
                .all_tools()
                .into_iter()
                .filter(|tool| tool.exposure() == ToolExposure::Deferred)
                .map(|tool| tool.name().to_string())
                .collect();
            if !deferred.is_empty() {
                message.push_str(&format!(
                    "\navailable deferred tools: {}",
                    deferred.join(", ")
                ));
            }
            return ToolResult::text(message);
        }
        ToolResult::text(format!(
            "matched groups: {}\nmatched namespaces: {}\nmatched tools: {}\nnewly activated tools: {}",
            display_matches(&outcome.matched_groups),
            display_matches(&outcome.matched_namespaces),
            display_matches(&outcome.matched_tools),
            display_matches(&outcome.newly_active_tools),
        ))
    }
}
