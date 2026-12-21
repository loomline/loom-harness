//! Per-generation runtime error record and Lua helper tables.
//!
//! All Lua state lives inside the generation actor thread; these helpers are
//! called from within that thread only. The error record is shared with Rust
//! adapters so callbacks can record failures from either side.

use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;
use std::sync::Mutex;

use loom_core::{CancellationToken, ToolUpdateSender};
use loom_ext::ExtensionContext;
use mlua::{Function, Lua, Result as LuaResult, Table, Value, Variadic};

use crate::ExtensionError;
use crate::bridge::parse_runtime_input_json;
use crate::convert::{field, json_to_lua, lua_to_json, lua_value_to_text};
use crate::registrations::SetupState;
use crate::session_api::{attach_metadata_functions, attach_session_functions};
use crate::ui::attach_ui_functions;

pub(crate) const CALLBACKS_KEY: &str = "__loom_callbacks";
pub(crate) const APPEND_ENTRY_KEY: &str = "__loom_append_entry";

/// Runtime errors recorded against one extension generation.
#[derive(Default)]
pub(crate) struct RuntimeErrors {
    errors: Mutex<Vec<ExtensionError>>,
}

impl RuntimeErrors {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn record(&self, source: impl Into<String>, message: impl Into<String>) {
        let mut errors = self.errors.lock().unwrap_or_else(|e| e.into_inner());
        errors.push(ExtensionError {
            source: source.into(),
            message: message.into(),
        });
    }

    pub(crate) fn take(&self) -> Vec<ExtensionError> {
        let mut errors = self.errors.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut *errors)
    }
}

/// Looks up a callback function stored in the hidden callbacks table.
pub(crate) fn callback(lua: &Lua, key: &str) -> LuaResult<Function> {
    let callbacks: Table = lua.named_registry_value(CALLBACKS_KEY)?;
    match callbacks.get::<Value>(key)? {
        Value::Function(func) => Ok(func),
        Value::Nil => Err(mlua::Error::RuntimeError(format!(
            "extension callback `{key}` is not registered"
        ))),
        other => Err(mlua::Error::RuntimeError(format!(
            "extension callback `{key}` is not a function (got {})",
            other.type_name()
        ))),
    }
}

pub(crate) fn append_entry_function(lua: &Lua) -> LuaResult<Option<Function>> {
    match lua.named_registry_value::<Value>(APPEND_ENTRY_KEY)? {
        Value::Function(func) => Ok(Some(func)),
        Value::Nil => Ok(None),
        other => Err(mlua::Error::RuntimeError(format!(
            "registry entry `{APPEND_ENTRY_KEY}` is not a function (got {})",
            other.type_name()
        ))),
    }
}

pub(crate) fn log_function(lua: &Lua) -> LuaResult<Function> {
    lua.create_function(|_, args: Variadic<Value>| -> LuaResult<()> {
        let parts: Vec<String> = args.iter().map(lua_value_to_text).collect();
        match parts.as_slice() {
            [] => {}
            [message] => eprintln!("[extension] {message}"),
            many => {
                if let Some((message, levels)) = many.split_last() {
                    eprintln!("[extension] {}: {message}", levels.join(" "));
                }
            }
        }
        Ok(())
    })
}

fn set_path_fields(table: &Table, workspace: &Path, config_dir: Option<&Path>) -> LuaResult<()> {
    table.set("workspace", workspace.to_string_lossy().into_owned())?;
    match config_dir {
        Some(dir) => table.set("config_dir", dir.to_string_lossy().into_owned())?,
        None => table.set("config_dir", Value::Nil)?,
    }
    Ok(())
}

fn optional_field_string(table: &Table, key: &str, what: &str) -> Result<Option<String>, String> {
    match field(table, key) {
        Value::Nil => Ok(None),
        Value::String(value) => Ok(Some(value.to_string_lossy())),
        other => Err(format!(
            "{what}: `{key}` must be a string, got {}",
            other.type_name()
        )),
    }
}

/// Adds the goal-era bridge surfaces (`config`, scope fields, `session`,
/// `read_entries`, `request_input`) shared by every callback and tool context.
fn attach_context_bridge(lua: &Lua, ctx: &Table, context: &ExtensionContext) -> LuaResult<()> {
    let config = match context.config() {
        Some(value) if !value.is_null() => json_to_lua(lua, value)?,
        _ => Value::Table(lua.create_table()?),
    };
    ctx.set("config", config)?;

    if let Some(scope) = context.scope() {
        let scope_json = serde_json::to_value(scope).map_err(|error| {
            mlua::Error::RuntimeError(format!("failed to serialize execution scope: {error}"))
        })?;
        let scope_table = match json_to_lua(lua, &scope_json)? {
            Value::Table(table) => table,
            _ => lua.create_table()?,
        };
        if let Some(map) = scope_json.as_object() {
            for (key, value) in map {
                ctx.set(key.as_str(), json_to_lua(lua, value)?)?;
            }
        }
        ctx.set("scope", scope_table)?;
    }

    let session = lua.create_table()?;
    let messages_context = context.clone();
    session.set(
        "messages",
        lua.create_function(move |lua, ()| -> LuaResult<Value> {
            let messages = messages_context.session_messages().map_err(|error| {
                mlua::Error::RuntimeError(format!("ctx.session.messages: {}", error.message))
            })?;
            let json = serde_json::to_value(messages).map_err(|error| {
                mlua::Error::RuntimeError(format!(
                    "ctx.session.messages: failed to serialize messages: {error}"
                ))
            })?;
            json_to_lua(lua, &json)
        })?,
    )?;
    ctx.set("session", session)?;

    let read_context = context.clone();
    ctx.set(
        "read_entries",
        lua.create_function(move |lua, arg: Option<Value>| -> LuaResult<Value> {
            let (namespace, after) = match arg {
                None | Some(Value::Nil) => (None, None),
                Some(Value::Table(table)) => (
                    optional_field_string(&table, "namespace", "ctx.read_entries")
                        .map_err(mlua::Error::RuntimeError)?,
                    optional_field_string(&table, "after", "ctx.read_entries")
                        .map_err(mlua::Error::RuntimeError)?,
                ),
                Some(other) => {
                    return Err(mlua::Error::RuntimeError(format!(
                        "ctx.read_entries: expected a table argument, got {}",
                        other.type_name()
                    )));
                }
            };
            let entries = read_context
                .read_entries(namespace.as_deref(), after.as_deref())
                .map_err(|error| {
                    mlua::Error::RuntimeError(format!("ctx.read_entries: {}", error.message))
                })?;
            let json = serde_json::to_value(entries).map_err(|error| {
                mlua::Error::RuntimeError(format!(
                    "ctx.read_entries: failed to serialize entries: {error}"
                ))
            })?;
            json_to_lua(lua, &json)
        })?,
    )?;

    let input_context = context.clone();
    ctx.set(
        "request_input",
        lua.create_function(move |_, arg: Value| -> LuaResult<String> {
            let json = lua_to_json(arg).map_err(|error| {
                mlua::Error::RuntimeError(format!("ctx.request_input: {error}"))
            })?;
            let request = parse_runtime_input_json(json).map_err(|error| {
                mlua::Error::RuntimeError(format!("ctx.request_input: {error}"))
            })?;
            input_context.request_input(request).map_err(|error| {
                mlua::Error::RuntimeError(format!("ctx.request_input: {}", error.message))
            })
        })?,
    )?;
    attach_session_functions(lua, ctx, context)?;
    attach_metadata_functions(lua, ctx, context)?;
    crate::jobs_api::attach_job_context_functions(lua, ctx, context)?;
    Ok(())
}

fn base_ctx_table(
    lua: &Lua,
    workspace: &Path,
    config_dir: Option<&Path>,
    append_entry: Option<Function>,
    context: &ExtensionContext,
    state: &Rc<RefCell<SetupState>>,
) -> LuaResult<Table> {
    let ctx = lua.create_table()?;
    set_path_fields(&ctx, workspace, config_dir)?;
    ctx.set("log", log_function(lua)?)?;
    if let Some(append_entry) = append_entry {
        ctx.set("append_entry", append_entry)?;
    }
    attach_ui_functions(lua, &ctx, context)?;
    attach_context_bridge(lua, &ctx, context)?;
    crate::nested_tool::attach_execute_tool(lua, &ctx, context, state, workspace, config_dir)?;
    Ok(ctx)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn tool_ctx_table(
    lua: &Lua,
    call_id: &str,
    tool_name: &str,
    workspace: &Path,
    config_dir: Option<&Path>,
    cancel: CancellationToken,
    updates: Option<ToolUpdateSender>,
    append_entry: Option<Function>,
    context: &ExtensionContext,
    state: &Rc<RefCell<SetupState>>,
) -> LuaResult<Table> {
    let ctx = lua.create_table()?;
    ctx.set("tool_call_id", call_id)?;
    ctx.set("tool_name", tool_name)?;
    set_path_fields(&ctx, workspace, config_dir)?;
    ctx.set(
        "is_cancelled",
        lua.create_function(move |_, ()| Ok(cancel.is_cancelled()))?,
    )?;
    ctx.set(
        "emit_update",
        lua.create_function(move |_, value: Value| -> LuaResult<bool> {
            let Some(updates) = updates.as_ref() else {
                return Ok(false);
            };
            let json = lua_to_json(value)
                .map_err(|e| mlua::Error::RuntimeError(format!("emit_update: {e}")))?;
            Ok(updates.send(json))
        })?,
    )?;
    ctx.set("log", log_function(lua)?)?;
    if let Some(append_entry) = append_entry {
        ctx.set("append_entry", append_entry)?;
    }
    attach_ui_functions(lua, &ctx, context)?;
    attach_context_bridge(lua, &ctx, context)?;
    crate::nested_tool::attach_execute_tool(lua, &ctx, context, state, workspace, config_dir)?;
    Ok(ctx)
}

pub(crate) fn command_ctx_table(
    lua: &Lua,
    workspace: &Path,
    config_dir: Option<&Path>,
    append_entry: Option<Function>,
    context: &ExtensionContext,
    state: &Rc<RefCell<SetupState>>,
) -> LuaResult<Table> {
    base_ctx_table(lua, workspace, config_dir, append_entry, context, state)
}

pub(crate) fn callback_ctx_table(
    lua: &Lua,
    workspace: &Path,
    config_dir: Option<&Path>,
    append_entry: Option<Function>,
    context: &ExtensionContext,
    state: &Rc<RefCell<SetupState>>,
) -> LuaResult<Table> {
    base_ctx_table(lua, workspace, config_dir, append_entry, context, state)
}
