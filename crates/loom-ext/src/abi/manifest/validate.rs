//! Structural validation helpers for pure ABI manifests, metadata, resource
//! filters, relative paths, and extension config JSON Schemas.

use std::collections::HashSet;
use std::panic::AssertUnwindSafe;

use loom_core::LoomError;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::manifest_error;

/// Publisher-supplied package metadata. Every field is optional and bounded so
/// manifests cannot smuggle unbounded or control-character data into hosts.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackageMetadata {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub homepage: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repository: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub license: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changelog: Option<String>,
}

impl PackageMetadata {
    pub fn is_empty(&self) -> bool {
        self.homepage.is_none()
            && self.repository.is_none()
            && self.license.is_none()
            && self.changelog.is_none()
    }
}

pub(crate) fn validate_simple_identifier(field: &str, value: &str) -> Result<(), LoomError> {
    if value.is_empty() {
        return Err(manifest_error(format!("field `{field}` must not be empty")));
    }
    if !value
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(manifest_error(format!(
            "field `{field}` `{value}` contains unsupported characters; allowed characters are ASCII letters, digits, `-`, and `_`"
        )));
    }
    Ok(())
}

/// Lexical relative-path guard used for package-relative file references.
/// Rejects absolute paths, Windows drive prefixes, control characters, empty
/// segments, and `..`.
pub(crate) fn validate_relative_path(field: &str, value: &str) -> Result<(), LoomError> {
    let fail = |reason: &str| {
        manifest_error(format!(
            "field `{field}` has invalid relative path `{value}`: {reason}"
        ))
    };
    if value.is_empty() {
        return Err(fail("path must not be empty"));
    }
    if value.contains('\0') {
        return Err(fail("path must not contain NUL"));
    }
    if value.chars().any(char::is_control) {
        return Err(fail("path must not contain control characters"));
    }
    if value.starts_with('/') || value.starts_with('\\') {
        return Err(fail("path must be relative"));
    }
    let bytes = value.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err(fail("path must be relative"));
    }
    let mut has_normal = false;
    for part in value.split(['/', '\\']) {
        match part {
            "" => return Err(fail("path must not contain empty segments")),
            "." => {}
            ".." => return Err(fail("path must not contain `..`")),
            _ => has_normal = true,
        }
    }
    if !has_normal {
        return Err(fail("path must name a file"));
    }
    Ok(())
}

pub(crate) fn validate_relative_path_entries(
    field: &str,
    paths: &[String],
    extension: Option<(&str, &[&str])>,
) -> Result<(), LoomError> {
    let mut seen = HashSet::new();
    for path in paths {
        validate_relative_path(field, path)?;
        if let Some((expected, allowed)) = extension {
            let actual = std::path::Path::new(path)
                .extension()
                .and_then(|ext| ext.to_str())
                .map(|ext| ext.to_ascii_lowercase());
            if !actual.as_deref().is_some_and(|ext| allowed.contains(&ext)) {
                return Err(manifest_error(format!(
                    "field `{field}` path `{path}` must end with {expected}"
                )));
            }
        }
        if !seen.insert(path.as_str()) {
            return Err(manifest_error(format!(
                "field `{field}` contains duplicate path `{path}`"
            )));
        }
    }
    Ok(())
}

pub(crate) fn validate_sha256(value: &str) -> Result<(), LoomError> {
    if value.len() != 64 || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(manifest_error(format!(
            "field `sha256` must be a 64-character hexadecimal string, got `{value}`"
        )));
    }
    Ok(())
}

pub(crate) fn validate_metadata(metadata: &PackageMetadata) -> Result<(), LoomError> {
    for (field, value) in [
        ("homepage", &metadata.homepage),
        ("repository", &metadata.repository),
        ("license", &metadata.license),
        ("changelog", &metadata.changelog),
    ] {
        if let Some(value) = value {
            if value.is_empty() {
                return Err(manifest_error(format!(
                    "field `metadata.{field}` must not be empty"
                )));
            }
            if value.chars().count() > 4096 {
                return Err(manifest_error(format!(
                    "field `metadata.{field}` must be at most 4096 characters"
                )));
            }
            if value.chars().any(char::is_control) {
                return Err(manifest_error(format!(
                    "field `metadata.{field}` must not contain control characters"
                )));
            }
        }
    }
    Ok(())
}

pub(crate) fn validate_resource_filter(rule: &str) -> Result<(), LoomError> {
    let invalid = |reason: String| manifest_error(format!("field `resource_filters` {reason}"));
    let line = rule.trim();
    if line.is_empty() {
        return Err(invalid("rule must not be empty".to_string()));
    }
    let mut chars = line.chars();
    let leader = chars.next();
    let rest = chars.as_str().trim();
    match leader {
        Some('!') => validate_filter_pattern(rest)?,
        Some(leader @ ('+' | '-')) => {
            let colon = rest.find(':');
            let slash = rest.find('/');
            let at = match (colon, slash) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (Some(at), None) | (None, Some(at)) => Some(at),
                (None, None) => None,
            };
            let Some(at) = at else {
                return Err(invalid(format!(
                    "rule `{line}` must be `{leader}<scope>:<pattern>` or `{leader}<scope>/<pattern>`"
                )));
            };
            let scope = rest[..at].trim();
            if !matches!(
                scope,
                "user" | "project" | "package" | "bundled" | "extension" | "all"
            ) {
                return Err(invalid(format!(
                    "rule `{line}` has unknown scope `{scope}`: expected user, project, package, bundled, extension, or all"
                )));
            }
            validate_filter_pattern(rest[at + 1..].trim())?;
        }
        _ => {
            return Err(invalid(format!(
                "rule `{line}` must start with `!`, `+`, or `-`"
            )));
        }
    }
    Ok(())
}

fn validate_filter_pattern(pattern: &str) -> Result<(), LoomError> {
    let invalid = |reason: String| manifest_error(format!("field `resource_filters` {reason}"));
    if pattern.is_empty() {
        return Err(invalid("pattern must not be empty".to_string()));
    }
    if let Some((prefix, rest)) = pattern.split_once('/') {
        if prefix.is_empty() {
            return Err(invalid(format!(
                "pattern `{pattern}` has an empty resource kind prefix"
            )));
        }
        if !matches!(
            prefix,
            "skills" | "prompts" | "themes" | "skill" | "prompt" | "theme" | "*" | "**"
        ) {
            return Err(invalid(format!(
                "pattern `{pattern}` has unknown resource kind `{prefix}`"
            )));
        }
        if rest.is_empty() {
            return Err(invalid(format!(
                "pattern `{pattern}` has an empty resource name pattern"
            )));
        }
    }
    Ok(())
}

/// Compiles and structurally validates a JSON Schema for extension config
/// without validating any config value. Used by static package inspection.
pub fn validate_config_schema(schema: &Value) -> Result<(), LoomError> {
    if !schema.is_object() {
        return Err(LoomError::config(
            "invalid extension config schema: schema must be a JSON object schema",
        ));
    }
    if !schema_declares_object(schema) {
        return Err(LoomError::config(
            "invalid extension config schema: schema must describe a JSON object",
        ));
    }
    let closed = close_object_schemas(schema);
    let compiled =
        std::panic::catch_unwind(AssertUnwindSafe(|| jsonschema::validator_for(&closed)));
    match compiled {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(error)) => Err(LoomError::config(format!(
            "invalid extension config schema: {error}"
        ))),
        Err(_) => Err(LoomError::config(
            "invalid extension config schema: validator panicked",
        )),
    }
}

/// Validates a merged, non-`enabled` extension config object against an
/// optional JSON Schema (draft 2020-12).
///
/// Null or empty configs are always valid. Without a schema only the empty
/// object is accepted, so unknown keys fail closed. Object schemas default
/// missing `additionalProperties` to `false` recursively, unless the schema
/// object is a `$ref` or sets `additionalProperties` explicitly.
pub fn validate_config(schema: Option<&Value>, config: &Value) -> Result<(), LoomError> {
    if config.is_null() {
        return Ok(());
    }
    let Some(object) = config.as_object() else {
        return Err(LoomError::config(
            "invalid extension config: config must be a JSON object",
        ));
    };
    if object.is_empty() {
        return Ok(());
    }
    let Some(schema) = schema else {
        let keys: Vec<&str> = object.keys().map(String::as_str).collect();
        return Err(LoomError::config(format!(
            "invalid extension config: unknown config keys without a config schema: {}",
            keys.join(", ")
        )));
    };
    if !schema.is_object() {
        return Err(LoomError::config(
            "invalid extension config schema: schema must be a JSON object schema",
        ));
    }
    if !schema_declares_object(schema) {
        return Err(LoomError::config(
            "invalid extension config schema: schema must describe a JSON object",
        ));
    }
    let closed = close_object_schemas(schema);
    let compiled =
        std::panic::catch_unwind(AssertUnwindSafe(|| jsonschema::validator_for(&closed)));
    let validator = match compiled {
        Ok(Ok(validator)) => validator,
        Ok(Err(error)) => {
            return Err(LoomError::config(format!(
                "invalid extension config schema: {error}"
            )));
        }
        Err(_) => {
            return Err(LoomError::config(
                "invalid extension config schema: validator panicked",
            ));
        }
    };
    let result = std::panic::catch_unwind(AssertUnwindSafe(|| validator.validate(config)));
    match result {
        Ok(Ok(())) => Ok(()),
        Ok(Err(error)) => Err(LoomError::config(format!(
            "invalid extension config: {error}"
        ))),
        Err(_) => Err(LoomError::config(
            "invalid extension config: validation panicked",
        )),
    }
}

fn schema_declares_object(schema: &Value) -> bool {
    match schema.get("type") {
        Some(Value::String(kind)) => kind == "object",
        Some(Value::Array(kinds)) => kinds.iter().any(|kind| kind.as_str() == Some("object")),
        _ => false,
    }
}

fn is_object_schema_node(map: &Map<String, Value>) -> bool {
    map.contains_key("properties")
        || match map.get("type") {
            Some(Value::String(kind)) => kind == "object",
            Some(Value::Array(kinds)) => kinds.iter().any(|kind| kind.as_str() == Some("object")),
            _ => false,
        }
}

fn close_object_schemas(schema: &Value) -> Value {
    match schema {
        Value::Object(map) => {
            let mut out = Map::new();
            for (key, child) in map {
                let child = match key.as_str() {
                    // Literal instance data, not subschemas.
                    "default" | "const" | "enum" | "examples" => child.clone(),
                    "properties" | "$defs" | "definitions" | "patternProperties"
                    | "dependentSchemas" => match child.as_object() {
                        Some(entries) => Value::Object(
                            entries
                                .iter()
                                .map(|(name, value)| (name.clone(), close_object_schemas(value)))
                                .collect(),
                        ),
                        None => child.clone(),
                    },
                    "dependencies" => match child.as_object() {
                        Some(entries) => Value::Object(
                            entries
                                .iter()
                                .map(|(name, value)| {
                                    let value = if value.is_object() {
                                        close_object_schemas(value)
                                    } else {
                                        value.clone()
                                    };
                                    (name.clone(), value)
                                })
                                .collect(),
                        ),
                        None => child.clone(),
                    },
                    "items" => match child {
                        Value::Array(items) => {
                            Value::Array(items.iter().map(close_object_schemas).collect())
                        }
                        _ => close_object_schemas(child),
                    },
                    _ => close_object_schemas(child),
                };
                out.insert(key.clone(), child);
            }
            if !map.contains_key("$ref")
                && is_object_schema_node(&out)
                && !out.contains_key("additionalProperties")
            {
                out.insert("additionalProperties".to_string(), Value::Bool(false));
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(close_object_schemas).collect()),
        other => other.clone(),
    }
}
