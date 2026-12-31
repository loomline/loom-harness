use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{Value, json};

use loom_core::{ErrorKind, Tool, ToolAnnotations, ToolContext, ToolResult};
use loom_subagent::{
    McpToolMetadata, SubagentDefinition, apply_tool_filter,
    apply_tool_filter_with_delegation_names, apply_tool_filter_with_options,
    ensure_toolset_non_empty,
};

struct NamedTool {
    name: String,
    read_only_hint: bool,
}

#[async_trait]
impl Tool for NamedTool {
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> &str {
        "test tool"
    }

    fn parameters(&self) -> Value {
        json!({"type": "object", "properties": {}})
    }

    fn annotations(&self) -> ToolAnnotations {
        ToolAnnotations {
            read_only_hint: self.read_only_hint,
            ..Default::default()
        }
    }

    async fn execute(&self, _args: Value, _ctx: ToolContext) -> ToolResult {
        ToolResult::text(self.name.clone())
    }
}

fn tools(names: &[&str]) -> Vec<Arc<dyn Tool>> {
    names
        .iter()
        .map(|name| {
            Arc::new(NamedTool {
                name: (*name).to_string(),
                read_only_hint: false,
            }) as Arc<dyn Tool>
        })
        .collect()
}

fn names(filtered: &[Arc<dyn Tool>]) -> Vec<String> {
    filtered
        .iter()
        .map(|tool| tool.name().to_string())
        .collect()
}

#[test]
fn allowlist_keeps_only_listed_tools_in_original_order() {
    let source = tools(&["bash", "read", "write", "grep"]);
    let definition = SubagentDefinition::named("reader")
        .with_tools(vec!["grep".to_string(), "read".to_string()]);
    let filtered = apply_tool_filter(source, &definition, 1, 1, &[]);
    assert_eq!(names(&filtered), vec!["read", "grep"]);
}

#[test]
fn deny_takes_precedence_over_allowlist_and_none_inherits() {
    let source = tools(&["read", "write", "bash"]);
    let deny = SubagentDefinition::named("readonly")
        .with_tools(vec![
            "read".to_string(),
            "write".to_string(),
            "bash".to_string(),
        ])
        .with_disallowed_tools(vec!["write".to_string(), "bash".to_string()]);
    let filtered = apply_tool_filter(source, &deny, 1, 1, &[]);
    assert_eq!(names(&filtered), vec!["read"]);

    let inherit =
        SubagentDefinition::named("inherit").with_disallowed_tools(vec!["bash".to_string()]);
    let filtered = apply_tool_filter(tools(&["read", "write", "bash"]), &inherit, 1, 1, &[]);
    assert_eq!(names(&filtered), vec!["read", "write"]);
}

#[test]
fn unknown_allow_or_deny_names_are_simply_absent() {
    let source = tools(&["read", "write"]);
    let definition = SubagentDefinition::named("sparse")
        .with_tools(vec!["read".to_string(), "missing".to_string()])
        .with_disallowed_tools(vec!["also_missing".to_string()]);
    let filtered = apply_tool_filter(source, &definition, 1, 1, &[]);
    assert_eq!(names(&filtered), vec!["read"]);

    let all_missing = SubagentDefinition::named("empty")
        .with_tools(vec!["missing".to_string()])
        .with_disallowed_tools(vec!["also_missing".to_string()]);
    let filtered = apply_tool_filter(tools(&["read"]), &all_missing, 1, 1, &[]);
    assert!(filtered.is_empty());
}

#[test]
fn framework_excluded_tools_are_always_removed() {
    let source = tools(&["read", "ask_user", "enter_plan_mode", "exit_plan_mode"]);
    let definition = SubagentDefinition::named("wide").with_tools(vec![
        "read".to_string(),
        "ask_user".to_string(),
        "enter_plan_mode".to_string(),
        "exit_plan_mode".to_string(),
    ]);
    let filtered = apply_tool_filter(
        source,
        &definition,
        1,
        1,
        &["ask_user", "enter_plan_mode", "exit_plan_mode"],
    );
    assert_eq!(names(&filtered), vec!["read"]);
}

#[test]
fn delegate_is_removed_at_max_depth_but_kept_below_it() {
    let source = tools(&["read", "delegate"]);
    let definition = SubagentDefinition::named("worker");

    let below = apply_tool_filter(tools(&["read", "delegate"]), &definition, 1, 2, &[]);
    assert_eq!(names(&below), vec!["read", "delegate"]);

    let at_limit = apply_tool_filter(source, &definition, 2, 2, &[]);
    assert_eq!(names(&at_limit), vec!["read"]);

    let root_child = SubagentDefinition::named("worker").with_tools(vec!["delegate".to_string()]);
    let at_default_limit = apply_tool_filter(tools(&["delegate"]), &root_child, 1, 1, &[]);
    assert!(at_default_limit.is_empty());
}

#[test]
fn empty_toolset_is_detectable_with_definition_name() {
    let definition = SubagentDefinition::named("narrow").with_tools(vec!["missing".to_string()]);
    let filtered = apply_tool_filter(tools(&["read", "write"]), &definition, 1, 1, &[]);
    assert!(filtered.is_empty());
    let error = ensure_toolset_non_empty(&definition, &filtered).unwrap_err();
    assert_eq!(error.kind, ErrorKind::ToolError);
    assert_eq!(error.message, "definition `narrow` resolved no tools");

    let non_empty = tools(&["read"]);
    assert!(ensure_toolset_non_empty(&definition, &non_empty).is_ok());
}

#[test]
fn host_supplied_delegation_names_are_removed_only_at_max_depth() {
    let names_to_drop = ["delegate", "send_message", "stop_subagent"];
    let source = tools(&["read", "delegate", "send_message", "stop_subagent", "write"]);
    let definition = SubagentDefinition::named("worker");

    let below =
        apply_tool_filter_with_delegation_names(source, &definition, 1, 2, &[], &names_to_drop);
    assert_eq!(
        names(&below),
        vec!["read", "delegate", "send_message", "stop_subagent", "write"]
    );

    let at_limit = apply_tool_filter_with_delegation_names(
        tools(&["read", "delegate", "send_message", "stop_subagent", "write"]),
        &definition,
        2,
        2,
        &[],
        &names_to_drop,
    );
    assert_eq!(names(&at_limit), vec!["read", "write"]);
}

#[test]
fn host_supplied_delegation_names_keep_other_filter_semantics() {
    let source = tools(&["read", "custom_delegate", "ask_user", "bash"]);
    let definition = SubagentDefinition::named("worker")
        .with_tools(vec![
            "read".to_string(),
            "custom_delegate".to_string(),
            "ask_user".to_string(),
        ])
        .with_disallowed_tools(vec!["bash".to_string()]);

    let filtered = apply_tool_filter_with_delegation_names(
        source,
        &definition,
        1,
        1,
        &["ask_user"],
        &["custom_delegate"],
    );
    assert_eq!(names(&filtered), vec!["read"]);

    let below = apply_tool_filter_with_delegation_names(
        tools(&["read", "custom_delegate"]),
        &definition,
        1,
        2,
        &["ask_user"],
        &["custom_delegate"],
    );
    assert_eq!(names(&below), vec!["read", "custom_delegate"]);
}

#[test]
fn default_filter_only_treats_the_default_delegate_name_as_recursive() {
    let source = tools(&["read", "delegate", "custom_delegate"]);
    let definition = SubagentDefinition::named("worker");
    let filtered = apply_tool_filter(source, &definition, 1, 1, &[]);
    assert_eq!(names(&filtered), vec!["read", "custom_delegate"]);
}

#[test]
fn mcp_selectors_match_original_metadata_and_read_only_excludes_untrusted_mcp() {
    let source: Vec<Arc<dyn Tool>> = vec![
        Arc::new(NamedTool {
            name: "read".to_string(),
            read_only_hint: true,
        }),
        Arc::new(NamedTool {
            name: "write".to_string(),
            read_only_hint: false,
        }),
        Arc::new(NamedTool {
            name: "hashed_docs_search_a1b2".to_string(),
            read_only_hint: true,
        }),
        Arc::new(NamedTool {
            name: "hashed_untrusted_fetch_c3d4".to_string(),
            read_only_hint: true,
        }),
    ];
    let resolver = |tool: &dyn Tool| match tool.name() {
        "hashed_docs_search_a1b2" => Some(McpToolMetadata::new("docs", "search", true)),
        "hashed_untrusted_fetch_c3d4" => Some(McpToolMetadata::new("untrusted", "fetch", false)),
        _ => None,
    };

    let def = SubagentDefinition::named("reader-mcp")
        .with_read_only(true)
        .with_tools(vec![
            "read".to_string(),
            "write".to_string(),
            "mcp__docs__search".to_string(),
            "mcp__untrusted__fetch".to_string(),
        ]);
    let filtered =
        apply_tool_filter_with_options(source, &def, 1, 10, &[], &["delegate"], Some(&resolver));
    assert_eq!(names(&filtered), vec!["read", "hashed_docs_search_a1b2"]);

    // Disallow via original MCP selector also takes precedence.
    let deny_source: Vec<Arc<dyn Tool>> = vec![Arc::new(NamedTool {
        name: "hashed_docs_search_a1b2".to_string(),
        read_only_hint: true,
    })];
    let deny_def = SubagentDefinition::named("deny-mcp")
        .with_disallowed_tools(vec!["mcp__docs__search".to_string()]);
    let denied = apply_tool_filter_with_options(
        deny_source,
        &deny_def,
        1,
        10,
        &[],
        &["delegate"],
        Some(&resolver),
    );
    assert!(denied.is_empty());
}
