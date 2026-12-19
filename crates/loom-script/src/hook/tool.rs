//! Tool call hooks.

use loom_core::{HookDecision, LoomError, ToolCallContext, ToolResult};
use serde_json::{Value as JsonValue, json};

use crate::convert::{LuaReply, json_type_name};
use crate::decision::{Decision, has_key, parse_decision, unsupported_decision};
use crate::registrations::HookEvent;

use super::{HookRegistration, LuaHook};

pub(super) async fn before_tool_call(
    hook: &LuaHook,
    call: &mut ToolCallContext,
) -> Result<HookDecision, LoomError> {
    let event = HookEvent::BeforeToolCall;
    for reg in hook.hooks_for(event) {
        let event_json = json!({
            "type": reg.event_name.as_str(),
            "tool_call_id": call.call_id,
            "tool_name": call.tool_name,
            "arguments": call.arguments,
        });
        let reply = hook.call(reg, event_json).await?;
        if reply.is_pass() {
            continue;
        }
        let json = match reply {
            LuaReply::Table(json) => json,
            other => {
                return Err(hook.invalid_return(reg, "table, nil, or false", &other));
            }
        };
        let JsonValue::Object(map) = &json else {
            return Err(hook.invalid_return(reg, "table, nil, or false", &LuaReply::Table(json)));
        };

        if let Some(decision) =
            parse_decision(map, &reg.event_name).map_err(|e| hook.fail(reg, e))?
        {
            match decision {
                Decision::Continue => continue,
                Decision::Deny(reason) => return Ok(HookDecision::Deny(reason)),
                Decision::Ask(reason) => return Ok(HookDecision::Ask(reason)),
                Decision::Modify => {
                    let mut arguments = call.arguments.clone();
                    let mut tool_name = call.tool_name.clone();
                    if let Some(value) = map.get("arguments") {
                        arguments = value.clone();
                    }
                    if let Some(value) = map.get("tool_name") {
                        match value {
                            JsonValue::String(name) => tool_name = name.clone(),
                            other => {
                                return Err(hook.fail(
                                    reg,
                                    format!(
                                        "invalid `tool_name` value: expected string, got {}",
                                        json_type_name(other)
                                    ),
                                ));
                            }
                        }
                    }
                    call.arguments = arguments;
                    call.tool_name = tool_name;
                    continue;
                }
            }
        }

        let has_deny = has_key(map, "deny");
        if let Some(value) = map.get("deny") {
            match value {
                JsonValue::Null | JsonValue::Bool(false) => {}
                JsonValue::Bool(true) => {
                    return Ok(HookDecision::Deny("denied by extension".to_string()));
                }
                JsonValue::String(reason) => return Ok(HookDecision::Deny(reason.clone())),
                other => {
                    return Err(hook.fail(
                        reg,
                        format!(
                            "invalid `deny` value: expected string or boolean, got {}",
                            json_type_name(other)
                        ),
                    ));
                }
            }
        }

        let has_arguments = has_key(map, "arguments");
        let has_tool_name = has_key(map, "tool_name");
        if has_arguments || has_tool_name {
            let mut arguments = call.arguments.clone();
            let mut tool_name = call.tool_name.clone();
            if let Some(value) = map.get("arguments") {
                arguments = value.clone();
            }
            if let Some(value) = map.get("tool_name") {
                match value {
                    JsonValue::String(name) => tool_name = name.clone(),
                    other => {
                        return Err(hook.fail(
                            reg,
                            format!(
                                "invalid `tool_name` value: expected string, got {}",
                                json_type_name(other)
                            ),
                        ));
                    }
                }
            }
            call.arguments = arguments;
            call.tool_name = tool_name;
        } else if !has_deny {
            // No recognized keys: the table itself is the replacement arguments
            // object.
            call.arguments = json;
        }
    }
    Ok(HookDecision::Continue)
}

fn parse_is_error(map: &serde_json::Map<String, JsonValue>) -> Result<bool, String> {
    match map.get("is_error") {
        None | Some(JsonValue::Null) => Ok(false),
        Some(JsonValue::Bool(value)) => Ok(*value),
        Some(other) => Err(format!(
            "invalid `is_error` value: expected boolean, got {}",
            json_type_name(other)
        )),
    }
}

fn parse_tool_result_json(json: JsonValue) -> Result<ToolResult, String> {
    match json {
        JsonValue::Object(map) if map.is_empty() => Ok(ToolResult::text("")),
        value @ (JsonValue::Object(_) | JsonValue::Array(_)) => {
            serde_json::from_value(value).map_err(|error| error.to_string())
        }
        other => Err(format!("expected table, got {}", json_type_name(&other))),
    }
}

fn apply_legacy_result_checked(
    hook: &LuaHook,
    reg: &HookRegistration,
    map: &serde_json::Map<String, JsonValue>,
    raw: JsonValue,
) -> Result<ToolResult, LoomError> {
    fn inner(
        map: &serde_json::Map<String, JsonValue>,
        raw: JsonValue,
    ) -> Result<ToolResult, String> {
        if let Some(value) = map.get("error") {
            match value {
                JsonValue::Null => {}
                JsonValue::String(message) => return Ok(ToolResult::error(message.clone())),
                other => {
                    return Err(format!(
                        "invalid `error` replacement: expected string, got {}",
                        json_type_name(other)
                    ));
                }
            }
        }
        let Some(content) = map.get("content") else {
            return Err(
                "invalid after_tool_call return: table must contain `error` or `content`"
                    .to_string(),
            );
        };
        match content {
            JsonValue::Null => Err(
                "invalid after_tool_call return: table must contain `error` or `content`"
                    .to_string(),
            ),
            JsonValue::String(text) => {
                let is_error = parse_is_error(map)?;
                Ok(if is_error {
                    ToolResult::error(text.clone())
                } else {
                    ToolResult::text(text.clone())
                })
            }
            JsonValue::Object(content_map) if content_map.is_empty() => {
                let is_error = parse_is_error(map)?;
                Ok(ToolResult {
                    content: Vec::new(),
                    is_error,
                    error: is_error.then(|| LoomError::tool("tool returned an error")),
                    structured_output: None,
                })
            }
            JsonValue::Object(_) | JsonValue::Array(_) => {
                parse_tool_result_json(raw).map_err(|e| format!("invalid ToolResult returned: {e}"))
            }
            other => Err(format!(
                "invalid `content` replacement: expected string or content block array, got {}",
                json_type_name(other)
            )),
        }
    }
    inner(map, raw).map_err(|message| hook.fail(reg, message))
}

pub(super) async fn after_tool_call(
    hook: &LuaHook,
    call: &ToolCallContext,
    result: &mut ToolResult,
) -> Result<(), LoomError> {
    let event = HookEvent::AfterToolCall;
    for reg in hook.hooks_for(event) {
        let result_json = hook.serialize(reg, "result", &*result)?;
        let event_json = json!({
            "type": reg.event_name.as_str(),
            "tool_call_id": call.call_id,
            "tool_name": call.tool_name,
            "arguments": call.arguments,
            "result": result_json,
        });
        let reply = hook.call(reg, event_json).await?;
        if reply.is_pass() {
            continue;
        }
        let json = match reply {
            LuaReply::Table(json) => json,
            other => {
                return Err(hook.invalid_return(reg, "table, nil, or false", &other));
            }
        };
        let JsonValue::Object(map) = &json else {
            return Err(hook.invalid_return(reg, "table, nil, or false", &LuaReply::Table(json)));
        };
        if let Some(decision) =
            parse_decision(map, &reg.event_name).map_err(|e| hook.fail(reg, e))?
        {
            match decision {
                Decision::Continue => continue,
                Decision::Modify => {
                    if has_key(map, "result") {
                        let value = map.get("result").cloned().unwrap_or(JsonValue::Null);
                        let parsed = parse_tool_result_json(value)
                            .map_err(|e| hook.fail(reg, format!("invalid `result` value: {e}")))?;
                        *result = parsed;
                    }
                    continue;
                }
                Decision::Deny(_) | Decision::Ask(_) => {
                    unsupported_decision(&reg.event_name, decision)
                        .map_err(|e| hook.fail(reg, e))?;
                    continue;
                }
            }
        }
        *result = apply_legacy_result_checked(hook, reg, map, json.clone())?;
    }
    Ok(())
}
