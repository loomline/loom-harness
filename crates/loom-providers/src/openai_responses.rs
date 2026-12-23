use std::sync::Arc;
use std::time::Duration;

use loom_core::{
    ContentBlock, ErrorKind, LoomError, MediaKind, MediaSource, Message, ModelEvent, ModelProvider,
    ModelRequest, ModelStream, Role,
};
use serde_json::{Map, Value, json};
use tracing::Instrument;

use crate::auth::{AuthProvider, AuthStyle, ProviderAuth, apply_headers, prepare_request_headers};
use crate::catalog::{
    ModelCapabilities, ModelCatalog, StructuredOutputSupport, WireApi,
    validate_request_capabilities,
};
use crate::errors::{SendOutcome, classify_stream_read_error, maybe_refresh_on_401, send_once};
use crate::hooks::apply_header_hooks;
use crate::images::{OPENAI_MEDIA_LIMITS, validate_request_media};
use crate::openai_responses_stream::{ResponsesState, handle_responses_payload};
use crate::params::{insert_responses_tool_choice, insert_top_p, merge_extra};
use crate::shared::{
    NextOutcome, ensure_json_object, json_f32, media_kind_label,
    next_stream_or_cancel_with_timeout, outbound_blocks, reasoning_effort,
    stream_idle_timeout_error, stream_protocol_error, unsupported_media,
};
use crate::sse::SseDecoder;

const DEFAULT_BASE_URL: &str = "https://api.openai.com/v1";
/// Responses API rejects `max_output_tokens` values below this minimum.
const OPENAI_RESPONSES_MIN_OUTPUT_TOKENS: u32 = 16;

#[derive(Clone)]
pub struct OpenAiResponsesProvider {
    client: reqwest::Client,
    auth: ProviderAuth,
    auth_provider: Option<Arc<dyn AuthProvider>>,
    base_url: String,
    model_capabilities: Option<ModelCapabilities>,
    catalog: Option<ModelCatalog>,
    stream_idle_timeout: Option<Duration>,
    pub(crate) header_hooks: Vec<std::sync::Arc<dyn crate::hooks::RequestHeaderHook>>,
}

impl OpenAiResponsesProvider {
    pub fn new(api_key: impl Into<String>) -> Self {
        Self::from_api_key(api_key)
    }

    pub fn from_api_key(api_key: impl Into<String>) -> Self {
        Self {
            client: reqwest::Client::new(),
            auth: ProviderAuth::api_key(api_key),
            auth_provider: None,
            base_url: DEFAULT_BASE_URL.to_string(),
            model_capabilities: None,
            catalog: None,
            stream_idle_timeout: None,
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
                .get_by_key(&WireApi::OpenAiResponses, Some("openai-responses"), model)
                .or_else(|| catalog.get_by_key(&WireApi::OpenAiResponses, None, model))
                .or_else(|| catalog.get(model))
                .map(|info| info.effective_capabilities().clone())
        })
    }
}

impl ModelProvider for OpenAiResponsesProvider {
    fn name(&self) -> &str {
        "openai-responses"
    }

    fn stream(&self, request: ModelRequest) -> ModelStream {
        let client = self.client.clone();
        let auth = self.auth.clone();
        let auth_provider = self.auth_provider.clone();
        let base_url = self.base_url.clone();
        let capabilities = self.effective_capabilities(&request.model);
        let idle_timeout = self.stream_idle_timeout;
        let header_hooks = self.header_hooks.clone();

        Box::pin(async_stream::stream! {
            // Debug-level span: libraries only emit spans; the host installs
            // the subscriber/exporter and decides filtering.
            let request_span = tracing::debug_span!(
                "provider.request",
                provider = "openai-responses",
                model = %request.model,
                status = tracing::field::Empty,
            );
            if let Err(error) = validate_request_media(&request, OPENAI_MEDIA_LIMITS) {
                yield ModelEvent::Error(error);
                return;
            }
            if let Some(ref caps) = capabilities
                && let Err(error) = validate_request_capabilities(&request, caps)
            {
                yield ModelEvent::Error(error);
                return;
            }
            let body = match build_responses_request_with_capabilities(
                &request,
                capabilities.as_ref(),
            ) {
                Ok(body) => body,
                Err(error) => {
                    yield ModelEvent::Error(error);
                    return;
                }
            };
            let body_text = serde_json::to_string(&body).unwrap_or_else(|_| "{}".to_string());
            let url = format!("{}/responses", base_url.trim_end_matches('/'));
            let cancel = request.attempt.cancel.clone();
            let mut headers = match prepare_request_headers(
                &auth,
                auth_provider.as_ref(),
                &client,
                AuthStyle::Bearer,
                &[("content-type", "application/json")],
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
            if let Err(error) = apply_header_hooks(
                &header_hooks,
                "openai-responses",
                &request.model,
                &mut headers,
            ) {
                yield ModelEvent::Error(error);
                return;
            }

            // One attempt only: retries are owned by the core RetryMiddleware.
            let outcome = send_once("openai-responses", &cancel, || {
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

            let mut state = ResponsesState::new(request.model.clone());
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
                            let (events, done) = handle_responses_payload(&payload, &mut state);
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
                            let (events, done) = handle_responses_payload(&payload, &mut state);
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
                        let error = classify_stream_read_error("openai-responses", &error);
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
                    "openai-responses stream ended before response.completed",
                ));
            }
        })
    }
}

/// Map a `ModelRequest` into a Responses API request body. Messages become
/// input items: user messages are content-part arrays (`input_text` /
/// `input_image`), assistant text becomes an assistant `output_text` item,
/// assistant `ToolCall` blocks become flat `function_call` items keyed by
/// their call id, and tool results become `function_call_output` items whose
/// output is plain text or, when nested media is present, an input-part array.
pub fn build_responses_request(request: &ModelRequest) -> Result<Value, LoomError> {
    build_responses_request_with_capabilities(request, None)
}

/// Build a Responses API request body honoring effective model capabilities
/// for capability-driven `structured_output`.
pub fn build_responses_request_with_capabilities(
    request: &ModelRequest,
    capabilities: Option<&ModelCapabilities>,
) -> Result<Value, LoomError> {
    let mut body = Map::new();
    body.insert("model".into(), json!(request.model));
    body.insert("stream".into(), Value::Bool(true));
    // Stateless replay: reasoning continuity relies on encrypted reasoning
    // items carried in the transcript instead of server-side response storage.
    body.insert("store".into(), Value::Bool(false));
    if let Some(system) = &request.system
        && !system.is_empty()
    {
        body.insert("instructions".into(), Value::String(system.clone()));
    }
    if let Some(max_tokens) = request.params.max_tokens {
        body.insert(
            "max_output_tokens".into(),
            json!(max_tokens.max(OPENAI_RESPONSES_MIN_OUTPUT_TOKENS)),
        );
    }
    if let Some(temperature) = request.params.temperature {
        body.insert("temperature".into(), json_f32(temperature));
    }
    insert_top_p(&mut body, request.params.top_p);
    // The Responses API has no `stop` parameter; `params.stop` is intentionally
    // ignored and callers needing provider-specific options use `params.extra`.
    insert_responses_tool_choice(&mut body, request.params.tool_choice.as_ref());
    if let Some(thinking) = &request.params.thinking
        && thinking.enabled
    {
        body.insert(
            "reasoning".into(),
            json!({
                "effort": reasoning_effort(thinking.budget_tokens),
                "summary": "auto",
            }),
        );
        body.insert("include".into(), json!(["reasoning.encrypted_content"]));
    }
    let emit_native_schema =
        capabilities.is_none_or(|caps| caps.structured_output == StructuredOutputSupport::Native);
    if emit_native_schema && let Some(schema) = &request.params.response_schema {
        // Strict mode is left off so schemas with optional fields stay valid.
        body.insert(
            "text".into(),
            json!({
                "format": {
                    "type": "json_schema",
                    "name": "response",
                    "schema": schema,
                }
            }),
        );
    }

    let mut input = Vec::new();
    for message in request.all_messages() {
        match message.role {
            // Canonical system prompt travels in `instructions`; legacy
            // Role::System entries are dropped to avoid double-sending it.
            Role::System => {}
            Role::User => {
                if let Some(item) = responses_user_item(&message.content)? {
                    input.push(item);
                }
            }
            Role::Assistant => {
                map_responses_assistant(message, "openai-responses", &request.model, &mut input)
            }
            Role::Tool => map_responses_tool_results(&message.content, &mut input)?,
        }
    }
    body.insert("input".into(), Value::Array(input));

    if !request.tools.is_empty() {
        let tools: Vec<Value> = request
            .tools
            .iter()
            .map(|tool| {
                json!({
                    "type": "function",
                    "name": tool.name,
                    "description": tool.description,
                    "parameters": tool.parameters,
                })
            })
            .collect();
        body.insert("tools".into(), Value::Array(tools));
    }

    if let Some(cache_key) = request
        .prompt_cache_key
        .as_deref()
        .filter(|key| !key.is_empty())
    {
        body.insert("prompt_cache_key".into(), json!(cache_key));
    }

    merge_extra(&mut body, request.params.extra.as_ref());

    Ok(Value::Object(body))
}

fn responses_user_item(blocks: &[ContentBlock]) -> Result<Option<Value>, LoomError> {
    let mut parts = Vec::new();
    for block in blocks {
        match block {
            ContentBlock::Text { text } => {
                parts.push(json!({"type": "input_text", "text": text}));
            }
            ContentBlock::Hint { hint } => {
                parts.push(json!({"type": "input_text", "text": hint}));
            }
            ContentBlock::Media {
                kind,
                media_type,
                source,
                ..
            } => {
                parts.push(responses_media_part(*kind, media_type, source)?);
            }
            _ => {}
        }
    }
    if parts.is_empty() {
        Ok(None)
    } else {
        Ok(Some(json!({"role": "user", "content": parts})))
    }
}

fn reasoning_item_from_signature(signature: &str) -> Option<Value> {
    let value: Value = serde_json::from_str(signature).ok()?;
    let object = value.as_object()?;
    if object.get("type").and_then(Value::as_str) != Some("reasoning") {
        return None;
    }
    Some(value)
}

fn map_responses_assistant(message: &Message, provider: &str, model: &str, input: &mut Vec<Value>) {
    let blocks: Vec<&ContentBlock> = outbound_blocks(message, provider, model).collect();
    // Replay reasoning items before the assistant output so stateless requests
    // keep the reasoning context paired with the turn that produced it.
    for block in &blocks {
        if let ContentBlock::Thinking {
            signature: Some(signature),
            ..
        } = *block
            && let Some(item) = reasoning_item_from_signature(signature)
        {
            input.push(item);
        }
    }
    let mut texts = Vec::new();
    for block in &blocks {
        match block {
            ContentBlock::Text { text } => texts.push(text.clone()),
            ContentBlock::Hint { hint } => texts.push(hint.clone()),
            _ => {}
        }
    }
    if !texts.is_empty() {
        input.push(json!({
            "role": "assistant",
            "content": [{"type": "output_text", "text": texts.join("\n")}],
        }));
    }
    for block in &blocks {
        if let ContentBlock::ToolCall {
            id,
            name,
            arguments,
            ..
        } = *block
            && !id.trim().is_empty()
            && !name.trim().is_empty()
        {
            let arguments = serde_json::to_string(&ensure_json_object(arguments))
                .unwrap_or_else(|_| "{}".to_string());
            input.push(json!({
                "type": "function_call",
                "call_id": id,
                "name": name,
                "arguments": arguments,
            }));
        }
    }
}

fn map_responses_tool_results(
    blocks: &[ContentBlock],
    input: &mut Vec<Value>,
) -> Result<(), LoomError> {
    for block in blocks {
        if let ContentBlock::ToolResult {
            tool_call_id,
            content,
            ..
        } = block
        {
            input.push(json!({
                "type": "function_call_output",
                "call_id": tool_call_id,
                "output": responses_tool_output(content)?,
            }));
        }
    }
    Ok(())
}

fn responses_tool_output(blocks: &[ContentBlock]) -> Result<Value, LoomError> {
    let mut texts = Vec::new();
    let mut media = Vec::new();
    collect_tool_output(blocks, &mut texts, &mut media)?;
    if media.is_empty() {
        return Ok(Value::String(texts.join("\n")));
    }
    let mut parts = Vec::new();
    if !texts.is_empty() {
        parts.push(json!({"type": "input_text", "text": texts.join("\n")}));
    }
    parts.extend(media);
    Ok(Value::Array(parts))
}

fn collect_tool_output(
    blocks: &[ContentBlock],
    texts: &mut Vec<String>,
    media: &mut Vec<Value>,
) -> Result<(), LoomError> {
    for block in blocks {
        match block {
            ContentBlock::Text { text } => texts.push(text.clone()),
            ContentBlock::Hint { hint } => texts.push(hint.clone()),
            ContentBlock::Media {
                kind,
                media_type,
                source,
                ..
            } => media.push(responses_media_part(*kind, media_type, source)?),
            ContentBlock::ToolResult { content, .. } => {
                collect_tool_output(content, texts, media)?;
            }
            _ => {}
        }
    }
    Ok(())
}

fn responses_media_part(
    kind: MediaKind,
    media_type: &str,
    source: &MediaSource,
) -> Result<Value, LoomError> {
    if kind != MediaKind::Image {
        return Err(unsupported_media(format!(
            "openai-responses does not support {} media ({media_type})",
            media_kind_label(kind)
        )));
    }
    match source {
        MediaSource::Base64 { data } => Ok(json!({
            "type": "input_image",
            "image_url": format!("data:{media_type};base64,{}", crate::images::trimmed_base64(data)),
        })),
        MediaSource::Url { url } => Ok(json!({
            "type": "input_image",
            "image_url": url,
        })),
        MediaSource::Artifact(_) => Err(unsupported_media(format!(
            "media artifact for {media_type} must be resolved before calling openai-responses"
        ))),
    }
}
