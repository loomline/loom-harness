//! Explicit skill root specifications, pure ancestor-root collection,
//! trust-gated canonical deduplication, and flat/versioned directory scanners.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::builder::{DiskSkillNameRule, SkillBuilder};
use crate::diagnostics::{ResourceDiagnostic, ResourceDiagnosticCode, ResourceDiagnosticSeverity};
use crate::filter::ResourceKind;
use crate::model::{Skill, SkillOrigin, SkillOriginScope};
use crate::resources::{
    ResourceError, is_ignored_skill_subdir, push_diagnostic_error, push_parse_error,
    sorted_entries_with_symlinks,
};

/// Default channel directory name checked before SemVer selection in versioned
/// skill roots.
pub const DEFAULT_VERSIONED_CHANNEL: &str = "stable";

/// Recommended base precedence for ancestor project roots (strictly below
/// standard workspace-local roots).
pub const DEFAULT_ANCESTOR_BASE_PRECEDENCE: u32 = 100;

/// Default precedence assigned to compatibility `.agents/skills` roots.
pub const DEFAULT_AGENTS_SKILLS_PRECEDENCE: u32 = 1_000;

/// Default precedence assigned to standard layout skill directories
/// (`<config_dir>/skills` and `<state_dir>/skills`).
pub const DEFAULT_LAYOUT_SKILLS_PRECEDENCE: u32 = 2_000;

/// Default base precedence assigned to `ResourceLoadOptions::extra_skill_dirs`.
pub const DEFAULT_EXTRA_SKILLS_BASE_PRECEDENCE: u32 = 3_000;

/// Recommended default precedence for discovery manifest roots.
pub const DEFAULT_MANIFEST_SKILLS_PRECEDENCE: u32 = 4_000;

fn default_versioned_channel() -> String {
    DEFAULT_VERSIONED_CHANNEL.to_string()
}

/// Directory layout strategy for a skill root.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(tag = "layout", rename_all = "snake_case")]
pub enum SkillRootLayout {
    /// Standard flat layout: `<root>/<skill_dir>/SKILL.md`.
    #[default]
    Flat,
    /// Versioned package layout: `<root>/<package>/<channel|semver>/SKILL.md`.
    Versioned {
        #[serde(default = "default_versioned_channel")]
        channel: String,
    },
}

impl SkillRootLayout {
    pub fn flat() -> Self {
        Self::Flat
    }

    pub fn versioned(channel: impl Into<String>) -> Self {
        Self::Versioned {
            channel: channel.into(),
        }
    }

    pub fn versioned_default() -> Self {
        Self::Versioned {
            channel: DEFAULT_VERSIONED_CHANNEL.to_string(),
        }
    }
}

/// Explicit host-provided skill discovery root with scope, precedence, trust
/// gating, and directory layout strategy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillRootSpec {
    pub path: PathBuf,
    pub origin_scope: SkillOriginScope,
    pub precedence: u32,
    pub requires_project_trust: bool,
    pub layout: SkillRootLayout,
}

impl SkillRootSpec {
    pub fn new(
        path: impl Into<PathBuf>,
        origin_scope: SkillOriginScope,
        precedence: u32,
        requires_project_trust: bool,
        layout: SkillRootLayout,
    ) -> Self {
        Self {
            path: path.into(),
            origin_scope,
            precedence,
            requires_project_trust,
            layout,
        }
    }

    /// Construct a flat-layout skill root (`<root>/<skill_dir>/SKILL.md`).
    pub fn flat(
        path: impl Into<PathBuf>,
        origin_scope: SkillOriginScope,
        precedence: u32,
        requires_project_trust: bool,
    ) -> Self {
        Self::new(
            path,
            origin_scope,
            precedence,
            requires_project_trust,
            SkillRootLayout::Flat,
        )
    }

    /// Construct a versioned-layout skill root
    /// (`<root>/<package>/<channel|semver>/SKILL.md`).
    pub fn versioned(
        path: impl Into<PathBuf>,
        origin_scope: SkillOriginScope,
        precedence: u32,
        requires_project_trust: bool,
        channel: impl Into<String>,
    ) -> Self {
        Self::new(
            path,
            origin_scope,
            precedence,
            requires_project_trust,
            SkillRootLayout::versioned(channel),
        )
    }
}

/// Pure helper that computes ancestor skill roots from `boundary_root`
/// (outermost) inward to `workspace.parent()` (excluding `workspace` itself).
///
/// Within each ancestor directory, `relative_subdirs` are emitted in the
/// caller's low-to-high order with monotonically increasing `precedence`
/// starting at `base_precedence`. Both `workspace` and `boundary_root` are
/// lexically normalized (`.`, `..`); because no filesystem I/O is performed,
/// callers must pass `workspace` and `boundary_root` in matching
/// canonicalization form (both canonicalized or both uncanonicalized).
///
/// Returns an empty list if `boundary_root` or `workspace` is empty, if
/// `workspace` equals `boundary_root`, or if `workspace` is not lexically
/// within `boundary_root`.
pub fn collect_ancestor_skill_roots(
    workspace: &Path,
    boundary_root: &Path,
    relative_subdirs: &[&str],
    origin_scope: SkillOriginScope,
    base_precedence: u32,
    requires_project_trust: bool,
) -> Vec<SkillRootSpec> {
    if boundary_root.as_os_str().is_empty() || workspace.as_os_str().is_empty() {
        return Vec::new();
    }

    let norm_workspace = normalize_lexical_path(workspace);
    let norm_boundary = normalize_lexical_path(boundary_root);

    if norm_boundary.as_os_str().is_empty()
        || norm_workspace == norm_boundary
        || !norm_workspace.starts_with(&norm_boundary)
    {
        return Vec::new();
    }

    let mut ancestors = Vec::new();
    let mut current = norm_workspace.parent();
    while let Some(dir) = current {
        if !dir.starts_with(&norm_boundary) {
            break;
        }
        ancestors.push(dir.to_path_buf());
        if dir == norm_boundary {
            break;
        }
        current = dir.parent();
    }
    ancestors.reverse();

    let mut roots = Vec::with_capacity(ancestors.len().saturating_mul(relative_subdirs.len()));
    let mut precedence = base_precedence;
    for ancestor in ancestors {
        for &subdir in relative_subdirs {
            if !is_safe_relative_subdir(subdir) {
                continue;
            }
            roots.push(SkillRootSpec::flat(
                ancestor.join(subdir),
                origin_scope,
                precedence,
                requires_project_trust,
            ));
            precedence = precedence.saturating_add(1);
        }
    }
    roots
}

fn normalize_lexical_path(path: &Path) -> PathBuf {
    let mut stack: Vec<Component<'_>> = Vec::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => match stack.last() {
                Some(Component::Normal(_)) => {
                    stack.pop();
                }
                Some(Component::RootDir | Component::Prefix(_)) => {}
                None | Some(Component::ParentDir) => stack.push(Component::ParentDir),
                Some(Component::CurDir) => {}
            },
            other => stack.push(other),
        }
    }
    let mut out = PathBuf::new();
    for component in stack {
        out.push(component.as_os_str());
    }
    out
}

fn is_safe_relative_subdir(subdir: &str) -> bool {
    if subdir.is_empty() || subdir.contains('\0') {
        return false;
    }
    let path = Path::new(subdir);
    if path.is_absolute() {
        return false;
    }
    let mut has_normal = false;
    for component in path.components() {
        match component {
            Component::Normal(_) => has_normal = true,
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return false,
        }
    }
    has_normal
}

pub(crate) fn validate_channel_name(channel: &str) -> Result<(), String> {
    if channel.is_empty()
        || channel == "."
        || channel == ".."
        || channel.contains('/')
        || channel.contains('\\')
        || channel.contains('\0')
    {
        return Err(format!("invalid versioned skill channel name `{channel}`"));
    }
    Ok(())
}

/// Internal root descriptor pairing a public [`SkillRootSpec`] with scan depth
/// and deterministic tie-breaking metadata.
#[derive(Debug, Clone)]
pub(crate) struct OrderedSkillRoot {
    pub(crate) spec: SkillRootSpec,
    pub(crate) scan_depth: usize,
    pub(crate) allow_direct_skill: bool,
    pub(crate) emit_missing_if_absent: bool,
    pub(crate) seq: usize,
}

impl OrderedSkillRoot {
    pub(crate) fn standard(spec: SkillRootSpec, seq: usize) -> Self {
        Self {
            spec,
            scan_depth: 1,
            allow_direct_skill: false,
            emit_missing_if_absent: false,
            seq,
        }
    }

    pub(crate) fn manifest_entry(spec: SkillRootSpec, max_scan_depth: usize, seq: usize) -> Self {
        Self {
            spec,
            scan_depth: max_scan_depth,
            allow_direct_skill: true,
            emit_missing_if_absent: true,
            seq,
        }
    }
}

enum ResolvedRoot {
    Directory {
        canonical_path: PathBuf,
        origin_scope: SkillOriginScope,
        layout: SkillRootLayout,
        scan_depth: usize,
        allow_direct_skill: bool,
    },
    Symlink {
        path: PathBuf,
    },
    Missing {
        path: PathBuf,
    },
    Error {
        path: PathBuf,
        message: String,
    },
}

/// Trust-gate, sort by `(tier, precedence, seq)`, canonical-deduplicate
/// keeping the highest-precedence spec, and scan all skill roots.
pub(crate) fn discover_skill_roots(
    roots: Vec<OrderedSkillRoot>,
    project_trusted: bool,
    allow_symlinks: bool,
    skills: &mut Vec<Skill>,
    errors: &mut Vec<ResourceError>,
    diagnostics: &mut Vec<ResourceDiagnostic>,
) {
    // Trust-gate BEFORE canonicalization and dedup so an untrusted project
    // root sharing a path with a user root never suppresses the user root.
    let mut trusted_roots = Vec::with_capacity(roots.len());
    for root in roots {
        if root.spec.requires_project_trust && !project_trusted {
            if fs::symlink_metadata(&root.spec.path).is_ok() {
                diagnostics.push(ResourceDiagnostic::untrusted_skipped(
                    &root.spec.path,
                    format!(
                        "skipped untrusted skill directory {}",
                        root.spec.path.display()
                    ),
                ));
            }
            continue;
        }
        trusted_roots.push(root);
    }

    trusted_roots.sort_by_key(|root| {
        (
            root.spec.origin_scope.precedence_tier(),
            root.spec.precedence,
            root.seq,
        )
    });

    // Reject symlinked roots before loading and deduplicate canonical roots
    // keeping the highest-precedence spec (iterate highest -> lowest, then
    // reverse back to ascending load order).
    let mut seen_canonical_roots: HashSet<PathBuf> = HashSet::new();
    let mut seen_rejected_paths: HashSet<PathBuf> = HashSet::new();
    let mut resolved_roots: Vec<ResolvedRoot> = Vec::with_capacity(trusted_roots.len());

    for root in trusted_roots.into_iter().rev() {
        let path = root.spec.path;
        let root_meta = if allow_symlinks {
            fs::metadata(&path)
        } else {
            fs::symlink_metadata(&path)
        };
        match root_meta {
            Ok(meta) if !allow_symlinks && meta.file_type().is_symlink() => {
                if seen_rejected_paths.insert(path.clone()) {
                    resolved_roots.push(ResolvedRoot::Symlink { path });
                }
            }
            Ok(meta) if !meta.is_dir() => {
                if seen_rejected_paths.insert(path.clone()) {
                    resolved_roots.push(ResolvedRoot::Error {
                        path,
                        message: "skill root path is not a directory".to_string(),
                    });
                }
            }
            Ok(_) => match fs::canonicalize(&path) {
                Ok(canonical) => {
                    if seen_canonical_roots.insert(canonical.clone()) {
                        resolved_roots.push(ResolvedRoot::Directory {
                            canonical_path: canonical,
                            origin_scope: root.spec.origin_scope,
                            layout: root.spec.layout,
                            scan_depth: root.scan_depth,
                            allow_direct_skill: root.allow_direct_skill,
                        });
                    }
                }
                Err(err) => {
                    if seen_rejected_paths.insert(path.clone()) {
                        resolved_roots.push(ResolvedRoot::Error {
                            path,
                            message: format!("failed to resolve directory: {err}"),
                        });
                    }
                }
            },
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                if root.emit_missing_if_absent && seen_rejected_paths.insert(path.clone()) {
                    resolved_roots.push(ResolvedRoot::Missing { path });
                }
            }
            Err(err) => {
                if seen_rejected_paths.insert(path.clone()) {
                    resolved_roots.push(ResolvedRoot::Error {
                        path,
                        message: format!("failed to read metadata: {err}"),
                    });
                }
            }
        }
    }
    resolved_roots.reverse();

    let mut sink = SkillScanSink {
        skills,
        errors,
        diagnostics,
        allow_symlinks,
    };
    for root in resolved_roots {
        match root {
            ResolvedRoot::Directory {
                canonical_path,
                origin_scope,
                layout,
                scan_depth,
                allow_direct_skill,
            } => match layout {
                SkillRootLayout::Flat if allow_direct_skill => {
                    load_flat_manifest_entry(&canonical_path, origin_scope, scan_depth, &mut sink);
                }
                SkillRootLayout::Flat => load_flat_skills(&canonical_path, origin_scope, &mut sink),
                SkillRootLayout::Versioned { channel } => {
                    load_versioned_skills(&canonical_path, origin_scope, &channel, &mut sink);
                }
            },
            ResolvedRoot::Symlink { path } => sink.error(
                None,
                path,
                "symbolic links are not allowed in resource directories",
            ),
            ResolvedRoot::Missing { path } => {
                let message = format!(
                    "manifest skill directory `{}` does not exist",
                    path.display()
                );
                sink.errors.push(ResourceError::new(&path, message.clone()));
                sink.diagnostics
                    .push(ResourceDiagnostic::missing_skill_file(path, message));
            }
            ResolvedRoot::Error { path, message } => sink.error(None, path, message),
        }
    }
}

struct SkillScanSink<'a> {
    skills: &'a mut Vec<Skill>,
    errors: &'a mut Vec<ResourceError>,
    diagnostics: &'a mut Vec<ResourceDiagnostic>,
    allow_symlinks: bool,
}

impl SkillScanSink<'_> {
    fn error(&mut self, name: Option<String>, path: impl Into<PathBuf>, msg: impl Into<String>) {
        push_diagnostic_error(
            self.errors,
            self.diagnostics,
            Some(ResourceKind::Skill),
            name,
            path,
            msg,
        );
    }

    fn entries(&mut self, dir: &Path) -> Vec<(std::ffi::OsString, PathBuf)> {
        sorted_entries_with_symlinks(
            dir,
            ResourceKind::Skill,
            self.allow_symlinks,
            self.errors,
            self.diagnostics,
        )
    }

    /// Return `true` when `path` is a directory (rejecting symlinks unless
    /// `self.allow_symlinks` is set); emit an error diagnostic on metadata
    /// failure or disallowed symlink and return `false`.
    fn is_non_symlink_dir(&mut self, name: Option<String>, path: &Path, symlink_msg: &str) -> bool {
        let meta = if self.allow_symlinks {
            fs::metadata(path)
        } else {
            fs::symlink_metadata(path)
        };
        match meta {
            Ok(meta) if !self.allow_symlinks && meta.file_type().is_symlink() => {
                self.error(name, path, symlink_msg);
                false
            }
            Ok(meta) => meta.is_dir(),
            Err(err) => {
                self.error(name, path, format!("failed to read metadata: {err}"));
                false
            }
        }
    }

    fn record_build(
        &mut self,
        result: Result<crate::builder::BuiltSkill, crate::builder::SkillBuildError>,
    ) {
        match result {
            Ok(built) => {
                self.skills.push(built.skill);
                self.diagnostics.extend(built.warnings);
            }
            Err(err) if err.is_parse_error => push_parse_error(
                self.errors,
                self.diagnostics,
                ResourceKind::Skill,
                err.name,
                err.path,
                err.message,
            ),
            Err(err) => self.error(err.name, err.path, err.message),
        }
    }
}

fn load_flat_skills(dir: &Path, origin_scope: SkillOriginScope, sink: &mut SkillScanSink<'_>) {
    for (entry_name, entry_path) in sink.entries(dir) {
        if is_ignored_skill_subdir(&entry_name)
            || !sink.is_non_symlink_dir(
                None,
                &entry_path,
                "symbolic links are not allowed in resource directories",
            )
        {
            continue;
        }
        let skill_md = entry_path.join("SKILL.md");
        match fs::symlink_metadata(&skill_md) {
            Ok(_) => load_skill_file(&entry_path, &entry_name, origin_scope, sink),
            // Ordinary directory scans silently skip subdirectories without `SKILL.md`.
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => sink.error(None, &skill_md, format!("failed to read metadata: {err}")),
        }
    }
}

fn load_flat_manifest_entry(
    entry_dir: &Path,
    origin_scope: SkillOriginScope,
    max_depth: usize,
    sink: &mut SkillScanSink<'_>,
) {
    let direct_skill_md = entry_dir.join("SKILL.md");
    match fs::symlink_metadata(&direct_skill_md) {
        Ok(_) => {
            if let Some(dir_name) = entry_dir.file_name() {
                load_skill_file(entry_dir, dir_name, origin_scope, sink);
            } else {
                sink.error(
                    None,
                    entry_dir,
                    "skill directory path has no directory name",
                );
            }
            return;
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            sink.error(
                None,
                &direct_skill_md,
                format!("failed to read metadata: {err}"),
            );
            return;
        }
    }
    scan_nested_flat_dir(entry_dir, origin_scope, 1, max_depth, sink);
}

fn scan_nested_flat_dir(
    dir: &Path,
    origin_scope: SkillOriginScope,
    depth: usize,
    max_depth: usize,
    sink: &mut SkillScanSink<'_>,
) {
    if depth > max_depth {
        return;
    }
    for (entry_name, entry_path) in sink.entries(dir) {
        if is_ignored_skill_subdir(&entry_name)
            || !sink.is_non_symlink_dir(
                None,
                &entry_path,
                "symbolic links are not allowed in resource directories",
            )
        {
            continue;
        }
        let skill_md = entry_path.join("SKILL.md");
        match fs::symlink_metadata(&skill_md) {
            Ok(_) => load_skill_file(&entry_path, &entry_name, origin_scope, sink),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                if depth < max_depth {
                    scan_nested_flat_dir(&entry_path, origin_scope, depth + 1, max_depth, sink);
                }
            }
            Err(err) => sink.error(None, &skill_md, format!("failed to read metadata: {err}")),
        }
    }
}

fn load_versioned_skills(
    root_dir: &Path,
    origin_scope: SkillOriginScope,
    channel: &str,
    sink: &mut SkillScanSink<'_>,
) {
    if let Err(message) = validate_channel_name(channel) {
        sink.error(None, root_dir, message);
        return;
    }
    for (pkg_os_name, pkg_path) in sink.entries(root_dir) {
        if is_ignored_skill_subdir(&pkg_os_name)
            || !sink.is_non_symlink_dir(
                None,
                &pkg_path,
                "symbolic links are not allowed in resource directories",
            )
        {
            continue;
        }
        let Some(package_name) = pkg_os_name.to_str().map(str::to_string) else {
            sink.error(
                None,
                &pkg_path,
                "skill package directory name is not valid UTF-8",
            );
            continue;
        };
        let Some(selected_version_dir) =
            select_versioned_dir(&pkg_path, &package_name, channel, sink)
        else {
            continue;
        };
        // Fail-closed on the selected version: never fall back to an older version.
        load_selected_version_skill(&selected_version_dir, package_name, origin_scope, sink);
    }
}

fn select_versioned_dir(
    pkg_path: &Path,
    package_name: &str,
    channel: &str,
    sink: &mut SkillScanSink<'_>,
) -> Option<PathBuf> {
    let channel_path = pkg_path.join(channel);
    let channel_meta = if sink.allow_symlinks {
        fs::metadata(&channel_path)
    } else {
        fs::symlink_metadata(&channel_path)
    };
    match channel_meta {
        Ok(meta) if !sink.allow_symlinks && meta.file_type().is_symlink() => {
            sink.error(
                Some(package_name.to_string()),
                &channel_path,
                "versioned skill channel directory must not be a symbolic link",
            );
            return None;
        }
        Ok(meta) if meta.is_dir() => return Some(channel_path),
        Ok(_) => {
            sink.error(
                Some(package_name.to_string()),
                &channel_path,
                "versioned skill channel path is not a directory",
            );
            return None;
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            sink.error(
                Some(package_name.to_string()),
                &channel_path,
                format!("failed to read metadata: {err}"),
            );
            return None;
        }
    }

    enum VersionEntryKind {
        Dir,
        Symlink,
        NotDir,
        MetadataError(String),
    }

    struct SemverCandidate {
        version: semver::Version,
        path: PathBuf,
        kind: VersionEntryKind,
    }

    let report_non_winning_issue =
        |candidate: SemverCandidate, sink: &mut SkillScanSink<'_>| match candidate.kind {
            VersionEntryKind::Symlink => sink.error(
                Some(package_name.to_string()),
                candidate.path,
                "symbolic links are not allowed in versioned skill directories",
            ),
            VersionEntryKind::MetadataError(err) => sink.error(
                Some(package_name.to_string()),
                candidate.path,
                format!("failed to read metadata: {err}"),
            ),
            VersionEntryKind::Dir | VersionEntryKind::NotDir => {}
        };

    let mut best_stable: Option<SemverCandidate> = None;
    let mut best_pre: Option<SemverCandidate> = None;

    for (ver_os_name, ver_path) in sink.entries(pkg_path) {
        if is_ignored_skill_subdir(&ver_os_name) {
            continue;
        }
        let ver_meta = if sink.allow_symlinks {
            fs::metadata(&ver_path)
        } else {
            fs::symlink_metadata(&ver_path)
        };
        let kind = match ver_meta {
            Ok(meta) if !sink.allow_symlinks && meta.file_type().is_symlink() => {
                VersionEntryKind::Symlink
            }
            Ok(meta) if meta.is_dir() => VersionEntryKind::Dir,
            Ok(_) => VersionEntryKind::NotDir,
            Err(err) => VersionEntryKind::MetadataError(err.to_string()),
        };

        // Parse SemVer BEFORE filtering out symlinks/non-directories so an
        // invalid entry at the highest SemVer fails closed instead of silently
        // falling back to an older version.
        let Some(version) = ver_os_name
            .to_str()
            .and_then(|s| semver::Version::parse(s).ok())
        else {
            match kind {
                VersionEntryKind::Symlink => sink.error(
                    Some(package_name.to_string()),
                    &ver_path,
                    "symbolic links are not allowed in versioned skill directories",
                ),
                VersionEntryKind::MetadataError(err) => sink.error(
                    Some(package_name.to_string()),
                    &ver_path,
                    format!("failed to read metadata: {err}"),
                ),
                VersionEntryKind::Dir | VersionEntryKind::NotDir => {}
            }
            continue;
        };

        let candidate = SemverCandidate {
            version,
            path: ver_path,
            kind,
        };
        let slot = if candidate.version.pre.is_empty() {
            &mut best_stable
        } else {
            &mut best_pre
        };
        if slot
            .as_ref()
            .is_none_or(|best| candidate.version > best.version)
        {
            if let Some(previous) = slot.replace(candidate) {
                report_non_winning_issue(previous, sink);
            }
        } else {
            report_non_winning_issue(candidate, sink);
        }
    }

    let winner = match (best_stable, best_pre) {
        (Some(stable), Some(pre)) => {
            report_non_winning_issue(pre, sink);
            Some(stable)
        }
        (Some(stable), None) => Some(stable),
        (None, Some(pre)) => Some(pre),
        (None, None) => None,
    }?;

    match winner.kind {
        VersionEntryKind::Dir => Some(winner.path),
        VersionEntryKind::Symlink => {
            sink.error(
                Some(package_name.to_string()),
                winner.path,
                "symbolic links are not allowed in versioned skill directories",
            );
            None
        }
        VersionEntryKind::NotDir => {
            sink.error(
                Some(package_name.to_string()),
                winner.path,
                "selected versioned skill entry is not a directory",
            );
            None
        }
        VersionEntryKind::MetadataError(err) => {
            sink.error(
                Some(package_name.to_string()),
                winner.path,
                format!("failed to read metadata: {err}"),
            );
            None
        }
    }
}

fn load_selected_version_skill(
    version_dir: &Path,
    package_name: String,
    origin_scope: SkillOriginScope,
    sink: &mut SkillScanSink<'_>,
) {
    let skill_md = version_dir.join("SKILL.md");
    let metadata = if sink.allow_symlinks {
        fs::metadata(&skill_md)
    } else {
        fs::symlink_metadata(&skill_md)
    };
    let metadata = match metadata {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let message =
                format!("selected version for skill `{package_name}` is missing SKILL.md");
            sink.errors
                .push(ResourceError::new(&skill_md, message.clone()));
            sink.diagnostics.push(ResourceDiagnostic {
                code: ResourceDiagnosticCode::MissingSkillFile,
                severity: ResourceDiagnosticSeverity::Error,
                kind: Some(ResourceKind::Skill),
                name: Some(package_name),
                path: skill_md,
                replaced_path: None,
                message,
            });
            return;
        }
        Err(err) => {
            sink.error(
                Some(package_name),
                &skill_md,
                format!("failed to read metadata: {err}"),
            );
            return;
        }
    };
    if !verify_regular_skill_file(&metadata, &skill_md, Some(&package_name), sink) {
        return;
    }
    let canonical_version_dir = match fs::canonicalize(version_dir) {
        Ok(path) => path,
        Err(err) => {
            sink.error(
                Some(package_name),
                version_dir,
                format!("failed to resolve version directory: {err}"),
            );
            return;
        }
    };
    let canonical_skill_md = match fs::canonicalize(&skill_md) {
        Ok(path) => path,
        Err(err) => {
            sink.error(
                Some(package_name),
                &skill_md,
                format!("failed to resolve file path: {err}"),
            );
            return;
        }
    };
    let origin = SkillOrigin::file(origin_scope, canonical_skill_md.clone());
    let built = SkillBuilder::from_file(
        canonical_skill_md,
        Some(canonical_version_dir),
        DiskSkillNameRule::DirectoryMatch(package_name),
        origin,
        None,
    );
    sink.record_build(built);
}

fn load_skill_file(
    entry_path: &Path,
    entry_name: &OsStr,
    origin_scope: SkillOriginScope,
    sink: &mut SkillScanSink<'_>,
) {
    let path = entry_path.join("SKILL.md");
    let metadata = if sink.allow_symlinks {
        fs::metadata(&path)
    } else {
        fs::symlink_metadata(&path)
    };
    let metadata = match metadata {
        Ok(metadata) => metadata,
        Err(err) => {
            sink.error(None, &path, format!("failed to read metadata: {err}"));
            return;
        }
    };
    if !verify_regular_skill_file(&metadata, &path, None, sink) {
        return;
    }
    let canonical_path = match fs::canonicalize(&path) {
        Ok(canonical) => canonical,
        Err(err) => {
            sink.error(None, &path, format!("failed to resolve file path: {err}"));
            return;
        }
    };
    let Some(dir_name) = entry_name.to_str().map(str::to_string) else {
        sink.error(
            None,
            &canonical_path,
            "skill directory name is not valid UTF-8",
        );
        return;
    };
    let bundle_root = canonical_path.parent().map(Path::to_path_buf);
    let origin = SkillOrigin::file(origin_scope, canonical_path.clone());
    let built = SkillBuilder::from_file(
        canonical_path,
        bundle_root,
        DiskSkillNameRule::DirectoryMatch(dir_name),
        origin,
        None,
    );
    sink.record_build(built);
}

fn verify_regular_skill_file(
    metadata: &fs::Metadata,
    path: &Path,
    name: Option<&str>,
    sink: &mut SkillScanSink<'_>,
) -> bool {
    if !sink.allow_symlinks && metadata.file_type().is_symlink() {
        sink.error(
            name.map(str::to_string),
            path,
            "SKILL.md must not be a symbolic link",
        );
        return false;
    }
    if !metadata.is_file() {
        sink.error(
            name.map(str::to_string),
            path,
            "SKILL.md is not a regular file",
        );
        return false;
    }
    true
}
