//! Path validation, tilde expansion, symlink rejection, and boundary
//! confinement helpers for incremental JSON discovery manifests.

use std::fs;
use std::path::{Component, Path, PathBuf};

use crate::manifest::{ManifestError, ManifestSpec};

pub(crate) fn has_wildcard(raw: &str) -> bool {
    raw.contains('*') || raw.contains('?') || raw.contains('[')
}

/// Fail-closed verification that a confined root manifest file lies inside
/// `canonical_boundary` with no symbolic links on any component at or below
/// `canonical_boundary`.
///
/// Walks upward from `manifest_path` checking `symlink_metadata` BEFORE
/// checking `canonicalize == canonical_boundary`, so:
/// - mismatched canonical/uncanonical OS prefixes (such as `/var` vs
///   `/private/var` on macOS) are handled cleanly;
/// - interior symlinks inside the boundary are rejected;
/// - outside symlinks pointing into the boundary are rejected before
///   canonicalization can match the boundary;
/// - paths outside the boundary fail closed when the filesystem root is
///   reached without matching `canonical_boundary`.
pub(crate) fn verify_root_manifest_confined(
    manifest_path: &Path,
    raw_boundary: &Path,
    canonical_boundary: &Path,
) -> Result<(), ManifestError> {
    let cleaned = normalize_manifest_path_checking_popped_symlinks(manifest_path)?;
    let mut cur: Option<&Path> = Some(cleaned.as_path());
    while let Some(path) = cur {
        if path == raw_boundary || path == canonical_boundary {
            return Ok(());
        }
        let meta = fs::symlink_metadata(path).map_err(|err| {
            ManifestError::new(
                manifest_path,
                format!("failed to read discovery manifest metadata: {err}"),
            )
        })?;
        if meta.file_type().is_symlink() {
            return Err(ManifestError::new(
                manifest_path,
                format!(
                    "symbolic links are not allowed in discovery manifests (`{}`)",
                    path.display()
                ),
            ));
        }
        if fs::canonicalize(path)
            .ok()
            .is_some_and(|canon| canon == canonical_boundary)
        {
            return Ok(());
        }
        cur = path.parent();
    }
    Err(ManifestError::new(
        manifest_path,
        "discovery manifest escapes confinement root",
    ))
}

fn normalize_manifest_path_checking_popped_symlinks(
    manifest_path: &Path,
) -> Result<PathBuf, ManifestError> {
    let mut out = PathBuf::new();
    for component in manifest_path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if let Ok(meta) = fs::symlink_metadata(&out)
                    && meta.file_type().is_symlink()
                {
                    return Err(ManifestError::new(
                        manifest_path,
                        format!(
                            "symbolic links are not allowed in discovery manifests (`{}`)",
                            out.display()
                        ),
                    ));
                }
                if !out.pop() {
                    return Err(ManifestError::new(
                        manifest_path,
                        "discovery manifest escapes confinement root",
                    ));
                }
            }
            Component::Normal(seg) => out.push(seg),
            Component::RootDir | Component::Prefix(_) => out.push(component.as_os_str()),
        }
    }
    Ok(out)
}

pub(crate) struct ManifestPathRequest<'a> {
    pub(crate) raw: &'a str,
    pub(crate) manifest_dir: &'a Path,
    pub(crate) report_path: &'a Path,
    pub(crate) current_manifest: &'a Path,
    pub(crate) spec: &'a ManifestSpec,
    pub(crate) canonical_boundary: Option<&'a Path>,
    pub(crate) must_exist: bool,
    pub(crate) expect_file: bool,
}

pub(crate) fn resolve_manifest_path(
    req: ManifestPathRequest<'_>,
) -> Result<PathBuf, ManifestError> {
    let ManifestPathRequest {
        raw,
        manifest_dir,
        report_path,
        current_manifest,
        spec,
        canonical_boundary,
        must_exist,
        expect_file,
    } = req;
    if raw.is_empty() || raw.contains('\0') {
        return Err(ManifestError::in_file(
            report_path,
            current_manifest,
            "discovery manifest path must be non-empty",
        ));
    }
    if has_wildcard(raw) {
        return Err(ManifestError::in_file(
            report_path,
            current_manifest,
            format!("wildcards are not allowed in discovery manifest path `{raw}`"),
        ));
    }

    if raw.starts_with('~') {
        return resolve_tilde_path(
            raw,
            report_path,
            current_manifest,
            spec,
            canonical_boundary,
            must_exist,
            expect_file,
        );
    }

    let raw_path = Path::new(raw);
    if let Some(boundary) = canonical_boundary {
        return resolve_confined_relative_path(raw_path, boundary, &req);
    }

    if raw_path.is_absolute() {
        verify_unconfined_target(
            raw_path,
            report_path,
            current_manifest,
            must_exist,
            expect_file,
        )
    } else {
        resolve_unconfined_relative_path(
            raw_path,
            manifest_dir,
            report_path,
            current_manifest,
            must_exist,
            expect_file,
        )
    }
}

fn resolve_tilde_path(
    raw: &str,
    report_path: &Path,
    current_manifest: &Path,
    spec: &ManifestSpec,
    canonical_boundary: Option<&Path>,
    must_exist: bool,
    expect_file: bool,
) -> Result<PathBuf, ManifestError> {
    if !spec.allow_tilde || canonical_boundary.is_some() {
        return Err(ManifestError::in_file(
            report_path,
            current_manifest,
            format!("tilde expansion is not allowed in discovery manifest path `{raw}`"),
        ));
    }
    let remainder = if raw == "~" {
        ""
    } else if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\")) {
        rest
    } else {
        return Err(ManifestError::in_file(
            report_path,
            current_manifest,
            format!("unsupported tilde syntax in discovery manifest path `{raw}`"),
        ));
    };
    let home = spec.home_dir.as_deref().ok_or_else(|| {
        ManifestError::in_file(
            report_path,
            current_manifest,
            format!("home directory is unavailable for tilde expansion in `{raw}`"),
        )
    })?;
    let canonical_home = fs::canonicalize(home).map_err(|err| {
        ManifestError::in_file(
            report_path,
            current_manifest,
            format!(
                "failed to resolve home directory `{}`: {err}",
                home.display()
            ),
        )
    })?;
    if remainder.is_empty() {
        return verify_unconfined_target(
            &canonical_home,
            report_path,
            current_manifest,
            must_exist,
            expect_file,
        );
    }
    resolve_unconfined_relative_path(
        Path::new(remainder),
        &canonical_home,
        report_path,
        current_manifest,
        must_exist,
        expect_file,
    )
}

fn resolve_confined_relative_path(
    raw_path: &Path,
    canonical_boundary: &Path,
    req: &ManifestPathRequest<'_>,
) -> Result<PathBuf, ManifestError> {
    let ManifestPathRequest {
        raw,
        manifest_dir,
        report_path,
        current_manifest,
        must_exist,
        expect_file,
        ..
    } = *req;
    if raw_path.is_absolute() {
        return Err(ManifestError::in_file(
            report_path,
            current_manifest,
            format!("absolute path `{raw}` is not allowed in a confined discovery manifest"),
        ));
    }

    // Lexical confinement check before touching the filesystem: every step
    // must remain inside `canonical_boundary`.
    let mut lexical = manifest_dir.to_path_buf();
    for component in raw_path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !lexical.pop() || !lexical.starts_with(canonical_boundary) {
                    return Err(ManifestError::in_file(
                        report_path,
                        current_manifest,
                        format!("manifest path `{raw}` escapes confinement root"),
                    ));
                }
            }
            Component::Normal(seg) => lexical.push(seg),
            Component::RootDir | Component::Prefix(_) => {
                return Err(ManifestError::in_file(
                    report_path,
                    current_manifest,
                    format!(
                        "absolute path `{raw}` is not allowed in a confined discovery manifest"
                    ),
                ));
            }
        }
    }
    if !lexical.starts_with(canonical_boundary) {
        return Err(ManifestError::in_file(
            report_path,
            current_manifest,
            format!("manifest path `{raw}` escapes confinement root"),
        ));
    }

    let rel_from_boundary = lexical
        .strip_prefix(canonical_boundary)
        .map_err(|_| {
            ManifestError::in_file(
                report_path,
                current_manifest,
                format!("manifest path `{raw}` escapes confinement root"),
            )
        })?
        .to_path_buf();

    let verified = walk_no_symlinks_from_anchor(
        canonical_boundary,
        &rel_from_boundary,
        report_path,
        current_manifest,
        must_exist,
        expect_file,
    )?;

    if let Some(existing_path) = verified {
        let canonical = fs::canonicalize(&existing_path).map_err(|err| {
            ManifestError::in_file(
                report_path,
                current_manifest,
                format!("failed to resolve manifest path `{raw}`: {err}"),
            )
        })?;
        if !canonical.starts_with(canonical_boundary) {
            return Err(ManifestError::in_file(
                report_path,
                current_manifest,
                format!("manifest path `{raw}` escapes confinement root"),
            ));
        }
        Ok(canonical)
    } else {
        Ok(lexical)
    }
}

fn resolve_unconfined_relative_path(
    raw_path: &Path,
    canonical_anchor: &Path,
    report_path: &Path,
    current_manifest: &Path,
    must_exist: bool,
    expect_file: bool,
) -> Result<PathBuf, ManifestError> {
    // Walk relative components from `canonical_anchor` (which is already free
    // of OS-level symlinks such as `/var -> /private/var`), tracking
    // `missing_depth` so `nonexistent/../evil_link` resumes symlink and
    // target-type checks once `ParentDir` climbs back to an existing ancestor.
    let components: Vec<Component<'_>> = raw_path
        .components()
        .filter(|c| !matches!(c, Component::CurDir))
        .collect();

    let mut cur = canonical_anchor.to_path_buf();
    let mut missing_depth = 0usize;
    for (idx, component) in components.iter().enumerate() {
        let is_last = idx + 1 == components.len();
        match component {
            Component::ParentDir => {
                missing_depth = missing_depth.saturating_sub(1);
                cur.pop();
            }
            Component::Normal(seg) => {
                cur.push(seg);
                if missing_depth > 0 {
                    missing_depth = missing_depth.saturating_add(1);
                    continue;
                }
                match fs::symlink_metadata(&cur) {
                    Ok(meta) => {
                        if meta.file_type().is_symlink() {
                            return Err(ManifestError::in_file(
                                report_path,
                                current_manifest,
                                format!(
                                    "symbolic links are not allowed in discovery manifests (`{}`)",
                                    cur.display()
                                ),
                            ));
                        }
                        if is_last {
                            check_target_type(&meta, expect_file, report_path, current_manifest)?;
                        } else if !meta.is_dir() {
                            return Err(ManifestError::in_file(
                                report_path,
                                current_manifest,
                                format!(
                                    "manifest path component `{}` is not a directory",
                                    cur.display()
                                ),
                            ));
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                        if must_exist {
                            return Err(ManifestError::in_file(
                                report_path,
                                current_manifest,
                                format!("manifest target `{}` does not exist", cur.display()),
                            ));
                        }
                        missing_depth = 1;
                    }
                    Err(err) => {
                        return Err(ManifestError::in_file(
                            report_path,
                            current_manifest,
                            format!("failed to read metadata for `{}`: {err}", cur.display()),
                        ));
                    }
                }
            }
            Component::CurDir => {}
            Component::RootDir | Component::Prefix(_) => {
                return Err(ManifestError::in_file(
                    report_path,
                    current_manifest,
                    "unexpected absolute component in relative manifest path",
                ));
            }
        }
    }

    if missing_depth > 0 {
        return Ok(cur);
    }
    verify_unconfined_target(&cur, report_path, current_manifest, must_exist, expect_file)
}

fn walk_no_symlinks_from_anchor(
    canonical_anchor: &Path,
    rel_path: &Path,
    report_path: &Path,
    current_manifest: &Path,
    must_exist: bool,
    expect_file: bool,
) -> Result<Option<PathBuf>, ManifestError> {
    let components: Vec<&std::ffi::OsStr> = rel_path
        .components()
        .filter_map(|c| match c {
            Component::Normal(seg) => Some(seg),
            _ => None,
        })
        .collect();

    if components.is_empty() {
        let meta = fs::symlink_metadata(canonical_anchor).map_err(|err| {
            ManifestError::in_file(
                report_path,
                current_manifest,
                format!("failed to read manifest target metadata: {err}"),
            )
        })?;
        check_target_type(&meta, expect_file, report_path, current_manifest)?;
        return Ok(Some(canonical_anchor.to_path_buf()));
    }

    let mut cur = canonical_anchor.to_path_buf();
    for (idx, seg) in components.iter().enumerate() {
        cur.push(seg);
        let meta = match fs::symlink_metadata(&cur) {
            Ok(meta) => meta,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                if must_exist {
                    return Err(ManifestError::in_file(
                        report_path,
                        current_manifest,
                        format!("manifest target `{}` does not exist", cur.display()),
                    ));
                }
                return Ok(None);
            }
            Err(err) => {
                return Err(ManifestError::in_file(
                    report_path,
                    current_manifest,
                    format!("failed to read metadata for `{}`: {err}", cur.display()),
                ));
            }
        };
        if meta.file_type().is_symlink() {
            return Err(ManifestError::in_file(
                report_path,
                current_manifest,
                format!(
                    "symbolic links are not allowed in discovery manifests (`{}`)",
                    cur.display()
                ),
            ));
        }
        let is_last = idx + 1 == components.len();
        if is_last {
            check_target_type(&meta, expect_file, report_path, current_manifest)?;
        } else if !meta.is_dir() {
            return Err(ManifestError::in_file(
                report_path,
                current_manifest,
                format!(
                    "manifest path component `{}` is not a directory",
                    cur.display()
                ),
            ));
        }
    }
    Ok(Some(cur))
}

fn verify_unconfined_target(
    target: &Path,
    report_path: &Path,
    current_manifest: &Path,
    must_exist: bool,
    expect_file: bool,
) -> Result<PathBuf, ManifestError> {
    match fs::symlink_metadata(target) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(ManifestError::in_file(
                    report_path,
                    current_manifest,
                    format!(
                        "symbolic links are not allowed in discovery manifests (`{}`)",
                        target.display()
                    ),
                ));
            }
            check_target_type(&meta, expect_file, report_path, current_manifest)?;
            fs::canonicalize(target).map_err(|err| {
                ManifestError::in_file(
                    report_path,
                    current_manifest,
                    format!(
                        "failed to resolve manifest target `{}`: {err}",
                        target.display()
                    ),
                )
            })
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            if must_exist {
                Err(ManifestError::in_file(
                    report_path,
                    current_manifest,
                    format!("manifest target `{}` does not exist", target.display()),
                ))
            } else {
                Ok(target.to_path_buf())
            }
        }
        Err(err) => Err(ManifestError::in_file(
            report_path,
            current_manifest,
            format!("failed to read metadata for `{}`: {err}", target.display()),
        )),
    }
}

fn check_target_type(
    meta: &fs::Metadata,
    expect_file: bool,
    report_path: &Path,
    current_manifest: &Path,
) -> Result<(), ManifestError> {
    if expect_file {
        if !meta.is_file() {
            return Err(ManifestError::in_file(
                report_path,
                current_manifest,
                "inherited discovery manifest is not a regular file",
            ));
        }
    } else if !meta.is_dir() {
        return Err(ManifestError::in_file(
            report_path,
            current_manifest,
            "discovery manifest entry must be a directory",
        ));
    }
    Ok(())
}
