use serde_json::json;

use loom_core::{
    ContentBlock, ErrorKind, FailureOrigin, Message, ModelRequest, SideEffectState, ToolFailure,
    ToolResult,
};
use loom_providers::{
    build_anthropic_messages_request, build_openai_chat_request, build_openai_responses_request,
};

fn request_with_tool_result(result: ContentBlock) -> ModelRequest {
    ModelRequest {
        model: "test-model".into(),
        system: None,
        messages: vec![
            Message::user("run it"),
            Message::assistant(vec![ContentBlock::tool_call("call_1", "fetch", json!({}))]),
            Message::tool_results(vec![result]),
        ],
        tools: vec![],
        params: Default::default(),
        ..Default::default()
    }
}

#[test]
fn failure_and_synthetic_do_not_change_provider_wire_bytes() {
    let plain = ContentBlock::tool_result(
        "call_1",
        Some("fetch".into()),
        vec![ContentBlock::text("connection reset")],
        true,
    );
    let enriched = ContentBlock::from_tool_result(
        "call_1",
        Some("fetch".into()),
        &ToolResult::synthetic_error_kind(ErrorKind::Network, "connection reset").with_failure(
            ToolFailure::new(
                FailureOrigin::Environment,
                ErrorKind::Network,
                true,
                SideEffectState::Unknown,
            )
            .with_code("econnreset")
            .with_hint("outcome unknown; verify current state before retrying"),
        ),
    );
    assert_ne!(plain, enriched);

    let req_plain = request_with_tool_result(plain);
    let req_enriched = request_with_tool_result(enriched);

    let anthropic_plain =
        serde_json::to_vec(&build_anthropic_messages_request(&req_plain).unwrap()).unwrap();
    let anthropic_enriched =
        serde_json::to_vec(&build_anthropic_messages_request(&req_enriched).unwrap()).unwrap();
    assert_eq!(anthropic_plain, anthropic_enriched);

    let chat_plain = serde_json::to_vec(&build_openai_chat_request(&req_plain).unwrap()).unwrap();
    let chat_enriched =
        serde_json::to_vec(&build_openai_chat_request(&req_enriched).unwrap()).unwrap();
    assert_eq!(chat_plain, chat_enriched);

    let resp_plain =
        serde_json::to_vec(&build_openai_responses_request(&req_plain).unwrap()).unwrap();
    let resp_enriched =
        serde_json::to_vec(&build_openai_responses_request(&req_enriched).unwrap()).unwrap();
    assert_eq!(resp_plain, resp_enriched);
}
