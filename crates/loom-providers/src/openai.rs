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
use crate::images::{OPENAI_MEDIA_LIMITS, validate_request_media};
use crate::params::{insert_openai_tool_choice, insert_stop_openai, insert_top_p, merge_extra};
use crate::shared::{
    NextOutcome, StreamErrorMeta, join_text_blocks, join_text_blocks_iter, json_f32, json_status,
    media_kind_label, next_stream_or_cancel, outbound_blocks, provider_error_from_message,
    reasoning_effort, stream_protocol_error, unsupported_media,
};
use crate::sse::SseDecoder;

const DEFAULT_BASE_URL: &str = "https://api.openai.com/v1";
/// Chat-completions tool messages are text-only. When a tool result carries
/// media, the text stays in the tool message and the media moves into an
/// extra user message appended after the consecutive tool messages.
const TOOL_MEDIA_REPLACEMENT: &str = "(see attached image)";
const TOOL_MEDIA_FOLLOWUP_NOTE: &str = "(images attached in the following user message)";
const TOOL_MEDIA_CAPTION: &str = "(images attached from the preceding tool results)";

#[derive(Clone)]
pub struct OpenAiProvider {
    client: reqwest::Client,
    auth: ProviderAuth,
    base_url: String,
    pub(crate) header_hooks: Vec<std::sync::Arc<dyn crate::hooks::RequestHeaderHook>>,
}

impl OpenAiProvider {
    pub fn new(api_key: impl Into<String>) -> Self {
        Self::from_api_key(api_key)
    }

    pub fn from_api_key(api_key: impl Into<String>) -> Self {
        Self {
            client: reqwest::Client::new(),
            auth: ProviderAuth::api_key(api_key),
            base_url: DEFAULT_BASE_URL.to_string(),
            header_hooks: Vec::new(),
        }
    }

    pub fn from_env() -> Result<Self, LoomError> {
        match std::env::var("OPENAI_API_KEY") {
            Ok(api_key) if !api_key.trim().is_empty() => Ok(Self::from_api_key(api_key)),
            _ => Err(LoomError::config("OPENAI_API_KEY is not set or is empty")),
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

    pub fn base_url(&self) -> &str {
        &self.base_url
    }
}

impl ModelProvider for OpenAiProvider {
    fn name(&self) -> &str {
        "openai"
    }

    fn stream(&self, request: ModelRequest) -> ModelStream {
        let client = self.client.clone();
        let auth = self.auth.clone();
        let base_url = self.base_url.clone();
        let header_hooks = self.header_hooks.clone();

        Box::pin(async_stream::stream! {
            // Debug-level span: libraries only emit spans; the host installs
            // the subscriber/exporter and decides filtering.
            let request_span = tracing::debug_span!(
                "provider.request",
                provider = "openai",
                model = %request.model,
                status = tracing::field::Empty,
            );
            if let Err(error) = validate_request_media(&request, OPENAI_MEDIA_LIMITS) {
                yield ModelEvent::Error(error);
                return;
            }
            let body = match build_openai_request_with(
                &request,
                OpenAiRequestFlavor::for_base_url(&base_url),
            ) {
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
                AuthStyle::Bearer,
                &[("content-type", "application/json")],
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
                apply_header_hooks(&header_hooks, "openai", &request.model, &mut headers)
            {
                yield ModelEvent::Error(error);
                return;
            }
            let body_text = serde_json::to_string(&body).unwrap_or_else(|_| "{}".to_string());
            let url = format!("{}/chat/completions", base_url.trim_end_matches('/'));

            // One attempt only: retries are owned by the core RetryMiddleware.
            let outcome = send_once("openai", &cancel, || {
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

            let mut state = OpenAiState {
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
                            let events = handle_openai_payload(&payload, &mut state);
                            let done = events.iter().any(is_terminal_event);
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
                            let events = handle_openai_payload(&payload, &mut state);
                            let done = events.iter().any(is_terminal_event);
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
                        let error = classify_stream_read_error("openai", &error);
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
                    "openai stream ended before [DONE]",
                ));
            }
        })
    }
}

fn is_terminal_event(event: &ModelEvent) -> bool {
    matches!(event, ModelEvent::Message(_) | ModelEvent::Error(_))
}

/// Wire differences between OpenAI's own Chat Completions API and generic
/// OpenAI-compatible endpoints.
#[derive(Debug, Clone, Copy)]
struct OpenAiRequestFlavor {
    /// Reasoning models on OpenAI accept the `developer` role for system
    /// instructions; most compatible hosts only accept `system`.
    developer_role: bool,
    /// OpenAI deprecated `max_tokens` and rejects it on reasoning models, while
    /// some compatible hosts still only accept `max_tokens`.
    max_completion_tokens: bool,
    /// DeepSeek rejects assistant tool-call messages without a
    /// `reasoning_content` field when reasoning is enabled.
    requires_reasoning_content: bool,
}

impl OpenAiRequestFlavor {
    fn openai() -> Self {
        Self {
            developer_role: true,
            max_completion_tokens: true,
            requires_reasoning_content: false,
        }
    }

    fn for_base_url(base_url: &str) -> Self {
        let lower = base_url.to_ascii_lowercase();
        let is_openai = lower.contains("api.openai.com");
        Self {
            developer_role: is_openai,
            max_completion_tokens: is_openai,
            requires_reasoning_content: lower.contains("deepseek.com"),
        }
    }
}

pub fn build_openai_request(request: &ModelRequest) -> Result<Value, LoomError> {
    build_openai_request_with(request, OpenAiRequestFlavor::openai())
}

fn build_openai_request_with(
    request: &ModelRequest,
    flavor: OpenAiRequestFlavor,
) -> Result<Value, LoomError> {
    let mut body = Map::new();
    body.insert("model".into(), json!(request.model));
    body.insert("stream".into(), Value::Bool(true));
    body.insert("stream_options".into(), json!({"include_usage": true}));
    if let Some(max_tokens) = request.params.max_tokens {
        let field = if flavor.max_completion_tokens {
            "max_completion_tokens"
        } else {
            "max_tokens"
        };
        body.insert(field.into(), json!(max_tokens));
    }
    if let Some(temperature) = request.params.temperature {
        body.insert("temperature".into(), json_f32(temperature));
    }
    insert_top_p(&mut body, request.params.top_p);
    insert_stop_openai(&mut body, request.params.stop.as_deref());
    insert_openai_tool_choice(&mut body, request.params.tool_choice.as_ref());
    let thinking_enabled = request.params.thinking.as_ref().is_some_and(|t| t.enabled);
    if let Some(thinking) = &request.params.thinking
        && thinking.enabled
    {
        // Chat completions expose a single reasoning-effort lever; derive it
        // from the configured thinking budget.
        body.insert(
            "reasoning_effort".into(),
            json!(reasoning_effort(thinking.budget_tokens)),
        );
    }
    if let Some(schema) = &request.params.response_schema {
        // Strict mode is left off so schemas with optional fields stay valid.
        body.insert(
            "response_format".into(),
            json!({
                "type": "json_schema",
                "json_schema": {
                    "name": "response",
                    "schema": schema,
                }
            }),
        );
    }

    let mut messages: Vec<Value> = Vec::new();
    // v2 carries the canonical system prompt in `ModelRequest::system`; it is
    // prepended as the first message, and legacy `Role::System` entries are
    // ignored to avoid double-sending it.
    if let Some(system) = &request.system
        && !system.is_empty()
    {
        let role = if thinking_enabled && flavor.developer_role {
            "developer"
        } else {
            "system"
        };
        messages.push(json!({"role": role, "content": system}));
    }
    let input = &request.messages;
    let mut index = 0;
    while index < input.len() {
        let message = &input[index];
        match message.role {
            Role::System => {
                index += 1;
            }
            Role::User => {
                let content = openai_user_content(&message.content)?;
                let empty = match &content {
                    Value::String(text) => text.is_empty(),
                    Value::Array(parts) => parts.is_empty(),
                    _ => false,
                };
                if !empty {
                    messages.push(json!({"role": "user", "content": content}));
                }
                index += 1;
            }
            Role::Assistant => {
                let blocks: Vec<&ContentBlock> =
                    outbound_blocks(message, "openai", &request.model).collect();
                let content_text = join_text_blocks_iter(blocks.iter().copied(), "\n");
                let tool_calls: Vec<Value> = blocks
                    .iter()
                    .filter_map(|block| match *block {
                        ContentBlock::ToolCall {
                            id,
                            name,
                            arguments,
                        } => {
                            let arguments = serde_json::to_string(arguments)
                                .unwrap_or_else(|_| "{}".to_string());
                            Some(json!({
                                "id": id,
                                "type": "function",
                                "function": {
                                    "name": name,
                                    "arguments": arguments,
                                }
                            }))
                        }
                        _ => None,
                    })
                    .collect();
                if content_text.is_empty() && tool_calls.is_empty() {
                    index += 1;
                    continue;
                }
                let mut object = Map::new();
                object.insert("role".into(), json!("assistant"));
                let content_value = if content_text.is_empty() && !tool_calls.is_empty() {
                    Value::Null
                } else {
                    Value::String(content_text)
                };
                object.insert("content".into(), content_value);
                if !tool_calls.is_empty() {
                    object.insert("tool_calls".into(), Value::Array(tool_calls));
                }
                if let Some((field, reasoning)) = openai_reasoning_replay(&blocks) {
                    object.insert(field, json!(reasoning));
                } else if flavor.requires_reasoning_content && thinking_enabled {
                    object.insert("reasoning_content".into(), json!(""));
                }
                messages.push(Value::Object(object));
                index += 1;
            }
            Role::Tool => {
                // Consume all consecutive tool messages so media from every
                // tool result in the run is collected into one follow-up user
                // message placed after the last tool message.
                let mut collected_media = Vec::new();
                while index < input.len() && input[index].role == Role::Tool {
                    for block in &input[index].content {
                        if let ContentBlock::ToolResult {
                            tool_call_id,
                            content,
                            ..
                        } = block
                        {
                            let mapped = map_openai_tool_result(content)?;
                            messages.push(json!({
                                "role": "tool",
                                "tool_call_id": tool_call_id,
                                "content": mapped.text,
                            }));
                            collected_media.extend(mapped.media);
                        }
                    }
                    index += 1;
                }
                if !collected_media.is_empty() {
                    let mut parts = Vec::with_capacity(collected_media.len() + 1);
                    parts.push(json!({"type": "text", "text": TOOL_MEDIA_CAPTION}));
                    parts.extend(collected_media);
                    messages.push(json!({"role": "user", "content": parts}));
                }
            }
        }
    }
    body.insert("messages".into(), Value::Array(messages));

    if !request.tools.is_empty() {
        let tools: Vec<Value> = request
            .tools
            .iter()
            .map(|tool| {
                json!({
                    "type": "function",
                    "function": {
                        "name": tool.name,
                        "description": tool.description,
                        "parameters": tool.parameters,
                    }
                })
            })
            .collect();
        body.insert("tools".into(), Value::Array(tools));
    }

    merge_extra(&mut body, request.params.extra.as_ref());

    Ok(Value::Object(body))
}

/// Thinking blocks captured from a stream record the field the provider used
/// (`reasoning_content`, `reasoning`, or `reasoning_text`) as their signature;
/// replay that text in the same field so reasoning-provider tool turns keep
/// context. Signatures from other providers are ignored.
fn openai_reasoning_replay(blocks: &[&ContentBlock]) -> Option<(String, String)> {
    let mut field: Option<String> = None;
    let mut texts = Vec::new();
    for block in blocks {
        if let ContentBlock::Thinking {
            thinking,
            signature: Some(signature),
        } = *block
            && matches!(
                signature.as_str(),
                "reasoning_content" | "reasoning" | "reasoning_text"
            )
            && !thinking.trim().is_empty()
        {
            field.get_or_insert_with(|| signature.clone());
            texts.push(thinking.as_str());
        }
    }
    field.map(|field| (field, texts.join("\n")))
}

fn openai_user_content(blocks: &[ContentBlock]) -> Result<Value, LoomError> {
    let all_text = blocks
        .iter()
        .all(|block| matches!(block, ContentBlock::Text { .. }));
    if all_text {
        return Ok(Value::String(join_text_blocks(blocks, "\n")));
    }
    let mut parts = Vec::new();
    for block in blocks {
        match block {
            ContentBlock::Text { text } => {
                parts.push(json!({"type": "text", "text": text}));
            }
            ContentBlock::Hint { hint } => {
                parts.push(json!({"type": "text", "text": hint}));
            }
            ContentBlock::Media {
                kind,
                media_type,
                source,
                ..
            } => {
                parts.push(openai_media_part(*kind, media_type, source)?);
            }
            _ => {}
        }
    }
    Ok(Value::Array(parts))
}

struct OpenAiToolContent {
    text: String,
    media: Vec<Value>,
}

fn map_openai_tool_result(content: &[ContentBlock]) -> Result<OpenAiToolContent, LoomError> {
    let mut media = Vec::new();
    collect_openai_media(content, &mut media)?;
    let raw_text = join_text_blocks(content, "\n");
    let text = if media.is_empty() {
        raw_text
    } else if raw_text.is_empty() {
        TOOL_MEDIA_REPLACEMENT.to_string()
    } else {
        format!("{raw_text}\n{TOOL_MEDIA_FOLLOWUP_NOTE}")
    };
    Ok(OpenAiToolContent { text, media })
}

fn collect_openai_media(blocks: &[ContentBlock], media: &mut Vec<Value>) -> Result<(), LoomError> {
    for block in blocks {
        match block {
            ContentBlock::Media {
                kind,
                media_type,
                source,
                ..
            } => media.push(openai_media_part(*kind, media_type, source)?),
            ContentBlock::ToolResult { content, .. } => {
                collect_openai_media(content, media)?;
            }
            _ => {}
        }
    }
    Ok(())
}

fn openai_media_part(
    kind: MediaKind,
    media_type: &str,
    source: &MediaSource,
) -> Result<Value, LoomError> {
    if kind != MediaKind::Image {
        return Err(unsupported_media(format!(
            "openai does not support {} media ({media_type})",
            media_kind_label(kind)
        )));
    }
    match source {
        MediaSource::Base64 { data } => Ok(json!({
            "type": "image_url",
            "image_url": {
                "url": format!("data:{media_type};base64,{}", crate::images::trimmed_base64(data))
            }
        })),
        MediaSource::Url { url } => Ok(json!({
            "type": "image_url",
            "image_url": { "url": url }
        })),
        MediaSource::Artifact(_) => Err(unsupported_media(format!(
            "media artifact for {media_type} must be resolved before calling openai"
        ))),
    }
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
struct OpenAiState {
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
    output_tokens: u64,
    cache_read_input_tokens: Option<u64>,
    cache_creation_input_tokens: Option<u64>,
    budget_units: Option<f64>,
    model: String,
}

impl OpenAiState {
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
        Usage {
            input_tokens: self.input_tokens,
            output_tokens: self.output_tokens,
            cache_read_input_tokens: self.cache_read_input_tokens,
            cache_creation_input_tokens: self.cache_creation_input_tokens,
            budget_units: self.budget_units,
        }
    }

    fn finalize(&self) -> Vec<ModelEvent> {
        let mut content = Vec::new();
        let mut block_ends = Vec::new();
        // A length cutoff can truncate tool-call JSON mid-stream; the core
        // replaces tool calls on MaxTokens messages with synthetic errors so
        // the model can retry instead of failing the whole stream.
        let truncated = matches!(self.stop_reason, Some(StopReason::MaxTokens));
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
                    let trimmed = tool_call.arguments.trim();
                    let arguments = if trimmed.is_empty() {
                        json!({})
                    } else {
                        match serde_json::from_str::<Value>(trimmed) {
                            Ok(value) => value,
                            Err(_) if truncated => json!({}),
                            Err(error) => {
                                return vec![ModelEvent::Error(stream_protocol_error(format!(
                                    "invalid tool arguments JSON: {error}"
                                )))];
                            }
                        }
                    };
                    let index = content.len();
                    content.push(ContentBlock::ToolCall {
                        id: tool_call.id.clone(),
                        name: tool_call.name.clone(),
                        arguments,
                    });
                    block_ends.push(ModelEvent::BlockEnd { index });
                }
            }
        }
        let Some(stop_reason) = self.stop_reason.clone() else {
            return vec![ModelEvent::Error(stream_protocol_error(
                "openai stream ended without a finish_reason",
            ))];
        };
        block_ends.push(ModelEvent::Message(Message {
            role: Role::Assistant,
            content,
            stop_reason: Some(stop_reason),
            usage: Some(self.usage()),
            provider: Some("openai".to_string()),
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
            return vec![ModelEvent::Error(stream_protocol_error(format!(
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
            state.cache_read_input_tokens = Some(cached);
        }
        if let Some(cache_write) = cache_write {
            state.cache_creation_input_tokens = Some(cache_write);
        }
        if let Some(prompt_tokens) = usage.get("prompt_tokens").and_then(Value::as_u64) {
            // OpenAI's prompt_tokens includes cached and cache-write tokens;
            // normalize to the Anthropic-style exclusive convention so context
            // and cost math add both back without double counting.
            state.input_tokens = prompt_tokens
                .saturating_sub(cached.unwrap_or(0))
                .saturating_sub(cache_write.unwrap_or(0));
        }
        if let Some(value) = usage.get("completion_tokens").and_then(Value::as_u64) {
            state.output_tokens = value;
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
                // use the first non-empty one so duplicated fields don't repeat.
                let reasoning = ["reasoning_content", "reasoning", "reasoning_text"]
                    .into_iter()
                    .find_map(|field| {
                        delta
                            .get(field)
                            .and_then(Value::as_str)
                            .filter(|value| !value.is_empty())
                            .map(|value| (field, value))
                    });
                if let Some((field, reasoning)) = reasoning {
                    let index = state.thinking_block();
                    if state.thinking_signature.is_none() {
                        state.thinking_signature = Some(field.to_string());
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
                        events.push(ModelEvent::Error(
                            stream_protocol_error(format!("openai stream finish_reason: {reason}"))
                                .with_provider_code(reason),
                        ));
                        return events;
                    }
                }
            }
        }
    }

    events
}
