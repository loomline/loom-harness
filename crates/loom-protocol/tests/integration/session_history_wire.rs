use loom_core::Message;
use loom_protocol::*;
use serde_json::json;

#[test]
fn session_history_params_roundtrip_and_optional_fields() {
    let params = SessionHistoryParams {
        session_id: "s1".into(),
        before_entry_id: Some("e3".into()),
        limit: Some(50),
    };
    let value = serde_json::to_value(&params).unwrap();
    assert_eq!(
        value,
        json!({"session_id": "s1", "before_entry_id": "e3", "limit": 50})
    );
    assert_eq!(
        serde_json::from_value::<SessionHistoryParams>(value).unwrap(),
        params
    );

    let minimal = SessionHistoryParams {
        session_id: "s1".into(),
        before_entry_id: None,
        limit: None,
    };
    let value = serde_json::to_value(&minimal).unwrap();
    assert_eq!(value, json!({"session_id": "s1"}));
    let parsed: SessionHistoryParams = serde_json::from_value(value).unwrap();
    assert_eq!(parsed, minimal);
    assert_eq!(DEFAULT_SESSION_HISTORY_LIMIT, 100);
    assert_eq!(MAX_SESSION_HISTORY_LIMIT, 500);
    assert_eq!(SNAPSHOT_MESSAGE_LIMIT, 200);

    assert!(serde_json::from_value::<SessionHistoryParams>(json!({})).is_err());
}

#[test]
fn session_history_result_roundtrip_and_optional_fields() {
    let result = SessionHistoryResult {
        session_id: "s1".into(),
        leaf: Some("e4".into()),
        messages: vec![
            SnapshotMessage {
                entry_id: Some("e3".into()),
                message: Message::user("hello"),
            },
            SnapshotMessage {
                entry_id: None,
                message: Message::user("[compaction summary]\nsummary"),
            },
        ],
        next_cursor: Some("e3".into()),
        child_event_cursor: Some(7),
    };
    let value = serde_json::to_value(&result).unwrap();
    assert_eq!(value["session_id"], "s1");
    assert_eq!(value["leaf"], "e4");
    assert_eq!(value["messages"][0]["entry_id"], "e3");
    assert!(value["messages"][1].get("entry_id").is_none());
    assert_eq!(value["next_cursor"], "e3");
    assert_eq!(value["child_event_cursor"], 7);
    assert_eq!(
        serde_json::from_value::<SessionHistoryResult>(value).unwrap(),
        result
    );

    let minimal: SessionHistoryResult =
        serde_json::from_value(json!({"session_id": "s1"})).unwrap();
    assert_eq!(minimal.leaf, None);
    assert!(minimal.messages.is_empty());
    assert_eq!(minimal.next_cursor, None);
    assert_eq!(minimal.child_event_cursor, None);
    let value = serde_json::to_value(&minimal).unwrap();
    assert!(value.get("leaf").is_none());
    assert!(value.get("next_cursor").is_none());
    assert!(value.get("child_event_cursor").is_none());
}
