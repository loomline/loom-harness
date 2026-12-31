//! Registration functions (`loom.register_*`, `loom.on*`, `loom.models`)
//! installed inside each isolated per-extension Lua VM.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use loom_core::{ExecutionMode, ToolScope};
use loom_ext::abi::{
    COMMAND_REGISTER, EVENT_SUBSCRIBE, HOOK_REGISTER, MIDDLEWARE_REGISTER, PROVIDER_REGISTER,
    RichCommandSpec, TOOL_REGISTER, required_middleware_capability,
};
use mlua::{Lua, Result as LuaResult, Table, Value};
use serde_json::{Value as JsonValue, json};

use crate::convert::{field, json_to_lua, lua_to_json};
use crate::isolated::lua_resources::{parse_hook_options, parse_keybinding_hint};
use crate::tool_meta::{
    normalize_json_schema_arrays, parse_annotations_with_read_only, parse_default_active,
    parse_exposure, parse_namespace, validate_tool_schema,
};

use super::types::{
    IsolatedHookKind, IsolatedLifecycleKind, IsolatedMiddlewarePoint, IsolatedRegistration,
    IsolatedSessionMutationKind, IsolatedToolSpec,
};
use super::{
    IsolatedSetupState, expect_table, optional_bool, optional_function, optional_string,
    optional_unsigned, parse_output_mode, reg_err, required_function, required_string,
    store_callback,
};

pub(super) fn install_models(
    lua: &Lua,
    loom: &Table,
    state: &Rc<RefCell<IsolatedSetupState>>,
) -> LuaResult<()> {
    let entries = match state.borrow().model_catalog.clone() {
        Some(JsonValue::Array(entries)) => entries,
        _ => Vec::new(),
    };
    let models = lua.create_table()?;
    let list_entries = entries.clone();
    models.set(
        "list",
        lua.create_function(move |lua, ()| {
            json_to_lua(lua, &JsonValue::Array(list_entries.clone()))
        })?,
    )?;
    let get_entries = entries.clone();
    models.set(
        "get",
        lua.create_function(move |lua, id: Value| {
            let id = match id {
                Value::String(id) => id.to_string_lossy(),
                other => {
                    return Err(reg_err(format!(
                        "loom.models.get: model id must be a string, got {}",
                        other.type_name()
                    )));
                }
            };
            let found = get_entries
                .iter()
                .find(|entry| entry.get("id").and_then(JsonValue::as_str) == Some(id.as_ref()));
            match found {
                Some(entry) => json_to_lua(lua, entry),
                None => Ok(Value::Nil),
            }
        })?,
    )?;
    let mut providers: Vec<String> = entries
        .iter()
        .filter_map(|entry| {
            entry
                .get("provider")
                .and_then(JsonValue::as_str)
                .map(str::to_string)
        })
        .collect();
    providers.sort();
    providers.dedup();
    let providers_json = JsonValue::Array(providers.into_iter().map(JsonValue::String).collect());
    models.set(
        "providers",
        lua.create_function(move |lua, ()| json_to_lua(lua, &providers_json))?,
    )?;
    loom.set("models", models)?;
    Ok(())
}

pub(super) fn install_tool_registration(
    lua: &Lua,
    loom: &Table,
    state: &Rc<RefCell<IsolatedSetupState>>,
) -> LuaResult<()> {
    let st = Rc::clone(state);
    loom.set(
        "register_tool",
        lua.create_function(move |lua, arg: Value| -> LuaResult<()> {
            st.borrow()
                .begin_registration("loom.register_tool", TOOL_REGISTER)?;
            let spec = expect_table(arg, "loom.register_tool")?;
            let name = required_string(&spec, "name", "loom.register_tool")?;
            if name.trim().is_empty() {
                return Err(reg_err("loom.register_tool: `name` must not be empty"));
            }
            let context = format!("loom.register_tool `{name}`");
            let description = optional_string(&spec, "description", &context)?.unwrap_or_default();
            let mut schema_val = field(&spec, "schema");
            if matches!(schema_val, Value::Nil) {
                schema_val = field(&spec, "parameters");
            }
            let mut parameters = match schema_val {
                Value::Nil => json!({ "type": "object", "properties": {} }),
                value @ Value::Table(_) => lua_to_json(value)
                    .map_err(|e| reg_err(format!("{context}: invalid `schema`: {e}")))?,
                other => {
                    return Err(reg_err(format!(
                        "{context}: `schema` must be a table, got {}",
                        other.type_name()
                    )));
                }
            };
            normalize_json_schema_arrays(&mut parameters);
            validate_tool_schema(&name, &parameters)
                .map_err(|e| reg_err(format!("{context}: {e}")))?;

            let execution_mode = match field(&spec, "execution_mode") {
                Value::Nil => ExecutionMode::Parallel,
                Value::String(mode) => match mode.to_string_lossy().as_str() {
                    "parallel" => ExecutionMode::Parallel,
                    "sequential" => ExecutionMode::Sequential,
                    other => {
                        return Err(reg_err(format!(
                            "{context}: `execution_mode` must be 'parallel' or 'sequential', got `{other}`"
                        )));
                    }
                },
                other => {
                    return Err(reg_err(format!(
                        "{context}: `execution_mode` must be a string, got {}",
                        other.type_name()
                    )));
                }
            };
            let timeout = match optional_unsigned(&spec, "timeout_ms", &context)? {
                None => None,
                Some(0) => {
                    return Err(reg_err(format!(
                        "{context}: `timeout_ms` must be greater than 0"
                    )));
                }
                Some(ms) => Some(Duration::from_millis(ms)),
            };
            let explicit_read_only = match field(&spec, "read_only") {
                Value::Nil => None,
                Value::Boolean(value) => Some(value),
                other => {
                    return Err(reg_err(format!(
                        "{context}: `read_only` must be a boolean, got {}",
                        other.type_name()
                    )));
                }
            };
            let scope = match field(&spec, "scope") {
                Value::Nil => ToolScope::All,
                Value::String(s) => match s.to_string_lossy().as_str() {
                    "all" => ToolScope::All,
                    "main" => ToolScope::Main,
                    other => {
                        return Err(reg_err(format!(
                            "{context}: `scope` must be 'all' or 'main', got `{other}`"
                        )));
                    }
                },
                other => {
                    return Err(reg_err(format!(
                        "{context}: `scope` must be a string, got {}",
                        other.type_name()
                    )));
                }
            };
            let exposure = parse_exposure(&spec, &context)?;
            let namespace = parse_namespace(&spec, &context)?;
            let default_active = parse_default_active(&spec, &context, exposure)?;
            let (read_only, annotations) =
                parse_annotations_with_read_only(&spec, &context, explicit_read_only)?;
            let execute = required_function(&spec, "execute", &context)?;
            let callback_key = st.borrow_mut().next_key("tool", &name);
            store_callback(lua, &callback_key, execute)?;
            st.borrow_mut()
                .registrations
                .push(IsolatedRegistration::Tool(IsolatedToolSpec {
                    name,
                    description,
                    parameters,
                    callback_key,
                    execution_mode,
                    timeout,
                    read_only,
                    scope,
                    exposure,
                    namespace,
                    default_active,
                    annotations,
                }));
            Ok(())
        })?,
    )?;
    Ok(())
}

pub(super) fn install_hook_registration(
    lua: &Lua,
    loom: &Table,
    state: &Rc<RefCell<IsolatedSetupState>>,
) -> LuaResult<()> {
    let st = Rc::clone(state);
    loom.set(
        "on",
        lua.create_function(
            move |lua, (event_name, callback, opts): (Value, Value, Option<Value>)| {
                let event_name = match event_name {
                    Value::String(s) => s.to_string_lossy(),
                    other => {
                        return Err(reg_err(format!(
                            "loom.on: event name must be a string, got {}",
                            other.type_name()
                        )));
                    }
                };
                let is_notification = IsolatedLifecycleKind::parse(&event_name).is_some();
                let is_hook = IsolatedHookKind::parse(&event_name).is_some()
                    || IsolatedSessionMutationKind::parse(&event_name).is_some()
                    || event_name == "resource_discovery";
                if !is_notification && !is_hook {
                    return Err(reg_err(format!(
                        "loom.on: unknown hook event `{event_name}` (expected a hook point, life cycle event, or on_system_prompt)"
                    )));
                }
                let capability = if is_notification {
                    EVENT_SUBSCRIBE
                } else {
                    HOOK_REGISTER
                };
                st.borrow().begin_registration("loom.on", capability)?;
                let func = match callback {
                    Value::Function(f) => f,
                    other => {
                        return Err(reg_err(format!(
                            "loom.on `{event_name}`: callback must be a function, got {}",
                            other.type_name()
                        )));
                    }
                };
                if let Some(kind) = IsolatedHookKind::parse(&event_name) {
                    let key = st.borrow_mut().next_key("hook", &event_name);
                    let registration = parse_hook_options(&event_name, key.clone(), opts)?;
                    store_callback(lua, &key, func)?;
                    st.borrow_mut()
                        .registrations
                        .push(IsolatedRegistration::Hook {
                            kind,
                            event_name,
                            callback_key: key,
                            registration,
                        });
                    return Ok(());
                }
                if let Some(kind) = IsolatedSessionMutationKind::parse(&event_name) {
                    let key = st.borrow_mut().next_key("session_mutation", &event_name);
                    store_callback(lua, &key, func)?;
                    st.borrow_mut()
                        .registrations
                        .push(IsolatedRegistration::SessionMutation {
                            kind,
                            event_name,
                            callback_key: key,
                        });
                    return Ok(());
                }
                if event_name == "resource_discovery" {
                    let key = st.borrow_mut().next_key("hook", &event_name);
                    store_callback(lua, &key, func)?;
                    st.borrow_mut()
                        .registrations
                        .push(IsolatedRegistration::ResourceDiscovery {
                            event_name,
                            callback_key: key,
                        });
                    return Ok(());
                }
                if let Some(kind) = IsolatedLifecycleKind::parse(&event_name) {
                    let key = st.borrow_mut().next_key("lifecycle", &event_name);
                    store_callback(lua, &key, func)?;
                    st.borrow_mut()
                        .registrations
                        .push(IsolatedRegistration::Lifecycle {
                            kind,
                            event_name,
                            callback_key: key,
                        });
                    return Ok(());
                }
                unreachable!()
            },
        )?,
    )?;
    let st = Rc::clone(state);
    loom.set(
        "on_custom",
        lua.create_function(
            move |lua, (point, callback, opts): (Value, Value, Option<Value>)| {
                let point = match point {
                    Value::String(s) => s.to_string_lossy(),
                    other => {
                        return Err(reg_err(format!(
                            "loom.on_custom: point name must be a string, got {}",
                            other.type_name()
                        )));
                    }
                };
                if point.trim().is_empty() || point.trim() != point {
                    return Err(reg_err(
                        "loom.on_custom: point name must be non-empty without surrounding whitespace",
                    ));
                }
                if loom_ext::abi::is_reserved_point_name(&point)
                    || IsolatedHookKind::parse(&point).is_some()
                    || IsolatedSessionMutationKind::parse(&point).is_some()
                    || IsolatedLifecycleKind::parse(&point).is_some()
                {
                    return Err(reg_err(format!(
                        "loom.on_custom: `{point}` collides with a reserved built-in hook or lifecycle event"
                    )));
                }
                st.borrow().begin_registration("loom.on_custom", HOOK_REGISTER)?;
                let func = match callback {
                    Value::Function(f) => f,
                    other => {
                        return Err(reg_err(format!(
                            "loom.on_custom `{point}`: callback must be a function, got {}",
                            other.type_name()
                        )));
                    }
                };
                let key = st.borrow_mut().next_key("custom_point", &point);
                let registration = parse_hook_options(&point, key.clone(), opts)?;
                store_callback(lua, &key, func)?;
                st.borrow_mut()
                    .registrations
                    .push(IsolatedRegistration::CustomPoint {
                        point,
                        callback_key: key,
                        registration,
                    });
                Ok(())
            },
        )?,
    )?;
    Ok(())
}

pub(super) fn install_command_registration(
    lua: &Lua,
    loom: &Table,
    state: &Rc<RefCell<IsolatedSetupState>>,
) -> LuaResult<()> {
    let st = Rc::clone(state);
    loom.set(
        "register_command",
        lua.create_function(move |lua, arg: Value| {
            st.borrow()
                .begin_registration("loom.register_command", COMMAND_REGISTER)?;
            let table = expect_table(arg, "loom.register_command")?;
            let name = required_string(&table, "name", "loom.register_command")?;
            if name.trim().is_empty() || name.starts_with('/') {
                return Err(reg_err(format!(
                    "loom.register_command `{name}`: invalid command name"
                )));
            }
            let context = format!("loom.register_command `{name}`");
            let complete = optional_function(&table, "complete", &context)?;
            let has_completions = complete.is_some();
            let spec = RichCommandSpec {
                name: name.clone(),
                description: optional_string(&table, "description", &context)?,
                argument_hint: optional_string(&table, "argument_hint", &context)?,
                output_mode: parse_output_mode(&table, &context)?,
                action: optional_string(&table, "action", &context)?,
                hidden: optional_bool(&table, "hidden", &context)?,
                overrides_local: optional_bool(&table, "overrides_local", &context)?,
                has_completions,
                keybinding_hint: parse_keybinding_hint(&table, &context)?,
            };
            let execute = required_function(&table, "execute", &context)?;
            let callback_key = st.borrow_mut().next_key("command", &name);
            store_callback(lua, &callback_key, execute)?;
            let complete_callback_key = match complete {
                Some(func) => {
                    let key = st.borrow_mut().next_key("command_complete", &name);
                    store_callback(lua, &key, func)?;
                    Some(key)
                }
                None => None,
            };
            st.borrow_mut()
                .registrations
                .push(IsolatedRegistration::Command {
                    spec,
                    callback_key,
                    complete_callback_key,
                });
            Ok(())
        })?,
    )?;
    Ok(())
}

pub(super) fn install_provider_registration(
    lua: &Lua,
    loom: &Table,
    state: &Rc<RefCell<IsolatedSetupState>>,
) -> LuaResult<()> {
    let st = Rc::clone(state);
    loom.set(
        "register_provider",
        lua.create_function(move |lua, arg: Value| {
            st.borrow()
                .begin_registration("loom.register_provider", PROVIDER_REGISTER)?;
            let spec = expect_table(arg, "loom.register_provider")?;
            let name = required_string(&spec, "name", "loom.register_provider")?;
            if name.trim().is_empty() {
                return Err(reg_err("loom.register_provider: `name` must not be empty"));
            }
            let context = format!("loom.register_provider `{name}`");
            let stream = required_function(&spec, "stream", &context)?;
            let catalog_models = match field(&spec, "models") {
                Value::Nil => Vec::new(),
                value @ Value::Table(_) => match lua_to_json(value)
                    .map_err(|e| reg_err(format!("{context}: invalid `models`: {e}")))?
                {
                    JsonValue::Array(items) => items,
                    JsonValue::Object(map) if map.is_empty() => Vec::new(),
                    _ => {
                        return Err(reg_err(format!(
                            "{context}: `models` must be an array table"
                        )));
                    }
                },
                other => {
                    return Err(reg_err(format!(
                        "{context}: `models` must be a table, got {}",
                        other.type_name()
                    )));
                }
            };
            let callback_key = st.borrow_mut().next_key("provider", &name);
            store_callback(lua, &callback_key, stream)?;
            st.borrow_mut()
                .registrations
                .push(IsolatedRegistration::Provider {
                    name,
                    callback_key,
                    catalog_models,
                });
            Ok(())
        })?,
    )?;
    Ok(())
}

pub(super) fn install_middleware_registration(
    lua: &Lua,
    loom: &Table,
    state: &Rc<RefCell<IsolatedSetupState>>,
) -> LuaResult<()> {
    let st = Rc::clone(state);
    loom.set(
        "register_middleware",
        lua.create_function(move |lua, arg: Value| {
            st.borrow()
                .begin_registration("loom.register_middleware", MIDDLEWARE_REGISTER)?;
            let spec = expect_table(arg, "loom.register_middleware")?;
            let explicit_name = optional_string(&spec, "name", "loom.register_middleware")?;
            let mut callbacks = Vec::new();
            for host_only in ["compaction", "system_prompt"] {
                if !matches!(field(&spec, host_only), Value::Nil) {
                    return Err(reg_err(format!(
                        "loom.register_middleware: `{host_only}` middleware is host-only (in-process Rust); Lua extensions support only `model_call` and `tool_call`"
                    )));
                }
            }
            for point in [
                IsolatedMiddlewarePoint::ModelCall,
                IsolatedMiddlewarePoint::ToolCall,
            ] {
                match field(&spec, point.as_str()) {
                    Value::Nil => {}
                    Value::Function(func) => {
                        let required = required_middleware_capability(point.to_core());
                        st.borrow()
                            .begin_registration("loom.register_middleware", required)?;
                        let key = st.borrow_mut().next_key("mw", point.as_str());
                        store_callback(lua, &key, func)?;
                        callbacks.push((point, key));
                    }
                    other => {
                        return Err(reg_err(format!(
                            "loom.register_middleware: `{}` must be a function, got {}",
                            point.as_str(),
                            other.type_name()
                        )));
                    }
                }
            }
            if callbacks.is_empty() {
                return Err(reg_err(
                    "loom.register_middleware: at least one middleware callback is required",
                ));
            }
            let id = match explicit_name {
                Some(name) if !name.trim().is_empty() => name,
                _ => {
                    let mut st_mut = st.borrow_mut();
                    st_mut.next_seq += 1;
                    format!("{}:middleware:{}", st_mut.extension_id, st_mut.next_seq)
                }
            };
            st.borrow_mut()
                .registrations
                .push(IsolatedRegistration::Middleware { id, callbacks });
            Ok(())
        })?,
    )?;
    Ok(())
}
