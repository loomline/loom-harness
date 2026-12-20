//! Explicit session paths supplied by the host.
//!
//! The runtime derives project state paths only from the workspace root and
//! the host-chosen `state_dir_name`, and user paths only from an optional
//! `config_dir`. It never reads environment variables or home directories, so
//! a secondary host decides where its config and state live.

use std::path::{Path, PathBuf};

use loom_layout::WorkspaceLayout;

/// Host-supplied path roots for one session workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionPaths {
    pub workspace: PathBuf,
    /// Optional user config/resource root. `None` disables all user-scope
    /// paths instead of guessing a home directory.
    pub config_dir: Option<PathBuf>,
    /// Project state directory name under the workspace root (chosen by the
    /// host; the runtime has no default).
    pub state_dir_name: String,
}

impl SessionPaths {
    pub fn new(workspace: impl Into<PathBuf>, state_dir_name: impl Into<String>) -> Self {
        Self {
            workspace: workspace.into(),
            config_dir: None,
            state_dir_name: state_dir_name.into(),
        }
    }

    pub fn with_config_dir(mut self, config_dir: impl Into<PathBuf>) -> Self {
        self.config_dir = Some(config_dir.into());
        self
    }

    pub fn workspace(&self) -> &Path {
        &self.workspace
    }

    pub fn config_dir(&self) -> Option<&Path> {
        self.config_dir.as_deref()
    }

    /// Pure path layout carrying the same workspace, state directory name,
    /// and optional config directory.
    pub fn layout(&self) -> WorkspaceLayout {
        let layout = WorkspaceLayout::new(&self.workspace, &self.state_dir_name);
        match &self.config_dir {
            Some(dir) => layout.with_config_dir(dir),
            None => layout,
        }
    }

    /// Project state directory (`<workspace>/<state_dir_name>`).
    pub fn state_dir(&self) -> PathBuf {
        self.layout().state_dir()
    }

    /// Directory under the project state directory for a host-defined subpath
    /// such as a session store root.
    pub fn sessions_dir(&self, subdir: &str) -> PathBuf {
        self.state_dir().join(subdir)
    }

    /// Project-level config file path (`<state_dir>/config.toml`).
    pub fn project_config_path(&self) -> PathBuf {
        self.state_dir().join("config.toml")
    }

    /// User-level config file path when a config directory was supplied.
    pub fn user_config_path(&self) -> Option<PathBuf> {
        self.config_dir.as_ref().map(|dir| dir.join("config.toml"))
    }

    /// Resolve a user-scope path when a config directory was supplied.
    pub fn user_path(&self, relative: &str) -> Option<PathBuf> {
        self.config_dir.as_ref().map(|dir| dir.join(relative))
    }
}
