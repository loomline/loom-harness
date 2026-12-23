use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;

use crate::artifact::ArtifactRef;
use crate::error::{ErrorKind, LoomError};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaKind {
    Image,
    Audio,
    Video,
    File,
}

/// Whether context was authored by the host/user or supplied by an untrusted
/// source (for example extension-provided goal text).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextTrust {
    Trusted,
    Untrusted,
}

/// Attribution for messages and request-only context items. Provider adapters
/// ignore it and keep encoding role/content only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageProvenance {
    pub source: String,
    pub trust: ContextTrust,
    pub kind: String,
}

/// Where a media block's bytes live. `Artifact` references a stored blob so
/// large attachments are not duplicated in the transcript.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum MediaSource {
    Base64 { data: String },
    Url { url: String },
    Artifact(ArtifactRef),
}

#[derive(Debug, Clone, PartialEq)]
pub enum ContentBlock {
    Text {
        text: String,
    },
    Thinking {
        thinking: String,
        signature: Option<String>,
    },
    ToolCall {
        id: String,
        name: String,
        arguments: serde_json::Value,
        arguments_error: Option<String>,
    },
    ToolResult {
        tool_call_id: String,
        tool_name: Option<String>,
        content: Vec<ContentBlock>,
        is_error: bool,
        /// `true` when this result was synthesized by the harness (for example
        /// to close an interrupted tool call during normalization) rather than
        /// produced by a real tool execution.
        synthetic: bool,
    },
    Media {
        kind: MediaKind,
        media_type: String,
        source: MediaSource,
        name: Option<String>,
    },
    Hint {
        hint: String,
    },
    Custom {
        kind: String,
        data: serde_json::Value,
    },
}

/// Wire mirror of [`ContentBlock`] used by the custom `Deserialize` to also
/// accept the legacy `{"type":"image","media_type":..,"data":..}` shape.
#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum RawContentBlock {
    Text {
        text: String,
    },
    Thinking {
        thinking: String,
        #[serde(default)]
        signature: Option<String>,
    },
    ToolCall {
        id: String,
        name: String,
        arguments: serde_json::Value,
        #[serde(default)]
        arguments_error: Option<String>,
    },
    ToolResult {
        tool_call_id: String,
        #[serde(default)]
        tool_name: Option<String>,
        content: Vec<ContentBlock>,
        #[serde(default)]
        is_error: bool,
        #[serde(default)]
        synthetic: bool,
    },
    Media {
        kind: MediaKind,
        media_type: String,
        source: MediaSource,
        #[serde(default)]
        name: Option<String>,
    },
    Hint {
        hint: String,
    },
    Custom {
        kind: String,
        data: serde_json::Value,
    },
}

impl<'de> Deserialize<'de> for ContentBlock {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = Value::deserialize(deserializer)?;
        if value.get("type").and_then(Value::as_str) == Some("image") {
            #[derive(Deserialize)]
            struct LegacyImage {
                media_type: String,
                #[serde(default)]
                data: String,
            }
            let legacy: LegacyImage =
                serde_json::from_value(value).map_err(serde::de::Error::custom)?;
            return Ok(ContentBlock::image(legacy.media_type, legacy.data));
        }
        let raw: RawContentBlock =
            serde_json::from_value(value).map_err(serde::de::Error::custom)?;
        Ok(match raw {
            RawContentBlock::Text { text } => ContentBlock::Text { text },
            RawContentBlock::Thinking {
                thinking,
                signature,
            } => ContentBlock::Thinking {
                thinking,
                signature,
            },
            RawContentBlock::ToolCall {
                id,
                name,
                arguments,
                arguments_error,
            } => ContentBlock::ToolCall {
                id,
                name,
                arguments,
                arguments_error,
            },
            RawContentBlock::ToolResult {
                tool_call_id,
                tool_name,
                content,
                is_error,
                synthetic,
            } => ContentBlock::ToolResult {
                tool_call_id,
                tool_name,
                content,
                is_error,
                synthetic,
            },
            RawContentBlock::Media {
                kind,
                media_type,
                source,
                name,
            } => ContentBlock::Media {
                kind,
                media_type,
                source,
                name,
            },
            RawContentBlock::Hint { hint } => ContentBlock::Hint { hint },
            RawContentBlock::Custom { kind, data } => ContentBlock::Custom { kind, data },
        })
    }
}

impl ContentBlock {
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text { text: text.into() }
    }

    pub fn thinking(thinking: impl Into<String>) -> Self {
        Self::Thinking {
            thinking: thinking.into(),
            signature: None,
        }
    }

    pub fn tool_call(
        id: impl Into<String>,
        name: impl Into<String>,
        arguments: serde_json::Value,
    ) -> Self {
        Self::ToolCall {
            id: id.into(),
            name: name.into(),
            arguments,
            arguments_error: None,
        }
    }

    pub fn malformed_tool_call(
        id: impl Into<String>,
        name: impl Into<String>,
        error: impl Into<String>,
    ) -> Self {
        Self::ToolCall {
            id: id.into(),
            name: name.into(),
            arguments: serde_json::json!({}),
            arguments_error: Some(error.into()),
        }
    }

    pub fn tool_result(
        tool_call_id: impl Into<String>,
        tool_name: Option<String>,
        content: Vec<ContentBlock>,
        is_error: bool,
    ) -> Self {
        Self::ToolResult {
            tool_call_id: tool_call_id.into(),
            tool_name,
            content,
            is_error,
            synthetic: false,
        }
    }

    pub fn synthetic_tool_result(
        tool_call_id: impl Into<String>,
        tool_name: Option<String>,
        content: Vec<ContentBlock>,
        is_error: bool,
    ) -> Self {
        Self::ToolResult {
            tool_call_id: tool_call_id.into(),
            tool_name,
            content,
            is_error,
            synthetic: true,
        }
    }

    pub fn image(media_type: impl Into<String>, data: impl Into<String>) -> Self {
        Self::Media {
            kind: MediaKind::Image,
            media_type: media_type.into(),
            source: MediaSource::Base64 { data: data.into() },
            name: None,
        }
    }

    pub fn media(kind: MediaKind, media_type: impl Into<String>, source: MediaSource) -> Self {
        Self::Media {
            kind,
            media_type: media_type.into(),
            source,
            name: None,
        }
    }

    pub fn hint(hint: impl Into<String>) -> Self {
        Self::Hint { hint: hint.into() }
    }

    pub fn custom(kind: impl Into<String>, data: serde_json::Value) -> Self {
        Self::Custom {
            kind: kind.into(),
            data,
        }
    }
}

/// A single user input turn: text and/or media blocks. Content blocks are
/// collected by the app layer (text, pasted images, `@path` attachments) and
/// flow through `Hook::transform_input`, steering, and the transcript as one
/// user message.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct AgentInput {
    pub content: Vec<ContentBlock>,
}

impl AgentInput {
    pub fn new(content: Vec<ContentBlock>) -> Self {
        Self { content }
    }

    pub fn text(text: impl Into<String>) -> Self {
        Self {
            content: vec![ContentBlock::text(text)],
        }
    }

    pub fn is_empty(&self) -> bool {
        self.content.is_empty()
    }

    pub fn to_user_message(&self) -> Message {
        Message::new(Role::User, self.content.clone())
    }
}

impl From<&str> for AgentInput {
    fn from(text: &str) -> Self {
        Self::text(text)
    }
}

impl From<String> for AgentInput {
    fn from(text: String) -> Self {
        Self::text(text)
    }
}

impl From<Vec<ContentBlock>> for AgentInput {
    fn from(content: Vec<ContentBlock>) -> Self {
        Self { content }
    }
}

impl From<Message> for AgentInput {
    fn from(message: Message) -> Self {
        Self {
            content: message.content,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolResult {
    pub content: Vec<ContentBlock>,
    #[serde(default)]
    pub is_error: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<LoomError>,
    /// Machine-readable result separate from the model-facing `content`.
    /// Hosts and nested callers read it; it is not injected into the
    /// transcript as text. Omitted from JSON when absent so legacy payloads
    /// round-trip unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub structured_output: Option<serde_json::Value>,
}

impl ToolResult {
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            content: vec![ContentBlock::text(text)],
            is_error: false,
            error: None,
            structured_output: None,
        }
    }

    /// Text result with an attached structured value.
    pub fn structured(text: impl Into<String>, value: serde_json::Value) -> Self {
        Self::text(text).with_structured_output(value)
    }

    pub fn error(text: impl Into<String>) -> Self {
        let text = text.into();
        Self::with_error(LoomError::tool(text.clone()), text)
    }

    pub fn with_error(error: LoomError, text: impl Into<String>) -> Self {
        Self {
            content: vec![ContentBlock::text(text)],
            is_error: true,
            error: Some(error),
            structured_output: None,
        }
    }

    pub fn error_kind(kind: ErrorKind, text: impl Into<String>) -> Self {
        let text = text.into();
        Self::with_error(LoomError::new(kind, text.clone()), text)
    }

    pub fn error_kind_of(&self) -> Option<ErrorKind> {
        self.error.as_ref().map(|error| error.kind)
    }

    pub fn with_structured_output(mut self, value: serde_json::Value) -> Self {
        self.structured_output = Some(value);
        self
    }

    pub fn structured_output(&self) -> Option<&serde_json::Value> {
        self.structured_output.as_ref()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct Usage {
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_creation_input_tokens: Option<u64>,
    /// Provider-supplied budget units for this response. Absent when the
    /// provider does not report it, so existing wire/session JSON stays
    /// unchanged and callers fall back to weighted token accounting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget_units: Option<f64>,
}

impl Usage {
    /// Effective prompt size across the whole context window.
    ///
    /// `input_tokens` is exclusive of cache tokens (Anthropic reports them
    /// separately; the OpenAI adapter normalizes to the same convention), so
    /// context-window checks must add cached tokens back in.
    pub fn prompt_tokens(&self) -> u64 {
        self.input_tokens
            + self.cache_read_input_tokens.unwrap_or(0)
            + self.cache_creation_input_tokens.unwrap_or(0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    EndTurn,
    ToolUse,
    MaxTokens,
    StopSequence,
    Cancelled,
    Error,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    pub content: Vec<ContentBlock>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<StopReason>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
    /// Provider that produced an assistant message (`None` for legacy or
    /// synthetic messages). Used to drop foreign thinking blocks before
    /// re-encoding a transcript for another provider or model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// Model id that produced an assistant message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Origin of synthetic/request context carried by this message. Omitted on
    /// the wire when absent so legacy session JSON decodes unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance: Option<MessageProvenance>,
}

impl Message {
    pub fn new(role: Role, content: Vec<ContentBlock>) -> Self {
        Self {
            role,
            content,
            stop_reason: None,
            usage: None,
            provider: None,
            model: None,
            provenance: None,
        }
    }

    /// Attach attribution for synthetic or extension-supplied context.
    pub fn with_provenance(mut self, provenance: MessageProvenance) -> Self {
        self.provenance = Some(provenance);
        self
    }

    pub fn provenance_source(&self) -> Option<&str> {
        self.provenance
            .as_ref()
            .map(|provenance| provenance.source.as_str())
    }

    /// Record the provider/model that produced this message.
    pub fn with_source(mut self, provider: impl Into<String>, model: impl Into<String>) -> Self {
        self.provider = Some(provider.into());
        self.model = Some(model.into());
        self
    }

    /// Recorded `(provider, model)` source when both are present.
    pub fn source(&self) -> Option<(&str, &str)> {
        match (&self.provider, &self.model) {
            (Some(provider), Some(model)) => Some((provider.as_str(), model.as_str())),
            _ => None,
        }
    }

    pub fn system(text: impl Into<String>) -> Self {
        Self::new(Role::System, vec![ContentBlock::text(text)])
    }

    pub fn user(text: impl Into<String>) -> Self {
        Self::new(Role::User, vec![ContentBlock::text(text)])
    }

    pub fn assistant(content: Vec<ContentBlock>) -> Self {
        Self::new(Role::Assistant, content)
    }

    pub fn assistant_text(text: impl Into<String>) -> Self {
        Self::new(Role::Assistant, vec![ContentBlock::text(text)])
    }

    pub fn tool_results(results: Vec<ContentBlock>) -> Self {
        Self::new(Role::Tool, results)
    }
}

/// Serialize a [`ContentBlock`] by delegating to the derived enum so the
/// `Media` variant uses the canonical `{"type":"media",..}` wire shape.
impl Serialize for ContentBlock {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let repr: SerializedContentBlock = match self {
            ContentBlock::Text { text } => SerializedContentBlock::Text { text: text.clone() },
            ContentBlock::Thinking {
                thinking,
                signature,
            } => SerializedContentBlock::Thinking {
                thinking: thinking.clone(),
                signature: signature.clone(),
            },
            ContentBlock::ToolCall {
                id,
                name,
                arguments,
                arguments_error,
            } => SerializedContentBlock::ToolCall {
                id: id.clone(),
                name: name.clone(),
                arguments: arguments.clone(),
                arguments_error: arguments_error.clone(),
            },
            ContentBlock::ToolResult {
                tool_call_id,
                tool_name,
                content,
                is_error,
                synthetic,
            } => SerializedContentBlock::ToolResult {
                tool_call_id: tool_call_id.clone(),
                tool_name: tool_name.clone(),
                content: content.clone(),
                is_error: *is_error,
                synthetic: *synthetic,
            },
            ContentBlock::Media {
                kind,
                media_type,
                source,
                name,
            } => SerializedContentBlock::Media {
                kind: *kind,
                media_type: media_type.clone(),
                source: source.clone(),
                name: name.clone(),
            },
            ContentBlock::Hint { hint } => SerializedContentBlock::Hint { hint: hint.clone() },
            ContentBlock::Custom { kind, data } => SerializedContentBlock::Custom {
                kind: kind.clone(),
                data: data.clone(),
            },
        };
        repr.serialize(serializer)
    }
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum SerializedContentBlock {
    Text {
        text: String,
    },
    Thinking {
        thinking: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
    },
    ToolCall {
        id: String,
        name: String,
        arguments: serde_json::Value,
        #[serde(skip_serializing_if = "Option::is_none")]
        arguments_error: Option<String>,
    },
    ToolResult {
        tool_call_id: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        tool_name: Option<String>,
        content: Vec<ContentBlock>,
        is_error: bool,
        #[serde(skip_serializing_if = "is_false")]
        synthetic: bool,
    },
    Media {
        kind: MediaKind,
        media_type: String,
        source: MediaSource,
        #[serde(skip_serializing_if = "Option::is_none")]
        name: Option<String>,
    },
    Hint {
        hint: String,
    },
    Custom {
        kind: String,
        data: serde_json::Value,
    },
}

fn is_false(value: &bool) -> bool {
    !*value
}
