//! MCP server connection and tool/resource discovery.

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use futures::FutureExt;
use loom_core::error::{ErrorKind, ErrorPhase};
use loom_core::{
    ExecutionMode, LoomError, Tool, ToolAnnotations, ToolContext, ToolGroup, ToolResult,
    parse_tool_args,
};
use loom_mcp::{
    HttpConfig, McpClient, McpResource, McpTool, McpToolAdapter, OAuthTokenStore, StdioConfig,
    create_mcp_tool_name, filter_tools,
};
use serde::Deserialize;
use serde_json::{Value, json};

use super::config::{McpServerConfig, config_error};
use super::diff::WrapperConfig;
use super::truncate_chars;

const RESOURCE_PREVIEW_RESOURCES: usize = 20;
const RESOURCE_PREVIEW_CHARS: usize = 4000;

#[derive(Deserialize)]
struct ReadResourceArgs {
    uri: String,
}

struct McpResourceTool {
    client: Arc<McpClient>,
    server_name: String,
    name: String,
    description: String,
    catalog_generation: u64,
    active_generation: Arc<AtomicU64>,
}

#[async_trait]
impl Tool for McpResourceTool {
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "uri": {"type": "string"}
            },
            "required": ["uri"]
        })
    }

    fn timeout(&self) -> Option<Duration> {
        Some(self.client.request_timeout())
    }

    fn execution_mode(&self) -> ExecutionMode {
        ExecutionMode::Sequential
    }

    fn annotations(&self) -> ToolAnnotations {
        ToolAnnotations {
            read_only_hint: true,
            ..ToolAnnotations::default()
        }
    }

    fn is_read_only(&self) -> bool {
        true
    }

    async fn execute(&self, args: Value, ctx: ToolContext) -> ToolResult {
        let current_gen = self.active_generation.load(Ordering::Acquire);
        if current_gen != self.catalog_generation {
            let error = LoomError::new(
                ErrorKind::Conflict,
                format!(
                    "mcp resource tool `read_resource` on server `{}` bound to stale catalog generation {} (active {current_gen}); re-activate before calling",
                    self.server_name, self.catalog_generation
                ),
            )
            .with_phase(ErrorPhase::Tool)
            .with_retryable(false)
            .with_details(json!({
                "code": "stale_catalog_generation",
                "bound_generation": self.catalog_generation,
                "active_generation": current_gen,
                "server": self.server_name,
                "tool": "read_resource",
            }));
            return ToolResult::with_error(error.clone(), format!("mcp tool error: {error}"));
        }
        let args: ReadResourceArgs = match parse_tool_args(args) {
            Ok(args) => args,
            Err(error) => return error,
        };
        match self
            .client
            .read_resource_with_cancel(&args.uri, &ctx.cancel)
            .await
        {
            Ok(content) => ToolResult {
                content,
                is_error: false,
                synthetic: false,
                error: None,
                failure: None,
                structured_output: None,
            },
            Err(error) => ToolResult::with_error(error.clone(), format!("mcp tool error: {error}")),
        }
    }
}

fn resource_tool_description(server: &str, resources: &[McpResource]) -> String {
    let mut lines = vec![format!(
        "Read a resource from MCP server `{server}` by passing its `uri`."
    )];
    if resources.is_empty() {
        lines.push("This server reports no resources.".to_string());
    } else {
        let mut sorted: Vec<&McpResource> = resources.iter().collect();
        sorted.sort_by(|a, b| a.uri.cmp(&b.uri).then_with(|| a.name.cmp(&b.name)));
        lines.push("Available resources:".to_string());
        for resource in sorted.into_iter().take(RESOURCE_PREVIEW_RESOURCES) {
            let mut line = format!("- {}", truncate_chars(&resource.uri, 200));
            if let Some(name) = &resource.name {
                line.push_str(&format!(" ({})", truncate_chars(name, 100)));
            }
            if let Some(description) = &resource.description {
                line.push_str(&format!(": {}", truncate_chars(description, 160)));
            }
            lines.push(line);
        }
        if resources.len() > RESOURCE_PREVIEW_RESOURCES {
            lines.push(format!(
                "... and {} more resources",
                resources.len() - RESOURCE_PREVIEW_RESOURCES
            ));
        }
    }
    truncate_chars(&lines.join("\n"), RESOURCE_PREVIEW_CHARS)
}

pub(super) async fn connect_client(
    name: &str,
    config: &McpServerConfig,
    oauth_store: Option<Arc<dyn OAuthTokenStore>>,
) -> Result<McpClient, LoomError> {
    if let Some(url) = config
        .url
        .as_deref()
        .map(str::trim)
        .filter(|url| !url.is_empty())
    {
        let mut http = HttpConfig::new(url);
        for (key, value) in &config.headers {
            http = http.with_header(key, value);
        }
        if let Some(ms) = config.request_timeout_ms {
            http = http.with_request_timeout(Duration::from_millis(ms));
        }
        if let Some(store) = oauth_store {
            http = http.with_oauth(store, name);
        }
        McpClient::connect_http(http).await
    } else if let Some(command) = config
        .command
        .as_deref()
        .map(str::trim)
        .filter(|command| !command.is_empty())
    {
        let mut stdio = StdioConfig::new(command, config.args.clone());
        if let Some(cwd) = &config.cwd {
            stdio = stdio.with_cwd(cwd);
        }
        if !config.env_allowlist.is_empty() {
            stdio = stdio.with_env_allowlist(config.env_allowlist.clone());
        }
        if let Some(ms) = config.request_timeout_ms {
            stdio = stdio.with_request_timeout(Duration::from_millis(ms));
        }
        for (key, value) in &config.env {
            stdio = stdio.env(key, value);
        }
        McpClient::connect_stdio(stdio).await
    } else {
        Err(config_error(format!(
            "MCP server `{name}` has neither `command` nor `url`"
        )))
    }
}

/// Raw server discovery output cached so wrapper-only config changes
/// (`trust_annotations`, `tool_filter`) can re-wrap without reconnecting.
#[derive(Clone)]
pub(super) struct RawDiscovered {
    pub(super) tools: Vec<McpTool>,
    pub(super) resources: Option<Vec<McpResource>>,
}

/// Tools, resource tool, and group discovered from one connected server.
pub(super) struct DiscoveredServer {
    pub(super) tools: Vec<Arc<dyn Tool>>,
    pub(super) tool_count: usize,
    pub(super) resource_count: usize,
    pub(super) group: ToolGroup,
}

pub(super) struct ServerSetup {
    pub(super) client: Arc<McpClient>,
    pub(super) raw: RawDiscovered,
    pub(super) discovered: DiscoveredServer,
}

/// Fetch raw `tools/list` and optional `resources/list` from an initialized
/// client.
pub(super) async fn discover_raw(client: &Arc<McpClient>) -> Result<RawDiscovered, LoomError> {
    let tools = client.list_tools().await?;
    // A server without resource support rejects `resources/list`; that is not a
    // connection failure and simply omits the resource tool.
    let resources = client.list_resources().await.ok();
    Ok(RawDiscovered { tools, resources })
}

/// Apply `wrapper` (`tool_filter` and `trust_annotations`) to cached raw
/// discovery output and build exposed tool wrappers plus the deferred group.
pub(super) fn build_discovered(
    name: &str,
    client: &Arc<McpClient>,
    raw: &RawDiscovered,
    wrapper: &WrapperConfig,
    active_generation: Arc<AtomicU64>,
) -> DiscoveredServer {
    let bound_generation = active_generation.load(Ordering::Acquire);
    let filtered = filter_tools(raw.tools.clone(), wrapper.tool_filter.as_ref());
    let tool_count = filtered.len();
    // All tools whose sanitized names collide receive the hash suffix, so the
    // plain name does not depend on discovery order.
    let plain_names: Vec<String> = filtered
        .iter()
        .map(|tool| create_mcp_tool_name(name, &tool.name, |_| false))
        .collect();
    let mut taken: HashSet<String> = HashSet::new();
    let mut tools: Vec<Arc<dyn Tool>> = Vec::with_capacity(filtered.len() + 1);
    let mut member_names: Vec<String> = Vec::with_capacity(filtered.len() + 1);
    for (index, tool) in filtered.into_iter().enumerate() {
        let plain = &plain_names[index];
        let duplicated = plain_names
            .iter()
            .filter(|candidate| *candidate == plain)
            .count()
            > 1;
        let exposed = create_mcp_tool_name(name, &tool.name, |candidate| {
            taken.contains(candidate) || (duplicated && candidate == *plain)
        });
        taken.insert(exposed.clone());
        member_names.push(exposed.clone());
        tools.push(Arc::new(
            McpToolAdapter::new(client.clone(), tool)
                .with_server_name(name)
                .with_exposed_name(exposed)
                .with_trust_annotations(wrapper.trust_annotations)
                .with_generation(bound_generation, Arc::clone(&active_generation)),
        ) as Arc<dyn Tool>);
    }
    let resource_count = raw.resources.as_ref().map_or(0, Vec::len);
    let allow_read_resource = wrapper
        .tool_filter
        .as_ref()
        .is_none_or(|filter| filter.allows("read_resource"));
    if allow_read_resource && let Some(resources) = &raw.resources {
        let description = resource_tool_description(name, resources);
        let exposed =
            create_mcp_tool_name(name, "read_resource", |candidate| taken.contains(candidate));
        taken.insert(exposed.clone());
        let tool: Arc<dyn Tool> = Arc::new(McpResourceTool {
            client: client.clone(),
            server_name: name.to_string(),
            name: exposed,
            description,
            catalog_generation: bound_generation,
            active_generation: Arc::clone(&active_generation),
        });
        member_names.push(tool.name().to_string());
        tools.push(tool);
    }
    let group = ToolGroup::new(
        format!("mcp:{name}"),
        format!("Tools and resources from MCP server {name}"),
        member_names,
        false,
    );
    DiscoveredServer {
        tools,
        tool_count,
        resource_count,
        group,
    }
}

async fn connect_server_inner(
    name: &str,
    config: &McpServerConfig,
    oauth_store: Option<Arc<dyn OAuthTokenStore>>,
    wrapper: &WrapperConfig,
    active_generation: Arc<AtomicU64>,
) -> Result<ServerSetup, LoomError> {
    let client = Arc::new(connect_client(name, config, oauth_store).await?);
    let raw = discover_raw(&client).await?;
    let discovered = build_discovered(name, &client, &raw, wrapper, active_generation);
    Ok(ServerSetup {
        client,
        raw,
        discovered,
    })
}

pub(super) async fn connect_server(
    name: &str,
    config: &McpServerConfig,
    timeout: Duration,
    oauth_store: Option<Arc<dyn OAuthTokenStore>>,
    wrapper: &WrapperConfig,
    active_generation: Arc<AtomicU64>,
) -> Result<ServerSetup, LoomError> {
    match tokio::time::timeout(
        timeout,
        connect_server_inner(name, config, oauth_store, wrapper, active_generation),
    )
    .await
    {
        Ok(result) => result,
        Err(_) => Err(LoomError::new(
            ErrorKind::Timeout,
            format!(
                "MCP server `{name}` connection timed out after {}ms",
                timeout.as_millis()
            ),
        )
        .with_phase(ErrorPhase::Transport)),
    }
}

pub(super) async fn guarded_connect(
    name: String,
    config: McpServerConfig,
    timeout: Duration,
    oauth_store: Option<Arc<dyn OAuthTokenStore>>,
    wrapper: WrapperConfig,
    active_generation: Arc<AtomicU64>,
) -> Result<ServerSetup, LoomError> {
    let guard = std::panic::AssertUnwindSafe(connect_server(
        &name,
        &config,
        timeout,
        oauth_store,
        &wrapper,
        active_generation,
    ));
    match guard.catch_unwind().await {
        Ok(result) => result,
        Err(_) => Err(LoomError::new(
            ErrorKind::Internal,
            format!("MCP server `{name}` connection panicked"),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resource_tool_description_is_order_independent() {
        let a = McpResource {
            uri: "file:///a.txt".to_string(),
            name: Some("alpha".to_string()),
            description: Some("first".to_string()),
            mime_type: None,
        };
        let b = McpResource {
            uri: "file:///b.txt".to_string(),
            name: Some("beta".to_string()),
            description: Some("second".to_string()),
            mime_type: None,
        };
        let desc_ab = resource_tool_description("demo", &[a.clone(), b.clone()]);
        let desc_ba = resource_tool_description("demo", &[b, a]);
        assert_eq!(desc_ab, desc_ba);
        let pos_a = desc_ab.find("file:///a.txt").expect("a present");
        let pos_b = desc_ab.find("file:///b.txt").expect("b present");
        assert!(pos_a < pos_b, "resources must be sorted by uri: {desc_ab}");
    }
}
