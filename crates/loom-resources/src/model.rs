//! Strongly-typed skill data model, origin tracking, integrity metadata,
//! and lazy body source abstractions.

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use loom_core::{ErrorKind, LoomError};
use serde::{Deserialize, Serialize};

use crate::builder::compute_frontmatter_digest;
use crate::filter::ResourceScope;
use crate::frontmatter::parse_markdown;

pub(crate) const SKILL_PATH_GUIDANCE: &str = "Resolve relative paths in a skill against that skill's directory (the parent of SKILL.md); use absolute paths in tool calls.";

/// Coarse resource origin shared by prompt templates, themes, and legacy
/// callers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResourceSource {
    User,
    Project,
    Extension,
}

/// Fine-grained origin scope for skills, preserving package and builtin
/// identity for scoped filters, layered precedence, and diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkillOriginScope {
    Builtin,
    User,
    Project,
    UserPackage,
    ProjectPackage,
    Extension,
    Custom,
}

impl SkillOriginScope {
    /// Coarse [`ResourceSource`] corresponding to this scope.
    pub fn resource_source(self) -> ResourceSource {
        match self {
            Self::User | Self::UserPackage => ResourceSource::User,
            Self::Project | Self::ProjectPackage => ResourceSource::Project,
            Self::Builtin | Self::Extension | Self::Custom => ResourceSource::Extension,
        }
    }

    /// Filter scope used by [`crate::ResourceFilterSet`] when matching rules
    /// such as `-package:*` and `-bundled:*`.
    pub fn filter_scope(self) -> ResourceScope {
        match self {
            Self::Builtin => ResourceScope::Bundled,
            Self::User => ResourceScope::User,
            Self::Project => ResourceScope::Project,
            Self::UserPackage | Self::ProjectPackage => ResourceScope::Package,
            Self::Extension | Self::Custom => ResourceScope::Extension,
        }
    }

    /// Layered precedence tier (low to high):
    /// `Builtin < User < UserPackage < Project < ProjectPackage < Extension < Custom`.
    pub fn precedence_tier(self) -> u8 {
        match self {
            Self::Builtin => 1,
            Self::User => 2,
            Self::UserPackage => 3,
            Self::Project => 4,
            Self::ProjectPackage => 5,
            Self::Extension => 6,
            Self::Custom => 7,
        }
    }

    /// Map a coarse [`ResourceSource`] into its matching local scope.
    pub fn from_resource_source(source: ResourceSource) -> Self {
        match source {
            ResourceSource::User => Self::User,
            ResourceSource::Project => Self::Project,
            ResourceSource::Extension => Self::Extension,
        }
    }
}

/// Trust classification stamped by the host when discovering a skill.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkillTrust {
    Trusted,
    Untrusted,
}

/// Source location metadata used strictly for diagnostics and collision
/// reporting (never fabricated as a filesystem directory).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SkillSourceLocation {
    File(PathBuf),
    Inline { label: String },
    Provider { provider_id: String, key: String },
}

impl SkillSourceLocation {
    /// Diagnostic path representation for structured [`crate::ResourceDiagnostic`]
    /// entries.
    pub fn diagnostic_path(&self) -> PathBuf {
        match self {
            Self::File(path) => path.clone(),
            Self::Inline { label } => PathBuf::from(label),
            Self::Provider { provider_id, key } => PathBuf::from(format!("{provider_id}:{key}")),
        }
    }
}

/// Provenance stamped on every skill by its owning loader or host layer.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SkillOrigin {
    pub scope: SkillOriginScope,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_id: Option<String>,
    pub trust: SkillTrust,
    pub location: SkillSourceLocation,
}

impl SkillOrigin {
    /// Factory constructor for a filesystem-backed skill origin.
    pub fn file(scope: SkillOriginScope, path: impl Into<PathBuf>) -> Self {
        Self {
            scope,
            provider_id: None,
            trust: SkillTrust::Trusted,
            location: SkillSourceLocation::File(path.into()),
        }
    }

    /// Factory constructor for an inline (in-memory) skill origin.
    pub fn inline(scope: SkillOriginScope, label: impl Into<String>) -> Self {
        Self {
            scope,
            provider_id: None,
            trust: SkillTrust::Trusted,
            location: SkillSourceLocation::Inline {
                label: label.into(),
            },
        }
    }

    /// Factory constructor for a custom host provider skill origin.
    pub fn provider(
        scope: SkillOriginScope,
        provider_id: impl Into<String>,
        key: impl Into<String>,
    ) -> Self {
        let provider_id = provider_id.into();
        Self {
            scope,
            provider_id: Some(provider_id.clone()),
            trust: SkillTrust::Trusted,
            location: SkillSourceLocation::Provider {
                provider_id,
                key: key.into(),
            },
        }
    }

    pub fn with_provider_id(mut self, provider_id: impl Into<String>) -> Self {
        self.provider_id = Some(provider_id.into());
        self
    }

    pub fn with_trust(mut self, trust: SkillTrust) -> Self {
        self.trust = trust;
        self
    }

    pub fn resource_source(&self) -> ResourceSource {
        self.scope.resource_source()
    }

    pub fn filter_scope(&self) -> ResourceScope {
        self.scope.filter_scope()
    }

    pub fn diagnostic_path(&self) -> PathBuf {
        self.location.diagnostic_path()
    }
}

/// Optional per-file integrity hashes bound at discovery time (for example,
/// lockfile-verified packages).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileIntegrity {
    pub file_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bundle_files: Option<BTreeMap<String, String>>,
}

/// Strategy trait for secondary hosts that serve skill bodies from non-local
/// or custom stores.
#[async_trait]
pub trait SkillBodyProvider: Send + Sync {
    async fn read_body(&self) -> Result<String, LoomError>;
}

/// Backing body source for a [`Skill`]. Disk skills never retain their full
/// markdown body in memory during discovery.
#[derive(Clone)]
pub enum SkillBodySource {
    File {
        skill_md: PathBuf,
        bundle_root: Option<PathBuf>,
        frontmatter_digest: String,
        integrity: Option<FileIntegrity>,
    },
    Inline {
        body: String,
        virtual_resources: BTreeMap<String, String>,
    },
    Custom(Arc<dyn SkillBodyProvider>),
}

impl fmt::Debug for SkillBodySource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::File {
                skill_md,
                bundle_root,
                frontmatter_digest,
                integrity,
            } => f
                .debug_struct("File")
                .field("skill_md", skill_md)
                .field("bundle_root", bundle_root)
                .field("frontmatter_digest", frontmatter_digest)
                .field("integrity", integrity)
                .finish(),
            Self::Inline {
                body,
                virtual_resources,
            } => f
                .debug_struct("Inline")
                .field("body", body)
                .field("virtual_resources", virtual_resources)
                .finish(),
            Self::Custom(_) => f.write_str("Custom(<SkillBodyProvider>)"),
        }
    }
}

impl PartialEq for SkillBodySource {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (
                Self::File {
                    skill_md: a_md,
                    bundle_root: a_root,
                    frontmatter_digest: a_digest,
                    integrity: a_int,
                },
                Self::File {
                    skill_md: b_md,
                    bundle_root: b_root,
                    frontmatter_digest: b_digest,
                    integrity: b_int,
                },
            ) => a_md == b_md && a_root == b_root && a_digest == b_digest && a_int == b_int,
            (
                Self::Inline {
                    body: a_body,
                    virtual_resources: a_res,
                },
                Self::Inline {
                    body: b_body,
                    virtual_resources: b_res,
                },
            ) => a_body == b_body && a_res == b_res,
            (Self::Custom(a), Self::Custom(b)) => Arc::ptr_eq(a, b),
            _ => false,
        }
    }
}

impl Eq for SkillBodySource {}

/// Unified skill contract shared across disk roots, packages, discovery hooks,
/// extension registrations, and custom secondary-host providers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skill {
    pub name: String,
    pub description: String,
    pub license: Option<String>,
    pub compatibility: Option<String>,
    pub metadata: BTreeMap<String, String>,
    /// Optional `allowed-tools` frontmatter parsed strictly as metadata;
    /// never grants permissions or widens tool authorization.
    pub allowed_tools: Option<Vec<String>>,
    /// Bounded unknown frontmatter fields preserved without interpretation.
    pub extra: BTreeMap<String, serde_json::Value>,
    pub disable_model_invocation: bool,
    pub disable_slash_command: bool,
    pub origin: SkillOrigin,
    pub body_source: SkillBodySource,
}

/// Alias matching the architecture specification terminology.
pub type SkillDefinition = Skill;

impl Skill {
    /// Ergonomic factory constructor for inline skills (tests, hosts, and
    /// programmatic registries).
    pub fn inline(
        name: impl Into<String>,
        description: impl Into<String>,
        body: impl Into<String>,
        origin: SkillOrigin,
    ) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            license: None,
            compatibility: None,
            metadata: BTreeMap::new(),
            allowed_tools: None,
            extra: BTreeMap::new(),
            disable_model_invocation: false,
            disable_slash_command: false,
            origin,
            body_source: SkillBodySource::Inline {
                body: body.into(),
                virtual_resources: BTreeMap::new(),
            },
        }
    }

    /// Coarse resource source derived from [`Self::origin`].
    pub fn source(&self) -> ResourceSource {
        self.origin.resource_source()
    }

    /// Filesystem path of the backing markdown file when present, or an empty
    /// path for inline/custom skills.
    pub fn path(&self) -> &Path {
        match &self.body_source {
            SkillBodySource::File { skill_md, .. } => skill_md.as_path(),
            SkillBodySource::Inline { .. } | SkillBodySource::Custom(_) => {
                match &self.origin.location {
                    SkillSourceLocation::File(path) => path.as_path(),
                    SkillSourceLocation::Inline { .. } | SkillSourceLocation::Provider { .. } => {
                        Path::new("")
                    }
                }
            }
        }
    }

    /// Diagnostic path used for structured error and collision reporting.
    pub fn diagnostic_path(&self) -> PathBuf {
        self.origin.diagnostic_path()
    }

    /// Real filesystem directory for directory-backed skills (`Some(bundle_root)`
    /// only for [`SkillBodySource::File`] with `bundle_root: Some(dir)`).
    /// Returns `None` for inline skills, custom providers, and bare `.md`
    /// package files where `bundle_root` is `None`.
    pub fn filesystem_directory(&self) -> Option<&Path> {
        match &self.body_source {
            SkillBodySource::File {
                bundle_root: Some(dir),
                ..
            } => Some(dir.as_path()),
            _ => None,
        }
    }

    /// Canonical SHA-256 hex digest over snapshot-visible metadata and
    /// invocation fields.
    pub fn frontmatter_digest(&self) -> String {
        match &self.body_source {
            SkillBodySource::File {
                frontmatter_digest, ..
            } => frontmatter_digest.clone(),
            _ => compute_frontmatter_digest(
                &self.name,
                &self.description,
                self.license.as_deref(),
                self.compatibility.as_deref(),
                &self.metadata,
                self.allowed_tools.as_deref(),
                &self.extra,
                self.disable_model_invocation,
                self.disable_slash_command,
            ),
        }
    }

    /// Read the skill's markdown body synchronously (re-reading from disk for
    /// [`SkillBodySource::File`] or cloning the inline body).
    pub fn read_body_sync(&self) -> Result<String, LoomError> {
        match &self.body_source {
            SkillBodySource::File { skill_md, .. } => {
                let raw = fs::read_to_string(skill_md).map_err(|err| {
                    LoomError::new(
                        ErrorKind::Internal,
                        format!(
                            "failed to read skill `{}` at {}: {err}",
                            self.name,
                            skill_md.display()
                        ),
                    )
                })?;
                let parsed = parse_markdown(&raw).map_err(|err| {
                    LoomError::new(
                        ErrorKind::Config,
                        format!(
                            "failed to parse skill `{}` at {}: {err}",
                            self.name,
                            skill_md.display()
                        ),
                    )
                })?;
                Ok(parsed.body)
            }
            SkillBodySource::Inline { body, .. } => Ok(body.clone()),
            SkillBodySource::Custom(_) => Err(LoomError::new(
                ErrorKind::InvalidRequest,
                format!(
                    "skill `{}` uses an async custom body provider; use read_body().await",
                    self.name
                ),
            )),
        }
    }

    /// Read the skill's markdown body asynchronously, supporting file, inline,
    /// and [`SkillBodySource::Custom`] providers.
    pub async fn read_body(&self) -> Result<String, LoomError> {
        match &self.body_source {
            SkillBodySource::Custom(provider) => provider.read_body().await,
            SkillBodySource::File { .. } | SkillBodySource::Inline { .. } => self.read_body_sync(),
        }
    }

    fn format_expanded(&self, body: &str, args: &str) -> String {
        let mut expanded = match self.filesystem_directory() {
            Some(dir) => format!(
                "Skill directory: {}\n{}\n\n{}",
                dir.display(),
                SKILL_PATH_GUIDANCE,
                body
            ),
            None => body.to_string(),
        };
        if !args.trim().is_empty() {
            expanded.push_str("\n\nArguments:\n");
            expanded.push_str(args);
        }
        expanded
    }

    /// Expand this skill synchronously, propagating body read errors.
    pub fn try_expand(&self, args: &str) -> Result<String, LoomError> {
        let body = self.read_body_sync()?;
        Ok(self.format_expanded(&body, args))
    }

    /// Expand this skill asynchronously, supporting custom body providers and
    /// propagating read errors.
    pub async fn expand_async(&self, args: &str) -> Result<String, LoomError> {
        let body = self.read_body().await?;
        Ok(self.format_expanded(&body, args))
    }

    /// Expand this skill for model or user invocation, including its canonical
    /// directory and path-resolution guidance (only for directory-backed
    /// skills) plus optional verbatim arguments.
    pub fn expand(&self, args: &str) -> String {
        self.try_expand(args)
            .unwrap_or_else(|err| format!("[failed to read skill `{}`: {err}]", self.name))
    }
}
