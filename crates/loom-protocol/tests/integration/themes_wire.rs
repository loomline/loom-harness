use loom_core::CommitSeq;
use loom_protocol::params::PROTOCOL_VERSION;
use loom_protocol::results::{SessionStatus, Snapshot, ThemeDescriptor};
use loom_protocol::{SessionEvent, SessionInfo};
use serde_json::json;

fn empty_snapshot() -> Snapshot {
    Snapshot {
        session_id: "s1".to_string(),
        log_epoch: 1,
        seq: 0,
        commit_seq: CommitSeq::default(),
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
fn snapshot_themes_omitted_when_empty_and_round_trip_when_present() {
    assert_eq!(PROTOCOL_VERSION, 1);

    let empty = empty_snapshot();
    let encoded_empty = serde_json::to_value(&empty).expect("serialize empty snapshot");
    assert!(
        encoded_empty.get("themes").is_none(),
        "empty themes must be omitted: {encoded_empty}"
    );

    let theme = ThemeDescriptor {
        name: "ocean".to_string(),
        description: Some("Ocean dark theme".to_string()),
        data: json!({"base": "dark", "accent": "#38bdf8", "bg": "#0f172a"}),
    };
    let mut populated = empty;
    populated.themes = vec![theme.clone()];
    let encoded = serde_json::to_value(&populated).expect("serialize populated snapshot");
    assert_eq!(encoded["themes"][0]["name"], "ocean");

    let decoded: Snapshot = serde_json::from_value(encoded).expect("deserialize snapshot");
    assert_eq!(decoded.themes, vec![theme]);
}

#[test]
fn themes_changed_event_is_transient_and_round_trips() {
    let event = SessionEvent::ThemesChanged {
        themes: vec![ThemeDescriptor {
            name: "paper".to_string(),
            description: None,
            data: json!({"base": "light", "accent": "blue"}),
        }],
    };
    assert!(event.is_transient());

    let encoded = serde_json::to_value(&event).expect("serialize themes_changed");
    assert_eq!(encoded["type"], "themes_changed");
    assert_eq!(encoded["themes"][0]["name"], "paper");

    let decoded: SessionEvent = serde_json::from_value(encoded).expect("deserialize event");
    assert_eq!(decoded, event);
}
