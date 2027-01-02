//! Hardened on-demand skill body reading, code-span-aware argument expansion,
//! and UTF-8-safe byte paging.

use std::fs;
use std::io::Read;
use std::path::{Component, Path};

use async_trait::async_trait;
use loom_core::{ErrorKind, LoomError};

use crate::builder::{
    DiskSkillNameRule, MAX_SKILL_FRONTMATTER_BYTES, sha256_hex, validate_yaml_frontmatter,
};
use crate::frontmatter::{
    ParsedFrontmatter, normalize_body, parse_yaml_mapping, strip_line_ending,
};
use crate::fs_util::{is_symlink_open_error, open_regular_nofollow};
use crate::model::{FileIntegrity, Skill, SkillBodySource};

/// Default single-page cap for expanded skill bodies returned by
/// [`crate::SkillTool`] (24,000 bytes).
pub const DEFAULT_SKILL_BODY_MAX_BYTES: usize = 24_000;

/// Default hard file read cap for on-demand `SKILL.md` reads (1 MiB) so
/// oversized files cannot cause unbounded memory allocation.
pub const DEFAULT_MAX_SKILL_FILE_BYTES: usize = 1024 * 1024;

/// Strategy trait for reading and verifying a skill's raw markdown body.
/// Secondary hosts may supply a custom implementation to [`crate::SkillTool`]
/// when custom verification or remote fetching policy is required.
#[async_trait]
pub trait SkillBodyReader: Send + Sync {
    async fn read_verified_body(&self, skill: &Skill) -> Result<String, LoomError>;
}

/// Default hardened on-demand body reader enforcing symlink rejection,
/// canonical confinement, bounded file reads, optional SHA-256 integrity
/// checks, and frontmatter digest staleness verification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VerifiedSkillBodyReader {
    max_file_bytes: usize,
}

impl Default for VerifiedSkillBodyReader {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_SKILL_FILE_BYTES)
    }
}

impl VerifiedSkillBodyReader {
    pub fn new(max_file_bytes: usize) -> Self {
        Self { max_file_bytes }
    }

    pub fn max_file_bytes(&self) -> usize {
        self.max_file_bytes
    }
}

#[async_trait]
impl SkillBodyReader for VerifiedSkillBodyReader {
    async fn read_verified_body(&self, skill: &Skill) -> Result<String, LoomError> {
        read_verified_skill_body(skill, self.max_file_bytes).await
    }
}

/// Read and verify a skill's markdown body synchronously.
///
/// For file-backed skills, this verifies symlink rejection, confinement inside
/// `bundle_root` (when present), bounded file size (`<= max_file_bytes`),
/// optional `FileIntegrity::file_sha256`, bounded frontmatter parsing, and
/// `frontmatter_digest` staleness against the snapshot.
pub fn read_verified_skill_body_sync(
    skill: &Skill,
    max_file_bytes: usize,
) -> Result<String, LoomError> {
    match &skill.body_source {
        SkillBodySource::File {
            skill_md,
            bundle_root,
            frontmatter_digest,
            integrity,
        } => read_verified_file_body(
            &skill.name,
            skill_md,
            bundle_root.as_deref(),
            frontmatter_digest,
            integrity.as_ref(),
            max_file_bytes,
        ),
        SkillBodySource::Inline { body, .. } => Ok(body.clone()),
        SkillBodySource::Custom(_) => Err(LoomError::new(
            ErrorKind::InvalidRequest,
            format!(
                "skill `{}` uses an async custom body provider; use read_body().await",
                skill.name
            ),
        )),
    }
}

/// Read and verify a skill's markdown body asynchronously, supporting file,
/// inline, and [`SkillBodySource::Custom`] providers.
pub async fn read_verified_skill_body(
    skill: &Skill,
    max_file_bytes: usize,
) -> Result<String, LoomError> {
    match &skill.body_source {
        SkillBodySource::Custom(provider) => provider.read_body().await,
        SkillBodySource::File { .. } | SkillBodySource::Inline { .. } => {
            read_verified_skill_body_sync(skill, max_file_bytes)
        }
    }
}

fn read_verified_file_body(
    skill_name: &str,
    skill_md: &Path,
    bundle_root: Option<&Path>,
    expected_frontmatter_digest: &str,
    integrity: Option<&FileIntegrity>,
    max_file_bytes: usize,
) -> Result<String, LoomError> {
    let meta = verify_skill_file_path(skill_name, skill_md, bundle_root)?;

    if meta.len() > max_file_bytes as u64 {
        return Err(LoomError::new(
            ErrorKind::Config,
            format!(
                "skill `{skill_name}` at {} exceeds maximum file size of {max_file_bytes} bytes ({} bytes)",
                skill_md.display(),
                meta.len()
            ),
        ));
    }

    let file = open_regular_nofollow(skill_md).map_err(|err| {
        if is_symlink_open_error(&err) {
            LoomError::new(
                ErrorKind::Config,
                format!(
                    "skill `{skill_name}` at {} is a symbolic link and cannot be read",
                    skill_md.display()
                ),
            )
        } else {
            LoomError::new(
                ErrorKind::Internal,
                format!(
                    "failed to open skill `{skill_name}` at {}: {err}",
                    skill_md.display()
                ),
            )
        }
    })?;
    let mut bytes = Vec::with_capacity((meta.len() as usize).min(max_file_bytes));
    file.take((max_file_bytes as u64).saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|err| {
            LoomError::new(
                ErrorKind::Internal,
                format!(
                    "failed to read skill `{skill_name}` at {}: {err}",
                    skill_md.display()
                ),
            )
        })?;
    if bytes.len() > max_file_bytes {
        return Err(LoomError::new(
            ErrorKind::Config,
            format!(
                "skill `{skill_name}` at {} exceeds maximum file size of {max_file_bytes} bytes",
                skill_md.display()
            ),
        ));
    }

    if let Some(FileIntegrity { file_sha256, .. }) = integrity {
        let actual_sha256 = sha256_hex(&bytes);
        if actual_sha256 != *file_sha256 {
            return Err(LoomError::new(
                ErrorKind::Config,
                format!(
                    "integrity check failed for skill `{skill_name}` at {}: expected sha256:{file_sha256}, got sha256:{actual_sha256} (file may have been tampered with; reload or reinstall package)",
                    skill_md.display()
                ),
            ));
        }
    }

    let raw = String::from_utf8(bytes).map_err(|err| {
        LoomError::new(
            ErrorKind::Config,
            format!(
                "skill `{skill_name}` at {} is not valid UTF-8: {err}",
                skill_md.display()
            ),
        )
    })?;

    let (frontmatter, body) = parse_skill_markdown_bounded(&raw, MAX_SKILL_FRONTMATTER_BYTES)
        .map_err(|msg| {
            LoomError::new(
                ErrorKind::Config,
                format!(
                    "failed to parse skill `{skill_name}` at {}: {msg}",
                    skill_md.display()
                ),
            )
        })?;

    let name_rule = match bundle_root {
        Some(_) => DiskSkillNameRule::DirectoryMatch(skill_name.to_string()),
        None => {
            let stem = skill_md
                .file_stem()
                .and_then(|s| s.to_str())
                .ok_or_else(|| {
                    LoomError::new(
                        ErrorKind::Config,
                        format!(
                            "skill `{skill_name}` file name at {} is not valid UTF-8",
                            skill_md.display()
                        ),
                    )
                })?;
            DiskSkillNameRule::FileStemDefault(stem.to_string())
        }
    };

    let validated =
        validate_yaml_frontmatter(&frontmatter, &name_rule, skill_md).map_err(|err| {
            LoomError::new(
                ErrorKind::Config,
                format!(
                    "skill `{skill_name}` frontmatter at {} is invalid: {}",
                    skill_md.display(),
                    err.message
                ),
            )
        })?;

    if validated.frontmatter_digest != expected_frontmatter_digest {
        return Err(LoomError::new(
            ErrorKind::Config,
            format!(
                "skill `{skill_name}` metadata at {} is stale (frontmatter changed since load); reload resources before invoking",
                skill_md.display()
            ),
        ));
    }

    Ok(body)
}

fn verify_skill_file_path(
    skill_name: &str,
    skill_md: &Path,
    bundle_root: Option<&Path>,
) -> Result<fs::Metadata, LoomError> {
    if let Some(root) = bundle_root {
        let root_meta = fs::symlink_metadata(root).map_err(|err| {
            LoomError::new(
                ErrorKind::Internal,
                format!(
                    "skill `{skill_name}` directory {} is unavailable ({err}); reload resources",
                    root.display()
                ),
            )
        })?;
        if root_meta.file_type().is_symlink() {
            return Err(LoomError::new(
                ErrorKind::Config,
                format!(
                    "skill `{skill_name}` directory {} is a symbolic link and cannot be read",
                    root.display()
                ),
            ));
        }
        if !root_meta.is_dir() {
            return Err(LoomError::new(
                ErrorKind::Config,
                format!(
                    "skill `{skill_name}` directory {} is not a directory",
                    root.display()
                ),
            ));
        }

        let rel = skill_md.strip_prefix(root).map_err(|_| {
            LoomError::new(
                ErrorKind::Config,
                format!(
                    "skill `{skill_name}` file {} escapes its bundle directory {}",
                    skill_md.display(),
                    root.display()
                ),
            )
        })?;

        let mut current = root.to_path_buf();
        let mut saw_normal = false;
        for component in rel.components() {
            match component {
                Component::CurDir => continue,
                Component::Normal(part) => {
                    saw_normal = true;
                    current.push(part);
                    let comp_meta = fs::symlink_metadata(&current).map_err(|err| {
                        let detail = if err.kind() == std::io::ErrorKind::NotFound {
                            format!(
                                "skill `{skill_name}` file {} was removed ({err}); reload resources",
                                current.display()
                            )
                        } else {
                            format!(
                                "failed to read metadata for skill `{skill_name}` at {}: {err}",
                                current.display()
                            )
                        };
                        LoomError::new(ErrorKind::Internal, detail)
                    })?;
                    if comp_meta.file_type().is_symlink() {
                        return Err(LoomError::new(
                            ErrorKind::Config,
                            format!(
                                "skill `{skill_name}` path {} contains a symbolic link and cannot be read",
                                current.display()
                            ),
                        ));
                    }
                }
                Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                    return Err(LoomError::new(
                        ErrorKind::Config,
                        format!(
                            "skill `{skill_name}` file {} escapes its bundle directory {}",
                            skill_md.display(),
                            root.display()
                        ),
                    ));
                }
            }
        }
        if !saw_normal {
            return Err(LoomError::new(
                ErrorKind::Config,
                format!(
                    "skill `{skill_name}` path {} does not point to a file",
                    skill_md.display()
                ),
            ));
        }
    }

    let meta = fs::symlink_metadata(skill_md).map_err(|err| {
        let detail = if err.kind() == std::io::ErrorKind::NotFound {
            format!(
                "skill `{skill_name}` file {} was removed ({err}); reload resources",
                skill_md.display()
            )
        } else {
            format!(
                "failed to read metadata for skill `{skill_name}` at {}: {err}",
                skill_md.display()
            )
        };
        LoomError::new(ErrorKind::Internal, detail)
    })?;
    if meta.file_type().is_symlink() {
        return Err(LoomError::new(
            ErrorKind::Config,
            format!(
                "skill `{skill_name}` at {} is a symbolic link and cannot be read",
                skill_md.display()
            ),
        ));
    }
    if !meta.is_file() {
        return Err(LoomError::new(
            ErrorKind::Config,
            format!(
                "skill `{skill_name}` at {} is not a regular file",
                skill_md.display()
            ),
        ));
    }

    let canonical_md = fs::canonicalize(skill_md).map_err(|err| {
        LoomError::new(
            ErrorKind::Internal,
            format!(
                "failed to resolve skill `{skill_name}` file {}: {err}",
                skill_md.display()
            ),
        )
    })?;
    if canonical_md != skill_md {
        return Err(LoomError::new(
            ErrorKind::Config,
            format!(
                "skill `{skill_name}` path {} resolved to unexpected canonical path {} (possible ancestor symbolic link swap)",
                skill_md.display(),
                canonical_md.display()
            ),
        ));
    }

    if let Some(root) = bundle_root {
        let canonical_root = fs::canonicalize(root).map_err(|err| {
            LoomError::new(
                ErrorKind::Internal,
                format!(
                    "failed to resolve skill `{skill_name}` directory {}: {err}",
                    root.display()
                ),
            )
        })?;
        if canonical_root != root {
            return Err(LoomError::new(
                ErrorKind::Config,
                format!(
                    "skill `{skill_name}` directory {} resolved to unexpected canonical path {} (possible ancestor symbolic link swap)",
                    root.display(),
                    canonical_root.display()
                ),
            ));
        }
        if !canonical_md.starts_with(&canonical_root) {
            return Err(LoomError::new(
                ErrorKind::Config,
                format!(
                    "skill `{skill_name}` file {} escapes its bundle directory {}",
                    skill_md.display(),
                    root.display()
                ),
            ));
        }
    }

    Ok(meta)
}

fn parse_skill_markdown_bounded(
    input: &str,
    max_frontmatter_bytes: usize,
) -> Result<(ParsedFrontmatter, String), String> {
    let mut lines = input.split_inclusive('\n');
    let Some(first) = lines.next() else {
        return Err("missing frontmatter".to_string());
    };
    if strip_line_ending(first) != "---" {
        return Err("missing frontmatter".to_string());
    }

    let frontmatter_start = first.len();
    let mut consumed = frontmatter_start;
    for line in lines {
        let line_start = consumed;
        consumed += line.len();
        let stripped = strip_line_ending(line);
        if stripped == "---" {
            let yaml_source = &input[frontmatter_start..line_start];
            let content_end = line_start + stripped.len();
            let frontmatter = parse_yaml_mapping(yaml_source)?;
            return Ok((frontmatter, normalize_body(&input[content_end..])));
        }
        if consumed - frontmatter_start > max_frontmatter_bytes {
            return Err(format!(
                "frontmatter exceeds maximum size of {max_frontmatter_bytes} bytes"
            ));
        }
    }
    Err("frontmatter is missing a closing `---` delimiter".to_string())
}

/// Expand skill argument placeholders in a single code-span-aware pass.
///
/// Rules:
/// - If `args.trim().is_empty()`, returns `body.to_string()` completely
///   untouched.
/// - Fenced code blocks (3+ backticks or tildes with 0–3 leading spaces) and
///   inline code spans (matching exact backtick runs) are emitted verbatim
///   without expanding `$` sequences.
/// - Outside code regions, expands:
///   - `$$` -> literal `$` (does not count as an args placeholder)
///   - `$ARGUMENTS` (when not followed by `[A-Za-z0-9_]`) -> `args.trim()`
///   - `$1`..`$9` -> whitespace-split positional argument (empty if missing)
///   - `${N}` (`N >= 1`) -> whitespace-split positional argument
///   - `${N:-default}` -> positional argument if present and non-empty, else
///     `default`
/// - Because scanning runs in a single pass over `body`, substituted argument
///   values containing `$` placeholders are never re-expanded.
/// - When `args` is non-empty and no supported placeholder appeared outside
///   code regions, appends `"\n\nArguments:\n"` followed by verbatim `args`.
pub fn expand_skill_args(body: &str, args: &str) -> String {
    let trimmed_args = args.trim();
    if trimmed_args.is_empty() {
        return body.to_string();
    }

    let positionals: Vec<&str> = trimmed_args.split_whitespace().collect();
    let bytes = body.as_bytes();
    let mut out = String::with_capacity(body.len() + args.len() + 16);
    let mut expanded_any = false;
    let mut i = 0usize;
    let mut at_line_start = true;
    let mut active_fence: Option<(u8, usize)> = None;

    while i < bytes.len() {
        if let Some((fence_char, fence_len)) = active_fence {
            let line_end = next_line_end(bytes, i);
            let line = &body[i..line_end];
            out.push_str(line);
            if is_closing_fence(line, fence_char, fence_len) {
                active_fence = None;
            }
            i = line_end;
            at_line_start = true;
            continue;
        }

        if at_line_start
            && let Some((fence_char, fence_len, line_end)) = parse_opening_fence(body, i)
        {
            out.push_str(&body[i..line_end]);
            active_fence = Some((fence_char, fence_len));
            i = line_end;
            at_line_start = true;
            continue;
        }

        match bytes[i] {
            b'\n' => {
                out.push('\n');
                i += 1;
                at_line_start = true;
            }
            b'`' => {
                let run_len = count_run(bytes, i, b'`');
                if let Some(close_end) = find_closing_backtick_run(body, i + run_len, run_len) {
                    out.push_str(&body[i..close_end]);
                    i = close_end;
                } else {
                    out.push_str(&body[i..i + run_len]);
                    i += run_len;
                }
                at_line_start = false;
            }
            b'$' => {
                let consumed = expand_dollar(
                    body,
                    i,
                    trimmed_args,
                    &positionals,
                    &mut out,
                    &mut expanded_any,
                );
                i += consumed;
                at_line_start = false;
            }
            _ => {
                let start = i;
                i += 1;
                while i < bytes.len() && !matches!(bytes[i], b'\n' | b'`' | b'$') {
                    i += 1;
                }
                out.push_str(&body[start..i]);
                at_line_start = false;
            }
        }
    }

    if !expanded_any {
        out.push_str("\n\nArguments:\n");
        out.push_str(args);
    }

    out
}

fn next_line_end(bytes: &[u8], start: usize) -> usize {
    let mut j = start;
    while j < bytes.len() {
        if bytes[j] == b'\n' {
            return j + 1;
        }
        j += 1;
    }
    bytes.len()
}

fn count_run(bytes: &[u8], start: usize, target: u8) -> usize {
    let mut len = 0;
    while start + len < bytes.len() && bytes[start + len] == target {
        len += 1;
    }
    len
}

fn parse_opening_fence(body: &str, start: usize) -> Option<(u8, usize, usize)> {
    let bytes = body.as_bytes();
    let line_end = next_line_end(bytes, start);
    let line = strip_line_ending(&body[start..line_end]);
    let line_bytes = line.as_bytes();

    let mut spaces = 0;
    while spaces < line_bytes.len() && line_bytes[spaces] == b' ' {
        spaces += 1;
    }
    if spaces > 3 || spaces >= line_bytes.len() {
        return None;
    }

    let ch = line_bytes[spaces];
    if ch != b'`' && ch != b'~' {
        return None;
    }
    let fence_len = count_run(line_bytes, spaces, ch);
    if fence_len < 3 {
        return None;
    }
    let info = &line[spaces + fence_len..];
    // Per CommonMark, backtick fence info strings cannot contain backticks;
    // otherwise the line is an inline code span (e.g. ```` ```code``` ````).
    if ch == b'`' && info.contains('`') {
        return None;
    }
    Some((ch, fence_len, line_end))
}

fn is_closing_fence(line: &str, fence_char: u8, min_len: usize) -> bool {
    let stripped = strip_line_ending(line);
    let bytes = stripped.as_bytes();
    let mut spaces = 0;
    while spaces < bytes.len() && bytes[spaces] == b' ' {
        spaces += 1;
    }
    if spaces > 3 || spaces >= bytes.len() || bytes[spaces] != fence_char {
        return false;
    }
    let run = count_run(bytes, spaces, fence_char);
    if run < min_len {
        return false;
    }
    bytes[spaces + run..]
        .iter()
        .all(|&b| b == b' ' || b == b'\t')
}

fn find_closing_backtick_run(body: &str, mut pos: usize, target_len: usize) -> Option<usize> {
    let bytes = body.as_bytes();
    while pos < bytes.len() {
        match bytes[pos] {
            b'\n' => {
                pos += 1;
                if pos >= bytes.len() {
                    return None;
                }
                let line_end = next_line_end(bytes, pos);
                let stripped = strip_line_ending(&body[pos..line_end]);
                // Inline code spans never cross paragraph boundaries (blank
                // lines) or fenced code block delimiters.
                if stripped.bytes().all(|b| b == b' ' || b == b'\t')
                    || parse_opening_fence(body, pos).is_some()
                {
                    return None;
                }
            }
            b'`' => {
                let run = count_run(bytes, pos, b'`');
                if run == target_len {
                    return Some(pos + run);
                }
                pos += run;
            }
            _ => {
                pos += 1;
            }
        }
    }
    None
}

fn is_ascii_ident_char(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

fn expand_dollar(
    body: &str,
    pos: usize,
    trimmed_args: &str,
    positionals: &[&str],
    out: &mut String,
    expanded_any: &mut bool,
) -> usize {
    let after = &body[pos + 1..];
    let after_bytes = after.as_bytes();

    if after_bytes.first() == Some(&b'$') {
        out.push('$');
        return 2;
    }

    const ARGUMENTS_TOKEN: &str = "ARGUMENTS";
    if after.starts_with(ARGUMENTS_TOKEN) {
        let next = after_bytes.get(ARGUMENTS_TOKEN.len()).copied();
        if !next.is_some_and(is_ascii_ident_char) {
            out.push_str(trimmed_args);
            *expanded_any = true;
            return 1 + ARGUMENTS_TOKEN.len();
        }
    }

    if let Some(braced) = after.strip_prefix('{')
        && let Some(close) = braced.find('}')
    {
        let inner = &braced[..close];
        if let Some(value) = resolve_braced_arg(inner, positionals) {
            out.push_str(value);
            *expanded_any = true;
            return 2 + close + 1;
        }
    }

    if let Some(digit @ b'1'..=b'9') = after_bytes.first().copied() {
        let index = usize::from(digit - b'0');
        if let Some(arg) = positionals.get(index - 1) {
            out.push_str(arg);
        }
        *expanded_any = true;
        return 2;
    }

    out.push('$');
    1
}

fn resolve_braced_arg<'a>(inner: &'a str, positionals: &[&'a str]) -> Option<&'a str> {
    let (index_part, default) = match inner.split_once(":-") {
        Some((index_part, default)) => (index_part, Some(default)),
        None => (inner, None),
    };
    if index_part.is_empty() || !index_part.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let index: usize = index_part.parse().ok()?;
    if index == 0 {
        return None;
    }
    let value = positionals.get(index - 1).copied().unwrap_or("");
    if value.is_empty() {
        Some(default.unwrap_or(""))
    } else {
        Some(value)
    }
}

/// One UTF-8-safe byte page of an expanded skill body.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PagedSlice<'a> {
    pub slice: &'a str,
    pub snapped_offset: usize,
    pub end_offset: usize,
    pub next_offset: Option<usize>,
    pub total_bytes: usize,
}

/// Slice `text` starting at byte `offset` for at most `max_bytes` bytes,
/// snapping both boundaries safely onto UTF-8 character boundaries.
///
/// - If `offset >= text.len()`, returns an empty slice at `text.len()` with
///   `next_offset = None`.
/// - If `offset` lands mid-codepoint, snaps backward to the start of that
///   codepoint so no bytes are skipped and no panic can occur.
/// - If `max_bytes > 0` and a single UTF-8 character at `snapped_offset` is
///   wider than `max_bytes`, advances by that single character so paging
///   always makes forward progress.
pub fn paginate_utf8(text: &str, offset: usize, max_bytes: usize) -> PagedSlice<'_> {
    let total_bytes = text.len();
    if offset >= total_bytes {
        return PagedSlice {
            slice: "",
            snapped_offset: total_bytes,
            end_offset: total_bytes,
            next_offset: None,
            total_bytes,
        };
    }

    let mut start = offset;
    while start > 0 && !text.is_char_boundary(start) {
        start -= 1;
    }

    if max_bytes == 0 {
        return PagedSlice {
            slice: "",
            snapped_offset: start,
            end_offset: start,
            next_offset: None,
            total_bytes,
        };
    }

    let raw_end = start.saturating_add(max_bytes).min(total_bytes);
    let mut end = raw_end;
    while end > start && !text.is_char_boundary(end) {
        end -= 1;
    }
    if end == start {
        // A single multi-byte character exceeded `max_bytes`; advance by one
        // character to guarantee forward progress without looping forever.
        let ch = text[start..]
            .chars()
            .next()
            .expect("start < total_bytes guarantees a character");
        end = start + ch.len_utf8();
    }

    let next_offset = (end < total_bytes).then_some(end);
    PagedSlice {
        slice: &text[start..end],
        snapped_offset: start,
        end_offset: end,
        next_offset,
        total_bytes,
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;

    #[test]
    fn read_verified_file_body_rejects_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target.md");
        std::fs::write(&target, "---\ndescription: x\n---\nbody\n").unwrap();
        let link = dir.path().join("SKILL.md");
        symlink(&target, &link).unwrap();

        let err = read_verified_file_body("demo", &link, None, "unused", None, 1024).unwrap_err();
        assert_eq!(err.kind, ErrorKind::Config);
        assert!(err.message.contains("symbolic link"), "{}", err.message);
    }
}
