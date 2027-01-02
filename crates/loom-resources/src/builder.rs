//! Unified skill validation and construction pipeline (`SkillBuilder`) shared
//! across disk roots, package skills, discovery hooks, and extension
//! registrations.

use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};

pub use crate::builder_fields::{
    FrontmatterDigestInput, MAX_SKILL_COMPATIBILITY_LEN, MAX_SKILL_EXTRA_BYTES,
    MAX_SKILL_EXTRA_KEYS, MAX_SKILL_METADATA_BYTES, MAX_SKILL_METADATA_ENTRIES,
    MAX_VIRTUAL_RESOURCE_BYTES, MAX_VIRTUAL_RESOURCE_ENTRIES, WARN_SKILL_BODY_BYTES,
    WARN_SKILL_BODY_LINES, compute_frontmatter_digest,
};
use crate::builder_fields::{
    KNOWN_JSON_METADATA_KEYS, canonicalize_json, collect_warnings, merge_json_virtual_resources,
    normalize_allowed_tools, parse_json_allowed_tools, parse_json_bool, parse_json_metadata_map,
    parse_json_optional_string, parse_optional_compatibility, parse_optional_license,
    validate_extra_map, validate_metadata_map, validate_virtual_resources,
};
pub(crate) use crate::builder_fields::{sha256_hex, validate_yaml_frontmatter};
use crate::diagnostics::ResourceDiagnostic;
use crate::frontmatter::{ParsedFrontmatter, parse_yaml_mapping, strip_line_ending};
use crate::fs_util::open_regular_nofollow;
use crate::model::{FileIntegrity, Skill, SkillBodySource, SkillOrigin};
use crate::validate::{validate_skill_description, validate_skill_name};

/// Maximum permitted byte size of a `SKILL.md` YAML frontmatter block (64 KiB).
pub const MAX_SKILL_FRONTMATTER_BYTES: usize = 64 * 1024;

/// Naming contract for disk-backed skills.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiskSkillNameRule {
    /// Flat directory skill (`<root>/<dir>/SKILL.md`): `name` is optional and
    /// defaults to `<dir>`; if explicitly provided, it must equal `<dir>`.
    DirectoryMatch(String),
    /// Bare `.md` package skill (`bundle_root: None`): `name` is optional and
    /// defaults to the file stem; explicit valid names are permitted.
    FileStemDefault(String),
}

/// Validated input for constructing an inline skill (discovery hooks or host
/// code).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InlineSkillInput {
    pub name: String,
    pub description: String,
    pub body: String,
    pub license: Option<String>,
    pub compatibility: Option<String>,
    pub metadata: BTreeMap<String, String>,
    pub allowed_tools: Option<Vec<String>>,
    pub extra: BTreeMap<String, serde_json::Value>,
    pub disable_model_invocation: bool,
    pub disable_slash_command: bool,
    pub virtual_resources: BTreeMap<String, String>,
}

/// Successful output from [`SkillBuilder`], including non-fatal warning
/// diagnostics (such as body size advisories or no-entry-point warnings).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuiltSkill {
    pub skill: Skill,
    pub warnings: Vec<ResourceDiagnostic>,
}

/// Validation or I/O failure returned by [`SkillBuilder`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillBuildError {
    pub name: Option<String>,
    pub path: PathBuf,
    pub message: String,
    pub is_parse_error: bool,
}

impl SkillBuildError {
    pub(crate) fn parse(name: Option<String>, path: PathBuf, message: impl Into<String>) -> Self {
        Self {
            name,
            path,
            message: message.into(),
            is_parse_error: true,
        }
    }

    pub(crate) fn io(path: PathBuf, message: impl Into<String>) -> Self {
        Self {
            name: None,
            path,
            message: message.into(),
            is_parse_error: false,
        }
    }
}

/// Unified factory and validator for all skill sources.
pub struct SkillBuilder;

impl SkillBuilder {
    /// Stream-read a disk skill file: canonicalizes `skill_md` and
    /// `bundle_root` (rejecting symlinks and confinement escapes), reads
    /// frontmatter line-by-line up to [`MAX_SKILL_FRONTMATTER_BYTES`], and
    /// stream-counts body bytes and lines without buffering the body in memory.
    pub fn from_file(
        skill_md: PathBuf,
        bundle_root: Option<PathBuf>,
        name_rule: DiskSkillNameRule,
        origin: SkillOrigin,
        integrity: Option<FileIntegrity>,
    ) -> Result<BuiltSkill, SkillBuildError> {
        let diag_path = origin.diagnostic_path();
        let (canonical_md, canonical_root) =
            canonicalize_skill_paths(&skill_md, bundle_root.as_deref(), &diag_path)?;
        let scanned = scan_skill_file(&canonical_md, &diag_path, integrity.is_some())?;
        if let Some(FileIntegrity { file_sha256, .. }) = integrity.as_ref() {
            let actual_sha256 = scanned.file_sha256.as_deref().unwrap_or_default();
            if actual_sha256 != file_sha256 {
                return Err(SkillBuildError::parse(
                    None,
                    diag_path,
                    format!(
                        "integrity check failed for skill file `{}`: expected sha256:{file_sha256}, got sha256:{actual_sha256}",
                        canonical_md.display()
                    ),
                ));
            }
        }
        let validated = validate_yaml_frontmatter(&scanned.frontmatter, &name_rule, &diag_path)?;

        let warnings = collect_warnings(
            &validated.name,
            &diag_path,
            validated.disable_model_invocation,
            validated.disable_slash_command,
            scanned.body_bytes,
            scanned.body_lines,
        );

        let skill = Skill {
            name: validated.name,
            description: validated.description,
            license: validated.license,
            compatibility: validated.compatibility,
            metadata: validated.metadata,
            allowed_tools: validated.allowed_tools,
            extra: validated.extra,
            disable_model_invocation: validated.disable_model_invocation,
            disable_slash_command: validated.disable_slash_command,
            origin,
            body_source: SkillBodySource::File {
                skill_md: canonical_md,
                bundle_root: canonical_root,
                frontmatter_digest: validated.frontmatter_digest,
                integrity,
            },
        };

        Ok(BuiltSkill { skill, warnings })
    }

    /// Validate and construct an inline skill (used by discovery hooks and
    /// host programmatic registration). `name` must be explicitly provided.
    pub fn from_inline(
        input: InlineSkillInput,
        origin: SkillOrigin,
    ) -> Result<BuiltSkill, SkillBuildError> {
        let diag_path = origin.diagnostic_path();
        validate_skill_name(&input.name).map_err(|msg| {
            SkillBuildError::parse(Some(input.name.clone()), diag_path.clone(), msg)
        })?;
        validate_skill_description(&input.description).map_err(|msg| {
            SkillBuildError::parse(Some(input.name.clone()), diag_path.clone(), msg)
        })?;

        let license = parse_optional_license(input.license).map_err(|msg| {
            SkillBuildError::parse(Some(input.name.clone()), diag_path.clone(), msg)
        })?;
        let compatibility = parse_optional_compatibility(input.compatibility).map_err(|msg| {
            SkillBuildError::parse(Some(input.name.clone()), diag_path.clone(), msg)
        })?;
        validate_metadata_map(&input.metadata).map_err(|msg| {
            SkillBuildError::parse(Some(input.name.clone()), diag_path.clone(), msg)
        })?;
        let canonical_extra: BTreeMap<String, serde_json::Value> = input
            .extra
            .into_iter()
            .map(|(k, v)| (k, canonicalize_json(v)))
            .collect();
        let extra = validate_extra_map(canonical_extra).map_err(|msg| {
            SkillBuildError::parse(Some(input.name.clone()), diag_path.clone(), msg)
        })?;
        let allowed_tools = normalize_allowed_tools(input.allowed_tools);
        validate_virtual_resources(&input.virtual_resources).map_err(|msg| {
            SkillBuildError::parse(Some(input.name.clone()), diag_path.clone(), msg)
        })?;

        let (body_bytes, body_lines) = count_str_body(&input.body);
        let warnings = collect_warnings(
            &input.name,
            &diag_path,
            input.disable_model_invocation,
            input.disable_slash_command,
            body_bytes,
            body_lines,
        );

        let skill = Skill {
            name: input.name,
            description: input.description,
            license,
            compatibility,
            metadata: input.metadata,
            allowed_tools,
            extra,
            disable_model_invocation: input.disable_model_invocation,
            disable_slash_command: input.disable_slash_command,
            origin,
            body_source: SkillBodySource::Inline {
                body: input.body,
                virtual_resources: input.virtual_resources,
            },
        };

        Ok(BuiltSkill { skill, warnings })
    }

    /// Validate and construct an inline skill from a JSON metadata object
    /// (used by extension `ResourceContribution` registrations across Lua,
    /// StaticRust, and RPC adapters).
    pub fn from_structured_metadata(
        name: String,
        body: String,
        metadata_json: serde_json::Value,
        virtual_resources: BTreeMap<String, String>,
        origin: SkillOrigin,
    ) -> Result<BuiltSkill, SkillBuildError> {
        let diag_path = origin.diagnostic_path();
        validate_skill_name(&name)
            .map_err(|msg| SkillBuildError::parse(Some(name.clone()), diag_path.clone(), msg))?;

        let obj = match metadata_json {
            serde_json::Value::Object(map) => map,
            serde_json::Value::Null => serde_json::Map::new(),
            _ => {
                return Err(SkillBuildError::parse(
                    Some(name),
                    diag_path,
                    "skill metadata must be a JSON object",
                ));
            }
        };

        let description = match obj.get("description") {
            Some(serde_json::Value::String(s)) => {
                validate_skill_description(s).map_err(|msg| {
                    SkillBuildError::parse(Some(name.clone()), diag_path.clone(), msg)
                })?;
                s.clone()
            }
            Some(_) => {
                return Err(SkillBuildError::parse(
                    Some(name),
                    diag_path,
                    "frontmatter field `description` must be a string",
                ));
            }
            None => {
                return Err(SkillBuildError::parse(
                    Some(name),
                    diag_path,
                    "missing required frontmatter field `description`",
                ));
            }
        };

        let disable_model_invocation =
            parse_json_bool(&obj, "disable-model-invocation", "disable_model_invocation").map_err(
                |msg| SkillBuildError::parse(Some(name.clone()), diag_path.clone(), msg),
            )?;

        let disable_slash_command =
            parse_json_bool(&obj, "disable-slash-command", "disable_slash_command").map_err(
                |msg| SkillBuildError::parse(Some(name.clone()), diag_path.clone(), msg),
            )?;

        let license = parse_json_optional_string(&obj, "license")
            .and_then(parse_optional_license)
            .map_err(|msg| SkillBuildError::parse(Some(name.clone()), diag_path.clone(), msg))?;

        let compatibility = parse_json_optional_string(&obj, "compatibility")
            .and_then(parse_optional_compatibility)
            .map_err(|msg| SkillBuildError::parse(Some(name.clone()), diag_path.clone(), msg))?;

        let metadata = parse_json_metadata_map(&obj)
            .map_err(|msg| SkillBuildError::parse(Some(name.clone()), diag_path.clone(), msg))?;

        let allowed_tools = parse_json_allowed_tools(&obj)
            .map_err(|msg| SkillBuildError::parse(Some(name.clone()), diag_path.clone(), msg))?;

        let merged_virtual = merge_json_virtual_resources(&obj, virtual_resources)
            .map_err(|msg| SkillBuildError::parse(Some(name.clone()), diag_path.clone(), msg))?;

        let mut extra = BTreeMap::new();
        for (k, v) in &obj {
            if KNOWN_JSON_METADATA_KEYS.contains(&k.as_str()) {
                continue;
            }
            extra.insert(k.clone(), canonicalize_json(v.clone()));
        }
        let extra = validate_extra_map(extra)
            .map_err(|msg| SkillBuildError::parse(Some(name.clone()), diag_path.clone(), msg))?;

        let (body_bytes, body_lines) = count_str_body(&body);
        let warnings = collect_warnings(
            &name,
            &diag_path,
            disable_model_invocation,
            disable_slash_command,
            body_bytes,
            body_lines,
        );

        let skill = Skill {
            name,
            description,
            license,
            compatibility,
            metadata,
            allowed_tools,
            extra,
            disable_model_invocation,
            disable_slash_command,
            origin,
            body_source: SkillBodySource::Inline {
                body,
                virtual_resources: merged_virtual,
            },
        };

        Ok(BuiltSkill { skill, warnings })
    }
}

fn canonicalize_skill_paths(
    skill_md: &Path,
    bundle_root: Option<&Path>,
    diag_path: &Path,
) -> Result<(PathBuf, Option<PathBuf>), SkillBuildError> {
    let md_meta = fs::symlink_metadata(skill_md).map_err(|err| {
        SkillBuildError::io(
            diag_path.to_path_buf(),
            format!("failed to read file: {err}"),
        )
    })?;
    if md_meta.file_type().is_symlink() {
        return Err(SkillBuildError::io(
            diag_path.to_path_buf(),
            "skill file must not be a symbolic link",
        ));
    }
    if !md_meta.is_file() {
        return Err(SkillBuildError::io(
            diag_path.to_path_buf(),
            "skill file is not a regular file",
        ));
    }
    let canonical_md = fs::canonicalize(skill_md).map_err(|err| {
        SkillBuildError::io(
            diag_path.to_path_buf(),
            format!("failed to resolve file path: {err}"),
        )
    })?;

    let canonical_root = if let Some(root) = bundle_root {
        let root_meta = fs::symlink_metadata(root).map_err(|err| {
            SkillBuildError::io(
                diag_path.to_path_buf(),
                format!("failed to read bundle directory metadata: {err}"),
            )
        })?;
        if root_meta.file_type().is_symlink() {
            return Err(SkillBuildError::io(
                diag_path.to_path_buf(),
                "skill bundle directory must not be a symbolic link",
            ));
        }
        if !root_meta.is_dir() {
            return Err(SkillBuildError::io(
                diag_path.to_path_buf(),
                "skill bundle directory is not a directory",
            ));
        }
        let resolved_root = fs::canonicalize(root).map_err(|err| {
            SkillBuildError::io(
                diag_path.to_path_buf(),
                format!("failed to resolve bundle directory: {err}"),
            )
        })?;
        if !canonical_md.starts_with(&resolved_root) {
            return Err(SkillBuildError::io(
                diag_path.to_path_buf(),
                "skill file escapes its bundle directory",
            ));
        }
        Some(resolved_root)
    } else {
        None
    };

    Ok((canonical_md, canonical_root))
}

struct ScannedSkillFile {
    frontmatter: ParsedFrontmatter,
    body_bytes: usize,
    body_lines: usize,
    file_sha256: Option<String>,
}

enum BoundedLine {
    Line,
    Eof,
    Exceeded,
}

fn read_line_bounded<R: BufRead>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max_bytes: usize,
) -> std::io::Result<BoundedLine> {
    buf.clear();
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            return Ok(if buf.is_empty() {
                BoundedLine::Eof
            } else {
                BoundedLine::Line
            });
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if buf.len() + take > max_bytes {
                return Ok(BoundedLine::Exceeded);
            }
            buf.extend_from_slice(&available[..take]);
            reader.consume(take);
            return Ok(BoundedLine::Line);
        }
        let avail_len = available.len();
        if buf.len() + avail_len > max_bytes {
            return Ok(BoundedLine::Exceeded);
        }
        buf.extend_from_slice(available);
        reader.consume(avail_len);
    }
}

fn hex_encode_digest(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

fn scan_skill_file(
    skill_md: &Path,
    diag_path: &Path,
    compute_sha256: bool,
) -> Result<ScannedSkillFile, SkillBuildError> {
    let file = open_regular_nofollow(skill_md).map_err(|err| {
        SkillBuildError::io(
            diag_path.to_path_buf(),
            format!("failed to read file: {err}"),
        )
    })?;
    let mut reader = BufReader::new(file);
    let mut line_buf = Vec::new();
    let mut hasher = compute_sha256.then(|| ring::digest::Context::new(&ring::digest::SHA256));

    match read_line_bounded(&mut reader, &mut line_buf, MAX_SKILL_FRONTMATTER_BYTES + 16) {
        Ok(BoundedLine::Eof | BoundedLine::Exceeded) => {
            return Err(SkillBuildError::parse(
                None,
                diag_path.to_path_buf(),
                "missing frontmatter",
            ));
        }
        Ok(BoundedLine::Line) => {
            if let Some(ctx) = hasher.as_mut() {
                ctx.update(&line_buf);
            }
        }
        Err(err) => {
            return Err(SkillBuildError::io(
                diag_path.to_path_buf(),
                format!("failed to read file: {err}"),
            ));
        }
    }

    let first_line = std::str::from_utf8(&line_buf).map_err(|err| {
        SkillBuildError::io(
            diag_path.to_path_buf(),
            format!("failed to read file: stream did not contain valid UTF-8 ({err})"),
        )
    })?;
    if strip_line_ending(first_line) != "---" {
        return Err(SkillBuildError::parse(
            None,
            diag_path.to_path_buf(),
            "missing frontmatter",
        ));
    }

    let mut yaml_source = String::new();
    let mut closed = false;
    loop {
        let remaining = MAX_SKILL_FRONTMATTER_BYTES.saturating_sub(yaml_source.len());
        // Allow up to `remaining + 5` bytes so a closing `---\r\n` right at
        // the 64 KiB boundary still closes cleanly without tripping the cap.
        match read_line_bounded(&mut reader, &mut line_buf, remaining + 5) {
            Ok(BoundedLine::Eof) => break,
            Ok(BoundedLine::Exceeded) => {
                return Err(SkillBuildError::parse(
                    None,
                    diag_path.to_path_buf(),
                    format!(
                        "frontmatter exceeds maximum size of {MAX_SKILL_FRONTMATTER_BYTES} bytes"
                    ),
                ));
            }
            Ok(BoundedLine::Line) => {
                if let Some(ctx) = hasher.as_mut() {
                    ctx.update(&line_buf);
                }
                let line = std::str::from_utf8(&line_buf).map_err(|err| {
                    SkillBuildError::io(
                        diag_path.to_path_buf(),
                        format!("failed to read file: stream did not contain valid UTF-8 ({err})"),
                    )
                })?;
                if strip_line_ending(line) == "---" {
                    closed = true;
                    break;
                }
                if yaml_source.len() + line.len() > MAX_SKILL_FRONTMATTER_BYTES {
                    return Err(SkillBuildError::parse(
                        None,
                        diag_path.to_path_buf(),
                        format!(
                            "frontmatter exceeds maximum size of {MAX_SKILL_FRONTMATTER_BYTES} bytes"
                        ),
                    ));
                }
                yaml_source.push_str(line);
            }
            Err(err) => {
                return Err(SkillBuildError::io(
                    diag_path.to_path_buf(),
                    format!("failed to read file: {err}"),
                ));
            }
        }
    }

    if !closed {
        return Err(SkillBuildError::parse(
            None,
            diag_path.to_path_buf(),
            "frontmatter is missing a closing `---` delimiter",
        ));
    }

    let frontmatter = parse_yaml_mapping(&yaml_source)
        .map_err(|msg| SkillBuildError::parse(None, diag_path.to_path_buf(), msg))?;

    // Stream-count body bytes and lines (and accumulate file SHA-256 when
    // requested) without buffering the body in memory.
    let mut chunk = [0u8; 8192];
    let mut body_bytes = 0usize;
    let mut newlines = 0usize;
    let mut last_byte = None;
    loop {
        let n = reader.read(&mut chunk).map_err(|err| {
            SkillBuildError::io(
                diag_path.to_path_buf(),
                format!("failed to read file: {err}"),
            )
        })?;
        if n == 0 {
            break;
        }
        if let Some(ctx) = hasher.as_mut() {
            ctx.update(&chunk[..n]);
        }
        body_bytes += n;
        newlines += chunk[..n].iter().filter(|&&b| b == b'\n').count();
        last_byte = Some(chunk[n - 1]);
    }
    let body_lines = if body_bytes == 0 {
        0
    } else if last_byte == Some(b'\n') {
        newlines
    } else {
        newlines + 1
    };
    let file_sha256 = hasher.map(|ctx| hex_encode_digest(ctx.finish().as_ref()));

    Ok(ScannedSkillFile {
        frontmatter,
        body_bytes,
        body_lines,
        file_sha256,
    })
}

fn count_str_body(body: &str) -> (usize, usize) {
    let bytes = body.len();
    if bytes == 0 {
        return (0, 0);
    }
    let lines = body.lines().count();
    (bytes, lines)
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;

    #[test]
    fn scan_skill_file_rejects_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target.md");
        std::fs::write(&target, "---\ndescription: x\n---\nbody\n").unwrap();
        let link = dir.path().join("SKILL.md");
        symlink(&target, &link).unwrap();

        let err = scan_skill_file(&link, &link, false)
            .err()
            .expect("symlink must be rejected");
        assert!(err.message.contains("failed to read file"), "{err:?}");
    }
}
