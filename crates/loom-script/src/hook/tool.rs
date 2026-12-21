//! Tool call hooks with typed metadata and result rewrite/block semantics.

use loom_core::{
    ContentBlock, ErrorKind, HookDecision, LoomError, ToolAnnotations, ToolCallContext,
    ToolCallPayload, ToolExposure, ToolResult, ToolResultAction, ToolSpec,
};
use serde_json::{Map, Value as JsonValue, json};

use crate::convert::{LuaReply, json_type_name};
use crate::decision::{Decision, has_key, parse_decision, unsupported_decision};
use crate::registrations::HookEvent;

use super::{HookRegistration, LuaHook};

pub(super) fn exposure_str(exposure: ToolExposure) -> &'static str {
    match exposure {
        ToolExposure::Direct => "direct",
        ToolExposure::Deferred => "deferred",
        ToolExposure::Hidden => "hidden",
        ToolExposure::ModelOnly => "model_only",
    }
}

pub(super) fn annotations_json(annotations: &ToolAnnotations) -> JsonValue {
    json!({
        "read_only_hint": annotations.read_only_hint,
        "destructive_hint": annotations.destructive_hint,
        "idempotent_hint": annotations.idempotent_hint,
        "open_world_hint": annotations.open_world_hint,
        "file_edit_hint": annotations.file_edit_hint,
        "shell_command_arg": annotations.shell_command_arg,
        "path_arg": annotations.path_arg,
    })
}

fn execution_mode_str(mode: loom_core::ExecutionMode) -> &'static str {
    match mode {
        loom_core::ExecutionMode::Sequential => "sequential",
        loom_core::ExecutionMode::Parallel => "parallel",
    }
}

fn spec_json(spec: &ToolSpec) -> JsonValue {
    let mut map = Map::new();
    map.insert("name".to_string(), json!(spec.name));
    map.insert("description".to_string(), json!(spec.description));
    map.insert("parameters".to_string(), spec.parameters.clone());
    map.insert(
        "execution_mode".to_string(),
        json!(execution_mode_str(spec.execution_mode)),
    );
    map.insert("exposure".to_string(), json!(exposure_str(spec.exposure)));
    if let Some(namespace) = &spec.namespace {
        map.insert("namespace".to_string(), json!(namespace));
    }
    map.insert("default_active".to_string(), json!(spec.default_active));
    map.insert(
        "annotations".to_string(),
        annotations_json(&spec.annotations),
    );
    if let Some(timeout) = spec.timeout {
        map.insert("timeout_ms".to_string(), json!(timeout.as_millis() as u64));
    }
    JsonValue::Object(map)
}

fn typed_event(
    reg: &HookRegistration,
    call: &ToolCallPayload,
    include_result: Option<JsonValue>,
) -> JsonValue {
    let mut map = Map::new();
    map.insert("type".to_string(), json!(reg.event_name.as_str()));
    map.insert("call_id".to_string(), json!(call.call_id));
    map.insert("tool_call_id".to_string(), json!(call.call_id));
    map.insert("tool_name".to_string(), json!(call.tool_name));
    map.insert("arguments".to_string(), call.arguments.clone());
    if let Some(origin) = &call.origin {
        map.insert("origin".to_string(), json!(origin.to_string()));
    }
    if let Some(namespace) = &call.namespace {
        map.insert("namespace".to_string(), json!(namespace));
    }
    map.insert("exposure".to_string(), json!(exposure_str(call.exposure)));
    map.insert(
        "annotations".to_string(),
        annotations_json(&call.annotations),
    );
    map.insert("spec".to_string(), spec_json(&call.spec));
    if let Some(result) = include_result {
        map.insert("result".to_string(), result);
    }
    JsonValue::Object(map)
}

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
        let mut tool_name = call.tool_name.clone();
        let mut arguments = call.arguments.clone();
        if let Some(decision) =
            apply_before_reply(hook, reg, reply, &mut tool_name, &mut arguments)?
        {
            return Ok(decision);
        }
        call.tool_name = tool_name;
        call.arguments = arguments;
    }
    Ok(HookDecision::Continue)
}

pub(super) async fn before_tool_call_typed(
    hook: &LuaHook,
    call: &mut ToolCallPayload,
) -> Result<HookDecision, LoomError> {
    let event = HookEvent::BeforeToolCall;
    for reg in hook.hooks_for(event) {
        let event_json = typed_event(reg, call, None);
        let reply = hook.call(reg, event_json).await?;
        let mut tool_name = call.tool_name.clone();
        let mut arguments = call.arguments.clone();
        if let Some(decision) =
            apply_before_reply(hook, reg, reply, &mut tool_name, &mut arguments)?
        {
            return Ok(decision);
        }
        call.tool_name = tool_name;
        call.arguments = arguments;
    }
    Ok(HookDecision::Continue)
}

fn apply_before_reply(
    hook: &LuaHook,
    reg: &HookRegistration,
    reply: LuaReply,
    tool_name: &mut String,
    arguments: &mut JsonValue,
) -> Result<Option<HookDecision>, LoomError> {
    if reply.is_pass() {
        return Ok(None);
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

    if let Some(decision) = parse_decision(map, &reg.event_name).map_err(|e| hook.fail(reg, e))? {
        match decision {
            Decision::Continue => return Ok(None),
            Decision::Deny(reason) => return Ok(Some(HookDecision::Deny(reason))),
            Decision::Ask(reason) => return Ok(Some(HookDecision::Ask(reason))),
            Decision::Modify => {
                if let Some(value) = map.get("arguments") {
                    *arguments = value.clone();
                }
                if let Some(value) = map.get("tool_name") {
                    match value {
                        JsonValue::String(name) => *tool_name = name.clone(),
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
                return Ok(None);
            }
        }
    }

    let has_deny = has_key(map, "deny");
    if let Some(value) = map.get("deny") {
        match value {
            JsonValue::Null | JsonValue::Bool(false) => {}
            JsonValue::Bool(true) => {
                return Ok(Some(HookDecision::Deny("denied by extension".to_string())));
            }
            JsonValue::String(reason) => {
                return Ok(Some(HookDecision::Deny(reason.clone())));
            }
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
        if let Some(value) = map.get("arguments") {
            *arguments = value.clone();
        }
        if let Some(value) = map.get("tool_name") {
            match value {
                JsonValue::String(name) => *tool_name = name.clone(),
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
    } else if !has_deny {
        // No recognized keys: the table itself is the replacement arguments
        // object.
        *arguments = json;
    }
    Ok(None)
}

enum AfterOutcome {
    Continue,
    Replace(ToolResult),
    Block(String),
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
        match parse_after_reply(hook, reg, result, reply)? {
            AfterOutcome::Continue => {}
            AfterOutcome::Replace(replacement) => *result = replacement,
            AfterOutcome::Block(reason) => {
                *result = ToolResult::error_kind(
                    ErrorKind::Permission,
                    format!("tool result blocked: {reason}"),
                );
                return Ok(());
            }
        }
    }
    Ok(())
}

pub(super) async fn after_tool_call_action(
    hook: &LuaHook,
    call: &ToolCallPayload,
    result: &mut ToolResult,
) -> Result<ToolResultAction, LoomError> {
    let event = HookEvent::AfterToolCall;
    for reg in hook.hooks_for(event) {
        let result_json = hook.serialize(reg, "result", &*result)?;
        let event_json = typed_event(reg, call, Some(result_json));
        let reply = hook.call(reg, event_json).await?;
        match parse_after_reply(hook, reg, result, reply)? {
            AfterOutcome::Continue => {}
            AfterOutcome::Replace(replacement) => *result = replacement,
            AfterOutcome::Block(reason) => return Ok(ToolResultAction::Block(reason)),
        }
    }
    Ok(ToolResultAction::Continue)
}

fn parse_after_reply(
    hook: &LuaHook,
    reg: &HookRegistration,
    current: &ToolResult,
    reply: LuaReply,
) -> Result<AfterOutcome, LoomError> {
    if reply.is_pass() {
        return Ok(AfterOutcome::Continue);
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
    if let Some(decision) = parse_decision(map, &reg.event_name).map_err(|e| hook.fail(reg, e))? {
        match decision {
            Decision::Continue => return Ok(AfterOutcome::Continue),
            Decision::Modify => {
                if has_key(map, "result") {
                    let value = map.get("result").cloned().unwrap_or(JsonValue::Null);
                    let parsed = parse_tool_result_json(value)
                        .map_err(|e| hook.fail(reg, format!("invalid `result` value: {e}")))?;
                    return Ok(AfterOutcome::Replace(parsed));
                }
                return Ok(AfterOutcome::Continue);
            }
            Decision::Deny(_) | Decision::Ask(_) => {
                unsupported_decision(&reg.event_name, decision).map_err(|e| hook.fail(reg, e))?;
                return Ok(AfterOutcome::Continue);
            }
        }
    }
    if let Some(value) = map.get("block") {
        return match value {
            JsonValue::String(reason) => Ok(AfterOutcome::Block(reason.clone())),
            other => Err(hook.fail(
                reg,
                format!(
                    "invalid `block` value: expected string, got {}",
                    json_type_name(other)
                ),
            )),
        };
    }
    if let Some(value) = map.get("replace") {
        return match value {
            JsonValue::Object(replace) => apply_result_patch(current, replace, true)
                .map(AfterOutcome::Replace)
                .map_err(|message| hook.fail(reg, message)),
            other => Err(hook.fail(
                reg,
                format!(
                    "invalid `replace` value: expected table, got {}",
                    json_type_name(other)
                ),
            )),
        };
    }
    apply_result_patch(current, map, false)
        .map(AfterOutcome::Replace)
        .map_err(|message| hook.fail(reg, message))
}

fn parse_is_error(map: &Map<String, JsonValue>) -> Result<bool, String> {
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

fn parse_content_blocks(json: JsonValue) -> Result<Vec<ContentBlock>, String> {
    match json {
        JsonValue::Object(map) if map.is_empty() => Ok(Vec::new()),
        value @ (JsonValue::Array(_) | JsonValue::Object(_)) => {
            serde_json::from_value(value).map_err(|error| error.to_string())
        }
        other => Err(format!(
            "content must be an array of content blocks, got {}",
            json_type_name(&other)
        )),
    }
}

fn blocks_summary(blocks: &[ContentBlock]) -> String {
    let text: String = blocks
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    if text.is_empty() {
        "tool returned an error".to_string()
    } else {
        text
    }
}

fn apply_result_patch(
    current: &ToolResult,
    map: &Map<String, JsonValue>,
    strict_keys: bool,
) -> Result<ToolResult, String> {
    if strict_keys {
        for key in map.keys() {
            if !matches!(
                key.as_str(),
                "content" | "error" | "structured_output" | "is_error"
            ) {
                return Err(format!("invalid `replace` field `{key}`"));
            }
        }
    }
    let structured = if map.contains_key("structured_output") {
        match map.get("structured_output") {
            Some(JsonValue::Null) | None => None,
            Some(value) => Some(value.clone()),
        }
    } else {
        current.structured_output.clone()
    };
    if let Some(value) = map.get("error") {
        match value {
            JsonValue::Null => {}
            JsonValue::String(message) => {
                let mut result = ToolResult::error(message.clone());
                result.structured_output = structured;
                return Ok(result);
            }
            other => {
                return Err(format!(
                    "invalid `error` replacement: expected string, got {}",
                    json_type_name(other)
                ));
            }
        }
    }
    let has_content = map.get("content").is_some_and(|value| !value.is_null());
    let has_structured = map.contains_key("structured_output");
    let has_is_error = map.contains_key("is_error");
    if !has_content && !has_structured && !has_is_error {
        return Err(
            "invalid after_tool_call return: table must contain `error` or `content`".to_string(),
        );
    }
    let mut result = current.clone();
    if let Some(content) = map.get("content") {
        match content {
            JsonValue::Null => {
                return Err(
                    "invalid after_tool_call return: table must contain `error` or `content`"
                        .to_string(),
                );
            }
            JsonValue::String(text) => {
                result.content = vec![ContentBlock::text(text.clone())];
            }
            JsonValue::Object(object) if object.is_empty() => {
                result.content = Vec::new();
            }
            JsonValue::Object(_) | JsonValue::Array(_) => {
                let blocks = parse_content_blocks(content.clone())
                    .map_err(|error| format!("invalid ToolResult returned: {error}"))?;
                result.content = blocks;
            }
            other => {
                return Err(format!(
                    "invalid `content` replacement: expected string or content block array, got {}",
                    json_type_name(other)
                ));
            }
        }
    }
    if map.contains_key("is_error") {
        result.is_error = parse_is_error(map)?;
    }
    if result.is_error {
        if result.error.is_none() {
            result.error = Some(LoomError::tool(blocks_summary(&result.content)));
        }
    } else if has_content || has_is_error {
        result.error = None;
    }
    result.structured_output = structured;
    Ok(result)
}
