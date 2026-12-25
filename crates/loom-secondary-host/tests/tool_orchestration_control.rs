mod support;

use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use loom_core::{
    AgentInput, CancellationToken, ExecutionMode, LoomError, Message, ModelEvent, Tool,
    ToolAnnotations, ToolContext, ToolExposure, ToolResult,
};
use loom_ext::abi::{
    AbiExecutionScope, CallLease, CallLeaseClaims, ExtensionContribution, ExtensionOrigin,
    HostServiceRouter, INPUT_ADMIT, InputAdmissionPredicate, InputDelivery, InputOutcome,
    InputRefusal, InputRequest, PROMPT_MODIFY, PromptSectionContribution, SERVICE_INPUT_ADMISSION,
    SERVICE_TOOL_CATALOG, SERVICE_TOOL_CONTROL, ServiceCall, ServiceError, ServiceHandler,
    TOOL_REGISTER, TOOLS_CONTROL, TOOLS_READ, TerminalRefusal, ToolGroupContribution,
    TransientRefusal, parse_abi_manifest_toml,
};
use loom_ext_host::static_adapter::NATIVE_RUNTIME_KIND;
use loom_ext_host::{
    CompositeExtensionHost, InMemoryExtensionSource, NativeExtension, StaticRustAdapter,
};
use loom_runtime::context::EpochSwitchReason;
use loom_runtime::extensions::{
    ExtensionHostSpec, InMemoryRuntimeSource, RuntimeExtensionController,
    TOOL_CONTROL_METADATA_KEY, TOOL_CONTROL_METADATA_NAMESPACE, ToolControlState,
    persist_tool_control,
};
use loom_runtime::{RuntimeHooks, RuntimeSession, SessionOptions};
use loom_session::SessionStore;
use loom_testing::{MemoryBlobStore, MemorySessionStore, ScriptedProvider};
use serde_json::{Value, json};
use support::{HostEnv, host_config};

struct SimpleTool {
    name: String,
    description: String,
    exposure: ToolExposure,
}

impl SimpleTool {
    fn direct(name: &str, description: &str) -> Arc<dyn Tool> {
        Arc::new(Self {
            name: name.to_string(),
            description: description.to_string(),
            exposure: ToolExposure::Direct,
        })
    }

    fn deferred(name: &str, description: &str) -> Arc<dyn Tool> {
        Arc::new(Self {
            name: name.to_string(),
            description: description.to_string(),
            exposure: ToolExposure::Deferred,
        })
    }
}

#[async_trait]
impl Tool for SimpleTool {
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn parameters(&self) -> Value {
        json!({ "type": "object", "properties": {} })
    }

    fn execution_mode(&self) -> ExecutionMode {
        ExecutionMode::Sequential
    }

    fn exposure(&self) -> ToolExposure {
        self.exposure
    }

    fn default_active(&self) -> bool {
        self.exposure != ToolExposure::Deferred
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn annotations(&self) -> ToolAnnotations {
        ToolAnnotations {
            read_only_hint: true,
            ..ToolAnnotations::default()
        }
    }

    async fn execute(&self, _args: Value, _ctx: ToolContext) -> ToolResult {
        ToolResult::text(format!("ok:{}", self.name))
    }
}

struct DeclarativeExtension {
    id: String,
    requires: Vec<String>,
    tool_groups: Vec<ToolGroupContribution>,
    prompt_sections: Vec<PromptSectionContribution>,
    predicates: Vec<Arc<dyn InputAdmissionPredicate>>,
}

impl DeclarativeExtension {
    fn new(id: &str, requires: &[&str]) -> Self {
        Self {
            id: id.to_string(),
            requires: requires.iter().map(|s| (*s).to_string()).collect(),
            tool_groups: Vec::new(),
            prompt_sections: Vec::new(),
            predicates: Vec::new(),
        }
    }
}

#[async_trait]
impl NativeExtension for DeclarativeExtension {
    fn id(&self) -> &str {
        &self.id
    }

    fn origin(&self) -> ExtensionOrigin {
        ExtensionOrigin::extension(&self.id)
    }

    fn manifest(&self) -> loom_ext::abi::AbiManifest {
        let reqs = self
            .requires
            .iter()
            .map(|r| format!("\"{r}\""))
            .collect::<Vec<_>>()
            .join(", ");
        let toml = format!(
            "name = \"{}\"\nversion = \"1.0.0\"\napi_version = 1\nruntime = \"{NATIVE_RUNTIME_KIND}\"\nrequires = [{reqs}]\n",
            self.id
        );
        parse_abi_manifest_toml(&toml).unwrap()
    }

    fn build_contributions(
        &self,
        _router: Arc<dyn HostServiceRouter>,
    ) -> Result<ExtensionContribution, LoomError> {
        let mut contribution = ExtensionContribution::new(&self.id, self.origin());
        contribution.tool_groups = self.tool_groups.clone();
        contribution.prompt_sections = self.prompt_sections.clone();
        contribution.input_admission_predicates = self.predicates.clone();
        Ok(contribution)
    }
}

struct RefusingPredicate {
    trigger: String,
    active: Arc<AtomicBool>,
}

impl InputAdmissionPredicate for RefusingPredicate {
    fn check(
        &self,
        _scope: &AbiExecutionScope,
        request: &InputRequest,
    ) -> Result<(), InputRefusal> {
        if self.active.load(Ordering::SeqCst) && request.trigger == self.trigger {
            return Err(InputRefusal::Transient(TransientRefusal::Busy));
        }
        Ok(())
    }
}

struct PanickingPredicate;

impl InputAdmissionPredicate for PanickingPredicate {
    fn check(
        &self,
        _scope: &AbiExecutionScope,
        _request: &InputRequest,
    ) -> Result<(), InputRefusal> {
        panic!("boom in predicate");
    }
}

struct HostTerminalPredicate;

impl InputAdmissionPredicate for HostTerminalPredicate {
    fn check(
        &self,
        _scope: &AbiExecutionScope,
        request: &InputRequest,
    ) -> Result<(), InputRefusal> {
        if request.trigger == "host_blocked" {
            return Err(InputRefusal::Terminal(TerminalRefusal::Disabled));
        }
        Ok(())
    }
}

struct CustomCatalogService;

#[async_trait]
impl ServiceHandler for CustomCatalogService {
    fn service_name(&self) -> &str {
        SERVICE_TOOL_CATALOG
    }

    fn required_capability(&self, _method: &str) -> Option<&str> {
        Some(TOOLS_READ)
    }

    async fn invoke(&self, _call: ServiceCall) -> Result<Value, ServiceError> {
        Ok(json!({ "custom": true }))
    }
}

fn mint_lease(host: &CompositeExtensionHost, ext_id: &str, scope: &AbiExecutionScope) -> CallLease {
    host.router().leases().mint(
        CallLeaseClaims {
            extension_id: ext_id.to_string(),
            generation: host.current_generation(),
            session_id: scope.session_id.clone(),
            invocation_id: "test-inv".to_string(),
            operation_id: Some("test-op".to_string()),
            scope: scope.clone(),
        },
        None,
        CancellationToken::new(),
    )
}

async fn invoke_service(
    host: &CompositeExtensionHost,
    ext_id: &str,
    scope: &AbiExecutionScope,
    service: &str,
    method: &str,
    params: Value,
) -> Result<Value, ServiceError> {
    let lease = mint_lease(host, ext_id, scope);
    let call = ServiceCall::new(
        ext_id,
        host.current_generation(),
        scope.clone(),
        CancellationToken::new(),
        service,
        method,
        params,
    )
    .with_lease(lease);
    host.router().invoke(call).await
}

fn extension_spec(ext: Arc<dyn NativeExtension>) -> ExtensionHostSpec {
    let adapter = Arc::new(StaticRustAdapter::new().with_extension(ext));
    let specs = adapter.extension_specs();
    ExtensionHostSpec::new()
        .with_adapter(adapter)
        .with_source(Arc::new(InMemoryRuntimeSource::new(specs)))
}

fn build_session(
    env: &HostEnv,
    store: Arc<MemorySessionStore>,
    blobs: Arc<MemoryBlobStore>,
    provider: Arc<ScriptedProvider>,
    disabled_tools: Vec<String>,
    spec: ExtensionHostSpec,
    hooks: RuntimeHooks,
) -> RuntimeSession {
    let mut config = host_config("host-model", None);
    config.disabled_tools = disabled_tools;
    let resolved = env.resolved(&config, "host-model");
    let options = SessionOptions::new()
        .with_session_store(store)
        .with_blob_store(blobs)
        .with_extension_host_spec(spec);
    RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(provider),
        options,
        hooks,
    )
    .unwrap()
}

#[tokio::test]
async fn tool_catalog_and_control_enforce_capabilities_ceiling_and_nested_calls() {
    let env = HostEnv::new();
    let store = Arc::new(MemorySessionStore::new());
    let blobs = Arc::new(MemoryBlobStore::new());
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("ok"),
    )]]));

    let ctrl_ext = Arc::new(DeclarativeExtension::new(
        "ctrl-ext",
        &[TOOLS_READ, TOOLS_CONTROL],
    ));
    let read_ext = Arc::new(DeclarativeExtension::new("read-ext", &[TOOLS_READ]));
    let none_ext = Arc::new(DeclarativeExtension::new("none-ext", &[]));
    let adapter = Arc::new(
        StaticRustAdapter::new()
            .with_extension(ctrl_ext)
            .with_extension(read_ext)
            .with_extension(none_ext),
    );
    let specs = adapter.extension_specs();
    let spec = ExtensionHostSpec::new()
        .with_adapter(adapter)
        .with_source(Arc::new(InMemoryRuntimeSource::new(specs)));

    let hooks = RuntimeHooks::new().with_base_tools(vec![
        SimpleTool::direct("alpha", "alpha original"),
        SimpleTool::direct("beta", "beta original"),
        SimpleTool::direct("host_blocked", "blocked by host"),
        SimpleTool::deferred("gamma", "gamma deferred"),
    ]);
    let session = build_session(
        &env,
        store,
        blobs,
        provider,
        vec!["host_blocked".to_string()],
        spec,
        hooks,
    );
    let host = session.composite_host().unwrap().clone();
    let scope = session.main_scope();

    assert!(matches!(
        invoke_service(&host, "none-ext", &scope, SERVICE_TOOL_CATALOG, "list", json!({}))
            .await
            .unwrap_err(),
        ServiceError::CapabilityDenied { capability } if capability == TOOLS_READ
    ));
    assert!(matches!(
        invoke_service(
            &host,
            "read-ext",
            &scope,
            SERVICE_TOOL_CONTROL,
            "reset",
            json!({}),
        )
        .await
        .unwrap_err(),
        ServiceError::CapabilityDenied { capability } if capability == TOOLS_CONTROL
    ));

    let list = invoke_service(
        &host,
        "read-ext",
        &scope,
        SERVICE_TOOL_CATALOG,
        "list",
        json!({}),
    )
    .await
    .unwrap();
    let registered: Vec<&str> = list["registered"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(registered.contains(&"alpha"));
    assert!(registered.contains(&"gamma"));
    assert!(!registered.contains(&"host_blocked"));

    let narrow = invoke_service(
        &host,
        "ctrl-ext",
        &scope,
        SERVICE_TOOL_CONTROL,
        "set_active_tools",
        json!({ "tools": ["alpha", "beta", "host_blocked", "missing"] }),
    )
    .await
    .unwrap();
    assert_eq!(narrow["rejected"], json!(["host_blocked", "missing"]));

    invoke_service(
        &host,
        "ctrl-ext",
        &scope,
        SERVICE_TOOL_CONTROL,
        "set_hidden_declarations",
        json!({ "tools": ["beta"] }),
    )
    .await
    .unwrap();
    invoke_service(
        &host,
        "ctrl-ext",
        &scope,
        SERVICE_TOOL_CONTROL,
        "set_description_overrides",
        json!({ "overrides": { "alpha": "alpha overridden" } }),
    )
    .await
    .unwrap();

    let defs = session.active_tool_definitions();
    let names: Vec<&str> = defs.iter().map(|d| d.name.as_str()).collect();
    assert!(names.contains(&"alpha"));
    assert!(!names.contains(&"beta"));
    let alpha_def = defs.iter().find(|d| d.name == "alpha").unwrap();
    assert_eq!(alpha_def.description, "alpha overridden");

    let raw_alpha = session
        .tools()
        .iter()
        .find(|t| t.name() == "alpha")
        .unwrap();
    assert_eq!(raw_alpha.description(), "alpha original");

    let nested = session
        .agent()
        .execute_nested_tool("beta", json!({}), None, 1, CancellationToken::new())
        .await
        .expect("hidden declaration must stay callable via nested execute_tool");
    assert!(!nested.is_error);

    let reset = invoke_service(
        &host,
        "ctrl-ext",
        &scope,
        SERVICE_TOOL_CONTROL,
        "reset",
        json!({}),
    )
    .await
    .unwrap();
    assert!(reset["state"]["hidden_declarations"].is_null());
    let defs_after = session.active_tool_definitions();
    assert!(defs_after.iter().any(|d| d.name == "beta"));
    assert_eq!(
        defs_after
            .iter()
            .find(|d| d.name == "alpha")
            .unwrap()
            .description,
        "alpha original"
    );
}

async fn send_turn(session: &mut RuntimeSession, text: &str) {
    session
        .run_turn(
            AgentInput::text(text),
            CancellationToken::new(),
            &mut |_| {},
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn tool_control_tail_append_preserves_epoch_while_hide_and_override_advance_it() {
    let env = HostEnv::new();
    let store = Arc::new(MemorySessionStore::new());
    let blobs = Arc::new(MemoryBlobStore::new());
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant_text("t1"))],
        vec![ModelEvent::Message(Message::assistant_text("t2"))],
        vec![ModelEvent::Message(Message::assistant_text("t3"))],
        vec![ModelEvent::Message(Message::assistant_text("t4"))],
    ]));
    let ext = Arc::new(DeclarativeExtension::new(
        "epoch-ext",
        &[TOOLS_READ, TOOLS_CONTROL],
    ));
    let hooks = RuntimeHooks::new().with_base_tools(vec![
        SimpleTool::direct("alpha", "alpha desc"),
        SimpleTool::direct("beta", "beta desc"),
        SimpleTool::deferred("delta", "delta desc"),
    ]);
    let mut session = build_session(
        &env,
        store,
        blobs,
        provider,
        Vec::new(),
        extension_spec(ext),
        hooks,
    );
    let host = session.composite_host().unwrap().clone();
    let scope = session.main_scope();

    send_turn(&mut session, "turn 1").await;
    let epoch_initial = session.context_epoch();

    invoke_service(
        &host,
        "epoch-ext",
        &scope,
        SERVICE_TOOL_CONTROL,
        "activate_deferred",
        json!({ "name": "delta" }),
    )
    .await
    .unwrap();
    send_turn(&mut session, "turn 2").await;
    assert_eq!(
        session.context_epoch(),
        epoch_initial,
        "tail-append deferred activation must preserve context epoch"
    );

    invoke_service(
        &host,
        "epoch-ext",
        &scope,
        SERVICE_TOOL_CONTROL,
        "set_hidden_declarations",
        json!({ "tools": ["beta"] }),
    )
    .await
    .unwrap();
    send_turn(&mut session, "turn 3").await;
    let epoch_after_hide = session.context_epoch();
    assert!(epoch_after_hide > epoch_initial);
    assert_eq!(
        session.last_context_report().unwrap().epoch_switch_reason,
        Some(EpochSwitchReason::ToolSchemaChanged)
    );

    invoke_service(
        &host,
        "epoch-ext",
        &scope,
        SERVICE_TOOL_CONTROL,
        "set_description_overrides",
        json!({ "overrides": { "alpha": "alpha changed desc" } }),
    )
    .await
    .unwrap();
    send_turn(&mut session, "turn 4").await;
    assert!(session.context_epoch() > epoch_after_hide);
    assert_eq!(
        session.last_context_report().unwrap().epoch_switch_reason,
        Some(EpochSwitchReason::ToolSchemaChanged)
    );
}

#[tokio::test]
async fn tool_control_persists_across_tree_navigation_and_resume_and_resets_on_generation_change() {
    let env = HostEnv::new();
    let store = Arc::new(MemorySessionStore::new());
    let blobs = Arc::new(MemoryBlobStore::new());
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant_text("first"))],
        vec![ModelEvent::Message(Message::assistant_text("second"))],
    ]));
    let ext = Arc::new(DeclarativeExtension::new(
        "persist-ext",
        &[TOOLS_READ, TOOLS_CONTROL],
    ));
    let hooks = RuntimeHooks::new().with_base_tools(vec![
        SimpleTool::direct("alpha", "alpha desc"),
        SimpleTool::direct("beta", "beta desc"),
    ]);
    let mut session = build_session(
        &env,
        store.clone(),
        blobs.clone(),
        provider.clone(),
        Vec::new(),
        extension_spec(ext.clone()),
        hooks,
    );
    let session_id = session.session_id().to_string();
    send_turn(&mut session, "before").await;
    let before_leaf = session.load_session().unwrap().leaf.unwrap();

    let host = session.composite_host().unwrap().clone();
    let scope = session.main_scope();
    invoke_service(
        &host,
        "persist-ext",
        &scope,
        SERVICE_TOOL_CONTROL,
        "set_hidden_declarations",
        json!({ "tools": ["beta"] }),
    )
    .await
    .unwrap();
    send_turn(&mut session, "after").await;
    let after_leaf = session.load_session().unwrap().leaf.unwrap();
    assert!(
        !session
            .active_tool_definitions()
            .iter()
            .any(|d| d.name == "beta")
    );

    // Switching back to the earlier leaf restores default visibility.
    session.switch_leaf(&before_leaf, false).await.unwrap();
    assert!(
        session
            .active_tool_definitions()
            .iter()
            .any(|d| d.name == "beta")
    );

    // Switching forward restores the persisted control state.
    session.switch_leaf(&after_leaf, false).await.unwrap();
    assert!(
        !session
            .active_tool_definitions()
            .iter()
            .any(|d| d.name == "beta")
    );
    drop(session);

    // Resume restores persisted control state verbatim.
    let config = host_config("host-model", None);
    let resolved = env.resolved(&config, "host-model");
    let resumed = RuntimeSession::resume(
        env.paths(),
        config.clone(),
        resolved.clone(),
        &session_id,
        Some(provider.clone()),
        SessionOptions::new()
            .with_session_store(store.clone())
            .with_blob_store(blobs.clone())
            .with_extension_host_spec(extension_spec(ext.clone())),
        RuntimeHooks::new().with_base_tools(vec![
            SimpleTool::direct("alpha", "alpha desc"),
            SimpleTool::direct("beta", "beta desc"),
        ]),
    )
    .unwrap();
    assert!(
        !resumed
            .active_tool_definitions()
            .iter()
            .any(|d| d.name == "beta")
    );
    drop(resumed);

    // Writing state bound to a different catalog_generation that references a
    // removed tool causes resume to reset cleanly to defaults.
    let stale_state = ToolControlState {
        active_tools: Some(BTreeSet::from([
            "alpha".to_string(),
            "removed_tool".to_string(),
        ])),
        hidden_declarations: BTreeSet::from(["beta".to_string()]),
        description_overrides: Default::default(),
        catalog_generation: 99,
    };
    persist_tool_control(store.as_ref(), &session_id, &stale_state).unwrap();
    let loaded = store.load(&session_id).unwrap();
    assert!(
        loom_session::session_metadata_value(
            &loaded,
            TOOL_CONTROL_METADATA_NAMESPACE,
            TOOL_CONTROL_METADATA_KEY
        )
        .is_some()
    );
    let resumed_after_gen_change = RuntimeSession::resume(
        env.paths(),
        config,
        resolved,
        &session_id,
        Some(provider),
        SessionOptions::new()
            .with_session_store(store)
            .with_blob_store(blobs)
            .with_extension_host_spec(extension_spec(ext)),
        RuntimeHooks::new().with_base_tools(vec![
            SimpleTool::direct("alpha", "alpha desc"),
            SimpleTool::direct("beta", "beta desc"),
        ]),
    )
    .unwrap();
    let names: Vec<String> = resumed_after_gen_change
        .active_tool_definitions()
        .into_iter()
        .map(|d| d.name)
        .collect();
    assert!(names.contains(&"alpha".to_string()));
    assert!(names.contains(&"beta".to_string()));
}

#[tokio::test]
async fn declarative_groups_prompt_sections_and_admission_predicates_compose_and_disable() {
    let env = HostEnv::new();
    let store = Arc::new(MemorySessionStore::new());
    let blobs = Arc::new(MemoryBlobStore::new());
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let predicate_active = Arc::new(AtomicBool::new(true));

    let mut ext =
        DeclarativeExtension::new("decl-ext", &[TOOL_REGISTER, PROMPT_MODIFY, INPUT_ADMIT]);
    ext.tool_groups.push(ToolGroupContribution {
        name: "ext-group".to_string(),
        description: Some("declarative group".to_string()),
        tools: vec!["grouped_tool".to_string()],
        default_active: false,
    });
    ext.prompt_sections.push(PromptSectionContribution {
        id: "ext-section".to_string(),
        title: Some("Extension Rules".to_string()),
        content: "Respect declarative constraints.".to_string(),
        priority: 10,
        cacheable: true,
    });
    ext.predicates.push(Arc::new(RefusingPredicate {
        trigger: "ext_busy".to_string(),
        active: predicate_active.clone(),
    }));
    let ext = Arc::new(ext);
    let spec = extension_spec(ext.clone()).with_predicate(Arc::new(HostTerminalPredicate));
    let hooks = RuntimeHooks::new().with_base_tools(vec![SimpleTool::direct(
        "grouped_tool",
        "belongs to ext-group",
    )]);
    let session = build_session(
        &env,
        store.clone(),
        blobs.clone(),
        provider.clone(),
        Vec::new(),
        spec,
        hooks.clone(),
    );

    assert!(
        session
            .toolkit()
            .groups()
            .iter()
            .any(|g| g.name == "ext-group")
    );
    assert!(
        !session
            .active_tool_definitions()
            .iter()
            .any(|d| d.name == "grouped_tool"),
        "inactive declarative group should gate its tool"
    );
    assert!(
        session
            .system_prompt()
            .sections
            .iter()
            .any(|s| s.id == "ext-section" && s.body == "Respect declarative constraints.")
    );

    let admission = session.extension_controller().unwrap().admission.clone();
    let scope = session.main_scope();
    let ext_refused = loom_ext::abi::InputAdmissionService::request_input(
        admission.as_ref(),
        &scope,
        "decl-ext",
        InputRequest::new(
            "ext_busy",
            InputDelivery::Queue,
            "k1",
            AgentInput::text("hi"),
        ),
    )
    .await
    .unwrap();
    assert!(matches!(
        ext_refused,
        InputOutcome::Refused(InputRefusal::Transient(TransientRefusal::Busy))
    ));
    let host_refused = loom_ext::abi::InputAdmissionService::request_input(
        admission.as_ref(),
        &scope,
        "decl-ext",
        InputRequest::new(
            "host_blocked",
            InputDelivery::Queue,
            "k2",
            AgentInput::text("hi"),
        ),
    )
    .await
    .unwrap();
    assert!(matches!(
        host_refused,
        InputOutcome::Refused(InputRefusal::Terminal(TerminalRefusal::Disabled))
    ));

    // Disable seams omit tool groups, prompt sections, tool_catalog, and tool_control.
    let disabled_spec = extension_spec(ext)
        .without_tool_catalog()
        .without_tool_control()
        .without_extension_tool_groups()
        .without_extension_prompt_sections();
    let disabled_session = build_session(
        &env,
        store.clone(),
        blobs,
        provider,
        Vec::new(),
        disabled_spec,
        hooks,
    );
    assert!(
        !disabled_session
            .toolkit()
            .groups()
            .iter()
            .any(|g| g.name == "ext-group")
    );
    assert!(
        !disabled_session
            .system_prompt()
            .sections
            .iter()
            .any(|s| s.id == "ext-section")
    );
    let router = disabled_session.composite_host().unwrap().router();
    assert!(!router.supports_service(SERVICE_TOOL_CATALOG));
    assert!(!router.supports_service(SERVICE_TOOL_CONTROL));

    // Custom catalog replacement works via RuntimeExtensionControllerBuilder.
    let custom_ctrl = RuntimeExtensionController::builder(store)
        .with_tool_catalog_service(Arc::new(CustomCatalogService))
        .build();
    let host = custom_ctrl.host();
    let mut grants = std::collections::HashMap::new();
    grants.insert(
        "caller".to_string(),
        BTreeSet::from([TOOLS_READ.to_string()]),
    );
    host.router().sync_generation(1, grants);
    let lease = host.router().leases().mint(
        CallLeaseClaims {
            extension_id: "caller".to_string(),
            generation: 1,
            session_id: scope.session_id.clone(),
            invocation_id: "custom-inv".to_string(),
            operation_id: Some("custom-op".to_string()),
            scope: scope.clone(),
        },
        None,
        CancellationToken::new(),
    );
    let reply = host
        .router()
        .invoke(
            ServiceCall::new(
                "caller",
                1,
                scope,
                CancellationToken::new(),
                SERVICE_TOOL_CATALOG,
                "list",
                json!({}),
            )
            .with_lease(lease),
        )
        .await
        .unwrap();
    assert_eq!(reply["custom"], json!(true));
}

#[tokio::test]
async fn extension_admission_predicates_require_capability_fail_closed_and_clear_on_reload() {
    let scope = AbiExecutionScope::root("s1");
    let mut bad_ext = DeclarativeExtension::new("bad-ext", &[]);
    bad_ext.predicates.push(Arc::new(PanickingPredicate));
    let mut panic_ext = DeclarativeExtension::new("panic-ext", &[INPUT_ADMIT]);
    panic_ext.predicates.push(Arc::new(PanickingPredicate));
    let mut ok_ext = DeclarativeExtension::new("ok-ext", &[INPUT_ADMIT]);
    ok_ext.predicates.push(Arc::new(RefusingPredicate {
        trigger: "gen2".to_string(),
        active: Arc::new(AtomicBool::new(true)),
    }));
    let bad_adapter = StaticRustAdapter::new().with_extension(Arc::new(bad_ext));
    let bad_specs = bad_adapter.extension_specs();
    let panic_adapter = StaticRustAdapter::new().with_extension(Arc::new(panic_ext));
    let panic_specs = panic_adapter.extension_specs();
    let ok_adapter = StaticRustAdapter::new().with_extension(Arc::new(ok_ext));
    let ok_specs = ok_adapter.extension_specs();
    let all_adapter = StaticRustAdapter::new()
        .with_extension({
            let mut ext = DeclarativeExtension::new("bad-ext", &[]);
            ext.predicates.push(Arc::new(PanickingPredicate));
            Arc::new(ext)
        })
        .with_extension({
            let mut ext = DeclarativeExtension::new("panic-ext", &[INPUT_ADMIT]);
            ext.predicates.push(Arc::new(PanickingPredicate));
            Arc::new(ext)
        })
        .with_extension({
            let mut ext = DeclarativeExtension::new("ok-ext", &[INPUT_ADMIT]);
            ext.predicates.push(Arc::new(RefusingPredicate {
                trigger: "gen2".to_string(),
                active: Arc::new(AtomicBool::new(true)),
            }));
            Arc::new(ext)
        });
    let host = CompositeExtensionHost::builder()
        .with_capabilities([INPUT_ADMIT.to_string()])
        .with_admission(Arc::new(
            loom_ext_host::DefaultInputAdmissionService::new()
                .with_predicate(Arc::new(HostTerminalPredicate)),
        ))
        .with_adapter(Arc::new(all_adapter))
        .build();

    let bad_source = InMemoryExtensionSource::new(bad_specs);
    let bad_report = host.load(&bad_source, scope.clone()).await.unwrap();
    assert!(
        bad_report
            .load_errors
            .iter()
            .any(|err| err.message.contains(INPUT_ADMIT)),
        "input_admission_predicates without input:admit must be rejected"
    );

    host.load(&InMemoryExtensionSource::new(panic_specs), scope.clone())
        .await
        .unwrap();
    let admission = host.admission().unwrap();
    let panic_outcome = loom_ext::abi::InputAdmissionService::request_input(
        admission.as_ref(),
        &scope,
        "panic-ext",
        InputRequest::new("any", InputDelivery::Queue, "p1", AgentInput::text("hi")),
    )
    .await
    .unwrap();
    assert!(matches!(
        panic_outcome,
        InputOutcome::Refused(InputRefusal::Transient(TransientRefusal::Host { ref code, .. }))
            if code == "predicate_panic"
    ));

    // Reloading replaces generation 1's panicking predicate with generation 2's.
    host.load(&InMemoryExtensionSource::new(ok_specs), scope.clone())
        .await
        .unwrap();
    let admitted = loom_ext::abi::InputAdmissionService::request_input(
        admission.as_ref(),
        &scope,
        "ok-ext",
        InputRequest::new("any", InputDelivery::Queue, "p2", AgentInput::text("hi")),
    )
    .await
    .unwrap();
    assert!(matches!(admitted, InputOutcome::Admitted { .. }));
    let gen2_refused = loom_ext::abi::InputAdmissionService::request_input(
        admission.as_ref(),
        &scope,
        "ok-ext",
        InputRequest::new("gen2", InputDelivery::Queue, "p3", AgentInput::text("hi")),
    )
    .await
    .unwrap();
    assert!(matches!(
        gen2_refused,
        InputOutcome::Refused(InputRefusal::Transient(TransientRefusal::Busy))
    ));

    // Shutdown clears extension predicates while keeping host predicates active.
    host.shutdown(scope.clone()).await.unwrap();
    let after_shutdown = loom_ext::abi::InputAdmissionService::request_input(
        admission.as_ref(),
        &scope,
        "ok-ext",
        InputRequest::new("gen2", InputDelivery::Queue, "p4", AgentInput::text("hi")),
    )
    .await
    .unwrap();
    assert!(matches!(after_shutdown, InputOutcome::Admitted { .. }));
    let host_still_active = loom_ext::abi::InputAdmissionService::request_input(
        admission.as_ref(),
        &scope,
        "ok-ext",
        InputRequest::new(
            "host_blocked",
            InputDelivery::Queue,
            "p5",
            AgentInput::text("hi"),
        ),
    )
    .await
    .unwrap();
    assert!(matches!(
        host_still_active,
        InputOutcome::Refused(InputRefusal::Terminal(TerminalRefusal::Disabled))
    ));
    let _ = SERVICE_INPUT_ADMISSION;
}
