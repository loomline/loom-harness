//! Unified skill validation and construction pipeline (`SkillBuilder`) shared
//! across disk roots, package skills, discovery hooks, and extension
//! registrations.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_yaml_ng::Value as YamlValue;

use crate::diagnostics::ResourceDiagnostic;
use crate::frontmatter::{ParsedFrontmatter, parse_yaml_mapping, strip_line_ending};
use crate::model::{FileIntegrity, Skill, SkillBodySource, SkillOrigin};
use crate::validate::{
    parse_allowed_tools, required_field, validate_skill_description, validate_skill_name,
};

/// Maximum permitted byte size of a `SKILL.md` YAML frontmatter block (64 KiB).
pub const MAX_SKILL_FRONTMATTER_BYTES: usize = 64 * 1024;

/// Advisory warning threshold for skill body byte length (does not reject).
pub const WARN_SKILL_BODY_BYTES: usize = 24_000;

/// Advisory warning threshold for skill body line count (does not reject).
pub const WARN_SKILL_BODY_LINES: usize = 500;

/// Maximum character length permitted for trimmed `compatibility` frontmatter.
pub const MAX_SKILL_COMPATIBILITY_LEN: usize = 500;

/// Maximum entries permitted in `metadata` frontmatter map.
pub const MAX_SKILL_METADATA_ENTRIES: usize = 64;

/// Maximum total serialized byte size of `metadata` frontmatter map (8 KiB).
pub const MAX_SKILL_METADATA_BYTES: usize = 8 * 1024;

/// Maximum unknown top-level frontmatter keys retained in `extra`.
pub const MAX_SKILL_EXTRA_KEYS: usize = 32;

/// Maximum serialized byte size of unknown frontmatter fields in `extra` (8 KiB).
pub const MAX_SKILL_EXTRA_BYTES: usize = 8 * 1024;

const KNOWN_FRONTMATTER_KEYS: &[&str] = &[
    "name",
    "description",
    "license",
    "compatibility",
    "metadata",
    "allowed-tools",
    "disable-model-invocation",
    "disable-slash-command",
];

const KNOWN_JSON_METADATA_KEYS: &[&str] = &[
    "name",
    "description",
    "license",
    "compatibility",
    "metadata",
    "allowed-tools",
    "allowed_tools",
    "disable-model-invocation",
    "disable_model_invocation",
    "disable-slash-command",
    "disable_slash_command",
    "virtual_resources",
    "virtual-resources",
];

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
    fn parse(name: Option<String>, path: PathBuf, message: impl Into<String>) -> Self {
        Self {
            name,
            path,
            message: message.into(),
            is_parse_error: true,
        }
    }

    fn io(path: PathBuf, message: impl Into<String>) -> Self {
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
    /// Stream-read a disk skill file: reads frontmatter line-by-line up to
    /// [`MAX_SKILL_FRONTMATTER_BYTES`] and stream-counts body bytes and lines
    /// without buffering the body in memory.
    pub fn from_file(
        skill_md: PathBuf,
        bundle_root: Option<PathBuf>,
        name_rule: DiskSkillNameRule,
        origin: SkillOrigin,
        integrity: Option<FileIntegrity>,
    ) -> Result<BuiltSkill, SkillBuildError> {
        let diag_path = origin.diagnostic_path();
        let scanned = scan_skill_file(&skill_md, &diag_path)?;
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
                skill_md,
                bundle_root,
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
        let extra = validate_extra_map(input.extra).map_err(|msg| {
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
            allowed_tools: input.allowed_tools,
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

        let mut merged_virtual = virtual_resources;
        if let Some(raw_vr) = obj
            .get("virtual_resources")
            .or_else(|| obj.get("virtual-resources"))
            && !raw_vr.is_null()
        {
            let Some(vr_map) = raw_vr.as_object() else {
                return Err(SkillBuildError::parse(
                    Some(name),
                    diag_path,
                    "skill `virtual_resources` must be an object mapping paths to strings",
                ));
            };
            for (k, v) in vr_map {
                let Some(text) = v.as_str() else {
                    return Err(SkillBuildError::parse(
                        Some(name),
                        diag_path,
                        format!("skill `virtual_resources.{k}` must be a string"),
                    ));
                };
                merged_virtual.insert(k.clone(), text.to_string());
            }
        }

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

pub(crate) struct ValidatedFrontmatter {
    pub(crate) name: String,
    pub(crate) description: String,
    pub(crate) license: Option<String>,
    pub(crate) compatibility: Option<String>,
    pub(crate) metadata: BTreeMap<String, String>,
    pub(crate) allowed_tools: Option<Vec<String>>,
    pub(crate) extra: BTreeMap<String, serde_json::Value>,
    pub(crate) disable_model_invocation: bool,
    pub(crate) disable_slash_command: bool,
    pub(crate) frontmatter_digest: String,
}

pub(crate) fn validate_yaml_frontmatter(
    fields: &ParsedFrontmatter,
    name_rule: &DiskSkillNameRule,
    diag_path: &Path,
) -> Result<ValidatedFrontmatter, SkillBuildError> {
    let explicit_name = fields
        .get_str("name")
        .map_err(|msg| SkillBuildError::parse(None, diag_path.to_path_buf(), msg))?;
    let name = resolve_disk_name(explicit_name, name_rule)
        .map_err(|(n, msg)| SkillBuildError::parse(n, diag_path.to_path_buf(), msg))?;

    let description = required_field(fields, "description")
        .and_then(|value| validate_skill_description(&value).map(|()| value))
        .map_err(|msg| SkillBuildError::parse(Some(name.clone()), diag_path.to_path_buf(), msg))?;

    let disable_model_invocation = fields
        .get_bool("disable-model-invocation")
        .map_err(|msg| SkillBuildError::parse(Some(name.clone()), diag_path.to_path_buf(), msg))?
        .unwrap_or(false);
    let disable_slash_command = fields
        .get_bool("disable-slash-command")
        .map_err(|msg| SkillBuildError::parse(Some(name.clone()), diag_path.to_path_buf(), msg))?
        .unwrap_or(false);

    let license =
        parse_optional_license(fields.get_str("license").map_err(|msg| {
            SkillBuildError::parse(Some(name.clone()), diag_path.to_path_buf(), msg)
        })?)
        .map_err(|msg| SkillBuildError::parse(Some(name.clone()), diag_path.to_path_buf(), msg))?;

    let compatibility =
        parse_optional_compatibility(fields.get_str("compatibility").map_err(|msg| {
            SkillBuildError::parse(Some(name.clone()), diag_path.to_path_buf(), msg)
        })?)
        .map_err(|msg| SkillBuildError::parse(Some(name.clone()), diag_path.to_path_buf(), msg))?;

    let metadata = parse_yaml_metadata(fields)
        .map_err(|msg| SkillBuildError::parse(Some(name.clone()), diag_path.to_path_buf(), msg))?;

    let allowed_tools = parse_allowed_tools(fields)
        .map_err(|msg| SkillBuildError::parse(Some(name.clone()), diag_path.to_path_buf(), msg))?;

    let extra = parse_yaml_extra(fields)
        .map_err(|msg| SkillBuildError::parse(Some(name.clone()), diag_path.to_path_buf(), msg))?;

    let frontmatter_digest = compute_frontmatter_digest(
        &name,
        &description,
        license.as_deref(),
        compatibility.as_deref(),
        &metadata,
        allowed_tools.as_deref(),
        &extra,
        disable_model_invocation,
        disable_slash_command,
    );

    Ok(ValidatedFrontmatter {
        name,
        description,
        license,
        compatibility,
        metadata,
        allowed_tools,
        extra,
        disable_model_invocation,
        disable_slash_command,
        frontmatter_digest,
    })
}

struct ScannedSkillFile {
    frontmatter: ParsedFrontmatter,
    body_bytes: usize,
    body_lines: usize,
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

fn scan_skill_file(skill_md: &Path, diag_path: &Path) -> Result<ScannedSkillFile, SkillBuildError> {
    let file = File::open(skill_md).map_err(|err| {
        SkillBuildError::io(
            diag_path.to_path_buf(),
            format!("failed to read file: {err}"),
        )
    })?;
    let mut reader = BufReader::new(file);
    let mut line_buf = Vec::new();

    match read_line_bounded(&mut reader, &mut line_buf, MAX_SKILL_FRONTMATTER_BYTES + 16) {
        Ok(BoundedLine::Eof) => {
            return Err(SkillBuildError::parse(
                None,
                diag_path.to_path_buf(),
                "missing frontmatter",
            ));
        }
        Ok(BoundedLine::Exceeded) => {
            return Err(SkillBuildError::parse(
                None,
                diag_path.to_path_buf(),
                "missing frontmatter",
            ));
        }
        Ok(BoundedLine::Line) => {}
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

    // Stream-count body bytes and lines without buffering the body in memory.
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

    Ok(ScannedSkillFile {
        frontmatter,
        body_bytes,
        body_lines,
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

fn resolve_disk_name(
    explicit: Option<String>,
    rule: &DiskSkillNameRule,
) -> Result<String, (Option<String>, String)> {
    match rule {
        DiskSkillNameRule::DirectoryMatch(dir_name) => match explicit {
            Some(explicit_name) => {
                validate_skill_name(&explicit_name)
                    .map_err(|msg| (Some(explicit_name.clone()), msg))?;
                if explicit_name != *dir_name {
                    return Err((
                        Some(explicit_name.clone()),
                        format!(
                            "skill name `{explicit_name}` does not match directory name `{dir_name}`"
                        ),
                    ));
                }
                Ok(explicit_name)
            }
            None => {
                validate_skill_name(dir_name).map_err(|msg| (Some(dir_name.clone()), msg))?;
                Ok(dir_name.clone())
            }
        },
        DiskSkillNameRule::FileStemDefault(stem) => {
            let name = explicit.unwrap_or_else(|| stem.clone());
            validate_skill_name(&name).map_err(|msg| (Some(name.clone()), msg))?;
            Ok(name)
        }
    }
}

fn parse_optional_license(raw: Option<String>) -> Result<Option<String>, String> {
    match raw {
        None => Ok(None),
        Some(value) => {
            let trimmed = value.trim();
            if trimmed.is_empty() {
                Err("frontmatter field `license` must not be empty".to_string())
            } else {
                Ok(Some(trimmed.to_string()))
            }
        }
    }
}

fn parse_optional_compatibility(raw: Option<String>) -> Result<Option<String>, String> {
    match raw {
        None => Ok(None),
        Some(value) => {
            let trimmed = value.trim();
            if trimmed.is_empty() {
                return Err("frontmatter field `compatibility` must not be empty".to_string());
            }
            if trimmed.chars().count() > MAX_SKILL_COMPATIBILITY_LEN {
                return Err(format!(
                    "frontmatter field `compatibility` must be at most {MAX_SKILL_COMPATIBILITY_LEN} characters"
                ));
            }
            Ok(Some(trimmed.to_string()))
        }
    }
}

fn parse_yaml_metadata(fields: &ParsedFrontmatter) -> Result<BTreeMap<String, String>, String> {
    match fields.get("metadata") {
        None | Some(YamlValue::Null) => Ok(BTreeMap::new()),
        Some(YamlValue::Mapping(map)) => {
            if map.len() > MAX_SKILL_METADATA_ENTRIES {
                return Err(format!(
                    "frontmatter field `metadata` exceeds maximum of {MAX_SKILL_METADATA_ENTRIES} entries"
                ));
            }
            let mut out = BTreeMap::new();
            for (k, v) in map {
                let YamlValue::String(key) = k else {
                    return Err("frontmatter field `metadata` keys must be strings".to_string());
                };
                if key.trim().is_empty() {
                    return Err("frontmatter field `metadata` keys must not be empty".to_string());
                }
                let val_str = match v {
                    YamlValue::String(s) => s.clone(),
                    YamlValue::Number(n) => n.to_string(),
                    YamlValue::Bool(b) => b.to_string(),
                    YamlValue::Null => {
                        return Err(format!(
                            "frontmatter field `metadata.{key}` must be a string, number, or boolean (null is not allowed)"
                        ));
                    }
                    YamlValue::Mapping(_) => {
                        return Err(format!(
                            "frontmatter field `metadata.{key}` must be a scalar (nested mappings are not allowed)"
                        ));
                    }
                    YamlValue::Sequence(_) => {
                        return Err(format!(
                            "frontmatter field `metadata.{key}` must be a scalar (sequences are not allowed)"
                        ));
                    }
                    YamlValue::Tagged(_) => {
                        return Err(format!(
                            "frontmatter field `metadata.{key}` must be a plain scalar"
                        ));
                    }
                };
                out.insert(key.clone(), val_str);
            }
            validate_metadata_map(&out)?;
            Ok(out)
        }
        Some(_) => Err("frontmatter field `metadata` must be a mapping".to_string()),
    }
}

fn validate_metadata_map(metadata: &BTreeMap<String, String>) -> Result<(), String> {
    if metadata.len() > MAX_SKILL_METADATA_ENTRIES {
        return Err(format!(
            "frontmatter field `metadata` exceeds maximum of {MAX_SKILL_METADATA_ENTRIES} entries"
        ));
    }
    let serialized = serde_json::to_vec(metadata)
        .map_err(|err| format!("failed to serialize `metadata`: {err}"))?;
    if serialized.len() > MAX_SKILL_METADATA_BYTES {
        return Err(format!(
            "frontmatter field `metadata` exceeds maximum size of {MAX_SKILL_METADATA_BYTES} bytes"
        ));
    }
    Ok(())
}

fn parse_yaml_extra(
    fields: &ParsedFrontmatter,
) -> Result<BTreeMap<String, serde_json::Value>, String> {
    let mut extra = BTreeMap::new();
    for (k, v) in fields.mapping() {
        let YamlValue::String(key) = k else {
            return Err("frontmatter keys must be strings".to_string());
        };
        if KNOWN_FRONTMATTER_KEYS.contains(&key.as_str()) {
            continue;
        }
        let json_val = yaml_to_json(v)?;
        extra.insert(key.clone(), json_val);
    }
    validate_extra_map(extra)
}

fn validate_extra_map(
    extra: BTreeMap<String, serde_json::Value>,
) -> Result<BTreeMap<String, serde_json::Value>, String> {
    if extra.len() > MAX_SKILL_EXTRA_KEYS {
        return Err(format!(
            "frontmatter unknown fields exceed maximum of {MAX_SKILL_EXTRA_KEYS} keys"
        ));
    }
    if !extra.is_empty() {
        let serialized = serde_json::to_vec(&extra)
            .map_err(|err| format!("failed to serialize unknown frontmatter fields: {err}"))?;
        if serialized.len() > MAX_SKILL_EXTRA_BYTES {
            return Err(format!(
                "frontmatter unknown fields exceed maximum size of {MAX_SKILL_EXTRA_BYTES} bytes"
            ));
        }
    }
    Ok(extra)
}

fn yaml_to_json(value: &YamlValue) -> Result<serde_json::Value, String> {
    match value {
        YamlValue::Null => Ok(serde_json::Value::Null),
        YamlValue::Bool(b) => Ok(serde_json::Value::Bool(*b)),
        YamlValue::Number(n) => {
            if let Some(i) = n.as_i64() {
                Ok(serde_json::Value::Number(i.into()))
            } else if let Some(u) = n.as_u64() {
                Ok(serde_json::Value::Number(u.into()))
            } else if let Some(f) = n.as_f64() {
                serde_json::Number::from_f64(f)
                    .map(serde_json::Value::Number)
                    .ok_or_else(|| "non-finite number in frontmatter".to_string())
            } else {
                Err("unsupported number in frontmatter".to_string())
            }
        }
        YamlValue::String(s) => Ok(serde_json::Value::String(s.clone())),
        YamlValue::Sequence(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(yaml_to_json(item)?);
            }
            Ok(serde_json::Value::Array(out))
        }
        YamlValue::Mapping(map) => {
            let mut sorted = BTreeMap::new();
            for (k, v) in map {
                let YamlValue::String(key) = k else {
                    return Err("nested frontmatter mapping keys must be strings".to_string());
                };
                sorted.insert(key.clone(), yaml_to_json(v)?);
            }
            let mut obj = serde_json::Map::with_capacity(sorted.len());
            for (k, v) in sorted {
                obj.insert(k, v);
            }
            Ok(serde_json::Value::Object(obj))
        }
        YamlValue::Tagged(_) => Err("YAML tags are not supported in frontmatter".to_string()),
    }
}

fn canonicalize_json(value: serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Object(map) => {
            let mut sorted = BTreeMap::new();
            for (k, v) in map {
                sorted.insert(k, canonicalize_json(v));
            }
            let mut out = serde_json::Map::with_capacity(sorted.len());
            for (k, v) in sorted {
                out.insert(k, v);
            }
            serde_json::Value::Object(out)
        }
        serde_json::Value::Array(items) => {
            serde_json::Value::Array(items.into_iter().map(canonicalize_json).collect())
        }
        other => other,
    }
}

fn parse_json_bool(
    obj: &serde_json::Map<String, serde_json::Value>,
    kebab_key: &str,
    snake_key: &str,
) -> Result<bool, String> {
    let val = obj.get(kebab_key).or_else(|| obj.get(snake_key));
    match val {
        None => Ok(false),
        Some(serde_json::Value::Bool(b)) => Ok(*b),
        Some(_) => Err(format!("frontmatter field `{kebab_key}` must be a boolean")),
    }
}

fn parse_json_optional_string(
    obj: &serde_json::Map<String, serde_json::Value>,
    key: &str,
) -> Result<Option<String>, String> {
    match obj.get(key) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(format!("frontmatter field `{key}` must be a string")),
    }
}

fn parse_json_metadata_map(
    obj: &serde_json::Map<String, serde_json::Value>,
) -> Result<BTreeMap<String, String>, String> {
    match obj.get("metadata") {
        None | Some(serde_json::Value::Null) => Ok(BTreeMap::new()),
        Some(serde_json::Value::Object(map)) => {
            if map.len() > MAX_SKILL_METADATA_ENTRIES {
                return Err(format!(
                    "frontmatter field `metadata` exceeds maximum of {MAX_SKILL_METADATA_ENTRIES} entries"
                ));
            }
            let mut out = BTreeMap::new();
            for (key, value) in map {
                if key.trim().is_empty() {
                    return Err("frontmatter field `metadata` keys must not be empty".to_string());
                }
                let val_str = match value {
                    serde_json::Value::String(s) => s.clone(),
                    serde_json::Value::Number(n) => n.to_string(),
                    serde_json::Value::Bool(b) => b.to_string(),
                    serde_json::Value::Null => {
                        return Err(format!(
                            "frontmatter field `metadata.{key}` must be a string, number, or boolean (null is not allowed)"
                        ));
                    }
                    serde_json::Value::Object(_) => {
                        return Err(format!(
                            "frontmatter field `metadata.{key}` must be a scalar (nested mappings are not allowed)"
                        ));
                    }
                    serde_json::Value::Array(_) => {
                        return Err(format!(
                            "frontmatter field `metadata.{key}` must be a scalar (sequences are not allowed)"
                        ));
                    }
                };
                out.insert(key.clone(), val_str);
            }
            validate_metadata_map(&out)?;
            Ok(out)
        }
        Some(_) => Err("frontmatter field `metadata` must be a mapping".to_string()),
    }
}

fn parse_json_allowed_tools(
    obj: &serde_json::Map<String, serde_json::Value>,
) -> Result<Option<Vec<String>>, String> {
    let val = obj
        .get("allowed-tools")
        .or_else(|| obj.get("allowed_tools"));
    match val {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::String(text)) => {
            let items: Vec<String> = text.split_whitespace().map(str::to_string).collect();
            Ok(if items.is_empty() { None } else { Some(items) })
        }
        Some(serde_json::Value::Array(values)) => {
            let mut items = Vec::with_capacity(values.len());
            for item in values {
                let Some(text) = item.as_str() else {
                    return Err(
                        "frontmatter field `allowed-tools` must be a string or list of strings"
                            .to_string(),
                    );
                };
                let trimmed = text.trim();
                if !trimmed.is_empty() {
                    items.push(trimmed.to_string());
                }
            }
            Ok(if items.is_empty() { None } else { Some(items) })
        }
        Some(_) => {
            Err("frontmatter field `allowed-tools` must be a string or list of strings".to_string())
        }
    }
}

fn collect_warnings(
    name: &str,
    diag_path: &Path,
    disable_model_invocation: bool,
    disable_slash_command: bool,
    body_bytes: usize,
    body_lines: usize,
) -> Vec<ResourceDiagnostic> {
    let mut warnings = Vec::new();
    if disable_model_invocation && disable_slash_command {
        warnings.push(ResourceDiagnostic::no_entry_point(name, diag_path));
    }
    if body_bytes > WARN_SKILL_BODY_BYTES || body_lines > WARN_SKILL_BODY_LINES {
        warnings.push(ResourceDiagnostic::body_too_large(
            name, diag_path, body_bytes, body_lines,
        ));
    }
    warnings
}

#[derive(Serialize)]
struct CanonicalFrontmatterSnapshot<'a> {
    name: &'a str,
    description: &'a str,
    license: Option<&'a str>,
    compatibility: Option<&'a str>,
    metadata: &'a BTreeMap<String, String>,
    allowed_tools: Option<&'a [String]>,
    extra: &'a BTreeMap<String, serde_json::Value>,
    disable_model_invocation: bool,
    disable_slash_command: bool,
}

/// Compute a deterministic SHA-256 hex digest over canonical JSON of all
/// snapshot-visible skill metadata and invocation fields.
#[allow(clippy::too_many_arguments)]
pub fn compute_frontmatter_digest(
    name: &str,
    description: &str,
    license: Option<&str>,
    compatibility: Option<&str>,
    metadata: &BTreeMap<String, String>,
    allowed_tools: Option<&[String]>,
    extra: &BTreeMap<String, serde_json::Value>,
    disable_model_invocation: bool,
    disable_slash_command: bool,
) -> String {
    let canonical_extra: BTreeMap<String, serde_json::Value> = extra
        .iter()
        .map(|(k, v)| (k.clone(), canonicalize_json(v.clone())))
        .collect();
    let payload = CanonicalFrontmatterSnapshot {
        name,
        description,
        license,
        compatibility,
        metadata,
        allowed_tools,
        extra: &canonical_extra,
        disable_model_invocation,
        disable_slash_command,
    };
    let bytes = serde_json::to_vec(&payload).expect("canonical frontmatter snapshot serializes");
    sha256_hex(&bytes)
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = ring::digest::digest(&ring::digest::SHA256, bytes);
    let mut out = String::with_capacity(digest.as_ref().len() * 2);
    for &byte in digest.as_ref() {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}
