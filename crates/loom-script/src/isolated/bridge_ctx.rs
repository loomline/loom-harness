//! Context (`ctx.*`) service methods for isolated per-extension Lua VMs.

use std::cell::RefCell;
use std::rc::Rc;

use loom_ext::abi::{
    SERVICE_INPUT_ADMISSION, SERVICE_JOBS, SERVICE_NESTED_TOOL, SERVICE_SESSION_CONTROL,
    SERVICE_SESSION_LOG, SERVICE_UI,
};
use mlua::{Lua, Result as LuaResult, Table, Value, Variadic};
use serde_json::{Value as JsonValue, json};

use crate::convert::{field, json_to_lua, lua_to_json};
use crate::isolated::bridge::{
    extract_bool_ok, extract_string_or_field, invoke_router, invoke_router_with_deadline,
    required_key_arg, unwrap_single_field,
};
use crate::isolated::lua_api::{IsolatedSetupState, reg_err};

pub(crate) fn attach_ctx_services(
    lua: &Lua,
    ctx: &Table,
    state: &Rc<RefCell<IsolatedSetupState>>,
) -> LuaResult<()> {
    attach_core_ctx(lua, ctx, state)?;
    attach_session_log_ctx(lua, ctx, state)?;
    attach_session_control_ctx(lua, ctx, state)?;
    attach_ui_ctx(lua, ctx, state)?;
    attach_jobs_ctx(lua, ctx, state)?;
    Ok(())
}

fn attach_core_ctx(
    lua: &Lua,
    ctx: &Table,
    state: &Rc<RefCell<IsolatedSetupState>>,
) -> LuaResult<()> {
    let st = Rc::clone(state);
    ctx.set(
        "invoke",
        lua.create_function(
            move |lua, (service, method, params): (Value, Value, Option<Value>)| {
                let service = required_string_val("ctx.invoke", "service", service)?;
                let method = required_string_val("ctx.invoke", "method", method)?;
                let mut params_json = match params {
                    None | Some(Value::Nil) => json!({}),
                    Some(other) => {
                        lua_to_json(other).map_err(|e| reg_err(format!("ctx.invoke: {e}")))?
                    }
                };
                let out = if service == SERVICE_NESTED_TOOL
                    && matches!(method.as_str(), "execute" | "execute_tool")
                {
                    let active = st.borrow().active_call("ctx.invoke")?;
                    sanitize_nested_tool_params(&mut params_json, active.call_id.as_deref());
                    invoke_router_with_deadline(
                        &st,
                        "ctx.invoke",
                        &service,
                        &method,
                        params_json,
                        true,
                    )?
                } else {
                    invoke_router(&st, "ctx.invoke", &service, &method, params_json, None)?
                };
                json_to_lua(lua, &out)
            },
        )?,
    )?;

    let st = Rc::clone(state);
    ctx.set(
        "request_input",
        lua.create_function(move |lua, arg: Value| {
            let mut params =
                lua_to_json(arg).map_err(|e| reg_err(format!("ctx.request_input: {e}")))?;
            let idempotency_key = params
                .get("idempotency_key")
                .and_then(JsonValue::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
            normalize_input_request_params(&mut params);
            let out = invoke_router(
                &st,
                "ctx.request_input",
                SERVICE_INPUT_ADMISSION,
                "request_input",
                params,
                None,
            )?;
            if out.is_object() && out.get("status").is_some() {
                if let Some(req_id) = out
                    .get("request_id")
                    .and_then(JsonValue::as_str)
                    .filter(|s| !s.is_empty())
                {
                    return json_to_lua(lua, &JsonValue::String(req_id.to_string()));
                }
                if let Some(key) = idempotency_key {
                    return json_to_lua(lua, &JsonValue::String(key));
                }
            }
            json_to_lua(lua, &out)
        })?,
    )?;

    let st = Rc::clone(state);
    ctx.set(
        "execute_tool",
        lua.create_function(
            move |lua, (name, args, options): (Value, Option<Value>, Option<Value>)| {
                let tool_name = required_string_val("ctx.execute_tool", "name", name)?;
                if tool_name.trim().is_empty() {
                    return Err(reg_err("ctx.execute_tool: `name` must not be empty"));
                }
                let arguments = match args {
                    None | Some(Value::Nil) => json!({}),
                    Some(other) => match lua_to_json(other)
                        .map_err(|e| reg_err(format!("ctx.execute_tool: {e}")))?
                    {
                        JsonValue::Null => json!({}),
                        value => value,
                    },
                };
                let active = st.borrow().active_call("ctx.execute_tool")?;
                let opts = match options {
                    None | Some(Value::Nil) => json!({}),
                    Some(other) => {
                        lua_to_json(other).map_err(|e| reg_err(format!("ctx.execute_tool: {e}")))?
                    }
                };
                let mut payload = json!({
                    "name": tool_name,
                    "arguments": arguments,
                    "options": opts,
                });
                sanitize_nested_tool_params(&mut payload, active.call_id.as_deref());
                let out = invoke_router_with_deadline(
                    &st,
                    "ctx.execute_tool",
                    SERVICE_NESTED_TOOL,
                    "execute",
                    payload,
                    true,
                )?;
                if let Ok(result) = serde_json::from_value::<loom_core::ToolResult>(out.clone()) {
                    crate::tool::tool_result_to_lua(lua, &result)
                } else {
                    json_to_lua(lua, &out)
                }
            },
        )?,
    )?;
    Ok(())
}

fn attach_session_log_ctx(
    lua: &Lua,
    ctx: &Table,
    state: &Rc<RefCell<IsolatedSetupState>>,
) -> LuaResult<()> {
    let st = Rc::clone(state);
    ctx.set(
        "read_entries",
        lua.create_function(move |lua, opts: Option<Value>| {
            let query = optional_table_json("ctx.read_entries", opts)?;
            let out = invoke_router(
                &st,
                "ctx.read_entries",
                SERVICE_SESSION_LOG,
                "read_entries",
                query,
                None,
            )?;
            json_to_lua(lua, &unwrap_single_field(out, "entries"))
        })?,
    )?;

    let st = Rc::clone(state);
    ctx.set(
        "bookmarks",
        lua.create_function(move |lua, ()| {
            let out = invoke_router(
                &st,
                "ctx.bookmarks",
                SERVICE_SESSION_LOG,
                "bookmarks",
                json!({}),
                None,
            )?;
            json_to_lua(lua, &unwrap_single_field(out, "bookmarks"))
        })?,
    )?;

    let st = Rc::clone(state);
    ctx.set(
        "append_content",
        lua.create_function(move |_, arg: Value| -> LuaResult<String> {
            let mut payload =
                lua_to_json(arg).map_err(|e| reg_err(format!("ctx.append_content: {e}")))?;
            if let Some(map) = payload.as_object_mut() {
                crate::isolated::bridge::normalize_empty_array_field(map, "content");
            }
            let out = invoke_router(
                &st,
                "ctx.append_content",
                SERVICE_SESSION_LOG,
                "append_content",
                payload,
                None,
            )?;
            Ok(extract_string_or_field(&out, "entry_id"))
        })?,
    )?;

    let session = lua.create_table()?;
    let st = Rc::clone(state);
    session.set(
        "messages",
        lua.create_function(move |lua, opts: Option<Value>| {
            let query = optional_table_json("ctx.session.messages", opts)?;
            let out = invoke_router(
                &st,
                "ctx.session.messages",
                SERVICE_SESSION_LOG,
                "read_messages",
                query,
                None,
            )?;
            json_to_lua(lua, &unwrap_single_field(out, "messages"))
        })?,
    )?;
    ctx.set("session", session)?;

    let st = Rc::clone(state);
    ctx.set(
        "session_name",
        lua.create_function(move |lua, ()| {
            let out = invoke_router(
                &st,
                "ctx.session_name",
                SERVICE_SESSION_LOG,
                "session_name",
                json!({}),
                None,
            )?;
            let name = unwrap_single_field(out, "name");
            if name.is_null() {
                Ok(Value::Nil)
            } else {
                json_to_lua(lua, &name)
            }
        })?,
    )?;

    let st = Rc::clone(state);
    ctx.set(
        "set_session_name",
        lua.create_function(move |_, name: Value| -> LuaResult<String> {
            let name = required_string_val("ctx.set_session_name", "name", name)?;
            let out = invoke_router(
                &st,
                "ctx.set_session_name",
                SERVICE_SESSION_LOG,
                "set_session_name",
                json!({ "name": name }),
                None,
            )?;
            Ok(extract_string_or_field(&out, "entry_id"))
        })?,
    )?;

    let st = Rc::clone(state);
    ctx.set(
        "clear_session_name",
        lua.create_function(move |_, ()| -> LuaResult<String> {
            let out = invoke_router(
                &st,
                "ctx.clear_session_name",
                SERVICE_SESSION_LOG,
                "clear_session_name",
                json!({}),
                None,
            )?;
            Ok(extract_string_or_field(&out, "entry_id"))
        })?,
    )?;

    let st = Rc::clone(state);
    ctx.set(
        "labels",
        lua.create_function(move |lua, ()| {
            let out = invoke_router(
                &st,
                "ctx.labels",
                SERVICE_SESSION_LOG,
                "labels",
                json!({}),
                None,
            )?;
            json_to_lua(lua, &unwrap_single_field(out, "labels"))
        })?,
    )?;

    let st = Rc::clone(state);
    ctx.set(
        "add_label",
        lua.create_function(move |_, label: Value| -> LuaResult<String> {
            let label = required_string_val("ctx.add_label", "label", label)?;
            let out = invoke_router(
                &st,
                "ctx.add_label",
                SERVICE_SESSION_LOG,
                "add_label",
                json!({ "label": label }),
                None,
            )?;
            Ok(extract_string_or_field(&out, "entry_id"))
        })?,
    )?;

    let st = Rc::clone(state);
    ctx.set(
        "remove_label",
        lua.create_function(move |_, label: Value| -> LuaResult<String> {
            let label = required_string_val("ctx.remove_label", "label", label)?;
            let out = invoke_router(
                &st,
                "ctx.remove_label",
                SERVICE_SESSION_LOG,
                "remove_label",
                json!({ "label": label }),
                None,
            )?;
            Ok(extract_string_or_field(&out, "entry_id"))
        })?,
    )?;

    let st = Rc::clone(state);
    ctx.set(
        "set_bookmark",
        lua.create_function(
            move |_, (entry_id, label): (Value, Option<Value>)| -> LuaResult<String> {
                let entry_id = required_string_val("ctx.set_bookmark", "entry_id", entry_id)?;
                let label = optional_string_val("ctx.set_bookmark", "label", label)?;
                let out = invoke_router(
                    &st,
                    "ctx.set_bookmark",
                    SERVICE_SESSION_LOG,
                    "set_bookmark",
                    json!({ "entry_id": entry_id, "label": label }),
                    None,
                )?;
                Ok(extract_string_or_field(&out, "entry_id"))
            },
        )?,
    )?;

    let st = Rc::clone(state);
    ctx.set(
        "remove_bookmark",
        lua.create_function(move |_, entry_id: Value| -> LuaResult<String> {
            let entry_id = required_string_val("ctx.remove_bookmark", "entry_id", entry_id)?;
            let out = invoke_router(
                &st,
                "ctx.remove_bookmark",
                SERVICE_SESSION_LOG,
                "remove_bookmark",
                json!({ "entry_id": entry_id }),
                None,
            )?;
            Ok(extract_string_or_field(&out, "entry_id"))
        })?,
    )?;

    let st = Rc::clone(state);
    ctx.set(
        "session_metadata",
        lua.create_function(move |lua, namespace: Value| {
            let namespace = required_string_val("ctx.session_metadata", "namespace", namespace)?;
            let out = invoke_router(
                &st,
                "ctx.session_metadata",
                SERVICE_SESSION_LOG,
                "session_metadata",
                json!({ "namespace": namespace }),
                None,
            )?;
            json_to_lua(lua, &unwrap_single_field(out, "metadata"))
        })?,
    )?;

    let st = Rc::clone(state);
    let set_metadata =
        lua.create_function(move |_, args: Variadic<Value>| -> LuaResult<String> {
            let (namespace, key, value) = match args.as_slice() {
                [Value::Table(table)] => (
                    required_string_val(
                        "ctx.set_session_metadata",
                        "namespace",
                        field(table, "namespace"),
                    )?,
                    required_string_val("ctx.set_session_metadata", "key", field(table, "key"))?,
                    field(table, "value"),
                ),
                [ns, k, v] => (
                    required_string_val("ctx.set_session_metadata", "namespace", ns.clone())?,
                    required_string_val("ctx.set_session_metadata", "key", k.clone())?,
                    v.clone(),
                ),
                _ => {
                    return Err(reg_err(
                        "ctx.set_session_metadata: expected a table argument or namespace, key, value",
                    ));
                }
            };
            let value_json = lua_to_json(value)
                .map_err(|e| reg_err(format!("ctx.set_session_metadata: {e}")))?;
            let out = invoke_router(
                &st,
                "ctx.set_session_metadata",
                SERVICE_SESSION_LOG,
                "set_session_metadata",
                json!({ "namespace": namespace, "key": key, "value": value_json }),
                None,
            )?;
            Ok(extract_string_or_field(&out, "entry_id"))
        })?;
    ctx.set("set_session_metadata", set_metadata.clone())?;
    ctx.set("append_session_metadata", set_metadata)?;

    let st = Rc::clone(state);
    ctx.set(
        "remove_session_metadata",
        lua.create_function(move |_, args: Variadic<Value>| -> LuaResult<String> {
            let (namespace, key) = match args.as_slice() {
                [Value::Table(table)] => (
                    required_string_val(
                        "ctx.remove_session_metadata",
                        "namespace",
                        field(table, "namespace"),
                    )?,
                    required_string_val("ctx.remove_session_metadata", "key", field(table, "key"))?,
                ),
                [ns, k] => (
                    required_string_val("ctx.remove_session_metadata", "namespace", ns.clone())?,
                    required_string_val("ctx.remove_session_metadata", "key", k.clone())?,
                ),
                _ => {
                    return Err(reg_err(
                        "ctx.remove_session_metadata: expected a table argument or namespace, key",
                    ));
                }
            };
            let out = invoke_router(
                &st,
                "ctx.remove_session_metadata",
                SERVICE_SESSION_LOG,
                "remove_session_metadata",
                json!({ "namespace": namespace, "key": key }),
                None,
            )?;
            Ok(extract_string_or_field(&out, "entry_id"))
        })?,
    )?;
    Ok(())
}

fn attach_session_control_ctx(
    lua: &Lua,
    ctx: &Table,
    state: &Rc<RefCell<IsolatedSetupState>>,
) -> LuaResult<()> {
    let st = Rc::clone(state);
    ctx.set(
        "is_idle",
        lua.create_function(move |_, ()| -> LuaResult<bool> {
            let out = invoke_router(
                &st,
                "ctx.is_idle",
                SERVICE_SESSION_CONTROL,
                "is_idle",
                json!({}),
                None,
            )?;
            Ok(match out {
                JsonValue::Bool(b) => b,
                JsonValue::Object(map) => map
                    .get("is_idle")
                    .or_else(|| map.get("idle"))
                    .and_then(JsonValue::as_bool)
                    .unwrap_or(false),
                _ => false,
            })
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
                false,
            )?;
            json_to_lua(lua, &out)
        })?,
    )?;

    for (name, method) in [
        ("abort", "abort"),
        ("reload", "reload"),
        ("shutdown", "shutdown"),
    ] {
        let st = Rc::clone(state);
        let what = format!("ctx.{name}");
        ctx.set(
            name,
            lua.create_function(move |_, ()| -> LuaResult<bool> {
                let out =
                    invoke_router(&st, &what, SERVICE_SESSION_CONTROL, method, json!({}), None)?;
                Ok(extract_bool_ok(&out))
            })?,
        )?;
    }

    let st = Rc::clone(state);
    let compact_fn = lua.create_function(move |lua, arg: Option<Value>| {
        let params = match arg {
            None | Some(Value::Nil) => json!({}),
            Some(Value::String(s)) => json!({ "instructions": s.to_string_lossy() }),
            Some(other) => lua_to_json(other).map_err(|e| reg_err(format!("ctx.compact: {e}")))?,
        };
        let out = invoke_router(
            &st,
            "ctx.compact",
            SERVICE_SESSION_CONTROL,
            "compact",
            params,
            None,
        )?;
        json_to_lua(lua, &out)
    })?;
    ctx.set("compact", compact_fn.clone())?;
    ctx.set("compact_session", compact_fn)?;

    let st = Rc::clone(state);
    let fork_fn = lua.create_function(move |lua, arg: Option<Value>| {
        let params = match arg {
            None | Some(Value::Nil) => json!({}),
            Some(Value::String(s)) => json!({ "entry_id": s.to_string_lossy() }),
            Some(other) => lua_to_json(other).map_err(|e| reg_err(format!("ctx.fork: {e}")))?,
        };
        let out = invoke_router(
            &st,
            "ctx.fork",
            SERVICE_SESSION_CONTROL,
            "fork",
            params,
            None,
        )?;
        json_to_lua(lua, &out)
    })?;
    ctx.set("fork", fork_fn.clone())?;
    ctx.set("fork_session", fork_fn)?;

    let st = Rc::clone(state);
    ctx.set(
        "switch_session",
        lua.create_function(move |_, session_id: Value| -> LuaResult<bool> {
            let session_id = required_string_val("ctx.switch_session", "session_id", session_id)?;
            let out = invoke_router(
                &st,
                "ctx.switch_session",
                SERVICE_SESSION_CONTROL,
                "switch_session",
                json!({ "session_id": session_id }),
                None,
            )?;
            Ok(extract_bool_ok(&out))
        })?,
    )?;

    let st = Rc::clone(state);
    ctx.set(
        "navigate_tree",
        lua.create_function(move |lua, entry_id: Value| {
            let entry_id = required_string_val("ctx.navigate_tree", "entry_id", entry_id)?;
            let out = invoke_router(
                &st,
                "ctx.navigate_tree",
                SERVICE_SESSION_CONTROL,
                "navigate_tree",
                json!({ "entry_id": entry_id }),
                None,
            )?;
            json_to_lua(lua, &out)
        })?,
    )?;

    let st = Rc::clone(state);
    ctx.set(
        "rename_session",
        lua.create_function(move |_, title: Value| -> LuaResult<bool> {
            let title = required_string_val("ctx.rename_session", "title", title)?;
            let out = invoke_router(
                &st,
                "ctx.rename_session",
                SERVICE_SESSION_CONTROL,
                "rename",
                json!({ "title": title }),
                None,
            )?;
            Ok(extract_bool_ok(&out))
        })?,
    )?;
    Ok(())
}

fn attach_ui_ctx(lua: &Lua, ctx: &Table, state: &Rc<RefCell<IsolatedSetupState>>) -> LuaResult<()> {
    let st = Rc::clone(state);
    ctx.set(
        "show_ui",
        lua.create_function(move |lua, doc: Value| {
            let mut doc_json =
                lua_to_json(doc).map_err(|e| reg_err(format!("ctx.show_ui: {e}")))?;
            normalize_document_json(&mut doc_json);
            let out = invoke_router(
                &st,
                "ctx.show_ui",
                SERVICE_UI,
                "show",
                json!({ "document": doc_json }),
                None,
            )?;
            json_to_lua(lua, &out)
        })?,
    )?;

    let st = Rc::clone(state);
    ctx.set(
        "update_ui",
        lua.create_function(move |_, (handle, doc): (Value, Value)| -> LuaResult<bool> {
            let handle_json =
                lua_to_json(handle).map_err(|e| reg_err(format!("ctx.update_ui: {e}")))?;
            let mut doc_json =
                lua_to_json(doc).map_err(|e| reg_err(format!("ctx.update_ui: {e}")))?;
            normalize_document_json(&mut doc_json);
            let out = invoke_router(
                &st,
                "ctx.update_ui",
                SERVICE_UI,
                "update",
                json!({ "handle": handle_json, "document": doc_json }),
                None,
            )?;
            Ok(extract_bool_ok(&out))
        })?,
    )?;

    let st = Rc::clone(state);
    ctx.set(
        "close_ui",
        lua.create_function(
            move |_, (handle, reason): (Value, Option<Value>)| -> LuaResult<bool> {
                let handle_json =
                    lua_to_json(handle).map_err(|e| reg_err(format!("ctx.close_ui: {e}")))?;
                let reason = optional_string_val("ctx.close_ui", "reason", reason)?;
                let out = invoke_router(
                    &st,
                    "ctx.close_ui",
                    SERVICE_UI,
                    "close",
                    json!({ "handle": handle_json, "reason": reason }),
                    None,
                )?;
                Ok(extract_bool_ok(&out))
            },
        )?,
    )?;

    let st = Rc::clone(state);
    ctx.set(
        "wait_ui",
        lua.create_function(move |lua, handle: Value| {
            let handle_json =
                lua_to_json(handle).map_err(|e| reg_err(format!("ctx.wait_ui: {e}")))?;
            let out = invoke_router(
                &st,
                "ctx.wait_ui",
                SERVICE_UI,
                "wait",
                json!({ "handle": handle_json }),
                None,
            )?;
            json_to_lua(lua, &out)
        })?,
    )?;

    let st = Rc::clone(state);
    ctx.set(
        "request_ui",
        lua.create_function(move |lua, doc: Value| {
            let mut doc_json =
                lua_to_json(doc).map_err(|e| reg_err(format!("ctx.request_ui: {e}")))?;
            normalize_document_json(&mut doc_json);
            let handle = invoke_router(
                &st,
                "ctx.request_ui",
                SERVICE_UI,
                "show",
                json!({ "document": doc_json }),
                None,
            )?;
            let response = invoke_router(
                &st,
                "ctx.request_ui",
                SERVICE_UI,
                "wait",
                json!({ "handle": handle }),
                None,
            )?;
            json_to_lua(lua, &response)
        })?,
    )?;
    Ok(())
}

fn attach_jobs_ctx(
    lua: &Lua,
    ctx: &Table,
    state: &Rc<RefCell<IsolatedSetupState>>,
) -> LuaResult<()> {
    let st = Rc::clone(state);
    ctx.set(
        "job_status",
        lua.create_function(move |lua, job_id: Value| {
            let job_id = required_key_arg("ctx.job_status", job_id)?;
            let out = invoke_router(
                &st,
                "ctx.job_status",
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
        })?,
    )?;

    let st = Rc::clone(state);
    ctx.set(
        "list_jobs",
        lua.create_function(move |lua, ()| {
            let out = invoke_router(
                &st,
                "ctx.list_jobs",
                SERVICE_JOBS,
                "list_jobs",
                json!({}),
                None,
            )?;
            json_to_lua(lua, &unwrap_single_field(out, "jobs"))
        })?,
    )?;
    Ok(())
}

fn sanitize_nested_tool_params(params: &mut JsonValue, active_call_id: Option<&str>) {
    let Some(map) = params.as_object_mut() else {
        return;
    };
    map.remove("depth");
    map.remove("parent_call_id");
    let opts = map
        .entry("options".to_string())
        .or_insert_with(|| JsonValue::Object(serde_json::Map::new()));
    if !opts.is_object() {
        *opts = JsonValue::Object(serde_json::Map::new());
    }
    if let Some(opts_map) = opts.as_object_mut() {
        opts_map.remove("depth");
        opts_map.remove("parent_call_id");
        if let Some(parent_id) = active_call_id {
            opts_map.insert(
                "parent_call_id".to_string(),
                JsonValue::String(parent_id.to_string()),
            );
        }
    }
}

fn required_string_val(what: &str, name: &str, value: Value) -> LuaResult<String> {
    match value {
        Value::String(s) => Ok(s.to_string_lossy()),
        Value::Nil => Err(reg_err(format!(
            "{what}: `{name}` is required and must be a string"
        ))),
        other => Err(reg_err(format!(
            "{what}: `{name}` must be a string, got {}",
            other.type_name()
        ))),
    }
}

fn optional_string_val(what: &str, name: &str, value: Option<Value>) -> LuaResult<Option<String>> {
    match value {
        None | Some(Value::Nil) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.to_string_lossy())),
        Some(other) => Err(reg_err(format!(
            "{what}: `{name}` must be a string or nil, got {}",
            other.type_name()
        ))),
    }
}

fn optional_table_json(what: &str, value: Option<Value>) -> LuaResult<JsonValue> {
    match value {
        None | Some(Value::Nil) => Ok(json!({})),
        Some(other) => lua_to_json(other).map_err(|e| reg_err(format!("{what}: {e}"))),
    }
}

pub(crate) fn normalize_input_request_params(params: &mut JsonValue) {
    let Some(map) = params.as_object_mut() else {
        return;
    };
    let Some(input) = map.get_mut("input") else {
        return;
    };
    match input {
        JsonValue::String(text) => {
            *input = json!({
                "content": [{ "type": "text", "text": text.clone() }]
            });
        }
        JsonValue::Array(blocks) => {
            *input = json!({ "content": blocks.clone() });
        }
        JsonValue::Object(obj) if !obj.contains_key("content") => {
            if obj.is_empty() {
                *input = json!({ "content": [] });
            } else {
                let block = JsonValue::Object(obj.clone());
                *input = json!({ "content": [block] });
            }
        }
        _ => {}
    }
}

/// Lua has one empty table for both `{}` and `[]`; normalize empty tables in
/// document list positions to arrays before sending UI documents to the host.
fn normalize_document_json(json: &mut JsonValue) {
    fn empty_table_to_array(value: &mut JsonValue) {
        if matches!(value, JsonValue::Object(map) if map.is_empty()) {
            *value = JsonValue::Array(Vec::new());
        }
    }

    fn normalize_node(value: &mut JsonValue) {
        let Some(map) = value.as_object_mut() else {
            return;
        };
        match map.get("type").and_then(JsonValue::as_str) {
            Some("row") => {
                if let Some(children) = map.get_mut("children") {
                    empty_table_to_array(children);
                    if let Some(items) = children.as_array_mut() {
                        for item in items {
                            normalize_node(item);
                        }
                    }
                }
            }
            Some("select") => {
                if let Some(options) = map.get_mut("options") {
                    empty_table_to_array(options);
                }
            }
            Some("form") => {
                if let Some(fields) = map.get_mut("fields") {
                    empty_table_to_array(fields);
                    if let Some(items) = fields.as_array_mut() {
                        for item in items {
                            normalize_node(item);
                        }
                    }
                }
            }
            Some("list") => {
                if let Some(items) = map.get_mut("items") {
                    empty_table_to_array(items);
                }
            }
            _ => {}
        }
    }

    let Some(map) = json.as_object_mut() else {
        return;
    };
    if let Some(body) = map.get_mut("body") {
        empty_table_to_array(body);
        if let Some(items) = body.as_array_mut() {
            for item in items {
                normalize_node(item);
            }
        }
    }
}
