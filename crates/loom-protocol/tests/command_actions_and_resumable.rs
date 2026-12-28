use loom_protocol::results::{
    CommandAction, CommandActionKind, CommandOutputAction, SessionStatus, Snapshot,
};
use loom_protocol::{SessionInfo, protocol_schema};
use serde_json::json;

fn base_snapshot() -> Snapshot {
    Snapshot {
        session_id: "session-1".to_string(),
        log_epoch: 1,
        seq: 1,
        commit_seq: Default::default(),
        writer_epoch: 0,
        branch_id: None,
        head: None,
        status: SessionStatus::Idle,
        pause_reason: None,
        resumable: false,
        subsession: None,
        subsessions: Vec::new(),
        active_turn: None,
        active_work: None,
        tasks: Vec::new(),
        info: SessionInfo::default(),
        messages: Vec::new(),
        history_cursor: None,
        pending_interactions: Vec::new(),
        pending_ui_prompt_count: 0,
        pending_extension_ui: Vec::new(),
        usage: None,
        extension_states: Vec::new(),
        ui_descriptors: Vec::new(),
        ui_render_descriptors: Vec::new(),
        ui_resources: Vec::new(),
        themes: Vec::new(),
        queued_inputs: Vec::new(),
        diagnostics: Vec::new(),
    }
}

#[test]
fn new_command_action_kinds_round_trip_and_match_schema() {
    let schema = protocol_schema();
    let expected = [
        (
            CommandActionKind::PickPermissionMode,
            "pick_permission_mode",
        ),
        (CommandActionKind::ListExtensions, "list_extensions"),
        (CommandActionKind::ReloadExtensions, "reload_extensions"),
        (CommandActionKind::ReloadResources, "reload_resources"),
        (CommandActionKind::ContinueSession, "continue_session"),
    ];
    let allowed = schema["definitions"]["CommandActionKind"]["enum"]
        .as_array()
        .expect("CommandActionKind enum in schema");

    for (kind, wire) in expected {
        let action = CommandAction::new(kind);
        let value = serde_json::to_value(&action).unwrap();
        assert_eq!(value, json!({ "kind": wire }));
        let decoded: CommandAction = serde_json::from_value(value).unwrap();
        assert_eq!(decoded.kind, kind);
        assert!(
            allowed.iter().any(|entry| entry == wire),
            "schema missing CommandActionKind `{wire}`"
        );
    }
}

#[test]
fn command_output_action_silent_round_trips_and_matches_schema() {
    let schema = protocol_schema();
    let encoded = serde_json::to_value(CommandOutputAction::Silent).unwrap();
    assert_eq!(encoded, json!("silent"));
    let decoded: CommandOutputAction = serde_json::from_value(encoded).unwrap();
    assert_eq!(decoded, CommandOutputAction::Silent);
    let allowed = schema["definitions"]["CommandOutputAction"]["enum"]
        .as_array()
        .expect("CommandOutputAction enum in schema");
    assert!(
        allowed.iter().any(|entry| entry == "silent"),
        "schema missing CommandOutputAction `silent`"
    );
}

#[test]
fn snapshot_resumable_defaults_false_skips_when_false_and_serializes_when_true() {
    let schema = protocol_schema();
    let idle = base_snapshot();
    let idle_json = serde_json::to_value(&idle).unwrap();
    assert!(
        idle_json.get("resumable").is_none(),
        "false resumable must be omitted on wire: {idle_json}"
    );
    let decoded_idle: Snapshot = serde_json::from_value(idle_json).unwrap();
    assert!(!decoded_idle.resumable);

    let mut resumable = base_snapshot();
    resumable.status = SessionStatus::Paused;
    resumable.pause_reason = Some("quota_exhausted".to_string());
    resumable.resumable = true;
    let resumable_json = serde_json::to_value(&resumable).unwrap();
    assert_eq!(resumable_json["resumable"], json!(true));
    let decoded_resumable: Snapshot = serde_json::from_value(resumable_json).unwrap();
    assert!(decoded_resumable.resumable);

    assert_eq!(
        schema["definitions"]["Snapshot"]["properties"]["resumable"]["type"],
        json!("boolean")
    );
}
