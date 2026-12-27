//! Parsing and payload-formatting helpers for [`super::hooks::IsolatedHook`].

use loom_core::{
    AgentInput, ContentBlock, ContextItem, ContextTrust, LoomError, Message, MessageProvenance,
    ModelParams, ModelSelectionAction, ModelSelectionContext, ThinkingConfig, ToolAnnotations,
    ToolCallPayload, ToolExposure, ToolGate, ToolLoadout, ToolResult, ToolResultAction, ToolSpec,
};
use serde_json::{Map, Value as JsonValue, json};

use crate::convert::{LuaReply, json_type_name};
use crate::decision::{
    Decision, has_key, parse_decision, parse_messages_json, unsupported_decision,
};
use crate::isolated::hooks::{IsolatedHook, IsolatedHookEntry};
use crate::isolated::hooks_extra::{hook_invalid_request, parse_wire_model_selection_action};

pub(crate) fn parse_content_blocks_json(json: JsonValue) -> Result<Vec<ContentBlock>, String> {
    match json {
        JsonValue::Object(map) if map.is_empty() => Ok(Vec::new()),
        JsonValue::Array(_) => serde_json::from_value(json).map_err(|e| e.to_string()),
        JsonValue::Object(_) => match serde_json::from_value::<Vec<ContentBlock>>(json.clone()) {
            Ok(blocks) => Ok(blocks),
            Err(_) => serde_json::from_value::<ContentBlock>(json)
                .map(|b| vec![b])
                .map_err(|e| e.to_string()),
        },
        other => Err(format!("expected table, got {}", json_type_name(&other))),
    }
}

pub(crate) fn parse_message_json(json: JsonValue) -> Result<Message, String> {
    if !matches!(json, JsonValue::Object(_) | JsonValue::Array(_)) {
        return Err(format!("expected table, got {}", json_type_name(&json)));
    }
    serde_json::from_value(json).map_err(|e| e.to_string())
}

pub(crate) fn apply_transform_input(
    hook: &IsolatedHook,
    entry: &IsolatedHookEntry,
    reply: LuaReply,
    is_text: bool,
    input: &mut AgentInput,
) -> Result<(), LoomError> {
    match reply {
        LuaReply::String(text) => {
            *input = AgentInput::text(text);
            Ok(())
        }
        LuaReply::Table(json) => {
            if let JsonValue::Object(map) = &json {
                if let Some(decision) =
                    parse_decision(map, &entry.event_name).map_err(|e| hook.fail(entry, e))?
                {
                    match decision {
                        Decision::Continue => return Ok(()),
                        Decision::Modify => {
                            if is_text {
                                if let Some(JsonValue::String(text)) = map.get("input") {
                                    *input = AgentInput::text(text.clone());
                                }
                            } else if let Some(content) = map.get("content") {
                                let blocks = parse_content_blocks_json(content.clone())
                                    .map_err(|e| hook.fail(entry, e))?;
                                *input = AgentInput::new(blocks);
                            }
                            return Ok(());
                        }
                        Decision::Deny(_) | Decision::Ask(_) => {
                            unsupported_decision(&entry.event_name, decision)
                                .map_err(|e| hook.fail(entry, e))?;
                            return Ok(());
                        }
                    }
                }
                if let Some(value) = map.get("input") {
                    return match value {
                        JsonValue::String(text) => {
                            *input = AgentInput::text(text.clone());
                            Ok(())
                        }
                        v @ (JsonValue::Object(_) | JsonValue::Array(_)) => {
                            let blocks = parse_content_blocks_json(v.clone())
                                .map_err(|e| hook.fail(entry, e))?;
                            *input = AgentInput::new(blocks);
                            Ok(())
                        }
                        other => Err(hook.fail(
                            entry,
                            format!(
                                "invalid `input`: expected string or table, got {}",
                                json_type_name(other)
                            ),
                        )),
                    };
                }
            }
            let blocks = parse_content_blocks_json(json)
                .map_err(|e| hook.fail(entry, format!("invalid transform_input return: {e}")))?;
            *input = AgentInput::new(blocks);
            Ok(())
        }
        other => Err(hook.invalid_return(entry, "string, table, or nil", &other)),
    }
}

pub(crate) fn apply_messages_reply(
    hook: &IsolatedHook,
    entry: &IsolatedHookEntry,
    json: JsonValue,
) -> Result<Vec<Message>, LoomError> {
    if let JsonValue::Object(map) = &json
        && let Some(decision) =
            parse_decision(map, &entry.event_name).map_err(|e| hook.fail(entry, e))?
    {
        match decision {
            Decision::Continue | Decision::Modify => {
                let messages = map.get("messages").cloned().unwrap_or(json!([]));
                return parse_messages_json(messages).map_err(|e| hook.fail(entry, e));
            }
            Decision::Deny(_) | Decision::Ask(_) => {
                unsupported_decision(&entry.event_name, decision)
                    .map_err(|e| hook.fail(entry, e))?;
            }
        }
    }
    let value = match json {
        JsonValue::Object(mut map) if map.contains_key("messages") => {
            map.remove("messages").unwrap_or(JsonValue::Null)
        }
        other => other,
    };
    parse_messages_json(value).map_err(|e| hook.fail(entry, format!("invalid messages: {e}")))
}

pub(crate) fn apply_before_tool_reply(
    hook: &IsolatedHook,
    entry: &IsolatedHookEntry,
    reply: LuaReply,
    tool_name: &mut String,
    arguments: &mut JsonValue,
) -> Result<Option<ToolGate>, LoomError> {
    if reply.is_pass() {
        return Ok(None);
    }
    let LuaReply::Table(json) = reply else {
        return Err(hook.invalid_return(entry, "table, nil, or false", &reply));
    };
    let JsonValue::Object(map) = &json else {
        return Err(hook.fail(entry, "expected object table"));
    };
    if map.contains_key("action") {
        let gate: ToolGate = serde_json::from_value(json)
            .map_err(|e| hook_invalid_request(hook, entry, format!("invalid ToolGate: {e}")))?;
        return match gate {
            ToolGate::Allow => Ok(None),
            ToolGate::Rewrite { arguments: next } => {
                *arguments = next.clone();
                Ok(Some(ToolGate::Rewrite { arguments: next }))
            }
            other => Ok(Some(other)),
        };
    }
    if let Some(decision) =
        parse_decision(map, &entry.event_name).map_err(|e| hook.fail(entry, e))?
    {
        match decision {
            Decision::Continue => return Ok(None),
            Decision::Deny(reason) => return Ok(Some(ToolGate::DenyToModel { reason })),
            Decision::Ask(reason) => return Ok(Some(ToolGate::Ask { reason })),
            Decision::Modify => {
                apply_tool_rewrite(map, tool_name, arguments).map_err(|e| hook.fail(entry, e))?;
                return Ok(None);
            }
        }
    }
    if let Some(deny) = map.get("deny") {
        match deny {
            JsonValue::Null | JsonValue::Bool(false) => {}
            JsonValue::Bool(true) => {
                return Ok(Some(ToolGate::DenyToModel {
                    reason: "denied by extension".to_string(),
                }));
            }
            JsonValue::String(reason) => {
                return Ok(Some(ToolGate::DenyToModel {
                    reason: reason.clone(),
                }));
            }
            other => {
                return Err(hook.fail(
                    entry,
                    format!(
                        "invalid `deny` value: expected string or boolean, got {}",
                        json_type_name(other)
                    ),
                ));
            }
        }
    }
    if has_key(map, "arguments") || has_key(map, "tool_name") {
        apply_tool_rewrite(map, tool_name, arguments).map_err(|e| hook.fail(entry, e))?;
    } else if !has_key(map, "deny") {
        *arguments = json;
    }
    Ok(None)
}

pub(crate) fn apply_tool_rewrite(
    map: &Map<String, JsonValue>,
    tool_name: &mut String,
    arguments: &mut JsonValue,
) -> Result<(), String> {
    if let Some(value) = map.get("arguments") {
        *arguments = value.clone();
    }
    if let Some(value) = map.get("tool_name") {
        match value {
            JsonValue::String(name) => *tool_name = name.clone(),
            other => {
                return Err(format!(
                    "invalid `tool_name` value: expected string, got {}",
                    json_type_name(other)
                ));
            }
        }
    }
    Ok(())
}

pub(crate) enum AfterToolOutcome {
    Continue,
    Replace(Box<ToolResult>),
    Block(String),
}

pub(crate) fn parse_after_tool_reply(
    hook: &IsolatedHook,
    entry: &IsolatedHookEntry,
    current: &ToolResult,
    reply: LuaReply,
) -> Result<AfterToolOutcome, LoomError> {
    if reply.is_pass() {
        return Ok(AfterToolOutcome::Continue);
    }
    let LuaReply::Table(JsonValue::Object(map)) = reply else {
        return Err(hook.invalid_return(entry, "table, nil, or false", &reply));
    };
    if map.contains_key("action") {
        let action: ToolResultAction =
            serde_json::from_value(JsonValue::Object(map)).map_err(|e| {
                hook_invalid_request(hook, entry, format!("invalid ToolResultAction: {e}"))
            })?;
        return match action {
            ToolResultAction::Continue => Ok(AfterToolOutcome::Continue),
            ToolResultAction::Replace(replacement) => {
                Ok(AfterToolOutcome::Replace(Box::new(replacement)))
            }
            ToolResultAction::Block { reason } => Ok(AfterToolOutcome::Block(reason)),
        };
    }
    if let Some(decision) =
        parse_decision(&map, &entry.event_name).map_err(|e| hook.fail(entry, e))?
    {
        match decision {
            Decision::Continue => return Ok(AfterToolOutcome::Continue),
            Decision::Modify => {
                if let Some(value) = map.get("result") {
                    let parsed = serde_json::from_value(value.clone())
                        .map_err(|e| hook.fail(entry, format!("invalid `result`: {e}")))?;
                    return Ok(AfterToolOutcome::Replace(Box::new(parsed)));
                }
                return Ok(AfterToolOutcome::Continue);
            }
            Decision::Deny(_) | Decision::Ask(_) => {
                unsupported_decision(&entry.event_name, decision)
                    .map_err(|e| hook.fail(entry, e))?;
                return Ok(AfterToolOutcome::Continue);
            }
        }
    }
    if let Some(JsonValue::String(reason)) = map.get("block") {
        return Ok(AfterToolOutcome::Block(reason.clone()));
    }
    let target = match map.get("replace") {
        Some(JsonValue::Object(inner)) => inner,
        _ => &map,
    };
    if let Some(JsonValue::String(error)) = target.get("error") {
        let mut res = ToolResult::error(error.clone());
        if let Some(structured) = target.get("structured_output").filter(|v| !v.is_null()) {
            res.structured_output = Some(structured.clone());
        }
        return Ok(AfterToolOutcome::Replace(Box::new(res)));
    }
    let mut updated = current.clone();
    if let Some(content) = target.get("content") {
        match content {
            JsonValue::String(text) => updated.content = vec![ContentBlock::text(text.clone())],
            JsonValue::Array(_) | JsonValue::Object(_) => {
                updated.content = parse_content_blocks_json(content.clone())
                    .map_err(|e| hook.fail(entry, format!("invalid `content`: {e}")))?;
            }
            other => {
                return Err(hook.fail(
                    entry,
                    format!(
                        "invalid `content`: expected string or table, got {}",
                        json_type_name(other)
                    ),
                ));
            }
        }
    }
    if let Some(JsonValue::Bool(is_error)) = target.get("is_error") {
        updated.is_error = *is_error;
    }
    if target.contains_key("structured_output") {
        updated.structured_output = target
            .get("structured_output")
            .filter(|v| !v.is_null())
            .cloned();
    }
    Ok(AfterToolOutcome::Replace(Box::new(updated)))
}

pub(crate) fn parse_request_context_reply(
    reply: LuaReply,
    extension_id: &str,
) -> Result<Vec<ContextItem>, String> {
    let parse_item = |item: JsonValue| -> Result<ContextItem, String> {
        let JsonValue::Object(map) = item else {
            return Err(format!(
                "invalid request_context item: expected table, got {}",
                json_type_name(&item)
            ));
        };
        let kind = match map.get("kind") {
            None | Some(JsonValue::Null) => "extension_context".to_string(),
            Some(JsonValue::String(k)) => k.clone(),
            Some(other) => {
                return Err(format!(
                    "invalid request_context item `kind`: expected string, got {}",
                    json_type_name(other)
                ));
            }
        };
        let content = match map.get("content") {
            None | Some(JsonValue::Null) => {
                return Err("missing required field `content` in request_context item".to_string());
            }
            Some(JsonValue::String(text)) => vec![ContentBlock::text(text.clone())],
            Some(val @ (JsonValue::Array(_) | JsonValue::Object(_))) => {
                parse_content_blocks_json(val.clone())?
            }
            Some(other) => {
                return Err(format!(
                    "invalid request_context item `content`: expected string or content blocks, got {}",
                    json_type_name(other)
                ));
            }
        };
        let priority = match map.get("priority") {
            None | Some(JsonValue::Null) => None,
            Some(JsonValue::Number(num)) => {
                let raw = num.as_u64().ok_or_else(|| {
                    format!(
                        "invalid request_context item `priority`: expected integer in 0..=255, got {num}"
                    )
                })?;
                let priority = u8::try_from(raw).map_err(|_| {
                    format!(
                        "invalid request_context item `priority`: expected integer in 0..=255, got {raw}"
                    )
                })?;
                Some(priority)
            }
            Some(other) => {
                return Err(format!(
                    "invalid request_context item `priority`: expected integer in 0..=255, got {}",
                    json_type_name(other)
                ));
            }
        };
        let dedupe_key = match map.get("dedupe_key") {
            None | Some(JsonValue::Null) => None,
            Some(JsonValue::String(key)) => {
                if key.trim().is_empty() {
                    return Err(
                        "invalid request_context item `dedupe_key`: must not be empty".to_string(),
                    );
                }
                Some(key.clone())
            }
            Some(other) => {
                return Err(format!(
                    "invalid request_context item `dedupe_key`: expected non-empty string, got {}",
                    json_type_name(other)
                ));
            }
        };
        let estimated_tokens = match map.get("estimated_tokens") {
            None | Some(JsonValue::Null) => None,
            Some(JsonValue::Number(num)) => {
                let raw = num.as_u64().ok_or_else(|| {
                    format!(
                        "invalid request_context item `estimated_tokens`: expected non-negative integer, got {num}"
                    )
                })?;
                let tokens = usize::try_from(raw).map_err(|_| {
                    format!(
                        "invalid request_context item `estimated_tokens`: value {raw} exceeds usize::MAX"
                    )
                })?;
                Some(tokens)
            }
            Some(other) => {
                return Err(format!(
                    "invalid request_context item `estimated_tokens`: expected non-negative integer, got {}",
                    json_type_name(other)
                ));
            }
        };
        let mut context_item = ContextItem::new(
            content,
            MessageProvenance {
                source: format!("extension:{extension_id}"),
                trust: ContextTrust::Untrusted,
                kind,
            },
        );
        if let Some(priority) = priority {
            context_item = context_item.with_priority(priority);
        }
        if let Some(dedupe_key) = dedupe_key {
            context_item = context_item.with_dedupe_key(dedupe_key);
        }
        if let Some(estimated_tokens) = estimated_tokens {
            context_item = context_item.with_estimated_tokens(estimated_tokens);
        }
        Ok(context_item)
    };
    match reply {
        LuaReply::Nil | LuaReply::Bool(false) => Ok(Vec::new()),
        LuaReply::Table(JsonValue::Array(items)) => items.into_iter().map(parse_item).collect(),
        LuaReply::Table(JsonValue::Object(map)) => {
            if map.is_empty() {
                return Ok(Vec::new());
            }
            if let Some(items) = map.get("items") {
                return match items {
                    JsonValue::Array(arr) => arr.iter().cloned().map(parse_item).collect(),
                    JsonValue::Object(empty) if empty.is_empty() => Ok(Vec::new()),
                    other => Err(format!(
                        "invalid request_context `items`: expected table, got {}",
                        json_type_name(other)
                    )),
                };
            }
            if map.contains_key("content") {
                return parse_item(JsonValue::Object(map)).map(|item| vec![item]);
            }
            Err("invalid request_context return: expected a list of context items".to_string())
        }
        other => Err(format!(
            "invalid request_context return: expected table or nil, got {}",
            other.type_name()
        )),
    }
}

pub(crate) fn apply_model_selection_reply(
    hook: &IsolatedHook,
    entry: &IsolatedHookEntry,
    reply: LuaReply,
    selection: &mut ModelSelectionContext,
) -> Result<ModelSelectionAction, LoomError> {
    if reply.is_pass() {
        return Ok(ModelSelectionAction::Continue);
    }
    let json = match reply {
        LuaReply::Table(json) => json,
        LuaReply::String(text) if text.is_empty() || text == "continue" || text == "pass" => {
            return Ok(ModelSelectionAction::Continue);
        }
        other => {
            return Err(hook_invalid_request(
                hook,
                entry,
                format!(
                    "invalid model selection return: expected table or nil, got {}",
                    other.type_name()
                ),
            ));
        }
    };
    let Some(map) = json.as_object() else {
        return Err(hook_invalid_request(hook, entry, "expected object table"));
    };
    if map.contains_key("action") {
        let action = parse_wire_model_selection_action(hook, entry, json)?;
        if let ModelSelectionAction::Replace {
            ref provider,
            ref model,
            ref params,
        } = action
        {
            if let Some(p) = provider {
                if p.trim().is_empty() {
                    return Err(hook_invalid_request(
                        hook,
                        entry,
                        "invalid `provider`: must not be empty",
                    ));
                }
                selection.provider = p.trim().to_string();
            }
            if let Some(m) = model {
                if m.trim().is_empty() {
                    return Err(hook_invalid_request(
                        hook,
                        entry,
                        "invalid `model`: must not be empty",
                    ));
                }
                selection.model = m.trim().to_string();
            }
            if let Some(p) = params {
                selection.params = p.clone();
            }
        }
        return Ok(action);
    }
    if let Some(reject) = map.get("reject") {
        let reason = match reject {
            JsonValue::String(s) => s.as_str(),
            JsonValue::Bool(true) => map
                .get("reason")
                .and_then(JsonValue::as_str)
                .unwrap_or("rejected by extension"),
            other => {
                return Err(hook_invalid_request(
                    hook,
                    entry,
                    format!(
                        "invalid `reject` value: expected string or true, got {}",
                        json_type_name(other)
                    ),
                ));
            }
        };
        return Ok(ModelSelectionAction::Reject(reason.to_string()));
    }
    if let Some(JsonValue::String(provider)) = map.get("provider") {
        if provider.trim().is_empty() {
            return Err(hook_invalid_request(
                hook,
                entry,
                "invalid `provider`: must not be empty",
            ));
        }
        selection.provider = provider.trim().to_string();
    }
    if let Some(JsonValue::String(model)) = map.get("model") {
        if model.trim().is_empty() {
            return Err(hook_invalid_request(
                hook,
                entry,
                "invalid `model`: must not be empty",
            ));
        }
        selection.model = model.trim().to_string();
    }
    if let Some(params_val) = map.get("params").filter(|v| !v.is_null()) {
        selection.params = serde_json::from_value::<ModelParams>(params_val.clone())
            .map_err(|e| hook_invalid_request(hook, entry, format!("invalid `params`: {e}")))?;
    }
    if let Some(thinking_val) = map.get("thinking").filter(|v| !v.is_null()) {
        selection.params.thinking = Some(parse_thinking(hook, entry, thinking_val)?);
    }
    Ok(ModelSelectionAction::Continue)
}

fn parse_thinking(
    hook: &IsolatedHook,
    entry: &IsolatedHookEntry,
    value: &JsonValue,
) -> Result<ThinkingConfig, LoomError> {
    match value {
        JsonValue::String(level) => ThinkingConfig::from_level(level)
            .map_err(|e| hook.fail(entry, format!("invalid `thinking`: {}", e.message))),
        JsonValue::Bool(enabled) => Ok(ThinkingConfig {
            enabled: *enabled,
            budget_tokens: None,
        }),
        JsonValue::Object(_) => serde_json::from_value(value.clone())
            .map_err(|e| hook.fail(entry, format!("invalid `thinking`: {e}"))),
        other => Err(hook.fail(
            entry,
            format!(
                "invalid `thinking`: expected string, boolean, or table, got {}",
                json_type_name(other)
            ),
        )),
    }
}

pub(crate) fn parse_provider_headers(
    hook: &IsolatedHook,
    entry: &IsolatedHookEntry,
    reply: LuaReply,
    out: &mut Vec<(String, String)>,
) -> Result<(), LoomError> {
    if reply.is_pass() {
        return Ok(());
    }
    let LuaReply::Table(json) = reply else {
        return Err(hook.invalid_return(entry, "table or nil", &reply));
    };
    match json {
        JsonValue::Object(map) => {
            for (name, value) in map {
                let JsonValue::String(val) = value else {
                    return Err(hook.fail(
                        entry,
                        format!(
                            "invalid provider header `{name}`: value must be a string, got {}",
                            json_type_name(&value)
                        ),
                    ));
                };
                out.push((name, val));
            }
        }
        JsonValue::Array(items) => {
            for item in items {
                let Some(entry_map) = item.as_object() else {
                    return Err(hook.fail(entry, "provider headers array entries must be tables"));
                };
                let Some(name) = entry_map
                    .get("name")
                    .or_else(|| entry_map.get("key"))
                    .and_then(JsonValue::as_str)
                else {
                    return Err(hook.fail(entry, "provider header entry requires string `name`"));
                };
                let Some(value) = entry_map.get("value").and_then(JsonValue::as_str) else {
                    return Err(hook.fail(
                        entry,
                        format!("provider header `{name}` requires string `value`"),
                    ));
                };
                out.push((name.to_string(), value.to_string()));
            }
        }
        other => return Err(hook.invalid_return(entry, "table or nil", &LuaReply::Table(other))),
    }
    Ok(())
}

fn exposure_str(exposure: ToolExposure) -> &'static str {
    match exposure {
        ToolExposure::Direct => "direct",
        ToolExposure::Deferred => "deferred",
        ToolExposure::Hidden => "hidden",
        ToolExposure::ModelOnly => "model_only",
    }
}

fn annotations_json(a: &ToolAnnotations) -> JsonValue {
    json!({
        "read_only_hint": a.read_only_hint,
        "destructive_hint": a.destructive_hint,
        "idempotent_hint": a.idempotent_hint,
        "open_world_hint": a.open_world_hint,
        "file_edit_hint": a.file_edit_hint,
        "shell_command_arg": a.shell_command_arg,
        "path_arg": a.path_arg,
    })
}

fn spec_json(spec: &ToolSpec) -> JsonValue {
    let mut map = Map::new();
    map.insert("name".to_string(), json!(spec.name));
    map.insert("description".to_string(), json!(spec.description));
    map.insert("parameters".to_string(), spec.parameters.clone());
    map.insert(
        "execution_mode".to_string(),
        json!(match spec.execution_mode {
            loom_core::ExecutionMode::Sequential => "sequential",
            loom_core::ExecutionMode::Parallel => "parallel",
        }),
    );
    map.insert("exposure".to_string(), json!(exposure_str(spec.exposure)));
    if let Some(ns) = &spec.namespace {
        map.insert("namespace".to_string(), json!(ns));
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

pub(crate) fn typed_tool_event(
    entry: &IsolatedHookEntry,
    call: &ToolCallPayload,
    result: Option<JsonValue>,
) -> JsonValue {
    let mut map = Map::new();
    map.insert("type".to_string(), json!(entry.event_name));
    map.insert("call_id".to_string(), json!(call.call_id));
    map.insert("tool_call_id".to_string(), json!(call.call_id));
    map.insert("tool_name".to_string(), json!(call.tool_name));
    map.insert("arguments".to_string(), call.arguments.clone());
    if let Some(origin) = &call.origin {
        map.insert("origin".to_string(), json!(origin.to_string()));
    }
    if let Some(ns) = &call.namespace {
        map.insert("namespace".to_string(), json!(ns));
    }
    map.insert("exposure".to_string(), json!(exposure_str(call.exposure)));
    map.insert(
        "annotations".to_string(),
        annotations_json(&call.annotations),
    );
    map.insert("read_only".to_string(), json!(call.read_only));
    map.insert("spec".to_string(), spec_json(&call.spec));
    if let Some(result) = result {
        map.insert("result".to_string(), result);
    }
    JsonValue::Object(map)
}

pub(crate) fn loadout_event(entry: &IsolatedHookEntry, loadout: &ToolLoadout) -> JsonValue {
    let descriptors: Vec<JsonValue> = loadout
        .descriptors()
        .iter()
        .map(|d| {
            let mut map = Map::new();
            map.insert("name".to_string(), json!(d.name));
            map.insert("description".to_string(), json!(d.description));
            if let Some(ns) = &d.namespace {
                map.insert("namespace".to_string(), json!(ns));
            }
            map.insert("exposure".to_string(), json!(exposure_str(d.exposure)));
            map.insert("origin".to_string(), json!(d.origin.to_string()));
            map.insert("groups".to_string(), json!(d.groups));
            map.insert("default_active".to_string(), json!(d.default_active));
            map.insert("read_only".to_string(), json!(d.read_only));
            map.insert("annotations".to_string(), annotations_json(&d.annotations));
            JsonValue::Object(map)
        })
        .collect();
    let groups: Vec<JsonValue> = loadout
        .groups()
        .iter()
        .map(|g| {
            json!({
                "name": g.name,
                "description": g.description,
                "tools": g.tools,
                "default_active": g.default_active,
            })
        })
        .collect();
    json!({
        "type": entry.event_name,
        "descriptors": descriptors,
        "active": loadout.active_tools(),
        "active_tools": loadout.active_tools(),
        "user_visible": loadout.user_visible_tools(),
        "ceiling": loadout.ceiling().iter().cloned().collect::<Vec<_>>(),
        "denied": loadout.denied().iter().cloned().collect::<Vec<_>>(),
        "enabled": loadout.enabled().iter().cloned().collect::<Vec<_>>(),
        "hidden_declarations": loadout.hidden_declarations().iter().cloned().collect::<Vec<_>>(),
        "description_overrides": loadout.description_overrides(),
        "groups": groups,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_request_context_parses_priority_and_dedupe_key_and_preserves_defaults() {
        let reply = LuaReply::Table(json!([
            {
                "kind": "goal_objective",
                "content": "Ship Phase 4B",
                "priority": 100,
                "dedupe_key": "loom-goal:objective",
            },
            {
                "kind": "goal_reminder",
                "content": "Status: active",
                "priority": 95,
                "dedupe_key": "loom-goal:reminder",
            },
            {
                "kind": "note",
                "content": "default metadata",
            },
            {
                "content": "boundary priority zero",
                "priority": 0,
            },
            {
                "content": "boundary priority max",
                "priority": 255,
                "dedupe_key": null,
                "estimated_tokens": 42,
            },
        ]));

        let items = parse_request_context_reply(reply, "loom-goal").unwrap();
        assert_eq!(items.len(), 5);

        assert_eq!(items[0].provenance.kind, "goal_objective");
        assert_eq!(items[0].provenance.source, "extension:loom-goal");
        assert_eq!(items[0].provenance.trust, ContextTrust::Untrusted);
        assert_eq!(items[0].priority, 100);
        assert_eq!(items[0].dedupe_key.as_deref(), Some("loom-goal:objective"));
        assert_eq!(items[0].estimated_tokens, None);

        assert_eq!(items[1].provenance.kind, "goal_reminder");
        assert_eq!(items[1].priority, 95);
        assert_eq!(items[1].dedupe_key.as_deref(), Some("loom-goal:reminder"));

        assert_eq!(items[2].provenance.kind, "note");
        assert_eq!(items[2].priority, ContextItem::PRIORITY_DEFAULT);
        assert_eq!(items[2].dedupe_key, None);

        assert_eq!(items[3].provenance.kind, "extension_context");
        assert_eq!(items[3].priority, 0);
        assert_eq!(items[3].dedupe_key, None);

        assert_eq!(items[4].priority, 255);
        assert_eq!(items[4].dedupe_key, None);
        assert_eq!(items[4].estimated_tokens, Some(42));
    }

    #[test]
    fn parse_request_context_rejects_invalid_priority_and_dedupe_key() {
        for invalid_priority in [
            json!(-1),
            json!(256),
            json!(12.5),
            json!("high"),
            json!(true),
        ] {
            let reply = LuaReply::Table(json!([
                {
                    "kind": "note",
                    "content": "body",
                    "priority": invalid_priority,
                }
            ]));
            let err = parse_request_context_reply(reply, "ext")
                .expect_err("invalid priority must fail closed");
            assert!(
                err.contains("priority"),
                "expected priority error for {invalid_priority}, got: {err}"
            );
        }

        for invalid_tokens in [json!(-1), json!(12.5), json!("42"), json!(false)] {
            let reply = LuaReply::Table(json!([
                {
                    "kind": "note",
                    "content": "body",
                    "estimated_tokens": invalid_tokens,
                }
            ]));
            let err = parse_request_context_reply(reply, "ext")
                .expect_err("invalid estimated_tokens must fail closed");
            assert!(
                err.contains("estimated_tokens"),
                "expected estimated_tokens error for {invalid_tokens}, got: {err}"
            );
        }

        for invalid_key in [json!(""), json!("   "), json!(42), json!(false)] {
            let reply = LuaReply::Table(json!([
                {
                    "kind": "note",
                    "content": "body",
                    "dedupe_key": invalid_key,
                }
            ]));
            let err = parse_request_context_reply(reply, "ext")
                .expect_err("invalid dedupe_key must fail closed");
            assert!(
                err.contains("dedupe_key"),
                "expected dedupe_key error for {invalid_key}, got: {err}"
            );
        }
    }

    #[test]
    fn loadout_event_includes_active_tools_denied_and_enabled() {
        use loom_core::{ToolDescriptor, ToolOrigin};

        let mut loadout = ToolLoadout::new(
            vec![
                ToolDescriptor {
                    name: "alpha".to_string(),
                    description: String::new(),
                    namespace: None,
                    exposure: ToolExposure::Direct,
                    origin: ToolOrigin::Builtin,
                    groups: Vec::new(),
                    default_active: true,
                    read_only: true,
                    annotations: ToolAnnotations::default(),
                },
                ToolDescriptor {
                    name: "beta".to_string(),
                    description: String::new(),
                    namespace: None,
                    exposure: ToolExposure::Deferred,
                    origin: ToolOrigin::Builtin,
                    groups: Vec::new(),
                    default_active: false,
                    read_only: true,
                    annotations: ToolAnnotations::default(),
                },
            ],
            Vec::new(),
        );
        loadout.enable("beta");
        loadout.disable("alpha");
        let entry = IsolatedHookEntry {
            kind: crate::isolated::lua_api::IsolatedHookKind::ToolLoadout,
            event_name: "tool_loadout".to_string(),
            callback_key: "k".to_string(),
            registration: loom_core::HookRegistration::new("k"),
        };
        let payload = loadout_event(&entry, &loadout);
        assert_eq!(payload["active_tools"], payload["active"]);
        assert_eq!(payload["enabled"], json!(["beta"]));
        assert_eq!(payload["denied"], json!(["alpha"]));
    }
}
