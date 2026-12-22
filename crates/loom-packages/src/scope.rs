//! Install scopes.

use serde::{Deserialize, Serialize};

/// Which configuration layer a package install belongs to.
///
/// The caller supplies the user and project roots; project-scope operations
/// additionally require `project_trusted` so untrusted workspaces cannot
/// install or remove extensions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PackageScope {
    User,
    Project,
}

impl PackageScope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Project => "project",
        }
    }
}
