//! End-to-end tests proving Plan Mode runs purely as a `NativeExtension` over
//! public `loom-ext` ABI seams.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use loom_app_server::ExtensionUiBroker;
use loom_coding_agent::builtins::{PLAN_FOOTER_DESCRIPTOR_ID, PLAN_MODE_ACTIVE_CODE};
use loom_coding_agent::config::{self, Config};
use loom_coding_agent::host::CodingHostSession;
use loom_core::{
    AgentEndReason, AgentEvent, AgentInput, CancellationToken, ContentBlock, Message, ModelEvent,
    PermissionBroker, PermissionDecision, PermissionRequest,
};
use loom_ext::abi::{
    AbiExecutionScope, InputDelivery, InputRefusal, InputRequest, TransientRefusal,
};
use loom_protocol::ui::{ExtensionUiAction, ExtensionUiResponse, UiDocument};
use loom_testing::ScriptedProvider;
use serde_json::{Value, json};
use tempfile::tempdir;

fn test_config() -> Config {
    toml::from_str(
        r#"
model = "test-model"
provider = "openai"
permission_mode = "bypass"

[[providers.openai.models]]
id = "test-model"
api = "openai-responses"
context_window = 64000
max_output_tokens = 4096
"#,
    )
    .expect("test config parses")
}

fn resolved(cfg: &Config) -> loom_runtime::ResolvedModel {
    let catalog = config::build_catalog(cfg);
    config::resolve_model_with_env(cfg, &catalog, &|_| None).expect("resolve test model")
}

fn tool_call(id: &str, name: &str, args: Value) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(Message::assistant(vec![
        ContentBlock::tool_call(id, name, args),
    ]))]
}

fn text_msg(text: &str) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(Message::assistant_text(text))]
}

struct AllowBroker;

#[async_trait]
impl PermissionBroker for AllowBroker {
    async fn request_approval(&self, _request: &PermissionRequest) -> PermissionDecision {
        PermissionDecision::allow()
    }
}

struct RecordingUiBroker {
    shown: Mutex<Vec<UiDocument>>,
}

impl RecordingUiBroker {
    fn new() -> Self {
        Self {
            shown: Mutex::new(Vec::new()),
        }
    }

    fn shown(&self) -> Vec<UiDocument> {
        self.shown.lock().unwrap().clone()
    }
}

#[async_trait]
impl ExtensionUiBroker for RecordingUiBroker {
    async fn show(
        &self,
        request: loom_app_server::ExtensionUiRequest,
    ) -> Result<loom_app_server::ExtensionUiHandle, loom_core::LoomError> {
        self.shown.lock().unwrap().push(request.document);
        Ok(loom_app_server::ExtensionUiHandle {
            request_id: "req-1".to_string(),
            session_id: request.session_id,
            extension: request.extension,
            generation: request.generation,
        })
    }

    async fn update(
        &self,
        _handle: &loom_app_server::ExtensionUiHandle,
        _document: UiDocument,
    ) -> Result<(), loom_core::LoomError> {
        Ok(())
    }

    async fn close(
        &self,
        _handle: &loom_app_server::ExtensionUiHandle,
        _reason: Option<String>,
    ) -> Result<(), loom_core::LoomError> {
        Ok(())
    }

    async fn wait(
        &self,
        _handle: &loom_app_server::ExtensionUiHandle,
    ) -> Result<ExtensionUiResponse, loom_core::LoomError> {
        Ok(ExtensionUiResponse {
            action: ExtensionUiAction::Cancelled,
            values: Default::default(),
            action_id: None,
        })
    }
}

async fn run_turn(session: &mut CodingHostSession, prompt: &str) -> AgentEndReason {
    session
        .run_turn(prompt, CancellationToken::new(), &mut |_: &AgentEvent| {})
        .await
        .expect("turn runs")
}

#[tokio::test]
async fn plan_extension_toggles_via_tools_command_and_rpc_with_ui_modal_and_footer() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();

    let ui_broker = Arc::new(RecordingUiBroker::new());
    let provider = Arc::new(ScriptedProvider::new(vec![
        tool_call("c1", "enter_plan_mode", json!({})),
        tool_call(
            "c2",
            "write_plan",
            json!({"content": "# Step Plan\n1. ship"}),
        ),
        text_msg("planned"),
        tool_call(
            "c3",
            "exit_plan_mode",
            json!({"plan": "# Final Plan\n1. ship"}),
        ),
        text_msg("done"),
    ]));
    let cfg = test_config();
    let mut host = CodingHostSession::new_with_provider_and_resolved(
        &workspace,
        cfg.clone(),
        resolved(&cfg),
        provider.clone(),
    )
    .unwrap();
    host.session_mut()
        .set_permission_broker(Some(Arc::new(AllowBroker)))
        .unwrap();
    host.session_mut()
        .set_extension_ui_broker(Some(ui_broker.clone()));

    // Enter + write_plan via tools.
    assert_eq!(run_turn(&mut host, "plan").await, AgentEndReason::Completed);
    assert!(host.state().plan().is_active());
    assert_eq!(
        host.state().plan().plan_contents().as_deref(),
        Some("# Step Plan\n1. ship")
    );

    // Footer UI descriptor published by PlanExtension via SERVICE_UI.
    let (descriptors, _) = host.session().ui_descriptor_state();
    assert!(
        descriptors.iter().any(|d| d.extension == "plan"
            && d.id == PLAN_FOOTER_DESCRIPTOR_ID
            && d.text == "plan"),
        "expected plan footer descriptor, got: {descriptors:?}"
    );

    // Plan-mode guidance lives in S3, keeping S0 system prompt byte-stable.
    let active_req = provider.requests().last().unwrap().clone();
    assert!(
        !active_req
            .system
            .as_deref()
            .unwrap_or_default()
            .contains("Plan mode is active"),
        "plan_mode guidance must stay out of S0 system prompt"
    );
    let active_s3: String = active_req
        .ephemeral_tail
        .iter()
        .flat_map(|m| &m.content)
        .filter_map(|b| match b {
            loom_core::ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        active_s3.contains("Plan mode is active (read-only)"),
        "expected 1-line plan_mode hint in S3, got: {active_s3}"
    );

    // ext/plan/status reports active and contents.
    let composite = host
        .session()
        .composite_host()
        .cloned()
        .expect("composite host");
    let scope = host.session().main_scope();
    let status = composite
        .invoke_extension_rpc(
            "ext/plan/status",
            json!({}),
            scope.clone(),
            CancellationToken::new(),
        )
        .await
        .expect("ext/plan/status");
    assert_eq!(status["active"], json!(true));
    assert_eq!(status["contents"], json!("# Step Plan\n1. ship"));

    // ext/plan/view triggers generic UiDocument modal.
    let view = composite
        .invoke_extension_rpc(
            "ext/plan/view",
            json!({}),
            scope.clone(),
            CancellationToken::new(),
        )
        .await
        .expect("ext/plan/view");
    assert_eq!(view["shown"], json!(true));
    let shown = ui_broker.shown();
    assert_eq!(shown.len(), 1);
    assert_eq!(shown[0].title.as_deref(), Some("Plan"));

    // /plan command reports active state and plan body.
    let cmd_out = host.run_command("plan", "").await.unwrap();
    assert!(cmd_out.contains("plan mode: active"), "{cmd_out}");
    assert!(cmd_out.contains("# Step Plan\n1. ship"), "{cmd_out}");

    // Exit via tool removes footer descriptor and clears prompt section.
    assert_eq!(run_turn(&mut host, "exit").await, AgentEndReason::Completed);
    assert!(!host.state().plan().is_active());
    assert_eq!(
        host.state().plan().plan_contents().as_deref(),
        Some("# Final Plan\n1. ship")
    );
    let (descriptors, _) = host.session().ui_descriptor_state();
    assert!(
        !descriptors
            .iter()
            .any(|d| d.extension == "plan" && d.id == PLAN_FOOTER_DESCRIPTOR_ID),
        "footer descriptor must be removed after exiting plan mode: {descriptors:?}"
    );
    let inactive_req = provider.requests().last().unwrap().clone();
    assert!(
        !inactive_req
            .system
            .as_deref()
            .unwrap_or_default()
            .contains("Plan mode is active"),
        "plan_mode section must be omitted when inactive"
    );
    assert!(
        !inactive_req.ephemeral_tail.iter().any(|m| {
            m.provenance
                .as_ref()
                .is_some_and(|p| p.source == "coding_agent:plan")
        }),
        "completed plan must not be injected into S3 after exiting plan mode: {:?}",
        inactive_req.ephemeral_tail
    );

    // ext/plan/toggle toggles on and off.
    let toggled_on = composite
        .invoke_extension_rpc(
            "ext/plan/toggle",
            json!({}),
            scope.clone(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(toggled_on["active"], json!(true));
    let toggled_off = composite
        .invoke_extension_rpc(
            "ext/plan/toggle",
            json!({ "active": false }),
            scope,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(toggled_off["active"], json!(false));
}

#[tokio::test]
async fn plan_request_context_hook_skips_inactive_plan_unless_opted_in() {
    use loom_coding_agent::builtins::PlanRequestContextHook;
    use loom_coding_agent::permission::PlanModeState;
    use loom_core::{Hook, ModelParams, RequestContext, SystemPrompt};

    let dir = tempdir().unwrap();
    let state = PlanModeState::new(dir.path(), "session-inactive");
    let plan_path = state.plan_path();
    std::fs::create_dir_all(plan_path.parent().unwrap()).unwrap();
    std::fs::write(&plan_path, "# Completed Plan\n1. already done").unwrap();
    assert!(!state.is_active());

    let sys = SystemPrompt::default();
    let params = ModelParams::default();
    let ctx = RequestContext {
        messages: &[],
        system_prompt: &sys,
        tools: &[],
        params: &params,
    };

    let default_hook = PlanRequestContextHook::new(state.clone());
    assert!(
        default_hook
            .request_context(&loom_core::ReadonlyContext::default(), &ctx)
            .await
            .unwrap()
            .is_empty()
    );

    let opt_in_hook = PlanRequestContextHook::new(state).with_inject_when_inactive(true);
    let items = opt_in_hook
        .request_context(&loom_core::ReadonlyContext::default(), &ctx)
        .await
        .unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].provenance.source, "coding_agent:plan");
}

#[tokio::test]
async fn plan_extension_keeps_s0_stable_and_returns_tool_unavailable() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();

    let provider = Arc::new(ScriptedProvider::new(vec![
        tool_call("c1", "enter_plan_mode", json!({})),
        tool_call("c2", "bash", json!({"command": "echo forbidden"})),
        text_msg("done"),
    ]));
    let cfg = test_config();
    let mut host = CodingHostSession::new_with_provider_and_resolved(
        &workspace,
        cfg.clone(),
        resolved(&cfg),
        provider.clone(),
    )
    .unwrap();
    assert_eq!(host.session().context_epoch(), 0);
    assert_eq!(run_turn(&mut host, "go").await, AgentEndReason::Completed);

    let requests = provider.requests();
    assert_eq!(requests.len(), 3);
    // S0 tool schemas and system prompt remain byte-stable across plan-mode toggles
    // with zero epoch switch beyond the initial epoch (1).
    assert_eq!(requests[1].tools, requests[0].tools);
    assert_eq!(requests[1].system, requests[0].system);
    assert_eq!(host.session().context_epoch(), 1);

    // S3 carries a single bounded 1-line plan-mode hint.
    let s3_text: String = requests[1]
        .ephemeral_tail
        .iter()
        .flat_map(|m| &m.content)
        .filter_map(|b| match b {
            loom_core::ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        s3_text.contains("Plan mode is active (read-only)"),
        "expected plan-mode S3 hint, got: {s3_text}"
    );

    // Mutating tool call returns ToolUnavailable with tool_unavailable_in_state.
    let failure = requests[2]
        .messages
        .iter()
        .flat_map(|m| &m.content)
        .find_map(|b| match b {
            loom_core::ContentBlock::ToolResult {
                tool_call_id,
                is_error: true,
                failure,
                ..
            } if tool_call_id == "c2" => failure.clone(),
            _ => None,
        })
        .expect("expected structured ToolFailure for blocked bash call");
    assert_eq!(failure.kind, loom_core::ErrorKind::ToolUnavailable);
    assert_eq!(failure.code.as_deref(), Some("tool_unavailable_in_state"));
    assert_eq!(failure.side_effect, loom_core::SideEffectState::NotStarted);
}

#[tokio::test]
async fn plan_extension_defers_extension_input_while_active() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();

    let cfg = test_config();
    let mut host = CodingHostSession::new_with_provider_and_resolved(
        &workspace,
        cfg.clone(),
        resolved(&cfg),
        Arc::new(ScriptedProvider::new(vec![])),
    )
    .unwrap();
    host.run_command("plan", "on").await.unwrap();
    assert!(host.state().plan().is_active());

    let scope = AbiExecutionScope::root(host.session().session_id());
    let req = InputRequest::new(
        "background_tick",
        InputDelivery::StartIfIdle,
        "idem-ext-plan-1",
        AgentInput::text("wake"),
    );
    let composite = host.session().composite_host().expect("composite host");
    let scoped = composite.scoped_contributions_guarded(scope.clone());
    let contributions = scoped.contributions();
    let predicate = contributions
        .input_admission_predicates()
        .next()
        .expect("plan input admission predicate");
    let refused = predicate.check(&scope, &req).unwrap_err();
    assert!(matches!(
        refused,
        InputRefusal::Transient(TransientRefusal::Host { ref code, .. })
            if code == PLAN_MODE_ACTIVE_CODE
    ));

    host.run_command("plan", "off").await.unwrap();
    assert!(predicate.check(&scope, &req).is_ok());
}

#[tokio::test]
async fn plan_extension_state_survives_session_resume() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();

    let cfg = test_config();
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let mut host = CodingHostSession::new_with_provider_and_resolved(
        &workspace,
        cfg.clone(),
        resolved(&cfg),
        provider.clone(),
    )
    .unwrap();
    let session_id = host.session().session_id().to_string();
    host.run_command("plan", "on").await.unwrap();
    assert!(host.state().plan().is_active());
    drop(host);

    let resumed = CodingHostSession::resume_with_resolved_and_options(
        &workspace,
        cfg.clone(),
        loom_coding_agent::host::ResumeSpec::explicit_model(&session_id),
        resolved(&cfg),
        Some(provider),
        loom_coding_agent::host::CodingHostOptions::default(),
    )
    .unwrap();
    assert!(
        resumed.state().plan().is_active(),
        "persisted plan state must be restored on resume"
    );
    let (descriptors, _) = resumed.session().ui_descriptor_state();
    assert!(
        descriptors
            .iter()
            .any(|d| d.extension == "plan" && d.id == PLAN_FOOTER_DESCRIPTOR_ID),
        "footer descriptor must be restored on resume: {descriptors:?}"
    );
}

#[tokio::test]
async fn disabling_plan_extension_removes_all_tools_commands_hooks_rpc_and_predicates() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();

    let mut cfg = test_config();
    cfg.extensions
        .insert("plan".to_string(), json!({ "enabled": false }));
    let host = CodingHostSession::new_with_provider_and_resolved(
        &workspace,
        cfg.clone(),
        resolved(&cfg),
        Arc::new(ScriptedProvider::new(vec![])),
    )
    .unwrap();

    let tool_names: Vec<&str> = host.session().tools().iter().map(|t| t.name()).collect();
    for forbidden in ["enter_plan_mode", "exit_plan_mode", "write_plan"] {
        assert!(!tool_names.contains(&forbidden), "{tool_names:?}");
    }
    let command_names: Vec<String> = host.command_infos().into_iter().map(|c| c.name).collect();
    assert!(
        !command_names.iter().any(|name| name == "plan"),
        "{command_names:?}"
    );

    if let Some(composite) = host.session().composite_host() {
        let scoped = composite.scoped_contributions_guarded(AbiExecutionScope::root("plan-off"));
        let contributions = scoped.contributions();
        assert!(
            !contributions
                .rpc_methods()
                .any(|rpc| rpc.extension_id == "plan")
        );
        assert_eq!(contributions.input_admission_predicates().count(), 0);
        assert!(
            !contributions
                .entries
                .iter()
                .any(|entry| entry.extension_id == "plan")
        );
    }
}

#[tokio::test]
async fn failed_prepare_reload_preserves_active_plan_extension_router() {
    use loom_coding_agent::builtin_policy::BuiltinDisableSet;
    use loom_coding_agent::builtins::PlanExtension;
    use loom_coding_agent::permission::PlanModeState;
    use loom_ext::abi::{HostServiceRouter, ServiceCall, ServiceError};
    use loom_ext_host::NativeExtension;

    struct RecordingRouter {
        id: &'static str,
        calls: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl HostServiceRouter for RecordingRouter {
        fn supports_service(&self, _service: &str) -> bool {
            true
        }

        fn service_names(&self) -> Vec<String> {
            Vec::new()
        }

        async fn invoke(&self, call: ServiceCall) -> Result<Value, ServiceError> {
            self.calls
                .lock()
                .unwrap()
                .push(format!("{}:{}:{}", self.id, call.generation, call.method));
            Ok(json!({ "ok": true }))
        }
    }

    let dir = tempdir().unwrap();
    let plan = PlanModeState::new(dir.path(), "sess-reload");
    let ext = PlanExtension::new(plan, BuiltinDisableSet::default());

    let live_router = Arc::new(RecordingRouter {
        id: "live",
        calls: Mutex::new(Vec::new()),
    });
    let live_contrib = ext
        .build_contributions_for(1, live_router.clone())
        .expect("live contributions");
    let scope = AbiExecutionScope::root("sess-reload");
    ext.on_lifecycle(
        loom_ext::abi::LifecycleEvent::SessionStart {
            reason: loom_ext::abi::SessionStartReason::Initial,
            session_id: Some("sess-reload".to_string()),
        },
        scope.clone(),
        1,
        live_router.clone(),
    )
    .await
    .expect("live session start");

    // `on_lifecycle(SessionStart)` must not cache the short-lived per-dispatch
    // router on `ext.shared()`.
    assert!(
        ext.shared().router().is_none(),
        "short-lived SessionStart router must not be cached on PlanExtShared"
    );

    // Stage a candidate generation 2 router, then abort without calling SessionStart.
    let candidate_router = Arc::new(RecordingRouter {
        id: "candidate",
        calls: Mutex::new(Vec::new()),
    });
    let _staged_contrib = ext
        .build_contributions_for(2, candidate_router.clone())
        .expect("staged contributions");

    // Live generation-1 RPC handler must still target generation 1 and live_router.
    let live_toggle = live_contrib
        .rpc_methods
        .iter()
        .find(|rpc| rpc.qualified_name() == "ext/plan/toggle")
        .expect("live toggle RPC");
    let call = loom_ext::abi::ServiceCall::new(
        "plan",
        1,
        scope,
        CancellationToken::new(),
        "plan",
        "toggle",
        json!({ "active": true }),
    );
    live_toggle.handler.invoke(call).await.expect("live toggle");
    assert!(
        live_router
            .calls
            .lock()
            .unwrap()
            .iter()
            .any(|c| c.starts_with("live:1:")),
        "live router must receive post-abort calls: {:?}",
        live_router.calls.lock().unwrap()
    );
    assert!(
        candidate_router.calls.lock().unwrap().is_empty(),
        "aborted candidate router must never be mutated onto live contributions"
    );
}

#[tokio::test]
async fn switching_to_session_without_persisted_plan_state_resets_active_and_footer() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();

    let cfg = test_config();
    let mut host = CodingHostSession::new_with_provider_and_resolved(
        &workspace,
        cfg.clone(),
        resolved(&cfg),
        Arc::new(ScriptedProvider::new(vec![])),
    )
    .unwrap();
    host.run_command("plan", "on").await.unwrap();
    assert!(host.state().plan().is_active());
    let (descriptors, _) = host.session().ui_descriptor_state();
    assert!(
        descriptors
            .iter()
            .any(|d| d.extension == "plan" && d.id == PLAN_FOOTER_DESCRIPTOR_ID)
    );

    // Switch to a brand-new session with no persisted plan/state entry.
    let fresh_id = host.session().store().create().unwrap().id;
    host.session_mut().switch_session(&fresh_id).await.unwrap();
    assert!(
        !host.state().plan().is_active(),
        "plan mode must reset to inactive when target session has no plan/state entry"
    );
    let (descriptors_after, _) = host.session().ui_descriptor_state();
    assert!(
        !descriptors_after
            .iter()
            .any(|d| d.extension == "plan" && d.id == PLAN_FOOTER_DESCRIPTOR_ID),
        "footer descriptor must be cleared on session switch: {descriptors_after:?}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn plan_before_tool_call_rejects_symlink_parent_traversal() {
    use loom_coding_agent::builtins::PlanBeforeToolCallHook;
    use loom_coding_agent::permission::PlanModeState;
    use loom_core::{Hook, ToolAnnotations, ToolCallPayload, ToolGate};
    use std::os::unix::fs::symlink;

    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let plans_dir = workspace.join(".loom").join("plans");
    std::fs::create_dir_all(&plans_dir).unwrap();
    let outside = dir.path().join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    symlink(&outside, plans_dir.join("sym")).unwrap();

    let plan = PlanModeState::new(&workspace, "sess-sym");
    plan.set_active(true);
    assert!(
        !plan.allows_write_path(".loom/plans/sym/../escaped.md"),
        "raw symlink prefix followed by .. must be rejected"
    );

    let hook = PlanBeforeToolCallHook::new(plan);
    let mut call = ToolCallPayload {
        call_id: "c1".to_string(),
        tool_name: "write".to_string(),
        arguments: json!({ "path": ".loom/plans/sym/../escaped.md" }),
        cancel: CancellationToken::new(),
        spec: loom_core::ToolSpec {
            name: "write".to_string(),
            description: "write file".to_string(),
            parameters: json!({"type": "object"}),
            timeout: None,
            execution_mode: loom_core::ExecutionMode::Sequential,
            exposure: loom_core::ToolExposure::Direct,
            namespace: None,
            default_active: true,
            annotations: ToolAnnotations::default().with_file_edit_hint(true),
            result_compactability: loom_core::ResultCompactability::default(),
        },
        origin: None,
        namespace: None,
        exposure: loom_core::ToolExposure::Direct,
        annotations: ToolAnnotations::default().with_file_edit_hint(true),
        read_only: false,
    };
    let gate = hook
        .before_tool_call(&loom_core::ReadonlyContext::default(), &mut call)
        .await
        .expect("hook runs");
    assert!(
        matches!(gate, ToolGate::Unavailable { ref state, .. } if state == "plan_mode"),
        "expected Unavailable(plan_mode) for symlink parent traversal, got: {gate:?}"
    );
}

#[tokio::test]
async fn set_plan_mode_survives_resume_without_plan_extension_and_resets_on_new_session() {
    use loom_coding_agent::session::CodingSession;

    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();

    let mut cfg = test_config();
    cfg.extensions
        .insert("plan".to_string(), json!({ "enabled": false }));
    let provider: Arc<dyn loom_core::ModelProvider> = Arc::new(ScriptedProvider::new(vec![]));
    let mut session = loom_coding_agent::session::CodingSession::builder(&workspace)
        .config(cfg.clone())
        .resolved(resolved(&cfg))
        .provider(provider.clone())
        .build()
        .unwrap();
    let session_id = session.session_id().to_string();
    session.set_plan_mode(true);
    assert!(session.is_plan_mode());

    let new_id = session.new_session().unwrap();
    assert_ne!(new_id, session_id);
    assert!(
        !session.is_plan_mode(),
        "new_session must reset plan mode to inactive"
    );
    drop(session);

    let resumed = CodingSession::builder(&workspace)
        .config(cfg.clone())
        .resolved_explicit(resolved(&cfg))
        .provider(provider)
        .resume(&session_id)
        .build()
        .unwrap();
    assert!(
        resumed.is_plan_mode(),
        "active plan mode must survive resume even when plan extension is disabled"
    );
}

#[tokio::test]
async fn active_plan_state_does_not_duplicate_footer_descriptor_status_badge() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();

    let cfg = test_config();
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let mut host = CodingHostSession::new_with_provider_and_resolved(
        &workspace,
        cfg.clone(),
        resolved(&cfg),
        provider,
    )
    .unwrap();
    host.run_command("plan", "on").await.unwrap();
    assert!(host.state().plan().is_active());

    let session = host.session().load_session().unwrap();
    let states = loom_session::extension_states(&session).unwrap();
    let plan_state = states
        .iter()
        .find(|s| s.extension == "plan" && s.key == "state")
        .expect("plan extension state entry persisted");
    assert_eq!(
        plan_state.status, None,
        "plan footer descriptor already renders plan status; ExtensionState status duplicates it"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn set_plan_mode_persists_state_and_syncs_footer_on_multithread_runtime() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();

    let cfg = test_config();
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let mut session = loom_coding_agent::session::CodingSession::builder(&workspace)
        .config(cfg.clone())
        .resolved_explicit(resolved(&cfg))
        .provider(provider)
        .build()
        .unwrap();

    session.set_plan_mode(true);
    assert!(session.is_plan_mode());
    let loaded = session.load_session().unwrap();
    let states = loom_session::extension_states(&loaded).unwrap();
    let active_state = states
        .iter()
        .rev()
        .find(|s| s.extension == "plan" && s.key == "state")
        .expect("plan state entry must be persisted via live-lease RPC");
    assert_eq!(active_state.value["active"], json!(true));
    let (descriptors, _) = session.ui_descriptor_state();
    assert!(
        descriptors
            .iter()
            .any(|d| d.extension == "plan" && d.id == PLAN_FOOTER_DESCRIPTOR_ID),
        "footer descriptor must sync via live-lease RPC on set_plan_mode(true): {descriptors:?}"
    );

    session.set_plan_mode(false);
    assert!(!session.is_plan_mode());
    let loaded_off = session.load_session().unwrap();
    let states_off = loom_session::extension_states(&loaded_off).unwrap();
    let off_state = states_off
        .iter()
        .rev()
        .find(|s| s.extension == "plan" && s.key == "state")
        .expect("plan off state entry must be persisted");
    assert_eq!(off_state.value["active"], json!(false));
    let (descriptors_off, _) = session.ui_descriptor_state();
    assert!(
        !descriptors_off
            .iter()
            .any(|d| d.extension == "plan" && d.id == PLAN_FOOTER_DESCRIPTOR_ID),
        "footer descriptor must be removed on set_plan_mode(false): {descriptors_off:?}"
    );
}

#[tokio::test]
async fn plan_rpc_toggle_propagates_explicit_caller_lease_to_nested_services() {
    use loom_coding_agent::builtins::{PlanExtShared, PlanRpcHandler};
    use loom_coding_agent::permission::PlanModeState;
    use loom_ext::abi::{CallLease, HostServiceRouter, ServiceCall, ServiceError, ServiceHandler};

    struct RecordingRouter {
        seen: std::sync::Mutex<Vec<(String, String, Option<String>)>>,
    }

    #[async_trait::async_trait]
    impl HostServiceRouter for RecordingRouter {
        async fn invoke(&self, call: ServiceCall) -> Result<serde_json::Value, ServiceError> {
            self.seen.lock().unwrap().push((
                call.service,
                call.method,
                call.lease.map(|l| l.as_str().to_string()),
            ));
            Ok(json!({ "ok": true }))
        }

        fn supports_service(&self, _service: &str) -> bool {
            true
        }

        fn service_names(&self) -> Vec<String> {
            vec!["session_log".to_string(), "ui".to_string()]
        }
    }

    let dir = tempdir().unwrap();
    let plan = PlanModeState::new(dir.path(), "sess-rpc-lease");
    let shared = PlanExtShared::new(plan);
    let seen_router = Arc::new(RecordingRouter {
        seen: std::sync::Mutex::new(Vec::new()),
    });
    shared.bind_router(3, seen_router.clone());
    let handler = PlanRpcHandler::new(shared, "toggle");
    let scope = AbiExecutionScope::root("sess-rpc-lease");
    let lease = CallLease::new("rpc-lease-token-123");
    let call = ServiceCall::new(
        "plan",
        3,
        scope,
        CancellationToken::new(),
        "plan",
        "toggle",
        json!({ "active": true }),
    )
    .with_lease(lease);

    let result = handler.invoke(call).await.expect("toggle succeeds");
    assert_eq!(result["active"], json!(true));
    let recorded = seen_router.seen.lock().unwrap().clone();
    assert_eq!(
        recorded.len(),
        2,
        "expected set_state + set_descriptor: {recorded:?}"
    );
    for (_, _, seen_lease) in &recorded {
        assert_eq!(
            seen_lease.as_deref(),
            Some("rpc-lease-token-123"),
            "nested service call must inherit explicit caller lease: {recorded:?}"
        );
    }
}
