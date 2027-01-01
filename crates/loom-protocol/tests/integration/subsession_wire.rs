use loom_core::PendingInteraction;
use loom_protocol::events::SessionEvent;
use loom_protocol::params::{SessionCreateParams, SessionForkParams, SessionListParams};
use loom_protocol::results::{CommandActionKind, SessionListEntry, SessionStatus};
use loom_protocol::subsession::{SubsessionDescriptor, SubsessionPhase, SubsessionState};
use loom_protocol::triggers::{
    TriggerGroup, TriggerItem, TriggerKind, TriggerListParams, TriggerListResult,
};
use loom_protocol::{methods, protocol_schema};
use serde_json::json;

#[test]
fn subsession_descriptor_and_event_roundtrip() {
    let descriptor = SubsessionDescriptor {
        child_session_id: "child-1".to_string(),
        parent_session_id: "parent-1".to_string(),
        root_session_id: Some("parent-1".to_string()),
        label: "worker".to_string(),
        description: "runs unit tests".to_string(),
        state: SubsessionState::Paused,
        pause_reason: Some("quota_exhausted".to_string()),
        phase: SubsessionPhase::Running,
        started_at_ms: Some(100),
        ended_at_ms: None,
        duration_ms: None,
        model: Some("model-b".to_string()),
        color: Some("accent".to_string()),
        tool_use_id: Some("call-9".to_string()),
        pending_approvals: 2,
        interactive: true,
        depth: Some(1),
        usage: None,
        last_activity_at_ms: Some(150),
        current_activity: Some("running tests".to_string()),
        error: None,
    };
    let encoded = serde_json::to_value(&descriptor).unwrap();
    assert_eq!(encoded["state"], "paused");
    assert_eq!(encoded["phase"], "running");
    assert_eq!(encoded["pause_reason"], "quota_exhausted");
    let decoded: SubsessionDescriptor = serde_json::from_value(encoded).unwrap();
    assert_eq!(decoded, descriptor);

    let event = SessionEvent::SubsessionUpdated {
        descriptor: descriptor.clone(),
    };
    let event_json = serde_json::to_value(&event).unwrap();
    assert_eq!(event_json["type"], "subsession_updated");
    assert_eq!(event_json["descriptor"]["child_session_id"], "child-1");
    let roundtrip: SessionEvent = serde_json::from_value(event_json).unwrap();
    assert_eq!(roundtrip, event);
}

#[test]
fn session_status_and_command_action_variants_serialize_snake_case() {
    assert_eq!(
        serde_json::to_value(SessionStatus::Paused).unwrap(),
        json!("paused")
    );
    assert_eq!(
        serde_json::to_value(SessionStatus::Killed).unwrap(),
        json!("killed")
    );
    assert_eq!(
        serde_json::to_value(CommandActionKind::InspectSubsessions).unwrap(),
        json!("inspect_subsessions")
    );
    assert_eq!(
        serde_json::to_value(CommandActionKind::JumpPendingApproval).unwrap(),
        json!("jump_pending_approval")
    );
}

#[test]
fn create_fork_list_and_attribution_fields_roundtrip_and_omit_none() {
    let create: SessionCreateParams =
        serde_json::from_value(json!({"model": "m1", "profile": "researcher"})).unwrap();
    assert_eq!(create.profile.as_deref(), Some("researcher"));
    let minimal_create = serde_json::to_value(SessionCreateParams::default()).unwrap();
    assert!(minimal_create.get("profile").is_none());

    let fork: SessionForkParams =
        serde_json::from_value(json!({"session_id": "s1", "profile": "reviewer"})).unwrap();
    assert_eq!(fork.profile.as_deref(), Some("reviewer"));

    let list: SessionListParams =
        serde_json::from_value(json!({"parent_session_id": "p1", "include_children": false}))
            .unwrap();
    assert_eq!(list.parent_session_id.as_deref(), Some("p1"));
    assert_eq!(list.include_children, Some(false));

    let entry: SessionListEntry = serde_json::from_value(json!({
        "session_id": "c1",
        "entry_count": 1,
        "message_count": 1
    }))
    .unwrap();
    assert!(entry.subsession.is_none());
    assert!(
        serde_json::to_value(&entry)
            .unwrap()
            .get("subsession")
            .is_none()
    );

    let interaction = PendingInteraction::user_input("i1", "confirm?")
        .with_parent_session_id("parent-1")
        .with_source_label("worker#1");
    let value = serde_json::to_value(&interaction).unwrap();
    assert_eq!(value["parent_session_id"], "parent-1");
    assert_eq!(value["source_label"], "worker#1");
    let decoded: PendingInteraction = serde_json::from_value(value).unwrap();
    assert_eq!(decoded, interaction);
}

#[test]
fn trigger_list_wire_types_and_schema_entry() {
    let params = TriggerListParams {
        session_id: "s1".to_string(),
        prefix: Some("@".to_string()),
        query: Some("work".to_string()),
    };
    let roundtrip: TriggerListParams =
        serde_json::from_value(serde_json::to_value(&params).unwrap()).unwrap();
    assert_eq!(roundtrip, params);

    let result = TriggerListResult {
        groups: vec![TriggerGroup {
            prefix: "@".to_string(),
            kind: TriggerKind::Subsession,
            title: "Active subsessions".to_string(),
            items: vec![TriggerItem {
                id: "child-1".to_string(),
                label: "worker#1".to_string(),
                insert_text: "@worker#1 ".to_string(),
                description: "runs tests".to_string(),
                kind: TriggerKind::Subsession,
                group: Some("subsessions".to_string()),
                color: Some("info".to_string()),
                disambiguator: Some("#1".to_string()),
            }],
        }],
    };
    let value = serde_json::to_value(&result).unwrap();
    assert_eq!(value["groups"][0]["kind"], "subsession");
    assert_eq!(value["groups"][0]["items"][0]["disambiguator"], "#1");
    let decoded: TriggerListResult = serde_json::from_value(value).unwrap();
    assert_eq!(decoded, result);

    let schema = protocol_schema();
    assert!(
        schema["methods"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m == methods::TRIGGER_LIST)
    );
}
