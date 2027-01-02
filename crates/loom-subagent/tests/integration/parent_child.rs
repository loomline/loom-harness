use loom_core::PermissionMode;
use loom_subagent::{
    ChildPhase, ChildSessionMode, ChildSessionSpec, ChildState, ParentChildRecord, StopMode,
    SubagentDefinition, SubagentLimits, SubagentRuntime, TrackedChildMeta,
};
use serde_json::json;

#[test]
fn parent_child_record_carries_definition_and_omits_absent_optionals() {
    let spec = ChildSessionSpec::new("parent", ChildSessionMode::Fresh)
        .with_name("task")
        .with_definition(SubagentDefinition::named("reviewer"));
    let record = ParentChildRecord::from_spec(&spec, "child");
    assert_eq!(record.definition.as_deref(), Some("reviewer"));
    let value = serde_json::to_value(&record).unwrap();
    assert_eq!(
        value,
        json!({
            "parent_session_id": "parent",
            "child_session_id": "child",
            "mode": "fresh",
            "name": "task",
            "definition": "reviewer"
        })
    );
    assert!(value.get("parent_entry_id").is_none());

    let default_spec = ChildSessionSpec::new("parent", ChildSessionMode::Fresh);
    let default_record = ParentChildRecord::from_spec(&default_spec, "child");
    assert_eq!(default_record.definition.as_deref(), Some("subagent"));

    let blank_spec = ChildSessionSpec::new("parent", ChildSessionMode::Fresh)
        .with_definition(SubagentDefinition::named("  "));
    let blank_record = ParentChildRecord::from_spec(&blank_spec, "child");
    assert_eq!(blank_record.definition, None);
    assert!(
        serde_json::to_value(&blank_record)
            .unwrap()
            .get("definition")
            .is_none()
    );
}

#[test]
fn depth_two_child_can_reply_to_parent_but_not_grandparent_or_killed_parent() {
    let runtime = SubagentRuntime::new(SubagentLimits::new(4, 5).with_max_depth(3));
    let writable_def = SubagentDefinition::named("lead")
        .with_read_only(false)
        .with_permission_mode(PermissionMode::new(PermissionMode::ACCEPT_EDITS));
    let readonly_def = SubagentDefinition::named("reviewer")
        .with_read_only(true)
        .with_permission_mode(PermissionMode::new(PermissionMode::DEFAULT));

    assert!(runtime.ensure_tracked_child(
        "session-b",
        TrackedChildMeta::new("session-a", Some(&writable_def), 1, None),
        ChildState::Running,
        ChildPhase::Running,
    ));
    assert!(runtime.ensure_tracked_child(
        "session-c",
        TrackedChildMeta::new("session-b", Some(&readonly_def), 2, None),
        ChildState::Running,
        ChildPhase::Running,
    ));
    assert!(runtime.ensure_tracked_child(
        "session-d",
        TrackedChildMeta::new("session-b", Some(&readonly_def), 2, None),
        ChildState::Running,
        ChildPhase::Running,
    ));

    // Direct child -> parent replies work even across depth >= 2 and when
    // replying from a read-only child to a writable parent.
    runtime.authorize_message("session-c", "session-b").unwrap();
    runtime.authorize_message("session-b", "session-c").unwrap();
    runtime.authorize_message("session-b", "session-a").unwrap();

    // Grandchild -> grandparent and sibling messaging stay denied without grants.
    assert!(runtime.authorize_message("session-c", "session-a").is_err());
    assert!(runtime.authorize_message("session-c", "session-d").is_err());

    // Killed parent remains unreachable.
    runtime
        .stop_subtree_with_mode("session-b", StopMode::Kill)
        .unwrap();
    assert!(runtime.authorize_message("session-c", "session-b").is_err());
}
