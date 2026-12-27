//! MCP server configuration, connection management, and `/mcp` commands.
//!
//! Coding-agent facade over `loom_runtime::mcp`: configuration loading and
//! connection management live in the runtime, while this module keeps the
//! coding-agent constructor signatures (workspace plus explicit user config
//! directory) and re-exports the public config/status types.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use loom_core::{LoomError, Tool, ToolGroup, ToolOrigin};
use loom_layout::WorkspaceLayout;
use loom_mcp::{McpClient, OAuthTokenStore};
use loom_runtime::McpConfig;
use loom_runtime::McpManager as RuntimeMcpManager;

pub use loom_mcp::load_mcp_file;
pub use loom_runtime::{
    FileOAuthTokenStore, MCP_CONNECT_TIMEOUT, McpCommandOutcome, McpServerConfig, McpServerState,
    McpServerStatus, McpSettings, add_user_server, format_statuses, remove_user_server,
    set_user_server_disabled, validate_server_config, validate_server_names,
};

fn workspace_layout(workspace: &Path) -> WorkspaceLayout {
    WorkspaceLayout::new(workspace, crate::config::DEFAULT_STATE_DIR_NAME)
}

/// User MCP config file under the host config directory.
pub fn user_mcp_config_path(user_config_dir: &Path) -> PathBuf {
    user_config_dir.join("mcp.json")
}

/// Project MCP config under the workspace declarative directory.
pub fn project_mcp_config_path(workspace: &Path) -> PathBuf {
    workspace_layout(workspace).project_dir().join("mcp.json")
}

/// Load effective MCP settings: the user file under `user_config_dir` always,
/// and the project file only when `trust_project` is true. Project entries
/// replace user entries with the same name.
pub fn load_mcp_config(
    workspace: &Path,
    user_config_dir: &Path,
    trust_project: bool,
) -> Result<McpSettings, LoomError> {
    let user_path = user_mcp_config_path(user_config_dir);
    let project_path = project_mcp_config_path(workspace);
    loom_mcp::load_mcp_config(Some(&user_path), Some(&project_path), trust_project)
}

/// Owns MCP settings and per-server connections for one coding session.
pub struct McpManager {
    inner: RuntimeMcpManager,
}

impl McpManager {
    pub fn new(
        workspace: impl Into<PathBuf>,
        user_config_dir: impl Into<PathBuf>,
        trust_project: bool,
    ) -> Result<Self, LoomError> {
        Self::new_with_timeout(
            workspace,
            user_config_dir,
            trust_project,
            MCP_CONNECT_TIMEOUT,
        )
    }

    pub fn new_with_timeout(
        workspace: impl Into<PathBuf>,
        user_config_dir: impl Into<PathBuf>,
        trust_project: bool,
        connect_timeout: Duration,
    ) -> Result<Self, LoomError> {
        Self::new_with_timeout_and_oauth(
            workspace,
            user_config_dir,
            trust_project,
            connect_timeout,
            None,
        )
    }

    pub fn new_with_oauth_store(
        workspace: impl Into<PathBuf>,
        user_config_dir: impl Into<PathBuf>,
        trust_project: bool,
        oauth_store: Option<Arc<dyn OAuthTokenStore>>,
    ) -> Result<Self, LoomError> {
        Self::new_with_timeout_and_oauth(
            workspace,
            user_config_dir,
            trust_project,
            MCP_CONNECT_TIMEOUT,
            oauth_store,
        )
    }

    fn new_with_timeout_and_oauth(
        workspace: impl Into<PathBuf>,
        user_config_dir: impl Into<PathBuf>,
        trust_project: bool,
        connect_timeout: Duration,
        oauth_store: Option<Arc<dyn OAuthTokenStore>>,
    ) -> Result<Self, LoomError> {
        let workspace = workspace.into();
        let user_config_dir = user_config_dir.into();
        let config = McpConfig::paths(
            Some(user_mcp_config_path(&user_config_dir)),
            Some(project_mcp_config_path(&workspace)),
            trust_project,
        );
        let oauth_store = oauth_store.or_else(|| {
            Some(
                Arc::new(FileOAuthTokenStore::for_config_dir(&user_config_dir))
                    as Arc<dyn OAuthTokenStore>,
            )
        });
        let inner = RuntimeMcpManager::new_with_options(
            config,
            loom_runtime::McpManagerOptions {
                connect_timeout: Some(connect_timeout),
                oauth_store,
                workspace_root: Some(workspace),
                api_key_store: Some(Arc::new(loom_providers::EnvApiKeyStore::new())),
                connect_policy: loom_runtime::McpConnectPolicy::Eager,
                ..loom_runtime::McpManagerOptions::default()
            },
        )?;
        Ok(Self { inner })
    }

    /// Update the user config directory and reload settings from disk.
    pub fn set_user_config_dir(&mut self, dir: PathBuf) -> Result<(), LoomError> {
        self.inner
            .set_user_config_path(Some(user_mcp_config_path(&dir)))
    }

    pub fn user_config_path(&self) -> PathBuf {
        self.inner
            .user_config_path()
            .expect("coding-agent MCP manager always has a user config dir")
            .to_path_buf()
    }

    pub fn settings(&self) -> &McpSettings {
        self.inner.settings()
    }

    pub fn tools(&self) -> &[Arc<dyn Tool>] {
        self.inner.tools()
    }

    pub fn tools_with_origins(&self) -> Vec<(Arc<dyn Tool>, ToolOrigin)> {
        self.inner.tools_with_origins()
    }

    pub fn groups(&self) -> &[ToolGroup] {
        self.inner.groups()
    }

    pub fn client(&self, server: &str) -> Option<Arc<McpClient>> {
        self.inner.client(server)
    }

    pub fn statuses(&self) -> Vec<McpServerStatus> {
        self.inner.statuses()
    }

    pub fn status_text(&self) -> String {
        self.inner.status_text()
    }

    pub fn start_background(&mut self) {
        self.inner.start_background();
    }

    pub async fn ensure_ready(&mut self) -> bool {
        self.inner.ensure_ready().await
    }

    pub fn reload(&mut self) -> Result<(), LoomError> {
        self.inner.reload()
    }

    /// Handle `/mcp [list|add|remove|disable|enable|reload]`.
    pub async fn handle_command(&mut self, arg: &str) -> Result<McpCommandOutcome, LoomError> {
        self.inner.handle_command(arg).await
    }
}
