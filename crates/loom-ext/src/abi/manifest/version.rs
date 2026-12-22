//! Host version, compatibility bounds, and integer API version ranges.

use std::fmt;

use loom_core::LoomError;
use serde::{Deserialize, Serialize};

use super::manifest_error;

/// Host version reported by this crate for manifest compatibility checks.
pub const HOST_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Optional host-version and API compatibility constraints declared by a
/// package. Missing version bounds are unconstrained; `max_api_version` caps
/// the extension API version the package accepts.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostCompatibility {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_host_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_host_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_api_version: Option<String>,
}

pub(crate) fn parse_numeric_version(version: &str) -> Option<(u64, u64, u64)> {
    let mut parts = version.split('.');
    let (Some(major), Some(minor), Some(patch), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return None;
    };
    let parse = |part: &str| {
        let digits = !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit());
        digits.then(|| part.parse::<u64>().ok()).flatten()
    };
    Some((parse(major)?, parse(minor)?, parse(patch)?))
}

pub(crate) fn parse_api_number(value: &str) -> Option<u32> {
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    value.parse::<u32>().ok()
}

pub(crate) fn validate_host_compatibility(compat: &HostCompatibility) -> Result<(), LoomError> {
    let mut min = None;
    if let Some(value) = &compat.min_host_version {
        min = Some(parse_numeric_version(value).ok_or_else(|| {
            manifest_error(format!(
                "field `host_compat.min_host_version` must be MAJOR.MINOR.PATCH, got `{value}`"
            ))
        })?);
    }
    let mut max = None;
    if let Some(value) = &compat.max_host_version {
        max = Some(parse_numeric_version(value).ok_or_else(|| {
            manifest_error(format!(
                "field `host_compat.max_host_version` must be MAJOR.MINOR.PATCH, got `{value}`"
            ))
        })?);
    }
    if let (Some(min), Some(max)) = (min, max)
        && min > max
    {
        return Err(manifest_error(format!(
            "field `host_compat` has min_host_version greater than max_host_version: {min:?} > {max:?}"
        )));
    }
    if let Some(value) = &compat.max_api_version
        && parse_api_number(value).is_none()
    {
        return Err(manifest_error(format!(
            "field `host_compat.max_api_version` must be a non-negative integer, got `{value}`"
        )));
    }
    Ok(())
}

pub(crate) fn check_host_compatibility_for(
    name: &str,
    compat: &HostCompatibility,
    host_version: &str,
    host_api_version: u32,
) -> Result<(), LoomError> {
    let host = parse_numeric_version(host_version).ok_or_else(|| {
        manifest_error(format!(
            "invalid host version `{host_version}` for compatibility check"
        ))
    })?;
    if let Some(min) = &compat.min_host_version {
        let min_version = parse_numeric_version(min).ok_or_else(|| {
            manifest_error(format!(
                "field `host_compat.min_host_version` must be MAJOR.MINOR.PATCH, got `{min}`"
            ))
        })?;
        if host < min_version {
            return Err(LoomError::config(format!(
                "extension `{name}` requires host version >= {min}, got {host_version}"
            )));
        }
    }
    if let Some(max) = &compat.max_host_version {
        let max_version = parse_numeric_version(max).ok_or_else(|| {
            manifest_error(format!(
                "field `host_compat.max_host_version` must be MAJOR.MINOR.PATCH, got `{max}`"
            ))
        })?;
        if host > max_version {
            return Err(LoomError::config(format!(
                "extension `{name}` requires host version <= {max}, got {host_version}"
            )));
        }
    }
    if let Some(max_api) = &compat.max_api_version {
        let max_api = parse_api_number(max_api).ok_or_else(|| {
            manifest_error(format!(
                "field `host_compat.max_api_version` must be a non-negative integer, got `{max_api}`"
            ))
        })?;
        if host_api_version > max_api {
            return Err(LoomError::config(format!(
                "extension `{name}` supports extension API <= {max_api}, host provides {host_api_version}"
            )));
        }
    }
    Ok(())
}

pub(crate) fn validate_version(version: &str) -> Result<(), LoomError> {
    let invalid = || {
        manifest_error(format!(
            "field `version` must be semver-like MAJOR.MINOR.PATCH with optional -prerelease/+build, got `{version}`"
        ))
    };
    if version.is_empty() {
        return Err(invalid());
    }
    let (without_build, build) = match version.split_once('+') {
        Some((core, build)) => (core, Some(build)),
        None => (version, None),
    };
    if let Some(build) = build
        && !valid_version_identifiers(build)
    {
        return Err(invalid());
    }
    let core = match without_build.split_once('-') {
        Some((core, prerelease)) => {
            if !valid_version_identifiers(prerelease) {
                return Err(invalid());
            }
            core
        }
        None => without_build,
    };
    let mut parts = core.split('.');
    let (Some(major), Some(minor), Some(patch), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(invalid());
    };
    for part in [major, minor, patch] {
        if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
            return Err(invalid());
        }
    }
    Ok(())
}

fn valid_version_identifiers(value: &str) -> bool {
    !value.is_empty()
        && value.split('.').all(|part| {
            !part.is_empty() && part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VersionOp {
    Ge,
    Gt,
    Le,
    Lt,
    Eq,
}

impl VersionOp {
    fn symbol(self) -> &'static str {
        match self {
            Self::Ge => ">=",
            Self::Gt => ">",
            Self::Le => "<=",
            Self::Lt => "<",
            Self::Eq => "=",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Comparator {
    op: VersionOp,
    version: u32,
}

impl Comparator {
    fn matches(&self, host: u32) -> bool {
        match self.op {
            VersionOp::Ge => host >= self.version,
            VersionOp::Gt => host > self.version,
            VersionOp::Le => host <= self.version,
            VersionOp::Lt => host < self.version,
            VersionOp::Eq => host == self.version,
        }
    }
}

impl fmt::Display for Comparator {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}{}", self.op.symbol(), self.version)
    }
}

/// Integer host API version range: an exact version (`"1"` or `"=1"`), a caret
/// version (`"^1"` equivalent to `">=1,<2"`), or comma-separated comparators
/// (`">=1,<2"`) with optional whitespace. All comparators must match.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiVersionRange {
    comparators: Vec<Comparator>,
}

impl ApiVersionRange {
    pub fn exact(version: u32) -> Self {
        Self {
            comparators: vec![Comparator {
                op: VersionOp::Eq,
                version,
            }],
        }
    }

    pub fn parse(input: &str) -> Result<Self, LoomError> {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return Err(api_version_error(input, "range must not be empty"));
        }
        let mut comparators = Vec::new();
        for part in trimmed.split(',') {
            let part = part.trim();
            if part.is_empty() {
                return Err(api_version_error(input, "empty comparator"));
            }
            if let Some(rest) = part.strip_prefix('^') {
                let version = parse_operand(input, part, rest)?;
                let upper = version.checked_add(1).ok_or_else(|| {
                    api_version_error(input, format!("version operand out of range in `{part}`"))
                })?;
                comparators.push(Comparator {
                    op: VersionOp::Ge,
                    version,
                });
                comparators.push(Comparator {
                    op: VersionOp::Lt,
                    version: upper,
                });
                continue;
            }
            let (op, operand) = if let Some(rest) = part.strip_prefix(">=") {
                (VersionOp::Ge, rest)
            } else if let Some(rest) = part.strip_prefix("<=") {
                (VersionOp::Le, rest)
            } else if let Some(rest) = part.strip_prefix('>') {
                (VersionOp::Gt, rest)
            } else if let Some(rest) = part.strip_prefix('<') {
                (VersionOp::Lt, rest)
            } else if let Some(rest) = part.strip_prefix('=') {
                (VersionOp::Eq, rest)
            } else {
                (VersionOp::Eq, part)
            };
            let version = parse_operand(input, part, operand)?;
            comparators.push(Comparator { op, version });
        }
        Ok(Self { comparators })
    }

    pub fn is_compatible(&self, host: u32) -> bool {
        self.comparators.iter().all(|item| item.matches(host))
    }

    /// Returns an exact or lower-bound integer version represented by this
    /// range, if one exists. Used to populate `AbiManifest::api_version` when
    /// a manifest declares `api_version` as a range string.
    pub(crate) fn representative_version(&self) -> Option<u32> {
        if let Some(eq) = self
            .comparators
            .iter()
            .find(|item| item.op == VersionOp::Eq)
        {
            return Some(eq.version);
        }
        self.comparators
            .iter()
            .filter(|item| item.op == VersionOp::Ge)
            .map(|item| item.version)
            .max()
    }
}

fn parse_operand(input: &str, part: &str, operand: &str) -> Result<u32, LoomError> {
    let operand = operand.trim();
    if operand.is_empty() || !operand.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(api_version_error(
            input,
            format!("invalid version operand in `{part}`"),
        ));
    }
    operand
        .parse::<u32>()
        .map_err(|_| api_version_error(input, format!("version operand out of range in `{part}`")))
}

fn api_version_error(input: &str, reason: impl Into<String>) -> LoomError {
    LoomError::config(format!(
        "invalid api_version range `{input}`: {}",
        reason.into()
    ))
}

impl fmt::Display for ApiVersionRange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, comparator) in self.comparators.iter().enumerate() {
            if index > 0 {
                f.write_str(",")?;
            }
            write!(f, "{comparator}")?;
        }
        Ok(())
    }
}
