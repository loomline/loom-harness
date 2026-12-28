use loom_protocol::events::{SessionInfo, SessionUsageSummary};
use loom_protocol::results::{SessionStatus, Snapshot};

fn snapshot(usage: Option<SessionUsageSummary>) -> Snapshot {
    Snapshot {
        session_id: "s1".to_string(),
        log_epoch: 1,
        seq: 2,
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
        usage,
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
fn snapshot_without_usage_field_deserializes_to_none() {
    let value = serde_json::json!({
        "session_id": "s1",
        "log_epoch": 0,
        "seq": 0,
        "status": "idle",
        "messages": [],
        "pending_interactions": []
    });
    let snapshot: Snapshot = serde_json::from_value(value).unwrap();
    assert_eq!(snapshot.usage, None);
}

#[test]
fn snapshot_none_usage_is_not_serialized() {
    let value = serde_json::to_value(snapshot(None)).unwrap();
    assert!(value.get("usage").is_none());
}

#[test]
fn snapshot_usage_roundtrips() {
    let usage = SessionUsageSummary {
        input_tokens: 1000,
        output_tokens: 100,
        cache_read_input_tokens: 500,
        cache_creation_input_tokens: 200,
        reasoning_tokens: None,
        cost_usd: Some(0.0054),
    };
    let original = snapshot(Some(usage.clone()));
    let value = serde_json::to_value(&original).unwrap();
    assert_eq!(
        value.get("usage").unwrap(),
        &serde_json::json!({
            "input_tokens": 1000,
            "output_tokens": 100,
            "cache_read_input_tokens": 500,
            "cache_creation_input_tokens": 200,
            "cost_usd": 0.0054
        })
    );
    let decoded: Snapshot = serde_json::from_value(value).unwrap();
    assert_eq!(decoded, original);
}

#[test]
fn usage_summary_defaults_missing_fields_and_omits_unpriced_cost() {
    let summary: SessionUsageSummary = serde_json::from_value(serde_json::json!({})).unwrap();
    assert_eq!(
        summary,
        SessionUsageSummary {
            input_tokens: 0,
            output_tokens: 0,
            cache_read_input_tokens: 0,
            cache_creation_input_tokens: 0,
            reasoning_tokens: None,
            cost_usd: None,
        }
    );
    let value = serde_json::to_value(&summary).unwrap();
    assert!(value.get("cost_usd").is_none());
    assert_eq!(value.get("input_tokens"), Some(&serde_json::json!(0)));

    let partial: SessionUsageSummary =
        serde_json::from_value(serde_json::json!({ "input_tokens": 7, "output_tokens": 3 }))
            .unwrap();
    assert_eq!(partial.input_tokens, 7);
    assert_eq!(partial.output_tokens, 3);
    assert_eq!(partial.cache_read_input_tokens, 0);
    assert_eq!(partial.cache_creation_input_tokens, 0);
    assert_eq!(partial.cost_usd, None);
}
