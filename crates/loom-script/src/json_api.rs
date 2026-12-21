//! Built-in `loom.json` encode/decode helpers backed by `serde_json`.

use mlua::{Lua, Result as LuaResult, Table, Value};

use crate::convert::{json_to_lua, lua_to_json};

fn json_err(message: impl Into<String>) -> mlua::Error {
    mlua::Error::RuntimeError(message.into())
}

/// Installs `loom.json.encode(val)` and `loom.json.decode(str)` onto `loom`.
pub(crate) fn install_json(lua: &Lua, loom: &Table) -> LuaResult<()> {
    let json = lua.create_table()?;
    let encode = lua.create_function(|_, value: Value| -> LuaResult<String> {
        let converted =
            lua_to_json(value).map_err(|error| json_err(format!("loom.json.encode: {error}")))?;
        serde_json::to_string(&converted)
            .map_err(|error| json_err(format!("loom.json.encode: {error}")))
    })?;
    let decode = lua.create_function(|lua: &Lua, value: Value| -> LuaResult<Value> {
        let raw = match value {
            Value::String(text) => text.to_string_lossy(),
            other => {
                return Err(json_err(format!(
                    "loom.json.decode: expected a string argument, got {}",
                    other.type_name()
                )));
            }
        };
        let parsed: serde_json::Value = serde_json::from_str(&raw)
            .map_err(|error| json_err(format!("loom.json.decode: {error}")))?;
        json_to_lua(lua, &parsed)
    })?;
    json.set("encode", encode)?;
    json.set("decode", decode)?;
    loom.set("json", json)?;
    Ok(())
}
