use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use loom_core::{
    ContentBlock, ErrorKind, LoomError, Message, ModelEvent, ModelProvider, ModelRequest,
    ModelStream, Role, StopReason, Usage,
};
use serde_json::{Value, json};
use tracing::Instrument;

pub use crate::anthropic_request::{
    build_anthropic_request, build_anthropic_request_with_cache,
    build_anthropic_request_with_capabilities,
};
use crate::auth::{AuthProvider, AuthStyle, ProviderAuth, apply_headers, prepare_request_headers};
use crate::catalog::{ModelCapabilities, ModelCatalog, WireApi, validate_request_capabilities};
use crate::errors::{SendOutcome, classify_stream_read_error, maybe_refresh_on_401, send_once};
use crate::hooks::apply_header_hooks;
use crate::images::{ANTHROPIC_MEDIA_LIMITS, validate_request_media};
use crate::shared::{
    NextOutcome, StreamErrorMeta, build_tool_call_block, json_status,
    next_stream_or_cancel_with_timeout, provider_error_from_message, stream_idle_timeout_error,
    stream_protocol_error,
};
use crate::sse::SseDecoder;

const DEFAULT_BASE_URL: &str = "https://api.anthropic.com";
pub(crate) const ANTHROPIC_VERSION: &str = "2023-06-01";
/// Marker text used to carry Anthropic `redacted_thinking` opaque payloads in
/// `ContentBlock::Thinking`; the opaque data travels in the signature field.
pub(crate) const REDACTED_THINKING_TEXT: &str = "[Reasoning redacted]";

#[derive(Clone)]
pub struct AnthropicProvider {
    pub(crate) client: reqwest::Client,
    pub(crate) auth: ProviderAuth,
    pub(crate) auth_provider: Option<Arc<dyn AuthProvider>>,
    pub(crate) base_url: String,
    pub(crate) prompt_cache: bool,
    pub(crate) model_capabilities: Option<ModelCapabilities>,
    pub(crate) catalog: Option<ModelCatalog>,
    pub(crate) stream_idle_timeout: Option<Duration>,
    pub(crate) header_hooks: Vec<std::sync::Arc<dyn crate::hooks::RequestHeaderHook>>,
}

impl AnthropicProvider {
    pub fn new(api_key: impl Into<String>) -> Self {
        Self::from_api_key(api_key)
    }

    pub fn from_api_key(api_key: impl Into<String>) -> Self {
        Self {
            client: reqwest::Client::new(),
            auth: ProviderAuth::api_key(api_key),
            auth_provider: None,
            base_url: DEFAULT_BASE_URL.to_string(),
            prompt_cache: false,
            model_capabilities: None,
            catalog: None,
            stream_idle_timeout: None,
            header_hooks: Vec::new(),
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

    /// Replace the provider authentication (API key or OAuth). An auth-level
    /// base URL, when set, overrides the provider base URL.
    pub fn with_auth(mut self, auth: ProviderAuth) -> Self {
        if let Some(base_url) = auth.base_url() {
            self.base_url = base_url.to_string();
        }
        self.auth = auth;
        self
    }

    /// Plug in a custom request-signing [`AuthProvider`] (SigV4, ADC, HMAC).
    pub fn with_auth_provider(mut self, provider: Arc<dyn AuthProvider>) -> Self {
        self.auth_provider = Some(provider);
        self
    }

    /// Add a custom request header; overrides colliding auth/default headers.
    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.auth = self.auth.with_header(name, value);
        self
    }

    /// Add multiple custom request headers.
    pub fn with_headers(mut self, headers: impl IntoIterator<Item = (String, String)>) -> Self {
        self.auth = self.auth.with_headers(headers);
        self
    }

    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into();
        self
    }

    pub fn with_client(mut self, client: reqwest::Client) -> Self {
        self.client = client;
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
        self.model_capabilities = Some(capabilities);
        self
    }

    /// Attach a catalog used to resolve effective model capabilities at
    /// request time.
    pub fn with_catalog(mut self, catalog: ModelCatalog) -> Self {
        self.catalog = Some(catalog);
        self
    }

    /// Configure an idle timeout enforced while awaiting each SSE chunk.
    pub fn with_stream_idle_timeout(mut self, timeout: Duration) -> Self {
        self.stream_idle_timeout = Some(timeout);
        self
    }

    pub fn stream_idle_timeout(&self) -> Option<Duration> {
        self.stream_idle_timeout
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    fn effective_capabilities(&self, model: &str) -> Option<ModelCapabilities> {
        self.model_capabilities.clone().or_else(|| {
            let catalog = self.catalog.as_ref()?;
            catalog
                .get_by_key(&WireApi::AnthropicMessages, Some("anthropic"), model)
                .or_else(|| catalog.get_by_key(&WireApi::AnthropicMessages, None, model))
                .or_else(|| catalog.get(model))
                .map(|info| info.effective_capabilities().clone())
        })
    }
}

impl ModelProvider for AnthropicProvider {
    fn name(&self) -> &str {
        "anthropic"
    }

    fn stream(&self, request: ModelRequest) -> ModelStream {
        let client = self.client.clone();
        let auth = self.auth.clone();
        let auth_provider = self.auth_provider.clone();
        let base_url = self.base_url.clone();
        let prompt_cache = self.prompt_cache;
        let capabilities = self.effective_capabilities(&request.model);
        let idle_timeout = self.stream_idle_timeout;
        let header_hooks = self.header_hooks.clone();

        Box::pin(async_stream::stream! {
            // Debug-level span: libraries only emit spans; the host installs
            // the subscriber/exporter and decides filtering.
            let request_span = tracing::debug_span!(
                "provider.request",
                provider = "anthropic",
                model = %request.model,
                status = tracing::field::Empty,
            );
            if let Err(error) = validate_request_media(&request, ANTHROPIC_MEDIA_LIMITS) {
                yield ModelEvent::Error(error);
                return;
            }
            if let Some(ref caps) = capabilities
                && let Err(error) = validate_request_capabilities(&request, caps)
            {
                yield ModelEvent::Error(error);
                return;
            }
            let body = match build_anthropic_request_with_capabilities(
                &request,
                prompt_cache,
                capabilities.as_ref(),
            ) {
                Ok(body) => body,
                Err(error) => {
                    yield ModelEvent::Error(error);
                    return;
                }
            };
            let body_text = serde_json::to_string(&body).unwrap_or_else(|_| "{}".to_string());
            let url = format!("{}/v1/messages", base_url.trim_end_matches('/'));
            let cancel = request.attempt.cancel.clone();
            let mut headers = match prepare_request_headers(
                &auth,
                auth_provider.as_ref(),
                &client,
                AuthStyle::XApiKey,
                &[
                    ("anthropic-version", ANTHROPIC_VERSION),
                    ("content-type", "application/json"),
                ],
                &url,
                body_text.as_bytes(),
                &cancel,
            )
            .await
            {
                Ok(headers) => headers,
                Err(error) if error.kind == ErrorKind::Cancelled => return,
                Err(error) => {
                    yield ModelEvent::Error(error);
                    return;
                }
            };
            if let Err(error) =
                apply_header_hooks(&header_hooks, "anthropic", &request.model, &mut headers)
            {
                yield ModelEvent::Error(error);
                return;
            }

            // One attempt only: retries are owned by the core RetryMiddleware.
            let outcome = send_once("anthropic", &cancel, || {
                apply_headers(client.post(&url), &headers).body(body_text.clone())
            })
            .instrument(request_span.clone())
            .await;

            let response = match outcome {
                SendOutcome::Cancelled => return,
                SendOutcome::Error(error) => {
                    if let Some(status) = crate::errors::http_status_of(&error) {
                        request_span.record("status", status);
                    }
                    let error = maybe_refresh_on_401(
                        error,
                        request.attempt.attempt,
                        &auth,
                        auth_provider.as_ref(),
                        &client,
                        &cancel,
                    )
                    .await;
                    if error.kind == ErrorKind::Cancelled {
                        return;
                    }
                    {
                        let _enter = request_span.enter();
                        tracing::debug!(error = %error, "provider request failed");
                    }
                    yield ModelEvent::Error(error);
                    return;
                }
                SendOutcome::Response(response) => {
                    request_span.record("status", response.status().as_u16());
                    response
                }
            };

            let mut state = AnthropicState {
                model: request.model.clone(),
                ..Default::default()
            };
            let mut decoder = SseDecoder::new();
            let byte_stream = response.bytes_stream();
            futures::pin_mut!(byte_stream);
            let mut terminated = false;
            let mut cancelled = false;

            'read: loop {
                match next_stream_or_cancel_with_timeout(byte_stream.as_mut(), &cancel, idle_timeout)
                    .instrument(request_span.clone())
                    .await
                {
                    NextOutcome::Cancelled => {
                        cancelled = true;
                        break 'read;
                    }
                    NextOutcome::TimedOut => {
                        yield ModelEvent::Error(stream_idle_timeout_error());
                        terminated = true;
                        break 'read;
                    }
                    NextOutcome::Eof => {
                        for payload in decoder.finish() {
                            let (events, done) = handle_anthropic_payload(&payload, &mut state);
                            for event in events {
                                yield event;
                            }
                            if done {
                                terminated = true;
                                break 'read;
                            }
                        }
                        break 'read;
                    }
                    NextOutcome::Item(Ok(bytes)) => {
                        for payload in decoder.push(&bytes) {
                            let (events, done) = handle_anthropic_payload(&payload, &mut state);
                            for event in events {
                                yield event;
                            }
                            if done {
                                terminated = true;
                                break 'read;
                            }
                        }
                    }
                    NextOutcome::Item(Err(error)) => {
                        let error = classify_stream_read_error("anthropic", &error);
                        {
                            let _enter = request_span.enter();
                            tracing::debug!(error = %error, "provider stream read failed");
                        }
                        yield ModelEvent::Error(error);
                        terminated = true;
                        break 'read;
                    }
                }
            }

            if !cancelled && !terminated {
                yield ModelEvent::Error(stream_protocol_error(
                    "anthropic stream ended before message_stop",
                ));
            }
        })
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
    model: String,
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
                provider: Some("anthropic".to_string()),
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
