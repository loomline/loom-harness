use std::sync::Arc;
use std::sync::atomic::AtomicUsize;

use loom_app_server::translate::Translator;
use loom_core::{
    AgentEvent, ContentBlock, ErrorDisposition, ErrorKind, ErrorPhase, ErrorVisibility,
    FailureOrigin, FailureRecord, Message, SideEffectState, ToolFailure, ToolResult,
};
use loom_protocol::SessionEvent;

#[test]
fn translator_sanitizes_tool_failure_on_tool_end_and_message_end() {
    let secret = "sk-proj-1234567890abcdefghijklmnopqrstuvwxyz";
    let raw_failure = ToolFailure {
        origin: FailureOrigin::Tool,
        kind: ErrorKind::Auth,
        phase: Some(ErrorPhase::Tool),
        retryable: false,
        side_effect: SideEffectState::NotStarted,
        code: Some(format!("token={secret}")),
        hint: Some(format!("replace key {secret}")),
    };
    let mut translator = Translator::new("turn-1".into(), Arc::new(AtomicUsize::new(0)));
    translator.translate(&AgentEvent::TurnStart { turn: 0 });

    let tool_end_events = translator.translate(&AgentEvent::ToolExecutionEnd {
        tool_call_id: "call-1".into(),
        tool_name: "fetch".into(),
        result: ToolResult {
            content: vec![ContentBlock::text("failed")],
            is_error: true,
            synthetic: false,
            error: None,
            failure: Some(raw_failure.clone()),
            structured_output: None,
        },
        is_error: true,
    });
    let tool_end = tool_end_events
        .iter()
        .find_map(|ev| match ev {
            SessionEvent::ToolEnd { result, .. } => Some(result),
            _ => None,
        })
        .expect("ToolEnd event");
    let wire_failure = tool_end.failure.as_ref().expect("wire ToolFailure");
    let serialized = serde_json::to_string(wire_failure).unwrap();
    assert!(!serialized.contains(secret), "secret leaked: {serialized}");
    assert_eq!(wire_failure.kind, ErrorKind::Auth);
    assert_eq!(wire_failure.origin, FailureOrigin::Tool);

    let msg_events = translator.translate(&AgentEvent::MessageEnd {
        message: Message::tool_results(vec![ContentBlock::ToolResult {
            tool_call_id: "call-1".into(),
            tool_name: Some("fetch".into()),
            content: vec![ContentBlock::text("failed")],
            is_error: true,
            synthetic: true,
            failure: Some(raw_failure),
        }]),
    });
    let [SessionEvent::MessageEnd { message, .. }] = msg_events.as_slice() else {
        panic!("expected MessageEnd, got {msg_events:?}");
    };
    let ContentBlock::ToolResult {
        synthetic,
        failure: Some(block_failure),
        ..
    } = &message.content[0]
    else {
        panic!("expected ToolResult block with failure");
    };
    assert!(*synthetic);
    let block_json = serde_json::to_string(block_failure).unwrap();
    assert!(!block_json.contains(secret), "secret leaked: {block_json}");
}

#[test]
fn session_info_round_trips_last_error_failure_record() {
    let record = FailureRecord {
        origin: FailureOrigin::Provider,
        kind: ErrorKind::ContentFiltered,
        phase: Some(ErrorPhase::Stream),
        retryable: false,
        disposition: ErrorDisposition::AbortTurn,
        side_effect: SideEffectState::NotStarted,
        visibility: ErrorVisibility::Both,
        code: None,
        provider_code: Some("refusal".into()),
        http_status: None,
        retry_after_ms: None,
        request_id: Some("req-123".into()),
        attempts: 1,
        message: "content refused".into(),
        hint: None,
    };
    let mut info = loom_protocol::SessionInfo::default();
    info.last_error = Some(record.clone());
    let encoded = serde_json::to_value(&info).unwrap();
    let decoded: loom_protocol::SessionInfo = serde_json::from_value(encoded).unwrap();
    assert_eq!(decoded.last_error, Some(record));
}
