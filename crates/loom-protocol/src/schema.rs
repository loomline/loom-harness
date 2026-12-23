//! Deterministic JSON Schema description of the app-server wire contracts.
//!
//! The schema is hand-built from the crate's public constants and wire structs
//! so it needs no derive or reflection dependency. `docs/protocol/schema.json`
//! is generated from [`protocol_schema_json`] and checked by a test.

use serde_json::{Map, Value, json};

use crate::methods;
use crate::params::{EXTENSION_API_VERSION, PROTOCOL_VERSION};
use crate::results::SNAPSHOT_MESSAGE_LIMIT;

fn string() -> Value {
    json!({ "type": "string" })
}

fn integer() -> Value {
    json!({ "type": "integer" })
}

fn non_negative_integer() -> Value {
    json!({ "type": "integer", "minimum": 0 })
}

fn number() -> Value {
    json!({ "type": "number" })
}

fn boolean() -> Value {
    json!({ "type": "boolean" })
}

fn any() -> Value {
    json!({})
}

fn array(items: Value) -> Value {
    json!({ "type": "array", "items": items })
}

fn enum_strings(values: &[&str]) -> Value {
    json!({ "type": "string", "enum": values })
}

fn literal(value: &str) -> Value {
    json!({ "const": value })
}

fn reference(name: &str) -> Value {
    json!({ "$ref": format!("#/definitions/{name}") })
}

fn object(required: &[&str], properties: Vec<(&str, Value)>) -> Value {
    let mut map = Map::new();
    for (name, schema) in properties {
        map.insert(name.to_string(), schema);
    }
    let mut schema = Map::new();
    schema.insert("type".to_string(), json!("object"));
    if !required.is_empty() {
        schema.insert("required".to_string(), json!(required));
    }
    schema.insert("properties".to_string(), Value::Object(map));
    Value::Object(schema)
}

fn tagged_variant(
    tag_key: &str,
    tag_value: &str,
    required: &[&str],
    properties: Vec<(&str, Value)>,
) -> Value {
    let mut all_required = vec![tag_key];
    all_required.extend_from_slice(required);
    let mut all_properties = vec![(tag_key, literal(tag_value))];
    all_properties.extend(properties);
    object(&all_required, all_properties)
}

fn event_variant(name: &str, required: &[&str], properties: Vec<(&str, Value)>) -> Value {
    tagged_variant("type", name, required, properties)
}

fn one_of(variants: Vec<Value>) -> Value {
    json!({ "oneOf": variants })
}

fn error_kinds() -> Value {
    enum_strings(&[
        "auth",
        "permission",
        "invalid_request",
        "not_found",
        "rate_limit",
        "upstream",
        "network",
        "timeout",
        "context_overflow",
        "unsupported_media",
        "tool_error",
        "tool_timeout",
        "cancelled",
        "config",
        "session",
        "internal",
    ])
}

fn definitions() -> Value {
    let mut defs = Map::new();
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
                (
                    "phase",
                    enum_strings(&[
                        "setup",
                        "transport",
                        "stream",
                        "tool",
                        "hook",
                        "middleware",
                        "compaction",
                        "session",
                        "protocol",
                        "unknown",
                    ]),
                ),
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
        "SessionPlanState",
        object(
            &["active"],
            vec![("active", boolean()), ("contents", string())],
        ),
    );
    add(
        "SessionInfo",
        object(
            &[],
            vec![
                ("name", string()),
                ("model", string()),
                ("permission_mode", string()),
                ("thinking_level", string()),
                ("plan", reference("SessionPlanState")),
                ("context", reference("ContextUsage")),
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
                    enum_strings(&["status", "widget", "header", "footer", "toast"]),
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
                ("status", enum_strings(&["idle", "running"])),
                ("active_turn", reference("ActiveTurn")),
                ("info", reference("SessionInfo")),
                ("messages", array(reference("SnapshotMessage"))),
                ("history_cursor", string()),
                ("pending_interactions", array(any())),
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
            ],
        ),
    );
    add(
        "SessionLoadResult",
        object(&["snapshot"], vec![("snapshot", reference("Snapshot"))]),
    );
    add(
        "SessionSubscribeResult",
        object(
            &["snapshot", "replayed"],
            vec![("snapshot", reference("Snapshot")), ("replayed", boolean())],
        ),
    );

    add(
        "MessageDelta",
        one_of(vec![
            tagged_variant(
                "type",
                "text_delta",
                &["index", "delta"],
                vec![("index", non_negative_integer()), ("delta", string())],
            ),
            tagged_variant(
                "type",
                "thinking_delta",
                &["index", "delta"],
                vec![("index", non_negative_integer()), ("delta", string())],
            ),
            tagged_variant(
                "type",
                "thinking_signature_delta",
                &["index", "delta"],
                vec![("index", non_negative_integer()), ("delta", string())],
            ),
            tagged_variant(
                "type",
                "tool_call_start",
                &["index", "id", "name"],
                vec![
                    ("index", non_negative_integer()),
                    ("id", string()),
                    ("name", string()),
                ],
            ),
            tagged_variant(
                "type",
                "tool_call_args_delta",
                &["index", "delta"],
                vec![("index", non_negative_integer()), ("delta", string())],
            ),
            tagged_variant(
                "type",
                "block_end",
                &["index"],
                vec![("index", non_negative_integer())],
            ),
        ]),
    );
    add(
        "ToolUpdate",
        one_of(vec![
            tagged_variant(
                "kind",
                "stdout_delta",
                &["delta"],
                vec![("delta", string())],
            ),
            tagged_variant(
                "kind",
                "stderr_delta",
                &["delta"],
                vec![("delta", string())],
            ),
            tagged_variant("kind", "progress", &["data"], vec![("data", any())]),
        ]),
    );
    add(
        "Role",
        enum_strings(&["system", "user", "assistant", "tool"]),
    );
    add(
        "StopReason",
        enum_strings(&[
            "end_turn",
            "tool_use",
            "max_tokens",
            "stop_sequence",
            "cancelled",
            "error",
        ]),
    );
    add(
        "AgentEndReason",
        enum_strings(&["completed", "cancelled", "error", "max_turns"]),
    );
    add(
        "RetryOutcome",
        enum_strings(&["succeeded", "exhausted", "cancelled"]),
    );
    add(
        "CompactionOutcome",
        enum_strings(&["compacted", "skipped", "failed"]),
    );
    add(
        "CompactionTrigger",
        one_of(vec![
            tagged_variant(
                "type",
                "threshold",
                &["estimated_tokens"],
                vec![("estimated_tokens", non_negative_integer())],
            ),
            tagged_variant(
                "type",
                "overflow",
                &["attempt"],
                vec![("attempt", non_negative_integer())],
            ),
            tagged_variant("type", "manual", &[], vec![]),
        ]),
    );
    add(
        "InteractionResolution",
        one_of(vec![
            tagged_variant("type", "approved", &[], vec![]),
            tagged_variant("type", "approved_always", &[], vec![]),
            tagged_variant("type", "denied", &[], vec![("reason", string())]),
            tagged_variant("type", "answered", &["answer"], vec![("answer", string())]),
        ]),
    );
    add(
        "Usage",
        object(
            &[],
            vec![
                ("input_tokens", non_negative_integer()),
                ("output_tokens", non_negative_integer()),
                ("cache_read_input_tokens", non_negative_integer()),
                ("cache_creation_input_tokens", non_negative_integer()),
                ("budget_units", number()),
            ],
        ),
    );
    add(
        "Message",
        object(
            &["role", "content"],
            vec![
                ("role", reference("Role")),
                ("content", array(any())),
                ("stop_reason", reference("StopReason")),
                ("usage", reference("Usage")),
                ("provider", string()),
                ("model", string()),
                ("provenance", any()),
            ],
        ),
    );
    add(
        "TruncatedOutput",
        object(
            &["total_bytes", "ref"],
            vec![("total_bytes", non_negative_integer()), ("ref", any())],
        ),
    );
    add(
        "SessionEventParams",
        object(
            &[
                "session_id",
                "log_epoch",
                "seq",
                "event_id",
                "timestamp",
                "event",
            ],
            vec![
                ("session_id", string()),
                ("log_epoch", non_negative_integer()),
                ("seq", non_negative_integer()),
                ("event_id", string()),
                ("timestamp", non_negative_integer()),
                ("event", reference("SessionEvent")),
            ],
        ),
    );
    add(
        "SessionEvent",
        one_of(vec![
            event_variant("agent_start", &[], vec![]),
            event_variant(
                "agent_end",
                &["reason"],
                vec![("reason", reference("AgentEndReason"))],
            ),
            event_variant(
                "state_changed",
                &["info"],
                vec![("info", reference("SessionInfo"))],
            ),
            event_variant(
                "turn_start",
                &["turn_id", "index"],
                vec![("turn_id", string()), ("index", non_negative_integer())],
            ),
            event_variant(
                "turn_end",
                &["turn_id", "index"],
                vec![
                    ("turn_id", string()),
                    ("index", non_negative_integer()),
                    ("usage", reference("Usage")),
                    ("stop_reason", reference("StopReason")),
                    ("reason", reference("AgentEndReason")),
                    ("context", reference("ContextUsage")),
                ],
            ),
            event_variant(
                "message_start",
                &["message_id", "role", "turn_id"],
                vec![
                    ("message_id", string()),
                    ("role", reference("Role")),
                    ("turn_id", string()),
                ],
            ),
            event_variant(
                "message_delta",
                &["message_id", "delta"],
                vec![
                    ("message_id", string()),
                    ("delta", reference("MessageDelta")),
                ],
            ),
            event_variant(
                "message_end",
                &["message_id", "message"],
                vec![
                    ("message_id", string()),
                    ("message", reference("Message")),
                    ("context", reference("ContextUsage")),
                ],
            ),
            event_variant(
                "tool_start",
                &["tool_call_id", "tool_name", "arguments"],
                vec![
                    ("tool_call_id", string()),
                    ("tool_name", string()),
                    ("arguments", any()),
                ],
            ),
            event_variant(
                "tool_update",
                &["tool_call_id", "tool_name", "update"],
                vec![
                    ("tool_call_id", string()),
                    ("tool_name", string()),
                    ("update", reference("ToolUpdate")),
                ],
            ),
            event_variant(
                "tool_end",
                &["tool_call_id", "tool_name", "result", "is_error"],
                vec![
                    ("tool_call_id", string()),
                    ("tool_name", string()),
                    ("result", any()),
                    ("is_error", boolean()),
                    ("error", reference("LoomError")),
                    ("duration_ms", non_negative_integer()),
                    ("truncated", reference("TruncatedOutput")),
                ],
            ),
            event_variant(
                "interaction_pending",
                &["interaction"],
                vec![("interaction", any())],
            ),
            event_variant(
                "interaction_resolved",
                &["interaction_id", "resolution"],
                vec![
                    ("interaction_id", string()),
                    ("resolution", reference("InteractionResolution")),
                ],
            ),
            event_variant(
                "retry_start",
                &["attempt", "delay_ms", "reason"],
                vec![
                    ("attempt", non_negative_integer()),
                    ("delay_ms", non_negative_integer()),
                    ("reason", reference("LoomError")),
                    ("status_code", non_negative_integer()),
                    ("provider_code", string()),
                ],
            ),
            event_variant(
                "retry_end",
                &["attempt", "outcome"],
                vec![
                    ("attempt", non_negative_integer()),
                    ("outcome", reference("RetryOutcome")),
                ],
            ),
            event_variant(
                "compaction_start",
                &["trigger"],
                vec![("trigger", reference("CompactionTrigger"))],
            ),
            event_variant(
                "compaction_end",
                &["trigger", "outcome"],
                vec![
                    ("trigger", reference("CompactionTrigger")),
                    ("outcome", reference("CompactionOutcome")),
                    ("error", reference("LoomError")),
                    ("context", reference("ContextUsage")),
                ],
            ),
            event_variant(
                "error",
                &["error"],
                vec![("error", reference("LoomError")), ("turn_id", string())],
            ),
            event_variant(
                "extension_state",
                &["extension", "key", "revision", "value"],
                vec![
                    ("extension", string()),
                    ("key", string()),
                    ("revision", non_negative_integer()),
                    ("value", any()),
                    ("status", reference("ExtensionStateStatus")),
                ],
            ),
            event_variant(
                "ui_descriptors",
                &[],
                vec![
                    ("descriptors", array(reference("UiDescriptor"))),
                    ("render_descriptors", array(reference("UiRenderDescriptor"))),
                ],
            ),
            event_variant(
                "ui_resources",
                &[],
                vec![("ui_resources", array(reference("UiResourceDeclaration")))],
            ),
            event_variant("custom", &[], vec![("data", any())]),
        ]),
    );
    add(
        "CommandOutputAction",
        enum_strings(&["display", "submit_to_model"]),
    );
    add(
        "CommandInfo",
        object(
            &["name"],
            vec![
                ("name", string()),
                ("description", string()),
                (
                    "kind",
                    enum_strings(&["extension", "skill", "template", "builtin"]),
                ),
                ("source", string()),
                ("argument_hint", string()),
                ("output_action", reference("CommandOutputAction")),
                ("hidden", boolean()),
                ("overrides_local", boolean()),
            ],
        ),
    );
    add(
        "DiagnosticSeverity",
        enum_strings(&["error", "warning", "info"]),
    );
    add(
        "ResourceDiagnosticInfo",
        object(
            &["code", "severity", "path", "message"],
            vec![
                ("code", string()),
                ("severity", reference("DiagnosticSeverity")),
                ("kind", string()),
                ("name", string()),
                ("path", string()),
                ("replaced_path", string()),
                ("message", string()),
            ],
        ),
    );
    add(
        "CommandListResult",
        object(
            &["commands"],
            vec![
                ("commands", array(reference("CommandInfo"))),
                ("diagnostics", array(reference("ResourceDiagnosticInfo"))),
            ],
        ),
    );
    add(
        "ExtensionReloadResult",
        object(
            &["reloaded"],
            vec![
                ("reloaded", boolean()),
                ("diagnostics", array(reference("ResourceDiagnosticInfo"))),
            ],
        ),
    );

    Value::Object(defs)
}

/// Deterministic JSON Schema document describing the app-server protocol.
///
/// Top-level `protocol_version`, `extension_api_version`, `methods`,
/// `notifications`, and `snapshot_message_limit` mirror the Rust constants;
/// `definitions` holds reusable schemas for envelopes, handshake payloads,
/// snapshots, session events, UI descriptors, and errors.
pub fn protocol_schema() -> Value {
    json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "$id": "https://loom.dev/protocol/schema/1.json",
        "title": "loom app-server protocol",
        "description": "Wire envelope, handshake, snapshot, session event, extension UI descriptor, and error schemas for the loom app-server protocol version 1.",
        "protocol_version": PROTOCOL_VERSION,
        "extension_api_version": EXTENSION_API_VERSION,
        "snapshot_message_limit": SNAPSHOT_MESSAGE_LIMIT,
        "methods": methods::ALL,
        "notifications": [
            methods::SESSION_EVENT,
            methods::EXTENSION_UI_SHOW,
            methods::EXTENSION_UI_UPDATE,
            methods::EXTENSION_UI_CLOSE,
        ],
        "definitions": definitions(),
    })
}

/// Pretty-printed [`protocol_schema`] with a trailing newline, suitable for
/// committing as `docs/protocol/schema.json`.
pub fn protocol_schema_json() -> String {
    let mut output = serde_json::to_string_pretty(&protocol_schema())
        .expect("protocol schema value is always serializable");
    output.push('\n');
    output
}
