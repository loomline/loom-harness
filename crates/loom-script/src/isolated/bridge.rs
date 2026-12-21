//! Host-service bridge installed inside each isolated per-extension VM.
//!
//! Routes `loom.bus.publish`, `loom.cache.*`, `loom.ui.*`, `loom.append_entry`,
//! `loom.set_state`, `ctx.invoke`, `ctx.request_input`, `ctx.execute_tool`, and
//! `ctx.wait_for_idle` through [`loom_ext::abi::HostServiceRouter`].

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Instant;

use loom_core::CancellationToken;
use loom_ext::abi::{
    SERVICE_BUS, SERVICE_CACHE, SERVICE_INPUT_ADMISSION, SERVICE_NESTED_TOOL,
    SERVICE_SESSION_CONTROL, SERVICE_SESSION_LOG, SERVICE_UI, ServiceCall,
};
use mlua::{Function, Lua, Result as LuaResult, Table, Value, Variadic};
use serde_json::{Value as JsonValue, json};

use crate::convert::{field, json_to_lua, lua_to_json, lua_value_to_text};
use crate::isolated::lua_api::{
    IsolatedRegistration, IsolatedSetupState, expect_table, optional_string, reg_err,
    store_callback,
};
use crate::runtime::APPEND_ENTRY_KEY;
use crate::thread_bridge::block_on_context;

fn invoke_router(
    state: &Rc<RefCell<IsolatedSetupState>>,
    what: &str,
    service: &str,
    method: &str,
    params: JsonValue,
    cancel_override: Option<CancellationToken>,
) -> LuaResult<JsonValue> {
    let (extension_id, generation, router, active) = {
        let st = state.borrow();
        (
            st.extension_id.clone(),
            st.generation,
            Arc::clone(&st.router),
            st.active_call(what)?,
        )
    };
    let cancel = cancel_override.unwrap_or_else(|| active.cancel.clone());
    let call = ServiceCall {
        extension_id,
        generation,
        scope: active.scope,
        cancel,
        service: service.to_string(),
        method: method.to_string(),
        params,
    };
    block_on_context(what, async move {
        router.invoke(call).await.map_err(|e| e.to_loom_error())
    })
}

fn invoke_router_with_deadline(
    state: &Rc<RefCell<IsolatedSetupState>>,
    what: &str,
    service: &str,
    method: &str,
    params: JsonValue,
) -> LuaResult<JsonValue> {
    let (extension_id, generation, router, active, callback_timeout) = {
        let st = state.borrow();
        (
            st.extension_id.clone(),
            st.generation,
            Arc::clone(&st.router),
            st.active_call(what)?,
            st.callback_timeout,
        )
    };
    let child_cancel = active.cancel.child_token();
    let cancel_for_timeout = child_cancel.clone();
    let remaining = active
        .deadline
        .map(|at| at.saturating_duration_since(Instant::now()))
        .unwrap_or(callback_timeout);
    let call = ServiceCall {
        extension_id,
        generation,
        scope: active.scope,
        cancel: child_cancel,
        service: service.to_string(),
        method: method.to_string(),
        params,
    };
    block_on_context(what, async move {
        if remaining.is_zero() {
            cancel_for_timeout.cancel();
            return Err(loom_core::LoomError::new(
                loom_core::ErrorKind::Timeout,
                format!(
                    "extension callback timed out after {} ms",
                    callback_timeout.as_millis()
                ),
            ));
        }
        match tokio::time::timeout(remaining, router.invoke(call)).await {
            Ok(result) => result.map_err(|e| e.to_loom_error()),
            Err(_) => {
                cancel_for_timeout.cancel();
                Err(loom_core::LoomError::new(
                    loom_core::ErrorKind::Timeout,
                    format!(
                        "extension callback timed out after {} ms",
                        callback_timeout.as_millis()
                    ),
                ))
            }
        }
    })
}

fn log_function(lua: &Lua) -> LuaResult<Function> {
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

pub(crate) fn install_bus(
    lua: &Lua,
    loom: &Table,
    state: &Rc<RefCell<IsolatedSetupState>>,
) -> LuaResult<()> {
    let bus = lua.create_table()?;
    let st = Rc::clone(state);
    bus.set(
        "subscribe",
        lua.create_function(move |lua, (topic, callback): (Value, Value)| {
            st.borrow().ensure_accepting("loom.bus.subscribe")?;
            let topic = match topic {
                Value::String(s) => s.to_string_lossy(),
                other => {
                    return Err(reg_err(format!(
                        "loom.bus.subscribe: topic must be a string, got {}",
                        other.type_name()
                    )));
                }
            };
            if topic.trim().is_empty() {
                return Err(reg_err("loom.bus.subscribe: topic must not be empty"));
            }
            let func = match callback {
                Value::Function(f) => f,
                other => {
                    return Err(reg_err(format!(
                        "loom.bus.subscribe: callback must be a function, got {}",
                        other.type_name()
                    )));
                }
            };
            let key = st.borrow_mut().next_key("bus", &topic);
            store_callback(lua, &key, func)?;
            st.borrow_mut()
                .registrations
                .push(IsolatedRegistration::Bus {
                    topic,
                    callback_key: key,
                });
            Ok(())
        })?,
    )?;

    let st = Rc::clone(state);
    bus.set(
        "publish",
        lua.create_function(move |lua, (topic, payload): (Value, Value)| {
            let topic = match topic {
                Value::String(s) => s.to_string_lossy(),
                other => {
                    return Err(reg_err(format!(
                        "loom.bus.publish: topic must be a string, got {}",
                        other.type_name()
                    )));
                }
            };
            let payload_json = match payload {
                Value::Nil => JsonValue::Null,
                other => {
                    lua_to_json(other).map_err(|e| reg_err(format!("loom.bus.publish: {e}")))?
                }
            };
            let out = invoke_router(
                &st,
                "loom.bus.publish",
                SERVICE_BUS,
                "publish",
                json!({ "topic": topic, "payload": payload_json }),
                None,
            )?;
            json_to_lua(lua, &out)
        })?,
    )?;

    loom.set("bus", bus)?;
    Ok(())
}

pub(crate) fn install_cache(
    lua: &Lua,
    loom: &Table,
    state: &Rc<RefCell<IsolatedSetupState>>,
) -> LuaResult<()> {
    let cache = lua.create_table()?;
    let st = Rc::clone(state);
    cache.set(
        "get",
        lua.create_function(move |lua, key: Value| {
            let key = match key {
                Value::String(s) => s.to_string_lossy(),
                other => {
                    return Err(reg_err(format!(
                        "loom.cache.get: key must be a string, got {}",
                        other.type_name()
                    )));
                }
            };
            let out = invoke_router(
                &st,
                "loom.cache.get",
                SERVICE_CACHE,
                "get",
                json!({ "key": key }),
                None,
            )?;
            if out.is_null() {
                Ok(Value::Nil)
            } else {
                json_to_lua(lua, &out)
            }
        })?,
    )?;
    let st = Rc::clone(state);
    cache.set(
        "set",
        lua.create_function(move |_, (key, value): (Value, Value)| {
            let key = match key {
                Value::String(s) => s.to_string_lossy(),
                other => {
                    return Err(reg_err(format!(
                        "loom.cache.set: key must be a string, got {}",
                        other.type_name()
                    )));
                }
            };
            let value_json =
                lua_to_json(value).map_err(|e| reg_err(format!("loom.cache.set: {e}")))?;
            invoke_router(
                &st,
                "loom.cache.set",
                SERVICE_CACHE,
                "set",
                json!({ "key": key, "value": value_json }),
                None,
            )?;
            Ok(())
        })?,
    )?;
    let st = Rc::clone(state);
    cache.set(
        "delete",
        lua.create_function(move |lua, key: Value| {
            let key = match key {
                Value::String(s) => s.to_string_lossy(),
                other => {
                    return Err(reg_err(format!(
                        "loom.cache.delete: key must be a string, got {}",
                        other.type_name()
                    )));
                }
            };
            let out = invoke_router(
                &st,
                "loom.cache.delete",
                SERVICE_CACHE,
                "delete",
                json!({ "key": key }),
                None,
            )?;
            json_to_lua(lua, &out)
        })?,
    )?;
    loom.set("cache", cache)?;
    Ok(())
}

pub(crate) fn install_ui(
    lua: &Lua,
    loom: &Table,
    state: &Rc<RefCell<IsolatedSetupState>>,
) -> LuaResult<()> {
    let ui = lua.create_table()?;
    for (lua_name, method) in [
        ("descriptor", "set_descriptor"),
        ("remove_descriptor", "remove_descriptor"),
        ("render_descriptor", "set_render_descriptor"),
        ("remove_render_descriptor", "remove_render_descriptor"),
        ("clear_descriptors", "clear_descriptors"),
        ("declare_resource", "declare_resource"),
        ("withdraw_resource", "withdraw_resource"),
    ] {
        let st = Rc::clone(state);
        let what = format!("loom.ui.{lua_name}");
        ui.set(
            lua_name,
            lua.create_function(move |lua, arg: Value| {
                let params = match arg {
                    Value::Nil => json!({}),
                    other => lua_to_json(other).map_err(|e| reg_err(format!("{what}: {e}")))?,
                };
                let out = invoke_router(&st, &what, SERVICE_UI, method, params, None)?;
                json_to_lua(lua, &out)
            })?,
        )?;
    }
    loom.set("ui", ui)?;
    Ok(())
}

pub(crate) fn install_session_helpers(
    lua: &Lua,
    loom: &Table,
    state: &Rc<RefCell<IsolatedSetupState>>,
) -> LuaResult<()> {
    let st = Rc::clone(state);
    let append_entry = lua.create_function(move |_, arg: Value| -> LuaResult<String> {
        let options = expect_table(arg, "loom.append_entry")?;
        let namespace = optional_string(&options, "namespace", "loom.append_entry")?
            .unwrap_or_else(|| "extension".to_string());
        if namespace.is_empty() {
            return Err(reg_err("loom.append_entry: `namespace` must not be empty"));
        }
        let data = field(&options, "data");
        if matches!(data, Value::Nil) {
            return Err(reg_err("loom.append_entry: `data` is required"));
        }
        let data_json =
            lua_to_json(data).map_err(|e| reg_err(format!("loom.append_entry: {e}")))?;
        let out = invoke_router(
            &st,
            "loom.append_entry",
            SERVICE_SESSION_LOG,
            "append_entry",
            json!({ "namespace": namespace, "data": data_json }),
            None,
        )?;
        Ok(out
            .as_str()
            .map(str::to_string)
            .unwrap_or_else(|| out.to_string()))
    })?;
    // Store in registry so mutating the global `loom` table cannot hijack ctx.append_entry.
    lua.set_named_registry_value(APPEND_ENTRY_KEY, append_entry.clone())?;
    loom.set("append_entry", append_entry)?;

    let st = Rc::clone(state);
    loom.set(
        "set_state",
        lua.create_function(move |lua, arg: Value| {
            let params = lua_to_json(arg).map_err(|e| reg_err(format!("loom.set_state: {e}")))?;
            let out = invoke_router(
                &st,
                "loom.set_state",
                SERVICE_SESSION_LOG,
                "set_state",
                params,
                None,
            )?;
            json_to_lua(lua, &out)
        })?,
    )?;
    Ok(())
}

/// Builds the callback/tool/command `ctx` table backed by `HostServiceRouter`.
pub(crate) fn build_isolated_ctx(
    lua: &Lua,
    state: &Rc<RefCell<IsolatedSetupState>>,
    call_id: Option<&str>,
    tool_name: Option<&str>,
) -> LuaResult<Table> {
    let ctx = lua.create_table()?;
    let active = state.borrow().active_call("ctx")?;
    let config = state.borrow().config.clone();
    let root_dir = state.borrow().root_dir.clone();

    if let Some(call_id) = call_id {
        ctx.set("tool_call_id", call_id)?;
    }
    if let Some(tool_name) = tool_name {
        ctx.set("tool_name", tool_name)?;
    }
    if let Some(workspace) = &active.scope.workspace {
        ctx.set("workspace", workspace.to_string_lossy().into_owned())?;
    } else if let Some(root) = root_dir {
        ctx.set("extension_dir", root.to_string_lossy().into_owned())?;
    }
    ctx.set("config", json_to_lua(lua, &config)?)?;
    let scope_json = serde_json::to_value(&active.scope)
        .map_err(|e| reg_err(format!("failed to serialize scope: {e}")))?;
    ctx.set("scope", json_to_lua(lua, &scope_json)?)?;
    ctx.set("log", log_function(lua)?)?;

    if let Value::Function(append_entry) = lua.named_registry_value::<Value>(APPEND_ENTRY_KEY)? {
        ctx.set("append_entry", append_entry)?;
    }

    let cancel_for_check = active.cancel.clone();
    ctx.set(
        "is_cancelled",
        lua.create_function(move |_, ()| Ok(cancel_for_check.is_cancelled()))?,
    )?;

    let updates = active.updates.clone();
    ctx.set(
        "emit_update",
        lua.create_function(move |_, value: Value| -> LuaResult<bool> {
            let Some(updates) = updates.as_ref() else {
                return Ok(false);
            };
            let json = lua_to_json(value).map_err(|e| reg_err(format!("ctx.emit_update: {e}")))?;
            Ok(updates.send(json))
        })?,
    )?;

    attach_router_ctx_methods(lua, &ctx, state)?;
    Ok(ctx)
}

fn attach_router_ctx_methods(
    lua: &Lua,
    ctx: &Table,
    state: &Rc<RefCell<IsolatedSetupState>>,
) -> LuaResult<()> {
    let st = Rc::clone(state);
    ctx.set(
        "invoke",
        lua.create_function(
            move |lua, (service, method, params): (Value, Value, Option<Value>)| {
                let service = match service {
                    Value::String(s) => s.to_string_lossy(),
                    other => {
                        return Err(reg_err(format!(
                            "ctx.invoke: service must be a string, got {}",
                            other.type_name()
                        )));
                    }
                };
                let method = match method {
                    Value::String(s) => s.to_string_lossy(),
                    other => {
                        return Err(reg_err(format!(
                            "ctx.invoke: method must be a string, got {}",
                            other.type_name()
                        )));
                    }
                };
                let params_json = match params {
                    None | Some(Value::Nil) => json!({}),
                    Some(other) => {
                        lua_to_json(other).map_err(|e| reg_err(format!("ctx.invoke: {e}")))?
                    }
                };
                let out = invoke_router(&st, "ctx.invoke", &service, &method, params_json, None)?;
                json_to_lua(lua, &out)
            },
        )?,
    )?;

    let st = Rc::clone(state);
    ctx.set(
        "request_input",
        lua.create_function(move |lua, arg: Value| {
            let params =
                lua_to_json(arg).map_err(|e| reg_err(format!("ctx.request_input: {e}")))?;
            let out = invoke_router(
                &st,
                "ctx.request_input",
                SERVICE_INPUT_ADMISSION,
                "request_input",
                params,
                None,
            )?;
            json_to_lua(lua, &out)
        })?,
    )?;

    let st = Rc::clone(state);
    ctx.set(
        "wait_for_idle",
        lua.create_function(move |lua, timeout_ms: Option<Value>| {
            let params = match timeout_ms {
                None | Some(Value::Nil) => json!({}),
                Some(Value::Integer(ms)) if ms >= 0 => json!({ "timeout_ms": ms }),
                Some(Value::Number(ms)) if ms >= 0.0 => json!({ "timeout_ms": ms }),
                Some(other) => {
                    return Err(reg_err(format!(
                        "ctx.wait_for_idle: timeout_ms must be a non-negative number, got {}",
                        other.type_name()
                    )));
                }
            };
            let out = invoke_router_with_deadline(
                &st,
                "ctx.wait_for_idle",
                SERVICE_SESSION_CONTROL,
                "wait_for_idle",
                params,
            )?;
            json_to_lua(lua, &out)
        })?,
    )?;

    let st = Rc::clone(state);
    ctx.set(
        "execute_tool",
        lua.create_function(
            move |lua, (name, args, options): (Value, Option<Value>, Option<Value>)| {
                let tool_name = match name {
                    Value::String(s) => {
                        let name = s.to_string_lossy();
                        if name.trim().is_empty() {
                            return Err(reg_err("ctx.execute_tool: `name` must not be empty"));
                        }
                        name
                    }
                    other => {
                        return Err(reg_err(format!(
                            "ctx.execute_tool: `name` must be a string, got {}",
                            other.type_name()
                        )));
                    }
                };
                // Default omitted, nil, or JSON null args to `{}` so object-schema tools match.
                let arguments = match args {
                    None | Some(Value::Nil) => json!({}),
                    Some(other) => match lua_to_json(other)
                        .map_err(|e| reg_err(format!("ctx.execute_tool: {e}")))?
                    {
                        JsonValue::Null => json!({}),
                        value => value,
                    },
                };
                let opts = match options {
                    None | Some(Value::Nil) => json!({}),
                    Some(other) => {
                        lua_to_json(other).map_err(|e| reg_err(format!("ctx.execute_tool: {e}")))?
                    }
                };
                let out = invoke_router_with_deadline(
                    &st,
                    "ctx.execute_tool",
                    SERVICE_NESTED_TOOL,
                    "execute",
                    json!({ "name": tool_name, "arguments": arguments, "options": opts }),
                )?;
                json_to_lua(lua, &out)
            },
        )?,
    )?;

    Ok(())
}
