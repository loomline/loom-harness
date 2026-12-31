use loom_protocol::*;
use serde_json::json;

#[test]
fn session_tree_params_and_results_roundtrip() {
    let params = SessionTreeParams {
        session_id: "s1".into(),
    };
    let value = serde_json::to_value(&params).unwrap();
    assert_eq!(value, json!({"session_id": "s1"}));
    assert_eq!(
        serde_json::from_value::<SessionTreeParams>(value).unwrap(),
        params
    );
    assert!(serde_json::from_value::<SessionTreeParams>(json!({})).is_err());

    let result = SessionTreeResult {
        session_id: "s1".into(),
        leaf: Some("a1".into()),
        active_path: vec!["u1".into(), "a1".into()],
        nodes: vec![
            SessionTreeNode {
                id: "u1".into(),
                parent_id: None,
                kind: "message".into(),
                role: Some("user".into()),
                label: Some("hello".into()),
                user_label: Some("checkpoint".into()),
                summary: None,
                on_path: true,
            },
            SessionTreeNode {
                id: "bs1".into(),
                parent_id: Some("u1".into()),
                kind: "branch_summary".into(),
                role: None,
                label: Some("summary".into()),
                user_label: None,
                summary: Some("summary".into()),
                on_path: false,
            },
        ],
    };
    let value = serde_json::to_value(&result).unwrap();
    assert_eq!(value["leaf"], "a1");
    assert_eq!(value["active_path"], json!(["u1", "a1"]));
    assert_eq!(value["nodes"][0]["on_path"], true);
    assert_eq!(value["nodes"][0]["user_label"], "checkpoint");
    assert!(value["nodes"][0].get("parent_id").is_none());
    assert!(value["nodes"][0].get("summary").is_none());
    assert_eq!(value["nodes"][1]["parent_id"], "u1");
    assert!(value["nodes"][1].get("user_label").is_none());
    assert_eq!(value["nodes"][1]["summary"], "summary");
    assert_eq!(
        serde_json::from_value::<SessionTreeResult>(value).unwrap(),
        result
    );

    let empty: SessionTreeResult = serde_json::from_value(json!({"session_id": "s1"})).unwrap();
    assert_eq!(empty.leaf, None);
    assert!(empty.active_path.is_empty());
    assert!(empty.nodes.is_empty());
}

#[test]
fn session_switch_leaf_params_and_result_roundtrip() {
    let params = SessionSwitchLeafParams {
        session_id: "s1".into(),
        entry_id: "u1".into(),
        summarize: true,
        client_request_id: None,
        expected_revision: None,
    };
    let value = serde_json::to_value(&params).unwrap();
    assert_eq!(
        value,
        json!({"session_id": "s1", "entry_id": "u1", "summarize": true})
    );
    assert_eq!(
        serde_json::from_value::<SessionSwitchLeafParams>(value).unwrap(),
        params
    );

    let defaulted: SessionSwitchLeafParams =
        serde_json::from_value(json!({"session_id": "s1", "entry_id": "u1"})).unwrap();
    assert!(!defaulted.summarize);
    assert!(
        serde_json::from_value::<SessionSwitchLeafParams>(
            json!({"session_id": "s1", "summarize": true})
        )
        .is_err()
    );

    let result = SessionSwitchLeafResult {
        session_id: "s1".into(),
        leaf: Some("bs1".into()),
        summary: Some("branch summary".into()),
    };
    let value = serde_json::to_value(&result).unwrap();
    assert_eq!(
        value,
        json!({"session_id": "s1", "leaf": "bs1", "summary": "branch summary"})
    );
    assert_eq!(
        serde_json::from_value::<SessionSwitchLeafResult>(value).unwrap(),
        result
    );

    let minimal: SessionSwitchLeafResult =
        serde_json::from_value(json!({"session_id": "s1", "leaf": "u1"})).unwrap();
    assert_eq!(minimal.summary, None);
    let value = serde_json::to_value(&minimal).unwrap();
    assert!(value.get("summary").is_none());
}
