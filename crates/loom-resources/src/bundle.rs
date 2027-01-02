//! Bounded Level 3 bundle resource manifest rendering for directory-backed and
//! inline virtual-resource skills.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::Read;
use std::path::Path;

use loom_core::{ErrorKind, LoomError};

use crate::fs_util::open_regular_nofollow;
use crate::model::{FileIntegrity, Skill, SkillBodySource};

/// Default maximum rendered byte size for a skill's Level 3 bundle manifest
/// (4 KiB).
pub const DEFAULT_SKILL_BUNDLE_MAX_BYTES: usize = 4 * 1024;

/// Default maximum directory depth relative to `bundle_root`.
pub const DEFAULT_SKILL_BUNDLE_MAX_DEPTH: usize = 4;

/// Default maximum number of bundle entries listed before emitting an omission
/// count line.
pub const DEFAULT_SKILL_BUNDLE_MAX_ENTRIES: usize = 256;

/// Allowed top-level subdirectories scanned under a skill's `bundle_root`.
pub const ALLOWED_BUNDLE_SUBDIRS: &[&str] =
    &["references", "scripts", "assets", "examples", "resources"];

/// Configuration controlling bounded Level 3 bundle manifest discovery and
/// rendering.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BundleManifestOptions {
    pub max_bytes: usize,
    pub max_depth: usize,
    pub max_entries: usize,
}

impl Default for BundleManifestOptions {
    fn default() -> Self {
        Self {
            max_bytes: DEFAULT_SKILL_BUNDLE_MAX_BYTES,
            max_depth: DEFAULT_SKILL_BUNDLE_MAX_DEPTH,
            max_entries: DEFAULT_SKILL_BUNDLE_MAX_ENTRIES,
        }
    }
}

impl BundleManifestOptions {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_max_bytes(mut self, max_bytes: usize) -> Self {
        self.max_bytes = max_bytes;
        self
    }

    pub fn with_max_depth(mut self, max_depth: usize) -> Self {
        self.max_depth = max_depth;
        self
    }

    pub fn with_max_entries(mut self, max_entries: usize) -> Self {
        self.max_entries = max_entries;
        self
    }
}

/// Rendered Level 3 bundle manifest with deterministic entry counts and any
/// non-fatal traversal warnings (such as skipped symlinks).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BundleManifestRender {
    pub body: String,
    pub included_entries: usize,
    pub omitted_entries: usize,
    pub warnings: Vec<String>,
}

/// Build the bounded Level 3 bundle manifest for `skill`.
///
/// - Directory-backed skills (`SkillBodySource::File { bundle_root: Some(..), .. }`)
///   scan only [`ALLOWED_BUNDLE_SUBDIRS`] up to `opts.max_depth` relative to
///   `bundle_root`, skipping symlinks with warnings and enforcing canonical
///   confinement. When `FileIntegrity::bundle_files` is present, every
///   discovered bundle file is verified against its expected SHA-256 and
///   missing expected bundle files fail closed.
/// - Inline skills with non-empty `virtual_resources` render sorted virtual
///   resource keys under the same caps without fabricating a filesystem path.
/// - Bare `.md` skills (`bundle_root: None`), empty inline skills, and custom
///   providers return `Ok(None)`.
pub fn build_bundle_manifest(
    skill: &Skill,
    opts: &BundleManifestOptions,
) -> Result<Option<BundleManifestRender>, LoomError> {
    match &skill.body_source {
        SkillBodySource::File {
            bundle_root: Some(root),
            integrity,
            ..
        } => build_directory_bundle_manifest(&skill.name, root, integrity.as_ref(), opts),
        SkillBodySource::Inline {
            virtual_resources, ..
        } => {
            if virtual_resources.is_empty() {
                return Ok(None);
            }
            let keys: Vec<String> = virtual_resources.keys().cloned().collect();
            Ok(Some(format_manifest_entries(
                &keys,
                opts.max_entries,
                opts.max_bytes,
                Vec::new(),
            )))
        }
        SkillBodySource::File {
            bundle_root: None, ..
        }
        | SkillBodySource::Custom(_) => Ok(None),
    }
}

fn build_directory_bundle_manifest(
    skill_name: &str,
    root: &Path,
    integrity: Option<&FileIntegrity>,
    opts: &BundleManifestOptions,
) -> Result<Option<BundleManifestRender>, LoomError> {
    let root_meta = fs::symlink_metadata(root).map_err(|err| {
        LoomError::new(
            ErrorKind::Internal,
            format!(
                "skill `{skill_name}` bundle directory {} is unavailable: {err}",
                root.display()
            ),
        )
    })?;
    if root_meta.file_type().is_symlink() {
        return Err(LoomError::new(
            ErrorKind::Config,
            format!(
                "skill `{skill_name}` bundle directory {} is a symbolic link",
                root.display()
            ),
        ));
    }
    if !root_meta.is_dir() {
        return Err(LoomError::new(
            ErrorKind::Config,
            format!(
                "skill `{skill_name}` bundle directory {} is not a directory",
                root.display()
            ),
        ));
    }
    let canonical_root = fs::canonicalize(root).map_err(|err| {
        LoomError::new(
            ErrorKind::Internal,
            format!(
                "failed to resolve skill `{skill_name}` bundle directory {}: {err}",
                root.display()
            ),
        )
    })?;
    if canonical_root != root {
        return Err(LoomError::new(
            ErrorKind::Config,
            format!(
                "skill `{skill_name}` bundle directory {} resolved to unexpected canonical path {} (possible ancestor symbolic link swap)",
                root.display(),
                canonical_root.display()
            ),
        ));
    }

    let expected_bundle = integrity.and_then(|info| info.bundle_files.as_ref());
    let mut discovered: Vec<String> = Vec::new();
    let mut verified_files: HashSet<String> = HashSet::new();
    let mut warnings: Vec<String> = Vec::new();

    if opts.max_depth >= 1 || expected_bundle.is_some() {
        let mut walk_ctx = BundleWalkContext {
            skill_name,
            max_depth: opts.max_depth,
            canonical_root: &canonical_root,
            expected_bundle,
            discovered: &mut discovered,
            verified_files: &mut verified_files,
            warnings: &mut warnings,
        };
        for &subdir in ALLOWED_BUNDLE_SUBDIRS {
            let subdir_path = root.join(subdir);
            let meta = match fs::symlink_metadata(&subdir_path) {
                Ok(meta) => meta,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                Err(err) => {
                    return Err(LoomError::new(
                        ErrorKind::Internal,
                        format!(
                            "failed to inspect bundle subdirectory {}: {err}",
                            subdir_path.display()
                        ),
                    ));
                }
            };
            if meta.file_type().is_symlink() {
                if expected_bundle.is_some() {
                    return Err(LoomError::new(
                        ErrorKind::Config,
                        format!(
                            "integrity check failed for skill `{skill_name}`: bundle subdirectory `{subdir}` is a symbolic link"
                        ),
                    ));
                }
                walk_ctx.warnings.push(format!(
                    "skipped symlinked bundle subdirectory `{subdir}` in skill `{skill_name}`"
                ));
                continue;
            }
            if !meta.is_dir() {
                continue;
            }
            verify_confined(skill_name, &subdir_path, &canonical_root)?;
            if opts.max_depth >= 2 || expected_bundle.is_some() {
                walk_bundle_dir(&mut walk_ctx, &subdir_path, subdir, 1)?;
            }
        }
    }

    if let Some(expected_map) = expected_bundle {
        verify_no_missing_expected_bundle_files(skill_name, expected_map, &verified_files)?;
    }

    if discovered.is_empty() {
        if warnings.is_empty() {
            return Ok(None);
        }
        return Ok(Some(BundleManifestRender {
            body: String::new(),
            included_entries: 0,
            omitted_entries: 0,
            warnings,
        }));
    }

    discovered.sort();
    Ok(Some(format_manifest_entries(
        &discovered,
        opts.max_entries,
        opts.max_bytes,
        warnings,
    )))
}

struct BundleWalkContext<'a> {
    skill_name: &'a str,
    max_depth: usize,
    canonical_root: &'a Path,
    expected_bundle: Option<&'a BTreeMap<String, String>>,
    discovered: &'a mut Vec<String>,
    verified_files: &'a mut HashSet<String>,
    warnings: &'a mut Vec<String>,
}

fn walk_bundle_dir(
    ctx: &mut BundleWalkContext<'_>,
    dir_path: &Path,
    rel_prefix: &str,
    current_depth: usize,
) -> Result<(), LoomError> {
    let read_dir = fs::read_dir(dir_path).map_err(|err| {
        LoomError::new(
            ErrorKind::Internal,
            format!(
                "failed to read bundle directory {} for skill `{}`: {err}",
                dir_path.display(),
                ctx.skill_name
            ),
        )
    })?;

    let mut entries = Vec::new();
    for entry in read_dir {
        let entry = entry.map_err(|err| {
            LoomError::new(
                ErrorKind::Internal,
                format!(
                    "failed to read bundle directory entry in {} for skill `{}`: {err}",
                    dir_path.display(),
                    ctx.skill_name
                ),
            )
        })?;
        entries.push((entry.file_name(), entry.path()));
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));

    let next_depth = current_depth + 1;
    for (file_name, entry_path) in entries {
        let Some(name_str) = file_name.to_str() else {
            if ctx.expected_bundle.is_some() {
                return Err(LoomError::new(
                    ErrorKind::Config,
                    format!(
                        "integrity check failed for skill `{}`: non-UTF-8 bundle entry in `{rel_prefix}`",
                        ctx.skill_name
                    ),
                ));
            }
            ctx.warnings.push(format!(
                "skipped non-UTF-8 bundle entry in `{rel_prefix}` for skill `{}`",
                ctx.skill_name
            ));
            continue;
        };
        let rel_path = format!("{rel_prefix}/{name_str}");
        let meta = fs::symlink_metadata(&entry_path).map_err(|err| {
            LoomError::new(
                ErrorKind::Internal,
                format!(
                    "failed to read metadata for bundle entry {} in skill `{}`: {err}",
                    entry_path.display(),
                    ctx.skill_name
                ),
            )
        })?;
        if meta.file_type().is_symlink() {
            if ctx.expected_bundle.is_some() {
                return Err(LoomError::new(
                    ErrorKind::Config,
                    format!(
                        "integrity check failed for skill `{}`: bundle entry `{rel_path}` is a symbolic link",
                        ctx.skill_name
                    ),
                ));
            }
            ctx.warnings.push(format!(
                "skipped symlinked bundle entry `{rel_path}` in skill `{}`",
                ctx.skill_name
            ));
            continue;
        }
        verify_confined(ctx.skill_name, &entry_path, ctx.canonical_root)?;

        if meta.is_dir() {
            if next_depth < ctx.max_depth || ctx.expected_bundle.is_some() {
                walk_bundle_dir(ctx, &entry_path, &rel_path, next_depth)?;
            }
        } else if meta.is_file() {
            if let Some(expected_map) = ctx.expected_bundle {
                verify_bundle_file_integrity(ctx.skill_name, &entry_path, &rel_path, expected_map)?;
                ctx.verified_files.insert(rel_path.clone());
            }
            if next_depth <= ctx.max_depth {
                ctx.discovered.push(rel_path);
            }
        }
    }

    Ok(())
}

fn verify_confined(skill_name: &str, path: &Path, canonical_root: &Path) -> Result<(), LoomError> {
    let canonical = fs::canonicalize(path).map_err(|err| {
        LoomError::new(
            ErrorKind::Internal,
            format!(
                "failed to resolve bundle path {} for skill `{skill_name}`: {err}",
                path.display()
            ),
        )
    })?;
    if !canonical.starts_with(canonical_root) {
        return Err(LoomError::new(
            ErrorKind::Config,
            format!(
                "bundle path {} escapes skill `{skill_name}` directory {}",
                path.display(),
                canonical_root.display()
            ),
        ));
    }
    Ok(())
}

fn verify_bundle_file_integrity(
    skill_name: &str,
    path: &Path,
    rel_path: &str,
    expected_map: &BTreeMap<String, String>,
) -> Result<(), LoomError> {
    let Some(expected_sha) = expected_map.get(rel_path) else {
        return Err(LoomError::new(
            ErrorKind::Config,
            format!(
                "integrity check failed for skill `{skill_name}`: unexpected bundle file `{rel_path}` is not present in verified manifest"
            ),
        ));
    };
    let actual_sha = stream_file_sha256(path).map_err(|err| {
        LoomError::new(
            ErrorKind::Internal,
            format!("failed to hash bundle file `{rel_path}` for skill `{skill_name}`: {err}"),
        )
    })?;
    if actual_sha != *expected_sha {
        return Err(LoomError::new(
            ErrorKind::Config,
            format!(
                "integrity check failed for skill `{skill_name}` bundle file `{rel_path}`: expected sha256:{expected_sha}, got sha256:{actual_sha}"
            ),
        ));
    }
    Ok(())
}

fn verify_no_missing_expected_bundle_files(
    skill_name: &str,
    expected_map: &BTreeMap<String, String>,
    verified_files: &HashSet<String>,
) -> Result<(), LoomError> {
    for expected_rel in expected_map.keys() {
        let Some((top, _)) = expected_rel.split_once('/') else {
            continue;
        };
        if !ALLOWED_BUNDLE_SUBDIRS.contains(&top) {
            continue;
        }
        if !verified_files.contains(expected_rel.as_str()) {
            return Err(LoomError::new(
                ErrorKind::Config,
                format!(
                    "integrity check failed for skill `{skill_name}`: expected bundle file `{expected_rel}` is missing or replaced"
                ),
            ));
        }
    }
    Ok(())
}

fn stream_file_sha256(path: &Path) -> std::io::Result<String> {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut file = open_regular_nofollow(path)?;
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    let mut buf = [0u8; 8192];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        ctx.update(&buf[..n]);
    }
    let digest = ctx.finish();
    let mut out = String::with_capacity(digest.as_ref().len() * 2);
    for &byte in digest.as_ref() {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    Ok(out)
}

fn omission_line(omitted: usize) -> String {
    format!(
        "... (+{omitted} more bundle {} omitted)",
        if omitted == 1 { "entry" } else { "entries" }
    )
}

fn format_manifest_entries(
    entries: &[String],
    max_entries: usize,
    max_bytes: usize,
    warnings: Vec<String>,
) -> BundleManifestRender {
    let total = entries.len();
    let cap = total.min(max_entries);

    // Precompute exact cumulative byte lengths of `"- e0\n- e1\n..."` so we
    // can pick the largest `k <= cap` whose total rendered size (including any
    // omission line) fits strictly within `max_bytes`.
    let mut prefix_lens = Vec::with_capacity(cap + 1);
    prefix_lens.push(0usize);
    for (idx, entry) in entries.iter().take(cap).enumerate() {
        let prev = prefix_lens[idx];
        let sep = usize::from(idx > 0);
        prefix_lens.push(prev + sep + 2 + entry.len());
    }

    for k in (0..=cap).rev() {
        let omitted = total - k;
        let footer = (omitted > 0).then(|| omission_line(omitted));
        let rendered_len = match (k, footer.as_ref()) {
            (0, None) => 0,
            (0, Some(f)) => f.len(),
            (_, None) => prefix_lens[k],
            (_, Some(f)) => prefix_lens[k] + 1 + f.len(),
        };
        if rendered_len <= max_bytes {
            let mut body = String::with_capacity(rendered_len);
            for (idx, entry) in entries.iter().take(k).enumerate() {
                if idx > 0 {
                    body.push('\n');
                }
                body.push_str("- ");
                body.push_str(entry);
            }
            if let Some(footer_line) = footer {
                if !body.is_empty() {
                    body.push('\n');
                }
                body.push_str(&footer_line);
            }
            return BundleManifestRender {
                body,
                included_entries: k,
                omitted_entries: omitted,
                warnings,
            };
        }
    }

    // Even the omission notice alone did not fit within `max_bytes`; emit an
    // empty manifest body so the hard byte cap is never exceeded.
    BundleManifestRender {
        body: String::new(),
        included_entries: 0,
        omitted_entries: total,
        warnings,
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;

    #[test]
    fn stream_file_sha256_rejects_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target.txt");
        std::fs::write(&target, "payload").unwrap();
        let link = dir.path().join("link.txt");
        symlink(&target, &link).unwrap();

        let err = stream_file_sha256(&link).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::ELOOP), "{err:?}");
    }
}
