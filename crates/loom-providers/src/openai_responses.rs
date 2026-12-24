use std::sync::Arc;
use std::time::Duration;

use loom_core::{
    ContentBlock, LoomError, MediaKind, MediaSource, Message, ModelProvider, ModelRequest,
    ModelStream, Role,
};
use serde_json::{Map, Value, json};

use crate::auth::{AuthProvider, AuthStyle, ProviderAuth};
use crate::catalog::{ModelCapabilities, ModelCatalog, StructuredOutputSupport, WireApi};
use crate::hooks::RequestHeaderHook;
use crate::images::OPENAI_MEDIA_LIMITS;
use crate::openai_responses_stream::ResponsesState;
use crate::params::{insert_responses_tool_choice, insert_top_p, merge_extra};
use crate::provider_core::ProviderCore;
use crate::shared::{
    ensure_json_object, json_f32, media_kind_label, outbound_blocks, reasoning_effort,
    unsupported_media,
};
use crate::transport::stream_sse;

pub(crate) const DEFAULT_BASE_URL: &str = "https://api.openai.com/v1";
const DEFAULT_PROVIDER_NAME: &str = "openai-responses";
/// Responses API rejects `max_output_tokens` values below this minimum.
const OPENAI_RESPONSES_MIN_OUTPUT_TOKENS: u32 = 16;

#[derive(Clone)]
pub struct OpenAiResponsesProvider {
    core: ProviderCore,
}

impl OpenAiResponsesProvider {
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
        Self { core }
    }

    pub fn from_env() -> Result<Self, LoomError> {
        match std::env::var("OPENAI_API_KEY") {
            Ok(api_key) if !api_key.trim().is_empty() => Ok(Self::from_api_key(api_key)),
            _ => Err(LoomError::config("OPENAI_API_KEY is not set or is empty")),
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

impl ModelProvider for OpenAiResponsesProvider {
    fn name(&self) -> &str {
        self.core.provider_name()
    }

    fn stream(&self, request: ModelRequest) -> ModelStream {
        let config = self.core.transport_config(
            &WireApi::OpenAiResponses,
            &request.model,
            "/responses",
            DEFAULT_PROVIDER_NAME,
            AuthStyle::Bearer,
            vec![("content-type", "application/json")],
            OPENAI_MEDIA_LIMITS,
        );
        let provider_name = config.provider_name.clone();
        let body_provider = provider_name.clone();
        stream_sse(
            config,
            request,
            move |req, caps| build_responses_request_for_provider(req, caps, &body_provider),
            move |req| ResponsesState::new(provider_name, req.model.clone()),
        )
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
    build_responses_request_for_provider(request, capabilities, DEFAULT_PROVIDER_NAME)
}

pub(crate) fn build_responses_request_for_provider(
    request: &ModelRequest,
    capabilities: Option<&ModelCapabilities>,
    provider_name: &str,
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
                map_responses_assistant(message, provider_name, &request.model, &mut input)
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
