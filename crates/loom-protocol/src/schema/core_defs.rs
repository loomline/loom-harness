use serde_json::{Map, Value, json};

use crate::methods;
use crate::params::PROTOCOL_VERSION;

use super::{
    any, array, boolean, enum_strings, error_kinds, error_phases, integer, non_negative_integer,
    number, object, one_of, reference, string, tagged_variant,
};

pub(super) fn add_definitions(defs: &mut Map<String, Value>) {
    let mut add = |name: &str, schema: Value| {
        defs.insert(name.to_string(), schema);
    };

    add("ProtocolVersion", json!({ "const": PROTOCOL_VERSION }));
    add("RequestMethod", enum_strings(methods::ALL));
    add(
        "NotificationMethod",
        enum_strings(&[
            methods::SESSION_EVENT,
            methods::EXTENSION_UI_SHOW,
            methods::EXTENSION_UI_UPDATE,
            methods::EXTENSION_UI_CLOSE,
            methods::EXTENSION_UI_RESOURCE_MESSAGE,
        ]),
    );
    add(
        "RequestId",
        one_of(vec![
            json!({ "type": "integer" }),
            string(),
            json!({ "type": "null" }),
        ]),
    );
    add(
        "JsonRpcRequest",
        object(
            &["jsonrpc", "id", "method"],
            vec![
                (
                    "jsonrpc",
                    json!({ "const": crate::jsonrpc::JSONRPC_VERSION }),
                ),
                ("id", reference("RequestId")),
                ("method", reference("RequestMethod")),
                ("params", any()),
            ],
        ),
    );
    add(
        "JsonRpcNotification",
        object(
            &["jsonrpc", "method"],
            vec![
                (
                    "jsonrpc",
                    json!({ "const": crate::jsonrpc::JSONRPC_VERSION }),
                ),
                ("method", reference("NotificationMethod")),
                ("params", any()),
            ],
        ),
    );
    add(
        "JsonRpcSuccessResponse",
        object(
            &["jsonrpc", "id", "result"],
            vec![
                (
                    "jsonrpc",
                    json!({ "const": crate::jsonrpc::JSONRPC_VERSION }),
                ),
                ("id", reference("RequestId")),
                ("result", any()),
            ],
        ),
    );
    add(
        "JsonRpcErrorResponse",
        object(
            &["jsonrpc", "id", "error"],
            vec![
                (
                    "jsonrpc",
                    json!({ "const": crate::jsonrpc::JSONRPC_VERSION }),
                ),
                ("id", reference("RequestId")),
                ("error", reference("RpcError")),
            ],
        ),
    );
    add(
        "JsonRpcResponse",
        one_of(vec![
            reference("JsonRpcSuccessResponse"),
            reference("JsonRpcErrorResponse"),
        ]),
    );
    add(
        "LoomError",
        object(
            &["kind", "message"],
            vec![
                ("kind", error_kinds()),
                ("message", string()),
                ("retryable", boolean()),
                ("retry_after_ms", non_negative_integer()),
                ("provider_code", string()),
                ("request_id", string()),
                ("attempts", non_negative_integer()),
                ("phase", error_phases()),
                ("details", any()),
            ],
        ),
    );
    add(
        "RpcError",
        object(
            &["code", "message"],
            vec![
                ("code", integer()),
                ("message", string()),
                ("data", reference("LoomError")),
            ],
        ),
    );
    add(
        "ClientInfo",
        object(
            &["name", "version"],
            vec![("name", string()), ("version", string())],
        ),
    );
    add(
        "ServerInfo",
        object(
            &["name", "version"],
            vec![("name", string()), ("version", string())],
        ),
    );
    add(
        "WorkspaceInfo",
        object(&["root"], vec![("root", string()), ("name", string())]),
    );
    add(
        "StreamingCapabilities",
        object(
            &[],
            vec![
                ("text", boolean()),
                ("thinking", boolean()),
                ("tool_input", boolean()),
                ("tool_output", boolean()),
            ],
        ),
    );
    add(
        "ClientUiCapabilities",
        object(
            &[],
            vec![
                (
                    "slots",
                    array(enum_strings(&[
                        "status", "widget", "header", "footer", "toast", "render",
                    ])),
                ),
                ("rich_ui", boolean()),
                ("ui_resources", boolean()),
            ],
        ),
    );
    add(
        "InitializeCapabilities",
        object(
            &[],
            vec![
                (
                    "extension_ui",
                    one_of(vec![boolean(), reference("ClientUiCapabilities")]),
                ),
                (
                    "ui",
                    one_of(vec![boolean(), reference("ClientUiCapabilities")]),
                ),
                (
                    "slots",
                    array(enum_strings(&[
                        "status", "widget", "header", "footer", "toast", "render",
                    ])),
                ),
                ("rich_ui", boolean()),
                ("ui_resources", boolean()),
            ],
        ),
    );
    add(
        "ServerCapabilities",
        object(
            &[
                "attachments",
                "streaming",
                "media",
                "steering",
                "compaction_events",
                "retry_events",
                "methods",
                "durable_journal",
            ],
            vec![
                ("attachments", boolean()),
                ("streaming", reference("StreamingCapabilities")),
                (
                    "media",
                    array(enum_strings(&["image", "audio", "video", "file"])),
                ),
                ("steering", array(string())),
                ("compaction_events", boolean()),
                ("retry_events", boolean()),
                ("methods", array(reference("RequestMethod"))),
                ("durable_journal", boolean()),
                (
                    "ui_descriptors",
                    array(enum_strings(&[
                        "status", "widget", "header", "footer", "toast", "render",
                    ])),
                ),
                ("ui_rich_documents", boolean()),
                ("ui_resources", boolean()),
                ("permission_modes", array(string())),
                (
                    "permission_mode_descriptors",
                    array(reference("PermissionModeDescriptor")),
                ),
                ("input_queue", boolean()),
                ("tasks", boolean()),
            ],
        ),
    );
    add(
        "PermissionModeRisk",
        enum_strings(&["low", "medium", "high"]),
    );
    add(
        "PermissionModeDescriptor",
        object(
            &["id"],
            vec![
                ("id", string()),
                ("label", string()),
                ("description", string()),
                ("risk", reference("PermissionModeRisk")),
                ("badge", string()),
                ("disabled_reason", string()),
                ("aliases", array(string())),
                ("cycle_eligible", boolean()),
            ],
        ),
    );
    add(
        "InitializeParams",
        object(
            &["client_info"],
            vec![
                ("client_info", reference("ClientInfo")),
                ("protocol_version", reference("ProtocolVersion")),
                ("capabilities", reference("InitializeCapabilities")),
            ],
        ),
    );
    add(
        "InitializeResult",
        object(
            &["server_info", "protocol_version", "capabilities"],
            vec![
                ("server_info", reference("ServerInfo")),
                ("protocol_version", reference("ProtocolVersion")),
                ("api_version", non_negative_integer()),
                ("capabilities", reference("ServerCapabilities")),
                ("workspace", reference("WorkspaceInfo")),
            ],
        ),
    );

    add(
        "ContextUsage",
        object(
            &["prompt_tokens", "context_window"],
            vec![
                ("prompt_tokens", non_negative_integer()),
                ("context_window", non_negative_integer()),
            ],
        ),
    );
    add(
        "RateLimitSnapshot",
        object(
            &[],
            vec![
                ("remaining_requests", non_negative_integer()),
                ("limit_requests", non_negative_integer()),
                ("remaining_tokens", non_negative_integer()),
                ("limit_tokens", non_negative_integer()),
                ("reset_at_ms", non_negative_integer()),
                ("window_label", string()),
            ],
        ),
    );
    add(
        "SessionInfo",
        object(
            &[],
            vec![
                ("name", string()),
                ("model", string()),
                ("provider", string()),
                ("permission_mode", string()),
                ("thinking_level", string()),
                ("context", reference("ContextUsage")),
                ("rate_limits", reference("RateLimitSnapshot")),
                ("last_error", reference("FailureRecord")),
                ("metadata", json!({ "type": "object" })),
            ],
        ),
    );
    add(
        "SessionUsageSummary",
        object(
            &[
                "input_tokens",
                "output_tokens",
                "cache_read_input_tokens",
                "cache_creation_input_tokens",
            ],
            vec![
                ("input_tokens", non_negative_integer()),
                ("output_tokens", non_negative_integer()),
                ("cache_read_input_tokens", non_negative_integer()),
                ("cache_creation_input_tokens", non_negative_integer()),
                ("reasoning_tokens", non_negative_integer()),
                ("cost_usd", number()),
            ],
        ),
    );
    add(
        "ExtensionStateStatus",
        object(
            &["text", "level"],
            vec![
                ("text", string()),
                (
                    "level",
                    enum_strings(&["info", "warning", "error", "success"]),
                ),
            ],
        ),
    );
    add(
        "ExtensionStateSnapshot",
        object(
            &["extension", "key", "revision", "value"],
            vec![
                ("extension", string()),
                ("key", string()),
                ("revision", non_negative_integer()),
                ("value", any()),
                ("status", reference("ExtensionStateStatus")),
            ],
        ),
    );
    add(
        "UiDescriptorProgress",
        object(
            &["current"],
            vec![
                ("current", non_negative_integer()),
                ("total", non_negative_integer()),
            ],
        ),
    );
    add(
        "UiDescriptor",
        object(
            &["extension", "id", "slot", "text"],
            vec![
                ("extension", string()),
                ("id", string()),
                (
                    "slot",
                    enum_strings(&[
                        "status",
                        "widget",
                        "header",
                        "footer",
                        "toast",
                        "above_editor",
                        "below_editor",
                    ]),
                ),
                ("text", string()),
                ("title", string()),
                ("detail", string()),
                (
                    "level",
                    enum_strings(&["info", "warning", "error", "success"]),
                ),
                ("progress", reference("UiDescriptorProgress")),
                ("custom_type", string()),
                ("ephemeral", boolean()),
                ("ttl_ms", non_negative_integer()),
                ("lines", array(string())),
            ],
        ),
    );
    add(
        "UiRenderSlots",
        object(
            &[],
            vec![
                ("header", string()),
                ("summary", string()),
                ("body", string()),
                ("detail", string()),
            ],
        ),
    );
    add(
        "UiRenderDescriptor",
        object(
            &["extension", "kind", "custom_type", "fallback_text"],
            vec![
                ("extension", string()),
                ("kind", enum_strings(&["message", "entry", "tool"])),
                ("custom_type", string()),
                ("fallback_text", string()),
                ("title", string()),
                ("label", string()),
                ("accent", string()),
                ("structured_content", any()),
                ("slots", reference("UiRenderSlots")),
                ("group_key", string()),
                ("group_label", string()),
            ],
        ),
    );
    add(
        "UiCspPolicy",
        object(
            &[],
            vec![
                ("script_src", array(string())),
                ("connect_src", array(string())),
                ("style_src", array(string())),
                ("img_src", array(string())),
            ],
        ),
    );
    add(
        "UiResourceDeclaration",
        object(
            &["uri", "extension", "fallback_text"],
            vec![
                ("uri", string()),
                ("extension", string()),
                ("title", string()),
                ("fallback_text", string()),
                ("structured_content", any()),
                ("csp", reference("UiCspPolicy")),
                (
                    "permissions",
                    array(enum_strings(&[
                        "read_session",
                        "write_session",
                        "clipboard_read",
                        "clipboard_write",
                        "network",
                    ])),
                ),
            ],
        ),
    );
    add(
        "SnapshotMessage",
        object(
            &["message"],
            vec![("entry_id", string()), ("message", reference("Message"))],
        ),
    );
    add(
        "ActiveTurn",
        object(
            &["turn_id", "index"],
            vec![("turn_id", string()), ("index", non_negative_integer())],
        ),
    );
    add(
        "ExecutionRef",
        object(
            &["session_id", "agent_id", "invocation_id"],
            vec![
                ("session_id", string()),
                ("branch_id", string()),
                ("agent_id", string()),
                ("invocation_id", string()),
                ("operation_id", string()),
                ("parent_operation_id", string()),
            ],
        ),
    );
    add(
        "OperationKind",
        one_of(vec![
            enum_strings(&[
                "tool",
                "nested_tool",
                "command",
                "extension_callback",
                "compaction",
                "web_search",
            ]),
            object(&["custom"], vec![("custom", string())]),
        ]),
    );
    add(
        "ExecutionFrame",
        one_of(vec![
            tagged_variant("type", "invocation", &[], vec![]),
            tagged_variant(
                "type",
                "step",
                &["index"],
                vec![("index", non_negative_integer())],
            ),
            tagged_variant(
                "type",
                "model_call",
                &["model_call_id"],
                vec![("model_call_id", string())],
            ),
            tagged_variant(
                "type",
                "model_attempt",
                &["model_call_id", "attempt"],
                vec![
                    ("model_call_id", string()),
                    ("attempt", non_negative_integer()),
                ],
            ),
            tagged_variant(
                "type",
                "operation",
                &["kind", "attempt"],
                vec![
                    ("kind", reference("OperationKind")),
                    ("attempt", non_negative_integer()),
                ],
            ),
        ]),
    );
    add(
        "ActiveBackgroundWork",
        object(
            &["background_tasks", "subagents"],
            vec![
                ("background_tasks", non_negative_integer()),
                ("subagents", non_negative_integer()),
            ],
        ),
    );
    add(
        "ModelCapabilitiesSummary",
        object(
            &[],
            vec![
                ("input_modalities", array(string())),
                ("output_modalities", array(string())),
                ("tool_call", boolean()),
                ("reasoning", boolean()),
                ("reasoning_levels", array(string())),
                ("prompt_caching", boolean()),
                ("structured_output", string()),
            ],
        ),
    );
    add(
        "ModelPricingSummary",
        object(
            &[],
            vec![
                ("input_per_million", number()),
                ("output_per_million", number()),
                ("cache_read_per_million", number()),
                ("cache_write_per_million", number()),
            ],
        ),
    );
    add(
        "ModelSummary",
        object(
            &["id", "provider", "context_window", "max_output_tokens"],
            vec![
                ("id", string()),
                ("provider", string()),
                ("api", string()),
                ("context_window", non_negative_integer()),
                ("max_output_tokens", non_negative_integer()),
                ("capabilities", reference("ModelCapabilitiesSummary")),
                ("pricing", reference("ModelPricingSummary")),
                ("base_url_override", string()),
                ("context_window_overridden", boolean()),
            ],
        ),
    );
    add(
        "ModelListResult",
        object(
            &["models"],
            vec![("models", array(reference("ModelSummary")))],
        ),
    );
    add(
        "SubsessionState",
        enum_strings(&[
            "running",
            "idle",
            "paused",
            "failed",
            "timed_out",
            "interrupted",
            "killed",
        ]),
    );
    add(
        "SubsessionPhase",
        enum_strings(&["starting", "running", "returning", "finished"]),
    );
    add(
        "SubsessionDescriptor",
        object(
            &[
                "child_session_id",
                "parent_session_id",
                "label",
                "state",
                "phase",
            ],
            vec![
                ("child_session_id", string()),
                ("parent_session_id", string()),
                ("label", string()),
                ("description", string()),
                ("state", reference("SubsessionState")),
                ("pause_reason", string()),
                ("phase", reference("SubsessionPhase")),
                ("started_at_ms", non_negative_integer()),
                ("ended_at_ms", non_negative_integer()),
                ("duration_ms", non_negative_integer()),
                ("model", string()),
                ("color", string()),
                ("tool_use_id", string()),
                ("pending_approvals", non_negative_integer()),
                ("interactive", boolean()),
                ("depth", non_negative_integer()),
                ("usage", reference("SessionUsageSummary")),
                ("last_activity_at_ms", non_negative_integer()),
                ("current_activity", string()),
                ("error", string()),
            ],
        ),
    );
    add(
        "TriggerKind",
        enum_strings(&["subsession", "profile", "resource", "custom"]),
    );
    add(
        "TriggerItem",
        object(
            &["id", "label", "insert_text", "kind"],
            vec![
                ("id", string()),
                ("label", string()),
                ("insert_text", string()),
                ("description", string()),
                ("kind", reference("TriggerKind")),
                ("group", string()),
                ("color", string()),
                ("disambiguator", string()),
            ],
        ),
    );
    add(
        "TriggerGroup",
        object(
            &["prefix", "kind", "title"],
            vec![
                ("prefix", string()),
                ("kind", reference("TriggerKind")),
                ("title", string()),
                ("items", array(reference("TriggerItem"))),
            ],
        ),
    );
    add(
        "TriggerListParams",
        object(
            &["session_id"],
            vec![
                ("session_id", string()),
                ("prefix", string()),
                ("query", string()),
            ],
        ),
    );
    add(
        "TriggerListResult",
        object(&[], vec![("groups", array(reference("TriggerGroup")))]),
    );
    add(
        "SessionCreateParams",
        object(
            &[],
            vec![
                ("model", string()),
                ("cwd", string()),
                ("profile", string()),
            ],
        ),
    );
    add(
        "SessionForkParams",
        object(
            &["session_id"],
            vec![
                ("session_id", string()),
                ("from_entry_id", string()),
                ("profile", string()),
                ("client_request_id", string()),
                ("expected_revision", non_negative_integer()),
            ],
        ),
    );
    add(
        "SessionListParams",
        object(
            &[],
            vec![
                ("parent_session_id", string()),
                ("include_children", boolean()),
            ],
        ),
    );
    add(
        "SessionRelationship",
        object(
            &[],
            vec![("parent_session_id", string()), ("kind", string())],
        ),
    );
    add(
        "SessionListEntry",
        object(
            &["session_id", "entry_count", "message_count"],
            vec![
                ("session_id", string()),
                ("name", string()),
                ("leaf", string()),
                ("entry_count", non_negative_integer()),
                ("message_count", non_negative_integer()),
                ("updated_at", non_negative_integer()),
                ("model", string()),
                ("last_user_message", string()),
                ("status", string()),
                ("resumable", boolean()),
                ("relationship", reference("SessionRelationship")),
                ("subsession", reference("SubsessionDescriptor")),
            ],
        ),
    );
    add(
        "PendingInteraction",
        object(
            &["id", "kind"],
            vec![
                ("id", string()),
                ("kind", any()),
                ("session_id", string()),
                ("parent_session_id", string()),
                ("source_label", string()),
                ("invocation_id", string()),
                ("operation_id", string()),
                ("attempt", non_negative_integer()),
                ("argument_digest", string()),
                ("reason", any()),
                ("approval_mode", enum_strings(&["standard", "user_once"])),
                ("always_allow_unavailable_reason", string()),
                ("execution_scope", string()),
                ("execution_scope_label", string()),
                ("suggestions", array(string())),
                ("scope_options", array(any())),
                ("remaining_timeout_ms", non_negative_integer()),
            ],
        ),
    );
    add(
        "InteractionResolveParams",
        object(
            &["session_id", "interaction_id", "resolution"],
            vec![
                ("session_id", string()),
                ("interaction_id", string()),
                ("resolution", reference("InteractionResolution")),
                ("invocation_id", string()),
                ("operation_id", string()),
                ("attempt", non_negative_integer()),
                ("argument_digest", string()),
            ],
        ),
    );
    add(
        "ThemeDescriptor",
        object(
            &["name"],
            vec![
                ("name", string()),
                ("description", string()),
                ("data", any()),
            ],
        ),
    );
    add(
        "Snapshot",
        object(
            &[
                "session_id",
                "log_epoch",
                "seq",
                "status",
                "info",
                "messages",
                "pending_interactions",
            ],
            vec![
                ("session_id", string()),
                ("log_epoch", non_negative_integer()),
                ("seq", non_negative_integer()),
                ("commit_seq", non_negative_integer()),
                ("writer_epoch", non_negative_integer()),
                ("branch_id", string()),
                ("head", string()),
                (
                    "status",
                    enum_strings(&["idle", "running", "paused", "killed"]),
                ),
                ("pause_reason", string()),
                ("resumable", boolean()),
                ("subsession", reference("SubsessionDescriptor")),
                ("subsessions", array(reference("SubsessionDescriptor"))),
                ("active_turn", reference("ActiveTurn")),
                ("active_work", reference("ActiveBackgroundWork")),
                ("tasks", array(reference("TaskDescriptor"))),
                ("info", reference("SessionInfo")),
                ("messages", array(reference("SnapshotMessage"))),
                ("history_cursor", string()),
                (
                    "pending_interactions",
                    array(reference("PendingInteraction")),
                ),
                ("pending_ui_prompt_count", non_negative_integer()),
                (
                    "pending_extension_ui",
                    array(reference("ExtensionUiShowParams")),
                ),
                ("usage", reference("SessionUsageSummary")),
                (
                    "extension_states",
                    array(reference("ExtensionStateSnapshot")),
                ),
                ("ui_descriptors", array(reference("UiDescriptor"))),
                (
                    "ui_render_descriptors",
                    array(reference("UiRenderDescriptor")),
                ),
                ("ui_resources", array(reference("UiResourceDeclaration"))),
                ("themes", array(reference("ThemeDescriptor"))),
                ("queued_inputs", array(reference("QueuedInputItem"))),
                ("diagnostics", array(reference("DiagnosticEntry"))),
            ],
        ),
    );
    add(
        "ArtifactRef",
        object(
            &["id", "location", "bytes"],
            vec![
                ("id", string()),
                ("location", string()),
                ("bytes", non_negative_integer()),
                ("sha256", string()),
            ],
        ),
    );
    add(
        "AttachmentRef",
        object(
            &["ref", "name", "media_type", "bytes", "sha256", "kind"],
            vec![
                ("ref", reference("ArtifactRef")),
                ("name", string()),
                ("media_type", string()),
                ("bytes", non_negative_integer()),
                ("sha256", string()),
                ("kind", enum_strings(&["image", "audio", "video", "file"])),
            ],
        ),
    );
    add(
        "QueuedInputItem",
        object(
            &[
                "id",
                "text",
                "behavior",
                "attachment_count",
                "created_at_ms",
            ],
            vec![
                ("id", string()),
                ("text", string()),
                ("behavior", enum_strings(&["steer", "follow_up"])),
                ("attachment_count", non_negative_integer()),
                ("attachments", array(reference("AttachmentRef"))),
                ("created_at_ms", non_negative_integer()),
            ],
        ),
    );
    add(
        "SessionDequeueInputParams",
        object(
            &["session_id", "input_id"],
            vec![("session_id", string()), ("input_id", string())],
        ),
    );
    add(
        "SessionDequeueInputResult",
        object(&[], vec![("removed", reference("QueuedInputItem"))]),
    );
    add(
        "SessionLoadResult",
        object(&["snapshot"], vec![("snapshot", reference("Snapshot"))]),
    );
    add(
        "SessionReadParams",
        object(&["session_id"], vec![("session_id", string())]),
    );
    add(
        "SessionReadResult",
        object(&["snapshot"], vec![("snapshot", reference("Snapshot"))]),
    );
    add(
        "SessionCompactParams",
        object(
            &["session_id"],
            vec![
                ("session_id", string()),
                ("instructions", string()),
                ("client_request_id", string()),
                ("expected_revision", non_negative_integer()),
            ],
        ),
    );
    add(
        "SessionContinueParams",
        object(
            &["session_id"],
            vec![
                ("session_id", string()),
                ("recovery_note", string()),
                ("client_request_id", string()),
                ("expected_revision", non_negative_integer()),
            ],
        ),
    );
    add(
        "SessionContinueResult",
        object(
            &["session_id", "invocation_id"],
            vec![
                ("session_id", string()),
                ("invocation_id", string()),
                ("parent_invocation_id", string()),
            ],
        ),
    );
    add(
        "SessionSubscribeResult",
        object(
            &["snapshot", "replayed"],
            vec![("snapshot", reference("Snapshot")), ("replayed", boolean())],
        ),
    );
}
