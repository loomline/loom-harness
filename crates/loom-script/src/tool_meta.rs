//! Parsing and validation for declarative Lua tool metadata.

use loom_core::{ToolAnnotations, ToolExposure};
use mlua::{Result as LuaResult, Table, Value};

use crate::convert::field;
use crate::lua_api::reg_err;

const MAX_NAMESPACE_LEN: usize = 64;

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

pub(crate) fn parse_annotations(spec: &Table, context: &str) -> LuaResult<ToolAnnotations> {
    match field(spec, "annotations") {
        Value::Nil => Ok(ToolAnnotations::default()),
        Value::Table(table) => Ok(ToolAnnotations {
            read_only_hint: annotation_flag(&table, "read_only_hint", context)?,
            destructive_hint: annotation_flag(&table, "destructive_hint", context)?,
            idempotent_hint: annotation_flag(&table, "idempotent_hint", context)?,
            open_world_hint: annotation_flag(&table, "open_world_hint", context)?,
            file_edit_hint: annotation_flag(&table, "file_edit_hint", context)?,
            shell_command_arg: annotation_shell_command_arg(&table, context)?,
            path_arg: annotation_path_arg(&table, context)?,
        }),
        other => Err(reg_err(format!(
            "{context}: `annotations` must be a table, got {}",
            other.type_name()
        ))),
    }
}
