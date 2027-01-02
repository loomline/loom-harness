//! Incremental JSON discovery manifest specification, validation, inheritance
//! DAG resolution, and failure policy handling.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use loom_core::{ErrorKind, LoomError};
use serde::Deserialize;

use crate::diagnostics::ResourceDiagnostic;
use crate::filter::ResourceKind;
use crate::fs_util::open_regular_nofollow;
use crate::manifest_path::{
    ManifestPathRequest, has_wildcard, resolve_manifest_path, verify_root_manifest_confined,
};
use crate::model::SkillOriginScope;
use crate::resources::{ResourceError, push_diagnostic_error};
use crate::roots::{
    DEFAULT_VERSIONED_CHANNEL, OrderedSkillRoot, SkillRootLayout, SkillRootSpec,
    validate_channel_name,
};

/// Maximum total skill root entries permitted across a discovery manifest and
/// its inherited manifests.
pub const MAX_MANIFEST_ENTRIES: usize = 128;

/// Maximum permitted `inherits` chain depth (root manifest is depth 0; up to 4
/// inheritance hops are allowed).
pub const MAX_MANIFEST_INHERIT_DEPTH: usize = 4;

/// Maximum nested directory scan depth for flat entries declared in a
/// discovery manifest.
pub const MAX_MANIFEST_SCAN_DEPTH: usize = 4;

/// Maximum permitted byte size for a single JSON discovery manifest file
/// (256 KiB).
pub const MAX_MANIFEST_FILE_BYTES: usize = 256 * 1024;

/// Maximum total unique manifest files resolved across a single root
/// manifest's inheritance DAG.
pub const MAX_MANIFEST_FILES: usize = 64;

/// Failure behavior when a discovery manifest is malformed, cyclic, oversized,
/// symlinked, or violates confinement/bounds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ManifestFailurePolicy {
    /// Fail closed for the offending manifest only: emit structured error
    /// diagnostics and drop all entries, inherits, and excludes from that
    /// manifest while standard roots and other valid manifests continue to
    /// load.
    #[default]
    FailManifest,
    /// Abort the entire resource load with `Err(LoomError)` so reload callers
    /// retain the previous snapshot intact.
    FailReload,
}

/// Host-provided specification for an incremental JSON discovery manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestSpec {
    pub path: PathBuf,
    pub origin_scope: SkillOriginScope,
    pub precedence: u32,
    pub requires_project_trust: bool,
    pub allow_tilde: bool,
    pub home_dir: Option<PathBuf>,
    pub confinement_root: Option<PathBuf>,
    pub default_layout: SkillRootLayout,
}

impl ManifestSpec {
    /// Construct a user-scoped discovery manifest spec (`allow_tilde = true`,
    /// no confinement root, `requires_project_trust = false`).
    pub fn user(path: impl Into<PathBuf>, precedence: u32, home_dir: Option<PathBuf>) -> Self {
        Self {
            path: path.into(),
            origin_scope: SkillOriginScope::User,
            precedence,
            requires_project_trust: false,
            allow_tilde: true,
            home_dir,
            confinement_root: None,
            default_layout: SkillRootLayout::Flat,
        }
    }

    /// Construct a project-scoped discovery manifest spec
    /// (`requires_project_trust = true`, `allow_tilde = false`, confined to
    /// `confinement_root`).
    pub fn project(
        path: impl Into<PathBuf>,
        precedence: u32,
        confinement_root: impl Into<PathBuf>,
    ) -> Self {
        Self {
            path: path.into(),
            origin_scope: SkillOriginScope::Project,
            precedence,
            requires_project_trust: true,
            allow_tilde: false,
            home_dir: None,
            confinement_root: Some(confinement_root.into()),
            default_layout: SkillRootLayout::Flat,
        }
    }

    pub fn with_origin_scope(mut self, scope: SkillOriginScope) -> Self {
        self.origin_scope = scope;
        self
    }

    pub fn with_requires_project_trust(mut self, requires_trust: bool) -> Self {
        self.requires_project_trust = requires_trust;
        self
    }

    pub fn with_allow_tilde(mut self, allow_tilde: bool) -> Self {
        self.allow_tilde = allow_tilde;
        self
    }

    pub fn with_home_dir(mut self, home_dir: Option<PathBuf>) -> Self {
        self.home_dir = home_dir;
        self
    }

    pub fn with_confinement_root(mut self, confinement_root: Option<PathBuf>) -> Self {
        self.confinement_root = confinement_root;
        self
    }

    pub fn with_default_layout(mut self, layout: SkillRootLayout) -> Self {
        self.default_layout = layout;
        self
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawDiscoveryManifest {
    #[serde(default)]
    entries: Vec<RawManifestEntry>,
    #[serde(default)]
    inherits: Vec<String>,
    #[serde(default)]
    exclude: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawManifestEntry {
    Path(String),
    Object(RawManifestEntryObject),
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawManifestEntryObject {
    path: String,
    #[serde(default)]
    layout: Option<RawManifestLayout>,
    #[serde(default)]
    channel: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum RawManifestLayout {
    Flat,
    Versioned,
}

#[derive(Debug)]
pub(crate) struct ManifestError {
    pub(crate) path: PathBuf,
    pub(crate) message: String,
}

impl ManifestError {
    pub(crate) fn new(path: impl Into<PathBuf>, message: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            message: message.into(),
        }
    }

    /// Preserve root-manifest diagnostic attribution on `path` while naming
    /// the failing inherited manifest file in `message` when `current_manifest`
    /// differs from `report_path`.
    pub(crate) fn in_file(
        report_path: &Path,
        current_manifest: &Path,
        message: impl Into<String>,
    ) -> Self {
        let message = message.into();
        let attributed = if current_manifest == report_path {
            message
        } else {
            format!(
                "in inherited manifest `{}`: {message}",
                current_manifest.display()
            )
        };
        Self {
            path: report_path.to_path_buf(),
            message: attributed,
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct ResolvedManifests {
    pub(crate) roots: Vec<OrderedSkillRoot>,
    pub(crate) excluded_by_scope: BTreeMap<SkillOriginScope, BTreeSet<String>>,
}

struct ManifestEntryResolved {
    path: PathBuf,
    layout: SkillRootLayout,
}

#[derive(Default)]
struct ManifestAccumulator {
    entries: Vec<ManifestEntryResolved>,
    excludes: BTreeSet<String>,
}

struct ResolveState<'a> {
    spec: &'a ManifestSpec,
    report_path: &'a Path,
    canonical_boundary: Option<&'a Path>,
    active_stack: Vec<PathBuf>,
    visited: HashSet<PathBuf>,
    acc: ManifestAccumulator,
}

/// Resolve all configured discovery manifests in order, applying trust gating,
/// strict schema/path/bound checks, and the active [`ManifestFailurePolicy`].
pub(crate) fn resolve_manifests(
    manifests: &[ManifestSpec],
    project_trusted: bool,
    policy: ManifestFailurePolicy,
    seq_counter: &mut usize,
    errors: &mut Vec<ResourceError>,
    diagnostics: &mut Vec<ResourceDiagnostic>,
) -> Result<ResolvedManifests, LoomError> {
    let mut resolved = ResolvedManifests::default();

    for spec in manifests {
        if spec.requires_project_trust && !project_trusted {
            if fs::symlink_metadata(&spec.path).is_ok() {
                diagnostics.push(ResourceDiagnostic::untrusted_skipped(
                    &spec.path,
                    format!(
                        "skipped untrusted discovery manifest {}",
                        spec.path.display()
                    ),
                ));
            }
            continue;
        }

        // An optional root manifest that does not exist on disk is silently
        // skipped under both startup and strict reload policies.
        match fs::symlink_metadata(&spec.path) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Ok(_) | Err(_) => {}
        }

        match resolve_single_manifest(spec) {
            Ok(acc) => {
                for entry in acc.entries {
                    let root_spec = SkillRootSpec::new(
                        entry.path,
                        spec.origin_scope,
                        spec.precedence,
                        spec.requires_project_trust,
                        entry.layout,
                    );
                    resolved.roots.push(OrderedSkillRoot::manifest_entry(
                        root_spec,
                        MAX_MANIFEST_SCAN_DEPTH,
                        *seq_counter,
                    ));
                    *seq_counter = seq_counter.saturating_add(1);
                }
                if !acc.excludes.is_empty() {
                    resolved
                        .excluded_by_scope
                        .entry(spec.origin_scope)
                        .or_default()
                        .extend(acc.excludes);
                }
            }
            Err(err) => {
                push_diagnostic_error(
                    errors,
                    diagnostics,
                    Some(ResourceKind::Skill),
                    None,
                    &err.path,
                    &err.message,
                );
                if policy == ManifestFailurePolicy::FailReload {
                    return Err(LoomError::new(
                        ErrorKind::Config,
                        format!(
                            "discovery manifest `{}` failed: {}",
                            err.path.display(),
                            err.message
                        ),
                    ));
                }
            }
        }
    }

    Ok(resolved)
}

fn resolve_single_manifest(spec: &ManifestSpec) -> Result<ManifestAccumulator, ManifestError> {
    let canonical_boundary = match &spec.confinement_root {
        Some(boundary) => {
            let canonical = fs::canonicalize(boundary).map_err(|err| {
                ManifestError::new(
                    &spec.path,
                    format!(
                        "failed to resolve manifest confinement root `{}`: {err}",
                        boundary.display()
                    ),
                )
            })?;
            Some((boundary.as_path(), canonical))
        }
        None => None,
    };

    if let Some((raw_boundary, ref canon_boundary)) = canonical_boundary {
        verify_root_manifest_confined(&spec.path, raw_boundary, canon_boundary)?;
    }

    let mut state = ResolveState {
        spec,
        report_path: &spec.path,
        canonical_boundary: canonical_boundary.as_ref().map(|(_, c)| c.as_path()),
        active_stack: Vec::new(),
        visited: HashSet::new(),
        acc: ManifestAccumulator::default(),
    };
    resolve_manifest_file(&spec.path, 0, &mut state)?;
    Ok(state.acc)
}

fn resolve_manifest_file(
    manifest_path: &Path,
    depth: usize,
    state: &mut ResolveState<'_>,
) -> Result<(), ManifestError> {
    if depth > MAX_MANIFEST_INHERIT_DEPTH {
        return Err(ManifestError::in_file(
            state.report_path,
            manifest_path,
            format!(
                "discovery manifest inheritance depth exceeds maximum of {MAX_MANIFEST_INHERIT_DEPTH}"
            ),
        ));
    }

    let meta = fs::symlink_metadata(manifest_path).map_err(|err| {
        ManifestError::in_file(
            state.report_path,
            manifest_path,
            format!("failed to read discovery manifest metadata: {err}"),
        )
    })?;
    if meta.file_type().is_symlink() {
        return Err(ManifestError::in_file(
            state.report_path,
            manifest_path,
            "discovery manifest must not be a symbolic link",
        ));
    }
    if !meta.is_file() {
        return Err(ManifestError::in_file(
            state.report_path,
            manifest_path,
            "discovery manifest is not a regular file",
        ));
    }
    if meta.len() > MAX_MANIFEST_FILE_BYTES as u64 {
        return Err(ManifestError::in_file(
            state.report_path,
            manifest_path,
            format!("discovery manifest exceeds maximum size of {MAX_MANIFEST_FILE_BYTES} bytes"),
        ));
    }

    let canonical_manifest = fs::canonicalize(manifest_path).map_err(|err| {
        ManifestError::in_file(
            state.report_path,
            manifest_path,
            format!("failed to resolve discovery manifest path: {err}"),
        )
    })?;
    if let Some(boundary) = state.canonical_boundary
        && !canonical_manifest.starts_with(boundary)
    {
        return Err(ManifestError::in_file(
            state.report_path,
            manifest_path,
            "discovery manifest escapes confinement root",
        ));
    }

    // Cycle check runs before visited dedup so true cycles always fail closed.
    if state.active_stack.contains(&canonical_manifest) {
        return Err(ManifestError::in_file(
            state.report_path,
            manifest_path,
            format!(
                "discovery manifest inheritance cycle detected involving `{}`",
                canonical_manifest.display()
            ),
        ));
    }

    // Deduplicate already-resolved diamond DAG nodes so base manifests are
    // neither re-emitted (which would invert child-over-base precedence) nor
    // double-counted toward entry limits.
    if state.visited.contains(&canonical_manifest) {
        return Ok(());
    }

    if state.visited.len().saturating_add(state.active_stack.len()) >= MAX_MANIFEST_FILES {
        return Err(ManifestError::in_file(
            state.report_path,
            manifest_path,
            format!(
                "discovery manifest inheritance graph exceeds maximum of {MAX_MANIFEST_FILES} unique files"
            ),
        ));
    }

    let bytes = read_bounded_manifest_bytes(&canonical_manifest, state.report_path, manifest_path)?;
    let raw: RawDiscoveryManifest = serde_json::from_slice(&bytes).map_err(|err| {
        ManifestError::in_file(
            state.report_path,
            manifest_path,
            format!("invalid JSON in discovery manifest: {err}"),
        )
    })?;

    for excluded in &raw.exclude {
        validate_exclude_name(excluded, state.report_path, manifest_path)?;
    }

    let manifest_dir = canonical_manifest.parent().ok_or_else(|| {
        ManifestError::in_file(
            state.report_path,
            manifest_path,
            "discovery manifest has no parent directory",
        )
    })?;

    state.active_stack.push(canonical_manifest.clone());

    let result = (|| {
        // Inherited manifests load before this manifest's own entries so child
        // manifests override inherited bases.
        for inherit_raw in &raw.inherits {
            let resolved_inherit = resolve_manifest_path(ManifestPathRequest {
                raw: inherit_raw,
                manifest_dir,
                report_path: state.report_path,
                current_manifest: manifest_path,
                spec: state.spec,
                canonical_boundary: state.canonical_boundary,
                must_exist: true,
                expect_file: true,
            })?;
            resolve_manifest_file(&resolved_inherit, depth + 1, state)?;
        }

        if state.acc.entries.len().saturating_add(raw.entries.len()) > MAX_MANIFEST_ENTRIES {
            return Err(ManifestError::in_file(
                state.report_path,
                manifest_path,
                format!("discovery manifest exceeds maximum of {MAX_MANIFEST_ENTRIES} entries"),
            ));
        }

        for entry in raw.entries {
            let (raw_path, layout) = parse_entry_layout(
                entry,
                &state.spec.default_layout,
                state.report_path,
                manifest_path,
            )?;
            let resolved_entry = resolve_manifest_path(ManifestPathRequest {
                raw: &raw_path,
                manifest_dir,
                report_path: state.report_path,
                current_manifest: manifest_path,
                spec: state.spec,
                canonical_boundary: state.canonical_boundary,
                must_exist: false,
                expect_file: false,
            })?;
            state.acc.entries.push(ManifestEntryResolved {
                path: resolved_entry,
                layout,
            });
        }

        for excluded in raw.exclude {
            state.acc.excludes.insert(excluded);
        }
        Ok(())
    })();

    state.active_stack.pop();
    if result.is_ok() {
        state.visited.insert(canonical_manifest);
    }
    result
}

fn read_bounded_manifest_bytes(
    canonical_manifest: &Path,
    report_path: &Path,
    current_manifest: &Path,
) -> Result<Vec<u8>, ManifestError> {
    let file = open_regular_nofollow(canonical_manifest).map_err(|err| {
        ManifestError::in_file(
            report_path,
            current_manifest,
            format!("failed to open discovery manifest: {err}"),
        )
    })?;
    let mut bytes = Vec::new();
    file.take((MAX_MANIFEST_FILE_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|err| {
            ManifestError::in_file(
                report_path,
                current_manifest,
                format!("failed to read discovery manifest: {err}"),
            )
        })?;
    if bytes.len() > MAX_MANIFEST_FILE_BYTES {
        return Err(ManifestError::in_file(
            report_path,
            current_manifest,
            format!("discovery manifest exceeds maximum size of {MAX_MANIFEST_FILE_BYTES} bytes"),
        ));
    }
    Ok(bytes)
}

fn parse_entry_layout(
    entry: RawManifestEntry,
    default_layout: &SkillRootLayout,
    report_path: &Path,
    current_manifest: &Path,
) -> Result<(String, SkillRootLayout), ManifestError> {
    match entry {
        RawManifestEntry::Path(path) => Ok((path, default_layout.clone())),
        RawManifestEntry::Object(obj) => {
            let layout = match obj.layout {
                None => {
                    if obj.channel.is_some() {
                        return Err(ManifestError::in_file(
                            report_path,
                            current_manifest,
                            "manifest entry `channel` requires `layout: \"versioned\"`",
                        ));
                    }
                    default_layout.clone()
                }
                Some(RawManifestLayout::Flat) => {
                    if obj.channel.is_some() {
                        return Err(ManifestError::in_file(
                            report_path,
                            current_manifest,
                            "manifest entry `channel` is not valid with `layout: \"flat\"`",
                        ));
                    }
                    SkillRootLayout::Flat
                }
                Some(RawManifestLayout::Versioned) => {
                    let channel = obj
                        .channel
                        .unwrap_or_else(|| DEFAULT_VERSIONED_CHANNEL.to_string());
                    validate_channel_name(&channel).map_err(|msg| {
                        ManifestError::in_file(report_path, current_manifest, msg)
                    })?;
                    SkillRootLayout::Versioned { channel }
                }
            };
            Ok((obj.path, layout))
        }
    }
}

fn validate_exclude_name(
    name: &str,
    report_path: &Path,
    current_manifest: &Path,
) -> Result<(), ManifestError> {
    if name.is_empty() || name.contains('\0') {
        return Err(ManifestError::in_file(
            report_path,
            current_manifest,
            "manifest `exclude` entries must be non-empty skill names",
        ));
    }
    if has_wildcard(name) {
        return Err(ManifestError::in_file(
            report_path,
            current_manifest,
            format!("wildcards are not allowed in discovery manifest `exclude` `{name}`"),
        ));
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;

    #[test]
    fn read_bounded_manifest_bytes_rejects_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target.json");
        std::fs::write(&target, "{}").unwrap();
        let link = dir.path().join("manifest.json");
        symlink(&target, &link).unwrap();

        let err = read_bounded_manifest_bytes(&link, &link, &link).unwrap_err();
        assert!(
            err.message.contains("failed to open discovery manifest"),
            "{err:?}"
        );
    }
}
