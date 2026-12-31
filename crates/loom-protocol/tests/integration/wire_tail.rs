use loom_core::{ArtifactRef, Message};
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

#[test]
fn new_wire_shapes_roundtrip_and_omit_optional_fields() {
    let mut info = SessionInfo::default();
    info.name = Some("work".into());
    info.model = Some("claude".into());
    info.permission_mode = Some("default".into());
    info.thinking_level = Some("medium".into());
    info.context = Some(ContextUsage {
        prompt_tokens: 400,
        context_window: 100_000,
        ..Default::default()
    });
    let state = SessionEvent::StateChanged { info };
    let value = serde_json::to_value(event_params(state.clone())).unwrap();
    assert_eq!(value["event"]["type"], "state_changed");
    assert_eq!(value["event"]["info"]["name"], "work");
    assert_eq!(value["event"]["info"]["thinking_level"], "medium");
    assert_eq!(value["event"]["info"]["context"]["context_window"], 100_000);
    assert_eq!(
        serde_json::from_value::<SessionEventParams>(value).unwrap(),
        event_params(state)
    );

    let minimal = serde_json::to_value(event_params(SessionEvent::MessageEnd {
        message_id: "m1".into(),
        message: Message::user("hi"),
        context: None,
    }))
    .unwrap();
    assert!(minimal["event"].get("context").is_none());

    let with_context = serde_json::to_value(event_params(SessionEvent::TurnEnd {
        turn_id: "t1".into(),
        index: 0,
        usage: None,
        stop_reason: None,
        reason: None,
        context: Some(ContextUsage {
            prompt_tokens: 12,
            context_window: 24,
            ..Default::default()
        }),
    }))
    .unwrap();
    assert_eq!(with_context["event"]["context"]["prompt_tokens"], 12);
    assert_eq!(with_context["event"]["context"]["context_window"], 24);

    let params: SessionSetThinkingParams =
        serde_json::from_value(json!({"session_id": "s1", "level": "high"})).unwrap();
    assert_eq!(
        serde_json::to_value(&params).unwrap(),
        json!({"session_id": "s1", "level": "high"})
    );
    let result: SessionSetThinkingResult =
        serde_json::from_value(json!({"session_id": "s1", "thinking_level": "high"})).unwrap();
    assert_eq!(
        serde_json::to_value(&result).unwrap(),
        json!({"session_id": "s1", "thinking_level": "high"})
    );
    let snapshot: Snapshot = serde_json::from_value(json!({
        "session_id": "s1",
        "log_epoch": 0,
        "seq": 0,
        "status": "idle"
    }))
    .unwrap();
    assert_eq!(snapshot.info, SessionInfo::default());
    assert!(snapshot.messages.is_empty());
    let entry: SessionListEntry = serde_json::from_value(json!({
        "session_id": "s1",
        "entry_count": 1,
        "message_count": 1
    }))
    .unwrap();
    assert_eq!(entry.updated_at, None);
    assert_eq!(entry.model, None);
}

#[test]
fn constants_match_protocol_contract() {
    assert_eq!(JSONRPC_VERSION, "2.0");
    assert_eq!(PROTOCOL_VERSION, 1);
    assert_eq!(EXTENSION_API_VERSION, 1);
    assert_eq!(methods::INITIALIZE, "initialize");
    assert_eq!(methods::SESSION_CREATE, "session/create");
    assert_eq!(methods::SESSION_LOAD, "session/load");
    assert_eq!(methods::SESSION_SUBSCRIBE, "session/subscribe");
    assert_eq!(methods::SESSION_RESUME, "session/resume");
    assert_eq!(methods::SESSION_PROMPT, "session/prompt");
    assert_eq!(methods::SESSION_CANCEL, "session/cancel");
    assert_eq!(methods::SESSION_COMPACT, "session/compact");
    assert_eq!(methods::SESSION_SET_THINKING, "session/set_thinking");
    assert_eq!(methods::INTERACTION_RESOLVE, "interaction/resolve");
    assert_eq!(methods::ATTACHMENT_BEGIN, "attachment/begin");
    assert_eq!(methods::ATTACHMENT_CHUNK, "attachment/chunk");
    assert_eq!(methods::ATTACHMENT_COMMIT, "attachment/commit");
    assert_eq!(methods::ATTACHMENT_ABORT, "attachment/abort");
    assert_eq!(methods::ARTIFACT_READ, "artifact/read");
    assert_eq!(methods::COMMAND_LIST, "command/list");
    assert_eq!(methods::COMMAND_RUN, "command/run");
    assert_eq!(methods::EXTENSION_LIST, "extension/list");
    assert_eq!(methods::EXTENSION_RELOAD, "extension/reload");
    assert_eq!(methods::SESSION_EVENT, "session/event");
    assert_eq!(error_codes::PARSE_ERROR, -32700);
    assert_eq!(error_codes::STORAGE_ERROR, -32008);
    assert_eq!(DEFAULT_MAX_FRAME_BYTES, 4 * 1024 * 1024);
}

#[test]
fn response_roundtrips_through_line() {
    let mut out = Vec::new();
    let response = Response::success(3, json!({"ok": true}));
    out.extend_from_slice(to_line(&response).as_bytes());
    let line = std::str::from_utf8(&out).unwrap();
    assert!(line.ends_with('\n'));
    assert_eq!(parse_incoming(line), Incoming::Response(response));
}

#[test]
fn null_id_error_response_parses_and_roundtrips() {
    let wire = r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":"bad json"}}"#;
    match parse_incoming(wire) {
        Incoming::Response(Response::Error { id, error }) => {
            assert_eq!(id, RequestId::Null);
            assert_eq!(error.code, error_codes::PARSE_ERROR);
            assert_eq!(error.message, "bad json");
        }
        other => panic!("unexpected: {other:?}"),
    }

    let response = Response::error(RequestId::Null, RpcError::parse_error("invalid JSON"));
    let line = to_line(&response);
    let value: serde_json::Value = serde_json::from_str(line.trim_end()).unwrap();
    assert!(value.get("id").is_some());
    assert!(value["id"].is_null());
    assert_eq!(
        parse_incoming(line.trim_end()),
        Incoming::Response(response)
    );
    assert_eq!(RequestId::Null.to_string(), "null");
    assert_eq!(serde_json::to_value(RequestId::Null).unwrap(), json!(null));
}

#[test]
fn truncated_output_uses_ref_key() {
    let truncated = TruncatedOutput {
        total_bytes: 100,
        artifact_ref: ArtifactRef {
            id: "blob-1".into(),
            location: ".loom/blobs/blob-1".into(),
            bytes: 42,
            sha256: Some("deadbeef".into()),
        },
    };
    let value = serde_json::to_value(&truncated).unwrap();
    assert_eq!(value["ref"]["id"], "blob-1");
    assert!(value.get("artifact_ref").is_none());
    assert_eq!(
        serde_json::from_value::<TruncatedOutput>(value).unwrap(),
        truncated
    );
}
