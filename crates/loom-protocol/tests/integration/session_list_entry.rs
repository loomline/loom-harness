use loom_protocol::results::{SessionListEntry, SessionListResult, SessionRelationship};
use serde_json::json;

#[test]
fn session_list_entry_relationship_roundtrips_and_omits_none() {
    let child: SessionListEntry = serde_json::from_value(json!({
        "session_id": "child",
        "name": "do X",
        "relationship": {
            "parent_session_id": "parent",
            "kind": "child"
        },
        "entry_count": 2,
        "message_count": 1
    }))
    .unwrap();
    let relationship = child.relationship.as_ref().expect("relationship");
    assert_eq!(relationship.parent_session_id.as_deref(), Some("parent"));
    assert_eq!(relationship.kind.as_deref(), Some("child"));
    let value = serde_json::to_value(SessionListResult {
        sessions: vec![child],
    })
    .unwrap();
    assert_eq!(
        value["sessions"][0]["relationship"]["parent_session_id"],
        "parent"
    );

    let ordinary: SessionListEntry = serde_json::from_value(json!({
        "session_id": "ordinary",
        "entry_count": 0,
        "message_count": 0
    }))
    .unwrap();
    assert_eq!(ordinary.relationship, None);
    assert_eq!(ordinary.last_user_message, None);
    assert_eq!(ordinary.status, None);
    assert!(!ordinary.resumable);
    let value = serde_json::to_value(&ordinary).unwrap();
    assert!(value.get("relationship").is_none());
    assert!(value.get("last_user_message").is_none());
    assert!(value.get("status").is_none());
    assert!(value.get("resumable").is_none());

    let previewed: SessionListEntry = serde_json::from_value(json!({
        "session_id": "p1",
        "entry_count": 5,
        "message_count": 4,
        "last_user_message": "fix the parser",
        "status": "paused",
        "resumable": true
    }))
    .unwrap();
    assert_eq!(
        previewed.last_user_message.as_deref(),
        Some("fix the parser")
    );
    assert_eq!(previewed.status.as_deref(), Some("paused"));
    assert!(previewed.resumable);
}

#[test]
fn session_relationship_omits_absent_fields() {
    let relationship = SessionRelationship {
        parent_session_id: Some("parent".to_string()),
        kind: None,
    };
    let value = serde_json::to_value(relationship).unwrap();
    assert_eq!(value, json!({"parent_session_id": "parent"}));
}
