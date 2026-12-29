//! Host-service bridge installed inside each isolated per-extension VM.
//!
//! Routes `loom.bus.*`, `loom.cache.*`, `loom.ephemeral.*`, `loom.ui.*`,
//! `loom.append_entry`, `loom.append_content`, `loom.set_state`,
//! `loom.model.complete`, `loom.jobs.*`, and `ctx.*` through
//! [`loom_ext::abi::HostServiceRouter`].

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Instant;

use loom_core::CancellationToken;
use loom_ext::abi::{
    AbiExecutionScope, EVENT_SUBSCRIBE, SERVICE_BUS, SERVICE_CACHE, SERVICE_JOBS,
    SERVICE_SESSION_LOG, SERVICE_UI, ServiceCall,
};
use mlua::{Function, Lua, Result as LuaResult, Table, Value, Variadic};
use serde_json::{Value as JsonValue, json};

use crate::convert::{field, json_to_lua, lua_to_json, lua_value_to_text};
use crate::isolated::bridge_ctx::attach_ctx_services;
use crate::isolated::lua_api::{
    APPEND_ENTRY_KEY, IsolatedRegistration, IsolatedSetupState, expect_table, optional_string,
    reg_err, store_callback,
};
use crate::thread_bridge::{ActiveCancelSlotGuard, block_on_handle};

pub(crate) fn invoke_router(
    state: &Rc<RefCell<IsolatedSetupState>>,
    what: &str,
    service: &str,
    method: &str,
    params: JsonValue,
    cancel_override: Option<CancellationToken>,
) -> LuaResult<JsonValue> {
    let (extension_id, generation, router, active, bridge_handle) = {
        let st = state.borrow();
        (
            st.extension_id.clone(),
            st.generation,
            Arc::clone(&st.router),
            st.active_call(what)?,
            st.bridge_handle.clone(),
        )
    };
    let cancel = cancel_override.unwrap_or_else(|| active.cancel.clone());
    // Always register with shutdown cancellation so even calls detached from
    // `active.cancel` (such as `loom.set_state`) unwind on VM shutdown.
    let shutdown_cancel = Some(cancel.clone());
    let call = ServiceCall {
        extension_id,
        generation,
        scope: active.scope,
        cancel,
        service: service.to_string(),
        method: method.to_string(),
        params,
        lease: active.call_lease,
    };
    let (slot, shutdown) = {
        let st = state.borrow();
        (Arc::clone(&st.active_call_cancel), Arc::clone(&st.shutdown))
    };
    let _slot_guard = shutdown_cancel
        .as_ref()
        .map(|token| ActiveCancelSlotGuard::enter(&slot, &shutdown, token.clone()));
    block_on_handle(
        what,
        bridge_handle.as_ref(),
        shutdown_cancel.as_ref(),
        async move { router.invoke(call).await.map_err(|e| e.to_loom_error()) },
    )
}

pub(crate) fn invoke_router_with_deadline(
    state: &Rc<RefCell<IsolatedSetupState>>,
    what: &str,
    service: &str,
    method: &str,
    params: JsonValue,
    pump_reentrant: bool,
) -> LuaResult<JsonValue> {
    let (extension_id, generation, router, active, callback_timeout, router_pump, bridge_handle) = {
        let st = state.borrow();
        (
            st.extension_id.clone(),
            st.generation,
            Arc::clone(&st.router),
            st.active_call(what)?,
            st.callback_timeout,
            if pump_reentrant {
                st.router_pump.clone()
            } else {
                None
            },
            st.bridge_handle.clone(),
        )
    };
    let child_cancel = active.cancel.child_token();
    let cancel_for_timeout = child_cancel.clone();
    let shutdown_cancel = child_cancel.clone();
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
        lease: active.call_lease,
    };
    let (slot, shutdown) = {
        let st = state.borrow();
        (Arc::clone(&st.active_call_cancel), Arc::clone(&st.shutdown))
    };
    let _slot_guard = ActiveCancelSlotGuard::enter(&slot, &shutdown, shutdown_cancel.clone());
    if let Some(pump) = router_pump {
        return pump(
            what,
            call,
            router,
            remaining,
            callback_timeout,
            cancel_for_timeout,
        );
    }
    block_on_handle(
        what,
        bridge_handle.as_ref(),
        Some(&shutdown_cancel),
        async move {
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
        },
    )
}

/// Serializes an [`AbiExecutionScope`] for Lua, mirroring `host_metadata`
/// into `host` so scripts reading `scope.host` or `ctx.host` stay compatible
/// with the legacy `ExecutionScope` shape.
pub(crate) fn scope_to_lua_json(scope: &AbiExecutionScope) -> JsonValue {
    let mut value = serde_json::to_value(scope).unwrap_or(JsonValue::Null);
    if let JsonValue::Object(map) = &mut value
        && !map.contains_key("host")
    {
        let host = if scope.host_metadata.is_empty() {
            json!({})
        } else {
            JsonValue::Object(
                scope
                    .host_metadata
                    .iter()
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect(),
            )
        };
        map.insert("host".to_string(), host);
    }
    value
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

pub(crate) fn normalize_empty_array_field(map: &mut serde_json::Map<String, JsonValue>, key: &str) {
    if matches!(map.get(key), Some(JsonValue::Object(empty)) if empty.is_empty()) {
        map.insert(key.to_string(), json!([]));
    }
}

fn normalize_ui_resource_arrays(params: &mut JsonValue) {
    let target = match params.as_object_mut() {
        Some(map) if map.get("declaration").is_some_and(JsonValue::is_object) => map
            .get_mut("declaration")
            .and_then(JsonValue::as_object_mut),
        Some(map) => Some(map),
        None => None,
    };
    let Some(map) = target else {
        return;
    };
    normalize_empty_array_field(map, "permissions");
    if let Some(csp) = map.get_mut("csp").and_then(JsonValue::as_object_mut) {
        for key in ["script_src", "connect_src", "style_src", "img_src"] {
            normalize_empty_array_field(csp, key);
        }
    }
}

fn validate_bus_topic(topic: &str) -> Result<(), String> {
    if topic.trim().is_empty() {
        return Err("topic must not be empty".to_string());
    }
    if !topic.contains('/') || topic.split('/').any(|seg| seg.trim().is_empty()) {
        return Err(format!(
            "invalid bus topic `{topic}`: segments must be non-empty and slash-separated"
        ));
    }
    Ok(())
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
            st.borrow()
                .begin_registration("loom.bus.subscribe", EVENT_SUBSCRIBE)?;
            let topic = match topic {
                Value::String(s) => s.to_string_lossy(),
                other => {
                    return Err(reg_err(format!(
                        "loom.bus.subscribe: topic must be a string, got {}",
                        other.type_name()
                    )));
                }
            };
            validate_bus_topic(&topic).map_err(|e| reg_err(format!("loom.bus.subscribe: {e}")))?;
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
            validate_bus_topic(&topic).map_err(|e| reg_err(format!("loom.bus.publish: {e}")))?;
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

pub(crate) fn install_ephemeral(
    lua: &Lua,
    loom: &Table,
    state: &Rc<RefCell<IsolatedSetupState>>,
) -> LuaResult<()> {
    let ephemeral = lua.create_table()?;
    let st = Rc::clone(state);
    ephemeral.set(
        "get",
        lua.create_function(move |lua, key: Value| {
            let key = required_key_arg("loom.ephemeral.get", key)?;
            let value = st.borrow().ephemeral.get(&key).cloned();
            match value {
                Some(v) => json_to_lua(lua, &v),
                None => Ok(Value::Nil),
            }
        })?,
    )?;
    let st = Rc::clone(state);
    ephemeral.set(
        "set",
        lua.create_function(move |_, (key, value): (Value, Value)| -> LuaResult<bool> {
            let key = required_key_arg("loom.ephemeral.set", key)?;
            if matches!(value, Value::Nil) {
                return Err(reg_err("loom.ephemeral.set: value is required"));
            }
            let json =
                lua_to_json(value).map_err(|e| reg_err(format!("loom.ephemeral.set: {e}")))?;
            st.borrow_mut().ephemeral.insert(key, json);
            Ok(true)
        })?,
    )?;
    let st = Rc::clone(state);
    ephemeral.set(
        "delete",
        lua.create_function(move |_, key: Value| -> LuaResult<bool> {
            let key = required_key_arg("loom.ephemeral.delete", key)?;
            Ok(st.borrow_mut().ephemeral.remove(&key).is_some())
        })?,
    )?;
    let st = Rc::clone(state);
    ephemeral.set(
        "clear",
        lua.create_function(move |_, ()| -> LuaResult<bool> {
            st.borrow_mut().ephemeral.clear();
            Ok(true)
        })?,
    )?;
    loom.set("ephemeral", ephemeral)?;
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
            let key = required_cache_key_arg("loom.cache.get", key)?;
            let out = invoke_router(
                &st,
                "loom.cache.get",
                SERVICE_CACHE,
                "get",
                json!({ "key": key }),
                None,
            )?;
            let value = unwrap_single_field(out, "value");
            if value.is_null() {
                Ok(Value::Nil)
            } else {
                json_to_lua(lua, &value)
            }
        })?,
    )?;
    let st = Rc::clone(state);
    cache.set(
        "set",
        lua.create_function(move |_, (key, value): (Value, Value)| -> LuaResult<bool> {
            let key = required_cache_key_arg("loom.cache.set", key)?;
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
            Ok(true)
        })?,
    )?;
    let st = Rc::clone(state);
    cache.set(
        "delete",
        lua.create_function(move |lua, key: Value| {
            let key = required_cache_key_arg("loom.cache.delete", key)?;
            let out = invoke_router(
                &st,
                "loom.cache.delete",
                SERVICE_CACHE,
                "delete",
                json!({ "key": key }),
                None,
            )?;
            let deleted = unwrap_single_field(out, "deleted");
            json_to_lua(lua, &deleted)
        })?,
    )?;
    let st = Rc::clone(state);
    cache.set(
        "list",
        lua.create_function(move |lua, ()| {
            let out = invoke_router(
                &st,
                "loom.cache.list",
                SERVICE_CACHE,
                "list",
                json!({}),
                None,
            )?;
            let keys = unwrap_single_field(out, "keys");
            json_to_lua(lua, &keys)
        })?,
    )?;
    loom.set("cache", cache)?;
    Ok(())
}

pub(crate) fn install_model_complete(
    lua: &Lua,
    loom: &Table,
    state: &Rc<RefCell<IsolatedSetupState>>,
) -> LuaResult<()> {
    let model = lua.create_table()?;
    let st = Rc::clone(state);
    model.set(
        "complete",
        lua.create_function(move |_, arg: Value| -> LuaResult<String> {
            let json =
                lua_to_json(arg).map_err(|e| reg_err(format!("loom.model.complete: {e}")))?;
            validate_model_complete_json(&json)
                .map_err(|e| reg_err(format!("loom.model.complete: {e}")))?;
            let out = invoke_router(
                &st,
                "loom.model.complete",
                SERVICE_JOBS,
                "submit_model_job",
                json!({ "request": json }),
                None,
            )?;
            extract_job_id(out, "loom.model.complete")
        })?,
    )?;
    loom.set("model", model)?;
    Ok(())
}

pub(crate) fn install_jobs(
    lua: &Lua,
    loom: &Table,
    state: &Rc<RefCell<IsolatedSetupState>>,
) -> LuaResult<()> {
    let jobs = lua.create_table()?;
    let st = Rc::clone(state);
    jobs.set(
        "submit",
        lua.create_function(move |_, spec: Value| -> LuaResult<String> {
            let json = lua_to_json(spec).map_err(|e| reg_err(format!("loom.jobs.submit: {e}")))?;
            validate_submit_spec(&json).map_err(|e| reg_err(format!("loom.jobs.submit: {e}")))?;
            validate_model_complete_json(&json)
                .map_err(|e| reg_err(format!("loom.jobs.submit: {e}")))?;
            let out = invoke_router(
                &st,
                "loom.jobs.submit",
                SERVICE_JOBS,
                "submit_model_job",
                json!({ "request": json }),
                None,
            )?;
            extract_job_id(out, "loom.jobs.submit")
        })?,
    )?;
    let st = Rc::clone(state);
    jobs.set(
        "cancel",
        lua.create_function(move |_, job_id: Value| -> LuaResult<bool> {
            let job_id = required_key_arg("loom.jobs.cancel", job_id)?;
            match invoke_router(
                &st,
                "loom.jobs.cancel",
                SERVICE_JOBS,
                "cancel_job",
                json!({ "job_id": job_id }),
                None,
            ) {
                Ok(out) => Ok(extract_bool_ok(&out)),
                Err(err) => {
                    let message = err.to_string();
                    if message.contains("cannot cancel job")
                        || message.contains("not found in session")
                    {
                        Ok(false)
                    } else {
                        Err(err)
                    }
                }
            }
        })?,
    )?;
    let st = Rc::clone(state);
    let get_fn = lua.create_function(move |lua, job_id: Value| {
        let job_id = required_key_arg("loom.jobs.get", job_id)?;
        let out = invoke_router(
            &st,
            "loom.jobs.get",
            SERVICE_JOBS,
            "get_job",
            json!({ "job_id": job_id }),
            None,
        )?;
        let job = unwrap_single_field(out, "job");
        if job.is_null() {
            Ok(Value::Nil)
        } else {
            json_to_lua(lua, &job)
        }
    })?;
    jobs.set("get", get_fn.clone())?;
    jobs.set("status", get_fn)?;
    let st = Rc::clone(state);
    jobs.set(
        "list",
        lua.create_function(move |lua, ()| {
            let out = invoke_router(
                &st,
                "loom.jobs.list",
                SERVICE_JOBS,
                "list_jobs",
                json!({}),
                None,
            )?;
            let list = unwrap_single_field(out, "jobs");
            json_to_lua(lua, &list)
        })?,
    )?;
    loom.set("jobs", jobs)?;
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
        ("render_descriptor", "set_render_descriptor"),
        ("clear_descriptors", "clear_descriptors"),
        ("declare_resource", "declare_resource"),
        ("withdraw_resource", "withdraw_resource"),
    ] {
        let st = Rc::clone(state);
        let what = format!("loom.ui.{lua_name}");
        ui.set(
            lua_name,
            lua.create_function(move |lua, arg: Value| {
                let mut params = match arg {
                    Value::Nil => json!({}),
                    Value::String(s) if method == "withdraw_resource" => {
                        json!({ "uri": s.to_string_lossy() })
                    }
                    other => lua_to_json(other).map_err(|e| reg_err(format!("{what}: {e}")))?,
                };
                if method == "declare_resource" {
                    normalize_ui_resource_arrays(&mut params);
                }
                let out = invoke_router(&st, &what, SERVICE_UI, method, params, None)?;
                json_to_lua(lua, &out)
            })?,
        )?;
    }
    let st = Rc::clone(state);
    ui.set(
        "remove_descriptor",
        lua.create_function(move |lua, arg: Value| {
            let params = match arg {
                Value::String(s) => json!({ "id": s.to_string_lossy() }),
                other => lua_to_json(other)
                    .map_err(|e| reg_err(format!("loom.ui.remove_descriptor: {e}")))?,
            };
            let out = invoke_router(
                &st,
                "loom.ui.remove_descriptor",
                SERVICE_UI,
                "remove_descriptor",
                params,
                None,
            )?;
            json_to_lua(lua, &unwrap_single_field(out, "removed"))
        })?,
    )?;
    let st = Rc::clone(state);
    ui.set(
        "remove_render_descriptor",
        lua.create_function(move |lua, (first, second): (Value, Option<Value>)| {
            let params = match (first, second) {
                (Value::String(kind), Some(Value::String(custom_type))) => json!({
                    "kind": kind.to_string_lossy(),
                    "custom_type": custom_type.to_string_lossy(),
                }),
                (other, None) => lua_to_json(other)
                    .map_err(|e| reg_err(format!("loom.ui.remove_render_descriptor: {e}")))?,
                (first, _) => {
                    return Err(reg_err(format!(
                        "loom.ui.remove_render_descriptor: expected (kind, custom_type) or table, got {}",
                        first.type_name()
                    )));
                }
            };
            let out = invoke_router(
                &st,
                "loom.ui.remove_render_descriptor",
                SERVICE_UI,
                "remove_render_descriptor",
                params,
                None,
            )?;
            json_to_lua(lua, &unwrap_single_field(out, "removed"))
        })?,
    )?;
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
        Ok(extract_string_or_field(&out, "entry_id"))
    })?;
    // Store in registry so mutating the global `loom` table cannot hijack ctx.append_entry.
    lua.set_named_registry_value(APPEND_ENTRY_KEY, append_entry.clone())?;
    loom.set("append_entry", append_entry)?;

    let st = Rc::clone(state);
    loom.set(
        "append_content",
        lua.create_function(move |_, arg: Value| -> LuaResult<String> {
            let mut payload =
                lua_to_json(arg).map_err(|e| reg_err(format!("loom.append_content: {e}")))?;
            if let Some(map) = payload.as_object_mut() {
                normalize_empty_array_field(map, "content");
            }
            let out = invoke_router(
                &st,
                "loom.append_content",
                SERVICE_SESSION_LOG,
                "append_content",
                payload,
                None,
            )?;
            Ok(extract_string_or_field(&out, "entry_id"))
        })?,
    )?;

    let st = Rc::clone(state);
    loom.set(
        "set_state",
        lua.create_function(move |_, arg: Value| -> LuaResult<String> {
            let options = expect_table(arg, "loom.set_state")?;
            let key = match field(&options, "key") {
                Value::String(k) if !k.to_string_lossy().is_empty() => k.to_string_lossy(),
                _ => {
                    return Err(reg_err(
                        "loom.set_state: `key` (state key) must be a non-empty string",
                    ));
                }
            };
            let value = field(&options, "value");
            if matches!(value, Value::Nil) {
                return Err(reg_err("loom.set_state: `value` is required"));
            }
            let value_json =
                lua_to_json(value).map_err(|e| reg_err(format!("loom.set_state: {e}")))?;
            let mut params = json!({ "key": key, "value": value_json });
            let status_val = field(&options, "status");
            if !matches!(status_val, Value::Nil) {
                let status_json = lua_to_json(status_val)
                    .map_err(|e| reg_err(format!("loom.set_state: invalid `status`: {e}")))?;
                validate_state_status(&status_json)
                    .map_err(|e| reg_err(format!("loom.set_state: {e}")))?;
                params["status"] = status_json;
            }
            let vm_cancel = st.borrow().vm_cancel.child_token();
            let out = invoke_router(
                &st,
                "loom.set_state",
                SERVICE_SESSION_LOG,
                "set_state",
                params,
                Some(vm_cancel),
            )?;
            Ok(extract_string_or_field(&out, "entry_id"))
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
    if let Some(resume) = &active.resume {
        let resume_json = serde_json::to_value(resume).map_err(|e| {
            mlua::Error::RuntimeError(format!("failed to serialize tool resume context: {e}"))
        })?;
        ctx.set("resume", json_to_lua(lua, &resume_json)?)?;
    }
    ctx.set("session_id", active.scope.session_id.as_str())?;
    let agent_id = active
        .scope
        .agent_id
        .as_deref()
        .unwrap_or(active.scope.session_id.as_str());
    ctx.set("agent_id", agent_id)?;
    if let Some(parent_session_id) = &active.scope.parent_session_id {
        ctx.set("parent_session_id", parent_session_id.as_str())?;
    }
    if let Some(model) = &active.scope.model {
        ctx.set("model", model.as_str())?;
    }
    if let Some(trigger) = &active.scope.trigger {
        ctx.set("trigger", trigger.as_str())?;
    }
    if let Some(workspace) = &active.scope.workspace {
        ctx.set("workspace", workspace.to_string_lossy().into_owned())?;
    }
    if let Some(config_dir) = active.scope.host_str("config_dir") {
        ctx.set("config_dir", config_dir)?;
    }
    if let Some(root) = root_dir {
        ctx.set("extension_dir", root.to_string_lossy().into_owned())?;
    }
    ctx.set("config", json_to_lua(lua, &config)?)?;
    let scope_json = scope_to_lua_json(&active.scope);
    if let Some(agent_kind) = scope_json.get("agent_kind") {
        ctx.set("agent_kind", json_to_lua(lua, agent_kind)?)?;
    }
    if let Some(background_work) = scope_json.get("background_work") {
        ctx.set("background_work", json_to_lua(lua, background_work)?)?;
    }
    if let Some(host) = scope_json.get("host") {
        ctx.set("host", json_to_lua(lua, host)?)?;
    }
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

    attach_ctx_services(lua, &ctx, state)?;
    Ok(ctx)
}

pub(crate) fn required_key_arg(what: &str, value: Value) -> LuaResult<String> {
    match value {
        Value::String(s) => {
            let text = s.to_string_lossy();
            if text.is_empty() {
                Err(reg_err(format!("{what}: key must be a non-empty string")))
            } else {
                Ok(text)
            }
        }
        other => Err(reg_err(format!(
            "{what}: key must be a string, got {}",
            other.type_name()
        ))),
    }
}

fn required_cache_key_arg(what: &str, value: Value) -> LuaResult<String> {
    let key = required_key_arg(what, value)?;
    if key.contains('/') || key.contains('\\') || key == "." || key == ".." {
        return Err(reg_err(format!(
            "{what}: cache key `{key}` must not contain path separators or traversal segments"
        )));
    }
    Ok(key)
}

pub(crate) fn unwrap_single_field(value: JsonValue, key: &str) -> JsonValue {
    match value {
        JsonValue::Object(mut map) if map.len() == 1 && map.contains_key(key) => {
            map.remove(key).unwrap_or(JsonValue::Null)
        }
        other => other,
    }
}

pub(crate) fn extract_bool_ok(value: &JsonValue) -> bool {
    match value {
        JsonValue::Bool(b) => *b,
        JsonValue::Object(map) => map.get("ok").and_then(JsonValue::as_bool).unwrap_or(true),
        _ => true,
    }
}

pub(crate) fn extract_string_or_field(value: &JsonValue, key: &str) -> String {
    match value {
        JsonValue::String(s) => s.clone(),
        JsonValue::Object(map) => map
            .get(key)
            .and_then(JsonValue::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| value.to_string()),
        other => other.to_string(),
    }
}

fn extract_job_id(value: JsonValue, what: &str) -> LuaResult<String> {
    match value {
        JsonValue::String(s) if !s.is_empty() => Ok(s),
        JsonValue::Object(map) => map
            .get("job_id")
            .and_then(JsonValue::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .ok_or_else(|| reg_err(format!("{what}: router response missing string `job_id`"))),
        other => Err(reg_err(format!(
            "{what}: expected job id string or object, got {other}"
        ))),
    }
}

fn validate_submit_spec(json: &JsonValue) -> Result<(), String> {
    let Some(map) = json.as_object() else {
        return Ok(());
    };
    for key in ["kind", "type"] {
        if let Some(value) = map.get(key) {
            match value {
                JsonValue::String(kind) if kind == "model_complete" => {}
                JsonValue::String(kind) => return Err(format!("unsupported job kind `{kind}`")),
                _ => return Err(format!("invalid `{key}`: expected job kind string")),
            }
        }
    }
    Ok(())
}

fn validate_model_complete_json(value: &JsonValue) -> Result<(), String> {
    let JsonValue::Object(map) = value else {
        return Err("expected table argument".to_string());
    };
    match map.get("purpose") {
        Some(JsonValue::String(s)) if !s.is_empty() => {}
        _ => return Err("missing required non-empty string field `purpose`".to_string()),
    }
    match map.get("messages") {
        Some(JsonValue::Array(items)) if !items.is_empty() => {}
        _ => return Err("missing required non-empty array field `messages`".to_string()),
    }
    Ok(())
}

fn validate_state_status(value: &JsonValue) -> Result<(), String> {
    let JsonValue::Object(map) = value else {
        return Err("invalid `status`: expected table".to_string());
    };
    if !matches!(map.get("text"), Some(JsonValue::String(_))) {
        return Err("invalid `status`: missing string field `text`".to_string());
    }
    match map.get("level").and_then(JsonValue::as_str) {
        Some("info" | "warning" | "error" | "success") => Ok(()),
        Some(other) => Err(format!(
            "invalid `status.level` value `{other}`: expected info, warning, error, or success"
        )),
        None => Err("invalid `status`: missing string field `level`".to_string()),
    }
}
