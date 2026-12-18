//! Context, input, prompt, and model-visible message hooks.

use loom_core::{AgentInput, ContentBlock, ContextTransform, LoomError, Message, PromptSection};
use serde_json::{Value as JsonValue, json};

use crate::bridge::parse_content_blocks_json;
use crate::convert::{LuaReply, json_type_name};
use crate::decision::{
    Decision, apply_sections_json, has_key, parse_decision, parse_messages_json,
    unsupported_decision,
};
use crate::registrations::HookEvent;

use super::{HookRegistration, LuaHook};

pub(super) async fn transform_input(
    hook: &LuaHook,
    input: &mut AgentInput,
) -> Result<(), LoomError> {
    let event = HookEvent::TransformInput;
    for reg in hook.hooks_for(event) {
        let single_text = match input.content.as_slice() {
            [ContentBlock::Text { text }] => Some(text.clone()),
            _ => None,
        };
        let event_json = match &single_text {
            Some(text) => json!({
                "type": reg.event_name.as_str(),
                "input": text,
            }),
            None => {
                let content = hook.serialize(reg, "input", &input.content)?;
                json!({
                    "type": reg.event_name.as_str(),
                    "content": content,
                })
            }
        };
        let reply = hook.call(reg, event_json).await?;
        if reply.is_pass() {
            continue;
        }
        if single_text.is_some() {
            apply_text_input(hook, reg, reply, input)?;
        } else {
            apply_block_input(hook, reg, reply, input)?;
        }
    }
    Ok(())
}

fn apply_text_input(
    hook: &LuaHook,
    reg: &HookRegistration,
    reply: LuaReply,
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
                    parse_decision(map, &reg.event_name).map_err(|e| hook.fail(reg, e))?
                {
                    return match decision {
                        Decision::Continue => Ok(()),
                        Decision::Modify => {
                            if let Some(value) = map.get("input") {
                                match value {
                                    JsonValue::String(text) => {
                                        *input = AgentInput::text(text.clone());
                                        Ok(())
                                    }
                                    other => Err(hook.fail(
                                        reg,
                                        format!(
                                            "invalid `input` value: expected string, got {}",
                                            json_type_name(other)
                                        ),
                                    )),
                                }
                            } else {
                                Ok(())
                            }
                        }
                        Decision::Deny(_) | Decision::Ask(_) => {
                            unsupported_decision(&reg.event_name, decision)
                                .map_err(|e| hook.fail(reg, e))?;
                            Ok(())
                        }
                    };
                }
                if let Some(value) = legacy_input_value(map) {
                    return apply_legacy_input(hook, reg, &value, input);
                }
            }
            let blocks = parse_content_blocks_json(json)
                .map_err(|e| hook.fail(reg, format!("invalid transform_input return: {e}")))?;
            *input = AgentInput::new(blocks);
            Ok(())
        }
        other => Err(hook.invalid_return(reg, "string or nil", &other)),
    }
}

fn legacy_input_value(map: &serde_json::Map<String, JsonValue>) -> Option<JsonValue> {
    map.get("input").cloned()
}

fn apply_legacy_input(
    hook: &LuaHook,
    reg: &HookRegistration,
    value: &JsonValue,
    input: &mut AgentInput,
) -> Result<(), LoomError> {
    match value {
        JsonValue::String(text) => {
            *input = AgentInput::text(text.clone());
            Ok(())
        }
        value @ (JsonValue::Object(_) | JsonValue::Array(_)) => {
            let blocks = parse_content_blocks_json(value.clone())
                .map_err(|e| hook.fail(reg, format!("invalid `input` value: {e}")))?;
            *input = AgentInput::new(blocks);
            Ok(())
        }
        other => Err(hook.fail(
            reg,
            format!(
                "invalid `input` value: expected string or table, got {}",
                json_type_name(other)
            ),
        )),
    }
}

fn apply_block_input(
    hook: &LuaHook,
    reg: &HookRegistration,
    reply: LuaReply,
    input: &mut AgentInput,
) -> Result<(), LoomError> {
    match reply {
        LuaReply::String(text) => {
            *input = AgentInput::text(text);
            Ok(())
        }
        LuaReply::Table(json) => {
            if let JsonValue::Object(map) = &json
                && let Some(decision) =
                    parse_decision(map, &reg.event_name).map_err(|e| hook.fail(reg, e))?
            {
                match decision {
                    Decision::Continue => return Ok(()),
                    Decision::Modify => {
                        let Some(content) = map.get("content") else {
                            return Err(hook.fail(
                                reg,
                                "invalid transform_input return: modify table for block input must contain `content`",
                            ));
                        };
                        let blocks = parse_content_blocks_json(content.clone())
                            .map_err(|e| hook.fail(reg, format!("invalid `content` value: {e}")))?;
                        *input = AgentInput::new(blocks);
                        return Ok(());
                    }
                    Decision::Deny(_) | Decision::Ask(_) => {
                        unsupported_decision(&reg.event_name, decision)
                            .map_err(|e| hook.fail(reg, e))?;
                        return Ok(());
                    }
                }
            }
            if let JsonValue::Object(map) = &json
                && let Some(value) = legacy_input_value(map)
            {
                return apply_legacy_input(hook, reg, &value, input);
            }
            let blocks = parse_content_blocks_json(json)
                .map_err(|e| hook.fail(reg, format!("invalid transform_input return: {e}")))?;
            *input = AgentInput::new(blocks);
            Ok(())
        }
        other => Err(hook.invalid_return(reg, "string or nil", &other)),
    }
}

pub(super) async fn transform_context(
    hook: &LuaHook,
    context: &mut ContextTransform<'_>,
) -> Result<(), LoomError> {
    let event = HookEvent::TransformContext;
    for reg in hook.hooks_for(event) {
        let messages = hook.serialize(reg, "messages", &*context.messages)?;
        let sections = hook.serialize(reg, "sections", &context.system_prompt.sections)?;
        let tools = hook.serialize(reg, "tools", &context.tools)?;
        let params = hook.serialize(reg, "params", context.params)?;
        let event_json = json!({
            "type": reg.event_name.as_str(),
            "messages": messages,
            "system_prompt": {
                "sections": sections,
                "prompt": context.system_prompt.render(),
            },
            "tools": tools,
            "params": params,
        });
        let reply = hook.call(reg, event_json).await?;
        if reply.is_pass() {
            continue;
        }
        let json = match reply {
            LuaReply::Table(json) => json,
            other => {
                return Err(hook.invalid_return(reg, "table or nil", &other));
            }
        };
        if let JsonValue::Object(map) = &json
            && let Some(decision) =
                parse_decision(map, &reg.event_name).map_err(|e| hook.fail(reg, e))?
        {
            match decision {
                Decision::Continue => continue,
                Decision::Modify => {
                    if let Some(value) = map.get("messages") {
                        match value {
                            value @ (JsonValue::Object(_) | JsonValue::Array(_)) => {
                                let new_messages =
                                    parse_messages_json(value.clone()).map_err(|e| {
                                        hook.fail(reg, format!("invalid `messages` value: {e}"))
                                    })?;
                                *context.messages = new_messages;
                            }
                            other => {
                                return Err(hook.fail(
                                    reg,
                                    format!(
                                        "invalid `messages` value: expected table, got {}",
                                        json_type_name(other)
                                    ),
                                ));
                            }
                        }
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
        let legacy_value = match &json {
            JsonValue::Object(map) if has_key(map, "messages") => {
                let value = map.get("messages").cloned().unwrap_or(JsonValue::Null);
                match value {
                    value @ (JsonValue::Object(_) | JsonValue::Array(_)) => Some(value),
                    other => {
                        return Err(hook.fail(
                            reg,
                            format!(
                                "invalid `messages` value: expected table, got {}",
                                json_type_name(&other)
                            ),
                        ));
                    }
                }
            }
            _ => None,
        };
        let value = legacy_value.unwrap_or(json);
        let new_messages = parse_messages_json(value)
            .map_err(|e| hook.fail(reg, format!("invalid messages returned: {e}")))?;
        *context.messages = new_messages;
    }
    Ok(())
}

pub(super) async fn convert_to_llm(
    hook: &LuaHook,
    messages: &mut Vec<Message>,
) -> Result<(), LoomError> {
    let event = HookEvent::ConvertToLlm;
    for reg in hook.hooks_for(event) {
        let messages_json = hook.serialize(reg, "messages", &*messages)?;
        let event_json = json!({
            "type": reg.event_name.as_str(),
            "messages": messages_json,
        });
        let reply = hook.call(reg, event_json).await?;
        if reply.is_pass() {
            continue;
        }
        let json = match reply {
            LuaReply::Table(json) => json,
            other => {
                return Err(hook.invalid_return(reg, "table or nil", &other));
            }
        };
        if let JsonValue::Object(map) = &json
            && let Some(decision) =
                parse_decision(map, &reg.event_name).map_err(|e| hook.fail(reg, e))?
        {
            match decision {
                Decision::Continue => continue,
                Decision::Modify => {
                    if let Some(value) = map.get("messages") {
                        match value {
                            value @ (JsonValue::Object(_) | JsonValue::Array(_)) => {
                                let new_messages =
                                    parse_messages_json(value.clone()).map_err(|e| {
                                        hook.fail(reg, format!("invalid `messages` value: {e}"))
                                    })?;
                                *messages = new_messages;
                            }
                            other => {
                                return Err(hook.fail(
                                    reg,
                                    format!(
                                        "invalid `messages` value: expected table, got {}",
                                        json_type_name(other)
                                    ),
                                ));
                            }
                        }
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
        let legacy_value = match &json {
            JsonValue::Object(map) if has_key(map, "messages") => {
                let value = map.get("messages").cloned().unwrap_or(JsonValue::Null);
                match value {
                    value @ (JsonValue::Object(_) | JsonValue::Array(_)) => Some(value),
                    other => {
                        return Err(hook.fail(
                            reg,
                            format!(
                                "invalid `messages` value: expected table, got {}",
                                json_type_name(&other)
                            ),
                        ));
                    }
                }
            }
            _ => None,
        };
        let value = legacy_value.unwrap_or(json);
        let new_messages = parse_messages_json(value)
            .map_err(|e| hook.fail(reg, format!("invalid messages returned: {e}")))?;
        *messages = new_messages;
    }
    Ok(())
}

pub(super) async fn on_system_prompt(
    hook: &LuaHook,
    sections: &mut Vec<PromptSection>,
) -> Result<(), LoomError> {
    let event = HookEvent::OnSystemPrompt;
    if !hook.hooks_for(event).any(|_| true) {
        return Ok(());
    }
    for reg in hook.hooks_for(event) {
        let sections_json = hook.serialize(reg, "sections", &*sections)?;
        let event_json = json!({
            "type": reg.event_name.as_str(),
            "sections": sections_json,
        });
        let reply = hook.call(reg, event_json).await?;
        if reply.is_pass() {
            continue;
        }
        let json = match reply {
            LuaReply::Table(json) => json,
            other => {
                return Err(hook.invalid_return(reg, "table or nil", &other));
            }
        };
        if let JsonValue::Object(map) = &json {
            if let Some(decision) =
                parse_decision(map, &reg.event_name).map_err(|e| hook.fail(reg, e))?
            {
                match decision {
                    Decision::Continue => continue,
                    Decision::Modify => {
                        let Some(value) = map.get("sections") else {
                            return Err(hook.fail(
                                reg,
                                "invalid on_system_prompt return: `decision = \"modify\"` requires `sections`",
                            ));
                        };
                        apply_sections_json(value.clone(), sections, "`sections` value")
                            .map_err(|e| hook.fail(reg, e))?;
                        continue;
                    }
                    Decision::Deny(reason) => {
                        return Err(
                            hook.fail(reg, format!("prompt assembly cannot be denied: {reason}"))
                        );
                    }
                    Decision::Ask(_) => {
                        return Err(hook.fail(
                            reg,
                            "prompt assembly cannot be denied: `ask` decision is not supported",
                        ));
                    }
                }
            }
            if has_key(map, "sections") {
                let value = map.get("sections").cloned().unwrap_or(JsonValue::Null);
                apply_sections_json(value, sections, "`sections` value")
                    .map_err(|e| hook.fail(reg, e))?;
            } else {
                apply_sections_json(json.clone(), sections, "sections returned")
                    .map_err(|e| hook.fail(reg, e))?;
            }
        } else {
            apply_sections_json(json, sections, "sections returned")
                .map_err(|e| hook.fail(reg, e))?;
        }
    }
    Ok(())
}
