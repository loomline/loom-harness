//! OpenAI Chat Completions request body mapping driven by [`OpenAiChatCompat`].

use loom_core::{ContentBlock, LoomError, MediaKind, MediaSource, Message, ModelRequest, Role};
use serde_json::{Map, Value, json};

use super::DEFAULT_PROVIDER_NAME;
pub use super::compat::{MaxTokensField, OpenAiChatCompat};
use crate::catalog::{ModelCapabilities, StructuredOutputSupport};
use crate::params::{insert_openai_tool_choice, insert_stop_openai, insert_top_p, merge_extra};
use crate::shared::{
    ensure_json_object, join_text_blocks, join_text_blocks_iter, json_f32, media_kind_label,
    outbound_blocks, reasoning_effort, text_of_block, unsupported_media,
};
use crate::spec::CacheRetention;

/// Chat-completions tool messages are text-only. When a tool result carries
/// media, the text stays in the tool message and the media moves into an
/// extra user message appended after the consecutive tool messages.
const TOOL_MEDIA_REPLACEMENT: &str = "(see attached image)";
const TOOL_MEDIA_FOLLOWUP_NOTE: &str = "(images attached in the following user message)";
const TOOL_MEDIA_CAPTION: &str = "(images attached from the preceding tool results)";

pub fn build_openai_chat_request(request: &ModelRequest) -> Result<Value, LoomError> {
    build_openai_chat_request_with_compat(request, &OpenAiChatCompat::openai_default())
}

/// Build a Chat Completions request with explicit [`OpenAiChatCompat`] switches.
pub fn build_openai_chat_request_with_compat(
    request: &ModelRequest,
    compat: &OpenAiChatCompat,
) -> Result<Value, LoomError> {
    build_openai_chat_request_with_options(request, compat, None)
}

/// Build a Chat Completions request with explicit [`OpenAiChatCompat`] switches
/// and optional effective model capabilities (for capability-driven
/// `structured_output`).
pub fn build_openai_chat_request_with_options(
    request: &ModelRequest,
    compat: &OpenAiChatCompat,
    capabilities: Option<&ModelCapabilities>,
) -> Result<Value, LoomError> {
    build_openai_chat_request_with_retention(request, compat, capabilities, CacheRetention::Short)
}

/// Build a Chat Completions request with explicit [`OpenAiChatCompat`] switches,
/// optional effective model capabilities, and [`CacheRetention`].
pub fn build_openai_chat_request_with_retention(
    request: &ModelRequest,
    compat: &OpenAiChatCompat,
    capabilities: Option<&ModelCapabilities>,
    cache_retention: CacheRetention,
) -> Result<Value, LoomError> {
    build_openai_chat_request_for_provider(
        request,
        compat,
        capabilities,
        DEFAULT_PROVIDER_NAME,
        cache_retention,
    )
}

pub(crate) fn build_openai_chat_request_for_provider(
    request: &ModelRequest,
    compat: &OpenAiChatCompat,
    capabilities: Option<&ModelCapabilities>,
    provider_name: &str,
    cache_retention: CacheRetention,
) -> Result<Value, LoomError> {
    let emit_cache_control = compat.cache_control_format && cache_retention != CacheRetention::None;
    let mut body = Map::new();
    body.insert("model".into(), json!(request.model));
    body.insert("stream".into(), Value::Bool(true));
    if compat.usage_in_streaming {
        body.insert("stream_options".into(), json!({"include_usage": true}));
    }
    if let Some(max_tokens) = request.params.max_tokens {
        let field = match compat.max_tokens_field {
            MaxTokensField::MaxCompletionTokens => "max_completion_tokens",
            MaxTokensField::MaxTokens => "max_tokens",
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
    if let Some(thinking) = &request.params.thinking {
        if thinking.enabled && compat.reasoning_effort {
            // Chat completions expose a single reasoning-effort lever; derive it
            // from the configured thinking budget.
            body.insert(
                "reasoning_effort".into(),
                json!(reasoning_effort(thinking.budget_tokens)),
            );
        }
        if let Some(format) = compat
            .thinking_format
            .as_deref()
            .map(str::trim)
            .filter(|f| !f.is_empty())
        {
            match format {
                "thinking" => {
                    body.insert(
                        "thinking".into(),
                        json!({"type": if thinking.enabled { "enabled" } else { "disabled" }}),
                    );
                }
                other => {
                    body.insert(other.into(), Value::Bool(thinking.enabled));
                }
            }
        }
    }
    let emit_native_schema =
        capabilities.is_none_or(|caps| caps.structured_output == StructuredOutputSupport::Native);
    if emit_native_schema && let Some(schema) = &request.params.response_schema {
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
        && !system.trim().is_empty()
    {
        let role = if thinking_enabled && compat.supports_developer_role {
            "developer"
        } else {
            "system"
        };
        let content = if compat.cache_control_format {
            if emit_cache_control {
                json!([{
                    "type": "text",
                    "text": system,
                    "cache_control": {"type": "ephemeral"},
                }])
            } else {
                json!([{
                    "type": "text",
                    "text": system,
                }])
            }
        } else {
            Value::String(system.clone())
        };
        messages.push(json!({"role": role, "content": content}));
    }
    append_openai_messages(
        &request.messages,
        provider_name,
        &request.model,
        compat,
        thinking_enabled,
        &mut messages,
    )?;
    if emit_cache_control {
        add_last_message_cache_breakpoint(&mut messages);
    }
    append_openai_ephemeral_tail(
        &request.ephemeral_tail,
        provider_name,
        &request.model,
        compat,
        thinking_enabled,
        &mut messages,
    )?;
    body.insert("messages".into(), Value::Array(messages));

    if !request.tools.is_empty() {
        let mut tools: Vec<Value> = request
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
        if emit_cache_control
            && let Some(last_tool) = tools.last_mut().and_then(Value::as_object_mut)
        {
            last_tool.insert("cache_control".into(), json!({"type": "ephemeral"}));
        }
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
        if cache_retention == CacheRetention::Long && compat.supports_prompt_cache_retention {
            body.insert("prompt_cache_retention".into(), json!("24h"));
        }
    }

    merge_extra(&mut body, request.params.extra.as_ref());

    Ok(Value::Object(body))
}

fn add_last_message_cache_breakpoint(messages: &mut [Value]) {
    for message in messages.iter_mut().rev() {
        let Some(object) = message.as_object_mut() else {
            continue;
        };
        let role = object.get("role").and_then(Value::as_str).unwrap_or("");
        if role != "user" && role != "system" && role != "developer" && role != "tool" {
            continue;
        }
        let Some(content) = object.get_mut("content") else {
            continue;
        };
        match content {
            Value::String(text) if !text.trim().is_empty() => {
                let text = text.clone();
                *content = json!([{
                    "type": "text",
                    "text": text,
                    "cache_control": {"type": "ephemeral"},
                }]);
                return;
            }
            Value::Array(parts) => {
                for part in parts.iter_mut().rev() {
                    let Some(part_obj) = part.as_object_mut() else {
                        continue;
                    };
                    if part_obj.contains_key("cache_control") {
                        continue;
                    }
                    if part_obj.get("type").and_then(Value::as_str) != Some("text") {
                        continue;
                    }
                    if part_obj
                        .get("text")
                        .and_then(Value::as_str)
                        .is_none_or(|text| text.trim().is_empty())
                    {
                        continue;
                    }
                    part_obj.insert("cache_control".into(), json!({"type": "ephemeral"}));
                    return;
                }
            }
            _ => {}
        }
    }
}

fn has_media_block(blocks: &[ContentBlock]) -> bool {
    blocks
        .iter()
        .any(|block| matches!(block, ContentBlock::Media { .. }))
}

fn push_assistant_separator_if_needed(messages: &mut Vec<Value>, compat: &OpenAiChatCompat) {
    if compat.assistant_after_tool_result
        && messages
            .last()
            .and_then(|msg| msg.get("role"))
            .and_then(Value::as_str)
            == Some("tool")
    {
        messages.push(json!({"role": "assistant", "content": ""}));
    }
}

fn is_empty_openai_content(content: &Value) -> bool {
    match content {
        Value::String(text) => text.trim().is_empty(),
        Value::Array(parts) => parts.is_empty(),
        _ => false,
    }
}

fn append_openai_ephemeral_tail(
    input: &[Message],
    provider_name: &str,
    model: &str,
    compat: &OpenAiChatCompat,
    thinking_enabled: bool,
    messages: &mut Vec<Value>,
) -> Result<(), LoomError> {
    if input.is_empty() {
        return Ok(());
    }
    if compat.supports_developer_role {
        for message in input {
            if message.role == Role::User && !has_media_block(&message.content) {
                let content = openai_user_content(&message.content, compat.cache_control_format)?;
                if !is_empty_openai_content(&content) {
                    messages.push(json!({"role": "developer", "content": content}));
                }
            } else {
                append_openai_messages(
                    std::slice::from_ref(message),
                    provider_name,
                    model,
                    compat,
                    thinking_enabled,
                    messages,
                )?;
            }
        }
        return Ok(());
    }

    let mut pending_text_blocks: Vec<ContentBlock> = Vec::new();
    let flush_pending =
        |pending: &mut Vec<ContentBlock>, messages: &mut Vec<Value>| -> Result<(), LoomError> {
            if pending.is_empty() {
                return Ok(());
            }
            let content = openai_user_content(pending, compat.cache_control_format)?;
            pending.clear();
            if !is_empty_openai_content(&content) {
                push_assistant_separator_if_needed(messages, compat);
                messages.push(json!({"role": "user", "content": content}));
            }
            Ok(())
        };

    for message in input {
        if message.role == Role::User && !has_media_block(&message.content) {
            for block in &message.content {
                if let Some(text) = text_of_block(block)
                    && !text.trim().is_empty()
                {
                    pending_text_blocks.push(ContentBlock::text(text.to_string()));
                }
            }
        } else {
            flush_pending(&mut pending_text_blocks, messages)?;
            append_openai_messages(
                std::slice::from_ref(message),
                provider_name,
                model,
                compat,
                thinking_enabled,
                messages,
            )?;
        }
    }
    flush_pending(&mut pending_text_blocks, messages)?;
    Ok(())
}

fn append_openai_messages(
    input: &[Message],
    provider_name: &str,
    model: &str,
    compat: &OpenAiChatCompat,
    thinking_enabled: bool,
    messages: &mut Vec<Value>,
) -> Result<(), LoomError> {
    let mut index = 0;
    while index < input.len() {
        let message = &input[index];
        match message.role {
            Role::System => {
                index += 1;
            }
            Role::User => {
                let content = openai_user_content(&message.content, compat.cache_control_format)?;
                if !is_empty_openai_content(&content) {
                    // Enforce `assistant_after_tool_result` at wire-emission
                    // time so `tool -> user` transitions across S2 -> S3 (and
                    // across skipped empty/system messages) always receive the
                    // separator without adding a spurious trailing assistant.
                    push_assistant_separator_if_needed(messages, compat);
                    messages.push(json!({"role": "user", "content": content}));
                }
                index += 1;
            }
            Role::Assistant => {
                let blocks: Vec<&ContentBlock> =
                    outbound_blocks(message, provider_name, model).collect();
                let content_text = join_text_blocks_iter(blocks.iter().copied(), "\n");
                let tool_calls: Vec<Value> = blocks
                    .iter()
                    .filter_map(|block| match *block {
                        ContentBlock::ToolCall {
                            id,
                            name,
                            arguments,
                            ..
                        } if !id.trim().is_empty() && !name.trim().is_empty() => {
                            let arguments = serde_json::to_string(&ensure_json_object(arguments))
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
                let configured_reasoning = compat
                    .reasoning_field
                    .as_deref()
                    .map(str::trim)
                    .filter(|field| !field.is_empty());
                if let Some((field, reasoning)) =
                    openai_reasoning_replay(&blocks, configured_reasoning)
                {
                    object.insert(field, json!(reasoning));
                } else if let Some(field) = configured_reasoning
                    && thinking_enabled
                {
                    object.insert(field.to_string(), json!(""));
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
                            tool_name,
                            content,
                            ..
                        } = block
                        {
                            let mapped = map_openai_tool_result(content)?;
                            let mut tool_msg = Map::new();
                            tool_msg.insert("role".into(), json!("tool"));
                            tool_msg.insert("tool_call_id".into(), json!(tool_call_id));
                            if compat.tool_result_name
                                && let Some(name) = tool_name
                                    .as_deref()
                                    .map(str::trim)
                                    .filter(|name| !name.is_empty())
                            {
                                tool_msg.insert("name".into(), json!(name));
                            }
                            let tool_content =
                                if compat.cache_control_format && !mapped.text.trim().is_empty() {
                                    json!([{"type": "text", "text": mapped.text}])
                                } else {
                                    json!(mapped.text)
                                };
                            tool_msg.insert("content".into(), tool_content);
                            messages.push(Value::Object(tool_msg));
                            collected_media.extend(mapped.media);
                        }
                    }
                    index += 1;
                }
                if !collected_media.is_empty() {
                    push_assistant_separator_if_needed(messages, compat);
                    let mut parts = Vec::with_capacity(collected_media.len() + 1);
                    parts.push(json!({"type": "text", "text": TOOL_MEDIA_CAPTION}));
                    parts.extend(collected_media);
                    messages.push(json!({"role": "user", "content": parts}));
                }
            }
        }
    }
    Ok(())
}

/// Thinking blocks captured from a stream record the field the provider used
/// (`reasoning_content`, `reasoning`, or `reasoning_text`) as their signature;
/// replay that text in the same field (or the explicitly configured
/// `reasoning_field`) so reasoning-provider tool turns keep context.
/// Signatures from other providers are ignored.
fn openai_reasoning_replay(
    blocks: &[&ContentBlock],
    configured_field: Option<&str>,
) -> Option<(String, String)> {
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
            field.get_or_insert_with(|| {
                configured_field
                    .map(str::to_string)
                    .unwrap_or_else(|| signature.clone())
            });
            texts.push(thinking.as_str());
        }
    }
    field.map(|field| (field, texts.join("\n")))
}

fn openai_user_content(
    blocks: &[ContentBlock],
    cache_control_format: bool,
) -> Result<Value, LoomError> {
    let all_text = blocks
        .iter()
        .all(|block| matches!(block, ContentBlock::Text { .. }));
    if !cache_control_format && all_text {
        return Ok(Value::String(join_text_blocks(blocks, "\n")));
    }
    let mut parts = Vec::new();
    for block in blocks {
        match block {
            ContentBlock::Text { text } if !text.trim().is_empty() => {
                parts.push(json!({"type": "text", "text": text}));
            }
            ContentBlock::Hint { hint } if !hint.trim().is_empty() => {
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
