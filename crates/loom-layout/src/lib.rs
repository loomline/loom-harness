//! Workspace path layout shared by harness capability crates.
//!
//! The layout is pure path data: it never touches the filesystem or
//! environment. Applications decide where the workspace root and optional user
//! config directory live, then pass a [`WorkspaceLayout`] to crates that need
//! project or user state paths.

use std::path::{Path, PathBuf};

/// Paths derived from a workspace root and optional user config directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceLayout {
    workspace_root: PathBuf,
    config_dir: Option<PathBuf>,
    state_dir_name: String,
}

impl WorkspaceLayout {
    /// Build a layout rooted at `workspace_root` with project state under the
    /// explicit `state_dir_name` directory and no user config directory.
    /// Applications choose the state directory name (for example `.loom`) and
    /// pass it here; this crate only resolves paths under it.
    pub fn new(workspace_root: impl Into<PathBuf>, state_dir_name: impl Into<String>) -> Self {
        Self {
            workspace_root: workspace_root.into(),
            config_dir: None,
            state_dir_name: state_dir_name.into(),
        }
    }

    /// Set the user config directory used for user-scope paths.
    pub fn with_config_dir(mut self, config_dir: impl Into<PathBuf>) -> Self {
        self.config_dir = Some(config_dir.into());
        self
    }

    /// Workspace root directory.
    pub fn workspace_root(&self) -> &Path {
        &self.workspace_root
    }

    /// Optional user config directory.
    pub fn config_dir(&self) -> Option<&Path> {
        self.config_dir.as_deref()
    }

    /// Project state directory name as configured by the application.
    pub fn state_dir_name(&self) -> &str {
        &self.state_dir_name
    }

    /// Project state directory (`<workspace_root>/<state_dir_name>`).
    pub fn state_dir(&self) -> PathBuf {
        self.workspace_root.join(&self.state_dir_name)
    }

    /// Project artifact blob directory.
    pub fn blobs_dir(&self) -> PathBuf {
        self.state_dir().join("blobs")
    }

    /// Project package directory.
    pub fn packages_dir(&self) -> PathBuf {
        self.state_dir().join("packages")
    }

    /// Project package lockfile.
    pub fn packages_lockfile(&self) -> PathBuf {
        self.state_dir().join("packages.lock")
    }

    /// Project extension directory.
    pub fn extensions_dir(&self) -> PathBuf {
        self.state_dir().join("extensions")
    }

    /// Project skill directory.
    pub fn skills_dir(&self) -> PathBuf {
        self.state_dir().join("skills")
    }

    /// Project prompt template directory.
    pub fn prompts_dir(&self) -> PathBuf {
        self.state_dir().join("prompts")
    }

    /// Project theme directory.
    pub fn themes_dir(&self) -> PathBuf {
        self.state_dir().join("themes")
    }

    /// User extension directory, if a config directory is configured.
    pub fn user_extensions_dir(&self) -> Option<PathBuf> {
        self.config_dir.as_ref().map(|dir| dir.join("extensions"))
    }

    /// User package directory, if a config directory is configured.
    pub fn user_packages_dir(&self) -> Option<PathBuf> {
        self.config_dir.as_ref().map(|dir| dir.join("packages"))
    }

    /// User package lockfile, if a config directory is configured.
    pub fn user_packages_lockfile(&self) -> Option<PathBuf> {
        self.config_dir
            .as_ref()
            .map(|dir| dir.join("packages.lock"))
    }

    /// User skill directory, if a config directory is configured.
    pub fn user_skills_dir(&self) -> Option<PathBuf> {
        self.config_dir.as_ref().map(|dir| dir.join("skills"))
    }

    /// User prompt template directory, if a config directory is configured.
    pub fn user_prompts_dir(&self) -> Option<PathBuf> {
        self.config_dir.as_ref().map(|dir| dir.join("prompts"))
    }

    /// User theme directory, if a config directory is configured.
    pub fn user_themes_dir(&self) -> Option<PathBuf> {
        self.config_dir.as_ref().map(|dir| dir.join("themes"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_layout_paths_use_state_dir_name() {
        let layout = WorkspaceLayout::new("/tmp/ws", ".loom");
        assert_eq!(layout.workspace_root(), Path::new("/tmp/ws"));
        assert_eq!(layout.config_dir(), None);
        assert_eq!(layout.state_dir_name(), ".loom");
        assert_eq!(layout.state_dir(), PathBuf::from("/tmp/ws/.loom"));
        assert_eq!(layout.blobs_dir(), PathBuf::from("/tmp/ws/.loom/blobs"));
        assert_eq!(
            layout.packages_dir(),
            PathBuf::from("/tmp/ws/.loom/packages")
        );
        assert_eq!(
            layout.packages_lockfile(),
            PathBuf::from("/tmp/ws/.loom/packages.lock")
        );
        assert_eq!(
            layout.extensions_dir(),
            PathBuf::from("/tmp/ws/.loom/extensions")
        );
        assert_eq!(layout.skills_dir(), PathBuf::from("/tmp/ws/.loom/skills"));
        assert_eq!(layout.prompts_dir(), PathBuf::from("/tmp/ws/.loom/prompts"));
        assert_eq!(layout.themes_dir(), PathBuf::from("/tmp/ws/.loom/themes"));
        assert_eq!(layout.user_extensions_dir(), None);
        assert_eq!(layout.user_packages_dir(), None);
        assert_eq!(layout.user_packages_lockfile(), None);
        assert_eq!(layout.user_skills_dir(), None);
        assert_eq!(layout.user_prompts_dir(), None);
        assert_eq!(layout.user_themes_dir(), None);
    }

    #[test]
    fn custom_state_dir_name_and_user_dirs() {
        let layout = WorkspaceLayout::new("/tmp/ws", ".agent-state").with_config_dir("/tmp/config");
        assert_eq!(layout.state_dir_name(), ".agent-state");
        assert_eq!(layout.state_dir(), PathBuf::from("/tmp/ws/.agent-state"));
        assert_eq!(
            layout.blobs_dir(),
            PathBuf::from("/tmp/ws/.agent-state/blobs")
        );
        assert_eq!(
            layout.packages_dir(),
            PathBuf::from("/tmp/ws/.agent-state/packages")
        );
        assert_eq!(
            layout.packages_lockfile(),
            PathBuf::from("/tmp/ws/.agent-state/packages.lock")
        );
        assert_eq!(
            layout.extensions_dir(),
            PathBuf::from("/tmp/ws/.agent-state/extensions")
        );
        assert_eq!(
            layout.skills_dir(),
            PathBuf::from("/tmp/ws/.agent-state/skills")
        );
        assert_eq!(
            layout.prompts_dir(),
            PathBuf::from("/tmp/ws/.agent-state/prompts")
        );
        assert_eq!(
            layout.themes_dir(),
            PathBuf::from("/tmp/ws/.agent-state/themes")
        );
        assert_eq!(layout.config_dir(), Some(Path::new("/tmp/config")));
        assert_eq!(
            layout.user_extensions_dir(),
            Some(PathBuf::from("/tmp/config/extensions"))
        );
        assert_eq!(
            layout.user_packages_dir(),
            Some(PathBuf::from("/tmp/config/packages"))
        );
        assert_eq!(
            layout.user_packages_lockfile(),
            Some(PathBuf::from("/tmp/config/packages.lock"))
        );
        assert_eq!(
            layout.user_skills_dir(),
            Some(PathBuf::from("/tmp/config/skills"))
        );
        assert_eq!(
            layout.user_prompts_dir(),
            Some(PathBuf::from("/tmp/config/prompts"))
        );
        assert_eq!(
            layout.user_themes_dir(),
            Some(PathBuf::from("/tmp/config/themes"))
        );
    }
}
