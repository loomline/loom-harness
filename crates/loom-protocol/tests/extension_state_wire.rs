use loom_protocol::*;
use serde_json::json;

fn event_params(event: SessionEvent) -> SessionEventParams {
    SessionEventParams {
        session_id: "s1".into(),
        log_epoch: 1,
        seq: 7,
        event_id: "e7".into(),
        timestamp: 1_700_000_000_000,
        execution: None,
        frame: None,
        event,
    }
}

fn snapshot() -> Snapshot {
    Snapshot {
        session_id: "s1".into(),
        log_epoch: 0,
        seq: 0,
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
        messages: vec![],
        history_cursor: None,
        pending_interactions: vec![],
        pending_ui_prompt_count: 0,
        pending_extension_ui: Vec::new(),
        usage: None,
        extension_states: vec![],
        ui_descriptors: Vec::new(),
        ui_render_descriptors: Vec::new(),
        ui_resources: Vec::new(),
        themes: Vec::new(),
        queued_inputs: Vec::new(),
        diagnostics: Vec::new(),
    }
}

#[test]
fn extension_state_event_roundtrip_exact_wire_shape() {
    let event = SessionEvent::ExtensionState {
        extension: "loom-goal".into(),
        key: "goal".into(),
        revision: 3,
        value: json!({"status": "active", "tokens": {"used": 42}, "tags": ["a", 1]}),
        status: Some(ExtensionStateStatus {
            text: "goal: active".into(),
            level: ExtensionStateLevel::Warning,
        }),
    };
    let value = serde_json::to_value(&event).unwrap();
    assert_eq!(
        value,
        json!({
            "type": "extension_state",
            "extension": "loom-goal",
            "key": "goal",
            "revision": 3,
            "value": {"status": "active", "tokens": {"used": 42}, "tags": ["a", 1]},
            "status": {"text": "goal: active", "level": "warning"}
        })
    );
    let decoded: SessionEvent = serde_json::from_value(value).unwrap();
    assert_eq!(decoded, event);
}

#[test]
fn extension_state_event_omits_status_when_none() {
    let event = SessionEvent::ExtensionState {
        extension: "ext".into(),
        key: "k".into(),
        revision: 0,
        value: json!([[1, 2], 3.5, "text", null, true]),
        status: None,
    };
    let value = serde_json::to_value(&event).unwrap();
    assert_eq!(
        value,
        json!({
            "type": "extension_state",
            "extension": "ext",
            "key": "k",
            "revision": 0,
            "value": [[1, 2], 3.5, "text", null, true]
        })
    );
    assert!(value.get("status").is_none());
    let decoded: SessionEvent = serde_json::from_value(value).unwrap();
    assert_eq!(decoded, event);
}

#[test]
fn extension_state_levels_serialize_snake_case() {
    for (level, wire) in [
        (ExtensionStateLevel::Info, "info"),
        (ExtensionStateLevel::Warning, "warning"),
        (ExtensionStateLevel::Error, "error"),
        (ExtensionStateLevel::Success, "success"),
    ] {
        let status = ExtensionStateStatus {
            text: "status".into(),
            level,
        };
        let value = serde_json::to_value(&status).unwrap();
        assert_eq!(value, json!({"text": "status", "level": wire}));
        let decoded: ExtensionStateStatus = serde_json::from_value(value).unwrap();
        assert_eq!(decoded, status);
    }
    assert!(
        serde_json::from_value::<ExtensionStateStatus>(json!({
            "text": "status",
            "level": "fatal"
        }))
        .is_err()
    );
}

#[test]
fn extension_state_snapshot_roundtrip() {
    let state = ExtensionStateSnapshot {
        extension: "loom-goal".into(),
        key: "goal".into(),
        revision: 5,
        value: json!({"objective": "ship it", "count": 2}),
        status: Some(ExtensionStateStatus {
            text: "verified".into(),
            level: ExtensionStateLevel::Success,
        }),
    };
    let value = serde_json::to_value(&state).unwrap();
    assert_eq!(
        value,
        json!({
            "extension": "loom-goal",
            "key": "goal",
            "revision": 5,
            "value": {"objective": "ship it", "count": 2},
            "status": {"text": "verified", "level": "success"}
        })
    );
    let decoded: ExtensionStateSnapshot = serde_json::from_value(value).unwrap();
    assert_eq!(decoded, state);

    let without_status = ExtensionStateSnapshot {
        extension: "loom-goal".into(),
        key: "goal".into(),
        revision: 1,
        value: json!(null),
        status: None,
    };
    let value = serde_json::to_value(&without_status).unwrap();
    assert!(value.get("status").is_none());
    let decoded: ExtensionStateSnapshot = serde_json::from_value(value).unwrap();
    assert_eq!(decoded, without_status);
}

#[test]
fn snapshot_extension_states_optional_and_omitted_when_empty() {
    let legacy = json!({
        "session_id": "s1",
        "log_epoch": 0,
        "seq": 0,
        "status": "idle",
        "messages": [],
        "pending_interactions": []
    });
    let decoded: Snapshot = serde_json::from_value(legacy.clone()).unwrap();
    assert!(decoded.extension_states.is_empty());

    let empty = snapshot();
    let value = serde_json::to_value(&empty).unwrap();
    assert!(value.get("extension_states").is_none());

    let with_states = Snapshot {
        extension_states: vec![
            ExtensionStateSnapshot {
                extension: "loom-goal".into(),
                key: "goal".into(),
                revision: 2,
                value: json!({"objective": "ship it"}),
                status: Some(ExtensionStateStatus {
                    text: "active".into(),
                    level: ExtensionStateLevel::Info,
                }),
            },
            ExtensionStateSnapshot {
                extension: "other".into(),
                key: "flag".into(),
                revision: 1,
                value: json!(true),
                status: None,
            },
        ],
        ..snapshot()
    };
    let value = serde_json::to_value(&with_states).unwrap();
    assert_eq!(
        value["extension_states"],
        json!([
            {
                "extension": "loom-goal",
                "key": "goal",
                "revision": 2,
                "value": {"objective": "ship it"},
                "status": {"text": "active", "level": "info"}
            },
            {
                "extension": "other",
                "key": "flag",
                "revision": 1,
                "value": true
            }
        ])
    );
    let roundtrip: Snapshot = serde_json::from_value(value).unwrap();
    assert_eq!(roundtrip, with_states);
}

#[test]
fn session_event_params_wraps_extension_state() {
    let params = event_params(SessionEvent::ExtensionState {
        extension: "loom-goal".into(),
        key: "goal".into(),
        revision: 1,
        value: json!({"objective": "ship it"}),
        status: None,
    });
    let value = serde_json::to_value(&params).unwrap();
    assert_eq!(value["session_id"], "s1");
    assert_eq!(value["seq"], 7);
    assert_eq!(value["event_id"], "e7");
    assert_eq!(value["timestamp"], 1_700_000_000_000u64);
    assert_eq!(value["event"]["type"], "extension_state");
    assert_eq!(value["event"]["extension"], "loom-goal");
    assert_eq!(value["event"]["key"], "goal");
    assert_eq!(value["event"]["revision"], 1);
    assert_eq!(value["event"]["value"], json!({"objective": "ship it"}));
    let decoded: SessionEventParams = serde_json::from_value(value).unwrap();
    assert_eq!(decoded, params);
}

#[test]
fn malformed_extension_state_event_is_rejected() {
    let base = json!({
        "type": "extension_state",
        "extension": "loom-goal",
        "key": "goal",
        "revision": 1,
        "value": {}
    });
    for field in ["extension", "key", "revision", "value"] {
        let mut missing = base.clone();
        missing.as_object_mut().unwrap().remove(field);
        assert!(
            serde_json::from_value::<SessionEvent>(missing).is_err(),
            "missing {field} should fail"
        );
    }

    let mut bad_level = base.clone();
    bad_level["status"] = json!({"text": "x", "level": "fatal"});
    assert!(serde_json::from_value::<SessionEvent>(bad_level).is_err());

    let mut bad_revision = base;
    bad_revision["revision"] = json!("one");
    assert!(serde_json::from_value::<SessionEvent>(bad_revision).is_err());

    let missing_snapshot = json!({"extension": "ext", "key": "k", "value": {}});
    assert!(serde_json::from_value::<ExtensionStateSnapshot>(missing_snapshot).is_err());
}
