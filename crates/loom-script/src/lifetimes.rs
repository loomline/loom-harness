//! Lua bridge for extension data lifetimes: generation-scoped ephemeral values
//! and host-backed persistent cache entries.

use std::cell::RefCell;
use std::rc::Rc;

use mlua::{Lua, Result as LuaResult, Table, Value};
use serde_json::Value as JsonValue;

use crate::convert::{json_to_lua, lua_to_json};
use crate::lua_api::{current_context, reg_err};
use crate::registrations::SetupState;

fn key_arg(what: &str, value: Value) -> LuaResult<String> {
    match value {
        Value::String(key) if !key.to_string_lossy().is_empty() => Ok(key.to_string_lossy()),
        Value::String(_) | Value::Nil => {
            Err(reg_err(format!("{what}: key must be a non-empty string")))
        }
        other => Err(reg_err(format!(
            "{what}: key must be a string, got {}",
            other.type_name()
        ))),
    }
}

fn value_arg(what: &str, value: Value) -> LuaResult<JsonValue> {
    if matches!(value, Value::Nil) {
        return Err(reg_err(format!("{what}: value is required")));
    }
    lua_to_json(value).map_err(|error| reg_err(format!("{what}: invalid value: {error}")))
}

fn install_ephemeral(lua: &Lua, table: &Table, state: &Rc<RefCell<SetupState>>) -> LuaResult<()> {
    let state_ref = Rc::clone(state);
    table.set(
        "set",
        lua.create_function(move |_, (key, value): (Value, Value)| -> LuaResult<bool> {
            let context = current_context(&state_ref, "loom.ephemeral.set")?;
            let key = key_arg("loom.ephemeral.set", key)?;
            let value = value_arg("loom.ephemeral.set", value)?;
            context
                .ephemeral_set(&key, value)
                .map_err(|error| reg_err(format!("loom.ephemeral.set: {}", error.message)))?;
            Ok(true)
        })?,
    )?;

    let state_ref = Rc::clone(state);
    table.set(
        "get",
        lua.create_function(move |lua, key: Value| -> LuaResult<Value> {
            let context = current_context(&state_ref, "loom.ephemeral.get")?;
            let key = key_arg("loom.ephemeral.get", key)?;
            let value = context
                .ephemeral_get(&key)
                .map_err(|error| reg_err(format!("loom.ephemeral.get: {}", error.message)))?;
            match value {
                Some(value) => json_to_lua(lua, &value)
                    .map_err(|error| reg_err(format!("loom.ephemeral.get: {error}"))),
                None => Ok(Value::Nil),
            }
        })?,
    )?;

    let state_ref = Rc::clone(state);
    table.set(
        "delete",
        lua.create_function(move |_, key: Value| -> LuaResult<bool> {
            let context = current_context(&state_ref, "loom.ephemeral.delete")?;
            let key = key_arg("loom.ephemeral.delete", key)?;
            context
                .ephemeral_delete(&key)
                .map_err(|error| reg_err(format!("loom.ephemeral.delete: {}", error.message)))
        })?,
    )?;

    let state_ref = Rc::clone(state);
    table.set(
        "clear",
        lua.create_function(move |_, ()| -> LuaResult<bool> {
            let context = current_context(&state_ref, "loom.ephemeral.clear")?;
            context
                .ephemeral_clear()
                .map_err(|error| reg_err(format!("loom.ephemeral.clear: {}", error.message)))?;
            Ok(true)
        })?,
    )?;
    Ok(())
}

fn install_cache(lua: &Lua, table: &Table, state: &Rc<RefCell<SetupState>>) -> LuaResult<()> {
    let state_ref = Rc::clone(state);
    table.set(
        "set",
        lua.create_function(move |_, (key, value): (Value, Value)| -> LuaResult<bool> {
            let context = current_context(&state_ref, "loom.cache.set")?;
            let key = key_arg("loom.cache.set", key)?;
            let value = value_arg("loom.cache.set", value)?;
            context
                .cache_set(&key, value)
                .map_err(|error| reg_err(format!("loom.cache.set: {}", error.message)))?;
            Ok(true)
        })?,
    )?;

    let state_ref = Rc::clone(state);
    table.set(
        "get",
        lua.create_function(move |lua, key: Value| -> LuaResult<Value> {
            let context = current_context(&state_ref, "loom.cache.get")?;
            let key = key_arg("loom.cache.get", key)?;
            let value = context
                .cache_get(&key)
                .map_err(|error| reg_err(format!("loom.cache.get: {}", error.message)))?;
            match value {
                Some(value) => json_to_lua(lua, &value)
                    .map_err(|error| reg_err(format!("loom.cache.get: {error}"))),
                None => Ok(Value::Nil),
            }
        })?,
    )?;

    let state_ref = Rc::clone(state);
    table.set(
        "delete",
        lua.create_function(move |_, key: Value| -> LuaResult<bool> {
            let context = current_context(&state_ref, "loom.cache.delete")?;
            let key = key_arg("loom.cache.delete", key)?;
            context
                .cache_delete(&key)
                .map_err(|error| reg_err(format!("loom.cache.delete: {}", error.message)))
        })?,
    )?;

    let state_ref = Rc::clone(state);
    table.set(
        "list",
        lua.create_function(move |lua, ()| -> LuaResult<Value> {
            let context = current_context(&state_ref, "loom.cache.list")?;
            let keys = context
                .cache_list()
                .map_err(|error| reg_err(format!("loom.cache.list: {}", error.message)))?;
            let keys = JsonValue::Array(keys.into_iter().map(JsonValue::String).collect());
            json_to_lua(lua, &keys).map_err(|error| reg_err(format!("loom.cache.list: {error}")))
        })?,
    )?;
    Ok(())
}

/// Installs `loom.ephemeral` and `loom.cache`.
pub(crate) fn install_lifetimes(
    lua: &Lua,
    loom: &Table,
    state: &Rc<RefCell<SetupState>>,
) -> LuaResult<()> {
    let ephemeral = lua.create_table()?;
    install_ephemeral(lua, &ephemeral, state)?;
    loom.set("ephemeral", ephemeral)?;

    let cache = lua.create_table()?;
    install_cache(lua, &cache, state)?;
    loom.set("cache", cache)?;
    Ok(())
}
