//! Structured, deterministic diagnostics emitted during resource discovery,
//! merging, filtering, and prompt metadata rendering.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::filter::ResourceKind;
use crate::model::SkillOrigin;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResourceDiagnosticSeverity {
    Error,
    Warning,
    Info,
}

impl ResourceDiagnosticSeverity {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Warning => "warning",
            Self::Info => "info",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResourceDiagnosticCode {
    Collision,
    ParseError,
    MissingSkillFile,
    MetadataTruncated,
    UntrustedSkipped,
    NoEntryPoint,
    BodyTooLarge,
    Other,
}

impl ResourceDiagnosticCode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Collision => "collision",
            Self::ParseError => "parse_error",
            Self::MissingSkillFile => "missing_skill_file",
            Self::MetadataTruncated => "metadata_truncated",
            Self::UntrustedSkipped => "untrusted_skipped",
            Self::NoEntryPoint => "no_entry_point",
            Self::BodyTooLarge => "body_too_large",
            Self::Other => "other",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceDiagnostic {
    pub code: ResourceDiagnosticCode,
    pub severity: ResourceDiagnosticSeverity,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<ResourceKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub path: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replaced_path: Option<PathBuf>,
    pub message: String,
}

impl ResourceDiagnostic {
    pub fn collision(
        kind: ResourceKind,
        name: impl Into<String>,
        winner_path: impl Into<PathBuf>,
        replaced_path: impl Into<PathBuf>,
    ) -> Self {
        let name = name.into();
        let path = winner_path.into();
        let replaced = replaced_path.into();
        let message = format!(
            "{kind} `{name}` at {} overrides {}",
            path.display(),
            replaced.display()
        );
        Self {
            code: ResourceDiagnosticCode::Collision,
            severity: ResourceDiagnosticSeverity::Warning,
            kind: Some(kind),
            name: Some(name),
            path,
            replaced_path: Some(replaced),
            message,
        }
    }

    pub fn parse_error(
        kind: ResourceKind,
        name: Option<String>,
        path: impl Into<PathBuf>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            code: ResourceDiagnosticCode::ParseError,
            severity: ResourceDiagnosticSeverity::Error,
            kind: Some(kind),
            name,
            path: path.into(),
            replaced_path: None,
            message: message.into(),
        }
    }

    pub fn error(
        kind: Option<ResourceKind>,
        name: Option<String>,
        path: impl Into<PathBuf>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            code: ResourceDiagnosticCode::Other,
            severity: ResourceDiagnosticSeverity::Error,
            kind,
            name,
            path: path.into(),
            replaced_path: None,
            message: message.into(),
        }
    }

    pub fn missing_skill_file(path: impl Into<PathBuf>, message: impl Into<String>) -> Self {
        Self {
            code: ResourceDiagnosticCode::MissingSkillFile,
            severity: ResourceDiagnosticSeverity::Warning,
            kind: Some(ResourceKind::Skill),
            name: None,
            path: path.into(),
            replaced_path: None,
            message: message.into(),
        }
    }

    pub fn metadata_truncated(omitted_count: usize, max_bytes: usize) -> Self {
        Self::metadata_budget_exceeded(0, omitted_count, max_bytes)
    }

    pub fn metadata_budget_exceeded(
        degraded_count: usize,
        omitted_count: usize,
        max_bytes: usize,
    ) -> Self {
        let message = match (degraded_count, omitted_count) {
            (0, omitted) => format!(
                "{omitted} skill metadata entr{} omitted to fit {max_bytes}-byte budget; invoke via /skill:<name>",
                if omitted == 1 { "y" } else { "ies" }
            ),
            (degraded, 0) => format!(
                "{degraded} skill metadata entr{} degraded to name-only to fit {max_bytes}-byte budget; invoke via /skill:<name>",
                if degraded == 1 { "y" } else { "ies" }
            ),
            (degraded, omitted) => format!(
                "{degraded} skill metadata entr{} degraded to name-only and {omitted} omitted to fit {max_bytes}-byte budget; invoke via /skill:<name>",
                if degraded == 1 { "y" } else { "ies" }
            ),
        };
        Self {
            code: ResourceDiagnosticCode::MetadataTruncated,
            severity: ResourceDiagnosticSeverity::Warning,
            kind: Some(ResourceKind::Skill),
            name: None,
            path: PathBuf::from("<skills-metadata>"),
            replaced_path: None,
            message,
        }
    }

    pub fn untrusted_skipped(path: impl AsRef<Path>, message: impl Into<String>) -> Self {
        Self {
            code: ResourceDiagnosticCode::UntrustedSkipped,
            severity: ResourceDiagnosticSeverity::Info,
            kind: Some(ResourceKind::Skill),
            name: None,
            path: path.as_ref().to_path_buf(),
            replaced_path: None,
            message: message.into(),
        }
    }

    pub fn skill_collision(
        name: impl Into<String>,
        winner: &SkillOrigin,
        loser: &SkillOrigin,
    ) -> Self {
        let name = name.into();
        let winner_path = winner.diagnostic_path();
        let loser_path = loser.diagnostic_path();
        let winner_label = format_origin_label(winner, &winner_path);
        let loser_label = format_origin_label(loser, &loser_path);
        let message = format!("skill `{name}` at {winner_label} overrides {loser_label}");
        Self {
            code: ResourceDiagnosticCode::Collision,
            severity: ResourceDiagnosticSeverity::Warning,
            kind: Some(ResourceKind::Skill),
            name: Some(name),
            path: winner_path,
            replaced_path: Some(loser_path),
            message,
        }
    }

    pub fn no_entry_point(name: impl Into<String>, path: impl Into<PathBuf>) -> Self {
        let name = name.into();
        let message = format!(
            "skill `{name}` disables both model invocation and slash command invocation; it has no active entry point"
        );
        Self {
            code: ResourceDiagnosticCode::NoEntryPoint,
            severity: ResourceDiagnosticSeverity::Warning,
            kind: Some(ResourceKind::Skill),
            name: Some(name),
            path: path.into(),
            replaced_path: None,
            message,
        }
    }

    pub fn body_too_large(
        name: impl Into<String>,
        path: impl Into<PathBuf>,
        body_bytes: usize,
        body_lines: usize,
    ) -> Self {
        let name = name.into();
        let message = format!(
            "skill `{name}` body is large ({body_bytes} bytes, {body_lines} lines); consider keeping skill bodies concise or splitting references"
        );
        Self {
            code: ResourceDiagnosticCode::BodyTooLarge,
            severity: ResourceDiagnosticSeverity::Warning,
            kind: Some(ResourceKind::Skill),
            name: Some(name),
            path: path.into(),
            replaced_path: None,
            message,
        }
    }
}

fn format_origin_label(origin: &SkillOrigin, path: &Path) -> String {
    match &origin.provider_id {
        Some(provider) => format!("{} (provider: {provider})", path.display()),
        None => path.display().to_string(),
    }
}

fn kind_sort_key(kind: Option<ResourceKind>) -> u8 {
    match kind {
        None => 0,
        Some(ResourceKind::Skill) => 1,
        Some(ResourceKind::Prompt) => 2,
        Some(ResourceKind::Theme) => 3,
        Some(ResourceKind::Custom) => 4,
    }
}

/// Sort diagnostics deterministically so reload equality checks stay stable.
pub fn sort_diagnostics(diagnostics: &mut [ResourceDiagnostic]) {
    diagnostics.sort_by(|left, right| {
        (
            left.severity,
            left.code,
            kind_sort_key(left.kind),
            left.name.as_deref(),
            left.path.as_os_str(),
            left.replaced_path.as_deref().map(Path::as_os_str),
            left.message.as_str(),
        )
            .cmp(&(
                right.severity,
                right.code,
                kind_sort_key(right.kind),
                right.name.as_deref(),
                right.path.as_os_str(),
                right.replaced_path.as_deref().map(Path::as_os_str),
                right.message.as_str(),
            ))
    });
}
