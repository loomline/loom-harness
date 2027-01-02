//! MCP client for loom-harness.
//!
//! Speaks MCP over stdio (newline-delimited JSON-RPC) and streamable HTTP,
//! including session ids, SSE responses, and OAuth bearer token lookup through
//! an app-owned [`OAuthTokenStore`] injected with [`HttpConfig::with_oauth`].
//! [`MemoryOAuthTokenStore`] and [`JsonFileOAuthTokenStore`] are reusable
//! stores for hosts and tests. [`McpToolAdapter`] wraps discovered MCP
//! tools as [`loom_core::Tool`] values running sequentially by default.
//! Resource discovery and reads (`list_resources`, `read_resource`) expose
//! MCP resources as [`McpResource`] entries and [`loom_core::ContentBlock`]
//! values, mapping text content to text blocks and base64 blobs to media.

pub mod client;
pub mod config;
pub mod env_ref;
pub mod http;
mod http_sse;
pub mod naming;
pub mod oauth_store;
pub mod stdio;
pub mod tool;
pub mod transport;
pub mod types;

pub use client::McpClient;
pub use config::{
    McpServerConfig, McpSettings, McpToolFilter, load_mcp_config, load_mcp_config_with_options,
    load_mcp_file, validate_project_override, validate_server_config, validate_server_names,
};
pub use env_ref::{ResolvedServerCredentials, resolve_env_refs, resolve_server_credentials};
pub use http::{
    HttpConfig, HttpTransport, OAuthConfig, OAuthToken, OAuthTokenStore, ReconnectConfig,
};
pub use naming::{
    MAX_TOOL_NAME_LENGTH, create_mcp_tool_name, mcp_namespace, sanitize_and_bound_tool_name,
    sanitize_tool_name,
};
pub use oauth_store::{JsonFileOAuthTokenStore, MemoryOAuthTokenStore};
pub use stdio::{
    DEFAULT_MAX_STDIO_LINE_BYTES, DEFAULT_NOTIFICATION_CHANNEL_CAPACITY, DEFAULT_STDERR_MAX_BYTES,
    DEFAULT_STDERR_MAX_LINES, StdioConfig, StdioTransport,
};
pub use tool::{McpToolAdapter, adapt_tools, filter_tools, select_tools};
pub use transport::{
    DEFAULT_REQUEST_TIMEOUT_MS, ProgressSink, ServerNotification, Transport, handle_server_request,
    is_server_request,
};
pub use types::{
    McpCallResult, McpResource, McpServerInfo, McpTool, McpToolAnnotations,
    parse_resource_read_result,
};
