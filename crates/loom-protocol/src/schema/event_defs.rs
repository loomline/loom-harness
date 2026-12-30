use serde_json::{Map, Value};

use super::{
    any, array, boolean, enum_strings, error_kinds, error_phases, event_variant,
    non_negative_integer, number, object, one_of, reference, string, tagged_variant,
};

pub(super) fn add_definitions(defs: &mut Map<String, Value>) {
    let mut add = |name: &str, schema: Value| {
        defs.insert(name.to_string(), schema);
    };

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
        enum_strings(&["completed", "cancelled", "error", "max_turns", "suspended"]),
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
            tagged_variant("type", "approved", &[], vec![("grant_scope", any())]),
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
                ("reasoning_tokens", non_negative_integer()),
            ],
        ),
    );
    add(
        "FailureOrigin",
        enum_strings(&[
            "provider",
            "tool",
            "environment",
            "harness",
            "policy",
            "session",
            "extension",
            "delegation",
            "protocol",
            "user",
        ]),
    );
    let disposition_values: Vec<Value> = [
        loom_core::ErrorDisposition::RespondToModel,
        loom_core::ErrorDisposition::RetryTransient,
        loom_core::ErrorDisposition::CompactAndRetry,
        loom_core::ErrorDisposition::AskUser,
        loom_core::ErrorDisposition::DenyAction,
        loom_core::ErrorDisposition::AbortTurn,
        loom_core::ErrorDisposition::HostOnly,
    ]
    .into_iter()
    .map(|value| serde_json::to_value(value).expect("ErrorDisposition serializes to string"))
    .collect();
    add(
        "ErrorDisposition",
        serde_json::json!({ "type": "string", "enum": disposition_values }),
    );
    add(
        "SideEffectState",
        enum_strings(&["not_started", "none", "committed", "unknown"]),
    );
    add(
        "ErrorVisibility",
        enum_strings(&["model", "user", "both", "audit_only"]),
    );
    add(
        "ToolFailure",
        object(
            &["origin", "kind", "retryable", "side_effect"],
            vec![
                ("origin", reference("FailureOrigin")),
                ("kind", error_kinds()),
                ("phase", error_phases()),
                ("retryable", boolean()),
                ("side_effect", reference("SideEffectState")),
                ("code", string()),
                ("hint", string()),
            ],
        ),
    );
    add(
        "FailureRecord",
        object(
            &[
                "origin",
                "kind",
                "retryable",
                "disposition",
                "side_effect",
                "visibility",
                "message",
            ],
            vec![
                ("origin", reference("FailureOrigin")),
                ("kind", error_kinds()),
                ("phase", error_phases()),
                ("retryable", boolean()),
                ("disposition", reference("ErrorDisposition")),
                ("side_effect", reference("SideEffectState")),
                ("visibility", reference("ErrorVisibility")),
                ("code", string()),
                ("provider_code", string()),
                ("http_status", non_negative_integer()),
                ("retry_after_ms", non_negative_integer()),
                ("request_id", string()),
                ("attempts", non_negative_integer()),
                ("message", string()),
                ("hint", string()),
                ("source", string()),
            ],
        ),
    );
    add(
        "ToolResult",
        object(
            &["content"],
            vec![
                ("content", array(any())),
                ("is_error", boolean()),
                ("synthetic", boolean()),
                ("error", reference("LoomError")),
                ("failure", reference("ToolFailure")),
                ("structured_output", any()),
            ],
        ),
    );
    add(
        "ToolResultBlock",
        tagged_variant(
            "type",
            "tool_result",
            &["tool_call_id", "content"],
            vec![
                ("tool_call_id", string()),
                ("tool_name", string()),
                ("content", array(any())),
                ("is_error", boolean()),
                ("synthetic", boolean()),
                ("failure", reference("ToolFailure")),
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
                ("execution", reference("ExecutionRef")),
                ("frame", reference("ExecutionFrame")),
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
                    ("result", reference("ToolResult")),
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
                    ("tokens_before", non_negative_integer()),
                    ("summary", string()),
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
            event_variant(
                "subsession_updated",
                &["descriptor"],
                vec![("descriptor", reference("SubsessionDescriptor"))],
            ),
            event_variant(
                "task_updated",
                &["task"],
                vec![("task", reference("TaskDescriptor"))],
            ),
            event_variant(
                "active_work_updated",
                &["active_work"],
                vec![("active_work", reference("ActiveBackgroundWork"))],
            ),
            event_variant(
                "board_posted",
                &["board_id", "post"],
                vec![("board_id", string()), ("post", reference("BoardPostDto"))],
            ),
            event_variant("commands_changed", &[], vec![]),
            event_variant(
                "themes_changed",
                &[],
                vec![("themes", array(reference("ThemeDescriptor")))],
            ),
            event_variant(
                "ui_prompt_state_changed",
                &["active_count", "depth", "waiting_for_input"],
                vec![
                    ("active_count", non_negative_integer()),
                    ("depth", non_negative_integer()),
                    ("waiting_for_input", boolean()),
                ],
            ),
            event_variant(
                "queued_inputs_updated",
                &[],
                vec![("items", array(reference("QueuedInputItem")))],
            ),
            event_variant(
                "diagnostic",
                &["diagnostic"],
                vec![("diagnostic", reference("DiagnosticEntry"))],
            ),
            event_variant("custom", &[], vec![("data", any())]),
        ]),
    );
    add(
        "CommandOutputAction",
        enum_strings(&["display", "submit_to_model", "silent"]),
    );
    add(
        "CommandActionKind",
        enum_strings(&[
            "pick_model",
            "pick_session",
            "pick_thinking",
            "pick_fork",
            "pick_tree",
            "attach",
            "show_usage",
            "new_session",
            "rename_session",
            "compact",
            "inspect_subsessions",
            "jump_pending_approval",
            "inspect_board",
            "inspect_artifacts",
            "pick_permission_mode",
            "list_extensions",
            "reload_extensions",
            "reload_resources",
            "continue_session",
        ]),
    );
    add(
        "CommandAction",
        object(
            &["kind"],
            vec![
                ("kind", reference("CommandActionKind")),
                ("options", array(string())),
            ],
        ),
    );
    add(
        "KeybindingHint",
        object(
            &["chord"],
            vec![("chord", string()), ("description", string())],
        ),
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
                ("action", reference("CommandAction")),
                ("hidden", boolean()),
                ("overrides_local", boolean()),
                ("aliases", array(string())),
                ("has_completions", boolean()),
                ("keybinding_hint", reference("KeybindingHint")),
            ],
        ),
    );
    add(
        "CommandCompleteParams",
        object(
            &["session_id", "command", "prefix"],
            vec![
                ("session_id", string()),
                ("command", string()),
                ("prefix", string()),
                ("limit", non_negative_integer()),
            ],
        ),
    );
    add(
        "CommandCompleteResult",
        object(
            &["items", "truncated"],
            vec![
                ("items", array(reference("TriggerItem"))),
                ("truncated", boolean()),
            ],
        ),
    );
    add(
        "CommandRunResult",
        object(
            &["output"],
            vec![
                ("output", string()),
                ("command", reference("CommandInfo")),
                ("output_action", reference("CommandOutputAction")),
            ],
        ),
    );
    add(
        "DiagnosticSeverity",
        enum_strings(&["error", "warning", "info"]),
    );
    add(
        "DiagnosticLevel",
        enum_strings(&["info", "warning", "error"]),
    );
    add(
        "DiagnosticEntry",
        object(
            &["key", "source", "level", "summary"],
            vec![
                ("key", string()),
                ("source", string()),
                ("level", reference("DiagnosticLevel")),
                ("summary", string()),
                ("detail", string()),
                ("remediation", string()),
            ],
        ),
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
    add(
        "ResourceReloadParams",
        object(&["session_id"], vec![("session_id", string())]),
    );
    add(
        "ResourceReloadResult",
        object(
            &[
                "added",
                "updated",
                "removed",
                "invalid",
                "generation",
                "model_index_changed",
                "commands_changed",
            ],
            vec![
                ("added", array(string())),
                ("updated", array(string())),
                ("removed", array(string())),
                ("invalid", array(string())),
                ("generation", non_negative_integer()),
                ("diagnostics", array(reference("ResourceDiagnosticInfo"))),
                ("model_index_changed", boolean()),
                ("commands_changed", boolean()),
            ],
        ),
    );
}
