//! Parsing and validation for declarative Lua tool metadata.

use loom_core::{ToolAnnotations, ToolExposure};
use mlua::{Result as LuaResult, Table, Value};

use crate::convert::field;
use crate::isolated::reg_err;

const MAX_NAMESPACE_LEN: usize = 64;
const SCHEMA_ARRAY_KEYWORDS: &[&str] =
    &["required", "anyOf", "oneOf", "allOf", "enum", "prefixItems"];

/// Normalizes empty Lua tables (`{}`) that became empty JSON objects in JSON
/// Schema array keywords into empty JSON arrays (`[]`).
///
/// Literal data keywords (`default`, `const`, `examples`) and `enum` element
/// values are left untouched so object literals remain objects.
pub(crate) fn normalize_json_schema_arrays(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::Object(map) => {
            for (key, child) in map.iter_mut() {
                if SCHEMA_ARRAY_KEYWORDS.contains(&key.as_str()) {
                    if let serde_json::Value::Object(empty) = child
                        && empty.is_empty()
                    {
                        *child = serde_json::Value::Array(Vec::new());
                        continue;
                    }
                    if key == "enum" {
                        continue;
                    }
                }
                if matches!(key.as_str(), "default" | "const" | "examples") {
                    continue;
                }
                normalize_json_schema_arrays(child);
            }
        }
        serde_json::Value::Array(items) => {
            for item in items.iter_mut() {
                normalize_json_schema_arrays(item);
            }
        }
        _ => {}
    }
}

/// Validates a normalized tool JSON Schema at registration time via
/// `loom_core::validate_tool_arguments` so malformed schemas and external
/// `$ref`s fail fast on load instead of on first invocation.
pub(crate) fn validate_tool_schema(
    tool_name: &str,
    schema: &serde_json::Value,
) -> Result<(), String> {
    if let Err(error) =
        loom_core::validate_tool_arguments(tool_name, schema, serde_json::Value::Null)
        && let Some(detail) = error.message.split_once("invalid tool schema: ")
    {
        return Err(format!("invalid `schema`: {}", detail.1));
    }
    Ok(())
}

pub(crate) fn parse_exposure(spec: &Table, context: &str) -> LuaResult<ToolExposure> {
    match field(spec, "exposure") {
        Value::Nil => Ok(ToolExposure::Direct),
        Value::String(value) => match value.to_string_lossy().as_str() {
            "direct" => Ok(ToolExposure::Direct),
            "deferred" => Ok(ToolExposure::Deferred),
            "hidden" => Ok(ToolExposure::Hidden),
            "model_only" => Ok(ToolExposure::ModelOnly),
            other => Err(reg_err(format!(
                "{context}: `exposure` must be one of 'direct', 'deferred', 'hidden', or 'model_only', got `{other}`"
            ))),
        },
        other => Err(reg_err(format!(
            "{context}: `exposure` must be a string, got {}",
            other.type_name()
        ))),
    }
}

pub(crate) fn parse_namespace(spec: &Table, context: &str) -> LuaResult<Option<String>> {
    match field(spec, "namespace") {
        Value::Nil => Ok(None),
        Value::String(value) => {
            let namespace = value.to_string_lossy();
            if namespace.is_empty() {
                return Err(reg_err(format!("{context}: `namespace` must not be empty")));
            }
            if namespace.chars().count() > MAX_NAMESPACE_LEN {
                return Err(reg_err(format!(
                    "{context}: `namespace` must be at most {MAX_NAMESPACE_LEN} characters"
                )));
            }
            if !namespace
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | ':' | '.'))
            {
                return Err(reg_err(format!(
                    "{context}: `namespace` must contain only ASCII letters, digits, '-', '_', ':', or '.'"
                )));
            }
            Ok(Some(namespace))
        }
        other => Err(reg_err(format!(
            "{context}: `namespace` must be a string, got {}",
            other.type_name()
        ))),
    }
}

pub(crate) fn parse_default_active(
    spec: &Table,
    context: &str,
    exposure: ToolExposure,
) -> LuaResult<bool> {
    match field(spec, "default_active") {
        Value::Nil => Ok(!matches!(
            exposure,
            ToolExposure::Deferred | ToolExposure::Hidden
        )),
        Value::Boolean(value) => Ok(value),
        other => Err(reg_err(format!(
            "{context}: `default_active` must be a boolean, got {}",
            other.type_name()
        ))),
    }
}

fn annotation_flag(table: &Table, key: &str, context: &str) -> LuaResult<bool> {
    match field(table, key) {
        Value::Nil => Ok(false),
        Value::Boolean(value) => Ok(value),
        other => Err(reg_err(format!(
            "{context}: `annotations.{key}` must be a boolean, got {}",
            other.type_name()
        ))),
    }
}

fn annotation_string_arg(
    table: &Table,
    key: &str,
    context: &str,
    field_name: &str,
) -> LuaResult<Option<String>> {
    match field(table, key) {
        Value::Nil => Ok(None),
        Value::String(value) => {
            let key = value.to_string_lossy();
            if key.is_empty() {
                return Err(reg_err(format!(
                    "{context}: `annotations.{field_name}` must not be empty"
                )));
            }
            Ok(Some(key.to_string()))
        }
        other => Err(reg_err(format!(
            "{context}: `annotations.{field_name}` must be a string, got {}",
            other.type_name()
        ))),
    }
}

fn annotation_shell_command_arg(table: &Table, context: &str) -> LuaResult<Option<String>> {
    annotation_string_arg(table, "shell_command_arg", context, "shell_command_arg")
}

fn annotation_path_arg(table: &Table, context: &str) -> LuaResult<Option<String>> {
    annotation_string_arg(table, "path_arg", context, "path_arg")
}

fn optional_annotation_flag(table: &Table, key: &str, context: &str) -> LuaResult<Option<bool>> {
    match field(table, key) {
        Value::Nil => Ok(None),
        Value::Boolean(value) => Ok(Some(value)),
        other => Err(reg_err(format!(
            "{context}: `annotations.{key}` must be a boolean, got {}",
            other.type_name()
        ))),
    }
}

pub(crate) fn parse_annotations_with_read_only(
    spec: &Table,
    context: &str,
    explicit_read_only: Option<bool>,
) -> LuaResult<(bool, ToolAnnotations)> {
    match field(spec, "annotations") {
        Value::Nil => {
            let effective = explicit_read_only.unwrap_or(false);
            Ok((
                effective,
                ToolAnnotations {
                    read_only_hint: effective,
                    ..ToolAnnotations::default()
                },
            ))
        }
        Value::Table(table) => {
            let explicit_hint = optional_annotation_flag(&table, "read_only_hint", context)?;
            let effective = match (explicit_read_only, explicit_hint) {
                (Some(ro), Some(hint)) if ro != hint => {
                    return Err(reg_err(format!(
                        "{context}: `read_only` ({ro}) conflicts with `annotations.read_only_hint` ({hint})"
                    )));
                }
                (Some(ro), _) => ro,
                (None, Some(hint)) => hint,
                (None, None) => false,
            };
            Ok((
                effective,
                ToolAnnotations {
                    read_only_hint: effective,
                    destructive_hint: annotation_flag(&table, "destructive_hint", context)?,
                    idempotent_hint: annotation_flag(&table, "idempotent_hint", context)?,
                    open_world_hint: annotation_flag(&table, "open_world_hint", context)?,
                    file_edit_hint: annotation_flag(&table, "file_edit_hint", context)?,
                    shell_command_arg: annotation_shell_command_arg(&table, context)?,
                    workdir_arg: None,
                    path_arg: annotation_path_arg(&table, context)?,
                },
            ))
        }
        other => Err(reg_err(format!(
            "{context}: `annotations` must be a table, got {}",
            other.type_name()
        ))),
    }
}
