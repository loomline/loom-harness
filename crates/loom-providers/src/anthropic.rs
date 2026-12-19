use std::collections::BTreeMap;

use loom_core::{
    ContentBlock, ErrorKind, LoomError, MediaKind, MediaSource, Message, ModelEvent, ModelProvider,
    ModelRequest, ModelStream, Role, StopReason, Usage,
};
use serde_json::{Map, Value, json};
use tracing::Instrument;

use crate::auth::{AuthStyle, ProviderAuth, apply_headers, request_headers};
use crate::errors::{SendOutcome, classify_stream_read_error, send_once};
use crate::hooks::apply_header_hooks;
use crate::images::{ANTHROPIC_MEDIA_LIMITS, validate_request_media};
use crate::params::{insert_anthropic_tool_choice, insert_stop, insert_top_p, merge_extra};
use crate::shared::{
    NextOutcome, StreamErrorMeta, json_f32, json_status, media_kind_label, next_stream_or_cancel,
    outbound_blocks, provider_error_from_message, stream_protocol_error, unsupported_media,
};
use crate::sse::SseDecoder;

const DEFAULT_BASE_URL: &str = "https://api.anthropic.com";
pub(crate) const ANTHROPIC_VERSION: &str = "2023-06-01";
const DEFAULT_MAX_TOKENS: u32 = 4096;
const DEFAULT_THINKING_BUDGET: u32 = 1024;
/// Marker text used to carry Anthropic `redacted_thinking` opaque payloads in
/// `ContentBlock::Thinking`; the opaque data travels in the signature field.
const REDACTED_THINKING_TEXT: &str = "[Reasoning redacted]";
const PDF_MEDIA_TYPE: &str = "application/pdf";
/// Anthropic rejects media inside error tool results, so detached media is
/// re-attached after all tool_result blocks with this caption.
const DETACHED_MEDIA_CAPTION: &str = "(media from failed tool results is attached here)";

#[derive(Clone)]
pub struct AnthropicProvider {
    pub(crate) client: reqwest::Client,
    pub(crate) auth: ProviderAuth,
    pub(crate) base_url: String,
    pub(crate) prompt_cache: bool,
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
            base_url: DEFAULT_BASE_URL.to_string(),
            prompt_cache: false,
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

    /// Opt into ephemeral prompt caching breakpoints on the system prompt and
    /// the last message content block. Defaults to off so request bodies stay
    /// byte-for-byte stable unless a caller explicitly enables caching.
    pub fn with_prompt_cache(mut self, prompt_cache: bool) -> Self {
        self.prompt_cache = prompt_cache;
        self
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }
}

impl ModelProvider for AnthropicProvider {
    fn name(&self) -> &str {
        "anthropic"
    }

    fn stream(&self, request: ModelRequest) -> ModelStream {
        let client = self.client.clone();
        let auth = self.auth.clone();
        let base_url = self.base_url.clone();
        let prompt_cache = self.prompt_cache;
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
            let body = match build_anthropic_request_with_cache(&request, prompt_cache) {
                Ok(body) => body,
                Err(error) => {
                    yield ModelEvent::Error(error);
                    return;
                }
            };
            let cancel = request.cancel.clone();
            let mut headers = match request_headers(
                &auth,
                &client,
                AuthStyle::XApiKey,
                &[
                    ("anthropic-version", ANTHROPIC_VERSION),
                    ("content-type", "application/json"),
                ],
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
            let body_text = serde_json::to_string(&body).unwrap_or_else(|_| "{}".to_string());
            let url = format!("{}/v1/messages", base_url.trim_end_matches('/'));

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
                match next_stream_or_cancel(byte_stream.as_mut(), &cancel)
                    .instrument(request_span.clone())
                    .await
                {
                    NextOutcome::Cancelled => {
                        cancelled = true;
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

pub fn build_anthropic_request(request: &ModelRequest) -> Result<Value, LoomError> {
    build_anthropic_request_with_cache(request, false)
}

/// Build an Anthropic Messages request, optionally adding ephemeral prompt
/// cache breakpoints. Caching uses at most two breakpoints: the rendered
/// system prompt (as a single text block array) and the last content block of
/// the last mapped message. Non-cached requests keep the plain string system
/// field and unchanged message objects.
///
/// `ModelParams::response_schema` is intentionally ignored: the Messages API
/// has no native schema-constrained output mode, so structured output relies
/// on the schema-carrying fallback tool provided by `Agent::run_structured`.
pub fn build_anthropic_request_with_cache(
    request: &ModelRequest,
    prompt_cache: bool,
) -> Result<Value, LoomError> {
    let mut body = Map::new();
    body.insert("model".into(), json!(request.model));
    let max_tokens = request.params.max_tokens.unwrap_or(DEFAULT_MAX_TOKENS);
    body.insert("max_tokens".into(), json!(max_tokens));
    body.insert("stream".into(), Value::Bool(true));
    let thinking_enabled = request
        .params
        .thinking
        .as_ref()
        .is_some_and(|thinking| thinking.enabled);
    // Temperature and top_p are incompatible with extended thinking; omit both
    // whenever the caller requested thinking, matching the Anthropic API constraint.
    if !thinking_enabled {
        if let Some(temperature) = request.params.temperature {
            body.insert("temperature".into(), json_f32(temperature));
        }
        insert_top_p(&mut body, request.params.top_p);
    }
    insert_stop(&mut body, request.params.stop.as_deref());
    insert_anthropic_tool_choice(&mut body, request.params.tool_choice.as_ref());
    if thinking_enabled && let Some(thinking) = &request.params.thinking {
        // Anthropic requires budget_tokens >= 1024 and strictly below
        // max_tokens; leave at least 1024 tokens for the visible response.
        let available = max_tokens.saturating_sub(DEFAULT_THINKING_BUDGET);
        let requested = thinking
            .budget_tokens
            .unwrap_or(DEFAULT_THINKING_BUDGET)
            .min(available);
        let budget = requested.max(DEFAULT_THINKING_BUDGET);
        if available >= DEFAULT_THINKING_BUDGET {
            body.insert(
                "thinking".into(),
                json!({
                    "type": "enabled",
                    "budget_tokens": budget,
                }),
            );
        }
    }

    let mut mapped_messages: Vec<(String, Vec<Value>)> = Vec::new();
    let mut message_index = 0;
    while message_index < request.messages.len() {
        let message = &request.messages[message_index];
        match message.role {
            // v2 carries the canonical system prompt in `ModelRequest::system`;
            // legacy `Role::System` entries are ignored to avoid double-sending it.
            Role::System => {
                message_index += 1;
            }
            Role::User => {
                let mut mapped = map_anthropic_user_blocks(&message.content, true)?;
                append_detached_media(&mut mapped.content, mapped.detached_media);
                push_mapped_message(&mut mapped_messages, "user", mapped.content);
                message_index += 1;
            }
            Role::Tool => {
                // Consecutive tool messages merge into one user message with
                // every tool_result first and detached media captions afterward.
                let mut tool_results = Vec::new();
                let mut other_content = Vec::new();
                let mut detached_media = Vec::new();
                while message_index < request.messages.len()
                    && request.messages[message_index].role == Role::Tool
                {
                    let mapped =
                        map_anthropic_user_blocks(&request.messages[message_index].content, false)?;
                    for block in mapped.content {
                        if block.get("type").and_then(Value::as_str) == Some("tool_result") {
                            tool_results.push(block);
                        } else {
                            other_content.push(block);
                        }
                    }
                    detached_media.extend(mapped.detached_media);
                    message_index += 1;
                }
                let mut content = tool_results;
                content.extend(other_content);
                append_detached_media(&mut content, detached_media);
                push_mapped_message(&mut mapped_messages, "user", content);
            }
            Role::Assistant => {
                let mut content = Vec::new();
                for block in outbound_blocks(message, "anthropic", &request.model) {
                    match block {
                        ContentBlock::Text { text } if !text.trim().is_empty() => {
                            content.push(json!({"type": "text", "text": text}));
                        }
                        ContentBlock::Text { .. } => {}
                        ContentBlock::Hint { hint } if !hint.trim().is_empty() => {
                            content.push(json!({"type": "text", "text": hint}));
                        }
                        ContentBlock::Hint { .. } => {}
                        ContentBlock::Custom { .. } => {}
                        ContentBlock::Thinking {
                            thinking,
                            signature: Some(signature),
                        } if thinking == REDACTED_THINKING_TEXT => {
                            content.push(json!({
                                "type": "redacted_thinking",
                                "data": signature,
                            }));
                        }
                        ContentBlock::Thinking {
                            thinking,
                            signature: Some(signature),
                        } => {
                            content.push(json!({
                                "type": "thinking",
                                "thinking": thinking,
                                "signature": signature,
                            }));
                        }
                        ContentBlock::ToolCall {
                            id,
                            name,
                            arguments,
                        } => {
                            content.push(json!({
                                "type": "tool_use",
                                "id": id,
                                "name": name,
                                "input": arguments,
                            }));
                        }
                        _ => {}
                    }
                }
                push_mapped_message(&mut mapped_messages, "assistant", content);
                message_index += 1;
            }
        }
    }

    if let Some(system) = &request.system
        && !system.is_empty()
    {
        if prompt_cache {
            body.insert(
                "system".into(),
                json!([{
                    "type": "text",
                    "text": system,
                    "cache_control": {"type": "ephemeral"},
                }]),
            );
        } else {
            body.insert("system".into(), Value::String(system.clone()));
        }
    }

    let mut messages: Vec<Value> = mapped_messages
        .into_iter()
        .map(|(role, content)| json!({"role": role, "content": content}))
        .collect();
    if prompt_cache {
        add_last_message_cache_breakpoint(&mut messages);
    }
    body.insert("messages".into(), Value::Array(messages));

    if !request.tools.is_empty() {
        let mut tools: Vec<Value> = request
            .tools
            .iter()
            .map(|tool| {
                json!({
                    "name": tool.name,
                    "description": tool.description,
                    "input_schema": tool.parameters,
                })
            })
            .collect();
        if prompt_cache && let Some(last_tool) = tools.last_mut().and_then(Value::as_object_mut) {
            last_tool.insert("cache_control".into(), json!({"type": "ephemeral"}));
        }
        body.insert("tools".into(), Value::Array(tools));
    }

    merge_extra(&mut body, request.params.extra.as_ref());

    Ok(Value::Object(body))
}

/// Anthropic only accepts `cache_control` on text/image/document/tool_result
/// (and the server-tool mutation blocks) inside user/system turns. Walk back
/// from the end of the transcript to the last allowed block so trailing
/// assistant content (including thinking and tool_use) is never marked.
fn add_last_message_cache_breakpoint(messages: &mut [Value]) {
    for message in messages.iter_mut().rev() {
        let role = message.get("role").and_then(Value::as_str).unwrap_or("");
        if role != "user" && role != "system" {
            continue;
        }
        let Some(content) = message.get_mut("content").and_then(Value::as_array_mut) else {
            continue;
        };
        for block in content.iter_mut().rev() {
            let Some(block) = block.as_object_mut() else {
                continue;
            };
            let block_type = block.get("type").and_then(Value::as_str).unwrap_or("");
            let allowed = matches!(
                block_type,
                "text" | "image" | "document" | "tool_result" | "tool_addition" | "tool_removal"
            );
            if !allowed || block.contains_key("cache_control") {
                continue;
            }
            if block_type == "text"
                && block
                    .get("text")
                    .and_then(Value::as_str)
                    .is_some_and(|text| text.trim().is_empty())
            {
                continue;
            }
            block.insert("cache_control".into(), json!({"type": "ephemeral"}));
            return;
        }
    }
}

fn push_mapped_message(messages: &mut Vec<(String, Vec<Value>)>, role: &str, content: Vec<Value>) {
    if content.is_empty() {
        return;
    }
    if let Some((last_role, last_content)) = messages.last_mut()
        && last_role.as_str() == role
    {
        last_content.extend(content);
        return;
    }
    messages.push((role.to_string(), content));
}

struct MappedAnthropicContent {
    content: Vec<Value>,
    detached_media: Vec<Value>,
}

fn append_detached_media(content: &mut Vec<Value>, detached_media: Vec<Value>) {
    if detached_media.is_empty() {
        return;
    }
    content.push(json!({"type": "text", "text": DETACHED_MEDIA_CAPTION}));
    content.extend(detached_media);
}

/// Map a user-role block list (user content or tool results) into Anthropic
/// content blocks. Tool results whose `is_error` is set have their media
/// detached and appended after all tool_result blocks in the same message,
/// because Anthropic rejects images/documents inside error tool results.
fn map_anthropic_user_blocks(
    blocks: &[ContentBlock],
    allow_plain_media: bool,
) -> Result<MappedAnthropicContent, LoomError> {
    let mut content = Vec::new();
    let mut detached = Vec::new();
    for block in blocks {
        match block {
            ContentBlock::Text { text } if !text.trim().is_empty() => {
                content.push(json!({"type": "text", "text": text}));
            }
            ContentBlock::Text { .. } => {}
            ContentBlock::Hint { hint } if !hint.trim().is_empty() => {
                content.push(json!({"type": "text", "text": hint}));
            }
            ContentBlock::Hint { .. } => {}
            ContentBlock::Media {
                kind,
                media_type,
                source,
                ..
            } if allow_plain_media => {
                content.push(anthropic_media_block(*kind, media_type, source)?);
            }
            ContentBlock::ToolResult {
                tool_call_id,
                content: nested,
                is_error,
                ..
            } => {
                let mapped = anthropic_tool_result(tool_call_id, nested, *is_error)?;
                content.push(mapped.tool_result);
                detached.extend(mapped.detached_media);
            }
            _ => {}
        }
    }
    Ok(MappedAnthropicContent {
        content,
        detached_media: detached,
    })
}

struct MappedToolResult {
    tool_result: Value,
    detached_media: Vec<Value>,
}

fn anthropic_tool_result(
    tool_call_id: &str,
    content: &[ContentBlock],
    is_error: bool,
) -> Result<MappedToolResult, LoomError> {
    let mut blocks = Vec::new();
    let mut detached_media = Vec::new();
    for block in content {
        match block {
            ContentBlock::Text { text } if !text.trim().is_empty() => {
                blocks.push(json!({"type": "text", "text": text}));
            }
            ContentBlock::Text { .. } => {}
            ContentBlock::Hint { hint } if !hint.trim().is_empty() => {
                blocks.push(json!({"type": "text", "text": hint}));
            }
            ContentBlock::Hint { .. } => {}
            ContentBlock::Media {
                kind,
                media_type,
                source,
                ..
            } => {
                let media = anthropic_media_block(*kind, media_type, source)?;
                if is_error {
                    let label = if *kind == MediaKind::Image {
                        "image"
                    } else {
                        "document"
                    };
                    blocks.push(json!({
                        "type": "text",
                        "text": format!("({label} attached after the tool results)"),
                    }));
                    detached_media.push(media);
                } else {
                    blocks.push(media);
                }
            }
            _ => {}
        }
    }
    let mut object = Map::new();
    object.insert("type".into(), json!("tool_result"));
    object.insert("tool_use_id".into(), json!(tool_call_id));
    object.insert("content".into(), Value::Array(blocks));
    if is_error {
        object.insert("is_error".into(), Value::Bool(true));
    }
    Ok(MappedToolResult {
        tool_result: Value::Object(object),
        detached_media,
    })
}

fn anthropic_media_block(
    kind: MediaKind,
    media_type: &str,
    source: &MediaSource,
) -> Result<Value, LoomError> {
    match (kind, source) {
        (MediaKind::Image, MediaSource::Base64 { data }) => Ok(json!({
            "type": "image",
            "source": {
                "type": "base64",
                "media_type": media_type,
                "data": crate::images::trimmed_base64(data),
            }
        })),
        (MediaKind::Image, MediaSource::Url { url }) => Ok(json!({
            "type": "image",
            "source": {
                "type": "url",
                "url": url,
            }
        })),
        (MediaKind::File, MediaSource::Base64 { data }) if media_type == PDF_MEDIA_TYPE => {
            Ok(json!({
                "type": "document",
                "source": {
                    "type": "base64",
                    "media_type": PDF_MEDIA_TYPE,
                    "data": crate::images::trimmed_base64(data),
                }
            }))
        }
        (MediaKind::File, MediaSource::Url { .. }) => Err(unsupported_media(format!(
            "anthropic does not support url-sourced document media ({media_type})"
        ))),
        (_, MediaSource::Artifact(_)) => Err(unsupported_media(format!(
            "media artifact for {media_type} must be resolved before calling anthropic"
        ))),
        _ => Err(unsupported_media(format!(
            "anthropic does not support {} media ({media_type})",
            media_kind_label(kind)
        ))),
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
            // Truncated tool arguments are expected on a max_tokens cutoff;
            // the core turns them into synthetic tool errors for a retry.
            let truncated = matches!(state.stop_reason, Some(StopReason::MaxTokens));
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
                        let arguments = if json.trim().is_empty() {
                            initial.clone().unwrap_or_else(|| json!({}))
                        } else {
                            match serde_json::from_str::<Value>(json) {
                                Ok(value) => value,
                                Err(_) if truncated => json!({}),
                                Err(error) => {
                                    events.push(ModelEvent::Error(stream_protocol_error(format!(
                                        "invalid tool arguments JSON: {error}"
                                    ))));
                                    return (events, true);
                                }
                            }
                        };
                        content.push(ContentBlock::ToolCall {
                            id: id.clone(),
                            name: name.clone(),
                            arguments,
                        });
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
