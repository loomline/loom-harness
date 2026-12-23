use loom_core::{
    CancellationToken, ContentBlock, ErrorKind, ErrorPhase, ExecutionMode, ExecutionRef, Message,
    ToolAnnotations, ToolCallPayload, ToolExposure, ToolOrigin, ToolResult, ToolSpec,
};
use loom_ext::abi::{
    AbiExecutionScope, AbiExecutionView, CONTEXT_READ, CallLease, CallLeaseClaims,
    HostCapabilities, MODEL_REQUEST, ModelCallDecision, ModelRequestPatch, PROMPT_MODIFY,
    STANDARD_CAPABILITIES, ServiceCall, ServiceError, TOOL_INTERCEPT, ToolCallDecision, WireError,
    WireToolCallPayload, WireToolResult,
};
use serde_json::json;

#[test]
fn call_lease_debug_redacts_token_and_serializes_transparently() {
    let lease = CallLease::new("super-secret-lease-token-1234");
    let debug = format!("{lease:?}");
    assert_eq!(debug, "CallLease(\"<redacted>\")");
    assert!(!debug.contains("super-secret"));

    let serialized = serde_json::to_value(&lease).unwrap();
    assert_eq!(serialized, json!("super-secret-lease-token-1234"));
    let decoded: CallLease = serde_json::from_value(serialized).unwrap();
    assert_eq!(decoded, lease);
}

#[test]
fn abi_execution_view_and_claims_roundtrip() {
    let scope = AbiExecutionScope::root("sess-1");
    let claims = CallLeaseClaims {
        extension_id: "ext.a".to_string(),
        generation: 3,
        session_id: "sess-1".to_string(),
        invocation_id: "inv-1".to_string(),
        operation_id: Some("op-1".to_string()),
        scope: scope.clone(),
    };
    let json = serde_json::to_value(&claims).unwrap();
    assert_eq!(
        serde_json::from_value::<CallLeaseClaims>(json).unwrap(),
        claims
    );

    let view = AbiExecutionView::new(ExecutionRef::new("sess-1", "agent-1", "inv-1"), scope)
        .with_remaining_timeout_ms(Some(500))
        .with_call_lease(Some(CallLease::new("tok")));
    let json = serde_json::to_value(&view).unwrap();
    assert_eq!(json["remaining_timeout_ms"], json!(500));
    assert_eq!(json["call_lease"], json!("tok"));
    assert_eq!(
        serde_json::from_value::<AbiExecutionView>(json).unwrap(),
        view
    );
}

#[test]
fn data_plane_capabilities_exclude_model_request_from_defaults() {
    assert!(STANDARD_CAPABILITIES.contains(&CONTEXT_READ));
    assert!(STANDARD_CAPABILITIES.contains(&PROMPT_MODIFY));
    assert!(STANDARD_CAPABILITIES.contains(&TOOL_INTERCEPT));
    assert!(!STANDARD_CAPABILITIES.contains(&MODEL_REQUEST));

    let host = HostCapabilities::standard();
    assert!(host.supports(CONTEXT_READ));
    assert!(host.supports(PROMPT_MODIFY));
    assert!(host.supports(TOOL_INTERCEPT));
    assert!(!host.supports(MODEL_REQUEST));

    let explicit = host.with_capability(MODEL_REQUEST);
    assert!(explicit.supports(MODEL_REQUEST));
}

#[test]
fn service_error_lease_invalid_maps_to_context_lease_expired() {
    let err = ServiceError::LeaseInvalid {
        reason: "expired lease".to_string(),
    }
    .to_loom_error();
    assert_eq!(err.kind, ErrorKind::Permission);
    assert!(!err.retryable);
    assert_eq!(
        err.details.as_ref().and_then(|d| d.get("code")),
        Some(&json!("context_lease_expired"))
    );
    assert_eq!(err.message, "expired lease");

    let call = ServiceCall::new(
        "ext.a",
        2,
        AbiExecutionScope::root("s1"),
        CancellationToken::new(),
        "custom",
        "ping",
        json!({}),
    );
    assert!(call.lease.is_none());
    let with_lease = call.with_lease(CallLease::new("abc"));
    assert_eq!(
        with_lease.lease.as_ref().map(CallLease::as_str),
        Some("abc")
    );
}

#[test]
fn shared_middleware_decisions_and_tool_payload_roundtrip() {
    let proceed = ModelCallDecision::Proceed {
        request: Some(ModelRequestPatch {
            model: Some("m2".to_string()),
            system: Some("sys".to_string()),
            ..Default::default()
        }),
    };
    let json = serde_json::to_value(&proceed).unwrap();
    assert_eq!(json["action"], json!("proceed"));
    assert_eq!(
        serde_json::from_value::<ModelCallDecision>(json).unwrap(),
        proceed
    );

    let sc = ModelCallDecision::ShortCircuit {
        message: Message::assistant_text("cached"),
    };
    let json = serde_json::to_value(&sc).unwrap();
    assert_eq!(json["action"], json!("short_circuit"));
    assert_eq!(
        serde_json::from_value::<ModelCallDecision>(json).unwrap(),
        sc
    );

    let err = ModelCallDecision::Error {
        error: WireError::new("permission", "blocked"),
    };
    let json = serde_json::to_value(&err).unwrap();
    assert_eq!(
        serde_json::from_value::<ModelCallDecision>(json).unwrap(),
        err
    );
    let loom_err = WireError::new("permission", "blocked").to_loom_error(ErrorPhase::Middleware);
    assert_eq!(loom_err.kind, ErrorKind::Permission);
    assert_eq!(loom_err.phase, Some(ErrorPhase::Middleware));

    let tool_sc = ToolCallDecision::ShortCircuit {
        result: WireToolResult::from_tool_result(&ToolResult::text("cached-tool")),
    };
    let json = serde_json::to_value(&tool_sc).unwrap();
    assert_eq!(json["action"], json!("short_circuit"));
    let decoded: ToolCallDecision = serde_json::from_value(json).unwrap();
    assert_eq!(decoded, tool_sc);

    let payload = ToolCallPayload {
        call_id: "c1".to_string(),
        tool_name: "search".to_string(),
        arguments: json!({ "q": "rust" }),
        cancel: CancellationToken::new(),
        spec: ToolSpec {
            name: "search".to_string(),
            description: "Search docs".to_string(),
            parameters: json!({ "type": "object" }),
            timeout: Some(std::time::Duration::from_millis(250)),
            execution_mode: ExecutionMode::Parallel,
            exposure: ToolExposure::Direct,
            namespace: Some("docs".to_string()),
            default_active: true,
            annotations: ToolAnnotations::default(),
            result_compactability: loom_core::ResultCompactability::Default,
        },
        origin: Some(ToolOrigin::extension("ext.docs")),
        namespace: Some("docs".to_string()),
        exposure: ToolExposure::Direct,
        annotations: ToolAnnotations::default(),
    };
    let wire = WireToolCallPayload::from_payload(&payload, None);
    let json = serde_json::to_value(&wire).unwrap();
    assert_eq!(json["spec"]["timeout_ms"], json!(250));
    assert_eq!(json["namespace"], json!("docs"));
    assert_eq!(json["content"], json!(null));
    assert_eq!(
        serde_json::from_value::<WireToolCallPayload>(json).unwrap(),
        wire
    );
    let _ = ContentBlock::text("ok");
}
