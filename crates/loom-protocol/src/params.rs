use serde::{Deserialize, Serialize};
use serde_json::Value;

use loom_core::{ArtifactRef, CommitSeq, InteractionResolution, MediaKind};

use crate::results::AttachmentRef;

/// Protocol version negotiated in `initialize`.
pub const PROTOCOL_VERSION: u32 = 1;

/// Extension host API version advertised by an extension-capable server. The
/// extension crate defines the same value so both sides agree on the contract.
pub const EXTENSION_API_VERSION: u32 = 1;

/// Default number of projected messages returned by `session/history`.
pub const DEFAULT_SESSION_HISTORY_LIMIT: u32 = 100;
/// Hard maximum limit accepted by `session/history`.
pub const MAX_SESSION_HISTORY_LIMIT: u32 = 500;

/// Default number of ranked matches returned by `files/search`.
pub const DEFAULT_FILE_SEARCH_LIMIT: u32 = 50;
/// Hard maximum limit accepted by `files/search`.
pub const MAX_FILE_SEARCH_LIMIT: u32 = 200;
/// Maximum accepted `files/search` query length in bytes.
pub const MAX_FILE_SEARCH_QUERY_BYTES: usize = 512;

/// Maximum accepted `session/list` query length in bytes.
pub const MAX_SESSION_LIST_QUERY_BYTES: usize = 512;

fn default_protocol_version() -> u32 {
    PROTOCOL_VERSION
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientInfo {
    pub name: String,
    pub version: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerInfo {
    pub name: String,
    pub version: String,
}

/// Workspace the server operates on, advertised in the `initialize` result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceInfo {
    /// Workspace root path string.
    pub root: String,
    /// Optional human-readable display name (for example the directory
    /// basename).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// Risk tier attached to a permission mode descriptor for UI styling and
/// confirmation prompts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionModeRisk {
    Low,
    Medium,
    High,
}

fn default_true() -> bool {
    true
}

/// Optional UI metadata describing a permission mode advertised by the server.
/// Clients fall back to raw mode ids when descriptors are absent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionModeDescriptor {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub risk: Option<PermissionModeRisk>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub badge: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disabled_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<String>,
    #[serde(default = "default_true")]
    pub cycle_eligible: bool,
}

impl Default for PermissionModeDescriptor {
    fn default() -> Self {
        Self {
            id: String::new(),
            label: None,
            description: None,
            risk: None,
            badge: None,
            disabled_reason: None,
            aliases: Vec::new(),
            cycle_eligible: true,
        }
    }
}

impl PermissionModeDescriptor {
    /// True when `input` matches this descriptor's canonical `id` or any
    /// declared alias (case-insensitive).
    pub fn matches_input(&self, input: &str) -> bool {
        let needle = input.trim();
        !needle.is_empty()
            && (self.id.eq_ignore_ascii_case(needle)
                || self
                    .aliases
                    .iter()
                    .any(|alias| alias.eq_ignore_ascii_case(needle)))
    }
}

/// Streaming capabilities advertised by the server; absent flags mean false.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct StreamingCapabilities {
    pub text: bool,
    pub thinking: bool,
    pub tool_input: bool,
    pub tool_output: bool,
}

/// Server capabilities advertised in the `initialize` result. Unknown or
/// missing fields deserialize to their false/empty defaults.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ServerCapabilities {
    pub attachments: bool,
    pub streaming: StreamingCapabilities,
    pub media: Vec<MediaKind>,
    pub steering: Vec<String>,
    pub compaction_events: bool,
    pub retry_events: bool,
    /// Request method names the server supports.
    #[serde(default)]
    pub methods: Vec<String>,
    /// True when the server persists the session event journal to disk and
    /// can replay across restarts.
    #[serde(default)]
    pub durable_journal: bool,
    /// UI descriptor capability slots the server supports (`status`, `widget`,
    /// `header`, `footer`, `toast`, `render`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ui_descriptors: Vec<String>,
    /// True when the server can handle rich sandboxed UI resources.
    #[serde(default, skip_serializing_if = "is_false")]
    pub ui_rich_documents: bool,
    /// True when the server accepts `ui://` resource declarations.
    #[serde(default, skip_serializing_if = "is_false")]
    pub ui_resources: bool,
    /// Permission mode names accepted by `session/set_permission_mode`.
    /// Unknown modes fail closed with invalid params.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub permission_modes: Vec<String>,
    /// Optional UI descriptors for advertised permission modes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub permission_mode_descriptors: Vec<PermissionModeDescriptor>,
    /// True when the server's session backends persist `approved_always`
    /// tool approvals through an approval recorder.
    #[serde(default, skip_serializing_if = "is_false")]
    pub approval_recorder: bool,
    /// True when the server tracks an authoritative steer/follow-up input
    /// queue and supports `session/dequeue_input`.
    #[serde(default, skip_serializing_if = "is_false")]
    pub input_queue: bool,
    /// True when the server tracks detached background tasks and supports
    /// `task/list`, `task/read_output`, `task/stop`, and `task/send_input`.
    #[serde(default, skip_serializing_if = "is_false")]
    pub tasks: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
}

impl ServerCapabilities {
    /// Whether the server advertised support for request `method`.
    pub fn supports_method(&self, method: &str) -> bool {
        self.methods.iter().any(|advertised| advertised == method)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InitializeParams {
    pub client_info: ClientInfo,
    /// Optional client protocol version; omitted means the current
    /// [`PROTOCOL_VERSION`]. Any other value is rejected during the handshake.
    #[serde(default = "default_protocol_version")]
    pub protocol_version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capabilities: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InitializeResult {
    pub server_info: ServerInfo,
    pub protocol_version: u32,
    /// Extension host API version supported by this server; absent or zero
    /// from older servers that do not host extensions.
    #[serde(default)]
    pub api_version: u32,
    pub capabilities: ServerCapabilities,
    /// Workspace metadata configured on the server; omitted when the server
    /// has no workspace (older servers omit it too).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<WorkspaceInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SessionCreateParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Optional workspace directory for the new session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// Optional host-defined session profile name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionLoadParams {
    pub session_id: String,
    /// Optional workspace directory the client expects the session to run in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
}

/// Parameters for a pure cold read (`session/read`): acquires no writer lease
/// and creates no live runtime owner.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionReadParams {
    pub session_id: String,
}

/// Parameters for explicit crash continuation (`session/continue`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionContinueParams {
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery_note: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_request_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_revision: Option<CommitSeq>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSubscribeParams {
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_seq: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_epoch: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionUnsubscribeParams {
    pub session_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionResumeParams {
    pub session_id: String,
    pub after_seq: u64,
    pub log_epoch: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StreamingBehavior {
    Steer,
    FollowUp,
}

/// Prompt content item. Attachment items carry the committed upload's
/// [`AttachmentRef`] flattened alongside the `type` tag.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PromptContent {
    Text {
        text: String,
    },
    Attachment {
        #[serde(flatten)]
        attachment: AttachmentRef,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionPromptParams {
    pub session_id: String,
    /// Optional owning parent session id when prompting a parent-hosted
    /// subsession without opening it as a standalone session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_session_id: Option<String>,
    pub content: Vec<PromptContent>,
    pub streaming_behavior: StreamingBehavior,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_request_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_revision: Option<CommitSeq>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionDequeueInputParams {
    pub session_id: String,
    pub input_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionCancelParams {
    pub session_id: String,
    /// Optional owning parent session id when cancelling a parent-hosted
    /// subsession without opening it as a standalone session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_session_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionCompactParams {
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_request_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_revision: Option<CommitSeq>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ModelListParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandListParams {
    pub session_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandRunParams {
    pub session_id: String,
    pub name: String,
    /// Argument tail passed to the command; omitted means no arguments.
    #[serde(default)]
    pub arguments: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_request_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandCompleteParams {
    pub session_id: String,
    pub command: String,
    #[serde(default)]
    pub prefix: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtensionListParams {
    pub session_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtensionReloadParams {
    pub session_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceReloadParams {
    pub session_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SessionListParams {
    /// When set, return only sessions whose parent matches this session id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_session_id: Option<String>,
    /// When `false` (and `parent_session_id` is unset), exclude child sessions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include_children: Option<bool>,
    /// Optional case-insensitive substring query matching session id, name,
    /// last user message preview, model, or entry text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,
    /// When true, return only sessions with a non-empty display name.
    #[serde(default, skip_serializing_if = "is_false")]
    pub named_only: bool,
    /// Optional host-defined scope filter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    /// Optional sort order (`"recent"` or `"name"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sort: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSetModelParams {
    pub session_id: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// When true, ask the host to persist this model as the user default.
    #[serde(default, skip_serializing_if = "is_false")]
    pub save_as_default: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSetPermissionModeParams {
    pub session_id: String,
    pub mode: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSetThinkingParams {
    pub session_id: String,
    pub level: String,
    /// When true, ask the host to persist this thinking level as the user default.
    #[serde(default, skip_serializing_if = "is_false")]
    pub save_as_default: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionForkParams {
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_entry_id: Option<String>,
    /// Optional host-defined session profile name for the forked session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_request_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_revision: Option<CommitSeq>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionTreeParams {
    pub session_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionHistoryParams {
    pub session_id: String,
    /// Return messages older than this projected entry id (exclusive).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_entry_id: Option<String>,
    /// Maximum number of projected messages to return; omitted means
    /// [`DEFAULT_SESSION_HISTORY_LIMIT`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSwitchLeafParams {
    pub session_id: String,
    pub entry_id: String,
    #[serde(default)]
    pub summarize: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_request_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_revision: Option<CommitSeq>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSetNameParams {
    pub session_id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_request_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_revision: Option<CommitSeq>,
}

/// Parameters for `session/set_label`: attaches or clears a label on a
/// specific session entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSetLabelParams {
    pub session_id: String,
    pub entry_id: String,
    /// Trimmed non-empty label text; `None` or blank clears the entry label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Optional optimistic-concurrency check against the session commit seq.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_revision: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionDeleteParams {
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_request_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_revision: Option<CommitSeq>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InteractionResolveParams {
    pub session_id: String,
    pub interaction_id: String,
    pub resolution: InteractionResolution,
    pub invocation_id: String,
    pub operation_id: String,
    pub attempt: u32,
    pub argument_digest: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachmentBeginParams {
    pub upload_id: String,
    pub session_id: String,
    pub name: String,
    pub mime: String,
    pub total_bytes: usize,
    pub total_chunks: usize,
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachmentChunkParams {
    pub upload_id: String,
    pub chunk_index: usize,
    pub data_base64: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachmentCommitParams {
    pub upload_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachmentAbortParams {
    pub upload_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileSearchParams {
    /// Client-chosen id used to cancel this search while it is in flight.
    pub search_id: String,
    pub query: String,
    /// Maximum ranked matches to return; omitted means
    /// [`DEFAULT_FILE_SEARCH_LIMIT`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileSearchCancelParams {
    pub search_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactReadParams {
    #[serde(rename = "ref")]
    pub artifact_ref: ArtifactRef,
    pub offset: usize,
    pub limit: usize,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn session_list_params_defaults_and_roundtrips_extensions() {
        let empty: SessionListParams = serde_json::from_value(json!({})).unwrap();
        assert_eq!(empty.query, None);
        assert!(!empty.named_only);
        assert_eq!(empty.scope, None);
        assert_eq!(empty.sort, None);
        assert_eq!(serde_json::to_value(&empty).unwrap(), json!({}));

        let full = SessionListParams {
            parent_session_id: None,
            include_children: Some(false),
            query: Some("auth".to_string()),
            named_only: true,
            scope: Some("workspace".to_string()),
            sort: Some("name".to_string()),
        };
        let encoded = serde_json::to_value(&full).unwrap();
        assert_eq!(
            serde_json::from_value::<SessionListParams>(encoded).unwrap(),
            full
        );
    }

    #[test]
    fn session_set_model_and_thinking_default_save_as_default_false() {
        let model: SessionSetModelParams =
            serde_json::from_value(json!({"session_id": "s1", "model": "m1"})).unwrap();
        assert!(!model.save_as_default);
        assert!(
            serde_json::to_value(&model)
                .unwrap()
                .get("save_as_default")
                .is_none()
        );

        let thinking: SessionSetThinkingParams =
            serde_json::from_value(json!({"session_id": "s1", "level": "high"})).unwrap();
        assert!(!thinking.save_as_default);
        assert!(
            serde_json::to_value(&thinking)
                .unwrap()
                .get("save_as_default")
                .is_none()
        );
    }

    #[test]
    fn session_set_label_params_roundtrips_optional_fields() {
        let clear: SessionSetLabelParams =
            serde_json::from_value(json!({"session_id": "s1", "entry_id": "e1"})).unwrap();
        assert_eq!(clear.label, None);
        assert_eq!(clear.expected_revision, None);

        let set = SessionSetLabelParams {
            session_id: "s1".to_string(),
            entry_id: "e1".to_string(),
            label: Some("checkpoint".to_string()),
            expected_revision: Some(4),
        };
        let value = serde_json::to_value(&set).unwrap();
        assert_eq!(
            serde_json::from_value::<SessionSetLabelParams>(value).unwrap(),
            set
        );
    }
}
