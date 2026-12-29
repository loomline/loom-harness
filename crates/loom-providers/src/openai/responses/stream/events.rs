use loom_core::{ContentBlock, LoomError, Message, ModelEvent, Role, StopReason, Usage};
use serde_json::Value;

use crate::shared::{
    StreamErrorMeta, build_tool_call_block, json_status, provider_error_from_message,
    stream_content_filtered_error, stream_terminal_error, stream_transport_error,
};

use super::{OutputKey, ResponsesSlot, ResponsesState, SlotKind};

fn event_output_key(value: &Value, kind: SlotKind) -> OutputKey {
    if let Some(index) = value.get("output_index").and_then(Value::as_u64) {
        return OutputKey::Index(index as usize);
    }
    let item_id = value
        .get("item_id")
        .and_then(Value::as_str)
        .or_else(|| {
            value
                .get("item")
                .and_then(|item| item.get("id"))
                .and_then(Value::as_str)
        })
        .or_else(|| value.get("call_id").and_then(Value::as_str))
        .filter(|id| !id.is_empty());
    match item_id {
        Some(id) => OutputKey::Item(id.to_string()),
        None => OutputKey::Anonymous(kind),
    }
}

fn content_part_index(value: &Value) -> usize {
    value
        .get("content_index")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize
}

fn reasoning_part_index(value: &Value) -> usize {
    value
        .get("summary_index")
        .or_else(|| value.get("content_index"))
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize
}

fn function_call_id(item: &Value) -> &str {
    item.get("call_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .or_else(|| item.get("id").and_then(Value::as_str))
        .unwrap_or("")
}

pub(crate) fn handle_responses_payload(
    payload: &str,
    state: &mut ResponsesState,
) -> (Vec<ModelEvent>, bool) {
    let value: Value = match serde_json::from_str(payload) {
        Ok(value) => value,
        Err(error) => {
            return (
                vec![ModelEvent::Error(stream_transport_error(format!(
                    "openai-responses stream invalid JSON: {error}"
                )))],
                true,
            );
        }
    };

    let event_type = value.get("type").and_then(Value::as_str).unwrap_or("");
    let mut events = Vec::new();

    match event_type {
        "response.output_text.delta" | "response.refusal.delta" => {
            let key = event_output_key(&value, SlotKind::Text);
            let part = content_part_index(&value);
            let delta = value.get("delta").and_then(Value::as_str).unwrap_or("");
            state.push_text_delta(key, part, delta, &mut events);
        }
        "response.output_text.done" => {
            let key = event_output_key(&value, SlotKind::Text);
            let part = content_part_index(&value);
            let text = value.get("text").and_then(Value::as_str).unwrap_or("");
            state.sync_text_part(key, part, text, &mut events);
        }
        "response.refusal.done" => {
            let key = event_output_key(&value, SlotKind::Text);
            let part = content_part_index(&value);
            let text = value.get("refusal").and_then(Value::as_str).unwrap_or("");
            state.sync_text_part(key, part, text, &mut events);
        }
        "response.content_part.done" => {
            let key = event_output_key(&value, SlotKind::Text);
            if let Some(part) = value.get("part") {
                let text = match part.get("type").and_then(Value::as_str) {
                    Some("output_text") | Some("text") => {
                        part.get("text").and_then(Value::as_str).unwrap_or("")
                    }
                    Some("refusal") => part.get("refusal").and_then(Value::as_str).unwrap_or(""),
                    _ => "",
                };
                let part_index = content_part_index(&value);
                state.sync_text_part(key, part_index, text, &mut events);
            }
        }
        "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
            let key = event_output_key(&value, SlotKind::Thinking);
            let part = reasoning_part_index(&value);
            let delta = value.get("delta").and_then(Value::as_str).unwrap_or("");
            state.push_thinking_delta(key, part, delta, &mut events);
        }
        "response.reasoning_summary_part.done" => {
            let key = event_output_key(&value, SlotKind::Thinking);
            let part_index = reasoning_part_index(&value);
            let text = value
                .get("part")
                .and_then(|part| part.get("text"))
                .and_then(Value::as_str)
                .or_else(|| value.get("text").and_then(Value::as_str))
                .unwrap_or("");
            state.sync_thinking_part(key, part_index, text, &mut events);
        }
        "response.reasoning_summary_text.done" | "response.reasoning_text.done" => {
            let key = event_output_key(&value, SlotKind::Thinking);
            let part_index = reasoning_part_index(&value);
            let text = value.get("text").and_then(Value::as_str).unwrap_or("");
            state.sync_thinking_part(key, part_index, text, &mut events);
        }
        "response.output_item.added" => {
            if let Some(item) = value.get("item") {
                match item.get("type").and_then(Value::as_str) {
                    Some("function_call") => {
                        let key = event_output_key(&value, SlotKind::Tool);
                        let call_id = function_call_id(item);
                        let name = item.get("name").and_then(Value::as_str).unwrap_or("");
                        state.register_tool(key, call_id, name, &mut events);
                    }
                    Some("reasoning") => {
                        let key = event_output_key(&value, SlotKind::Thinking);
                        state.register_thinking(key);
                    }
                    _ => {}
                }
            }
        }
        "response.function_call_arguments.delta" => {
            let key = event_output_key(&value, SlotKind::Tool);
            let delta = value.get("delta").and_then(Value::as_str).unwrap_or("");
            state.push_tool_args(key, delta, &mut events);
        }
        "response.function_call_arguments.done" => {
            let key = event_output_key(&value, SlotKind::Tool);
            let arguments = value.get("arguments").and_then(Value::as_str).unwrap_or("");
            state.sync_tool_args(key, arguments, &mut events);
        }
        "response.output_item.done" => {
            if let Some(item) = value.get("item") {
                handle_output_item_done(item, &value, state, &mut events);
            }
        }
        "response.completed" | "response.incomplete" => {
            let incomplete = event_type == "response.incomplete";
            let response = value.get("response").unwrap_or(&value);
            return finalize_responses(response, incomplete, state);
        }
        "response.failed" => {
            let response = value.get("response").unwrap_or(&value);
            let error = response
                .get("error")
                .filter(|error| !error.is_null())
                .or_else(|| value.get("error").filter(|error| !error.is_null()));
            if let Some(error) = error {
                events.push(ModelEvent::Error(responses_stream_error(
                    Some(error),
                    &value,
                )));
            } else {
                events.push(ModelEvent::Error(stream_terminal_error(
                    "openai-responses response failed",
                )));
            }
            return (events, true);
        }
        "error" => {
            let nested = value.get("error").filter(|error| !error.is_null());
            let error = nested.unwrap_or(&value);
            events.push(ModelEvent::Error(responses_stream_error(
                Some(error),
                &value,
            )));
            return (events, true);
        }
        _ => {}
    }

    (events, false)
}

fn handle_output_item_done(
    item: &Value,
    event: &Value,
    state: &mut ResponsesState,
    events: &mut Vec<ModelEvent>,
) {
    match item.get("type").and_then(Value::as_str).unwrap_or("") {
        "function_call" => {
            let key = event_output_key(event, SlotKind::Tool);
            let call_id = function_call_id(item);
            let name = item.get("name").and_then(Value::as_str).unwrap_or("");
            state.register_tool(key.clone(), call_id, name, events);
            let arguments = item.get("arguments").and_then(Value::as_str).unwrap_or("");
            state.sync_tool_args(key, arguments, events);
        }
        "message" => {
            let key = event_output_key(event, SlotKind::Text);
            let text = message_item_text(item);
            state.sync_text(key, &text, events);
        }
        "reasoning" => {
            let key = event_output_key(event, SlotKind::Thinking);
            let text = reasoning_item_text(item);
            state.sync_thinking(key.clone(), &text, events);
            state.set_thinking_signature(key, item);
        }
        _ => {}
    }
}

fn message_item_text(item: &Value) -> String {
    let Some(content) = item.get("content").and_then(Value::as_array) else {
        return String::new();
    };
    let mut texts = Vec::new();
    for part in content {
        match part.get("type").and_then(Value::as_str) {
            Some("output_text") | Some("text") => {
                if let Some(text) = part.get("text").and_then(Value::as_str) {
                    texts.push(text);
                }
            }
            Some("refusal") => {
                if let Some(text) = part.get("refusal").and_then(Value::as_str) {
                    texts.push(text);
                }
            }
            _ => {}
        }
    }
    texts.join("\n")
}

/// Reasoning items carry summaries in `summary` and optional raw reasoning in
/// `content`; prefer the summary text, matching the Responses stream events.
/// True when a stored reasoning signature carries opaque data that must be
/// replayed even without summary text. An empty reasoning item with only
/// id/type/summary has nothing to replay and stays omitted.
pub(super) fn has_replay_signature(signature: Option<&str>) -> bool {
    let Some(signature) = signature else {
        return false;
    };
    let Ok(Value::Object(object)) = serde_json::from_str::<Value>(signature) else {
        return false;
    };
    ["encrypted_content", "signature"].into_iter().any(|field| {
        object
            .get(field)
            .and_then(Value::as_str)
            .is_some_and(|value| !value.is_empty())
    })
}

/// Merge a terminal reasoning item into a stored signature, filling in
/// `encrypted_content` that some providers only include in the completed
/// response output.
pub(super) fn merge_reasoning_signature(existing: &str, item: &Value) -> String {
    let Ok(Value::Object(mut stored)) = serde_json::from_str::<Value>(existing) else {
        return item.to_string();
    };
    if stored.get("encrypted_content").is_none_or(Value::is_null)
        && let Some(encrypted) = item
            .get("encrypted_content")
            .filter(|value| !value.is_null())
    {
        stored.insert("encrypted_content".into(), encrypted.clone());
    }
    for key in ["id", "type"] {
        if !stored.contains_key(key)
            && let Some(value) = item.get(key)
        {
            stored.insert(key.into(), value.clone());
        }
    }
    Value::Object(stored).to_string()
}

fn reasoning_item_text(item: &Value) -> String {
    let parts_text = |field: &str| -> String {
        item.get(field)
            .and_then(Value::as_array)
            .map(|parts| {
                parts
                    .iter()
                    .filter_map(|part| part.get("text").and_then(Value::as_str))
                    .collect::<Vec<_>>()
                    .join("\n\n")
            })
            .unwrap_or_default()
    };
    let summary = parts_text("summary");
    if summary.is_empty() {
        parts_text("content")
    } else {
        summary
    }
}

#[derive(Debug, Default)]
struct ResponsesErrorParts {
    message: String,
    code: Option<String>,
    error_type: Option<String>,
    status: Option<u16>,
}

fn non_empty_string(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::String(text) if !text.is_empty() => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

fn responses_error_parts(error: Option<&Value>, fallback: &Value) -> ResponsesErrorParts {
    let message = error
        .and_then(|error| error.get("message"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| error.and_then(Value::as_str).map(str::to_string))
        .or_else(|| {
            fallback
                .get("message")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_else(|| {
            error
                .map(|error| error.to_string())
                .unwrap_or_else(|| fallback.to_string())
        });
    let error_type = error
        .and_then(|error| error.get("type"))
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty() && *value != "error")
        .map(str::to_string);
    let code = error
        .and_then(|error| non_empty_string(error.get("code")))
        .or_else(|| error_type.clone())
        .or_else(|| non_empty_string(fallback.get("code")))
        .or_else(|| {
            fallback
                .get("type")
                .and_then(Value::as_str)
                .filter(|code| !code.is_empty() && *code != "error")
                .map(str::to_string)
        });
    let status = json_status(error).or_else(|| json_status(Some(fallback)));
    ResponsesErrorParts {
        message,
        code,
        error_type,
        status,
    }
}

fn responses_stream_error(error: Option<&Value>, fallback: &Value) -> LoomError {
    let parts = responses_error_parts(error, fallback);
    let meta = StreamErrorMeta {
        code: parts.code.as_deref(),
        error_type: parts.error_type.as_deref(),
        status: parts.status,
    };
    provider_error_from_message(
        format!("openai-responses stream error: {}", parts.message),
        meta,
    )
}

fn finalize_responses(
    response: &Value,
    event_incomplete: bool,
    state: &mut ResponsesState,
) -> (Vec<ModelEvent>, bool) {
    if let Some(model) = response
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|model| !model.is_empty())
    {
        state.model = model.to_string();
    }
    let usage = responses_usage(response.get("usage"));
    let status = response.get("status").and_then(Value::as_str);
    if status == Some("failed") {
        let error = response.get("error").filter(|error| !error.is_null());
        let error = error.map_or_else(
            || stream_terminal_error("openai-responses response failed"),
            |error| responses_stream_error(Some(error), response),
        );
        return (vec![ModelEvent::Error(error)], true);
    }
    if status == Some("cancelled") {
        return (
            vec![ModelEvent::Error(stream_terminal_error(
                "openai-responses response cancelled",
            ))],
            true,
        );
    }
    let incomplete_reason = response
        .get("incomplete_details")
        .and_then(|details| details.get("reason"))
        .and_then(Value::as_str);
    let incomplete = event_incomplete
        || status == Some("incomplete")
        || response
            .get("incomplete_details")
            .is_some_and(|details| !details.is_null());
    if incomplete {
        match incomplete_reason {
            Some("max_output_tokens") => {}
            Some(reason) => {
                let error = if reason == "content_filter" {
                    stream_content_filtered_error(format!(
                        "openai-responses response incomplete: {reason}"
                    ))
                } else {
                    stream_terminal_error(format!("openai-responses response incomplete: {reason}"))
                };
                return (
                    vec![ModelEvent::Error(error.with_provider_code(reason))],
                    true,
                );
            }
            None => {
                return (
                    vec![ModelEvent::Error(stream_terminal_error(
                        "openai-responses response incomplete without a provider reason",
                    ))],
                    true,
                );
            }
        }
    }

    // Merge the terminal response's output items into the streamed slots so
    // content stays ordered by the block indices already assigned to deltas;
    // items never streamed allocate slots in output order.
    if let Some(output) = response.get("output").and_then(Value::as_array) {
        for (index, item) in output.iter().enumerate() {
            let kind = match item.get("type").and_then(Value::as_str).unwrap_or("") {
                "reasoning" => SlotKind::Thinking,
                "message" => SlotKind::Text,
                "function_call" => SlotKind::Tool,
                _ => continue,
            };
            let key = item
                .get("id")
                .and_then(Value::as_str)
                .filter(|id| state.item_slots.contains_key(*id))
                .map(|id| OutputKey::Item(id.to_string()))
                .unwrap_or(OutputKey::Index(index));
            match kind {
                SlotKind::Thinking => {
                    let text = reasoning_item_text(item);
                    state.set_thinking_silent(key.clone(), &text);
                    state.set_thinking_signature(key, item);
                }
                SlotKind::Text => {
                    let text = message_item_text(item);
                    state.set_text_silent(key, &text);
                }
                SlotKind::Tool => {
                    let call_id = function_call_id(item);
                    let name = item.get("name").and_then(Value::as_str).unwrap_or("");
                    let arguments = item.get("arguments").and_then(Value::as_str).unwrap_or("");
                    state.set_tool_silent(key, call_id, name, arguments);
                }
            }
        }
    }

    let mut content = Vec::new();
    let mut events = Vec::new();
    for slot in &state.slots {
        match slot {
            ResponsesSlot::Thinking(entry) => {
                if !entry.text.is_empty() || has_replay_signature(entry.signature.as_deref()) {
                    let index = content.len();
                    content.push(ContentBlock::Thinking {
                        thinking: entry.text.clone(),
                        signature: entry.signature.clone(),
                    });
                    events.push(ModelEvent::BlockEnd { index });
                }
            }
            ResponsesSlot::Text(entry) => {
                if !entry.text.is_empty() {
                    let index = content.len();
                    content.push(ContentBlock::Text {
                        text: entry.text.clone(),
                    });
                    events.push(ModelEvent::BlockEnd { index });
                }
            }
            ResponsesSlot::Tool(tool) => {
                if tool.call_id.is_empty()
                    && tool.name.is_empty()
                    && tool.arguments.trim().is_empty()
                {
                    continue;
                }
                let stop_reason = if incomplete {
                    Some(&StopReason::MaxTokens)
                } else {
                    None
                };
                let index = content.len();
                content.push(build_tool_call_block(
                    tool.call_id.clone(),
                    tool.name.clone(),
                    &tool.arguments,
                    stop_reason,
                ));
                events.push(ModelEvent::BlockEnd { index });
            }
        }
    }

    let has_tool_call = content
        .iter()
        .any(|block| matches!(block, ContentBlock::ToolCall { .. }));
    let stop_reason = if incomplete {
        // Responses reports truncation via an `incomplete` response status;
        // the harness models a token-budget cutoff as `MaxTokens`, and it wins
        // over tool calls because truncated arguments must not be executed.
        StopReason::MaxTokens
    } else if has_tool_call {
        StopReason::ToolUse
    } else {
        StopReason::EndTurn
    };

    events.push(ModelEvent::Message(Message {
        role: Role::Assistant,
        content,
        stop_reason: Some(stop_reason),
        usage: Some(usage),
        provider: Some(state.provider.clone()),
        model: Some(state.model.clone()),
        provenance: None,
    }));
    (events, true)
}

fn responses_usage(usage: Option<&Value>) -> Usage {
    let Some(usage) = usage.filter(|usage| usage.is_object()) else {
        return Usage::default();
    };
    let details = usage.get("input_tokens_details");
    let cached = details
        .and_then(|details| details.get("cached_tokens"))
        .and_then(Value::as_u64);
    let cache_write = details
        .and_then(|details| details.get("cache_write_tokens"))
        .and_then(Value::as_u64);
    // Responses input_tokens includes cached and cache-write tokens; normalize
    // to the Anthropic-style exclusive convention used by core usage/context
    // math so both are added back without double counting.
    let input_tokens = usage
        .get("input_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0)
        .saturating_sub(cached.unwrap_or(0))
        .saturating_sub(cache_write.unwrap_or(0));
    let output_tokens = usage
        .get("output_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let reasoning_tokens = usage
        .get("output_tokens_details")
        .and_then(|details| details.get("reasoning_tokens"))
        .and_then(Value::as_u64);
    let budget_units = usage.get("budget_units").and_then(Value::as_f64);
    Usage {
        input_tokens,
        output_tokens,
        cache_read_input_tokens: cached,
        cache_creation_input_tokens: cache_write,
        cache_creation_5m_input_tokens: None,
        cache_creation_1h_input_tokens: None,
        budget_units,
        reasoning_tokens,
    }
}

#[cfg(test)]
mod tests {
    use loom_core::ErrorKind;

    use super::*;
    use crate::transport::StreamDecoder;

    #[test]
    fn responses_content_filter_cancelled_failed_and_framing_errors_split_retryability() {
        let mut cf = ResponsesState::new("openai-responses".into(), "gpt-4.1".into());
        let (events, done) = handle_responses_payload(
            r#"{"type":"response.incomplete","response":{"status":"incomplete","incomplete_details":{"reason":"content_filter"},"output":[]}}"#,
            &mut cf,
        );
        assert!(done);
        assert!(matches!(
            events.as_slice(),
            [ModelEvent::Error(e)] if e.kind == ErrorKind::ContentFiltered && !e.retryable
        ));

        let mut cancelled = ResponsesState::new("openai-responses".into(), "gpt-4.1".into());
        let (events, done) = handle_responses_payload(
            r#"{"type":"response.completed","response":{"status":"cancelled","output":[]}}"#,
            &mut cancelled,
        );
        assert!(done);
        assert!(matches!(
            events.as_slice(),
            [ModelEvent::Error(e)] if e.kind == ErrorKind::Upstream && !e.retryable
        ));

        let mut failed = ResponsesState::new("openai-responses".into(), "gpt-4.1".into());
        let (events, done) = handle_responses_payload(
            r#"{"type":"response.failed","response":{"status":"failed","output":[]}}"#,
            &mut failed,
        );
        assert!(done);
        assert!(matches!(
            events.as_slice(),
            [ModelEvent::Error(e)] if e.kind == ErrorKind::Upstream && !e.retryable
        ));

        let mut bad = ResponsesState::new("openai-responses".into(), "gpt-4.1".into());
        let (events, done) = handle_responses_payload("{bad", &mut bad);
        assert!(done);
        assert!(matches!(
            events.as_slice(),
            [ModelEvent::Error(e)] if e.kind == ErrorKind::Upstream && e.retryable
        ));
        assert!(bad.missing_termination().retryable);
    }

    #[test]
    fn response_model_overrides_request_model_in_terminal_message() {
        let mut state = ResponsesState::new("openai-responses".into(), "proxy-alias".into());
        let (events, done) = handle_responses_payload(
            r#"{"type":"response.completed","response":{"model":"gpt-4.1-2025-04-14","status":"completed","output":[{"type":"message","content":[{"type":"output_text","text":"ok"}]}],"usage":{"input_tokens":10,"output_tokens":8,"output_tokens_details":{"reasoning_tokens":5}}}}"#,
            &mut state,
        );
        assert!(done);
        assert!(matches!(
            events.last(),
            Some(ModelEvent::Message(msg))
                if msg.model.as_deref() == Some("gpt-4.1-2025-04-14")
                    && msg.usage.is_some_and(|u| u.reasoning_tokens == Some(5))
        ));
    }
}
