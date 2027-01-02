//! Package source specs and materialization into a staging directory.
//!
//! Supported sources:
//! - `local:/path` or a plain path: copies a local package directory.
//! - `git+<url>[#ref]`: clones a git repository at a branch, tag, or commit
//!   (default `HEAD`) and records the resolved commit SHA.
//! - `http://...` / `https://...`: downloads a `.tar.gz` archive and verifies
//!   its SHA-256 before extracting it. Only gzip-compressed tar archives are
//!   supported; other archive or file formats are rejected.

use std::fs;
use std::io::{Cursor, Read};
use std::path::{Component, Path, PathBuf};
use std::process::Output;
use std::time::Duration;

use flate2::read::GzDecoder;
use loom_core::{ErrorKind, LoomError};
use serde::{Deserialize, Serialize};
use tokio::process::Command;

use crate::error::{
    PackageResult, config_error, internal_error, invalid_request, io_error, not_found,
};
use crate::fsutil::{absolute_path, normalize_sha256, sha256_hex, unique_sibling};
use crate::http;

/// Default timeout for each git subprocess invoked during source materialization.
pub const DEFAULT_GIT_TIMEOUT: Duration = Duration::from_secs(60);

/// Origin category recorded on a lockfile entry so updates never replace a
/// local, git, or direct archive package with an unrelated registry package.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceOrigin {
    Registry,
    Git,
    HttpArchive,
    LocalPath,
}

impl SourceOrigin {
    /// Infers the origin for legacy lockfile entries that predate
    /// `source_origin`. Only an explicit `registry:` prefix maps to
    /// [`Self::Registry`]; bare local/git/http strings stay pinned to their
    /// original source kind.
    pub fn infer_from_source(source: &str) -> Self {
        let trimmed = source.trim();
        if trimmed.starts_with("registry:") {
            Self::Registry
        } else if trimmed.starts_with("git+") {
            Self::Git
        } else if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
            Self::HttpArchive
        } else {
            Self::LocalPath
        }
    }
}

/// Where a package is materialized from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceSpec {
    Local {
        path: PathBuf,
    },
    Git {
        url: String,
        reference: Option<String>,
    },
    Http {
        url: String,
        sha256: Option<String>,
    },
}

impl SourceSpec {
    /// Parses a source spec string. Plain strings without a scheme are
    /// treated as local paths; registry references are recognized by the
    /// package manager before calling this.
    pub fn parse(input: &str) -> PackageResult<Self> {
        let spec = input.trim();
        if spec.is_empty() {
            return Err(invalid_request("package source must not be empty"));
        }
        if let Some(rest) = spec.strip_prefix("local:") {
            if rest.is_empty() {
                return Err(invalid_request(
                    "local package source path must not be empty",
                ));
            }
            return Ok(Self::Local {
                path: absolute_path(Path::new(rest)),
            });
        }
        if let Some(rest) = spec.strip_prefix("git+") {
            if rest.is_empty() {
                return Err(invalid_request("git package source URL must not be empty"));
            }
            let (url, reference) = match rest.rsplit_once('#') {
                Some((url, reference)) => {
                    if url.is_empty() {
                        return Err(invalid_request("git package source URL must not be empty"));
                    }
                    if reference.is_empty() {
                        return Err(invalid_request("git package source ref must not be empty"));
                    }
                    validate_git_ref(reference)?;
                    (url.to_string(), Some(reference.to_string()))
                }
                None => (rest.to_string(), None),
            };
            validate_git_url(&url)?;
            return Ok(Self::Git { url, reference });
        }
        if spec.starts_with("http://") || spec.starts_with("https://") {
            let (url, sha256) = parse_http_spec(spec)?;
            return Ok(Self::Http { url, sha256 });
        }
        Ok(Self::Local {
            path: absolute_path(Path::new(spec)),
        })
    }

    /// Canonical origin category for this source spec.
    pub fn origin(&self) -> SourceOrigin {
        match self {
            Self::Local { .. } => SourceOrigin::LocalPath,
            Self::Git { .. } => SourceOrigin::Git,
            Self::Http { .. } => SourceOrigin::HttpArchive,
        }
    }

    /// Canonical source string recorded in the lockfile so updates can
    /// re-resolve the same source. Local paths are absolute; http sources omit
    /// any `#sha256=` fragment because the verified digest is recorded in
    /// `resolved.archive_sha256`.
    pub fn canonical_string(&self) -> String {
        match self {
            Self::Local { path } => format!("local:{}", path.display()),
            Self::Git { url, reference } => match reference {
                Some(reference) => format!("git+{url}#{reference}"),
                None => format!("git+{url}"),
            },
            Self::Http { url, .. } => url.clone(),
        }
    }
}

fn parse_http_spec(spec: &str) -> PackageResult<(String, Option<String>)> {
    if let Some((url, fragment)) = spec.split_once('#') {
        if let Some(sha) = fragment.strip_prefix("sha256=") {
            if url.is_empty() {
                return Err(invalid_request("http package source URL must not be empty"));
            }
            let sha = normalize_sha256(sha, "http source sha256")?;
            return Ok((url.to_string(), Some(sha)));
        }
        return Err(invalid_request(format!(
            "unsupported fragment in http package source `{spec}`; only `#sha256=<hex>` is supported"
        )));
    }
    Ok((spec.to_string(), None))
}

fn validate_git_ref(reference: &str) -> PackageResult<()> {
    if reference.starts_with('-')
        || reference
            .chars()
            .any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(invalid_request(format!(
            "invalid git ref `{reference}`: refs must not start with `-` or contain whitespace"
        )));
    }
    Ok(())
}

const ALLOWED_GIT_SCHEMES: &[&str] = &["https://", "http://", "ssh://", "git://", "file://"];

fn validate_git_url(url: &str) -> PackageResult<()> {
    // URLs are argv elements passed to `git clone`; reject anything that could
    // be parsed as an option, invoke a remote helper (such as `ext::`), or
    // smuggle control characters.
    if url.is_empty()
        || url.starts_with('-')
        || url.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(invalid_request(format!(
            "invalid git package source URL `{url}`: URLs must not start with `-` or contain whitespace"
        )));
    }
    if !ALLOWED_GIT_SCHEMES
        .iter()
        .any(|scheme| url.starts_with(scheme))
    {
        return Err(invalid_request(format!(
            "invalid git package source URL `{url}`: scheme must be one of https://, http://, ssh://, git://, or file://"
        )));
    }
    Ok(())
}

/// Resolution evidence recorded in the lockfile.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedSource {
    /// Commit SHA checked out for a git source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_commit: Option<String>,
    /// Verified SHA-256 of an http archive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archive_sha256: Option<String>,
}

impl ResolvedSource {
    pub fn is_empty(&self) -> bool {
        self.git_commit.is_none() && self.archive_sha256.is_none()
    }
}

/// Result of materializing a source into a staging directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MaterializedSource {
    /// Canonical source string for the lockfile.
    pub source: String,
    /// Git commit and/or archive digest.
    pub resolved: ResolvedSource,
}

/// Materializes `spec` into `staging`, which must be an empty directory on
/// the same filesystem as the eventual install location. `archive_sha256`
/// overrides or supplies the expected digest for http archives.
pub async fn materialize(
    spec: &SourceSpec,
    staging: &Path,
    archive_sha256: Option<&str>,
) -> PackageResult<MaterializedSource> {
    materialize_with_git_timeout(spec, staging, archive_sha256, DEFAULT_GIT_TIMEOUT).await
}

/// Like [`materialize`], with an explicit per-command timeout for git sources.
pub async fn materialize_with_git_timeout(
    spec: &SourceSpec,
    staging: &Path,
    archive_sha256: Option<&str>,
    git_timeout: Duration,
) -> PackageResult<MaterializedSource> {
    match spec {
        SourceSpec::Local { path } => {
            copy_local_package(path, staging)?;
            Ok(MaterializedSource {
                source: spec.canonical_string(),
                resolved: ResolvedSource::default(),
            })
        }
        SourceSpec::Git { url, reference } => {
            let commit = clone_git(url, reference.as_deref(), staging, git_timeout).await?;
            Ok(MaterializedSource {
                source: spec.canonical_string(),
                resolved: ResolvedSource {
                    git_commit: Some(commit),
                    archive_sha256: None,
                },
            })
        }
        SourceSpec::Http { url, sha256 } => {
            let expected = resolve_archive_sha256(sha256.as_deref(), archive_sha256)?;
            let bytes = http::get_bytes(url).await?;
            let actual = sha256_hex(&bytes);
            if actual != expected {
                return Err(invalid_request(format!(
                    "archive sha256 mismatch for `{url}`: expected {expected}, got {actual}"
                )));
            }
            extract_tar_gz(&bytes, staging)?;
            Ok(MaterializedSource {
                source: spec.canonical_string(),
                resolved: ResolvedSource {
                    git_commit: None,
                    archive_sha256: Some(actual),
                },
            })
        }
    }
}

fn resolve_archive_sha256(
    spec_sha: Option<&str>,
    override_sha: Option<&str>,
) -> PackageResult<String> {
    match (spec_sha, override_sha) {
        (Some(spec), Some(override_sha)) => {
            let spec = normalize_sha256(spec, "http source sha256")?;
            let override_sha = normalize_sha256(override_sha, "expected archive sha256")?;
            if spec != override_sha {
                return Err(invalid_request(format!(
                    "conflicting archive sha256 values: source declares {spec}, caller supplied {override_sha}"
                )));
            }
            Ok(spec)
        }
        (Some(spec), None) => normalize_sha256(spec, "http source sha256"),
        (None, Some(override_sha)) => normalize_sha256(override_sha, "expected archive sha256"),
        (None, None) => Err(invalid_request(
            "http package sources require an expected archive sha256 from the registry index or install options",
        )),
    }
}

fn copy_local_package(source: &Path, staging: &Path) -> PackageResult<()> {
    let meta = fs::symlink_metadata(source).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            not_found(format!(
                "local package source `{}` does not exist",
                source.display()
            ))
        } else {
            io_error("inspect local package source", source, error)
        }
    })?;
    if meta.file_type().is_symlink() {
        return Err(invalid_request(format!(
            "local package source `{}` must not be a symlink",
            source.display()
        )));
    }
    if !meta.is_dir() {
        return Err(not_found(format!(
            "local package source `{}` is not a directory",
            source.display()
        )));
    }
    let manifest = source.join("manifest.toml");
    match fs::symlink_metadata(&manifest) {
        Ok(manifest_meta) if manifest_meta.is_file() && !manifest_meta.file_type().is_symlink() => {
        }
        Ok(_) => {
            return Err(invalid_request(format!(
                "package `{}` has a non-regular manifest.toml at its root",
                source.display()
            )));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(not_found(format!(
                "package `{}` is missing manifest.toml at its root",
                source.display()
            )));
        }
        Err(error) => return Err(io_error("inspect manifest.toml", &manifest, error)),
    }
    // Staging lives under the scope package root; a source that contains that
    // root would copy its own staging directory into itself without bound.
    let canonical_source = fs::canonicalize(source)
        .map_err(|error| io_error("resolve local package source", source, error))?;
    let canonical_staging = fs::canonicalize(staging)
        .map_err(|error| io_error("resolve staging directory", staging, error))?;
    if canonical_staging.starts_with(&canonical_source) {
        return Err(invalid_request(format!(
            "local package source `{}` contains the package staging directory; choose a source outside the package scope root",
            source.display()
        )));
    }
    copy_tree(source, staging, source)
}

fn copy_tree(from: &Path, to: &Path, root: &Path) -> PackageResult<()> {
    let entries =
        fs::read_dir(from).map_err(|error| io_error("read package directory", from, error))?;
    for entry in entries {
        let entry = entry.map_err(|error| io_error("read package directory entry", from, error))?;
        let name = entry.file_name();
        let source = entry.path();
        let relative = source.strip_prefix(root).unwrap_or(&source);
        let meta = fs::symlink_metadata(&source)
            .map_err(|error| io_error("inspect package entry", &source, error))?;
        if meta.file_type().is_symlink() {
            return Err(invalid_request(format!(
                "package `{}` contains a symlink at `{}`",
                root.display(),
                relative.display()
            )));
        }
        let destination = to.join(&name);
        if meta.is_dir() {
            fs::create_dir(&destination)
                .map_err(|error| io_error("create package directory", &destination, error))?;
            copy_tree(&source, &destination, root)?;
        } else if meta.is_file() {
            fs::copy(&source, &destination)
                .map_err(|error| io_error("copy package file", &source, error))?;
        } else {
            return Err(invalid_request(format!(
                "package `{}` contains an unsupported file type at `{}`",
                root.display(),
                relative.display()
            )));
        }
    }
    Ok(())
}

async fn clone_git(
    url: &str,
    reference: Option<&str>,
    staging: &Path,
    git_timeout: Duration,
) -> PackageResult<String> {
    validate_git_url(url)?;
    if let Some(reference) = reference {
        validate_git_ref(reference)?;
    }
    let mut clone = Command::new("git");
    clone
        .arg("-c")
        .arg("protocol.ext.allow=never")
        .arg("clone")
        .arg("--quiet")
        .arg("--")
        .arg(url)
        .arg(staging.as_os_str());
    git_stdout(
        clone,
        &format!("git clone of `{url}`"),
        ErrorKind::Upstream,
        git_timeout,
    )
    .await?;
    if let Some(reference) = reference {
        // Place `--` after `reference`: `git checkout --detach -- <ref>` rejects
        // the ref as a pathspec, while trailing `--` prevents ref/path ambiguity
        // and `validate_git_ref` blocks leading `-` option flags.
        let mut checkout = Command::new("git");
        checkout
            .arg("-C")
            .arg(staging.as_os_str())
            .arg("checkout")
            .arg("--quiet")
            .arg("--detach")
            .arg(reference)
            .arg("--");
        git_stdout(
            checkout,
            &format!("git checkout of ref `{reference}` in `{url}`"),
            ErrorKind::NotFound,
            git_timeout,
        )
        .await?;
    }
    let mut rev_parse = Command::new("git");
    rev_parse
        .arg("-C")
        .arg(staging.as_os_str())
        .arg("rev-parse")
        .arg("HEAD");
    let commit = git_stdout(
        rev_parse,
        "git rev-parse HEAD",
        ErrorKind::Internal,
        git_timeout,
    )
    .await?;
    let commit = commit.trim().to_string();
    if commit.len() < 7 || !commit.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(internal_error(format!(
            "git rev-parse HEAD returned an invalid commit id `{commit}`"
        )));
    }
    let dot_git = staging.join(".git");
    match fs::symlink_metadata(&dot_git) {
        Ok(meta) => {
            if meta.is_dir() {
                fs::remove_dir_all(&dot_git)
                    .map_err(|error| io_error("remove git metadata", &dot_git, error))?;
            } else {
                fs::remove_file(&dot_git)
                    .map_err(|error| io_error("remove git metadata", &dot_git, error))?;
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(io_error("inspect git metadata", &dot_git, error)),
    }
    Ok(commit)
}

async fn git_stdout(
    mut command: Command,
    context: &str,
    failure_kind: ErrorKind,
    timeout: Duration,
) -> PackageResult<String> {
    command.env("GIT_TERMINAL_PROMPT", "0");
    command.kill_on_drop(true);
    let output = run_git_command(command, context, timeout).await?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let message = if stderr.is_empty() {
            format!("{context} failed with status {}", output.status)
        } else {
            format!("{context} failed: {stderr}")
        };
        return Err(LoomError::new(failure_kind, message).into());
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

async fn run_git_command(
    mut command: Command,
    context: &str,
    timeout: Duration,
) -> PackageResult<Output> {
    let result = tokio::time::timeout(timeout, command.output())
        .await
        .map_err(|_| {
            LoomError::new(
                ErrorKind::Timeout,
                format!("{context} timed out after {}s", timeout.as_secs()),
            )
        })?;
    result.map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            config_error("git executable not found; git is required for git package sources")
        } else {
            internal_error(format!("failed to run git: {error}"))
        }
    })
}

/// Decompression bounds for `.tar.gz` packages so a small archive cannot
/// exhaust disk or inodes while extracting.
const MAX_ARCHIVE_ENTRIES: usize = 10_000;
const MAX_ARCHIVE_BYTES: u64 = 64 * 1024 * 1024;
/// Every entry adds a 512-byte header and up to 511 bytes of padding, plus EOF
/// blocks. The decompressed stream is capped separately so padding and metadata
/// that `tar::Entries` consumes internally still count as expansion.
const MAX_ARCHIVE_STREAM_BYTES: u64 =
    MAX_ARCHIVE_BYTES + (MAX_ARCHIVE_ENTRIES as u64) * 1024 + 2048;

fn extract_tar_gz(bytes: &[u8], destination: &Path) -> PackageResult<()> {
    let mut decoder = GzDecoder::new(Cursor::new(bytes));
    let mut tar_bytes = Vec::new();
    let mut limited = (&mut decoder).take(MAX_ARCHIVE_STREAM_BYTES + 1);
    limited
        .read_to_end(&mut tar_bytes)
        .map_err(|error| invalid_request(format!("failed to read tar.gz archive: {error}")))?;
    if tar_bytes.len() as u64 > MAX_ARCHIVE_STREAM_BYTES {
        return Err(invalid_request(format!(
            "tar.gz archive expands beyond the {MAX_ARCHIVE_BYTES} byte limit"
        )));
    }
    validate_raw_archive_bounds(&tar_bytes)?;
    let mut archive = tar::Archive::new(Cursor::new(tar_bytes.as_slice()));
    let entries = archive
        .entries()
        .map_err(|error| invalid_request(format!("failed to read tar.gz archive: {error}")))?;
    let mut entry_count = 0usize;
    let mut total_bytes: u64 = 0;
    for entry in entries {
        entry_count += 1;
        if entry_count > MAX_ARCHIVE_ENTRIES {
            return Err(invalid_request(format!(
                "tar.gz archive has more than {MAX_ARCHIVE_ENTRIES} entries"
            )));
        }
        let mut entry = entry.map_err(|error| {
            invalid_request(format!("failed to read tar.gz archive entry: {error}"))
        })?;
        let path = entry
            .path()
            .map_err(|error| invalid_request(format!("invalid archive entry path: {error}")))?;
        let entry_type = entry.header().entry_type();
        let relative = validate_archive_path(&path)?;
        let Some(relative) = relative else {
            if entry_type.is_dir() {
                continue;
            }
            return Err(invalid_request(format!(
                "unsafe archive entry `{}`: path does not name a file",
                path.display()
            )));
        };
        if entry_type.is_symlink() {
            return Err(invalid_request(format!(
                "unsafe archive entry `{}`: symlinks are not allowed",
                path.display()
            )));
        }
        if entry_type.is_hard_link() {
            return Err(invalid_request(format!(
                "unsafe archive entry `{}`: hardlinks are not allowed",
                path.display()
            )));
        }
        let out_path = destination.join(&relative);
        if entry_type.is_dir() {
            fs::create_dir_all(&out_path)
                .map_err(|error| io_error("create archive directory", &out_path, error))?;
        } else if entry_type.is_file() {
            let declared = entry.size();
            if total_bytes.saturating_add(declared) > MAX_ARCHIVE_BYTES {
                return Err(invalid_request(format!(
                    "tar.gz archive expands beyond the {MAX_ARCHIVE_BYTES} byte limit"
                )));
            }
            if let Some(parent) = out_path.parent() {
                fs::create_dir_all(parent)
                    .map_err(|error| io_error("create archive directory", parent, error))?;
            }
            #[cfg(unix)]
            let header_mode = entry.header().mode().ok();
            let mut file = fs::File::create(&out_path)
                .map_err(|error| io_error("create extracted file", &out_path, error))?;
            let remaining = MAX_ARCHIVE_BYTES.saturating_sub(total_bytes);
            let mut limited = (&mut entry).take(remaining + 1);
            let written = std::io::copy(&mut limited, &mut file)
                .map_err(|error| io_error("extract archive entry", &out_path, error))?;
            if written > remaining {
                return Err(invalid_request(format!(
                    "tar.gz archive expands beyond the {MAX_ARCHIVE_BYTES} byte limit"
                )));
            }
            #[cfg(unix)]
            if let Some(mode) = header_mode {
                let exec_bits = mode & 0o111;
                if exec_bits != 0 {
                    use std::os::unix::fs::PermissionsExt;
                    file.set_permissions(fs::Permissions::from_mode(0o644 | exec_bits))
                        .map_err(|error| {
                            io_error("set extracted file permissions", &out_path, error)
                        })?;
                }
            }
            total_bytes += written;
        } else {
            return Err(invalid_request(format!(
                "unsafe archive entry `{}`: unsupported entry type",
                path.display()
            )));
        }
    }
    strip_single_wrapper_dir(destination)?;
    Ok(())
}

/// Strips one common top-level wrapper directory (for example GitHub release
/// tarballs) when `manifest.toml` is absent at root and present directly
/// inside that sole directory.
fn strip_single_wrapper_dir(destination: &Path) -> PackageResult<()> {
    if fs::symlink_metadata(destination.join("manifest.toml")).is_ok() {
        return Ok(());
    }
    let mut entries = fs::read_dir(destination)
        .map_err(|error| io_error("read extracted archive root", destination, error))?;
    let Some(first) = entries.next() else {
        return Ok(());
    };
    let first =
        first.map_err(|error| io_error("read extracted archive entry", destination, error))?;
    if entries.next().is_some() {
        return Ok(());
    }
    let wrapper = first.path();
    let meta = fs::symlink_metadata(&wrapper)
        .map_err(|error| io_error("inspect extracted wrapper directory", &wrapper, error))?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Ok(());
    }
    let nested_manifest = wrapper.join("manifest.toml");
    let Ok(nested_meta) = fs::symlink_metadata(&nested_manifest) else {
        return Ok(());
    };
    if nested_meta.file_type().is_symlink() || !nested_meta.is_file() {
        return Ok(());
    }
    let temp_wrapper = unique_sibling(destination, "unwrap")?;
    fs::rename(&wrapper, &temp_wrapper)
        .map_err(|error| io_error("stage wrapper directory", &wrapper, error))?;
    let inner_entries = fs::read_dir(&temp_wrapper)
        .map_err(|error| io_error("read wrapper directory", &temp_wrapper, error))?;
    for entry in inner_entries {
        let entry = entry
            .map_err(|error| io_error("read wrapper directory entry", &temp_wrapper, error))?;
        let from = entry.path();
        let to = destination.join(entry.file_name());
        fs::rename(&from, &to).map_err(|error| io_error("hoist archive entry", &to, error))?;
    }
    fs::remove_dir(&temp_wrapper)
        .map_err(|error| io_error("remove wrapper directory", &temp_wrapper, error))?;
    Ok(())
}

/// `tar::Entries` swallows GNU longname/longlink and PAX extension headers
/// while assembling the next member, so the regular loop never sees them. Count
/// and cap every raw entry (including extension headers and their payload)
/// before extraction so those headers cannot bypass the archive bounds.
fn validate_raw_archive_bounds(tar_bytes: &[u8]) -> PackageResult<()> {
    let mut archive = tar::Archive::new(Cursor::new(tar_bytes));
    let entries = archive
        .entries()
        .map(|entries| entries.raw(true))
        .map_err(|error| invalid_request(format!("failed to read tar.gz archive: {error}")))?;
    let mut entry_count = 0usize;
    let mut total_bytes: u64 = 0;
    for entry in entries {
        entry_count += 1;
        if entry_count > MAX_ARCHIVE_ENTRIES {
            return Err(invalid_request(format!(
                "tar.gz archive has more than {MAX_ARCHIVE_ENTRIES} entries"
            )));
        }
        let entry = entry.map_err(|error| {
            invalid_request(format!("failed to read tar.gz archive entry: {error}"))
        })?;
        let size = entry.size();
        if total_bytes.saturating_add(size) > MAX_ARCHIVE_BYTES {
            return Err(invalid_request(format!(
                "tar.gz archive expands beyond the {MAX_ARCHIVE_BYTES} byte limit"
            )));
        }
        total_bytes += size;
    }
    Ok(())
}

/// Rejects absolute paths, `..`, and Windows prefixes; returns `None` for a
/// `.`-only directory entry.
fn validate_archive_path(path: &Path) -> PackageResult<Option<PathBuf>> {
    let mut clean = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(part) => clean.push(part),
            Component::ParentDir => {
                return Err(invalid_request(format!(
                    "unsafe archive entry `{}`: `..` is not allowed",
                    path.display()
                )));
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(invalid_request(format!(
                    "unsafe archive entry `{}`: absolute paths are not allowed",
                    path.display()
                )));
            }
        }
    }
    if clean.as_os_str().is_empty() {
        Ok(None)
    } else {
        Ok(Some(clean))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::time::{SystemTime, UNIX_EPOCH};

    use crate::fsutil::StagingDir;

    struct ZeroReader(u64);

    impl Read for ZeroReader {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let take = buf.len().min(self.0 as usize);
            buf[..take].fill(0);
            self.0 -= take as u64;
            Ok(take)
        }
    }

    fn gzip(tar_bytes: &[u8]) -> Vec<u8> {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        encoder.write_all(tar_bytes).unwrap();
        encoder.finish().unwrap()
    }

    fn tar_with_entries(count: usize) -> Vec<u8> {
        let mut builder = tar::Builder::new(Vec::new());
        for i in 0..count {
            let mut header = tar::Header::new_gnu();
            header.set_size(1);
            header.set_mode(0o644);
            header.set_entry_type(tar::EntryType::Regular);
            header.set_path(format!("f{i}")).unwrap();
            header.set_cksum();
            builder.append(&header, b"x".as_slice()).unwrap();
        }
        gzip(&builder.into_inner().unwrap())
    }

    fn tar_with_single_file(size: u64) -> Vec<u8> {
        let mut builder = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_gnu();
        header.set_size(size);
        header.set_mode(0o644);
        header.set_entry_type(tar::EntryType::Regular);
        header.set_path("big.bin").unwrap();
        header.set_cksum();
        builder.append(&header, ZeroReader(size)).unwrap();
        gzip(&builder.into_inner().unwrap())
    }

    fn tar_with_oversized_extension_header(payload: u64) -> Vec<u8> {
        let mut extension = tar::Header::new_gnu();
        extension.set_size(payload);
        extension.set_mode(0o644);
        extension.set_entry_type(tar::EntryType::GNULongName);
        extension.set_path("extension").unwrap();
        extension.set_cksum();
        let mut file = tar::Header::new_gnu();
        file.set_size(2);
        file.set_mode(0o644);
        file.set_entry_type(tar::EntryType::Regular);
        file.set_path("ok.txt").unwrap();
        file.set_cksum();
        let padding = (512 - payload % 512) % 512;
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        encoder.write_all(extension.as_bytes()).unwrap();
        std::io::copy(&mut ZeroReader(payload), &mut encoder).unwrap();
        encoder.write_all(&vec![0u8; padding as usize]).unwrap();
        encoder.write_all(file.as_bytes()).unwrap();
        encoder.write_all(b"hi").unwrap();
        encoder.write_all(&vec![0u8; 512 + 1024 - 2]).unwrap();
        encoder.finish().unwrap()
    }

    fn tar_with_extension_header_per_directory(count: usize) -> Vec<u8> {
        let mut builder = tar::Builder::new(Vec::new());
        for i in 0..count {
            let name = format!("d{i}");
            let mut extension = tar::Header::new_gnu();
            extension.set_size(name.len() as u64);
            extension.set_mode(0o644);
            extension.set_entry_type(tar::EntryType::GNULongName);
            extension.set_path("extension").unwrap();
            extension.set_cksum();
            builder.append(&extension, name.as_bytes()).unwrap();
            let mut directory = tar::Header::new_gnu();
            directory.set_size(0);
            directory.set_mode(0o755);
            directory.set_entry_type(tar::EntryType::Directory);
            directory.set_path(&name).unwrap();
            directory.set_cksum();
            builder.append(&directory, &[][..]).unwrap();
        }
        gzip(&builder.into_inner().unwrap())
    }

    fn temp_parent() -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "loom-package-archive-bounds-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn archive_extension_header_payload_is_bounded_and_staging_is_cleaned() {
        let parent = temp_parent();
        let staging = StagingDir::new_in(&parent).unwrap();
        let staging_path = staging.path().to_path_buf();
        let archive = tar_with_oversized_extension_header(MAX_ARCHIVE_BYTES + 1);
        let error = extract_tar_gz(&archive, staging.path()).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidRequest, "{error:?}");
        assert!(error.to_string().contains("expands beyond"), "{error:?}");
        drop(staging);
        assert!(!staging_path.exists(), "failed staging dir must be removed");
        let _ = fs::remove_dir_all(&parent);
    }

    #[test]
    fn archive_extension_headers_count_toward_entry_limit() {
        let parent = temp_parent();
        let staging = StagingDir::new_in(&parent).unwrap();
        let staging_path = staging.path().to_path_buf();
        let archive = tar_with_extension_header_per_directory(MAX_ARCHIVE_ENTRIES / 2 + 1);
        let error = extract_tar_gz(&archive, staging.path()).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidRequest, "{error:?}");
        assert!(error.to_string().contains("entries"), "{error:?}");
        drop(staging);
        assert!(!staging_path.exists(), "failed staging dir must be removed");
        let _ = fs::remove_dir_all(&parent);
    }

    #[test]
    fn archive_entry_count_is_bounded_and_staging_is_cleaned() {
        let parent = temp_parent();
        let staging = StagingDir::new_in(&parent).unwrap();
        let staging_path = staging.path().to_path_buf();
        let archive = tar_with_entries(MAX_ARCHIVE_ENTRIES + 1);
        let error = extract_tar_gz(&archive, staging.path()).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidRequest, "{error:?}");
        drop(staging);
        assert!(!staging_path.exists(), "failed staging dir must be removed");
        let _ = fs::remove_dir_all(&parent);
    }

    #[test]
    fn archive_expanded_size_is_bounded_and_staging_is_cleaned() {
        let parent = temp_parent();
        let staging = StagingDir::new_in(&parent).unwrap();
        let staging_path = staging.path().to_path_buf();
        let archive = tar_with_single_file(MAX_ARCHIVE_BYTES + 1);
        let error = extract_tar_gz(&archive, staging.path()).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidRequest, "{error:?}");
        drop(staging);
        assert!(!staging_path.exists(), "failed staging dir must be removed");
        let _ = fs::remove_dir_all(&parent);
    }

    #[test]
    fn git_url_allowlist_accepts_safe_schemes_and_rejects_ext_and_unknown_schemes() {
        for allowed in [
            "https://example.invalid/repo.git",
            "http://example.invalid/repo.git",
            "ssh://git@example.invalid/repo.git",
            "git://example.invalid/repo.git",
            "file:///tmp/repo.git",
        ] {
            assert!(
                validate_git_url(allowed).is_ok(),
                "expected allowed git URL: {allowed}"
            );
        }
        for rejected in [
            "ext::/bin/sh -c id",
            "ext::sh -c touch% /tmp/pwn",
            "ftp://example.invalid/repo.git",
            "git::https://example.invalid/repo.git",
            "git@example.invalid:org/repo.git",
            "/tmp/bare/path",
            "--upload-pack=sh",
        ] {
            let err = validate_git_url(rejected).unwrap_err();
            assert_eq!(err.kind(), ErrorKind::InvalidRequest, "{rejected}: {err:?}");
        }
    }

    #[tokio::test]
    async fn clone_git_rejects_ext_remote_helper_even_when_bypassing_parse() {
        let parent = temp_parent();
        let staging = StagingDir::new_in(&parent).unwrap();
        let spec = SourceSpec::Git {
            url: "ext::/bin/sh -c id".to_string(),
            reference: None,
        };
        let err = materialize(&spec, staging.path(), None).await.unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidRequest, "{err:?}");
        drop(staging);
        let _ = fs::remove_dir_all(&parent);
    }
}
