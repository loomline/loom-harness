use loom_core::{ContentBlock, LoomError, MediaKind, MediaSource, Message, ModelRequest, Role};
use serde_json::{Map, Value, json};

use super::DEFAULT_PROVIDER_NAME;
use crate::catalog::{ModelCapabilities, StructuredOutputSupport};
use crate::params::{insert_responses_tool_choice, insert_top_p, merge_extra};
use crate::shared::{
    ensure_json_object, is_trusted_ephemeral, json_f32, media_kind_label, outbound_blocks,
    reasoning_effort, unsupported_media,
};
use crate::spec::CacheRetention;

/// Responses API rejects `max_output_tokens` values below this minimum.
const OPENAI_RESPONSES_MIN_OUTPUT_TOKENS: u32 = 16;

/// Map a `ModelRequest` into a Responses API request body. Messages become
/// input items: user messages are content-part arrays (`input_text` /
/// `input_image`), assistant text becomes an assistant `output_text` item,
/// assistant `ToolCall` blocks become flat `function_call` items keyed by
/// their call id, and tool results become `function_call_output` items whose
/// output is plain text or, when nested media is present, an input-part array.
pub fn build_openai_responses_request(request: &ModelRequest) -> Result<Value, LoomError> {
    build_openai_responses_request_with_capabilities(request, None)
}

/// Build a Responses API request body honoring effective model capabilities
/// for capability-driven `structured_output`.
pub fn build_openai_responses_request_with_capabilities(
    request: &ModelRequest,
    capabilities: Option<&ModelCapabilities>,
) -> Result<Value, LoomError> {
    build_openai_responses_request_with_options(request, capabilities, CacheRetention::Short, false)
}

/// Build a Responses API request body honoring effective model capabilities,
/// [`CacheRetention`], and endpoint `prompt_cache_retention` support.
pub fn build_openai_responses_request_with_options(
    request: &ModelRequest,
    capabilities: Option<&ModelCapabilities>,
    cache_retention: CacheRetention,
    supports_prompt_cache_retention: bool,
) -> Result<Value, LoomError> {
    build_openai_responses_request_with_options_and_developer(
        request,
        capabilities,
        cache_retention,
        supports_prompt_cache_retention,
        true,
    )
}

/// Like [`build_openai_responses_request_with_options`] with an explicit
/// `supports_developer_role` switch for third-party Responses gateways.
pub fn build_openai_responses_request_with_options_and_developer(
    request: &ModelRequest,
    capabilities: Option<&ModelCapabilities>,
    cache_retention: CacheRetention,
    supports_prompt_cache_retention: bool,
    supports_developer_role: bool,
) -> Result<Value, LoomError> {
    build_openai_responses_request_for_provider(
        request,
        capabilities,
        DEFAULT_PROVIDER_NAME,
        cache_retention,
        supports_prompt_cache_retention,
        supports_developer_role,
    )
}

pub(crate) fn build_openai_responses_request_for_provider(
    request: &ModelRequest,
    capabilities: Option<&ModelCapabilities>,
    provider_name: &str,
    cache_retention: CacheRetention,
    supports_prompt_cache_retention: bool,
    supports_developer_role: bool,
) -> Result<Value, LoomError> {
    let mut body = Map::new();
    body.insert("model".into(), json!(request.model));
    body.insert("stream".into(), Value::Bool(true));
    // Stateless replay: reasoning continuity relies on encrypted reasoning
    // items carried in the transcript instead of server-side response storage.
    body.insert("store".into(), Value::Bool(false));
    if let Some(system) = &request.system
        && !system.trim().is_empty()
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
    append_responses_messages(&request.messages, provider_name, &request.model, &mut input)?;
    append_responses_ephemeral_tail(
        &request.ephemeral_tail,
        provider_name,
        &request.model,
        supports_developer_role,
        &mut input,
    )?;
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

    if cache_retention != CacheRetention::None {
        if let Some(cache_key) = request
            .prompt_cache_key
            .as_deref()
            .filter(|key| !key.is_empty())
        {
            body.insert("prompt_cache_key".into(), json!(cache_key));
        }
        if cache_retention == CacheRetention::Long && supports_prompt_cache_retention {
            body.insert("prompt_cache_retention".into(), json!("24h"));
        }
    }

    merge_extra(&mut body, request.params.extra.as_ref());

    Ok(Value::Object(body))
}

fn append_responses_messages(
    messages: &[Message],
    provider_name: &str,
    model: &str,
    input: &mut Vec<Value>,
) -> Result<(), LoomError> {
    for message in messages {
        match message.role {
            // Canonical system prompt travels in `instructions`; legacy
            // Role::System entries are dropped to avoid double-sending it.
            Role::System => {}
            Role::User => {
                if let Some(item) = responses_user_item(&message.content, "user")? {
                    input.push(item);
                }
            }
            Role::Assistant => map_responses_assistant(message, provider_name, model, input),
            Role::Tool => map_responses_tool_results(&message.content, input)?,
        }
    }
    Ok(())
}

/// Append S3 ephemeral tail items strictly after S1+S2 so prefix caching
/// remains anchored. Only text-only S3 items with explicit
/// `ContextTrust::Trusted` provenance project as `"role": "developer"`;
/// untrusted, unattributed, or media-bearing S3 items fall back to `"role": "user"`.
fn append_responses_ephemeral_tail(
    ephemeral_tail: &[Message],
    provider_name: &str,
    model: &str,
    supports_developer_role: bool,
    input: &mut Vec<Value>,
) -> Result<(), LoomError> {
    for message in ephemeral_tail {
        if message.role == Role::User {
            let has_media = message
                .content
                .iter()
                .any(|block| matches!(block, ContentBlock::Media { .. }));
            let role = if supports_developer_role && !has_media && is_trusted_ephemeral(message) {
                "developer"
            } else {
                "user"
            };
            if let Some(item) = responses_user_item(&message.content, role)? {
                input.push(item);
            }
        } else {
            append_responses_messages(std::slice::from_ref(message), provider_name, model, input)?;
        }
    }
    Ok(())
}

fn responses_user_item(blocks: &[ContentBlock], role: &str) -> Result<Option<Value>, LoomError> {
    let mut parts = Vec::new();
    for block in blocks {
        match block {
            ContentBlock::Text { text } if !text.trim().is_empty() => {
                parts.push(json!({"type": "input_text", "text": text}));
            }
            ContentBlock::Hint { hint } if !hint.trim().is_empty() => {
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
        Ok(Some(json!({"role": role, "content": parts})))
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
            ContentBlock::Text { text } if !text.trim().is_empty() => texts.push(text.clone()),
            ContentBlock::Hint { hint } if !hint.trim().is_empty() => texts.push(hint.clone()),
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
            ContentBlock::Text { text } if !text.trim().is_empty() => texts.push(text.clone()),
            ContentBlock::Hint { hint } if !hint.trim().is_empty() => texts.push(hint.clone()),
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
