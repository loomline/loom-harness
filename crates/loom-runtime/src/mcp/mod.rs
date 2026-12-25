//! Host-parameterized MCP server configuration, connection management, and
//! `/mcp` commands.
//!
//! Hosts supply explicit user/project config file paths and a project trust
//! decision, or inject already-parsed [`McpSettings`]; the runtime never
//! derives config paths from a workspace layout. When project config is
//! supplied with `project_trusted`, project entries replace user entries with
//! the same name. The effective `disabled` flag skips connecting that server.
//! Tools are exposed as `mcp__<server>__<tool>` so servers with identical tool
//! names never collide; the one exception is the synthetic resource tool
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
mod diff;
mod expose;
#[cfg(feature = "extensions")]
pub(crate) mod extensions;
mod lazy;
mod listener;
mod manager;

use std::path::Path;

pub use config::{
    FileOAuthTokenStore, McpConfig, McpServerConfig, McpSettings, add_user_server, load_mcp_config,
    load_mcp_config_with_options, load_mcp_file, remove_user_server, set_user_server_disabled,
    validate_server_config, validate_server_names,
};
pub use lazy::McpLazyLoader;
pub use loom_mcp::{
    McpToolFilter, ResolvedServerCredentials, resolve_env_refs, resolve_server_credentials,
};
pub use manager::{
    DEFAULT_MCP_RECONNECT_BACKOFF, MAX_MCP_RECONNECT_ATTEMPTS, MCP_CONNECT_TIMEOUT, McpManager,
    McpManagerOptions,
};

/// Description advertised by hosts that expose the built-in `/mcp` command.
pub const MCP_COMMAND_DESCRIPTION: &str =
    "Inspect and manage MCP servers: list, connect, add, remove, disable, enable, reload";

/// Policy controlling when configured MCP servers connect.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum McpConnectPolicy {
    /// Servers stay `Idle` until requested by `tool_search`, an explicit
    /// active group / restored activation, or `/mcp connect`. Normal turns
    /// never block on unrequested servers.
    #[default]
    OnDemand,
    /// Servers start connecting in the background at session creation; turns
    /// harvest already-completed results without blocking.
    Background,
    /// Turns wait for configured servers to finish connecting before the
    /// model call (legacy blocking behavior).
    Eager,
}

/// Connection state for one configured server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpServerState {
    Idle,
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
    format_statuses_with_hint(statuses, Some(config_path))
}

pub(crate) fn format_statuses_with_hint(
    statuses: &[McpServerStatus],
    config_path: Option<&Path>,
) -> String {
    if statuses.is_empty() {
        return match config_path {
            Some(path) => format!(
                "no MCP servers configured; add servers under `mcpServers` in {}",
                path.display()
            ),
            None => {
                "no MCP servers configured; add servers under `mcpServers` in the host MCP config"
                    .to_string()
            }
        };
    }
    statuses
        .iter()
        .map(|status| {
            if status.disabled {
                return format!("{}: disabled", status.name);
            }
            match &status.state {
                McpServerState::Idle => format!("{}: idle (on-demand)", status.name),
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
