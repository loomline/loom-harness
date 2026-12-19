//! MCP server connection and tool/resource discovery.

use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::FutureExt;
use loom_core::error::{ErrorKind, ErrorPhase};
use loom_core::{
    ExecutionMode, LoomError, Tool, ToolAnnotations, ToolContext, ToolGroup, ToolResult,
    parse_tool_args,
};
use loom_mcp::{
    HttpConfig, McpClient, McpResource, McpToolAdapter, OAuthTokenStore, StdioConfig,
    create_mcp_tool_name,
};
use serde::Deserialize;
use serde_json::{Value, json};

use super::config::{FileOAuthTokenStore, McpServerConfig, config_error};
use super::truncate_chars;

const RESOURCE_PREVIEW_RESOURCES: usize = 20;
const RESOURCE_PREVIEW_CHARS: usize = 4000;

#[derive(Deserialize)]
struct ReadResourceArgs {
    uri: String,
}

struct McpResourceTool {
    client: Arc<McpClient>,
    name: String,
    description: String,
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

    async fn execute(&self, args: Value, _ctx: ToolContext) -> ToolResult {
        let args: ReadResourceArgs = match parse_tool_args(args) {
            Ok(args) => args,
            Err(error) => return error,
        };
        match self.client.read_resource(&args.uri).await {
            Ok(content) => ToolResult {
                content,
                is_error: false,
                error: None,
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
        lines.push("Available resources:".to_string());
        for resource in resources.iter().take(RESOURCE_PREVIEW_RESOURCES) {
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
    config_dir: &Path,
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
        let store: Arc<dyn OAuthTokenStore> = oauth_store
            .unwrap_or_else(|| Arc::new(FileOAuthTokenStore::for_config_dir(config_dir)));
        http = http.with_oauth(store, name);
        McpClient::connect_http(http).await
    } else if let Some(command) = config
        .command
        .as_deref()
        .map(str::trim)
        .filter(|command| !command.is_empty())
    {
        let mut stdio = StdioConfig::new(command, config.args.clone());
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

/// Tools, resource tool, and group discovered from one connected server.
pub(super) struct DiscoveredServer {
    pub(super) tools: Vec<Arc<dyn Tool>>,
    pub(super) tool_count: usize,
    pub(super) resource_count: usize,
    pub(super) group: ToolGroup,
}

pub(super) struct ServerSetup {
    pub(super) client: Arc<McpClient>,
    pub(super) discovered: DiscoveredServer,
}

/// List tools and resources over an already-initialized client and build the
/// exposed tool wrappers plus the deferred tool group.
pub(super) async fn discover_server(
    name: &str,
    client: &Arc<McpClient>,
) -> Result<DiscoveredServer, LoomError> {
    let discovered = client.list_tools().await?;
    let tool_count = discovered.len();
    // All tools whose sanitized names collide receive the hash suffix, so the
    // plain name does not depend on discovery order.
    let plain_names: Vec<String> = discovered
        .iter()
        .map(|tool| create_mcp_tool_name(name, &tool.name, |_| false))
        .collect();
    let mut taken: HashSet<String> = HashSet::new();
    let mut tools: Vec<Arc<dyn Tool>> = Vec::with_capacity(discovered.len() + 1);
    let mut member_names: Vec<String> = Vec::with_capacity(discovered.len() + 1);
    for (index, tool) in discovered.into_iter().enumerate() {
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
        tools.push(
            Arc::new(McpToolAdapter::new(client.clone(), tool).with_exposed_name(exposed))
                as Arc<dyn Tool>,
        );
    }
    // A server without resource support rejects `resources/list`; that is not a
    // connection failure and simply omits the resource tool.
    let (resource_count, resource_tool) = match client.list_resources().await {
        Ok(resources) => {
            let count = resources.len();
            let description = resource_tool_description(name, &resources);
            let exposed =
                create_mcp_tool_name(name, "read_resource", |candidate| taken.contains(candidate));
            taken.insert(exposed.clone());
            let tool: Arc<dyn Tool> = Arc::new(McpResourceTool {
                client: client.clone(),
                name: exposed,
                description,
            });
            (count, Some(tool))
        }
        Err(_) => (0, None),
    };
    if let Some(tool) = resource_tool {
        member_names.push(tool.name().to_string());
        tools.push(tool);
    }
    let group = ToolGroup::new(
        format!("mcp:{name}"),
        format!("Tools and resources from MCP server {name}"),
        member_names,
        false,
    );
    Ok(DiscoveredServer {
        tools,
        tool_count,
        resource_count,
        group,
    })
}

async fn connect_server_inner(
    name: &str,
    config: &McpServerConfig,
    config_dir: &Path,
    oauth_store: Option<Arc<dyn OAuthTokenStore>>,
) -> Result<ServerSetup, LoomError> {
    let client = Arc::new(connect_client(name, config, config_dir, oauth_store).await?);
    let discovered = discover_server(name, &client).await?;
    Ok(ServerSetup { client, discovered })
}

pub(super) async fn connect_server(
    name: &str,
    config: &McpServerConfig,
    config_dir: &Path,
    timeout: Duration,
    oauth_store: Option<Arc<dyn OAuthTokenStore>>,
) -> Result<ServerSetup, LoomError> {
    match tokio::time::timeout(
        timeout,
        connect_server_inner(name, config, config_dir, oauth_store),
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
    config_dir: std::path::PathBuf,
    timeout: Duration,
    oauth_store: Option<Arc<dyn OAuthTokenStore>>,
) -> Result<ServerSetup, LoomError> {
    let guard = std::panic::AssertUnwindSafe(connect_server(
        &name,
        &config,
        &config_dir,
        timeout,
        oauth_store,
    ));
    match guard.catch_unwind().await {
        Ok(result) => result,
        Err(_) => Err(LoomError::new(
            ErrorKind::Internal,
            format!("MCP server `{name}` connection panicked"),
        )),
    }
}
