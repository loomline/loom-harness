//! Guarded host session control functions attached to every Lua context table.

use loom_ext::ExtensionContext;
use mlua::{Lua, Result as LuaResult, Table, Value};

fn session_error(what: &str, message: impl Into<String>) -> mlua::Error {
    mlua::Error::RuntimeError(format!("ctx.{what}: {}", message.into()))
}

fn optional_timeout_ms(what: &str, value: Option<Value>) -> LuaResult<Option<u64>> {
    match value {
        None | Some(Value::Nil) => Ok(None),
        Some(Value::Integer(millis)) if millis > 0 => Ok(Some(millis as u64)),
        Some(Value::Number(millis))
            if millis.is_finite()
                && millis.fract() == 0.0
                && millis > 0.0
                && millis <= u64::MAX as f64 =>
        {
            Ok(Some(millis as u64))
        }
        Some(Value::Integer(_) | Value::Number(_)) => {
            Err(session_error(what, "timeout_ms must be a positive integer"))
        }
        Some(other) => Err(session_error(
            what,
            format!("timeout_ms must be a number, got {}", other.type_name()),
        )),
    }
}

fn optional_string(what: &str, field: &str, value: Option<Value>) -> LuaResult<Option<String>> {
    match value {
        None | Some(Value::Nil) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.to_string_lossy())),
        Some(other) => Err(session_error(
            what,
            format!("{field} must be a string or nil, got {}", other.type_name()),
        )),
    }
}

fn required_string(what: &str, field: &str, value: Value) -> LuaResult<String> {
    match value {
        Value::String(text) => Ok(text.to_string_lossy()),
        Value::Nil => Err(session_error(
            what,
            format!("{field} is required and must be a string"),
        )),
        other => Err(session_error(
            what,
            format!("{field} must be a string, got {}", other.type_name()),
        )),
    }
}

/// Adds `is_idle`, `wait_for_idle`, `abort`, `compact`, `fork`,
/// `switch_session`, `navigate_tree`, `reload`, and `shutdown` to a ctx table.
pub(crate) fn attach_session_functions(
    lua: &Lua,
    ctx: &Table,
    context: &ExtensionContext,
) -> LuaResult<()> {
    let idle_context = context.clone();
    ctx.set(
        "is_idle",
        lua.create_function(move |_, ()| -> LuaResult<bool> {
            idle_context
                .is_idle()
                .map_err(|error| session_error("is_idle", error.message))
        })?,
    )?;

    let wait_context = context.clone();
    ctx.set(
        "wait_for_idle",
        lua.create_function(move |_, timeout_ms: Option<Value>| -> LuaResult<bool> {
            let timeout_ms = optional_timeout_ms("wait_for_idle", timeout_ms)?;
            wait_context
                .wait_for_idle(timeout_ms)
                .map_err(|error| session_error("wait_for_idle", error.message))
        })?,
    )?;

    let abort_context = context.clone();
    ctx.set(
        "abort",
        lua.create_function(move |_, ()| -> LuaResult<bool> {
            abort_context
                .abort()
                .map_err(|error| session_error("abort", error.message))?;
            Ok(true)
        })?,
    )?;

    let compact_context = context.clone();
    ctx.set(
        "compact",
        lua.create_function(move |_, instructions: Option<Value>| -> LuaResult<bool> {
            let instructions = optional_string("compact", "instructions", instructions)?;
            compact_context
                .compact(instructions.as_deref())
                .map_err(|error| session_error("compact", error.message))?;
            Ok(true)
        })?,
    )?;

    let fork_context = context.clone();
    ctx.set(
        "fork",
        lua.create_function(move |_, entry_id: Option<Value>| -> LuaResult<bool> {
            let entry_id = optional_string("fork", "entry_id", entry_id)?;
            fork_context
                .fork(entry_id.as_deref())
                .map_err(|error| session_error("fork", error.message))?;
            Ok(true)
        })?,
    )?;

    let switch_context = context.clone();
    ctx.set(
        "switch_session",
        lua.create_function(move |_, session_id: Value| -> LuaResult<bool> {
            let session_id = required_string("switch_session", "session_id", session_id)?;
            switch_context
                .switch_session(&session_id)
                .map_err(|error| session_error("switch_session", error.message))?;
            Ok(true)
        })?,
    )?;

    let navigate_context = context.clone();
    ctx.set(
        "navigate_tree",
        lua.create_function(move |_, entry_id: Value| -> LuaResult<bool> {
            let entry_id = required_string("navigate_tree", "entry_id", entry_id)?;
            navigate_context
                .navigate_tree(&entry_id)
                .map_err(|error| session_error("navigate_tree", error.message))?;
            Ok(true)
        })?,
    )?;

    let reload_context = context.clone();
    ctx.set(
        "reload",
        lua.create_function(move |_, ()| -> LuaResult<bool> {
            reload_context
                .reload()
                .map_err(|error| session_error("reload", error.message))?;
            Ok(true)
        })?,
    )?;

    let shutdown_context = context.clone();
    ctx.set(
        "shutdown",
        lua.create_function(move |_, ()| -> LuaResult<bool> {
            shutdown_context
                .shutdown()
                .map_err(|error| session_error("shutdown", error.message))?;
            Ok(true)
        })?,
    )?;

    Ok(())
}
