//! ACP wire types: JSON-RPC methods, session updates, content blocks, and
//! permission requests. Field naming follows the Agent Client Protocol
//! (camelCase parameters, snake_case tagged variants).

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::AcpError;

/// ACP method names.
pub mod methods {
    pub const INITIALIZE: &str = "initialize";
    pub const AUTHENTICATE: &str = "authenticate";
    pub const SESSION_NEW: &str = "session/new";
    pub const SESSION_LOAD: &str = "session/load";
    pub const SESSION_PROMPT: &str = "session/prompt";
    pub const SESSION_CANCEL: &str = "session/cancel";
    pub const SESSION_UPDATE: &str = "session/update";
    pub const SESSION_REQUEST_PERMISSION: &str = "session/request_permission";
}

/// The single ACP protocol version this adapter speaks.
pub const PROTOCOL_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InitializeParams {
    pub protocol_version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_capabilities: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_methods: Option<Vec<Value>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InitializeResult {
    pub protocol_version: u32,
    pub agent_capabilities: AgentCapabilities,
    pub auth_methods: Vec<Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentCapabilities {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub load_session: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_capabilities: Option<PromptCapabilities>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PromptCapabilities {
    #[serde(default)]
    pub image: bool,
    #[serde(default)]
    pub audio: bool,
    #[serde(default)]
    pub embedded_context: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthenticateParams {
    pub method_id: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct EmptyResult {}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionNewParams {
    pub cwd: String,
    #[serde(default)]
    pub mcp_servers: Vec<Value>,
}

impl SessionNewParams {
    pub fn validate(&self) -> Result<(), AcpError> {
        if self.cwd.trim().is_empty() {
            return Err(AcpError::invalid_params("cwd must not be empty"));
        }
        if !self.mcp_servers.is_empty() {
            return Err(AcpError::unsupported("mcpServers"));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionNewResult {
    pub session_id: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionLoadParams {
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default)]
    pub mcp_servers: Vec<Value>,
}

impl SessionLoadParams {
    pub fn validate(&self) -> Result<(), AcpError> {
        if self.session_id.trim().is_empty() {
            return Err(AcpError::invalid_params("sessionId must not be empty"));
        }
        if self.cwd.as_deref().is_some_and(|cwd| cwd.trim().is_empty()) {
            return Err(AcpError::invalid_params("cwd must not be empty"));
        }
        if !self.mcp_servers.is_empty() {
            return Err(AcpError::unsupported("mcpServers"));
        }
        Ok(())
    }
}

/// ACP `ContentBlock` as it appears in a prompt or session update.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentBlock {
    Text {
        text: String,
    },
    ResourceLink {
        uri: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        #[serde(rename = "mimeType", default, skip_serializing_if = "Option::is_none")]
        mime_type: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        size: Option<u64>,
    },
    Image {
        data: String,
        #[serde(rename = "mimeType")]
        mime_type: String,
    },
}

impl ContentBlock {
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text { text: text.into() }
    }

    pub fn into_prompt_block(self) -> AcpPromptBlock {
        match self {
            Self::Text { text } => AcpPromptBlock::Text(text),
            Self::ResourceLink {
                uri,
                name,
                title,
                mime_type,
                size,
            } => AcpPromptBlock::ResourceLink {
                uri,
                name,
                title,
                mime_type,
                size,
            },
            Self::Image { data, mime_type } => AcpPromptBlock::Image { data, mime_type },
        }
    }
}

/// Backend-facing prompt content after wire decoding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AcpPromptBlock {
    Text(String),
    ResourceLink {
        uri: String,
        name: Option<String>,
        title: Option<String>,
        mime_type: Option<String>,
        size: Option<u64>,
    },
    Image {
        data: String,
        mime_type: String,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionPromptParams {
    pub session_id: String,
    pub prompt: Vec<ContentBlock>,
}

impl SessionPromptParams {
    pub fn validate(&self) -> Result<Vec<AcpPromptBlock>, AcpError> {
        if self.session_id.trim().is_empty() {
            return Err(AcpError::invalid_params("sessionId must not be empty"));
        }
        if self.prompt.is_empty() {
            return Err(AcpError::invalid_params("prompt must not be empty"));
        }
        Ok(self
            .prompt
            .iter()
            .cloned()
            .map(ContentBlock::into_prompt_block)
            .collect())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AcpStopReason {
    EndTurn,
    MaxTokens,
    Refusal,
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionPromptResult {
    pub stop_reason: AcpStopReason,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionCancelParams {
    pub session_id: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionUpdateParams {
    pub session_id: String,
    pub update: SessionUpdate,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolKind {
    Read,
    Edit,
    Delete,
    Move,
    Search,
    Execute,
    Think,
    Fetch,
    #[default]
    Other,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolCallStatus {
    #[default]
    Pending,
    InProgress,
    Completed,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToolCallContent {
    Content {
        content: ContentBlock,
    },
    Diff {
        path: String,
        #[serde(rename = "oldText", default, skip_serializing_if = "Option::is_none")]
        old_text: Option<String>,
        #[serde(rename = "newText")]
        new_text: String,
    },
}

impl ToolCallContent {
    pub fn text(text: impl Into<String>) -> Self {
        Self::Content {
            content: ContentBlock::text(text),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanEntryPriority {
    High,
    #[default]
    Medium,
    Low,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanEntryStatus {
    #[default]
    Pending,
    InProgress,
    Completed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanEntry {
    pub content: String,
    #[serde(default)]
    pub priority: PlanEntryPriority,
    #[serde(default)]
    pub status: PlanEntryStatus,
}

/// Update payload carried by a `session/update` notification.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "sessionUpdate", rename_all = "snake_case")]
pub enum SessionUpdate {
    AgentMessageChunk {
        content: ContentBlock,
    },
    AgentThoughtChunk {
        content: ContentBlock,
    },
    ToolCall {
        #[serde(rename = "toolCallId")]
        tool_call_id: String,
        title: String,
        #[serde(default)]
        kind: ToolKind,
        #[serde(default)]
        status: ToolCallStatus,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        content: Option<Vec<ToolCallContent>>,
        #[serde(rename = "rawInput", default, skip_serializing_if = "Option::is_none")]
        raw_input: Option<Value>,
    },
    ToolCallUpdate {
        #[serde(rename = "toolCallId")]
        tool_call_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status: Option<ToolCallStatus>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kind: Option<ToolKind>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        content: Option<Vec<ToolCallContent>>,
        #[serde(rename = "rawInput", default, skip_serializing_if = "Option::is_none")]
        raw_input: Option<Value>,
        #[serde(rename = "rawOutput", default, skip_serializing_if = "Option::is_none")]
        raw_output: Option<Value>,
    },
    Plan {
        entries: Vec<PlanEntry>,
    },
}

impl SessionUpdate {
    pub fn message_chunk(text: impl Into<String>) -> Self {
        Self::AgentMessageChunk {
            content: ContentBlock::text(text),
        }
    }

    pub fn thought_chunk(text: impl Into<String>) -> Self {
        Self::AgentThoughtChunk {
            content: ContentBlock::text(text),
        }
    }

    pub fn tool_call(tool_call_id: String, title: String, raw_input: Option<Value>) -> Self {
        Self::ToolCall {
            tool_call_id,
            title,
            kind: ToolKind::Other,
            status: ToolCallStatus::InProgress,
            content: None,
            raw_input,
        }
    }

    pub fn tool_call_update(
        tool_call_id: String,
        status: ToolCallStatus,
        content: Option<Vec<ToolCallContent>>,
        raw_output: Option<Value>,
    ) -> Self {
        Self::ToolCallUpdate {
            tool_call_id,
            status: Some(status),
            title: None,
            kind: None,
            content,
            raw_input: None,
            raw_output,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionOptionKind {
    AllowOnce,
    AllowAlways,
    RejectOnce,
    RejectAlways,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionOption {
    pub option_id: String,
    pub name: String,
    pub kind: PermissionOptionKind,
}

impl PermissionOption {
    pub fn new(
        option_id: impl Into<String>,
        name: impl Into<String>,
        kind: PermissionOptionKind,
    ) -> Self {
        Self {
            option_id: option_id.into(),
            name: name.into(),
            kind,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionToolCall {
    pub tool_call_id: String,
    pub title: String,
    #[serde(default)]
    pub kind: ToolKind,
    #[serde(default)]
    pub status: ToolCallStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_input: Option<Value>,
}

impl PermissionToolCall {
    pub fn new(
        tool_call_id: impl Into<String>,
        title: impl Into<String>,
        raw_input: Option<Value>,
    ) -> Self {
        Self {
            tool_call_id: tool_call_id.into(),
            title: title.into(),
            kind: ToolKind::Other,
            status: ToolCallStatus::Pending,
            raw_input,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RequestPermissionParams {
    pub session_id: String,
    pub tool_call: PermissionToolCall,
    pub options: Vec<PermissionOption>,
}

impl RequestPermissionParams {
    /// Builds the honest permission options offered to the ACP client.
    /// `allow_always` is offered only when the backend advertises remembered-
    /// approval capability; unbacked `reject_always` is never advertised.
    pub fn options(allow_always: bool) -> Vec<PermissionOption> {
        Self::options_with_suggestions(allow_always, &[])
    }

    /// Builds permission options and appends scope suggestion previews to
    /// `allow_always` when present.
    pub fn options_with_suggestions(
        allow_always: bool,
        suggestions: &[String],
    ) -> Vec<PermissionOption> {
        let mut options = vec![PermissionOption::new(
            "allow_once",
            "Allow once",
            PermissionOptionKind::AllowOnce,
        )];
        if allow_always {
            let label = if suggestions.is_empty() {
                "Allow always".to_string()
            } else {
                format!("Allow always ({})", suggestions.join("; "))
            };
            options.push(PermissionOption::new(
                "allow_always",
                label,
                PermissionOptionKind::AllowAlways,
            ));
        }
        options.push(PermissionOption::new(
            "reject_once",
            "Reject",
            PermissionOptionKind::RejectOnce,
        ));
        options
    }

    pub fn default_options() -> Vec<PermissionOption> {
        Self::options(false)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum RequestPermissionOutcome {
    Selected {
        #[serde(rename = "optionId")]
        option_id: String,
    },
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestPermissionResult {
    pub outcome: RequestPermissionOutcome,
}

/// Event emitted by a backend while a prompt is running.
#[derive(Debug, Clone, PartialEq)]
pub enum AcpEvent {
    /// Stream a session update to the client.
    Update(SessionUpdate),
    /// Ask the client to approve a gated tool call. The server turns this into
    /// a `session/request_permission` request and later resolves it through
    /// [`AcpBackend::resolve_permission`].
    PermissionRequest {
        interaction_id: String,
        tool_call: PermissionToolCall,
        options: Vec<PermissionOption>,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn initialize_uses_camel_case_and_optional_fields() {
        let params: InitializeParams =
            serde_json::from_value(json!({"protocolVersion": 1})).unwrap();
        assert_eq!(params.protocol_version, 1);
        assert!(params.client_capabilities.is_none());
        assert!(params.auth_methods.is_none());
        assert_eq!(
            serde_json::to_value(&params).unwrap(),
            json!({"protocolVersion": 1})
        );

        let result = InitializeResult {
            protocol_version: PROTOCOL_VERSION,
            agent_capabilities: AgentCapabilities {
                load_session: Some(true),
                prompt_capabilities: Some(PromptCapabilities::default()),
            },
            auth_methods: Vec::new(),
        };
        assert_eq!(
            serde_json::to_value(&result).unwrap(),
            json!({
                "protocolVersion": 1,
                "agentCapabilities": {
                    "loadSession": true,
                    "promptCapabilities": {
                        "image": false,
                        "audio": false,
                        "embeddedContext": false
                    }
                },
                "authMethods": []
            })
        );
    }

    #[test]
    fn content_blocks_roundtrip_and_convert() {
        let text: ContentBlock =
            serde_json::from_value(json!({"type": "text", "text": "hello"})).unwrap();
        assert_eq!(
            text,
            ContentBlock::Text {
                text: "hello".into()
            }
        );
        assert_eq!(
            text.into_prompt_block(),
            AcpPromptBlock::Text("hello".into())
        );

        let link: ContentBlock = serde_json::from_value(json!({
            "type": "resource_link",
            "uri": "file:///tmp/a.rs",
            "name": "a.rs",
            "mimeType": "text/rust"
        }))
        .unwrap();
        assert_eq!(
            link.clone().into_prompt_block(),
            AcpPromptBlock::ResourceLink {
                uri: "file:///tmp/a.rs".into(),
                name: Some("a.rs".into()),
                title: None,
                mime_type: Some("text/rust".into()),
                size: None,
            }
        );
        assert_eq!(
            serde_json::to_value(&link).unwrap(),
            json!({
                "type": "resource_link",
                "uri": "file:///tmp/a.rs",
                "name": "a.rs",
                "mimeType": "text/rust"
            })
        );

        let image: ContentBlock = serde_json::from_value(
            json!({"type": "image", "data": "aGk=", "mimeType": "image/png"}),
        )
        .unwrap();
        assert_eq!(
            image.into_prompt_block(),
            AcpPromptBlock::Image {
                data: "aGk=".into(),
                mime_type: "image/png".into(),
            }
        );

        assert!(serde_json::from_value::<ContentBlock>(json!({"type": "audio"})).is_err());
    }

    #[test]
    fn prompt_params_validate_non_empty_prompt() {
        let params: SessionPromptParams = serde_json::from_value(json!({
            "sessionId": "s-1",
            "prompt": [{"type": "text", "text": "hi"}]
        }))
        .unwrap();
        assert_eq!(
            params.validate().unwrap(),
            vec![AcpPromptBlock::Text("hi".into())]
        );

        let empty: SessionPromptParams = serde_json::from_value(json!({
            "sessionId": "s-1",
            "prompt": []
        }))
        .unwrap();
        assert_eq!(
            empty.validate().unwrap_err(),
            AcpError::InvalidParams("prompt must not be empty".into())
        );
    }

    #[test]
    fn session_new_validates_cwd_and_rejects_unsupported_mcp_servers() {
        let missing: Result<SessionNewParams, _> = serde_json::from_value(json!({}));
        assert!(missing.is_err());

        let blank: SessionNewParams =
            serde_json::from_value(json!({"cwd": "  ", "mcpServers": []})).unwrap();
        assert!(matches!(blank.validate(), Err(AcpError::InvalidParams(_))));

        let mcp: SessionNewParams = serde_json::from_value(json!({
            "cwd": "/tmp",
            "mcpServers": [{"name": "x"}]
        }))
        .unwrap();
        assert_eq!(
            mcp.validate().unwrap_err(),
            AcpError::Unsupported("mcpServers".into())
        );

        let ok: SessionNewParams =
            serde_json::from_value(json!({"cwd": "/tmp", "mcpServers": []})).unwrap();
        assert!(ok.validate().is_ok());
    }

    #[test]
    fn session_updates_use_snake_tags_and_camel_fields() {
        let update = SessionUpdate::tool_call(
            "call-1".into(),
            "read_file".into(),
            Some(json!({"path": "a.rs"})),
        );
        assert_eq!(
            serde_json::to_value(&update).unwrap(),
            json!({
                "sessionUpdate": "tool_call",
                "toolCallId": "call-1",
                "title": "read_file",
                "kind": "other",
                "status": "in_progress",
                "rawInput": {"path": "a.rs"}
            })
        );

        let params = SessionUpdateParams {
            session_id: "s-1".into(),
            update: SessionUpdate::message_chunk("hi"),
        };
        assert_eq!(
            serde_json::to_value(&params).unwrap(),
            json!({
                "sessionId": "s-1",
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {"type": "text", "text": "hi"}
                }
            })
        );

        let update = SessionUpdate::tool_call_update(
            "call-1".into(),
            ToolCallStatus::Completed,
            Some(vec![ToolCallContent::text("ok")]),
            Some(json!({"isError": false})),
        );
        let value = serde_json::to_value(&update).unwrap();
        assert_eq!(value["sessionUpdate"], "tool_call_update");
        assert_eq!(value["status"], "completed");
        assert_eq!(
            value["content"],
            json!([{
                "type": "content",
                "content": {"type": "text", "text": "ok"}
            }])
        );

        let plan: SessionUpdate = serde_json::from_value(json!({
            "sessionUpdate": "plan",
            "entries": [{"content": "step", "priority": "high", "status": "in_progress"}]
        }))
        .unwrap();
        assert_eq!(
            plan,
            SessionUpdate::Plan {
                entries: vec![PlanEntry {
                    content: "step".into(),
                    priority: PlanEntryPriority::High,
                    status: PlanEntryStatus::InProgress,
                }]
            }
        );
    }

    #[test]
    fn permission_request_and_outcome_shapes() {
        let params = RequestPermissionParams {
            session_id: "s-1".into(),
            tool_call: PermissionToolCall::new("call-1", "shell", Some(json!({"cmd": "ls"}))),
            options: RequestPermissionParams::default_options(),
        };
        let value = serde_json::to_value(&params).unwrap();
        assert_eq!(value["sessionId"], "s-1");
        assert_eq!(value["toolCall"]["toolCallId"], "call-1");
        assert_eq!(value["options"][0]["optionId"], "allow_once");
        assert_eq!(value["options"][0]["kind"], "allow_once");

        let selected: RequestPermissionResult = serde_json::from_value(json!({
            "outcome": {"outcome": "selected", "optionId": "allow_always"}
        }))
        .unwrap();
        assert_eq!(
            selected.outcome,
            RequestPermissionOutcome::Selected {
                option_id: "allow_always".into()
            }
        );
        let cancelled: RequestPermissionResult =
            serde_json::from_value(json!({"outcome": {"outcome": "cancelled"}})).unwrap();
        assert_eq!(cancelled.outcome, RequestPermissionOutcome::Cancelled);
    }
}
