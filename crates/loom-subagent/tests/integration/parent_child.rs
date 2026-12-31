use loom_subagent::{ChildSessionMode, ChildSessionSpec, ParentChildRecord, SubagentDefinition};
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
