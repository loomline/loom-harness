//! Shared fail-closed parsing for goal-era Lua bridge calls and hook returns.

use loom_core::{AgentInput, ContentBlock, ContextItem, ContextTrust, MessageProvenance};
use loom_ext::{
    ExtensionStateLevel, ExtensionStateStatus, InputDelivery, InputVisibility,
    ModelCompleteRequest, RuntimeInputRequest,
};
use serde_json::{Map, Value as JsonValue};

use crate::convert::{LuaReply, json_type_name};
use crate::decision::parse_messages_json;

pub(crate) fn parse_content_blocks_json(json: JsonValue) -> Result<Vec<ContentBlock>, String> {
    match json {
        JsonValue::Object(map) if map.is_empty() => Ok(Vec::new()),
        JsonValue::Array(_) => serde_json::from_value(json).map_err(|error| error.to_string()),
        JsonValue::Object(_) => match serde_json::from_value::<Vec<ContentBlock>>(json.clone()) {
            Ok(blocks) => Ok(blocks),
            Err(_) => serde_json::from_value::<ContentBlock>(json)
                .map(|block| vec![block])
                .map_err(|error| error.to_string()),
        },
        other => Err(format!("expected table, got {}", json_type_name(&other))),
    }
}

fn parse_agent_input_json(value: &JsonValue) -> Result<AgentInput, String> {
    match value {
        JsonValue::String(text) => Ok(AgentInput::text(text.clone())),
        value @ (JsonValue::Array(_) | JsonValue::Object(_)) => {
            let blocks = parse_content_blocks_json(value.clone())
                .map_err(|error| format!("invalid `input` value: {error}"))?;
            Ok(AgentInput::new(blocks))
        }
        other => Err(format!(
            "invalid `input` value: expected string or content blocks, got {}",
            json_type_name(other)
        )),
    }
}

fn optional_string_field(
    map: &Map<String, JsonValue>,
    key: &str,
    default: &str,
) -> Result<String, String> {
    match map.get(key) {
        None | Some(JsonValue::Null) => Ok(default.to_string()),
        Some(JsonValue::String(value)) => Ok(value.clone()),
        Some(other) => Err(format!(
            "invalid `{key}` value: expected string, got {}",
            json_type_name(other)
        )),
    }
}

fn parse_delivery(
    map: &Map<String, JsonValue>,
    default: Option<InputDelivery>,
) -> Result<InputDelivery, String> {
    match map.get("delivery") {
        None | Some(JsonValue::Null) => default.ok_or_else(|| {
            "missing required field `delivery` (expected start_if_idle, steer, or queue)"
                .to_string()
        }),
        Some(JsonValue::String(value)) => match value.as_str() {
            "start_if_idle" => Ok(InputDelivery::StartIfIdle),
            "steer" => Ok(InputDelivery::Steer),
            "queue" => Ok(InputDelivery::Queue),
            other => Err(format!(
                "invalid `delivery` value `{other}`: expected start_if_idle, steer, or queue"
            )),
        },
        Some(other) => Err(format!(
            "invalid `delivery` value: expected string, got {}",
            json_type_name(other)
        )),
    }
}

fn parse_visibility(map: &Map<String, JsonValue>) -> Result<InputVisibility, String> {
    match map.get("visibility") {
        None | Some(JsonValue::Null) => Ok(InputVisibility::User),
        Some(JsonValue::String(value)) => match value.as_str() {
            "user" => Ok(InputVisibility::User),
            "model_only" => Ok(InputVisibility::ModelOnly),
            other => Err(format!(
                "invalid `visibility` value `{other}`: expected user or model_only"
            )),
        },
        Some(other) => Err(format!(
            "invalid `visibility` value: expected string, got {}",
            json_type_name(other)
        )),
    }
}

/// Parses the shared runtime-input fields from a JSON object.
pub(crate) fn parse_runtime_input_map(
    map: &Map<String, JsonValue>,
    default_trigger: &str,
    default_delivery: Option<InputDelivery>,
) -> Result<RuntimeInputRequest, String> {
    let trigger = optional_string_field(map, "trigger", default_trigger)?;
    let delivery = parse_delivery(map, default_delivery)?;
    let visibility = parse_visibility(map)?;
    let idempotency_key = optional_string_field(map, "idempotency_key", "")?;
    let input = match map.get("input") {
        None | Some(JsonValue::Null) => {
            return Err("missing required field `input`".to_string());
        }
        Some(value) => parse_agent_input_json(value)?,
    };
    Ok(
        RuntimeInputRequest::new(trigger, delivery, idempotency_key, input)
            .with_visibility(visibility),
    )
}

pub(crate) fn parse_runtime_input_json(value: JsonValue) -> Result<RuntimeInputRequest, String> {
    let JsonValue::Object(map) = value else {
        return Err(format!(
            "expected table of runtime input fields, got {}",
            json_type_name(&value)
        ));
    };
    parse_runtime_input_map(&map, "", None)
}

pub(crate) fn parse_state_status_json(
    value: Option<JsonValue>,
) -> Result<Option<ExtensionStateStatus>, String> {
    match value {
        None | Some(JsonValue::Null) => Ok(None),
        Some(JsonValue::Object(map)) => {
            let text = match map.get("text") {
                Some(JsonValue::String(text)) => text.clone(),
                Some(other) => {
                    return Err(format!(
                        "invalid `status.text`: expected string, got {}",
                        json_type_name(other)
                    ));
                }
                None => return Err("invalid `status`: missing required field `text`".to_string()),
            };
            let level = match map.get("level") {
                Some(JsonValue::String(level)) => match level.as_str() {
                    "info" => ExtensionStateLevel::Info,
                    "warning" => ExtensionStateLevel::Warning,
                    "error" => ExtensionStateLevel::Error,
                    "success" => ExtensionStateLevel::Success,
                    other => {
                        return Err(format!(
                            "invalid `status.level` value `{other}`: expected info, warning, error, or success"
                        ));
                    }
                },
                Some(other) => {
                    return Err(format!(
                        "invalid `status.level`: expected string, got {}",
                        json_type_name(other)
                    ));
                }
                None => return Err("invalid `status`: missing required field `level`".to_string()),
            };
            Ok(Some(ExtensionStateStatus { text, level }))
        }
        Some(other) => Err(format!(
            "invalid `status`: expected table, got {}",
            json_type_name(&other)
        )),
    }
}

/// Lua cannot distinguish an empty list from an empty object; normalize an
/// empty `content` table inside message objects to an empty block array.
fn normalize_message_content(value: &mut JsonValue) {
    let messages: Vec<&mut JsonValue> = match value {
        JsonValue::Array(items) => items.iter_mut().collect(),
        JsonValue::Object(_) => vec![value],
        _ => Vec::new(),
    };
    for message in messages {
        let Some(map) = message.as_object_mut() else {
            continue;
        };
        if let Some(content) = map.get_mut("content")
            && matches!(content, JsonValue::Object(inner) if inner.is_empty())
        {
            *content = JsonValue::Array(Vec::new());
        }
    }
}

pub(crate) fn parse_model_complete_json(value: JsonValue) -> Result<ModelCompleteRequest, String> {
    let JsonValue::Object(map) = value else {
        return Err(format!(
            "invalid model.complete spec: expected table, got {}",
            json_type_name(&value)
        ));
    };
    let purpose = match map.get("purpose") {
        Some(JsonValue::String(purpose)) if !purpose.is_empty() => purpose.clone(),
        Some(JsonValue::String(_)) => {
            return Err("invalid `purpose`: expected non-empty string".to_string());
        }
        Some(other) => {
            return Err(format!(
                "invalid `purpose`: expected non-empty string, got {}",
                json_type_name(other)
            ));
        }
        None => return Err("missing required field `purpose`".to_string()),
    };
    let system = match map.get("system") {
        None | Some(JsonValue::Null) => None,
        Some(JsonValue::String(system)) => Some(system.clone()),
        Some(other) => {
            return Err(format!(
                "invalid `system`: expected string, got {}",
                json_type_name(other)
            ));
        }
    };
    let messages = match map.get("messages").cloned() {
        None | Some(JsonValue::Null) => {
            return Err("missing required field `messages`".to_string());
        }
        Some(mut value @ (JsonValue::Object(_) | JsonValue::Array(_))) => {
            normalize_message_content(&mut value);
            let messages = parse_messages_json(value)
                .map_err(|error| format!("invalid `messages`: {error}"))?;
            if messages.is_empty() {
                return Err("invalid `messages`: must contain at least one message".to_string());
            }
            messages
        }
        Some(other) => {
            return Err(format!(
                "invalid `messages`: expected table, got {}",
                json_type_name(&other)
            ));
        }
    };
    let max_tokens = match map.get("max_tokens") {
        None | Some(JsonValue::Null) => None,
        Some(value) => {
            let Some(tokens) = value.as_u64() else {
                return Err(format!(
                    "invalid `max_tokens`: expected positive integer, got {}",
                    json_type_name(value)
                ));
            };
            if tokens == 0 || tokens > u64::from(u32::MAX) {
                return Err(
                    "invalid `max_tokens`: expected positive integer within u32 range".to_string(),
                );
            }
            Some(tokens as u32)
        }
    };
    let idempotency_key = match map.get("idempotency_key") {
        None | Some(JsonValue::Null) => None,
        Some(JsonValue::String(key)) if !key.is_empty() => Some(key.clone()),
        Some(JsonValue::String(_)) => {
            return Err("invalid `idempotency_key`: expected non-empty string".to_string());
        }
        Some(other) => {
            return Err(format!(
                "invalid `idempotency_key`: expected string, got {}",
                json_type_name(other)
            ));
        }
    };
    Ok(ModelCompleteRequest {
        purpose,
        system,
        messages,
        max_tokens,
        idempotency_key,
    })
}

fn parse_request_context_item(item: JsonValue, extension_id: &str) -> Result<ContextItem, String> {
    let JsonValue::Object(map) = item else {
        return Err(format!(
            "invalid request_context item: expected table, got {}",
            json_type_name(&item)
        ));
    };
    let kind = match map.get("kind") {
        None | Some(JsonValue::Null) => "extension_context".to_string(),
        Some(JsonValue::String(kind)) => kind.clone(),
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
        Some(value @ (JsonValue::Array(_) | JsonValue::Object(_))) => {
            parse_content_blocks_json(value.clone())
                .map_err(|error| format!("invalid request_context item `content`: {error}"))?
        }
        Some(other) => {
            return Err(format!(
                "invalid request_context item `content`: expected string or content blocks, got {}",
                json_type_name(other)
            ));
        }
    };
    Ok(ContextItem::new(
        content,
        MessageProvenance {
            source: format!("extension:{extension_id}"),
            trust: ContextTrust::Untrusted,
            kind,
        },
    ))
}

/// Converts a `request_context` hook reply into host-stamped context items.
pub(crate) fn parse_request_context_reply(
    reply: LuaReply,
    extension_id: &str,
) -> Result<Vec<ContextItem>, String> {
    match reply {
        LuaReply::Nil | LuaReply::Bool(false) => Ok(Vec::new()),
        LuaReply::Table(JsonValue::Array(items)) => items
            .into_iter()
            .map(|item| parse_request_context_item(item, extension_id))
            .collect(),
        LuaReply::Table(JsonValue::Object(map)) => {
            if map.is_empty() {
                return Ok(Vec::new());
            }
            if let Some(items) = map.get("items") {
                let items = match items {
                    JsonValue::Array(items) => items.clone(),
                    JsonValue::Object(inner) if inner.is_empty() => Vec::new(),
                    other => {
                        return Err(format!(
                            "invalid request_context `items`: expected table, got {}",
                            json_type_name(other)
                        ));
                    }
                };
                return items
                    .into_iter()
                    .map(|item| parse_request_context_item(item, extension_id))
                    .collect();
            }
            if map.contains_key("content") {
                return parse_request_context_item(JsonValue::Object(map), extension_id)
                    .map(|item| vec![item]);
            }
            Err("invalid request_context return: expected a list of context items".to_string())
        }
        other => Err(format!(
            "invalid request_context return: expected table or nil, got {}",
            other.type_name()
        )),
    }
}

/// Parses an `agent_settled` handler return into an optional continuation.
pub(crate) fn parse_settled_decision(
    reply: LuaReply,
) -> Result<Option<RuntimeInputRequest>, String> {
    match reply {
        LuaReply::Nil | LuaReply::Bool(false) => Ok(None),
        LuaReply::Table(JsonValue::Object(map)) => {
            let action = match map.get("action") {
                Some(JsonValue::String(action)) => action.as_str(),
                Some(other) => {
                    return Err(format!(
                        "invalid agent_settled `action`: expected string, got {}",
                        json_type_name(other)
                    ));
                }
                None => {
                    return Err(
                        "missing required field `action` in agent_settled decision".to_string()
                    );
                }
            };
            if action != "continue" {
                return Err(format!(
                    "invalid agent_settled `action` value `{action}`: expected continue"
                ));
            }
            let input = match map.get("input") {
                Some(JsonValue::Object(input)) => input,
                Some(other) => {
                    return Err(format!(
                        "invalid agent_settled `input`: expected table, got {}",
                        json_type_name(other)
                    ));
                }
                None => {
                    return Err(
                        "missing required field `input` in agent_settled decision".to_string()
                    );
                }
            };
            parse_runtime_input_map(input, "agent_settled", Some(InputDelivery::StartIfIdle))
                .map(Some)
        }
        other => Err(format!(
            "invalid agent_settled decision: expected table or nil, got {}",
            other.type_name()
        )),
    }
}
