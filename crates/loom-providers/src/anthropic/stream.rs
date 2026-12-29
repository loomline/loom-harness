use std::collections::BTreeMap;

use loom_core::{
    ContentBlock, ErrorPhase, LoomError, Message, ModelEvent, Role, StopReason, Usage,
};
use serde_json::{Value, json};

use super::REDACTED_THINKING_TEXT;
use crate::shared::{
    StreamErrorMeta, build_tool_call_block, json_status, provider_error_from_message,
    stream_content_filtered_error, stream_terminal_error, stream_transport_error,
};
use crate::transport::StreamDecoder;

#[derive(Debug, Default)]
struct AnthropicUsageState {
    input_tokens: u64,
    output_tokens: u64,
    cache_read_input_tokens: Option<u64>,
    cache_creation_input_tokens: Option<u64>,
    cache_creation_5m_input_tokens: Option<u64>,
    cache_creation_1h_input_tokens: Option<u64>,
    budget_units: Option<f64>,
}

impl AnthropicUsageState {
    fn apply(&mut self, usage: &Value) {
        if let Some(value) = usage.get("input_tokens").and_then(Value::as_u64) {
            self.input_tokens = self.input_tokens.max(value);
        }
        if let Some(value) = usage.get("output_tokens").and_then(Value::as_u64) {
            self.output_tokens = self.output_tokens.max(value);
        }
        if let Some(value) = usage.get("cache_read_input_tokens").and_then(Value::as_u64) {
            self.cache_read_input_tokens =
                Some(self.cache_read_input_tokens.unwrap_or(0).max(value));
        }
        if let Some(value) = usage
            .get("cache_creation_input_tokens")
            .and_then(Value::as_u64)
        {
            self.cache_creation_input_tokens =
                Some(self.cache_creation_input_tokens.unwrap_or(0).max(value));
        }
        if let Some(creation) = usage
            .get("cache_creation")
            .filter(|value| value.is_object())
        {
            if let Some(value) = creation
                .get("ephemeral_5m_input_tokens")
                .and_then(Value::as_u64)
            {
                self.cache_creation_5m_input_tokens =
                    Some(self.cache_creation_5m_input_tokens.unwrap_or(0).max(value));
            }
            if let Some(value) = creation
                .get("ephemeral_1h_input_tokens")
                .and_then(Value::as_u64)
            {
                self.cache_creation_1h_input_tokens =
                    Some(self.cache_creation_1h_input_tokens.unwrap_or(0).max(value));
            }
        }
        if let Some(value) = usage.get("budget_units").and_then(Value::as_f64) {
            self.budget_units = Some(
                self.budget_units
                    .map_or(value, |current| current.max(value)),
            );
        }
    }

    fn finish(&self) -> Usage {
        let cache_creation_input_tokens = self.cache_creation_input_tokens.or_else(|| {
            if self.cache_creation_5m_input_tokens.is_some()
                || self.cache_creation_1h_input_tokens.is_some()
            {
                Some(
                    self.cache_creation_5m_input_tokens
                        .unwrap_or(0)
                        .saturating_add(self.cache_creation_1h_input_tokens.unwrap_or(0)),
                )
            } else {
                None
            }
        });
        Usage {
            input_tokens: self.input_tokens,
            output_tokens: self.output_tokens,
            cache_read_input_tokens: self.cache_read_input_tokens,
            cache_creation_input_tokens,
            cache_creation_5m_input_tokens: self.cache_creation_5m_input_tokens,
            cache_creation_1h_input_tokens: self.cache_creation_1h_input_tokens,
            budget_units: self.budget_units,
            reasoning_tokens: None,
        }
    }
}

#[derive(Debug)]
enum AnthropicBlockState {
    Text {
        text: String,
    },
    Thinking {
        thinking: String,
        signature: String,
    },
    ToolUse {
        id: String,
        name: String,
        json: String,
        /// Non-null `input` supplied on `content_block_start`; used when no
        /// `input_json_delta` fragments follow.
        initial: Option<Value>,
    },
}

#[derive(Debug, Default)]
pub(super) struct AnthropicState {
    /// Dense content blocks in final message order.
    blocks: Vec<AnthropicBlockState>,
    /// Provider content-block indices mapped to dense content indices.
    provider_indices: BTreeMap<usize, usize>,
    usage: AnthropicUsageState,
    stop_reason: Option<StopReason>,
    emitted_content: bool,
    pub(super) provider: String,
    pub(super) model: String,
}

impl StreamDecoder for AnthropicState {
    fn handle_payload(&mut self, payload: &str) -> (Vec<ModelEvent>, bool) {
        handle_anthropic_payload(payload, self)
    }

    fn missing_termination(&self) -> LoomError {
        stream_transport_error("anthropic stream ended before message_stop")
    }
}

impl AnthropicState {
    pub(super) fn new(provider: String, model: String) -> Self {
        Self {
            provider,
            model,
            ..Default::default()
        }
    }

    fn event_index(value: &Value) -> usize {
        value.get("index").and_then(Value::as_u64).unwrap_or(0) as usize
    }

    fn dense_index(&self, provider_index: usize) -> Option<usize> {
        self.provider_indices.get(&provider_index).copied()
    }

    /// Register a supported block and return its dense content index. Dropped
    /// block types never take an index, so stream indices stay aligned with
    /// the terminal message content.
    fn insert_block(&mut self, provider_index: usize, block: AnthropicBlockState) -> usize {
        if let Some(&dense) = self.provider_indices.get(&provider_index) {
            self.blocks[dense] = block;
            return dense;
        }
        let dense = self.blocks.len();
        self.blocks.push(block);
        self.provider_indices.insert(provider_index, dense);
        dense
    }
}

fn map_anthropic_stop_reason(reason: &str) -> Result<StopReason, String> {
    match reason {
        "end_turn" => Ok(StopReason::EndTurn),
        "tool_use" => Ok(StopReason::ToolUse),
        "max_tokens" => Ok(StopReason::MaxTokens),
        "stop_sequence" => Ok(StopReason::StopSequence),
        // A paused turn is a recoverable stop the caller can continue.
        "pause_turn" => Ok(StopReason::EndTurn),
        // `refusal`, `sensitive`, and future unknown reasons are terminal
        // provider errors, never successful empty replies.
        _ => Err(reason.to_string()),
    }
}

fn handle_anthropic_payload(payload: &str, state: &mut AnthropicState) -> (Vec<ModelEvent>, bool) {
    let value: Value = match serde_json::from_str(payload) {
        Ok(value) => value,
        Err(error) => {
            return (
                vec![ModelEvent::Error(stream_transport_error(format!(
                    "anthropic stream invalid JSON: {error}"
                )))],
                true,
            );
        }
    };

    let event_type = value.get("type").and_then(Value::as_str).unwrap_or("");
    let mut events = Vec::new();

    match event_type {
        "message_start" => {
            if let Some(message) = value.get("message") {
                if let Some(model) = message
                    .get("model")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|model| !model.is_empty())
                {
                    state.model = model.to_string();
                }
                if let Some(usage) = message.get("usage") {
                    state.usage.apply(usage);
                }
            }
        }
        "content_block_start" => {
            let index = AnthropicState::event_index(&value);
            let Some(block) = value.get("content_block") else {
                return (events, false);
            };
            let block_type = block.get("type").and_then(Value::as_str).unwrap_or("");
            match block_type {
                "text" => {
                    let text = block
                        .get("text")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let dense =
                        state.insert_block(index, AnthropicBlockState::Text { text: text.clone() });
                    if !text.is_empty() {
                        state.emitted_content = true;
                        events.push(ModelEvent::TextDelta {
                            index: dense,
                            delta: text,
                        });
                    }
                }
                "thinking" => {
                    let thinking = block
                        .get("thinking")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let signature = block
                        .get("signature")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let dense = state.insert_block(
                        index,
                        AnthropicBlockState::Thinking {
                            thinking: thinking.clone(),
                            signature,
                        },
                    );
                    if !thinking.is_empty() {
                        state.emitted_content = true;
                        events.push(ModelEvent::ThinkingDelta {
                            index: dense,
                            delta: thinking,
                        });
                    }
                }
                "redacted_thinking" => {
                    let data = block
                        .get("data")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    if !data.is_empty() {
                        state.insert_block(
                            index,
                            AnthropicBlockState::Thinking {
                                thinking: REDACTED_THINKING_TEXT.to_string(),
                                signature: data,
                            },
                        );
                    }
                }
                "tool_use" => {
                    let id = block
                        .get("id")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let name = block
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let initial = block.get("input").filter(|input| !input.is_null()).cloned();
                    let dense = state.insert_block(
                        index,
                        AnthropicBlockState::ToolUse {
                            id: id.clone(),
                            name: name.clone(),
                            json: String::new(),
                            initial,
                        },
                    );
                    state.emitted_content = true;
                    events.push(ModelEvent::ToolCallStart {
                        index: dense,
                        id,
                        name,
                    });
                }
                _ => {}
            }
        }
        "content_block_delta" => {
            let index = AnthropicState::event_index(&value);
            let Some(delta) = value.get("delta") else {
                return (events, false);
            };
            let delta_type = delta.get("type").and_then(Value::as_str).unwrap_or("");
            let Some(dense) = state.dense_index(index) else {
                return (events, false);
            };
            match delta_type {
                "text_delta" => {
                    let text = delta.get("text").and_then(Value::as_str).unwrap_or("");
                    if let Some(AnthropicBlockState::Text { text: acc }) =
                        state.blocks.get_mut(dense)
                    {
                        acc.push_str(text);
                        if !text.is_empty() {
                            state.emitted_content = true;
                            events.push(ModelEvent::TextDelta {
                                index: dense,
                                delta: text.to_string(),
                            });
                        }
                    }
                }
                "thinking_delta" => {
                    let thinking = delta.get("thinking").and_then(Value::as_str).unwrap_or("");
                    if let Some(AnthropicBlockState::Thinking { thinking: acc, .. }) =
                        state.blocks.get_mut(dense)
                    {
                        acc.push_str(thinking);
                        if !thinking.is_empty() {
                            state.emitted_content = true;
                            events.push(ModelEvent::ThinkingDelta {
                                index: dense,
                                delta: thinking.to_string(),
                            });
                        }
                    }
                }
                "signature_delta" => {
                    let signature = delta.get("signature").and_then(Value::as_str).unwrap_or("");
                    if let Some(AnthropicBlockState::Thinking { signature: acc, .. }) =
                        state.blocks.get_mut(dense)
                    {
                        acc.push_str(signature);
                        if !signature.is_empty() {
                            state.emitted_content = true;
                            events.push(ModelEvent::SignatureDelta {
                                index: dense,
                                delta: signature.to_string(),
                            });
                        }
                    }
                }
                "input_json_delta" => {
                    let partial = delta
                        .get("partial_json")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if let Some(AnthropicBlockState::ToolUse { json: acc, .. }) =
                        state.blocks.get_mut(dense)
                    {
                        acc.push_str(partial);
                        if !partial.is_empty() {
                            state.emitted_content = true;
                            events.push(ModelEvent::ToolCallArgsDelta {
                                index: dense,
                                delta: partial.to_string(),
                            });
                        }
                    }
                }
                _ => {}
            }
        }
        "content_block_stop" => {
            let index = AnthropicState::event_index(&value);
            if let Some(dense) = state.dense_index(index) {
                events.push(ModelEvent::BlockEnd { index: dense });
            }
        }
        "message_delta" => {
            if let Some(stop_reason) = value
                .get("delta")
                .and_then(|delta| delta.get("stop_reason"))
                .and_then(Value::as_str)
            {
                if stop_reason == "model_context_window_exceeded" {
                    if state.emitted_content {
                        state.stop_reason = Some(StopReason::MaxTokens);
                    } else {
                        events.push(ModelEvent::Error(
                            LoomError::context_overflow("anthropic stream exceeded context window")
                                .with_phase(ErrorPhase::Stream)
                                .with_provider_code("model_context_window_exceeded"),
                        ));
                        return (events, true);
                    }
                } else {
                    match map_anthropic_stop_reason(stop_reason) {
                        Ok(mapped) => state.stop_reason = Some(mapped),
                        Err(reason) => {
                            let error = if matches!(reason.as_str(), "refusal" | "sensitive") {
                                stream_content_filtered_error(format!(
                                    "anthropic stream stop_reason: {reason}"
                                ))
                            } else {
                                stream_terminal_error(format!(
                                    "anthropic stream stop_reason: {reason}"
                                ))
                            };
                            events.push(ModelEvent::Error(error.with_provider_code(reason)));
                            return (events, true);
                        }
                    }
                }
            }
            if let Some(usage) = value.get("usage") {
                state.usage.apply(usage);
            }
        }
        "message_stop" => {
            let Some(stop_reason) = state.stop_reason.clone() else {
                events.push(ModelEvent::Error(stream_terminal_error(
                    "anthropic stream ended without a stop_reason",
                )));
                return (events, true);
            };
            let mut content = Vec::new();
            for block in &state.blocks {
                match block {
                    AnthropicBlockState::Text { text } => {
                        content.push(ContentBlock::Text { text: text.clone() })
                    }
                    AnthropicBlockState::Thinking {
                        thinking,
                        signature,
                    } => content.push(ContentBlock::Thinking {
                        thinking: thinking.clone(),
                        signature: if signature.is_empty() {
                            None
                        } else {
                            Some(signature.clone())
                        },
                    }),
                    AnthropicBlockState::ToolUse {
                        id,
                        name,
                        json,
                        initial,
                    } => {
                        let block = if json.trim().is_empty() {
                            ContentBlock::tool_call(
                                id.clone(),
                                name.clone(),
                                initial.clone().unwrap_or_else(|| json!({})),
                            )
                        } else {
                            build_tool_call_block(
                                id.clone(),
                                name.clone(),
                                json,
                                state.stop_reason.as_ref(),
                            )
                        };
                        content.push(block);
                    }
                }
            }
            events.push(ModelEvent::Message(Message {
                role: Role::Assistant,
                content,
                stop_reason: Some(stop_reason),
                usage: Some(state.usage.finish()),
                provider: Some(state.provider.clone()),
                model: Some(state.model.clone()),
                provenance: None,
            }));
            return (events, true);
        }
        "error" => {
            let error = value.get("error");
            let error_type = error
                .and_then(|error| error.get("type"))
                .and_then(Value::as_str)
                .filter(|kind| !kind.is_empty() && *kind != "unknown");
            let error_code = error
                .and_then(|error| error.get("code"))
                .and_then(Value::as_str)
                .filter(|code| !code.is_empty());
            let message = error
                .and_then(|error| error.get("message"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let status = json_status(error).or_else(|| json_status(Some(&value)));
            let meta = StreamErrorMeta {
                code: error_code,
                error_type,
                status,
            };
            let label = error_type.unwrap_or("unknown");
            events.push(ModelEvent::Error(provider_error_from_message(
                format!("anthropic stream error ({label}): {message}"),
                meta,
            )));
            return (events, true);
        }
        _ => {}
    }

    (events, false)
}

#[cfg(test)]
mod tests {
    use loom_core::ErrorKind;

    use super::*;

    #[test]
    fn model_context_window_exceeded_splits_zero_content_and_post_content() {
        let mut zero_state = AnthropicState::new("anthropic".into(), "claude".into());
        let (events, done) = handle_anthropic_payload(
            r#"{"type":"message_delta","delta":{"stop_reason":"model_context_window_exceeded"},"usage":{"output_tokens":0}}"#,
            &mut zero_state,
        );
        assert!(done);
        assert!(matches!(
            events.as_slice(),
            [ModelEvent::Error(e)] if e.kind == ErrorKind::ContextOverflow && !e.retryable
        ));

        let mut post_state = AnthropicState::new("anthropic".into(), "claude".into());
        let _ = handle_anthropic_payload(
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":"partial"}}"#,
            &mut post_state,
        );
        let (_, done) = handle_anthropic_payload(
            r#"{"type":"message_delta","delta":{"stop_reason":"model_context_window_exceeded"},"usage":{"output_tokens":3}}"#,
            &mut post_state,
        );
        assert!(!done);
        let (events, done) =
            handle_anthropic_payload(r#"{"type":"message_stop"}"#, &mut post_state);
        assert!(done);
        assert!(matches!(
            events.as_slice(),
            [ModelEvent::Message(msg)] if msg.stop_reason == Some(StopReason::MaxTokens)
        ));
    }

    #[test]
    fn stream_stop_reasons_and_framing_errors_split_retryability() {
        for reason in ["refusal", "sensitive"] {
            let mut state = AnthropicState::new("anthropic".into(), "claude".into());
            let (events, done) = handle_anthropic_payload(
                &format!(r#"{{"type":"message_delta","delta":{{"stop_reason":"{reason}"}}}}"#),
                &mut state,
            );
            assert!(done);
            assert!(matches!(
                events.as_slice(),
                [ModelEvent::Error(e)] if e.kind == ErrorKind::ContentFiltered && !e.retryable
            ));
        }

        let mut state = AnthropicState::new("anthropic".into(), "claude".into());
        let (events, done) = handle_anthropic_payload("{bad json", &mut state);
        assert!(done);
        assert!(matches!(
            events.as_slice(),
            [ModelEvent::Error(e)] if e.kind == ErrorKind::Upstream && e.retryable
        ));
        assert!(state.missing_termination().retryable);

        let mut unknown = AnthropicState::new("anthropic".into(), "claude".into());
        let (events, done) = handle_anthropic_payload(
            r#"{"type":"message_delta","delta":{"stop_reason":"future_reason"}}"#,
            &mut unknown,
        );
        assert!(done);
        assert!(matches!(
            events.as_slice(),
            [ModelEvent::Error(e)] if e.kind == ErrorKind::Upstream && !e.retryable
        ));
    }

    #[test]
    fn empty_deltas_preceding_context_window_exceeded_emit_no_content_events() {
        let mut text_state = AnthropicState::new("anthropic".into(), "claude".into());
        let _ = handle_anthropic_payload(
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
            &mut text_state,
        );
        let (delta_events, done) = handle_anthropic_payload(
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":""}}"#,
            &mut text_state,
        );
        assert!(!done);
        assert!(delta_events.is_empty(), "expected no empty text delta");
        let (events, done) = handle_anthropic_payload(
            r#"{"type":"message_delta","delta":{"stop_reason":"model_context_window_exceeded"}}"#,
            &mut text_state,
        );
        assert!(done);
        assert!(matches!(
            events.as_slice(),
            [ModelEvent::Error(e)] if e.kind == ErrorKind::ContextOverflow && !e.retryable
        ));

        let mut think_state = AnthropicState::new("anthropic".into(), "claude".into());
        let _ = handle_anthropic_payload(
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}"#,
            &mut think_state,
        );
        let (delta_events, _) = handle_anthropic_payload(
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":""}}"#,
            &mut think_state,
        );
        assert!(delta_events.is_empty(), "expected no empty thinking delta");
        let (events, done) = handle_anthropic_payload(
            r#"{"type":"message_delta","delta":{"stop_reason":"model_context_window_exceeded"}}"#,
            &mut think_state,
        );
        assert!(done);
        assert!(matches!(
            events.as_slice(),
            [ModelEvent::Error(e)] if e.kind == ErrorKind::ContextOverflow && !e.retryable
        ));

        let mut tool_state = AnthropicState::new("anthropic".into(), "claude".into());
        tool_state.blocks.push(AnthropicBlockState::ToolUse {
            id: "call_1".into(),
            name: "read".into(),
            json: String::new(),
            initial: None,
        });
        tool_state.provider_indices.insert(0, 0);
        let (delta_events, _) = handle_anthropic_payload(
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":""}}"#,
            &mut tool_state,
        );
        assert!(delta_events.is_empty(), "expected no empty args delta");
        let (events, done) = handle_anthropic_payload(
            r#"{"type":"message_delta","delta":{"stop_reason":"model_context_window_exceeded"}}"#,
            &mut tool_state,
        );
        assert!(done);
        assert!(matches!(
            events.as_slice(),
            [ModelEvent::Error(e)] if e.kind == ErrorKind::ContextOverflow && !e.retryable
        ));
    }

    #[test]
    fn message_start_model_overrides_request_model_in_terminal_message() {
        let mut state = AnthropicState::new("anthropic".into(), "alias-sonnet".into());
        let _ = handle_anthropic_payload(
            r#"{"type":"message_start","message":{"model":"claude-sonnet-4-5-20250929","usage":{"input_tokens":10}}}"#,
            &mut state,
        );
        let _ = handle_anthropic_payload(
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":"ok"}}"#,
            &mut state,
        );
        let _ = handle_anthropic_payload(
            r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"}}"#,
            &mut state,
        );
        let (events, done) = handle_anthropic_payload(r#"{"type":"message_stop"}"#, &mut state);
        assert!(done);
        assert!(matches!(
            events.last(),
            Some(ModelEvent::Message(msg))
                if msg.model.as_deref() == Some("claude-sonnet-4-5-20250929")
        ));
    }

    #[test]
    fn dual_tier_cache_creation_breakdown_parses_without_double_counting_prompt_tokens() {
        let mut state = AnthropicState::new("anthropic".into(), "claude-sonnet-4-5".into());
        let _ = handle_anthropic_payload(
            r#"{"type":"message_start","message":{"usage":{"input_tokens":100,"cache_read_input_tokens":2000,"cache_creation_input_tokens":1000,"cache_creation":{"ephemeral_5m_input_tokens":400,"ephemeral_1h_input_tokens":600}}}}"#,
            &mut state,
        );
        let _ = handle_anthropic_payload(
            r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":30}}"#,
            &mut state,
        );
        let (events, done) = handle_anthropic_payload(r#"{"type":"message_stop"}"#, &mut state);
        assert!(done);
        let Some(ModelEvent::Message(msg)) = events.last() else {
            panic!("expected terminal message");
        };
        let usage = msg.usage.expect("usage");
        assert_eq!(usage.cache_creation_input_tokens, Some(1000));
        assert_eq!(usage.cache_creation_5m_input_tokens, Some(400));
        assert_eq!(usage.cache_creation_1h_input_tokens, Some(600));
        assert_eq!(usage.prompt_tokens(), 3100);

        // When cache_creation_input_tokens is omitted, synthesize it from 5m + 1h.
        let mut synth = AnthropicState::new("anthropic".into(), "claude-sonnet-4-5".into());
        let _ = handle_anthropic_payload(
            r#"{"type":"message_start","message":{"usage":{"input_tokens":50,"cache_creation":{"ephemeral_5m_input_tokens":120,"ephemeral_1h_input_tokens":380}}}}"#,
            &mut synth,
        );
        let _ = handle_anthropic_payload(
            r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":10}}"#,
            &mut synth,
        );
        let (events, done) = handle_anthropic_payload(r#"{"type":"message_stop"}"#, &mut synth);
        assert!(done);
        let Some(ModelEvent::Message(msg)) = events.last() else {
            panic!("expected terminal message");
        };
        let usage = msg.usage.expect("usage");
        assert_eq!(usage.cache_creation_input_tokens, Some(500));
        assert_eq!(usage.cache_creation_5m_input_tokens, Some(120));
        assert_eq!(usage.cache_creation_1h_input_tokens, Some(380));
        assert_eq!(usage.prompt_tokens(), 550);
    }
}
