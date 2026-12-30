//! Cross-server MCP tool name disambiguation and exposed tool/group assembly.

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use loom_core::{
    ExecutionMode, ReplaySafety, ResultCompactability, Tool, ToolAnnotations, ToolContext,
    ToolExposure, ToolGroup, ToolResult, ToolScope,
};
use loom_mcp::{MAX_TOOL_NAME_LENGTH, create_mcp_tool_name};
use serde_json::Value;

struct DisambiguatedTool {
    inner: Arc<dyn Tool>,
    exposed_name: String,
}

#[async_trait]
impl Tool for DisambiguatedTool {
    fn name(&self) -> &str {
        &self.exposed_name
    }

    fn description(&self) -> &str {
        self.inner.description()
    }

    fn parameters(&self) -> Value {
        self.inner.parameters()
    }

    fn timeout(&self) -> Option<Duration> {
        self.inner.timeout()
    }

    fn execution_mode(&self) -> ExecutionMode {
        self.inner.execution_mode()
    }

    fn scope(&self) -> ToolScope {
        self.inner.scope()
    }

    fn exposure(&self) -> ToolExposure {
        self.inner.exposure()
    }

    fn namespace(&self) -> Option<&str> {
        self.inner.namespace()
    }

    fn default_active(&self) -> bool {
        self.inner.default_active()
    }

    fn annotations(&self) -> ToolAnnotations {
        self.inner.annotations()
    }

    fn result_compactability(&self) -> ResultCompactability {
        self.inner.result_compactability()
    }

    fn is_read_only(&self) -> bool {
        self.inner.is_read_only()
    }

    fn is_concurrency_safe(&self) -> bool {
        self.inner.is_concurrency_safe()
    }

    fn replay_safety(&self) -> ReplaySafety {
        self.inner.replay_safety()
    }

    fn as_any(&self) -> Option<&dyn std::any::Any> {
        self.inner.as_any()
    }

    async fn execute(&self, args: Value, ctx: ToolContext) -> ToolResult {
        self.inner.execute(args, ctx).await
    }
}

pub(super) fn disambiguate_tool_name(
    server: &str,
    original: &str,
    taken: &HashSet<String>,
) -> String {
    let candidate = create_mcp_tool_name(server, original, |name| taken.contains(name));
    if !taken.contains(&candidate) {
        return candidate;
    }
    for index in 2u64.. {
        let suffix = format!("_{index}");
        let keep = MAX_TOOL_NAME_LENGTH.saturating_sub(suffix.len());
        let prefix: String = candidate.chars().take(keep).collect();
        let indexed = format!("{prefix}{suffix}");
        if !taken.contains(&indexed) {
            return indexed;
        }
    }
    unreachable!("unbounded counter always finds a free tool name")
}

pub(super) fn tool_signature(tools: &[Arc<dyn Tool>]) -> Vec<(String, String, String)> {
    tools
        .iter()
        .map(|tool| {
            (
                tool.name().to_string(),
                tool.description().to_string(),
                tool.parameters().to_string(),
            )
        })
        .collect()
}

pub(super) struct ExposedTools {
    pub(super) by_server: BTreeMap<String, Vec<Arc<dyn Tool>>>,
    pub(super) tools: Vec<Arc<dyn Tool>>,
    pub(super) groups: Vec<ToolGroup>,
}

pub(super) fn build_exposed_tools(
    server_tools: &BTreeMap<String, Vec<Arc<dyn Tool>>>,
    server_groups: &BTreeMap<String, ToolGroup>,
) -> ExposedTools {
    let mut taken: HashSet<String> = HashSet::new();
    let mut by_server: BTreeMap<String, Vec<Arc<dyn Tool>>> = BTreeMap::new();
    let mut tools: Vec<Arc<dyn Tool>> = Vec::new();
    let mut groups: Vec<ToolGroup> = Vec::new();

    for (server, raw_tools) in server_tools {
        let mut resolved_for_server = Vec::with_capacity(raw_tools.len());
        let mut member_names = Vec::with_capacity(raw_tools.len());
        for tool in raw_tools {
            let original = tool.name();
            let exposed: Arc<dyn Tool> = if taken.insert(original.to_string()) {
                Arc::clone(tool)
            } else {
                let unique = disambiguate_tool_name(server, original, &taken);
                taken.insert(unique.clone());
                Arc::new(DisambiguatedTool {
                    inner: Arc::clone(tool),
                    exposed_name: unique,
                })
            };
            member_names.push(exposed.name().to_string());
            tools.push(Arc::clone(&exposed));
            resolved_for_server.push(exposed);
        }
        by_server.insert(server.clone(), resolved_for_server);
        if let Some(group) = server_groups.get(server) {
            groups.push(ToolGroup::new(
                group.name.clone(),
                group.description.clone(),
                member_names,
                group.default_active,
            ));
        }
    }

    ExposedTools {
        by_server,
        tools,
        groups,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::connect::DiscoveredServer;
    use crate::mcp::{McpConfig, McpManager, McpSettings};
    use loom_core::ToolOrigin;
    use serde_json::json;

    struct StaticTool {
        name: String,
    }

    #[async_trait]
    impl Tool for StaticTool {
        fn name(&self) -> &str {
            &self.name
        }

        fn description(&self) -> &str {
            "static"
        }

        fn parameters(&self) -> Value {
            json!({})
        }

        async fn execute(&self, _args: Value, _ctx: ToolContext) -> ToolResult {
            ToolResult::text("ok")
        }
    }

    #[test]
    fn rebuild_exposed_tools_disambiguates_cross_server_collisions() {
        let mut manager = McpManager::new(McpConfig::settings(McpSettings::default())).unwrap();
        let colliding = "mcp__shared__collide";
        let alpha_tool: Arc<dyn Tool> = Arc::new(StaticTool {
            name: colliding.to_string(),
        });
        let beta_tool: Arc<dyn Tool> = Arc::new(StaticTool {
            name: colliding.to_string(),
        });
        manager.set_server_contents(
            "beta",
            DiscoveredServer {
                tools: vec![beta_tool],
                tool_count: 1,
                resource_count: 0,
                group: ToolGroup::new("mcp:beta", "beta", vec![colliding.to_string()], false),
            },
        );
        let changed = manager.set_server_contents(
            "alpha",
            DiscoveredServer {
                tools: vec![alpha_tool],
                tool_count: 1,
                resource_count: 0,
                group: ToolGroup::new("mcp:alpha", "alpha", vec![colliding.to_string()], false),
            },
        );
        assert!(changed);
        let names: Vec<&str> = manager.tools().iter().map(|tool| tool.name()).collect();
        assert_eq!(names.len(), 2);
        assert_eq!(names[0], colliding, "sorted server alpha owns plain name");
        assert_ne!(names[1], colliding, "beta collision must be disambiguated");
        assert!(names[1].len() <= MAX_TOOL_NAME_LENGTH);
        let beta_group = manager
            .groups()
            .iter()
            .find(|group| group.name == "mcp:beta")
            .unwrap();
        assert_eq!(beta_group.tools, vec![names[1].to_string()]);
        let origins: Vec<(String, ToolOrigin)> = manager
            .tools_with_origins()
            .into_iter()
            .map(|(tool, origin)| (tool.name().to_string(), origin))
            .collect();
        assert_eq!(
            origins,
            vec![
                (colliding.to_string(), ToolOrigin::mcp("alpha")),
                (names[1].to_string(), ToolOrigin::mcp("beta")),
            ]
        );
    }

    struct CompactabilityTool {
        name: String,
        read_only_hint: bool,
        compactability: loom_core::ResultCompactability,
    }

    #[async_trait]
    impl Tool for CompactabilityTool {
        fn name(&self) -> &str {
            &self.name
        }

        fn description(&self) -> &str {
            "compactability test"
        }

        fn parameters(&self) -> Value {
            json!({})
        }

        fn annotations(&self) -> ToolAnnotations {
            ToolAnnotations {
                read_only_hint: self.read_only_hint,
                ..ToolAnnotations::default()
            }
        }

        fn result_compactability(&self) -> loom_core::ResultCompactability {
            self.compactability
        }

        async fn execute(&self, _args: Value, _ctx: ToolContext) -> ToolResult {
            ToolResult::text("ok")
        }
    }

    #[test]
    fn disambiguated_tool_forwards_result_compactability() {
        use loom_core::ResultCompactability;

        let mut server_tools: BTreeMap<String, Vec<Arc<dyn Tool>>> = BTreeMap::new();
        server_tools.insert(
            "alpha".to_string(),
            vec![
                Arc::new(StaticTool {
                    name: "shared_protected".to_string(),
                }),
                Arc::new(StaticTool {
                    name: "shared_compactable".to_string(),
                }),
            ],
        );
        server_tools.insert(
            "beta".to_string(),
            vec![
                Arc::new(CompactabilityTool {
                    name: "shared_protected".to_string(),
                    read_only_hint: true,
                    compactability: ResultCompactability::Protected,
                }),
                Arc::new(CompactabilityTool {
                    name: "shared_compactable".to_string(),
                    read_only_hint: false,
                    compactability: ResultCompactability::Compactable,
                }),
            ],
        );

        let exposed = build_exposed_tools(&server_tools, &BTreeMap::new());
        let beta = exposed.by_server.get("beta").expect("beta server tools");
        assert_eq!(beta.len(), 2);
        assert_ne!(beta[0].name(), "shared_protected");
        assert_eq!(
            beta[0].result_compactability(),
            ResultCompactability::Protected
        );
        assert!(
            !beta[0].spec().is_result_compactable(),
            "Protected must override read_only_hint == true through DisambiguatedTool"
        );

        assert_ne!(beta[1].name(), "shared_compactable");
        assert_eq!(
            beta[1].result_compactability(),
            ResultCompactability::Compactable
        );
        assert!(
            beta[1].spec().is_result_compactable(),
            "Compactable must override read_only_hint == false through DisambiguatedTool"
        );
    }
}
