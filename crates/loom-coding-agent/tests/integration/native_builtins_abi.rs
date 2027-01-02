use std::collections::BTreeSet;
use std::sync::Arc;

use loom_coding_agent::PlanModeState;
use loom_coding_agent::builtin_policy::BuiltinDisableSet;
use loom_coding_agent::builtins::{
    PLAN_MODE_ACTIVE_CODE, PLAN_REQUIRED_CAPABILITIES, PlanExtension, coding_builtin_adapter,
};
use loom_core::{AgentInput, CancellationToken};
use loom_ext::abi::{
    AbiExecutionScope, COMMAND_REGISTER, ExtensionOrigin, HOOK_REGISTER, HostCapabilities,
    InputDelivery, InputRefusal, InputRequest, MIDDLEWARE_REGISTER, TOOL_REGISTER,
    TransientRefusal,
};
use loom_ext_host::{CompositeExtensionHost, InMemoryExtensionSource};
use loom_packages::{inspect_package, materialize_bundled_package};
use tempfile::tempdir;

const EXPECTED_BUILTINS: &[&str] = &[
    "context",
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

    let metadata = host.metadata();
    assert_eq!(metadata.entries.len(), EXPECTED_BUILTINS.len());
    for entry in &metadata.entries {
        assert_eq!(entry.origin, ExtensionOrigin::Builtin);
        assert!(
            !entry.extension_id.starts_with("builtin:"),
            "unexpected builtin prefix on `{}`",
            entry.extension_id
        );
    }
}

#[tokio::test]
async fn plan_extension_contributes_abi_surface_and_defers_input_when_active() {
    let dir = tempdir().unwrap();
    let plan = PlanModeState::new(dir.path(), "sess-plan");
    let ext = Arc::new(PlanExtension::new(
        plan.clone(),
        BuiltinDisableSet::default(),
    ));
    let adapter = Arc::new(loom_ext_host::StaticRustAdapter::new());
    adapter.register(ext.clone());
    let specs = adapter.extension_specs();

    let host = CompositeExtensionHost::builder()
        .with_adapter(adapter)
        .with_capabilities(PLAN_REQUIRED_CAPABILITIES.iter().copied())
        .build();

    let source = InMemoryExtensionSource::new(specs);
    let scope = AbiExecutionScope::root("sess-plan");
    let report = host
        .load(&source, scope.clone())
        .await
        .expect("composite host loads plan extension");

    assert!(report.load_errors.is_empty(), "{:?}", report.load_errors);
    assert_eq!(report.loaded_extension_ids, vec!["plan"]);

    let scoped = host.scoped_contributions_guarded(scope.clone());
    let contributions = scoped.contributions();
    let tool_names: BTreeSet<String> = contributions
        .tools()
        .map(|t| t.tool.name().to_string())
        .collect();
    assert!(tool_names.contains("enter_plan_mode"));
    assert!(tool_names.contains("exit_plan_mode"));
    assert!(tool_names.contains("write_plan"));
    assert_eq!(contributions.commands().count(), 1);
    assert_eq!(contributions.input_admission_predicates().count(), 1);
    let rpc_names: BTreeSet<String> = contributions
        .rpc_methods()
        .map(|r| r.qualified_name())
        .collect();
    assert!(rpc_names.contains("ext/plan/status"));
    assert!(rpc_names.contains("ext/plan/toggle"));
    assert!(rpc_names.contains("ext/plan/view"));

    let predicate = contributions
        .input_admission_predicates()
        .next()
        .expect("predicate");
    let req = InputRequest::new(
        "goal_continue",
        InputDelivery::StartIfIdle,
        "idem-plan-1",
        AgentInput::text("continue"),
    );
    assert!(predicate.check(&scope, &req).is_ok());

    plan.set_active(true);
    let refused = predicate.check(&scope, &req).unwrap_err();
    assert!(matches!(
        refused,
        InputRefusal::Transient(TransientRefusal::Host { ref code, .. })
            if code == PLAN_MODE_ACTIVE_CODE
    ));

    plan.set_active(false);
    assert!(predicate.check(&scope, &req).is_ok());
    let _ = CancellationToken::new();
}

#[test]
fn bundled_goal_materializes_and_passes_inspect_package() {
    let dir = tempdir().unwrap();
    let files: &[(&str, &[u8])] = &[
        (
            "manifest.toml",
            include_bytes!("../../../../extensions/loom-goal/manifest.toml"),
        ),
        (
            "config.schema.json",
            include_bytes!("../../../../extensions/loom-goal/config.schema.json"),
        ),
        (
            "main.lua",
            include_bytes!("../../../../extensions/loom-goal/main.lua"),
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
