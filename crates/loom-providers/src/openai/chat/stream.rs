use std::collections::BTreeMap;

use loom_core::{ContentBlock, LoomError, Message, ModelEvent, Role, StopReason, Usage};
use serde_json::Value;

use crate::shared::{
    StreamErrorMeta, build_tool_call_block, json_status, provider_error_from_message,
    stream_content_filtered_error, stream_terminal_error, stream_transport_error,
};
use crate::transport::StreamDecoder;

fn is_terminal_event(event: &ModelEvent) -> bool {
    matches!(event, ModelEvent::Message(_) | ModelEvent::Error(_))
}

#[derive(Debug, Default)]
struct OpenAiToolCallState {
    id: String,
    name: String,
    arguments: String,
    pending_args: Vec<String>,
    start_emitted: bool,
}

#[derive(Debug, Clone, Copy)]
enum OpenAiBlockKind {
    Thinking,
    Text,
    Tool,
}

#[derive(Debug, Default)]
pub(crate) struct OpenAiState {
    text: String,
    thinking: String,
    /// Field the provider used for reasoning deltas so the thinking block can
    /// replay its text back in the same field.
    thinking_signature: Option<String>,
    /// Block indices are assigned by first appearance so streamed deltas line
    /// up with the blocks emitted in the final `Message`; `blocks` records the
    /// kind occupying each assigned index so final content follows that order.
    blocks: Vec<OpenAiBlockKind>,
    thinking_block: Option<usize>,
    text_block: Option<usize>,
    /// Tool calls are keyed by their assigned block index. Correlation maps
    /// provider indices/ids/array positions to that block so compatible
    /// providers omitting or duplicating indices still keep parallel calls
    /// separate.
    tool_calls: BTreeMap<usize, OpenAiToolCallState>,
    tool_call_by_id: BTreeMap<String, usize>,
    tool_call_by_index: BTreeMap<usize, Vec<usize>>,
    tool_call_by_position: BTreeMap<usize, usize>,
    stop_reason: Option<StopReason>,
    input_tokens: u64,
    raw_prompt_tokens: Option<u64>,
    output_tokens: u64,
    cache_read_input_tokens: Option<u64>,
    cache_creation_input_tokens: Option<u64>,
    reasoning_tokens: Option<u64>,
    budget_units: Option<f64>,
    provider: String,
    model: String,
    require_finish_reason: bool,
    preferred_reasoning_field: Option<String>,
}

impl StreamDecoder for OpenAiState {
    fn handle_payload(&mut self, payload: &str) -> (Vec<ModelEvent>, bool) {
        let events = handle_openai_payload(payload, self);
        let done = events.iter().any(is_terminal_event);
        (events, done)
    }

    fn missing_termination(&self) -> LoomError {
        stream_transport_error("openai stream ended before [DONE]")
    }
}

impl OpenAiState {
    pub(crate) fn new(
        provider: String,
        model: String,
        require_finish_reason: bool,
        preferred_reasoning_field: Option<String>,
    ) -> Self {
        Self {
            provider,
            model,
            require_finish_reason,
            preferred_reasoning_field,
            ..Default::default()
        }
    }

    fn thinking_block(&mut self) -> usize {
        if let Some(index) = self.thinking_block {
            index
        } else {
            let index = self.blocks.len();
            self.thinking_block = Some(index);
            self.blocks.push(OpenAiBlockKind::Thinking);
            index
        }
    }

    fn text_block(&mut self) -> usize {
        if let Some(index) = self.text_block {
            index
        } else {
            let index = self.blocks.len();
            self.text_block = Some(index);
            self.blocks.push(OpenAiBlockKind::Text);
            index
        }
    }

    fn allocate_tool_call(&mut self, provider_index: Option<usize>, position: usize) -> usize {
        let index = self.blocks.len();
        self.blocks.push(OpenAiBlockKind::Tool);
        self.tool_calls
            .insert(index, OpenAiToolCallState::default());
        if let Some(provider_index) = provider_index {
            self.tool_call_by_index
                .entry(provider_index)
                .or_default()
                .push(index);
        }
        self.tool_call_by_position.insert(position, index);
        index
    }

    fn resolve_tool_call(
        &mut self,
        position: usize,
        provider_index: Option<usize>,
        occurrence: usize,
        id: Option<&str>,
    ) -> usize {
        let block = if let Some(id) = id {
            if let Some(&block) = self.tool_call_by_id.get(id) {
                block
            } else if let Some(provider_index) = provider_index {
                let reusable = self
                    .tool_call_by_index
                    .get(&provider_index)
                    .and_then(|calls| {
                        calls.iter().copied().find(|block| {
                            self.tool_calls
                                .get(block)
                                .is_some_and(|call| call.id.is_empty())
                        })
                    });
                reusable.unwrap_or_else(|| self.allocate_tool_call(Some(provider_index), position))
            } else if let Some(&block) = self.tool_call_by_position.get(&position) {
                if self
                    .tool_calls
                    .get(&block)
                    .is_some_and(|call| call.id.is_empty())
                {
                    block
                } else {
                    self.allocate_tool_call(None, position)
                }
            } else {
                self.allocate_tool_call(None, position)
            }
        } else if let Some(provider_index) = provider_index {
            let existing = self
                .tool_call_by_index
                .get(&provider_index)
                .and_then(|calls| calls.get(occurrence).copied());
            existing.unwrap_or_else(|| self.allocate_tool_call(Some(provider_index), position))
        } else if let Some(&block) = self.tool_call_by_position.get(&position) {
            block
        } else {
            self.allocate_tool_call(None, position)
        };
        if let Some(id) = id {
            self.tool_call_by_id.insert(id.to_string(), block);
        }
        if let Some(provider_index) = provider_index {
            let calls = self.tool_call_by_index.entry(provider_index).or_default();
            if !calls.contains(&block) {
                calls.push(block);
            }
        }
        self.tool_call_by_position.insert(position, block);
        block
    }

    fn usage(&self) -> Usage {
        // Without a reported `prompt_tokens` denominator we cannot normalize
        // OpenAI's inclusive cache counts into exclusive `input_tokens`; omit
        // cache fields rather than emitting a bogus 100% cache hit ratio.
        let (cache_read_input_tokens, cache_creation_input_tokens) =
            if self.raw_prompt_tokens.is_some() {
                (
                    self.cache_read_input_tokens,
                    self.cache_creation_input_tokens,
                )
            } else {
                (None, None)
            };
        Usage {
            input_tokens: self.input_tokens,
            output_tokens: self.output_tokens,
            cache_read_input_tokens,
            cache_creation_input_tokens,
            cache_creation_5m_input_tokens: None,
            cache_creation_1h_input_tokens: None,
            budget_units: self.budget_units,
            reasoning_tokens: self.reasoning_tokens,
        }
    }

    fn finalize(&self) -> Vec<ModelEvent> {
        let mut content = Vec::new();
        let mut block_ends = Vec::new();
        for (block_index, kind) in self.blocks.iter().enumerate() {
            match *kind {
                OpenAiBlockKind::Thinking => {
                    if self.thinking.is_empty() {
                        continue;
                    }
                    let index = content.len();
                    content.push(ContentBlock::Thinking {
                        thinking: self.thinking.clone(),
                        signature: self.thinking_signature.clone(),
                    });
                    block_ends.push(ModelEvent::BlockEnd { index });
                }
                OpenAiBlockKind::Text => {
                    if self.text.is_empty() {
                        continue;
                    }
                    let index = content.len();
                    content.push(ContentBlock::Text {
                        text: self.text.clone(),
                    });
                    block_ends.push(ModelEvent::BlockEnd { index });
                }
                OpenAiBlockKind::Tool => {
                    let Some(tool_call) = self.tool_calls.get(&block_index) else {
                        continue;
                    };
                    let index = content.len();
                    content.push(build_tool_call_block(
                        tool_call.id.clone(),
                        tool_call.name.clone(),
                        &tool_call.arguments,
                        self.stop_reason.as_ref(),
                    ));
                    block_ends.push(ModelEvent::BlockEnd { index });
                }
            }
        }
        let stop_reason = match self.stop_reason.clone() {
            Some(stop_reason) => stop_reason,
            None if !self.require_finish_reason => {
                if self.tool_calls.is_empty() {
                    StopReason::EndTurn
                } else {
                    StopReason::ToolUse
                }
            }
            None => {
                return vec![ModelEvent::Error(stream_terminal_error(
                    "openai stream ended without a finish_reason",
                ))];
            }
        };
        block_ends.push(ModelEvent::Message(Message {
            role: Role::Assistant,
            content,
            stop_reason: Some(stop_reason),
            usage: Some(self.usage()),
            provider: Some(self.provider.clone()),
            model: Some(self.model.clone()),
            provenance: None,
        }));
        block_ends
    }
}

fn map_openai_finish_reason(reason: &str) -> Result<StopReason, String> {
    match reason {
        "stop" | "end" => Ok(StopReason::EndTurn),
        "tool_calls" | "function_call" => Ok(StopReason::ToolUse),
        "length" => Ok(StopReason::MaxTokens),
        // `content_filter`, `network_error`, and unknown values are provider
        // failure stop reasons, never successful replies.
        _ => Err(reason.to_string()),
    }
}

fn handle_openai_payload(payload: &str, state: &mut OpenAiState) -> Vec<ModelEvent> {
    if payload.trim() == "[DONE]" {
        return state.finalize();
    }

    let value: Value = match serde_json::from_str(payload) {
        Ok(value) => value,
        Err(error) => {
            return vec![ModelEvent::Error(stream_transport_error(format!(
                "openai stream invalid JSON: {error}"
            )))];
        }
    };

    if let Some(error) = value.get("error").filter(|error| !error.is_null()) {
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| error.as_str().map(str::to_string))
            .unwrap_or_else(|| error.to_string());
        let code = error.get("code").and_then(|code| match code {
            Value::String(code) if !code.is_empty() => Some(code.clone()),
            Value::Number(code) => Some(code.to_string()),
            _ => None,
        });
        let error_type = error
            .get("type")
            .and_then(Value::as_str)
            .filter(|kind| !kind.is_empty());
        let status = json_status(Some(error)).or_else(|| json_status(Some(&value)));
        return vec![ModelEvent::Error(provider_error_from_message(
            format!("openai stream error: {message}"),
            StreamErrorMeta {
                code: code.as_deref(),
                error_type,
                status,
            },
        ))];
    }

    if let Some(model) = value
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|model| !model.is_empty())
    {
        state.model = model.to_string();
    }

    if let Some(usage) = value.get("usage").filter(|usage| usage.is_object()) {
        let prompt_details = usage.get("prompt_tokens_details");
        let cached = prompt_details
            .and_then(|details| details.get("cached_tokens"))
            .and_then(Value::as_u64)
            .or_else(|| usage.get("prompt_cache_hit_tokens").and_then(Value::as_u64))
            .or_else(|| usage.get("cached_tokens").and_then(Value::as_u64));
        let cache_write = prompt_details
            .and_then(|details| details.get("cache_write_tokens"))
            .and_then(Value::as_u64);
        if let Some(cached) = cached {
            state.cache_read_input_tokens =
                Some(state.cache_read_input_tokens.unwrap_or(0).max(cached));
        }
        if let Some(cache_write) = cache_write {
            state.cache_creation_input_tokens = Some(
                state
                    .cache_creation_input_tokens
                    .unwrap_or(0)
                    .max(cache_write),
            );
        }
        if let Some(prompt_tokens) = usage.get("prompt_tokens").and_then(Value::as_u64) {
            state.raw_prompt_tokens = Some(state.raw_prompt_tokens.unwrap_or(0).max(prompt_tokens));
        }
        if let Some(prompt_tokens) = state.raw_prompt_tokens {
            // OpenAI's prompt_tokens includes cached and cache-write tokens;
            // normalize to the Anthropic-style exclusive convention so context
            // and cost math add both back without double counting. Recompute
            // from stored fields so split chunks do not double count.
            state.input_tokens = prompt_tokens
                .saturating_sub(state.cache_read_input_tokens.unwrap_or(0))
                .saturating_sub(state.cache_creation_input_tokens.unwrap_or(0));
        }
        if let Some(value) = usage.get("completion_tokens").and_then(Value::as_u64) {
            state.output_tokens = state.output_tokens.max(value);
        }
        if let Some(reasoning) = usage
            .get("completion_tokens_details")
            .and_then(|details| details.get("reasoning_tokens"))
            .and_then(Value::as_u64)
        {
            state.reasoning_tokens = Some(reasoning);
        }
        if let Some(units) = usage.get("budget_units").and_then(Value::as_f64) {
            state.budget_units = Some(units);
        }
    }

    let mut events = Vec::new();
    if let Some(choices) = value.get("choices").and_then(Value::as_array) {
        for choice in choices {
            if let Some(delta) = choice.get("delta").filter(|delta| delta.is_object()) {
                // Compatible providers disagree on the reasoning field name;
                // prefer any configured `reasoning_field` and otherwise check
                // the common aliases in order.
                let reasoning = state
                    .preferred_reasoning_field
                    .as_deref()
                    .filter(|field| !field.trim().is_empty())
                    .into_iter()
                    .chain(["reasoning_content", "reasoning", "reasoning_text"])
                    .find_map(|field| {
                        delta
                            .get(field)
                            .and_then(Value::as_str)
                            .filter(|value| !value.is_empty())
                            .map(|value| (field.to_string(), value))
                    });
                if let Some((field, reasoning)) = reasoning {
                    let index = state.thinking_block();
                    if state.thinking_signature.is_none() {
                        state.thinking_signature = Some(field);
                    }
                    state.thinking.push_str(reasoning);
                    events.push(ModelEvent::ThinkingDelta {
                        index,
                        delta: reasoning.to_string(),
                    });
                }
                if let Some(content) = delta.get("content").and_then(Value::as_str)
                    && !content.is_empty()
                {
                    let index = state.text_block();
                    state.text.push_str(content);
                    events.push(ModelEvent::TextDelta {
                        index,
                        delta: content.to_string(),
                    });
                }
                if let Some(tool_calls) = delta.get("tool_calls").and_then(Value::as_array) {
                    let mut index_occurrences: BTreeMap<usize, usize> = BTreeMap::new();
                    for (position, tool_call) in tool_calls.iter().enumerate() {
                        let provider_index = tool_call
                            .get("index")
                            .and_then(Value::as_u64)
                            .map(|index| index as usize);
                        let occurrence = if let Some(provider_index) = provider_index {
                            let count = index_occurrences.entry(provider_index).or_insert(0);
                            let occurrence = *count;
                            *count += 1;
                            occurrence
                        } else {
                            position
                        };
                        let id = tool_call
                            .get("id")
                            .and_then(Value::as_str)
                            .filter(|id| !id.is_empty());
                        let function = tool_call.get("function");
                        let name = function
                            .and_then(|function| function.get("name"))
                            .and_then(Value::as_str)
                            .filter(|name| !name.is_empty());
                        let arguments = function
                            .and_then(|function| function.get("arguments"))
                            .and_then(Value::as_str);
                        let block_index =
                            state.resolve_tool_call(position, provider_index, occurrence, id);
                        let entry = state
                            .tool_calls
                            .get_mut(&block_index)
                            .expect("resolved tool call exists");
                        if let Some(id) = id {
                            entry.id = id.to_string();
                        }
                        if let Some(name) = name {
                            entry.name = name.to_string();
                        }
                        if !entry.start_emitted && !entry.id.is_empty() && !entry.name.is_empty() {
                            entry.start_emitted = true;
                            events.push(ModelEvent::ToolCallStart {
                                index: block_index,
                                id: entry.id.clone(),
                                name: entry.name.clone(),
                            });
                            for pending in entry.pending_args.drain(..) {
                                events.push(ModelEvent::ToolCallArgsDelta {
                                    index: block_index,
                                    delta: pending,
                                });
                            }
                        }
                        if let Some(arguments) = arguments
                            && !arguments.is_empty()
                        {
                            entry.arguments.push_str(arguments);
                            if entry.start_emitted {
                                events.push(ModelEvent::ToolCallArgsDelta {
                                    index: block_index,
                                    delta: arguments.to_string(),
                                });
                            } else {
                                entry.pending_args.push(arguments.to_string());
                            }
                        }
                    }
                }
            }
            if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
                match map_openai_finish_reason(reason) {
                    Ok(stop_reason) => state.stop_reason = Some(stop_reason),
                    Err(reason) => {
                        let error = if reason == "content_filter" {
                            stream_content_filtered_error(format!(
                                "openai stream finish_reason: {reason}"
                            ))
                        } else {
                            stream_terminal_error(format!("openai stream finish_reason: {reason}"))
                        };
                        events.push(ModelEvent::Error(error.with_provider_code(reason)));
                        return events;
                    }
                }
            }
        }
    }

    events
}

#[cfg(test)]
mod tests {
    use loom_core::ErrorKind;

    use super::*;

    #[test]
    fn finish_reasons_and_framing_errors_split_retryability() {
        let mut cf = OpenAiState::new("openai".into(), "gpt-4o".into(), true, None);
        let events = handle_openai_payload(
            r#"{"choices":[{"delta":{},"finish_reason":"content_filter"}]}"#,
            &mut cf,
        );
        assert!(matches!(
            events.as_slice(),
            [ModelEvent::Error(e)] if e.kind == ErrorKind::ContentFiltered && !e.retryable
        ));

        let mut bad = OpenAiState::new("openai".into(), "gpt-4o".into(), true, None);
        let events = handle_openai_payload("{bad", &mut bad);
        assert!(matches!(
            events.as_slice(),
            [ModelEvent::Error(e)] if e.kind == ErrorKind::Upstream && e.retryable
        ));
        assert!(bad.missing_termination().retryable);

        let mut unknown = OpenAiState::new("openai".into(), "gpt-4o".into(), true, None);
        let events = handle_openai_payload(
            r#"{"choices":[{"delta":{},"finish_reason":"future_reason"}]}"#,
            &mut unknown,
        );
        assert!(matches!(
            events.as_slice(),
            [ModelEvent::Error(e)] if e.kind == ErrorKind::Upstream && !e.retryable
        ));
    }

    #[test]
    fn chunk_model_and_split_cache_usage_are_normalized() {
        let mut state = OpenAiState::new("openai".into(), "proxy-alias".into(), true, None);
        let _ = handle_openai_payload(
            r#"{"model":"gpt-4.1-2025-04-14","choices":[{"delta":{"content":"hi"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1000}}"#,
            &mut state,
        );
        let _ = handle_openai_payload(
            r#"{"usage":{"prompt_tokens_details":{"cached_tokens":700,"cache_write_tokens":100},"completion_tokens":50,"completion_tokens_details":{"reasoning_tokens":17}}}"#,
            &mut state,
        );
        let events = handle_openai_payload("[DONE]", &mut state);
        let Some(ModelEvent::Message(msg)) = events.last() else {
            panic!("expected terminal message");
        };
        assert_eq!(msg.model.as_deref(), Some("gpt-4.1-2025-04-14"));
        let usage = msg.usage.expect("usage");
        assert_eq!(usage.input_tokens, 200);
        assert_eq!(usage.cache_read_input_tokens, Some(700));
        assert_eq!(usage.cache_creation_input_tokens, Some(100));
        assert_eq!(usage.prompt_tokens(), 1000);
        assert_eq!(usage.output_tokens, 50);
        assert_eq!(usage.reasoning_tokens, Some(17));
    }

    #[test]
    fn split_usage_chunks_use_max_and_omit_cache_without_prompt_tokens() {
        let mut state = OpenAiState::new("openai".into(), "gpt-4.1".into(), true, None);
        let _ = handle_openai_payload(
            r#"{"choices":[{"delta":{"content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1000,"prompt_tokens_details":{"cached_tokens":700,"cache_write_tokens":150},"completion_tokens":42}}"#,
            &mut state,
        );
        // Trailing chunk with smaller/zero counts must not overwrite maxima.
        let _ = handle_openai_payload(
            r#"{"usage":{"prompt_tokens":800,"prompt_tokens_details":{"cached_tokens":200,"cache_write_tokens":10},"completion_tokens":5}}"#,
            &mut state,
        );
        let events = handle_openai_payload("[DONE]", &mut state);
        let Some(ModelEvent::Message(msg)) = events.last() else {
            panic!("expected terminal message");
        };
        let usage = msg.usage.expect("usage");
        assert_eq!(usage.cache_read_input_tokens, Some(700));
        assert_eq!(usage.cache_creation_input_tokens, Some(150));
        assert_eq!(usage.input_tokens, 150);
        assert_eq!(usage.output_tokens, 42);

        // Missing prompt_tokens must not emit cache counts (would look like 100% hit).
        let mut no_denom = OpenAiState::new("openai".into(), "gpt-4.1".into(), true, None);
        let _ = handle_openai_payload(
            r#"{"choices":[{"delta":{"content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens_details":{"cached_tokens":500,"cache_write_tokens":50},"completion_tokens":12}}"#,
            &mut no_denom,
        );
        let events = handle_openai_payload("[DONE]", &mut no_denom);
        let Some(ModelEvent::Message(msg)) = events.last() else {
            panic!("expected terminal message");
        };
        let usage = msg.usage.expect("usage");
        assert_eq!(usage.input_tokens, 0);
        assert_eq!(usage.cache_read_input_tokens, None);
        assert_eq!(usage.cache_creation_input_tokens, None);
        assert_eq!(usage.prompt_tokens(), 0);
        assert_eq!(usage.output_tokens, 12);
    }
}
