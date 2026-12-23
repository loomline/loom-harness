use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use loom_coding_agent::PlanModeState;
use loom_coding_agent::builtins::{
    CODING_PLAN_READ_CAP, CODING_PLAN_SERVICE, CODING_PLAN_WRITE_CAP, CodingPlanInputPredicate,
    CodingPlanService, PLAN_MODE_ACTIVE_CODE, coding_builtin_adapter,
};
use loom_core::{AgentInput, CancellationToken};
use loom_ext::abi::{
    AbiExecutionScope, COMMAND_REGISTER, ExtensionOrigin, HOOK_REGISTER, HostCapabilities,
    HostServiceRouter, InputDelivery, InputOutcome, InputRefusal, InputRequest,
    MIDDLEWARE_REGISTER, ServiceCall, ServiceError, TOOL_REGISTER, TransientRefusal,
};
use loom_ext_host::{
    CompositeExtensionHost, DefaultInputAdmissionService, InMemoryExtensionSource,
    ScopedServiceRouter,
};
use loom_packages::{inspect_package, materialize_bundled_package};
use serde_json::json;
use tempfile::tempdir;

const EXPECTED_BUILTINS: &[&str] = &[
    "context",
    "plan",
    "ask_user",
    "delegate",
    "skill",
    "tool_search",
    "mcp",
    "compaction",
];

#[tokio::test]
async fn coding_builtin_adapter_loads_all_builtins_with_explicit_origin() {
    let adapter = Arc::new(coding_builtin_adapter());
    let specs = adapter.extension_specs();
    let host = CompositeExtensionHost::builder()
        .with_adapter(adapter)
        .with_capabilities([
            HOOK_REGISTER,
            TOOL_REGISTER,
            COMMAND_REGISTER,
            MIDDLEWARE_REGISTER,
        ])
        .build();

    let source = InMemoryExtensionSource::new(specs);
    let report = host
        .load(&source, AbiExecutionScope::root("sess-abi"))
        .await
        .expect("composite host loads coding built-ins");

    assert_eq!(report.generation, 1);
    assert!(report.load_errors.is_empty(), "{:?}", report.load_errors);
    assert_eq!(report.loaded_extension_ids, EXPECTED_BUILTINS);

    let contributions = host.contributions();
    assert_eq!(contributions.entries.len(), EXPECTED_BUILTINS.len());
    for entry in &contributions.entries {
        assert_eq!(entry.origin, ExtensionOrigin::Builtin);
        assert!(
            !entry.extension_id.starts_with("builtin:"),
            "unexpected builtin prefix on `{}`",
            entry.extension_id
        );
    }
}

#[tokio::test]
async fn coding_plan_service_and_predicate_defer_input_without_caching_transient_refusal() {
    let dir = tempdir().unwrap();
    let plan = PlanModeState::new(dir.path(), "sess-plan");

    let admission = Arc::new(DefaultInputAdmissionService::new().with_predicate(Arc::new(
        CodingPlanInputPredicate::from_plan_mode(plan.clone()),
    )));
    let service = Arc::new(CodingPlanService::from_plan_mode(plan.clone()));
    let router = ScopedServiceRouter::new();
    router.register_service(service);
    router.register_service(admission);

    let mut grants: HashMap<String, BTreeSet<String>> = HashMap::new();
    grants.insert(
        "planner".to_string(),
        [
            CODING_PLAN_READ_CAP.to_string(),
            CODING_PLAN_WRITE_CAP.to_string(),
            "turn:request".to_string(),
            "turn:read".to_string(),
        ]
        .into_iter()
        .collect(),
    );
    grants.insert("reader".to_string(), BTreeSet::new());
    router.sync_generation(1, grants);

    let scope = AbiExecutionScope::root("sess-plan");
    let cancel = CancellationToken::new();

    // Ungranted extension fails closed.
    let denied = router
        .invoke(ServiceCall {
            extension_id: "reader".to_string(),
            generation: 1,
            scope: scope.clone(),
            cancel: cancel.clone(),
            service: CODING_PLAN_SERVICE.to_string(),
            method: "status".to_string(),
            params: json!({}),
            lease: None,
        })
        .await
        .unwrap_err();
    assert_eq!(
        denied,
        ServiceError::CapabilityDenied {
            capability: CODING_PLAN_READ_CAP.to_string(),
        }
    );

    // Initial status is inactive.
    let status = router
        .invoke(ServiceCall {
            extension_id: "planner".to_string(),
            generation: 1,
            scope: scope.clone(),
            cancel: cancel.clone(),
            service: CODING_PLAN_SERVICE.to_string(),
            method: "status".to_string(),
            params: json!({}),
            lease: None,
        })
        .await
        .unwrap();
    assert_eq!(status["active"], json!(false));

    // Activate plan mode through the service.
    let updated = router
        .invoke(ServiceCall {
            extension_id: "planner".to_string(),
            generation: 1,
            scope: scope.clone(),
            cancel: cancel.clone(),
            service: CODING_PLAN_SERVICE.to_string(),
            method: "set_active".to_string(),
            params: json!({ "active": true }),
            lease: None,
        })
        .await
        .unwrap();
    assert_eq!(updated["active"], json!(true));
    assert!(plan.is_active());

    // Extension input is refused transiently while plan mode is active.
    let request = InputRequest::new(
        "goal_continue",
        InputDelivery::StartIfIdle,
        "idem-plan-1",
        AgentInput::text("continue"),
    );
    let refused_json = router
        .invoke(ServiceCall {
            extension_id: "planner".to_string(),
            generation: 1,
            scope: scope.clone(),
            cancel: cancel.clone(),
            service: loom_ext::abi::SERVICE_INPUT_ADMISSION.to_string(),
            method: "request_input".to_string(),
            params: json!({ "request": request }),
            lease: None,
        })
        .await
        .unwrap();
    let refused: InputOutcome = serde_json::from_value(refused_json).unwrap();
    assert!(matches!(
        refused,
        InputOutcome::Refused(InputRefusal::Transient(TransientRefusal::Host { ref code, .. }))
            if code == PLAN_MODE_ACTIVE_CODE
    ));
    assert!(!refused.should_cache_receipt());

    // Transient refusal must not be cached in receipts.
    let receipt_json = router
        .invoke(ServiceCall {
            extension_id: "planner".to_string(),
            generation: 1,
            scope: scope.clone(),
            cancel: cancel.clone(),
            service: loom_ext::abi::SERVICE_INPUT_ADMISSION.to_string(),
            method: "receipt".to_string(),
            params: json!({ "idempotency_key": "idem-plan-1" }),
            lease: None,
        })
        .await
        .unwrap();
    assert!(receipt_json["receipt"].is_null(), "{receipt_json}");

    // Deactivate plan mode and retry with the same idempotency key.
    let cleared = router
        .invoke(ServiceCall {
            extension_id: "planner".to_string(),
            generation: 1,
            scope: scope.clone(),
            cancel: cancel.clone(),
            service: CODING_PLAN_SERVICE.to_string(),
            method: "set_active".to_string(),
            params: json!({ "active": false }),
            lease: None,
        })
        .await
        .unwrap();
    assert_eq!(cleared["active"], json!(false));

    let admitted_json = router
        .invoke(ServiceCall {
            extension_id: "planner".to_string(),
            generation: 1,
            scope: scope.clone(),
            cancel: cancel.clone(),
            service: loom_ext::abi::SERVICE_INPUT_ADMISSION.to_string(),
            method: "request_input".to_string(),
            params: json!({ "request": request }),
            lease: None,
        })
        .await
        .unwrap();
    let admitted: InputOutcome = serde_json::from_value(admitted_json).unwrap();
    assert_eq!(
        admitted,
        InputOutcome::Admitted {
            delivery: InputDelivery::StartIfIdle,
        }
    );

    let receipt_json = router
        .invoke(ServiceCall {
            extension_id: "planner".to_string(),
            generation: 1,
            scope,
            cancel,
            service: loom_ext::abi::SERVICE_INPUT_ADMISSION.to_string(),
            method: "receipt".to_string(),
            params: json!({ "idempotency_key": "idem-plan-1" }),
            lease: None,
        })
        .await
        .unwrap();
    assert!(!receipt_json["receipt"].is_null(), "{receipt_json}");
}

#[test]
fn bundled_goal_materializes_and_passes_inspect_package() {
    let dir = tempdir().unwrap();
    let files: &[(&str, &[u8])] = &[
        (
            "manifest.toml",
            include_bytes!("../../../extensions/loom-goal/manifest.toml"),
        ),
        (
            "config.schema.json",
            include_bytes!("../../../extensions/loom-goal/config.schema.json"),
        ),
        (
            "main.lua",
            include_bytes!("../../../extensions/loom-goal/main.lua"),
        ),
    ];

    let materialized =
        materialize_bundled_package(&dir.path().join("bundled"), "loom-goal", "0.1.0", files)
            .expect("materialize bundled loom-goal");
    let inspection =
        inspect_package(&materialized, &HostCapabilities::standard()).expect("inspect loom-goal");

    assert_eq!(inspection.name, "loom-goal");
    assert_eq!(inspection.version, "0.1.0");
    assert_eq!(inspection.entry.as_deref(), Some("main.lua"));
}
