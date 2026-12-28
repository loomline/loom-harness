use serde_json::{Map, Value};

use super::{array, boolean, integer, non_negative_integer, object, reference, string};

pub(super) fn add_definitions(defs: &mut Map<String, Value>) {
    let mut add = |name: &str, schema: Value| {
        defs.insert(name.to_string(), schema);
    };

    add(
        "TaskDescriptor",
        object(
            &["id", "kind", "label", "state"],
            vec![
                ("id", string()),
                ("kind", string()),
                ("label", string()),
                ("state", string()),
                ("exit_code", integer()),
                ("error", string()),
                ("timeout_kind", string()),
                ("started_at_ms", non_negative_integer()),
                ("ended_at_ms", non_negative_integer()),
                ("duration_ms", non_negative_integer()),
                ("interactive", boolean()),
                ("artifact_ref", string()),
            ],
        ),
    );
    add(
        "TaskListParams",
        object(&["session_id"], vec![("session_id", string())]),
    );
    add(
        "TaskListResult",
        object(&[], vec![("tasks", array(reference("TaskDescriptor")))]),
    );
    add(
        "TaskReadOutputParams",
        object(
            &["session_id", "task_id"],
            vec![
                ("session_id", string()),
                ("task_id", string()),
                ("offset", non_negative_integer()),
                ("max_bytes", non_negative_integer()),
            ],
        ),
    );
    add(
        "TaskReadOutputResult",
        object(
            &["task_id", "chunk", "next_offset", "eof", "truncated"],
            vec![
                ("task_id", string()),
                ("chunk", string()),
                ("next_offset", non_negative_integer()),
                ("eof", boolean()),
                ("truncated", boolean()),
            ],
        ),
    );
    add(
        "TaskStopParams",
        object(
            &["session_id", "task_id"],
            vec![
                ("session_id", string()),
                ("task_id", string()),
                ("reason", string()),
            ],
        ),
    );
    add(
        "TaskStopResult",
        object(&[], vec![("task", reference("TaskDescriptor"))]),
    );
    add(
        "TaskSendInputParams",
        object(
            &["session_id", "task_id", "input"],
            vec![
                ("session_id", string()),
                ("task_id", string()),
                ("input", string()),
            ],
        ),
    );
    add(
        "TaskSendInputResult",
        object(&["accepted"], vec![("accepted", boolean())]),
    );
}
