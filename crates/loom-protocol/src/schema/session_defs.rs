use serde_json::{Map, Value};

use super::{any, array, boolean, enum_strings, non_negative_integer, object, reference, string};

pub(super) fn add_definitions(defs: &mut Map<String, Value>) {
    let mut add = |name: &str, schema: Value| {
        defs.insert(name.to_string(), schema);
    };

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
                ("query", string()),
                ("named_only", boolean()),
                ("scope", string()),
                ("sort", string()),
            ],
        ),
    );
    add(
        "SessionSetModelParams",
        object(
            &["session_id", "model"],
            vec![
                ("session_id", string()),
                ("model", string()),
                ("provider", string()),
                ("save_as_default", boolean()),
            ],
        ),
    );
    add(
        "SessionSetThinkingParams",
        object(
            &["session_id", "level"],
            vec![
                ("session_id", string()),
                ("level", string()),
                ("save_as_default", boolean()),
            ],
        ),
    );
    add(
        "SessionSetLabelParams",
        object(
            &["session_id", "entry_id"],
            vec![
                ("session_id", string()),
                ("entry_id", string()),
                ("label", string()),
                ("expected_revision", non_negative_integer()),
            ],
        ),
    );
    add(
        "SessionSetLabelResult",
        object(
            &["session_id", "entry_id", "revision"],
            vec![
                ("session_id", string()),
                ("entry_id", string()),
                ("label", string()),
                ("revision", non_negative_integer()),
            ],
        ),
    );
    add(
        "SessionTreeNode",
        object(
            &["id", "kind"],
            vec![
                ("id", string()),
                ("parent_id", string()),
                ("kind", string()),
                ("role", string()),
                ("label", string()),
                ("user_label", string()),
                ("summary", string()),
                ("on_path", boolean()),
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
            &[
                "session_id",
                "interaction_id",
                "resolution",
                "invocation_id",
                "operation_id",
                "attempt",
                "argument_digest",
            ],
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
