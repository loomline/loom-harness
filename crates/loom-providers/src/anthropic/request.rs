//! Anthropic Messages request body mapping and S2-anchored prompt caching.

use loom_core::{ContentBlock, LoomError, MediaKind, MediaSource, Message, ModelRequest, Role};
use serde_json::{Map, Value, json};

use super::REDACTED_THINKING_TEXT;
use crate::catalog::{ModelCapabilities, StructuredOutputSupport};
use crate::params::{insert_anthropic_tool_choice, insert_stop, insert_top_p, merge_extra};
use crate::shared::{
    ensure_json_object, json_f32, media_kind_label, outbound_blocks, unsupported_media,
};
use crate::spec::CacheRetention;

const DEFAULT_MAX_TOKENS: u32 = 4096;
const DEFAULT_THINKING_BUDGET: u32 = 1024;
const PDF_MEDIA_TYPE: &str = "application/pdf";
/// Anthropic rejects requests carrying more than four `cache_control` markers.
const MAX_CACHE_BREAKPOINTS: usize = 4;
/// Anthropic rejects media inside error tool results, so detached media is
/// re-attached after all tool_result blocks with this caption.
const DETACHED_MEDIA_CAPTION: &str = "(media from failed tool results is attached here)";

fn cache_retention_from_bool(prompt_cache: bool) -> CacheRetention {
    if prompt_cache {
        CacheRetention::Short
    } else {
        CacheRetention::None
    }
}

fn cache_control_value(retention: CacheRetention) -> Option<Value> {
    match retention {
        CacheRetention::None => None,
        CacheRetention::Short => Some(json!({"type": "ephemeral"})),
        CacheRetention::Long => Some(json!({"type": "ephemeral", "ttl": "1h"})),
    }
}

pub fn build_anthropic_messages_request(request: &ModelRequest) -> Result<Value, LoomError> {
    build_anthropic_messages_request_with_cache(request, false)
}

/// Build an Anthropic Messages request, optionally adding ephemeral prompt
/// cache breakpoints. Caching uses up to three breakpoints: the last entry of
/// `tools` (when tools are present), the rendered `system` prompt (as a single
/// text block array when non-empty), and the last allowed content block of the
/// S1+S2 transcript (`request.messages`).
///
/// The message breakpoint is placed before mapping `request.ephemeral_tail`
/// (S3) so consecutive S2 and S3 `"user"` messages still merge cleanly while
/// keeping `cache_control` pinned to S2 (never on ephemeral S3 blocks).
/// Non-cached requests keep the plain string system field and unchanged
/// message objects.
///
/// `ModelParams::response_schema` is intentionally ignored: the Messages API
/// has no native schema-constrained output mode, so structured output relies
/// on the schema-carrying fallback tool provided by `Agent::run_structured`.
pub fn build_anthropic_messages_request_with_cache(
    request: &ModelRequest,
    prompt_cache: bool,
) -> Result<Value, LoomError> {
    build_anthropic_messages_request_with_capabilities(request, prompt_cache, None)
}

/// Build an Anthropic Messages request with optional prompt caching and
/// effective model capabilities. Native `output_format` is emitted only when
/// `capabilities` declares [`StructuredOutputSupport::Native`]; otherwise
/// structured output relies on `loom_structured`'s `final_answer` tool
/// fallback.
pub fn build_anthropic_messages_request_with_capabilities(
    request: &ModelRequest,
    prompt_cache: bool,
    capabilities: Option<&ModelCapabilities>,
) -> Result<Value, LoomError> {
    build_anthropic_messages_request_with_retention(
        request,
        cache_retention_from_bool(prompt_cache),
        capabilities,
    )
}

/// Build an Anthropic Messages request with explicit [`CacheRetention`]
/// (`None`, `Short` = 5m ephemeral, `Long` = 1h ephemeral) and effective model
/// capabilities.
pub fn build_anthropic_messages_request_with_retention(
    request: &ModelRequest,
    cache_retention: CacheRetention,
    capabilities: Option<&ModelCapabilities>,
) -> Result<Value, LoomError> {
    build_anthropic_messages_request_for_provider(
        request,
        cache_retention,
        capabilities,
        "anthropic",
    )
}

pub(crate) fn build_anthropic_messages_request_for_provider(
    request: &ModelRequest,
    cache_retention: CacheRetention,
    capabilities: Option<&ModelCapabilities>,
    provider_name: &str,
) -> Result<Value, LoomError> {
    let cache_control = cache_control_value(cache_retention);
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
    // Anchor the message cache breakpoint on S1+S2 BEFORE appending S3
    // `ephemeral_tail` so merged trailing user content keeps `cache_control`
    // pinned to the last stable S2 block rather than mutating S3 reminders.
    // When `skip_cache_write` is set (for example one-shot compaction
    // summarization), anchor one non-system S2 message earlier so the request
    // reads the warm session prefix without writing a throwaway cache entry.
    if let Some(cache_control) = cache_control.as_ref() {
        if request.skip_cache_write {
            if let Some(last_idx) = request
                .messages
                .iter()
                .rposition(|message| message.role != Role::System)
            {
                map_anthropic_messages(
                    &request.messages[..last_idx],
                    provider_name,
                    &request.model,
                    &mut mapped_messages,
                )?;
                if !mapped_messages.is_empty() {
                    add_last_message_cache_breakpoint(&mut mapped_messages, cache_control);
                }
                map_anthropic_messages(
                    &request.messages[last_idx..],
                    provider_name,
                    &request.model,
                    &mut mapped_messages,
                )?;
            }
        } else {
            map_anthropic_messages(
                &request.messages,
                provider_name,
                &request.model,
                &mut mapped_messages,
            )?;
            add_last_message_cache_breakpoint(&mut mapped_messages, cache_control);
        }
    } else {
        map_anthropic_messages(
            &request.messages,
            provider_name,
            &request.model,
            &mut mapped_messages,
        )?;
    }
    map_anthropic_messages(
        &request.ephemeral_tail,
        provider_name,
        &request.model,
        &mut mapped_messages,
    )?;

    if let Some(system) = &request.system
        && !system.trim().is_empty()
    {
        if let Some(cache_control) = cache_control.as_ref() {
            body.insert(
                "system".into(),
                json!([{
                    "type": "text",
                    "text": system,
                    "cache_control": cache_control,
                }]),
            );
        } else {
            body.insert("system".into(), Value::String(system.clone()));
        }
    }

    let messages: Vec<Value> = mapped_messages
        .into_iter()
        .map(|(role, content)| json!({"role": role, "content": content}))
        .collect();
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
        if let Some(cache_control) = cache_control.as_ref()
            && let Some(last_tool) = tools.last_mut().and_then(Value::as_object_mut)
        {
            last_tool.insert("cache_control".into(), cache_control.clone());
        }
        body.insert("tools".into(), Value::Array(tools));
    }

    if capabilities.is_some_and(|caps| caps.structured_output == StructuredOutputSupport::Native)
        && let Some(schema) = &request.params.response_schema
    {
        body.insert(
            "output_format".into(),
            json!({
                "type": "json_schema",
                "schema": schema,
            }),
        );
    }

    merge_extra(&mut body, request.params.extra.as_ref());
    enforce_max_cache_breakpoints(&mut body);

    Ok(Value::Object(body))
}

fn map_anthropic_messages(
    source: &[Message],
    provider_name: &str,
    model: &str,
    mapped_messages: &mut Vec<(String, Vec<Value>)>,
) -> Result<(), LoomError> {
    let mut message_index = 0;
    while message_index < source.len() {
        let message = &source[message_index];
        match message.role {
            // v2 carries the canonical system prompt in `ModelRequest::system`;
            // legacy `Role::System` entries are ignored to avoid double-sending it.
            Role::System => {
                message_index += 1;
            }
            Role::User => {
                let mut mapped = map_anthropic_user_blocks(&message.content, true)?;
                append_detached_media(&mut mapped.content, mapped.detached_media);
                push_mapped_message(mapped_messages, "user", mapped.content);
                message_index += 1;
            }
            Role::Tool => {
                // Consecutive tool messages merge into one user message with
                // every tool_result first and detached media captions afterward.
                let mut tool_results = Vec::new();
                let mut other_content = Vec::new();
                let mut detached_media = Vec::new();
                while message_index < source.len() && source[message_index].role == Role::Tool {
                    let mapped = map_anthropic_user_blocks(&source[message_index].content, false)?;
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
                push_mapped_message(mapped_messages, "user", content);
            }
            Role::Assistant => {
                let mut content = Vec::new();
                for block in outbound_blocks(message, provider_name, model) {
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
                        } if thinking == REDACTED_THINKING_TEXT && !signature.trim().is_empty() => {
                            content.push(json!({
                                "type": "redacted_thinking",
                                "data": signature,
                            }));
                        }
                        ContentBlock::Thinking {
                            thinking,
                            signature: Some(signature),
                        } if !signature.trim().is_empty() => {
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
                            ..
                        } if !id.trim().is_empty() && !name.trim().is_empty() => {
                            content.push(json!({
                                "type": "tool_use",
                                "id": id,
                                "name": name,
                                "input": ensure_json_object(arguments),
                            }));
                        }
                        _ => {}
                    }
                }
                push_mapped_message(mapped_messages, "assistant", content);
                message_index += 1;
            }
        }
    }
    Ok(())
}

/// Anthropic only accepts `cache_control` on text/image/document/tool_result
/// (and the server-tool mutation blocks) inside user/system turns. Walk back
/// from the end of the S1+S2 transcript to the last allowed block so trailing
/// assistant content (including thinking and tool_use) is never marked.
fn add_last_message_cache_breakpoint(messages: &mut [(String, Vec<Value>)], cache_control: &Value) {
    for (role, content) in messages.iter_mut().rev() {
        if role != "user" && role != "system" {
            continue;
        }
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
            block.insert("cache_control".into(), cache_control.clone());
            return;
        }
    }
}

fn count_cache_controls_in_value(value: &Value) -> usize {
    match value {
        Value::Object(obj) => {
            let self_count = usize::from(obj.contains_key("cache_control"));
            self_count + obj.get("content").map_or(0, count_cache_controls_in_value)
        }
        Value::Array(items) => items.iter().map(count_cache_controls_in_value).sum(),
        _ => 0,
    }
}

fn count_total_cache_breakpoints(body: &Map<String, Value>) -> usize {
    usize::from(body.contains_key("cache_control"))
        + ["system", "tools", "messages"]
            .into_iter()
            .filter_map(|key| body.get(key))
            .map(count_cache_controls_in_value)
            .sum::<usize>()
}

fn strip_cache_controls_in_value(value: &mut Value, remaining: &mut usize) {
    if *remaining == 0 {
        return;
    }
    match value {
        Value::Object(obj) => {
            if obj.remove("cache_control").is_some() {
                *remaining -= 1;
                if *remaining == 0 {
                    return;
                }
            }
            if let Some(content) = obj.get_mut("content") {
                strip_cache_controls_in_value(content, remaining);
            }
        }
        Value::Array(items) => {
            for item in items {
                strip_cache_controls_in_value(item, remaining);
                if *remaining == 0 {
                    return;
                }
            }
        }
        _ => {}
    }
}

/// Ensure the final wire body (after `merge_extra`) never exceeds Anthropic's
/// 4-breakpoint limit. Excess markers are stripped oldest-first from
/// `messages`, then `tools`, then `system`, then top-level `cache_control`,
/// preserving `system`, `tools`, and the most recent message breakpoints
/// whenever possible.
fn enforce_max_cache_breakpoints(body: &mut Map<String, Value>) {
    let total = count_total_cache_breakpoints(body);
    if total <= MAX_CACHE_BREAKPOINTS {
        return;
    }
    let excess = total - MAX_CACHE_BREAKPOINTS;
    let mut remaining = excess;
    for section in ["messages", "tools", "system"] {
        if remaining == 0 {
            break;
        }
        if let Some(value) = body.get_mut(section) {
            strip_cache_controls_in_value(value, &mut remaining);
        }
    }
    if remaining > 0 && body.remove("cache_control").is_some() {
        remaining -= 1;
    }
    tracing::warn!(
        total_breakpoints = total,
        stripped_breakpoints = excess - remaining,
        max_breakpoints = MAX_CACHE_BREAKPOINTS,
        "stripped excess Anthropic cache_control breakpoints after extra body merge"
    );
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
