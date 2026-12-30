//! Resource, slot, and subagent registration APIs installed inside each
//! isolated Lua extension VM.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use loom_core::HookRegistration;
use loom_ext::abi::{
    MCP_REGISTER, McpServerContribution, PROMPT_MODIFY, PromptSectionContribution,
    RESOURCE_REGISTER, ResourceKind, SKILL_REGISTER, SUBAGENT_REGISTER, TEMPLATE_REGISTER,
    TOOL_REGISTER, ToolGroupContribution,
};
use loom_subagent::decode_subagent_definition;
use mlua::{Lua, Result as LuaResult, Table, Value};
use serde_json::{Map, Value as JsonValue, json};

use crate::convert::{field, lua_to_json};
use crate::isolated::lua_api::{
    IsolatedRegistration, IsolatedSetupState, expect_table, optional_string, reg_err,
    required_string, store_callback,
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

    let st = Rc::clone(state);
    loom.set(
        "register_tool_group",
        lua.create_function(move |_, arg: Value| {
            st.borrow()
                .begin_registration("loom.register_tool_group", TOOL_REGISTER)?;
            let value =
                lua_to_json(arg).map_err(|e| reg_err(format!("loom.register_tool_group: {e}")))?;
            let group: ToolGroupContribution = serde_json::from_value(value)
                .map_err(|e| reg_err(format!("loom.register_tool_group: {e}")))?;
            if group.name.trim().is_empty() {
                return Err(reg_err(
                    "loom.register_tool_group: `name` must not be empty",
                ));
            }
            st.borrow_mut()
                .registrations
                .push(IsolatedRegistration::ToolGroup(group));
            Ok(())
        })?,
    )?;

    let st = Rc::clone(state);
    loom.set(
        "register_prompt_section",
        lua.create_function(move |_, arg: Value| {
            st.borrow()
                .begin_registration("loom.register_prompt_section", PROMPT_MODIFY)?;
            let value = lua_to_json(arg)
                .map_err(|e| reg_err(format!("loom.register_prompt_section: {e}")))?;
            let section: PromptSectionContribution = serde_json::from_value(value)
                .map_err(|e| reg_err(format!("loom.register_prompt_section: {e}")))?;
            if section.id.trim().is_empty() {
                return Err(reg_err(
                    "loom.register_prompt_section: `id` must not be empty",
                ));
            }
            st.borrow_mut()
                .registrations
                .push(IsolatedRegistration::PromptSection(section));
            Ok(())
        })?,
    )?;

    let st = Rc::clone(state);
    loom.set(
        "register_mcp_server",
        lua.create_function(move |_, (name, config): (Value, Value)| {
            st.borrow()
                .begin_registration("loom.register_mcp_server", MCP_REGISTER)?;
            let name = match name {
                Value::String(s) => s.to_string_lossy(),
                other => {
                    return Err(reg_err(format!(
                        "loom.register_mcp_server: `name` must be a string, got {}",
                        other.type_name()
                    )));
                }
            };
            if name.trim().is_empty() {
                return Err(reg_err(
                    "loom.register_mcp_server: `name` must not be empty",
                ));
            }
            let config = match config {
                value @ Value::Table(_) => lua_to_json(value)
                    .map_err(|e| reg_err(format!("loom.register_mcp_server `{name}`: {e}")))?,
                other => {
                    return Err(reg_err(format!(
                        "loom.register_mcp_server `{name}`: `config` must be a table, got {}",
                        other.type_name()
                    )));
                }
            };
            let entry = McpServerContribution::new(name, config);
            entry
                .validate()
                .map_err(|e| reg_err(format!("loom.register_mcp_server: {}", e.message)))?;
            st.borrow_mut()
                .registrations
                .push(IsolatedRegistration::McpServer(entry));
            Ok(())
        })?,
    )?;
    install_rpc_method_registration(lua, loom, state)?;
    Ok(())
}

/// Parses optional `keybinding_hint` (`string` or `{ chord, description? }`)
/// for `loom.register_command`.
pub(crate) fn parse_keybinding_hint(
    table: &Table,
    context: &str,
) -> LuaResult<Option<loom_ext::KeybindingHint>> {
    match field(table, "keybinding_hint") {
        Value::Nil => Ok(None),
        Value::String(s) => {
            let chord = s.to_string_lossy();
            let trimmed = chord.trim();
            if trimmed.is_empty() {
                return Err(reg_err(format!(
                    "{context}: `keybinding_hint` must not be empty"
                )));
            }
            Ok(Some(loom_ext::KeybindingHint {
                chord: trimmed.to_string(),
                description: None,
            }))
        }
        Value::Table(hint) => {
            let chord = required_string(&hint, "chord", &format!("{context}.keybinding_hint"))?;
            let trimmed = chord.trim();
            if trimmed.is_empty() {
                return Err(reg_err(format!(
                    "{context}: `keybinding_hint.chord` must not be empty"
                )));
            }
            let description =
                optional_string(&hint, "description", &format!("{context}.keybinding_hint"))?
                    .map(|d| d.trim().to_string())
                    .filter(|d| !d.is_empty());
            Ok(Some(loom_ext::KeybindingHint {
                chord: trimmed.to_string(),
                description,
            }))
        }
        other => Err(reg_err(format!(
            "{context}: `keybinding_hint` must be a string or table, got {}",
            other.type_name()
        ))),
    }
}

/// Parses optional 3rd argument `opts` table for `loom.on(event, fn, opts)`.
pub(crate) fn parse_hook_options(
    event_name: &str,
    default_name: String,
    opts: Option<Value>,
) -> LuaResult<HookRegistration> {
    let mut registration = HookRegistration::new(default_name);
    let Some(opts) = opts else {
        return Ok(registration);
    };
    let table = match opts {
        Value::Nil => return Ok(registration),
        Value::Table(t) => t,
        other => {
            return Err(reg_err(format!(
                "loom.on `{event_name}`: options must be a table, got {}",
                other.type_name()
            )));
        }
    };
    let context = format!("loom.on `{event_name}` options");
    if let Some(name) = optional_string(&table, "name", &context)? {
        if name.trim().is_empty() {
            return Err(reg_err(format!("{context}: `name` must not be empty")));
        }
        registration.name = name;
    }
    match field(&table, "stage") {
        Value::Nil => {}
        Value::Integer(stage) => {
            registration.stage = i32::try_from(stage)
                .map_err(|_| reg_err(format!("{context}: `stage` out of i32 range")))?;
        }
        Value::Number(stage) if stage.fract() == 0.0 && stage.is_finite() => {
            registration.stage = i32::try_from(stage as i64)
                .map_err(|_| reg_err(format!("{context}: `stage` out of i32 range")))?;
        }
        other => {
            return Err(reg_err(format!(
                "{context}: `stage` must be an integer, got {}",
                other.type_name()
            )));
        }
    }
    match field(&table, "once") {
        Value::Nil => {}
        Value::Boolean(once) => registration.once = once,
        other => {
            return Err(reg_err(format!(
                "{context}: `once` must be a boolean, got {}",
                other.type_name()
            )));
        }
    }
    match field(&table, "timeout_ms") {
        Value::Nil => {}
        Value::Integer(ms) if ms > 0 => {
            registration.timeout = Some(Duration::from_millis(ms as u64));
        }
        Value::Number(ms) if ms > 0.0 && ms.fract() == 0.0 && ms.is_finite() => {
            registration.timeout = Some(Duration::from_millis(ms as u64));
        }
        Value::Integer(_) | Value::Number(_) => {
            return Err(reg_err(format!(
                "{context}: `timeout_ms` must be a positive integer"
            )));
        }
        other => {
            return Err(reg_err(format!(
                "{context}: `timeout_ms` must be a positive integer, got {}",
                other.type_name()
            )));
        }
    }
    if let Some(matcher) = parse_hook_matcher(&table, &context)? {
        registration = registration.with_matcher(matcher);
    }
    Ok(registration)
}

fn parse_hook_matcher(table: &Table, context: &str) -> LuaResult<Option<loom_core::HookMatcher>> {
    let raw = field(table, "matcher");
    let matcher_table = match raw {
        Value::Nil => return Ok(None),
        Value::Table(t) => t,
        other => {
            return Err(reg_err(format!(
                "{context}: `matcher` must be a table, got {}",
                other.type_name()
            )));
        }
    };
    let matcher_ctx = format!("{context}.matcher");
    for pair in matcher_table.clone().pairs::<Value, Value>() {
        let (k, _) = pair?;
        let key = match k {
            Value::String(s) => s.to_string_lossy(),
            other => {
                return Err(reg_err(format!(
                    "{matcher_ctx}: keys must be strings, got {}",
                    other.type_name()
                )));
            }
        };
        if !matches!(
            key.as_str(),
            "tool_name" | "namespace" | "read_only" | "destructive"
        ) {
            return Err(reg_err(format!(
                "{matcher_ctx}: unknown matcher key `{key}` (expected tool_name, namespace, read_only, or destructive)"
            )));
        }
    }
    let mut matcher = loom_core::HookMatcher::new();
    if let Some(tool_name) = optional_string(&matcher_table, "tool_name", &matcher_ctx)? {
        matcher = matcher.with_tool_name(tool_name);
    }
    if let Some(namespace) = optional_string(&matcher_table, "namespace", &matcher_ctx)? {
        matcher = matcher.with_namespace(namespace);
    }
    for (key, is_read_only) in [("read_only", true), ("destructive", false)] {
        match field(&matcher_table, key) {
            Value::Nil => {}
            Value::Boolean(b) => {
                matcher = if is_read_only {
                    matcher.with_read_only(b)
                } else {
                    matcher.with_destructive(b)
                };
            }
            other => {
                return Err(reg_err(format!(
                    "{matcher_ctx}: `{key}` must be a boolean, got {}",
                    other.type_name()
                )));
            }
        }
    }
    Ok((!matcher.is_empty()).then_some(matcher))
}

fn install_rpc_method_registration(
    lua: &Lua,
    loom: &Table,
    state: &Rc<RefCell<IsolatedSetupState>>,
) -> LuaResult<()> {
    let st = Rc::clone(state);
    loom.set(
        "register_rpc_method",
        lua.create_function(
            move |lua, (first, second, third): (Value, Option<Value>, Option<Value>)| {
                st.borrow().ensure_accepting("loom.register_rpc_method")?;
                let (method, required_capability, handler) = match first {
                    Value::Table(spec) => {
                        let method = match field(&spec, "name") {
                            Value::Nil => {
                                required_string(&spec, "method", "loom.register_rpc_method")?
                            }
                            Value::String(s) => s.to_string_lossy(),
                            other => {
                                return Err(reg_err(format!(
                                    "loom.register_rpc_method: `name` must be a string, got {}",
                                    other.type_name()
                                )));
                            }
                        };
                        let required_capability = optional_string(
                            &spec,
                            "required_capability",
                            "loom.register_rpc_method",
                        )?;
                        let handler = match (field(&spec, "handler"), field(&spec, "execute")) {
                            (Value::Function(f), _) => f,
                            (_, Value::Function(f)) => f,
                            (Value::Nil, Value::Nil) => match second {
                                Some(Value::Function(f)) => f,
                                _ => {
                                    return Err(reg_err(
                                        "loom.register_rpc_method: `handler` function is required",
                                    ));
                                }
                            },
                            (other, _) => {
                                return Err(reg_err(format!(
                                    "loom.register_rpc_method: `handler` must be a function, got {}",
                                    other.type_name()
                                )));
                            }
                        };
                        (method, required_capability, handler)
                    }
                    Value::String(name) => {
                        let method = name.to_string_lossy();
                        let handler = match second {
                            Some(Value::Function(f)) => f,
                            Some(other) => {
                                return Err(reg_err(format!(
                                    "loom.register_rpc_method `{method}`: handler must be a function, got {}",
                                    other.type_name()
                                )));
                            }
                            None => {
                                return Err(reg_err(format!(
                                    "loom.register_rpc_method `{method}`: handler function is required"
                                )));
                            }
                        };
                        let required_capability = match third {
                            None | Some(Value::Nil) => None,
                            Some(Value::Table(opts)) => optional_string(
                                &opts,
                                "required_capability",
                                "loom.register_rpc_method",
                            )?,
                            Some(other) => {
                                return Err(reg_err(format!(
                                    "loom.register_rpc_method `{method}`: options must be a table, got {}",
                                    other.type_name()
                                )));
                            }
                        };
                        (method, required_capability, handler)
                    }
                    other => {
                        return Err(reg_err(format!(
                            "loom.register_rpc_method: expected method name string or spec table, got {}",
                            other.type_name()
                        )));
                    }
                };
                if method.trim().is_empty() || method.contains('/') {
                    return Err(reg_err(format!(
                        "loom.register_rpc_method: invalid method name `{method}`"
                    )));
                }
                let callback_key = st.borrow_mut().next_key("rpc", &method);
                store_callback(lua, &callback_key, handler)?;
                st.borrow_mut()
                    .registrations
                    .push(IsolatedRegistration::RpcMethod {
                        method,
                        required_capability,
                        callback_key,
                    });
                Ok(())
            },
        )?,
    )?;
    Ok(())
}
