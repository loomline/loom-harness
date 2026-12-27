//! Conversion helpers between Lua values and `loom_core::ToolResult`.

use loom_core::{ContentBlock, LoomError, ToolResult};
use mlua::{Lua, Result as LuaResult, Value as LuaValue};
use serde_json::Value as JsonValue;

use crate::convert::{LuaReply, json_to_lua, json_type_name};

fn content_to_text(json: &JsonValue) -> String {
    match json {
        JsonValue::String(text) => text.clone(),
        other => serde_json::to_string(other).unwrap_or_default(),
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

fn parse_structured_output(
    map: &serde_json::Map<String, JsonValue>,
) -> Result<Option<JsonValue>, String> {
    match map.get("structured_output") {
        None | Some(JsonValue::Null) => Ok(None),
        Some(value) => Ok(Some(value.clone())),
    }
}

fn convert_table(json: JsonValue) -> Result<ToolResult, String> {
    let JsonValue::Object(map) = &json else {
        let text = serde_json::to_string(&json).map_err(|error| error.to_string())?;
        return Ok(ToolResult::text(text));
    };
    let structured_output = parse_structured_output(map)?;
    if let Some(value) = map.get("error") {
        match value {
            JsonValue::Null => {}
            JsonValue::String(message) => {
                let mut result = ToolResult::error(message.clone());
                result.structured_output = structured_output;
                return Ok(result);
            }
            other => {
                return Err(format!(
                    "`error` must be a string, got {}",
                    json_type_name(other)
                ));
            }
        }
    }
    let Some(content) = map.get("content") else {
        let text = serde_json::to_string(&json).map_err(|error| error.to_string())?;
        let mut result = ToolResult::text(text);
        result.structured_output = structured_output;
        return Ok(result);
    };
    if content.is_null() {
        let text = serde_json::to_string(&json).map_err(|error| error.to_string())?;
        let mut result = ToolResult::text(text);
        result.structured_output = structured_output;
        return Ok(result);
    }
    let is_error = match map.get("is_error") {
        None | Some(JsonValue::Null) => false,
        Some(JsonValue::Bool(value)) => *value,
        Some(other) => {
            return Err(format!(
                "`is_error` must be a boolean, got {}",
                json_type_name(other)
            ));
        }
    };
    // A block array keeps media blocks intact; legacy `type = "image"` tables
    // are normalized to `Media` by core's deserializer. Any other table falls
    // back to the JSON-text rendering used before.
    let blocks = match content {
        JsonValue::String(text) => vec![ContentBlock::text(text.clone())],
        JsonValue::Array(_) | JsonValue::Object(_) => match parse_content_blocks(content.clone()) {
            Ok(blocks) => blocks,
            Err(_) => vec![ContentBlock::text(content_to_text(content))],
        },
        other => vec![ContentBlock::text(content_to_text(other))],
    };
    let error = if is_error {
        Some(LoomError::tool(blocks_summary(&blocks)))
    } else {
        None
    };
    Ok(ToolResult {
        content: blocks,
        is_error,
        synthetic: false,
        error,
        failure: None,
        structured_output,
    })
}

pub(crate) fn convert_tool_result(reply: LuaReply) -> Result<ToolResult, String> {
    match reply {
        LuaReply::Nil => Ok(ToolResult::text("")),
        LuaReply::String(text) => Ok(ToolResult::text(text)),
        LuaReply::Bool(value) => Ok(ToolResult::text(value.to_string())),
        LuaReply::Number(number) => Ok(ToolResult::text(number.to_string())),
        LuaReply::Table(json) => convert_table(json),
    }
}

/// Converts a host `ToolResult` into the Lua table returned by
/// `ctx.execute_tool`: `{ content = <block array>, is_error, error?, structured_output? }`.
pub(crate) fn tool_result_to_lua(lua: &Lua, result: &ToolResult) -> LuaResult<LuaValue> {
    let table = lua.create_table()?;
    let content = serde_json::to_value(&result.content).map_err(|error| {
        mlua::Error::RuntimeError(format!("failed to serialize tool result content: {error}"))
    })?;
    table.set("content", json_to_lua(lua, &content)?)?;
    table.set("is_error", result.is_error)?;
    match &result.error {
        Some(error) => table.set("error", error.message.clone())?,
        None => table.set("error", LuaValue::Nil)?,
    }
    match &result.structured_output {
        Some(value) => table.set("structured_output", json_to_lua(lua, value)?)?,
        None => table.set("structured_output", LuaValue::Nil)?,
    }
    Ok(LuaValue::Table(table))
}
