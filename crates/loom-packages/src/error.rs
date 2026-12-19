//! Structured errors returned by package operations.

use std::path::Path;

use loom_core::{ErrorKind, LoomError};
use serde_json::json;
use thiserror::Error;

/// Convenience alias used across the crate.
pub type PackageResult<T> = Result<T, PackageError>;

/// Failure from a package operation.
///
/// Most variants wrap a classified [`LoomError`]; consent failures are kept
/// distinct so a caller can inspect the exact added capabilities and re-run
/// the operation with an explicit [`crate::Consent`].
#[derive(Debug, Clone, PartialEq, Error)]
pub enum PackageError {
    #[error(transparent)]
    Loom(#[from] LoomError),
    /// Installing or updating over an existing lock entry would add
    /// capabilities that were not previously granted.
    #[error("new capabilities require consent: {}", added.join(", "))]
    ConsentRequired { added: Vec<String> },
    /// A package declares a dependency that is not present in the lockfile
    /// or in the other package scope.
    #[error("package `{package}` requires missing dependency `{dependency}`")]
    MissingDependency { package: String, dependency: String },
    /// Declared package-to-package dependencies contain a cycle.
    #[error("package dependency cycle detected: {}", packages.join(", "))]
    DependencyCycle { packages: Vec<String> },
}

impl PackageError {
    /// Machine-readable error kind; consent failures map to `Permission`.
    pub fn kind(&self) -> ErrorKind {
        match self {
            Self::Loom(error) => error.kind,
            Self::ConsentRequired { .. } => ErrorKind::Permission,
            Self::MissingDependency { .. } | Self::DependencyCycle { .. } => ErrorKind::Config,
        }
    }

    /// Converts into a [`LoomError`]. Consent failures carry the added
    /// capability tokens in `details.added_capabilities`.
    pub fn into_loom_error(self) -> LoomError {
        match self {
            Self::Loom(error) => error,
            Self::ConsentRequired { added } => LoomError::new(
                ErrorKind::Permission,
                format!("new capabilities require consent: {}", added.join(", ")),
            )
            .with_details(json!({ "added_capabilities": added })),
            Self::MissingDependency {
                package,
                dependency,
            } => LoomError::config(format!(
                "package `{package}` requires missing dependency `{dependency}`"
            )),
            Self::DependencyCycle { packages } => LoomError::config(format!(
                "package dependency cycle detected: {}",
                packages.join(", ")
            )),
        }
    }
}

impl From<PackageError> for LoomError {
    fn from(error: PackageError) -> Self {
        error.into_loom_error()
    }
}

pub(crate) fn config_error(message: impl Into<String>) -> PackageError {
    LoomError::config(message).into()
}

pub(crate) fn invalid_request(message: impl Into<String>) -> PackageError {
    LoomError::new(ErrorKind::InvalidRequest, message).into()
}

pub(crate) fn not_found(message: impl Into<String>) -> PackageError {
    LoomError::new(ErrorKind::NotFound, message).into()
}

pub(crate) fn permission_error(message: impl Into<String>) -> PackageError {
    LoomError::new(ErrorKind::Permission, message).into()
}

pub(crate) fn internal_error(message: impl Into<String>) -> PackageError {
    LoomError::new(ErrorKind::Internal, message).into()
}

pub(crate) fn io_error(context: &str, path: &Path, error: std::io::Error) -> PackageError {
    let kind = match error.kind() {
        std::io::ErrorKind::NotFound => ErrorKind::NotFound,
        std::io::ErrorKind::PermissionDenied => ErrorKind::Permission,
        _ => ErrorKind::Internal,
    };
    LoomError::new(kind, format!("{context} `{}`: {error}", path.display())).into()
}

/// Adds a location prefix to a wrapped [`LoomError`] message without changing
/// its classification.
pub(crate) fn prefix_error(error: PackageError, prefix: &str) -> PackageError {
    match error {
        PackageError::Loom(mut loom) => {
            loom.message = format!("{prefix}: {}", loom.message);
            PackageError::Loom(loom)
        }
        other => other,
    }
}
