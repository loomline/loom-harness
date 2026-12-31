//! Frontmatter and structured-metadata field validation, canonicalization,
//! and digest computation for [`crate::SkillBuilder`].

use std::collections::BTreeMap;
use std::path::{Component, Path};

use serde::Serialize;
use serde_yaml_ng::Value as YamlValue;

use crate::builder::{DiskSkillNameRule, SkillBuildError};
use crate::diagnostics::ResourceDiagnostic;
use crate::frontmatter::ParsedFrontmatter;
use crate::validate::{
    parse_allowed_tools, required_field, validate_skill_description, validate_skill_name,
};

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

/// Maximum entries permitted in an inline skill's `virtual_resources` map.
pub const MAX_VIRTUAL_RESOURCE_ENTRIES: usize = 64;

/// Maximum combined key + value byte size permitted in an inline skill's
/// `virtual_resources` map (64 KiB).
pub const MAX_VIRTUAL_RESOURCE_BYTES: usize = 64 * 1024;

pub(crate) const KNOWN_FRONTMATTER_KEYS: &[&str] = &[
    "name",
    "description",
    "license",
    "compatibility",
    "metadata",
    "allowed-tools",
    "disable-model-invocation",
    "disable-slash-command",
];

pub(crate) const KNOWN_JSON_METADATA_KEYS: &[&str] = &[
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

    let frontmatter_digest = compute_frontmatter_digest(&FrontmatterDigestInput {
        name: &name,
        description: &description,
        license: license.as_deref(),
        compatibility: compatibility.as_deref(),
        metadata: &metadata,
        allowed_tools: allowed_tools.as_deref(),
        extra: &extra,
        disable_model_invocation,
        disable_slash_command,
    });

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

pub(crate) fn parse_optional_license(raw: Option<String>) -> Result<Option<String>, String> {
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

pub(crate) fn parse_optional_compatibility(raw: Option<String>) -> Result<Option<String>, String> {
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

pub(crate) fn normalize_allowed_tools(raw: Option<Vec<String>>) -> Option<Vec<String>> {
    let items: Vec<String> = raw?
        .into_iter()
        .filter_map(|item| {
            let trimmed = item.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        })
        .collect();
    (!items.is_empty()).then_some(items)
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

pub(crate) fn validate_metadata_map(metadata: &BTreeMap<String, String>) -> Result<(), String> {
    if metadata.len() > MAX_SKILL_METADATA_ENTRIES {
        return Err(format!(
            "frontmatter field `metadata` exceeds maximum of {MAX_SKILL_METADATA_ENTRIES} entries"
        ));
    }
    for key in metadata.keys() {
        if key.trim().is_empty() {
            return Err("frontmatter field `metadata` keys must not be empty".to_string());
        }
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

pub(crate) fn validate_extra_map(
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

pub(crate) fn validate_virtual_resources(
    virtual_resources: &BTreeMap<String, String>,
) -> Result<(), String> {
    if virtual_resources.len() > MAX_VIRTUAL_RESOURCE_ENTRIES {
        return Err(format!(
            "skill `virtual_resources` exceeds maximum of {MAX_VIRTUAL_RESOURCE_ENTRIES} entries"
        ));
    }
    let mut total_bytes = 0usize;
    for (key, value) in virtual_resources {
        validate_virtual_resource_key(key)?;
        total_bytes = total_bytes
            .saturating_add(key.len())
            .saturating_add(value.len());
        if total_bytes > MAX_VIRTUAL_RESOURCE_BYTES {
            return Err(format!(
                "skill `virtual_resources` exceeds maximum size of {MAX_VIRTUAL_RESOURCE_BYTES} bytes"
            ));
        }
    }
    Ok(())
}

fn validate_virtual_resource_key(key: &str) -> Result<(), String> {
    if key.trim().is_empty() {
        return Err("skill `virtual_resources` keys must not be empty".to_string());
    }
    if key
        .chars()
        .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
    {
        return Err(format!(
            "invalid virtual resource key `{key}`: must not contain control characters"
        ));
    }
    if key.starts_with('/') || key.starts_with('\\') || Path::new(key).is_absolute() {
        return Err(format!(
            "invalid virtual resource key `{key}`: must be a relative path"
        ));
    }
    let mut has_normal = false;
    for component in Path::new(key).components() {
        match component {
            Component::Normal(_) => has_normal = true,
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!(
                    "invalid virtual resource key `{key}`: path traversal and rooted paths are not allowed"
                ));
            }
        }
    }
    // Reject `..` segments separated by backslashes as well so Windows-style
    // traversal strings cannot slip through on Unix hosts.
    if key.split(['/', '\\']).any(|segment| segment == "..") {
        return Err(format!(
            "invalid virtual resource key `{key}`: path traversal is not allowed"
        ));
    }
    if !has_normal {
        return Err(format!(
            "invalid virtual resource key `{key}`: must name a relative resource path"
        ));
    }
    Ok(())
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

pub(crate) fn canonicalize_json(value: serde_json::Value) -> serde_json::Value {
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

pub(crate) fn parse_json_bool(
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

pub(crate) fn parse_json_optional_string(
    obj: &serde_json::Map<String, serde_json::Value>,
    key: &str,
) -> Result<Option<String>, String> {
    match obj.get(key) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(format!("frontmatter field `{key}` must be a string")),
    }
}

pub(crate) fn parse_json_metadata_map(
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

pub(crate) fn parse_json_allowed_tools(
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
                items.push(text.to_string());
            }
            Ok(normalize_allowed_tools(Some(items)))
        }
        Some(_) => {
            Err("frontmatter field `allowed-tools` must be a string or list of strings".to_string())
        }
    }
}

pub(crate) fn merge_json_virtual_resources(
    obj: &serde_json::Map<String, serde_json::Value>,
    mut virtual_resources: BTreeMap<String, String>,
) -> Result<BTreeMap<String, String>, String> {
    if let Some(raw_vr) = obj
        .get("virtual_resources")
        .or_else(|| obj.get("virtual-resources"))
        && !raw_vr.is_null()
    {
        let Some(vr_map) = raw_vr.as_object() else {
            return Err(
                "skill `virtual_resources` must be an object mapping paths to strings".to_string(),
            );
        };
        if vr_map.len() > MAX_VIRTUAL_RESOURCE_ENTRIES {
            return Err(format!(
                "skill `virtual_resources` exceeds maximum of {MAX_VIRTUAL_RESOURCE_ENTRIES} entries"
            ));
        }
        for (k, v) in vr_map {
            let Some(text) = v.as_str() else {
                return Err(format!("skill `virtual_resources.{k}` must be a string"));
            };
            virtual_resources.insert(k.clone(), text.to_string());
        }
    }
    validate_virtual_resources(&virtual_resources)?;
    Ok(virtual_resources)
}

pub(crate) fn collect_warnings(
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

/// Snapshot-visible skill metadata hashed by [`compute_frontmatter_digest`].
#[derive(Debug, Clone, Copy, Serialize)]
pub struct FrontmatterDigestInput<'a> {
    pub name: &'a str,
    pub description: &'a str,
    pub license: Option<&'a str>,
    pub compatibility: Option<&'a str>,
    pub metadata: &'a BTreeMap<String, String>,
    pub allowed_tools: Option<&'a [String]>,
    pub extra: &'a BTreeMap<String, serde_json::Value>,
    pub disable_model_invocation: bool,
    pub disable_slash_command: bool,
}

/// Compute a deterministic SHA-256 hex digest over canonical JSON of all
/// snapshot-visible skill metadata and invocation fields.
pub fn compute_frontmatter_digest(input: &FrontmatterDigestInput<'_>) -> String {
    let canonical_extra: BTreeMap<String, serde_json::Value> = input
        .extra
        .iter()
        .map(|(k, v)| (k.clone(), canonicalize_json(v.clone())))
        .collect();
    let payload = FrontmatterDigestInput {
        name: input.name,
        description: input.description,
        license: input.license,
        compatibility: input.compatibility,
        metadata: input.metadata,
        allowed_tools: input.allowed_tools,
        extra: &canonical_extra,
        disable_model_invocation: input.disable_model_invocation,
        disable_slash_command: input.disable_slash_command,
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
