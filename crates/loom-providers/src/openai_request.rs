//! OpenAI Chat Completions request shape and request body mapping.

use std::fmt;
use std::str::FromStr;

use loom_core::{ContentBlock, LoomError, MediaKind, MediaSource, Message, ModelRequest, Role};
use serde_json::{Map, Value, json};

use crate::params::{insert_openai_tool_choice, insert_stop_openai, insert_top_p, merge_extra};
use crate::shared::{
    ensure_json_object, join_text_blocks, join_text_blocks_iter, json_f32, media_kind_label,
    outbound_blocks, reasoning_effort, unsupported_media,
};

/// Chat-completions tool messages are text-only. When a tool result carries
/// media, the text stays in the tool message and the media moves into an
/// extra user message appended after the consecutive tool messages.
const TOOL_MEDIA_REPLACEMENT: &str = "(see attached image)";
const TOOL_MEDIA_FOLLOWUP_NOTE: &str = "(images attached in the following user message)";
const TOOL_MEDIA_CAPTION: &str = "(images attached from the preceding tool results)";

/// Chat Completions request-shape selection. `Auto` keeps the historical
/// base-url inference; explicit flavors let hosts behind gateways or
/// compatible backends choose the wire shape.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum OpenAiRequestFlavor {
    /// Infer from `base_url`: `api.openai.com` selects [`Self::OpenAi`],
    /// `deepseek.com` selects [`Self::DeepSeek`], other hosts are compatible.
    #[default]
    Auto,
    /// Official OpenAI Chat Completions shape.
    OpenAi,
    /// Generic OpenAI-compatible shape (`system` role, `max_tokens`).
    OpenAiCompatible,
    /// DeepSeek shape (`system` role, `max_tokens`, `reasoning_content` replay).
    DeepSeek,
}

impl OpenAiRequestFlavor {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::OpenAi => "openai",
            Self::OpenAiCompatible => "openai-compatible",
            Self::DeepSeek => "deepseek",
        }
    }

    /// Resolve `Auto` against `base_url` using the same host substring rules
    /// as the provider; explicit flavors are returned unchanged.
    pub fn resolve_for_base_url(self, base_url: &str) -> Self {
        match self {
            Self::Auto => {
                let lower = base_url.to_ascii_lowercase();
                if lower.contains("deepseek.com") {
                    Self::DeepSeek
                } else if lower.contains("api.openai.com") {
                    Self::OpenAi
                } else {
                    Self::OpenAiCompatible
                }
            }
            explicit => explicit,
        }
    }
}

impl fmt::Display for OpenAiRequestFlavor {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for OpenAiRequestFlavor {
    type Err = LoomError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let trimmed = value.trim();
        match trimmed.to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "openai" => Ok(Self::OpenAi),
            "openai-compatible" => Ok(Self::OpenAiCompatible),
            "deepseek" => Ok(Self::DeepSeek),
            _ => Err(LoomError::config(format!(
                "unknown OpenAI request flavor `{trimmed}` (expected auto, openai, openai-compatible, or deepseek)"
            ))),
        }
    }
}

/// Wire differences between OpenAI's own Chat Completions API and generic
/// OpenAI-compatible endpoints.
#[derive(Debug, Clone, Copy)]
pub(crate) struct OpenAiRequestShape {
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

impl OpenAiRequestShape {
    pub(crate) fn resolve(flavor: OpenAiRequestFlavor, base_url: &str) -> Self {
        match flavor {
            OpenAiRequestFlavor::Auto => {
                let lower = base_url.to_ascii_lowercase();
                let is_openai = lower.contains("api.openai.com");
                Self {
                    developer_role: is_openai,
                    max_completion_tokens: is_openai,
                    requires_reasoning_content: lower.contains("deepseek.com"),
                }
            }
            OpenAiRequestFlavor::OpenAi => Self {
                developer_role: true,
                max_completion_tokens: true,
                requires_reasoning_content: false,
            },
            OpenAiRequestFlavor::OpenAiCompatible => Self {
                developer_role: false,
                max_completion_tokens: false,
                requires_reasoning_content: false,
            },
            OpenAiRequestFlavor::DeepSeek => Self {
                developer_role: false,
                max_completion_tokens: false,
                requires_reasoning_content: true,
            },
        }
    }
}

pub fn build_openai_request(request: &ModelRequest) -> Result<Value, LoomError> {
    build_openai_request_with(
        request,
        OpenAiRequestShape::resolve(OpenAiRequestFlavor::OpenAi, ""),
    )
}

/// Build a Chat Completions request with an explicit wire flavor. `Auto`
/// without a base URL resolves to the generic compatible shape.
pub fn build_openai_request_with_flavor(
    request: &ModelRequest,
    flavor: OpenAiRequestFlavor,
) -> Result<Value, LoomError> {
    build_openai_request_with(request, OpenAiRequestShape::resolve(flavor, ""))
}

pub(crate) fn build_openai_request_with(
    request: &ModelRequest,
    flavor: OpenAiRequestShape,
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
    append_openai_messages(
        &request.messages,
        &request.model,
        flavor,
        thinking_enabled,
        &mut messages,
    )?;
    append_openai_messages(
        &request.ephemeral_tail,
        &request.model,
        flavor,
        thinking_enabled,
        &mut messages,
    )?;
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

fn append_openai_messages(
    input: &[Message],
    model: &str,
    flavor: OpenAiRequestShape,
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
                    outbound_blocks(message, "openai", model).collect();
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
    Ok(())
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
