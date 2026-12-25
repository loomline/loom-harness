//! Validated extension identifiers and explicit origin classification.
//!
//! Origins are represented structurally so hosts never rely on string-prefix
//! conventions to distinguish built-in, extension, package, or custom sources.

use std::fmt;
use std::str::FromStr;

use loom_core::{LoomError, ToolOrigin};
use serde::{Deserialize, Deserializer, Serialize};

/// Validated non-empty extension identifier.
///
/// Allowed characters are ASCII alphanumerics, `-`, `_`, and `.`. Leading or
/// trailing dots and consecutive dots (`..`) are rejected so identifiers are
/// safe in URI authorities and namespaced RPC method paths.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub struct ExtensionId(String);

impl ExtensionId {
    pub fn new(raw: impl Into<String>) -> Result<Self, LoomError> {
        let value = raw.into();
        validate_extension_id(&value)?;
        Ok(Self(value))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn into_inner(self) -> String {
        self.0
    }
}

impl AsRef<str> for ExtensionId {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl fmt::Display for ExtensionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for ExtensionId {
    type Err = LoomError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::new(s)
    }
}

impl<'de> Deserialize<'de> for ExtensionId {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        Self::new(raw).map_err(serde::de::Error::custom)
    }
}

/// Validates a non-empty extension identifier without allocating.
pub fn validate_extension_id(value: &str) -> Result<(), LoomError> {
    if value.is_empty() {
        return Err(LoomError::config("extension id must not be empty"));
    }
    if value.starts_with('.') || value.ends_with('.') || value.contains("..") {
        return Err(LoomError::config(format!(
            "invalid extension id `{value}`: must not start/end with `.` or contain `..`"
        )));
    }
    if !value
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err(LoomError::config(format!(
            "invalid extension id `{value}`: allowed characters are ASCII letters, digits, `-`, `_`, and `.`"
        )));
    }
    Ok(())
}

/// Explicit source classification for a loaded extension or contribution.
///
/// Project-scoped variants (`ProjectExtension`, `ProjectPackage`,
/// `ProjectCustom`) allow hosts and preloaded/custom extension sources to
/// stamp workspace trust scope structurally so untrusted workspaces reject
/// project-originated contributions fail-closed.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", content = "id", rename_all = "snake_case")]
pub enum ExtensionOrigin {
    Builtin,
    Extension(String),
    ProjectExtension(String),
    Package(String),
    ProjectPackage(String),
    Custom(String),
    ProjectCustom(String),
}

impl ExtensionOrigin {
    pub fn builtin() -> Self {
        Self::Builtin
    }

    pub fn extension(id: impl Into<String>) -> Self {
        Self::Extension(id.into())
    }

    pub fn project_extension(id: impl Into<String>) -> Self {
        Self::ProjectExtension(id.into())
    }

    pub fn package(id: impl Into<String>) -> Self {
        Self::Package(id.into())
    }

    pub fn project_package(id: impl Into<String>) -> Self {
        Self::ProjectPackage(id.into())
    }

    pub fn custom(id: impl Into<String>) -> Self {
        Self::Custom(id.into())
    }

    pub fn project_custom(id: impl Into<String>) -> Self {
        Self::ProjectCustom(id.into())
    }

    /// Stamps this origin as project-scoped while preserving its kind and id.
    /// Built-in origins remain built-in.
    pub fn in_project_scope(self) -> Self {
        match self {
            Self::Builtin => Self::Builtin,
            Self::Extension(id) | Self::ProjectExtension(id) => Self::ProjectExtension(id),
            Self::Package(id) | Self::ProjectPackage(id) => Self::ProjectPackage(id),
            Self::Custom(id) | Self::ProjectCustom(id) => Self::ProjectCustom(id),
        }
    }

    pub fn is_builtin(&self) -> bool {
        matches!(self, Self::Builtin)
    }

    /// Returns `true` when this origin belongs to a project/workspace scope
    /// and therefore requires explicit project trust before contributing
    /// resources or running discovery hooks.
    pub fn is_project_scoped(&self) -> bool {
        matches!(
            self,
            Self::ProjectExtension(_) | Self::ProjectPackage(_) | Self::ProjectCustom(_)
        )
    }

    /// Returns `true` when this origin is project-scoped and the host has not
    /// trusted the active project workspace.
    pub fn is_untrusted_project(&self, project_trusted: bool) -> bool {
        self.is_project_scoped() && !project_trusted
    }

    pub fn id(&self) -> Option<&str> {
        match self {
            Self::Builtin => None,
            Self::Extension(id)
            | Self::ProjectExtension(id)
            | Self::Package(id)
            | Self::ProjectPackage(id)
            | Self::Custom(id)
            | Self::ProjectCustom(id) => Some(id.as_str()),
        }
    }

    /// Converts this extension origin into `loom_core::ToolOrigin`.
    pub fn to_tool_origin(&self) -> ToolOrigin {
        match self {
            Self::Builtin => ToolOrigin::Builtin,
            Self::Extension(id) | Self::ProjectExtension(id) => ToolOrigin::Extension(id.clone()),
            Self::Package(id) | Self::ProjectPackage(id) => ToolOrigin::Package(id.clone()),
            Self::Custom(id) | Self::ProjectCustom(id) => ToolOrigin::Custom(id.clone()),
        }
    }
}
