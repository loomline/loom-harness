//! Generic MCP server configuration, connection management, and `/mcp`
//! commands.
//!
//! User servers live in `<config_dir>/mcp.json` when the host supplied a
//! config directory, and project servers in `<state_dir>/mcp.json` under the
//! explicit [`loom_layout::WorkspaceLayout`] only when `project_trusted` is
//! true. Project entries replace user entries with the same name. The
//! effective `disabled` flag skips connecting that server. Tools are exposed as
//! `mcp__<server>__<tool>` so servers with identical tool names never collide;
//! the one exception is the synthetic resource tool
//! `mcp__<server>__read_resource`, which shares a namespace with a remote tool
//! of the same name on the same server.
//!
//! Connected servers that surface transports with a notification stream (stdio)
//! are watched for `notifications/tools/list_changed` and
//! `notifications/resources/list_changed`; the manager refreshes their tools
//! and resources in the background and integrates the result on the next
//! [`McpManager::ensure_ready`] call.

mod commands;
mod config;
mod connect;
mod manager;

use std::path::Path;

pub use config::{
    FileOAuthTokenStore, McpServerConfig, McpSettings, add_user_server, load_mcp_config,
    load_mcp_file, project_mcp_config_path, remove_user_server, set_user_server_disabled,
    user_mcp_config_path, validate_server_config, validate_server_names,
};
pub use manager::{MCP_CONNECT_TIMEOUT, McpManager};

/// Connection state for one configured server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpServerState {
    Pending,
    Connected { tools: usize, resources: usize },
    Failed { error: String },
}

/// Status row rendered by `/mcp`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpServerStatus {
    pub name: String,
    pub disabled: bool,
    pub state: McpServerState,
    /// Last refresh/reconnect error observed after the server connected; the
    /// previous tools stay in service while this is recorded.
    pub last_error: Option<String>,
}

/// Outcome of one `/mcp` command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpCommandOutcome {
    pub output: String,
    /// True when the session's tool list/groups should be rebuilt.
    pub changed: bool,
}

/// Render status rows; shared with the `/mcp` handler.
pub fn format_statuses(statuses: &[McpServerStatus], config_path: &Path) -> String {
    if statuses.is_empty() {
        return format!(
            "no MCP servers configured; add servers under `mcpServers` in {}",
            config_path.display()
        );
    }
    statuses
        .iter()
        .map(|status| {
            if status.disabled {
                return format!("{}: disabled", status.name);
            }
            match &status.state {
                McpServerState::Pending => format!("{}: connecting", status.name),
                McpServerState::Connected { tools, resources } => {
                    let base = format!(
                        "{}: connected (tools: {tools}, resources: {resources})",
                        status.name
                    );
                    match &status.last_error {
                        Some(error) => format!("{base} (last error: {error})"),
                        None => base,
                    }
                }
                McpServerState::Failed { error } => format!("{}: failed: {error}", status.name),
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub(crate) fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max_chars).collect();
    out.push_str("...");
    out
}
