use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use loom_core::{
    ContentBlock, LoomError, Message, ModelEvent, ModelProvider, ModelRequest, ModelStream, Role,
    StopReason, Usage,
};
use serde_json::{Value, json};

use crate::anthropic_request::build_anthropic_request_for_provider;
pub use crate::anthropic_request::{
    build_anthropic_request, build_anthropic_request_with_cache,
    build_anthropic_request_with_capabilities,
};
use crate::auth::{AuthProvider, AuthStyle, ProviderAuth};
use crate::catalog::{ModelCapabilities, ModelCatalog, WireApi};
use crate::hooks::RequestHeaderHook;
use crate::images::ANTHROPIC_MEDIA_LIMITS;
use crate::provider_core::ProviderCore;
use crate::shared::{
    StreamErrorMeta, build_tool_call_block, json_status, provider_error_from_message,
    stream_protocol_error,
};
use crate::transport::{StreamDecoder, stream_sse};

pub(crate) const DEFAULT_BASE_URL: &str = "https://api.anthropic.com";
const DEFAULT_PROVIDER_NAME: &str = "anthropic";
pub(crate) const ANTHROPIC_VERSION: &str = "2023-06-01";
/// Marker text used to carry Anthropic `redacted_thinking` opaque payloads in
/// `ContentBlock::Thinking`; the opaque data travels in the signature field.
pub(crate) const REDACTED_THINKING_TEXT: &str = "[Reasoning redacted]";

#[derive(Clone)]
pub struct AnthropicProvider {
    pub(crate) core: ProviderCore,
    pub(crate) prompt_cache: bool,
}

impl AnthropicProvider {
    pub fn new(api_key: impl Into<String>) -> Self {
        Self::from_api_key(api_key)
    }

    pub fn from_api_key(api_key: impl Into<String>) -> Self {
        Self::from_core(ProviderCore::from_api_key(
            DEFAULT_PROVIDER_NAME,
            DEFAULT_BASE_URL,
            api_key,
        ))
    }

    pub(crate) fn from_core(core: ProviderCore) -> Self {
        Self {
            core,
            prompt_cache: false,
        }
    }

    pub fn from_env() -> Result<Self, LoomError> {
        match std::env::var("ANTHROPIC_API_KEY") {
            Ok(api_key) if !api_key.trim().is_empty() => Ok(Self::from_api_key(api_key)),
            _ => Err(LoomError::config(
                "ANTHROPIC_API_KEY is not set or is empty",
            )),
        }
    }

    pub fn with_provider_name(mut self, name: impl Into<String>) -> Self {
        self.core = self.core.with_provider_name(name);
        self
    }

    /// Replace the provider authentication (API key or OAuth). An auth-level
    /// base URL, when set, overrides the provider base URL.
    pub fn with_auth(mut self, auth: ProviderAuth) -> Self {
        self.core = self.core.with_auth(auth);
        self
    }

    /// Plug in a custom request-signing [`AuthProvider`] (SigV4, ADC, HMAC).
    pub fn with_auth_provider(mut self, provider: Arc<dyn AuthProvider>) -> Self {
        self.core = self.core.with_auth_provider(provider);
        self
    }

    /// Add a custom request header; overrides colliding auth/default headers.
    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.core = self.core.with_header(name, value);
        self
    }

    /// Add multiple custom request headers.
    pub fn with_headers(mut self, headers: impl IntoIterator<Item = (String, String)>) -> Self {
        self.core = self.core.with_headers(headers);
        self
    }

    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.core = self.core.with_base_url(base_url);
        self
    }

    pub fn with_client(mut self, client: reqwest::Client) -> Self {
        self.core = self.core.with_client(client);
        self
    }

    /// Opt into up to three ephemeral prompt caching breakpoints: the last tool
    /// definition, the rendered system prompt, and the last allowed content
    /// block of S1+S2 (`request.messages`, anchored before `ephemeral_tail`).
    /// Defaults to off so request bodies stay byte-for-byte stable unless a
    /// caller explicitly enables caching.
    pub fn with_prompt_cache(mut self, prompt_cache: bool) -> Self {
        self.prompt_cache = prompt_cache;
        self
    }

    /// Attach effective model capabilities for request-boundary media and
    /// structured-output gating.
    pub fn with_model_capabilities(mut self, capabilities: ModelCapabilities) -> Self {
        self.core = self.core.with_model_capabilities(capabilities);
        self
    }

    /// Attach a catalog used to resolve effective model capabilities at
    /// request time.
    pub fn with_catalog(mut self, catalog: ModelCatalog) -> Self {
        self.core = self.core.with_catalog(catalog);
        self
    }

    /// Configure an idle timeout enforced while awaiting each SSE chunk.
    pub fn with_stream_idle_timeout(mut self, timeout: Duration) -> Self {
        self.core = self.core.with_stream_idle_timeout(timeout);
        self
    }

    pub fn stream_idle_timeout(&self) -> Option<Duration> {
        self.core.stream_idle_timeout()
    }

    pub fn base_url(&self) -> &str {
        self.core.base_url()
    }

    pub fn with_header_hook(mut self, hook: Arc<dyn RequestHeaderHook>) -> Self {
        self.core = self.core.with_header_hook(hook);
        self
    }

    pub fn with_header_hooks(
        mut self,
        hooks: impl IntoIterator<Item = Arc<dyn RequestHeaderHook>>,
    ) -> Self {
        self.core = self.core.with_header_hooks(hooks);
        self
    }
}

impl ModelProvider for AnthropicProvider {
    fn name(&self) -> &str {
        self.core.provider_name()
    }

    fn stream(&self, request: ModelRequest) -> ModelStream {
        let config = self.core.transport_config(
            &WireApi::AnthropicMessages,
            &request.model,
            "/v1/messages",
            DEFAULT_PROVIDER_NAME,
            AuthStyle::XApiKey,
            vec![
                ("anthropic-version", ANTHROPIC_VERSION),
                ("content-type", "application/json"),
            ],
            ANTHROPIC_MEDIA_LIMITS,
        );
        let provider_name = config.provider_name.clone();
        let prompt_cache = self.prompt_cache;
        let body_provider = provider_name.clone();
        stream_sse(
            config,
            request,
            move |req, caps| {
                build_anthropic_request_for_provider(req, prompt_cache, caps, &body_provider)
            },
            move |req| AnthropicState {
                provider: provider_name,
                model: req.model.clone(),
                ..Default::default()
            },
        )
    }
}

#[derive(Debug, Default)]
struct AnthropicUsageState {
    input_tokens: u64,
    output_tokens: u64,
    cache_read_input_tokens: Option<u64>,
    cache_creation_input_tokens: Option<u64>,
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
        if let Some(value) = usage.get("budget_units").and_then(Value::as_f64) {
            self.budget_units = Some(
                self.budget_units
                    .map_or(value, |current| current.max(value)),
            );
        }
    }

    fn finish(&self) -> Usage {
        Usage {
            input_tokens: self.input_tokens,
            output_tokens: self.output_tokens,
            cache_read_input_tokens: self.cache_read_input_tokens,
            cache_creation_input_tokens: self.cache_creation_input_tokens,
            budget_units: self.budget_units,
        }
    }
}

#[derive(Debug)]
enum BlockState {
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
struct AnthropicState {
    /// Dense content blocks in final message order.
    blocks: Vec<BlockState>,
    /// Provider content-block indices mapped to dense content indices.
    provider_indices: BTreeMap<usize, usize>,
    usage: AnthropicUsageState,
    stop_reason: Option<StopReason>,
    provider: String,
    model: String,
}

impl StreamDecoder for AnthropicState {
    fn handle_payload(&mut self, payload: &str) -> (Vec<ModelEvent>, bool) {
        handle_anthropic_payload(payload, self)
    }

    fn missing_termination(&self) -> LoomError {
        stream_protocol_error("anthropic stream ended before message_stop")
    }
}

impl AnthropicState {
    fn event_index(value: &Value) -> usize {
        value.get("index").and_then(Value::as_u64).unwrap_or(0) as usize
    }

    fn dense_index(&self, provider_index: usize) -> Option<usize> {
        self.provider_indices.get(&provider_index).copied()
    }

    /// Register a supported block and return its dense content index. Dropped
    /// block types never take an index, so stream indices stay aligned with
    /// the terminal message content.
    fn insert_block(&mut self, provider_index: usize, block: BlockState) -> usize {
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
                vec![ModelEvent::Error(stream_protocol_error(format!(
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
            if let Some(usage) = value.get("message").and_then(|m| m.get("usage")) {
                state.usage.apply(usage);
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
                    let dense = state.insert_block(index, BlockState::Text { text: text.clone() });
                    if !text.is_empty() {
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
                        BlockState::Thinking {
                            thinking: thinking.clone(),
                            signature,
                        },
                    );
                    if !thinking.is_empty() {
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
                            BlockState::Thinking {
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
                        BlockState::ToolUse {
                            id: id.clone(),
                            name: name.clone(),
                            json: String::new(),
                            initial,
                        },
                    );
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
                    if let Some(BlockState::Text { text: acc }) = state.blocks.get_mut(dense) {
                        acc.push_str(text);
                        events.push(ModelEvent::TextDelta {
                            index: dense,
                            delta: text.to_string(),
                        });
                    }
                }
                "thinking_delta" => {
                    let thinking = delta.get("thinking").and_then(Value::as_str).unwrap_or("");
                    if let Some(BlockState::Thinking { thinking: acc, .. }) =
                        state.blocks.get_mut(dense)
                    {
                        acc.push_str(thinking);
                        events.push(ModelEvent::ThinkingDelta {
                            index: dense,
                            delta: thinking.to_string(),
                        });
                    }
                }
                "signature_delta" => {
                    let signature = delta.get("signature").and_then(Value::as_str).unwrap_or("");
                    if let Some(BlockState::Thinking { signature: acc, .. }) =
                        state.blocks.get_mut(dense)
                    {
                        acc.push_str(signature);
                        if !signature.is_empty() {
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
                    if let Some(BlockState::ToolUse { json: acc, .. }) = state.blocks.get_mut(dense)
                    {
                        acc.push_str(partial);
                        events.push(ModelEvent::ToolCallArgsDelta {
                            index: dense,
                            delta: partial.to_string(),
                        });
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
                match map_anthropic_stop_reason(stop_reason) {
                    Ok(mapped) => state.stop_reason = Some(mapped),
                    Err(reason) => {
                        events.push(ModelEvent::Error(
                            stream_protocol_error(format!(
                                "anthropic stream stop_reason: {reason}"
                            ))
                            .with_provider_code(reason),
                        ));
                        return (events, true);
                    }
                }
            }
            if let Some(usage) = value.get("usage") {
                state.usage.apply(usage);
            }
        }
        "message_stop" => {
            let Some(stop_reason) = state.stop_reason.clone() else {
                events.push(ModelEvent::Error(stream_protocol_error(
                    "anthropic stream ended without a stop_reason",
                )));
                return (events, true);
            };
            let mut content = Vec::new();
            for block in &state.blocks {
                match block {
                    BlockState::Text { text } => {
                        content.push(ContentBlock::Text { text: text.clone() })
                    }
                    BlockState::Thinking {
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
                    BlockState::ToolUse {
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
