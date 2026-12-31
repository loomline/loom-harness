use loom_protocol::{
    ActiveBackgroundWork, ServerCapabilities, SessionEvent, TaskDescriptor, TaskListParams,
    TaskListResult, TaskReadOutputParams, TaskReadOutputResult, TaskSendInputParams,
    TaskSendInputResult, TaskStopParams, TaskStopResult, methods, protocol_schema,
};
use serde_json::json;

#[test]
fn task_descriptor_and_events_roundtrip_and_are_transient() {
    let descriptor = TaskDescriptor {
        id: "task-1".to_string(),
        kind: "shell".to_string(),
        label: "cargo test".to_string(),
        state: "exited".to_string(),
        exit_code: Some(0),
        error: None,
        timeout_kind: None,
        started_at_ms: Some(10),
        ended_at_ms: Some(50),
        duration_ms: Some(40),
        interactive: false,
        artifact_ref: Some("blob:abc123".to_string()),
    };
    let encoded = serde_json::to_value(&descriptor).unwrap();
    assert_eq!(encoded["id"], "task-1");
    assert_eq!(encoded["exit_code"], 0);
    assert!(encoded.get("error").is_none());
    let decoded: TaskDescriptor = serde_json::from_value(encoded).unwrap();
    assert_eq!(decoded, descriptor);

    let task_event = SessionEvent::TaskUpdated {
        task: descriptor.clone(),
    };
    assert!(task_event.is_transient());
    let task_json = serde_json::to_value(&task_event).unwrap();
    assert_eq!(task_json["type"], "task_updated");
    assert_eq!(
        serde_json::from_value::<SessionEvent>(task_json).unwrap(),
        task_event
    );

    let work_event = SessionEvent::ActiveWorkUpdated {
        active_work: ActiveBackgroundWork {
            background_tasks: 2,
            subagents: 1,
        },
    };
    assert!(work_event.is_transient());
    let work_json = serde_json::to_value(&work_event).unwrap();
    assert_eq!(work_json["type"], "active_work_updated");
    assert_eq!(work_json["active_work"]["background_tasks"], 2);
    assert_eq!(
        serde_json::from_value::<SessionEvent>(work_json).unwrap(),
        work_event
    );
}

#[test]
fn task_rpc_payloads_and_capabilities_roundtrip_and_match_schema() {
    let schema = protocol_schema();
    for method in [
        methods::TASK_LIST,
        methods::TASK_READ_OUTPUT,
        methods::TASK_STOP,
        methods::TASK_SEND_INPUT,
    ] {
        assert!(
            schema["methods"]
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m == method),
            "schema missing method {method}"
        );
    }

    let caps: ServerCapabilities = serde_json::from_value(json!({})).unwrap();
    assert!(!caps.tasks);
    assert!(serde_json::to_value(&caps).unwrap().get("tasks").is_none());

    let list_params = TaskListParams {
        session_id: "s1".to_string(),
    };
    assert_eq!(
        serde_json::from_value::<TaskListParams>(serde_json::to_value(&list_params).unwrap())
            .unwrap(),
        list_params
    );
    let list_result = TaskListResult::default();
    assert!(list_result.tasks.is_empty());

    let read_params = TaskReadOutputParams {
        session_id: "s1".to_string(),
        task_id: "t1".to_string(),
        offset: Some(12),
        max_bytes: Some(1024),
    };
    assert_eq!(
        serde_json::from_value::<TaskReadOutputParams>(serde_json::to_value(&read_params).unwrap())
            .unwrap(),
        read_params
    );
    let read_result = TaskReadOutputResult {
        task_id: "t1".to_string(),
        chunk: "hello".to_string(),
        next_offset: 17,
        eof: true,
        truncated: false,
    };
    assert_eq!(
        serde_json::from_value::<TaskReadOutputResult>(serde_json::to_value(&read_result).unwrap())
            .unwrap(),
        read_result
    );

    let stop_params = TaskStopParams {
        session_id: "s1".to_string(),
        task_id: "t1".to_string(),
        reason: Some("user cancelled".to_string()),
    };
    assert_eq!(
        serde_json::from_value::<TaskStopParams>(serde_json::to_value(&stop_params).unwrap())
            .unwrap(),
        stop_params
    );
    let stop_result = TaskStopResult { task: None };
    assert!(
        serde_json::to_value(&stop_result)
            .unwrap()
            .get("task")
            .is_none()
    );

    let input_params = TaskSendInputParams {
        session_id: "s1".to_string(),
        task_id: "t1".to_string(),
        input: "y\n".to_string(),
    };
    assert_eq!(
        serde_json::from_value::<TaskSendInputParams>(serde_json::to_value(&input_params).unwrap())
            .unwrap(),
        input_params
    );
    let input_result = TaskSendInputResult { accepted: true };
    assert_eq!(
        serde_json::from_value::<TaskSendInputResult>(serde_json::to_value(&input_result).unwrap())
            .unwrap(),
        input_result
    );
}
