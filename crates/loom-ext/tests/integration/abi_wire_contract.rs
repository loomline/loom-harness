use loom_core::{
    CancellationToken, ContentBlock, ErrorKind, ErrorPhase, ExecutionMode, ExecutionRef, HookPoint,
    Message, ModelParams, ModelSelectionAction, ToolAnnotations, ToolCallPayload, ToolDescriptor,
    ToolExposure, ToolLoadout, ToolOrigin, ToolResult, ToolSpec,
};
use loom_ext::abi::{
    AbiExecutionScope, AbiExecutionView, CONTEXT_READ, CallLease, CallLeaseClaims,
    ExtensionContribution, ExtensionContributionSet, ExtensionOrigin, HostCapabilities,
    MCP_REGISTER, MODEL_REQUEST, McpServerContribution, ModelCallDecision, ModelRequestPatch,
    PROMPT_MODIFY, RuntimeSupportMatrix, STANDARD_CAPABILITIES, ServiceCall, ServiceError,
    SessionMutationDecision, TOOL_INTERCEPT, ToolCallDecision, WireError, WireModelSelectionAction,
    WireSessionMutationDecision, WireToolCallPayload, WireToolLoadoutPatch, WireToolResult,
    required_data_plane_capability,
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
        read_only: false,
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

#[test]
fn wire_selection_loadout_and_session_mutation_roundtrip_and_convert() {
    let sel_replace = ModelSelectionAction::Replace {
        provider: Some("anthropic".to_string()),
        model: Some("claude-sonnet".to_string()),
        params: Some(ModelParams::default()),
    };
    let wire_sel = WireModelSelectionAction::from_action(&sel_replace);
    let sel_json = serde_json::to_value(&wire_sel).unwrap();
    assert_eq!(sel_json["action"], json!("replace"));
    let decoded_sel: WireModelSelectionAction = serde_json::from_value(sel_json).unwrap();
    assert_eq!(decoded_sel.into_action(), sel_replace);

    let wire_reject = WireModelSelectionAction::from(ModelSelectionAction::Reject("no".into()));
    let rej_json = serde_json::to_value(&wire_reject).unwrap();
    assert_eq!(rej_json["action"], json!("reject"));
    assert_eq!(
        ModelSelectionAction::from(
            serde_json::from_value::<WireModelSelectionAction>(rej_json).unwrap()
        ),
        ModelSelectionAction::Reject("no".into())
    );

    let desc = |name: &str, exposure: ToolExposure, ns: Option<&str>| ToolDescriptor {
        name: name.to_string(),
        description: String::new(),
        namespace: ns.map(str::to_string),
        exposure,
        origin: ToolOrigin::Builtin,
        groups: Vec::new(),
        default_active: exposure == ToolExposure::Direct,
        read_only: true,
        annotations: ToolAnnotations::default(),
    };
    let before = ToolLoadout::new(
        vec![
            desc("direct_a", ToolExposure::Direct, None),
            desc("def_b", ToolExposure::Deferred, Some("ns")),
            desc("direct_c", ToolExposure::Direct, Some("drop")),
        ],
        Vec::new(),
    );
    let mut after = before.clone();
    let patch = WireToolLoadoutPatch {
        enable: vec!["def_b".to_string()],
        disable: vec!["direct_c".to_string()],
        allow_only: Some(vec!["direct_a".to_string(), "def_b".to_string()]),
        deny_namespace: Vec::new(),
        activate_namespace: Vec::new(),
        hide_declarations: vec!["direct_a".to_string()],
        description_overrides: std::collections::BTreeMap::from([(
            "def_b".to_string(),
            "custom def_b".to_string(),
        )]),
    };
    let patch_json = serde_json::to_value(&patch).unwrap();
    let decoded_patch: WireToolLoadoutPatch = serde_json::from_value(patch_json).unwrap();
    decoded_patch.apply_to(&mut after);
    assert!(!after.is_active("direct_a"));
    assert!(after.is_declaration_hidden("direct_a"));
    assert!(after.is_active("def_b"));
    assert_eq!(after.description_override("def_b"), Some("custom def_b"));
    assert!(!after.is_available("direct_c"));
    let diff = WireToolLoadoutPatch::from_loadout_changes(&before, &after);
    assert_eq!(diff.enable, vec!["def_b".to_string()]);
    assert_eq!(diff.disable, vec!["direct_c".to_string()]);
    assert_eq!(diff.hide_declarations, vec!["direct_a".to_string()]);
    assert_eq!(
        diff.description_overrides.get("def_b").map(String::as_str),
        Some("custom def_b")
    );
    assert_eq!(
        diff.allow_only,
        Some(vec!["def_b".to_string(), "direct_a".to_string()])
    );

    let veto = SessionMutationDecision::Veto("busy".to_string());
    let wire_veto = WireSessionMutationDecision::from_decision(&veto);
    let veto_json = serde_json::to_value(&wire_veto).unwrap();
    assert_eq!(veto_json["action"], json!("veto"));
    assert_eq!(
        serde_json::from_value::<WireSessionMutationDecision>(veto_json)
            .unwrap()
            .into_decision(),
        veto
    );
    assert_eq!(
        WireSessionMutationDecision::from(SessionMutationDecision::Continue).into_decision(),
        SessionMutationDecision::Continue
    );
}

#[test]
fn data_plane_capability_mapping_and_support_matrix_checks() {
    assert_eq!(
        required_data_plane_capability(HookPoint::ContextTransform),
        Some(CONTEXT_READ)
    );
    assert_eq!(
        required_data_plane_capability(HookPoint::ContextInject),
        Some(PROMPT_MODIFY)
    );
    assert_eq!(
        required_data_plane_capability(HookPoint::ModelConvert),
        Some(CONTEXT_READ)
    );
    assert_eq!(
        required_data_plane_capability(HookPoint::ModelResponse),
        Some(CONTEXT_READ)
    );
    assert_eq!(
        required_data_plane_capability(HookPoint::CompactBefore),
        Some(CONTEXT_READ)
    );
    assert_eq!(
        required_data_plane_capability(HookPoint::CompactSummary),
        Some(CONTEXT_READ)
    );
    assert_eq!(
        required_data_plane_capability(HookPoint::InputTransform),
        Some(CONTEXT_READ)
    );
    assert_eq!(
        required_data_plane_capability(HookPoint::InputClaim),
        Some(CONTEXT_READ)
    );
    assert_eq!(
        required_data_plane_capability(HookPoint::PromptAssemble),
        Some(PROMPT_MODIFY)
    );
    assert_eq!(
        required_data_plane_capability(HookPoint::ModelRequest),
        Some(MODEL_REQUEST)
    );
    assert_eq!(
        required_data_plane_capability(HookPoint::ToolBefore),
        Some(TOOL_INTERCEPT)
    );
    assert_eq!(
        required_data_plane_capability(HookPoint::ToolAfter),
        Some(TOOL_INTERCEPT)
    );
    assert_eq!(
        required_data_plane_capability(HookPoint::ToolLoadout),
        Some(TOOL_INTERCEPT)
    );
    assert_eq!(
        required_data_plane_capability(HookPoint::TurnEnd),
        Some(CONTEXT_READ)
    );
    assert_eq!(required_data_plane_capability(HookPoint::RunStart), None);

    let full = RuntimeSupportMatrix::full();
    assert!(full.supports_hook(HookPoint::ModelRequest));
    assert!(full.check_capability(MODEL_REQUEST).is_ok());

    let restricted = RuntimeSupportMatrix {
        supports_providers: false,
        unsupported_capabilities: [MODEL_REQUEST.to_string()].into_iter().collect(),
        ..RuntimeSupportMatrix::default()
    };
    assert!(restricted.check_capability("provider:register").is_err());
    assert!(restricted.check_capability(MODEL_REQUEST).is_err());
    assert!(restricted.check_capability(MCP_REGISTER).is_err());
    assert!(restricted.check_capability("tool:register").is_ok());
}

#[test]
fn mcp_register_excluded_from_defaults_and_contribution_validates() {
    assert!(!STANDARD_CAPABILITIES.contains(&MCP_REGISTER));
    let host = HostCapabilities::standard();
    assert!(!host.supports(MCP_REGISTER));
    assert!(host.with_capability(MCP_REGISTER).supports(MCP_REGISTER));
    assert!(
        RuntimeSupportMatrix::full()
            .check_capability(MCP_REGISTER)
            .is_ok()
    );

    let valid = McpServerContribution::new("demo", json!({ "command": "echo" }));
    valid.validate().unwrap();
    let roundtrip: McpServerContribution =
        serde_json::from_value(serde_json::to_value(&valid).unwrap()).unwrap();
    assert_eq!(roundtrip, valid);

    assert!(
        McpServerContribution::new("   ", json!({ "command": "echo" }))
            .validate()
            .is_err()
    );
    assert!(
        McpServerContribution::new("demo", json!(["not-an-object"]))
            .validate()
            .is_err()
    );

    let mut contrib = ExtensionContribution::new("ext-mcp", ExtensionOrigin::extension("ext-mcp"));
    contrib.mcp_servers.push(valid.clone());
    contrib.validate().unwrap();
    let mut set = ExtensionContributionSet::new();
    set.push(contrib);
    let entries: Vec<_> = set.mcp_servers().collect();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].0, "ext-mcp");
    assert_eq!(entries[0].1, &ExtensionOrigin::extension("ext-mcp"));
    assert_eq!(entries[0].2, &valid);
}

#[test]
fn parse_tool_suspend_payload_host_derives_interaction_id_and_bounds_checkpoint() {
    use loom_ext::abi::{
        MAX_SUSPEND_CHECKPOINT_BYTES, ToolSuspendContext, parse_tool_suspend_payload,
    };

    let ctx = ToolSuspendContext {
        call_id: "call-1",
        tool_name: "my_tool",
        operation_id: "op-9",
        attempt: 2,
        argument_digest: "sha256:abc",
        extension_id: "ext.a",
        extension_generation: 7,
    };
    let req = parse_tool_suspend_payload(
        &json!({
            "kind": "confirmation",
            "interaction_id": "forged-collision-id",
            "reason": "approve?",
            "checkpoint": { "step": 1 }
        }),
        ctx,
    )
    .expect("valid suspend payload");
    assert_eq!(req.interaction_id(), "suspend:ext.a:op-9:2:call-1");
    assert_ne!(req.interaction_id(), "forged-collision-id");

    let oversized = "x".repeat(MAX_SUSPEND_CHECKPOINT_BYTES + 1);
    let err = parse_tool_suspend_payload(
        &json!({
            "kind": "user_input",
            "prompt": "ok?",
            "checkpoint": { "blob": oversized }
        }),
        ctx,
    )
    .expect_err("oversized checkpoint must be rejected");
    assert_eq!(err.kind, ErrorKind::InvalidRequest);
}

#[test]
fn reserved_point_names_reject_lifecycle_and_hook_collisions() {
    use loom_ext::abi::{CustomPointDescriptor, CustomPointKind, is_reserved_point_name};

    for reserved in [
        "board_posted",
        "timer_fired",
        "task_ended",
        "custom",
        "before_tool_call",
        "system_prompt",
    ] {
        assert!(
            is_reserved_point_name(reserved),
            "{reserved} must be reserved"
        );
        let desc = CustomPointDescriptor {
            point: reserved.to_string(),
            kind: CustomPointKind::Notify,
            input_schema: None,
            output_schema: None,
            required_capability: None,
            default_timeout_ms: None,
        };
        assert!(
            desc.validate().is_err(),
            "{reserved} must fail CustomPointDescriptor::validate"
        );
    }
}

#[tokio::test]
async fn deny_all_preview_router_fails_closed_with_capability_denied() {
    use loom_ext::abi::{DenyAllPreviewRouter, HostServiceRouter};

    let router = DenyAllPreviewRouter;
    assert!(!router.supports_service("probe"));
    assert!(router.service_names().is_empty());
    let err = router
        .invoke(ServiceCall::new(
            "ext-preview",
            0,
            AbiExecutionScope::root("preview"),
            CancellationToken::new(),
            "probe",
            "ping",
            json!({}),
        ))
        .await
        .expect_err("preview router must deny every invocation");
    assert_eq!(
        err,
        ServiceError::CapabilityDenied {
            capability: "preview:probe:ping".to_string(),
        }
    );
    assert_eq!(err.to_loom_error().kind, ErrorKind::Permission);
}

#[test]
fn canonical_wire_codec_maps_hooks_and_decodes_decisions_consistently() {
    use loom_core::ModelSelectionContext;
    use loom_ext::abi::wire::{
        CANONICAL_HOOK_NAMES, apply_tool_loadout_value, decode_and_apply_model_selection,
        decode_before_settle_reply, decode_compact_summary_reply, decode_model_call_decision,
        decode_tool_call_decision, decode_turn_end_reply, encode_model_request,
        hook_points_for_name, primary_hook_point_for_name,
    };

    for name in CANONICAL_HOOK_NAMES {
        let points = hook_points_for_name(name, true, true);
        assert!(!points.is_empty(), "missing HookPoint mapping for `{name}`");
        if *name == "on_event" {
            assert_eq!(primary_hook_point_for_name(name), None);
        } else {
            assert!(
                primary_hook_point_for_name(name).is_some(),
                "missing primary HookPoint for `{name}`"
            );
        }
    }
    assert!(hook_points_for_name("unknown_hook", true, true).is_empty());

    let request = loom_core::ModelRequest {
        model: "m1".to_string(),
        system: None,
        attempt: loom_core::ModelAttemptContext::from_cancel(CancellationToken::new()),
        ..Default::default()
    };
    let encoded = encode_model_request(&request).unwrap();
    assert!(
        encoded.get("system").is_none(),
        "absent system prompt must be omitted for Lua/RPC parity"
    );

    assert!(
        decode_before_settle_reply(json!({}), false)
            .unwrap()
            .is_none()
    );
    assert!(
        decode_turn_end_reply(json!({ "items": {}, "entries": {} }), true)
            .unwrap()
            .is_some()
    );
    assert!(decode_turn_end_reply(json!({ "items": {}, "entries": {} }), false).is_err());
    assert_eq!(
        decode_compact_summary_reply(json!({ "summary": "brief" })).unwrap(),
        Some("brief".to_string())
    );
    assert_eq!(decode_compact_summary_reply(json!({})).unwrap(), None);
    assert!(decode_compact_summary_reply(json!({ "summary": null })).is_err());

    let mut sel = ModelSelectionContext {
        provider: "orig".to_string(),
        model: "m0".to_string(),
        params: ModelParams::default(),
        trigger: Some("turn".to_string()),
    };
    let action = decode_and_apply_model_selection(
        json!({ "action": "replace", "provider": "  p1  ", "model": "  m1  " }),
        &mut sel,
    )
    .unwrap();
    assert!(matches!(action, ModelSelectionAction::Replace { .. }));
    assert_eq!(sel.provider, "p1");
    assert_eq!(sel.model, "m1");
    assert!(
        decode_and_apply_model_selection(
            json!({ "action": "replace", "provider": "   " }),
            &mut sel
        )
        .is_err()
    );

    let mut loadout = ToolLoadout::new(
        vec![ToolDescriptor {
            name: "alpha".to_string(),
            description: String::new(),
            namespace: Some("ns".to_string()),
            exposure: ToolExposure::Direct,
            origin: ToolOrigin::Builtin,
            groups: Vec::new(),
            default_active: true,
            read_only: true,
            annotations: ToolAnnotations::default(),
        }],
        Vec::new(),
    );
    apply_tool_loadout_value(json!({ "deny_namespaces": ["ns"] }), &mut loadout, false).unwrap();
    assert!(!loadout.is_available("alpha"));

    assert!(decode_model_call_decision(json!({ "action": "accept" }), "mw").is_err());
    let rewrite_err =
        decode_tool_call_decision(json!({ "action": "proceed", "arguments": {} }), "mw")
            .unwrap_err();
    assert_eq!(rewrite_err.kind, ErrorKind::InvalidRequest);
    assert_eq!(rewrite_err.phase, Some(ErrorPhase::Middleware));
}
