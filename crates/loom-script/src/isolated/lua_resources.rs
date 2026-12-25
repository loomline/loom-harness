//! Resource, slot, and subagent registration APIs installed inside each
//! isolated Lua extension VM.

use std::cell::RefCell;
use std::rc::Rc;

use loom_ext::abi::{
    RESOURCE_REGISTER, ResourceKind, SKILL_REGISTER, SUBAGENT_REGISTER, TEMPLATE_REGISTER,
};
use loom_subagent::decode_subagent_definition;
use mlua::{Lua, Result as LuaResult, Table, Value};
use serde_json::{Map, Value as JsonValue, json};

use crate::convert::{field, lua_to_json};
use crate::isolated::lua_api::{
    IsolatedRegistration, IsolatedSetupState, expect_table, optional_string, reg_err,
    required_string,
};

fn parse_optional_bool_pair(
    table: &Table,
    kebab_key: &str,
    snake_key: &str,
    context: &str,
) -> LuaResult<Option<bool>> {
    let raw = match field(table, kebab_key) {
        Value::Nil => field(table, snake_key),
        other => other,
    };
    match raw {
        Value::Nil => Ok(None),
        Value::Boolean(b) => Ok(Some(b)),
        other => Err(reg_err(format!(
            "{context}: `{kebab_key}` must be a boolean, got {}",
            other.type_name()
        ))),
    }
}

fn parse_optional_table_field(
    table: &Table,
    primary_key: &str,
    alias_key: Option<&str>,
    context: &str,
) -> LuaResult<Option<JsonValue>> {
    let raw = match field(table, primary_key) {
        Value::Nil => match alias_key {
            Some(alias) => field(table, alias),
            None => Value::Nil,
        },
        other => other,
    };
    match raw {
        Value::Nil => Ok(None),
        val @ Value::Table(_) => {
            let json = lua_to_json(val)
                .map_err(|e| reg_err(format!("{context}: invalid `{primary_key}`: {e}")))?;
            match json {
                JsonValue::Object(map) => Ok(Some(JsonValue::Object(map))),
                JsonValue::Array(items) if items.is_empty() => {
                    Ok(Some(JsonValue::Object(Map::new())))
                }
                _ => Err(reg_err(format!(
                    "{context}: `{primary_key}` must be a key-value table"
                ))),
            }
        }
        other => Err(reg_err(format!(
            "{context}: `{primary_key}` must be a table, got {}",
            other.type_name()
        ))),
    }
}

fn parse_optional_allowed_tools(table: &Table, context: &str) -> LuaResult<Option<JsonValue>> {
    let raw = match field(table, "allowed-tools") {
        Value::Nil => field(table, "allowed_tools"),
        other => other,
    };
    match raw {
        Value::Nil => Ok(None),
        Value::String(s) => Ok(Some(JsonValue::String(s.to_string_lossy()))),
        val @ Value::Table(_) => {
            let json = lua_to_json(val)
                .map_err(|e| reg_err(format!("{context}: invalid `allowed-tools`: {e}")))?;
            match json {
                JsonValue::Array(items) => Ok(Some(JsonValue::Array(items))),
                JsonValue::Object(map) if map.is_empty() => Ok(Some(JsonValue::Array(Vec::new()))),
                _ => Err(reg_err(format!(
                    "{context}: `allowed-tools` must be a string or list of strings"
                ))),
            }
        }
        other => Err(reg_err(format!(
            "{context}: `allowed-tools` must be a string or table, got {}",
            other.type_name()
        ))),
    }
}

fn build_skill_metadata(spec: &Table, context: &str) -> LuaResult<JsonValue> {
    let mut meta = Map::new();
    let description = optional_string(spec, "description", context)?;
    meta.insert(
        "description".to_string(),
        JsonValue::String(description.unwrap_or_default()),
    );
    if let Some(license) = optional_string(spec, "license", context)? {
        meta.insert("license".to_string(), JsonValue::String(license));
    }
    if let Some(compatibility) = optional_string(spec, "compatibility", context)? {
        meta.insert(
            "compatibility".to_string(),
            JsonValue::String(compatibility),
        );
    }
    if let Some(metadata_map) = parse_optional_table_field(spec, "metadata", None, context)? {
        meta.insert("metadata".to_string(), metadata_map);
    }
    if let Some(allowed_tools) = parse_optional_allowed_tools(spec, context)? {
        meta.insert("allowed-tools".to_string(), allowed_tools);
    }
    if let Some(disable_model) = parse_optional_bool_pair(
        spec,
        "disable-model-invocation",
        "disable_model_invocation",
        context,
    )? {
        meta.insert(
            "disable-model-invocation".to_string(),
            JsonValue::Bool(disable_model),
        );
    }
    if let Some(disable_slash) = parse_optional_bool_pair(
        spec,
        "disable-slash-command",
        "disable_slash_command",
        context,
    )? {
        meta.insert(
            "disable-slash-command".to_string(),
            JsonValue::Bool(disable_slash),
        );
    }
    if let Some(virtual_resources) = parse_optional_table_field(
        spec,
        "virtual_resources",
        Some("virtual-resources"),
        context,
    )? {
        meta.insert("virtual_resources".to_string(), virtual_resources);
    }
    Ok(JsonValue::Object(meta))
}

/// Installs `register_slot`, `register_skill`, `register_template`, and
/// `register_subagent` on `loom`.
pub(crate) fn install_slot_and_resources(
    lua: &Lua,
    loom: &Table,
    state: &Rc<RefCell<IsolatedSetupState>>,
) -> LuaResult<()> {
    let st = Rc::clone(state);
    loom.set(
        "register_slot",
        lua.create_function(move |_, (slot, value): (Value, Value)| {
            st.borrow().ensure_accepting("loom.register_slot")?;
            let slot = match slot {
                Value::String(s) => s.to_string_lossy(),
                other => {
                    return Err(reg_err(format!(
                        "loom.register_slot: slot name must be a string, got {}",
                        other.type_name()
                    )));
                }
            };
            if slot.trim().is_empty() {
                return Err(reg_err("loom.register_slot: slot name must not be empty"));
            }
            let json = lua_to_json(value)
                .map_err(|e| reg_err(format!("loom.register_slot `{slot}`: {e}")))?;
            st.borrow_mut()
                .registrations
                .push(IsolatedRegistration::CustomSlot { slot, value: json });
            Ok(())
        })?,
    )?;

    let st = Rc::clone(state);
    loom.set(
        "register_skill",
        lua.create_function(move |_, arg: Value| {
            st.borrow().begin_registration_any(
                "loom.register_skill",
                &[SKILL_REGISTER, RESOURCE_REGISTER],
            )?;
            let spec = expect_table(arg, "loom.register_skill")?;
            let name = required_string(&spec, "name", "loom.register_skill")?;
            if name.trim().is_empty() {
                return Err(reg_err("loom.register_skill: `name` must not be empty"));
            }
            let context = format!("loom.register_skill `{name}`");
            let instructions = required_string(&spec, "instructions", &context)?;
            let metadata = build_skill_metadata(&spec, &context)?;
            st.borrow_mut()
                .registrations
                .push(IsolatedRegistration::Resource {
                    kind: ResourceKind::Skill,
                    name,
                    content: instructions,
                    metadata,
                });
            Ok(())
        })?,
    )?;

    let st = Rc::clone(state);
    loom.set(
        "register_template",
        lua.create_function(move |_, arg: Value| {
            st.borrow().begin_registration_any(
                "loom.register_template",
                &[TEMPLATE_REGISTER, RESOURCE_REGISTER],
            )?;
            let spec = expect_table(arg, "loom.register_template")?;
            let name = required_string(&spec, "name", "loom.register_template")?;
            if name.trim().is_empty() {
                return Err(reg_err("loom.register_template: `name` must not be empty"));
            }
            let description = optional_string(&spec, "description", "loom.register_template")?;
            let template = required_string(&spec, "template", "loom.register_template")?;
            st.borrow_mut()
                .registrations
                .push(IsolatedRegistration::Resource {
                    kind: ResourceKind::Prompt,
                    name,
                    content: template,
                    metadata: json!({ "description": description.unwrap_or_default() }),
                });
            Ok(())
        })?,
    )?;

    let st = Rc::clone(state);
    loom.set(
        "register_subagent",
        lua.create_function(move |_, arg: Value| {
            st.borrow()
                .begin_registration("loom.register_subagent", SUBAGENT_REGISTER)?;
            let value =
                lua_to_json(arg).map_err(|e| reg_err(format!("loom.register_subagent: {e}")))?;
            if !value.is_object() {
                return Err(reg_err("loom.register_subagent: expected a table argument"));
            }
            decode_subagent_definition(&value)
                .map_err(|e| reg_err(format!("loom.register_subagent: {}", e.message)))?;
            st.borrow_mut()
                .registrations
                .push(IsolatedRegistration::Subagent(value));
            Ok(())
        })?,
    )?;
    Ok(())
}
