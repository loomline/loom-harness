//! Content-addressed package tree digests.
//!
//! A package digest binds a lockfile entry to the exact regular-file tree of
//! an installed package. Files are walked recursively, ordered by relative
//! UTF-8 path (using `/` separators), and hashed into one canonical manifest
//! with a domain separator so the digest is stable across runs and sensitive to
//! both paths and file contents. Symlinks and non-regular entries fail closed.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Component, Path, PathBuf};

use ring::digest::{Context, SHA256};

use crate::error::{PackageResult, config_error, invalid_request, io_error};
use crate::fsutil::{hex_encode, sha256_file_hex};

const TREE_DIGEST_DOMAIN: &[u8] = b"loom-package-tree-digest-v1\0";

/// Single-pass deterministic `sha256:<64 hex>` tree digest and per-file
/// lowercase SHA-256 hex map keyed by normalized `/`-separated relative paths.
pub fn package_tree_manifest(root: &Path) -> PackageResult<(String, BTreeMap<String, String>)> {
    let root_meta = fs::symlink_metadata(root)
        .map_err(|error| io_error("inspect package tree", root, error))?;
    if root_meta.file_type().is_symlink() || !root_meta.is_dir() {
        return Err(invalid_request(format!(
            "package root `{}` must be a plain directory",
            root.display()
        )));
    }
    let mut files: Vec<(String, PathBuf)> = Vec::new();
    collect_files(root, root, &mut files)?;
    files.sort_by(|left, right| left.0.cmp(&right.0));
    let mut context = Context::new(&SHA256);
    context.update(TREE_DIGEST_DOMAIN);
    let mut file_hashes = BTreeMap::new();
    for (relative, path) in files {
        let relative_bytes = relative.as_bytes();
        context.update(&(relative_bytes.len() as u64).to_be_bytes());
        context.update(relative_bytes);
        let content_hex = sha256_file_hex(&path)?;
        context.update(content_hex.as_bytes());
        file_hashes.insert(relative, content_hex);
    }
    let digest = context.finish();
    Ok((
        format!("sha256:{}", hex_encode(digest.as_ref())),
        file_hashes,
    ))
}

/// Deterministic `sha256:<64 hex>` digest of the regular-file tree at `root`.
pub fn package_tree_digest(root: &Path) -> PackageResult<String> {
    package_tree_manifest(root).map(|(digest, _)| digest)
}

fn collect_files(
    root: &Path,
    directory: &Path,
    files: &mut Vec<(String, PathBuf)>,
) -> PackageResult<()> {
    let entries = fs::read_dir(directory)
        .map_err(|error| io_error("read package directory", directory, error))?;
    for entry in entries {
        let entry =
            entry.map_err(|error| io_error("read package directory entry", directory, error))?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)
            .map_err(|error| io_error("inspect package entry", &path, error))?;
        let relative = path.strip_prefix(root).unwrap_or(&path);
        if meta.file_type().is_symlink() {
            return Err(invalid_request(format!(
                "package contains a symlink at `{}`",
                relative.display()
            )));
        }
        if meta.is_dir() {
            collect_files(root, &path, files)?;
        } else if meta.is_file() {
            let canonical = canonical_relative_path(relative)?;
            files.push((canonical, path));
        } else {
            return Err(invalid_request(format!(
                "package contains an unsupported file type at `{}`",
                relative.display()
            )));
        }
    }
    Ok(())
}

fn canonical_relative_path(relative: &Path) -> PackageResult<String> {
    let mut parts = Vec::new();
    for component in relative.components() {
        match component {
            Component::Normal(part) => {
                let part = part.to_str().ok_or_else(|| {
                    invalid_request(format!(
                        "package file path `{}` is not valid UTF-8",
                        relative.display()
                    ))
                })?;
                parts.push(part);
            }
            Component::CurDir => {}
            _ => {
                return Err(invalid_request(format!(
                    "package file path `{}` is not relative",
                    relative.display()
                )));
            }
        }
    }
    Ok(parts.join("/"))
}

/// Validates the canonical `sha256:<64 hex>` digest format.
pub(crate) fn validate_digest_format(digest: &str) -> PackageResult<()> {
    let Some(hex) = digest.strip_prefix("sha256:") else {
        return Err(config_error(format!(
            "invalid package digest `{digest}`: expected `sha256:<64 hex>`"
        )));
    };
    if hex.len() != 64 || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(config_error(format!(
            "invalid package digest `{digest}`: expected `sha256:<64 hex>`"
        )));
    }
    Ok(())
}
