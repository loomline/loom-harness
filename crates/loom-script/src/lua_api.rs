//! The Lua-facing `loom` registration table.
//!
//! Registration closures validate arguments, enforce generation currency and the
//! operation capability token through `loom_ext::ExtensionContext`, and record
//! owned descriptors on [`SetupState`]. All callbacks are stored in the hidden
//! callback table by opaque keys so the host can invoke them through the actor.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use loom_core::{ExecutionMode, PermissionMode, ToolScope};
use loom_ext::{
    COMMAND_REGISTER, EVENT_SUBSCRIBE, HOOK_REGISTER, MIDDLEWARE_REGISTER, PROVIDER_REGISTER,
    SKILL_REGISTER, SUBAGENT_REGISTER, TEMPLATE_REGISTER, TOOL_REGISTER,
};
use loom_subagent::SubagentDefinition;
use mlua::{Function, Lua, Result as LuaResult, Table, Value};
use serde_json::json;

use crate::bridge::{parse_model_complete_json, parse_state_status_json};
use crate::bus::install_bus;
use crate::convert::{field, json_to_lua, lua_to_json};
use crate::jobs_api::install_jobs;
use crate::lifetimes::install_lifetimes;
use crate::registrations::{
    HookEvent, MiddlewarePoint, MiddlewareRegistration, RegistrationDescriptor, SetupState,
    ToolRegistration,
};
use crate::runtime::{APPEND_ENTRY_KEY, CALLBACKS_KEY};
use crate::session_api::parse_append_content;
use crate::tool_meta::{
    normalize_json_schema_arrays, parse_annotations_with_read_only, parse_default_active,
    parse_exposure, parse_namespace, validate_tool_schema,
};

pub(crate) fn reg_err(message: impl Into<String>) -> mlua::Error {
    mlua::Error::RuntimeError(message.into())
}

fn ensure_accepting(state: &Rc<RefCell<SetupState>>, what: &str) -> LuaResult<()> {
    if state.borrow().accepting {
        Ok(())
    } else {
        Err(reg_err(format!(
            "{what} can only be called while extension scripts are loading"
        )))
    }
}

/// Returns the active context, rejecting stale generations before any other
/// validation so old callbacks cannot mutate host state.
pub(crate) fn current_context(
    state: &Rc<RefCell<SetupState>>,
    what: &str,
) -> LuaResult<loom_ext::ExtensionContext> {
    let context = state.borrow().active_context.clone().ok_or_else(|| {
        reg_err(format!(
            "{what} can only be called while extension scripts are loading"
        ))
    })?;
    context
        .ensure_current()
        .map_err(|error| reg_err(error.to_string()))?;
    Ok(context)
}

pub(crate) fn begin_registration(
    state: &Rc<RefCell<SetupState>>,
    what: &str,
    token: &str,
) -> LuaResult<loom_ext::ExtensionContext> {
    let context = current_context(state, what)?;
    ensure_accepting(state, what)?;
    context
        .require_capability(token)
        .map_err(|error| reg_err(format!("{what}: {error}")))?;
    Ok(context)
}

fn expect_table(value: Value, context: &str) -> LuaResult<Table> {
    match value {
        Value::Table(table) => Ok(table),
        other => Err(reg_err(format!(
            "{context}: expected a table argument, got {}",
            other.type_name()
        ))),
    }
}

fn required_string(table: &Table, key: &str, context: &str) -> LuaResult<String> {
    match field(table, key) {
        Value::String(s) => Ok(s.to_string_lossy()),
        Value::Nil => Err(reg_err(format!(
            "{context}: `{key}` is required and must be a string"
        ))),
        other => Err(reg_err(format!(
            "{context}: `{key}` must be a string, got {}",
            other.type_name()
        ))),
    }
}

fn optional_string(table: &Table, key: &str, context: &str) -> LuaResult<String> {
    match field(table, key) {
        Value::Nil => Ok(String::new()),
        Value::String(s) => Ok(s.to_string_lossy()),
        other => Err(reg_err(format!(
            "{context}: `{key}` must be a string, got {}",
            other.type_name()
        ))),
    }
}

fn optional_string_option(table: &Table, key: &str, context: &str) -> LuaResult<Option<String>> {
    match field(table, key) {
        Value::Nil => Ok(None),
        Value::String(s) => Ok(Some(s.to_string_lossy())),
        other => Err(reg_err(format!(
            "{context}: `{key}` must be a string, got {}",
            other.type_name()
        ))),
    }
}

fn optional_string_list(table: &Table, key: &str, context: &str) -> LuaResult<Option<Vec<String>>> {
    match field(table, key) {
        Value::Nil => Ok(None),
        Value::Table(values) => {
            let len = values.raw_len();
            let mut items = Vec::with_capacity(len);
            for index in 1..=len {
                match values.raw_get::<Value>(index)? {
                    Value::String(s) => items.push(s.to_string_lossy()),
                    other => {
                        return Err(reg_err(format!(
                            "{context}: `{key}[{index}]` must be a string, got {}",
                            other.type_name()
                        )));
                    }
                }
            }
            Ok(Some(items))
        }
        other => Err(reg_err(format!(
            "{context}: `{key}` must be a table, got {}",
            other.type_name()
        ))),
    }
}

fn optional_unsigned(table: &Table, key: &str, context: &str) -> LuaResult<Option<u64>> {
    match field(table, key) {
        Value::Nil => Ok(None),
        Value::Integer(value) if value >= 0 => Ok(Some(value as u64)),
        Value::Number(value) if value >= 0.0 && value.fract() == 0.0 => Ok(Some(value as u64)),
        Value::Integer(_) | Value::Number(_) => Err(reg_err(format!(
            "{context}: `{key}` must be a non-negative integer"
        ))),
        other => Err(reg_err(format!(
            "{context}: `{key}` must be a number, got {}",
            other.type_name()
        ))),
    }
}

fn required_function(table: &Table, key: &str, context: &str) -> LuaResult<Function> {
    match field(table, key) {
        Value::Function(func) => Ok(func),
        Value::Nil => Err(reg_err(format!(
            "{context}: `{key}` is required and must be a function"
        ))),
        other => Err(reg_err(format!(
            "{context}: `{key}` must be a function, got {}",
            other.type_name()
        ))),
    }
}

fn callbacks_table(lua: &Lua) -> LuaResult<Table> {
    lua.named_registry_value(CALLBACKS_KEY)
}

pub(crate) fn store_callback(lua: &Lua, key: &str, callback: Function) -> LuaResult<()> {
    callbacks_table(lua)?.set(key, callback)
}

pub(crate) fn next_key(state: &Rc<RefCell<SetupState>>, prefix: &str, name: &str) -> String {
    state.borrow_mut().next_key(prefix, name)
}

fn default_schema() -> serde_json::Value {
    json!({ "type": "object", "properties": {} })
}

fn parameters_from_spec(
    spec: &Table,
    tool_name: &str,
    context: &str,
) -> LuaResult<serde_json::Value> {
    let mut value = field(spec, "schema");
    if matches!(value, Value::Nil) {
        value = field(spec, "parameters");
    }
    let mut schema = match value {
        Value::Nil => default_schema(),
        value @ Value::Table(_) => lua_to_json(value)
            .map_err(|error| reg_err(format!("{context}: invalid `schema`: {error}")))?,
        other => {
            return Err(reg_err(format!(
                "{context}: `schema` must be a table, got {}",
                other.type_name()
            )));
        }
    };
    normalize_json_schema_arrays(&mut schema);
    validate_tool_schema(tool_name, &schema)
        .map_err(|error| reg_err(format!("{context}: {error}")))?;
    Ok(schema)
}

fn install_models(lua: &Lua, loom: &Table, state: &Rc<RefCell<SetupState>>) -> LuaResult<()> {
    let entries = match state.borrow().model_catalog.clone() {
        Some(serde_json::Value::Array(entries)) => entries,
        _ => Vec::new(),
    };
    let models = lua.create_table()?;
    let list_entries = entries.clone();
    let list = lua.create_function(move |lua: &Lua, ()| -> LuaResult<Value> {
        json_to_lua(lua, &serde_json::Value::Array(list_entries.clone()))
    })?;
    models.set("list", list)?;
    let get_entries = entries.clone();
    let get = lua.create_function(move |lua: &Lua, id: Value| -> LuaResult<Value> {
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
            .find(|entry| entry.get("id").and_then(serde_json::Value::as_str) == Some(id.as_ref()));
        match found {
            Some(entry) => json_to_lua(lua, entry),
            None => Ok(Value::Nil),
        }
    })?;
    models.set("get", get)?;
    let mut providers: Vec<String> = entries
        .iter()
        .filter_map(|entry| {
            entry
                .get("provider")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
        })
        .collect();
    providers.sort();
    providers.dedup();
    let providers_json = serde_json::Value::Array(
        providers
            .into_iter()
            .map(serde_json::Value::String)
            .collect(),
    );
    let providers = lua.create_function(move |lua: &Lua, ()| -> LuaResult<Value> {
        json_to_lua(lua, &providers_json)
    })?;
    models.set("providers", providers)?;
    loom.set("models", models)?;
    Ok(())
}

/// Installs the `loom` global table and the hidden callback table.
pub(crate) fn setup_lua(lua: &Lua, state: &Rc<RefCell<SetupState>>) -> LuaResult<()> {
    let callbacks = lua.create_table()?;
    lua.set_named_registry_value(CALLBACKS_KEY, callbacks)?;

    let loom = lua.create_table()?;

    let state_ref = Rc::clone(state);
    let register_tool = lua.create_function(move |lua: &Lua, arg: Value| -> LuaResult<()> {
        begin_registration(&state_ref, "loom.register_tool", TOOL_REGISTER)?;
        let spec = expect_table(arg, "loom.register_tool")?;
        let name = required_string(&spec, "name", "loom.register_tool")?;
        if name.is_empty() {
            return Err(reg_err("loom.register_tool: `name` must not be empty"));
        }
        let context = format!("loom.register_tool `{name}`");
        let description = optional_string(&spec, "description", &context)?;
        let parameters = parameters_from_spec(&spec, &name, &context)?;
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
            Some(millis) => Some(Duration::from_millis(millis)),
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
            Value::String(scope) => match scope.to_string_lossy().as_str() {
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
        let callback_key = next_key(&state_ref, "tool", &name);
        store_callback(lua, &callback_key, execute)?;
        state_ref
            .borrow_mut()
            .registrations
            .push(RegistrationDescriptor::Tool(ToolRegistration {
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
    })?;
    loom.set("register_tool", register_tool)?;

    let state_ref = Rc::clone(state);
    let on = lua.create_function(
        move |lua: &Lua, (event_name, callback): (Value, Value)| -> LuaResult<()> {
            let event_name = match event_name {
                Value::String(s) => s.to_string_lossy(),
                other => {
                    return Err(reg_err(format!(
                        "loom.on: event name must be a string, got {}",
                        other.type_name()
                    )));
                }
            };
            let Some(event) = HookEvent::parse(&event_name) else {
                return Err(reg_err(format!(
                    "loom.on: unknown hook event `{event_name}` (expected a hook point, life cycle event, or on_system_prompt)"
                )));
            };
            if event_name == "agent_settled" {
                begin_registration(&state_ref, "loom.on", EVENT_SUBSCRIBE)?;
                let callback = match callback {
                    Value::Function(func) => func,
                    other => {
                        return Err(reg_err(format!(
                            "loom.on `{event_name}`: callback must be a function, got {}",
                            other.type_name()
                        )));
                    }
                };
                let callback_key = next_key(&state_ref, "settled", &event_name);
                store_callback(lua, &callback_key, callback)?;
                state_ref
                    .borrow_mut()
                    .registrations
                    .push(RegistrationDescriptor::Settled { callback_key });
                return Ok(());
            }
            let token = if event.is_notification() {
                EVENT_SUBSCRIBE
            } else {
                HOOK_REGISTER
            };
            begin_registration(&state_ref, "loom.on", token)?;
            let callback = match callback {
                Value::Function(func) => func,
                other => {
                    return Err(reg_err(format!(
                        "loom.on `{event_name}`: callback must be a function, got {}",
                        other.type_name()
                    )));
                }
            };
            match event {
                HookEvent::Notification(kind) => {
                    let callback_key = next_key(&state_ref, "event", kind.as_str());
                    store_callback(lua, &callback_key, callback)?;
                    state_ref
                        .borrow_mut()
                        .registrations
                        .push(RegistrationDescriptor::Event {
                            kind,
                            event_name,
                            callback_key,
                        });
                }
                HookEvent::SessionMutation(hook) => {
                    let callback_key = next_key(&state_ref, "session_mutation", &event_name);
                    store_callback(lua, &callback_key, callback)?;
                    state_ref
                        .borrow_mut()
                        .registrations
                        .push(RegistrationDescriptor::SessionMutation {
                            hook,
                            event_name,
                            callback_key,
                        });
                }
                _ => {
                    let callback_key = next_key(&state_ref, "hook", &event_name);
                    store_callback(lua, &callback_key, callback)?;
                    state_ref
                        .borrow_mut()
                        .registrations
                        .push(RegistrationDescriptor::Hook {
                            event,
                            event_name,
                            callback_key,
                        });
                }
            }
            Ok(())
        },
    )?;
    loom.set("on", on)?;

    let state_ref = Rc::clone(state);
    let register_middleware = lua.create_function(move |lua: &Lua, arg: Value| -> LuaResult<()> {
        begin_registration(&state_ref, "loom.register_middleware", MIDDLEWARE_REGISTER)?;
        let spec = expect_table(arg, "loom.register_middleware")?;
        let name = match field(&spec, "name") {
            Value::Nil => None,
            Value::String(s) => {
                let name = s.to_string_lossy();
                (!name.is_empty()).then_some(name)
            }
            other => {
                return Err(reg_err(format!(
                    "loom.register_middleware: `name` must be a string, got {}",
                    other.type_name()
                )));
            }
        };
        let mut callbacks = Vec::new();
        for point in [
            MiddlewarePoint::ModelCall,
            MiddlewarePoint::ToolCall,
            MiddlewarePoint::Compaction,
            MiddlewarePoint::SystemPrompt,
        ] {
            match field(&spec, point.as_str()) {
                Value::Nil => {}
                Value::Function(func) => {
                    let key = next_key(&state_ref, "middleware", point.as_str());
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
                "loom.register_middleware: at least one of `model_call`, `tool_call`, `compaction`, `system_prompt` is required",
            ));
        }
        state_ref
            .borrow_mut()
            .registrations
            .push(RegistrationDescriptor::Middleware(MiddlewareRegistration {
                name,
                callbacks,
            }));
        Ok(())
    })?;
    loom.set("register_middleware", register_middleware)?;

    let state_ref = Rc::clone(state);
    let register_command = lua.create_function(move |lua: &Lua, arg: Value| -> LuaResult<()> {
        begin_registration(&state_ref, "loom.register_command", COMMAND_REGISTER)?;
        let spec = expect_table(arg, "loom.register_command")?;
        let name = required_string(&spec, "name", "loom.register_command")?;
        if name.is_empty() {
            return Err(reg_err("loom.register_command: `name` must not be empty"));
        }
        if name.starts_with('/') {
            return Err(reg_err(format!(
                "loom.register_command `{name}`: `name` must not start with '/'"
            )));
        }
        let context = format!("loom.register_command `{name}`");
        let description = optional_string(&spec, "description", &context)?;
        let execute = required_function(&spec, "execute", &context)?;
        let callback_key = next_key(&state_ref, "command", &name);
        store_callback(lua, &callback_key, execute)?;
        state_ref
            .borrow_mut()
            .registrations
            .push(RegistrationDescriptor::Command {
                name,
                description,
                callback_key,
            });
        Ok(())
    })?;
    loom.set("register_command", register_command)?;

    let state_ref = Rc::clone(state);
    let register_provider = lua.create_function(move |lua: &Lua, arg: Value| -> LuaResult<()> {
        begin_registration(&state_ref, "loom.register_provider", PROVIDER_REGISTER)?;
        let spec = expect_table(arg, "loom.register_provider")?;
        let name = required_string(&spec, "name", "loom.register_provider")?;
        if name.is_empty() {
            return Err(reg_err("loom.register_provider: `name` must not be empty"));
        }
        let context = format!("loom.register_provider `{name}`");
        let stream = required_function(&spec, "stream", &context)?;
        let callback_key = next_key(&state_ref, "provider", &name);
        store_callback(lua, &callback_key, stream)?;
        state_ref
            .borrow_mut()
            .registrations
            .push(RegistrationDescriptor::Provider { name, callback_key });
        Ok(())
    })?;
    loom.set("register_provider", register_provider)?;

    let state_ref = Rc::clone(state);
    let register_skill = lua.create_function(move |_, arg: Value| -> LuaResult<()> {
        begin_registration(&state_ref, "loom.register_skill", SKILL_REGISTER)?;
        let spec = expect_table(arg, "loom.register_skill")?;
        let name = required_string(&spec, "name", "loom.register_skill")?;
        if name.is_empty() {
            return Err(reg_err("loom.register_skill: `name` must not be empty"));
        }
        let context = format!("loom.register_skill `{name}`");
        let description = optional_string(&spec, "description", &context)?;
        let instructions = required_string(&spec, "instructions", &context)?;
        state_ref
            .borrow_mut()
            .registrations
            .push(RegistrationDescriptor::Skill {
                name,
                description,
                instructions,
            });
        Ok(())
    })?;
    loom.set("register_skill", register_skill)?;

    let state_ref = Rc::clone(state);
    let register_template = lua.create_function(move |_, arg: Value| -> LuaResult<()> {
        begin_registration(&state_ref, "loom.register_template", TEMPLATE_REGISTER)?;
        let spec = expect_table(arg, "loom.register_template")?;
        let name = required_string(&spec, "name", "loom.register_template")?;
        if name.is_empty() {
            return Err(reg_err("loom.register_template: `name` must not be empty"));
        }
        let context = format!("loom.register_template `{name}`");
        let description = optional_string(&spec, "description", &context)?;
        let template = required_string(&spec, "template", &context)?;
        state_ref
            .borrow_mut()
            .registrations
            .push(RegistrationDescriptor::Template {
                name,
                description,
                template,
            });
        Ok(())
    })?;
    loom.set("register_template", register_template)?;

    let state_ref = Rc::clone(state);
    let register_subagent = lua.create_function(move |_, arg: Value| -> LuaResult<()> {
        begin_registration(&state_ref, "loom.register_subagent", SUBAGENT_REGISTER)?;
        let spec = expect_table(arg, "loom.register_subagent")?;
        let name = required_string(&spec, "name", "loom.register_subagent")?;
        let context = format!("loom.register_subagent `{name}`");
        let description = optional_string(&spec, "description", &context)?;
        let prompt = optional_string_option(&spec, "prompt", &context)?;
        let model = optional_string_option(&spec, "model", &context)?;
        let tools = optional_string_list(&spec, "tools", &context)?;
        let disallowed_tools =
            optional_string_list(&spec, "disallowed_tools", &context)?.unwrap_or_default();
        let permission_mode = match field(&spec, "permission_mode") {
            Value::Nil => None,
            Value::String(s) => Some(PermissionMode::new(s.to_string_lossy())),
            other => {
                return Err(reg_err(format!(
                    "{context}: `permission_mode` must be a string, got {}",
                    other.type_name()
                )));
            }
        };
        let max_turns = optional_unsigned(&spec, "max_turns", &context)?
            .map(|value| {
                usize::try_from(value)
                    .map_err(|_| reg_err(format!("{context}: `max_turns` is out of range")))
            })
            .transpose()?;
        let timeout_ms = optional_unsigned(&spec, "timeout_ms", &context)?;
        let definition = SubagentDefinition {
            name,
            description,
            prompt,
            model,
            tools,
            disallowed_tools,
            permission_mode,
            max_turns,
            timeout_ms,
        };
        definition
            .validate()
            .map_err(|error| reg_err(format!("{context}: {}", error.message)))?;
        state_ref
            .borrow_mut()
            .registrations
            .push(RegistrationDescriptor::Subagent { definition });
        Ok(())
    })?;
    loom.set("register_subagent", register_subagent)?;

    let state_ref = Rc::clone(state);
    let append_entry = lua.create_function(move |_, arg: Value| -> LuaResult<String> {
        let context = current_context(&state_ref, "loom.append_entry")?;
        let options = expect_table(arg, "loom.append_entry")?;
        let namespace = match field(&options, "namespace") {
            Value::Nil => "extension".to_string(),
            Value::String(s) => {
                let namespace = s.to_string_lossy();
                if namespace.is_empty() {
                    return Err(reg_err("loom.append_entry: `namespace` must not be empty"));
                }
                namespace
            }
            other => {
                return Err(reg_err(format!(
                    "loom.append_entry: `namespace` must be a string, got {}",
                    other.type_name()
                )));
            }
        };
        let data = field(&options, "data");
        if matches!(data, Value::Nil) {
            return Err(reg_err("loom.append_entry: `data` is required"));
        }
        let data = lua_to_json(data)
            .map_err(|error| reg_err(format!("loom.append_entry: invalid `data`: {error}")))?;
        context
            .append_entry(&namespace, data)
            .map_err(|error| reg_err(error.to_string()))
    })?;
    lua.set_named_registry_value(APPEND_ENTRY_KEY, append_entry.clone())?;
    loom.set("append_entry", append_entry)?;

    let state_ref = Rc::clone(state);
    let append_content = lua.create_function(move |_, arg: Value| -> LuaResult<String> {
        let context = current_context(&state_ref, "loom.append_content")?;
        let (custom_type, visibility, provenance, content) =
            parse_append_content(arg, &context, "loom.append_content")?;
        context
            .append_extension_content(&custom_type, visibility, provenance, content)
            .map_err(|error| reg_err(format!("loom.append_content: {}", error.message)))
    })?;
    loom.set("append_content", append_content)?;

    let state_ref = Rc::clone(state);
    let set_state = lua.create_function(move |_, arg: Value| -> LuaResult<String> {
        let context = current_context(&state_ref, "loom.set_state")?;
        let options = expect_table(arg, "loom.set_state")?;
        let key = match field(&options, "key") {
            Value::String(key) if !key.to_string_lossy().is_empty() => key.to_string_lossy(),
            Value::String(_) | Value::Nil => {
                return Err(reg_err(
                    "loom.set_state: `key` (state key) must be a non-empty string",
                ));
            }
            other => {
                return Err(reg_err(format!(
                    "loom.set_state: `key` (state key) must be a string, got {}",
                    other.type_name()
                )));
            }
        };
        let value = field(&options, "value");
        if matches!(value, Value::Nil) {
            return Err(reg_err("loom.set_state: `value` is required"));
        }
        let value = lua_to_json(value)
            .map_err(|error| reg_err(format!("loom.set_state: invalid `value`: {error}")))?;
        let status_value = field(&options, "status");
        let status_json =
            if matches!(status_value, Value::Nil) {
                None
            } else {
                Some(lua_to_json(status_value).map_err(|error| {
                    reg_err(format!("loom.set_state: invalid `status`: {error}"))
                })?)
            };
        let status = parse_state_status_json(status_json)
            .map_err(|error| reg_err(format!("loom.set_state: {error}")))?;
        context
            .append_state(&key, value, status)
            .map_err(|error| reg_err(error.to_string()))
    })?;
    loom.set("set_state", set_state)?;

    let state_ref = Rc::clone(state);
    let model = lua.create_table()?;
    let complete = lua.create_function(move |_, arg: Value| -> LuaResult<String> {
        let context = current_context(&state_ref, "loom.model.complete")?;
        let json =
            lua_to_json(arg).map_err(|error| reg_err(format!("loom.model.complete: {error}")))?;
        let request = parse_model_complete_json(json)
            .map_err(|error| reg_err(format!("loom.model.complete: {error}")))?;
        context
            .model_complete(request)
            .map_err(|error| reg_err(format!("loom.model.complete: {}", error.message)))
    })?;
    model.set("complete", complete)?;
    loom.set("model", model)?;

    install_models(lua, &loom, state)?;

    install_lifetimes(lua, &loom, state)?;
    install_bus(lua, &loom, state)?;
    install_jobs(lua, &loom, state)?;
    crate::json_api::install_json(lua, &loom)?;
    crate::ui::install_ui(lua, &loom, state)?;

    lua.globals().set("loom", loom)?;
    Ok(())
}
