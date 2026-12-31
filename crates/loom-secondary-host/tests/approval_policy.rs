//! Phase 3 harness-only proofs without `loom-coding-agent`:
//! - Atomic monotonic grant persistence and failure rollback
//! - Session grant cache rejecting outside-workspace `workdir` escalation
//! - Crash/resume suspension policy and extension generation re-checks
//! - Metadata-only `ApprovalAuditEvent` observer with canonical digest
//! - Secondary host enabling, replacing, and disabling policy/grants/audit

use std::fs;
use std::sync::{Arc, Mutex};

use loom_core::{
    ApprovalAuditEvent, ContentBlock, ErrorKind, ExecutionRef, InteractionResolution, LoomError,
    Message, PermissionDecision, PermissionMode, PermissionPolicy, PermissionRequest,
    SuspensionRequest, ToolAnnotations, canonical_arguments_digest,
};
use loom_ext::abi::{
    ABI_API_VERSION, AbiExecutionScope, AbiManifest, ExtensionContribution, ExtensionOrigin,
    HostCapabilities, HostServiceRouter,
};
use loom_ext_host::{
    CompositeExtensionHost, InMemoryExtensionSource, NativeExtension, StaticRustAdapter,
};
use loom_layout::WorkspaceLayout;
use loom_policy::{PermissionRule, PolicyEngine, RuleSource};
use loom_runtime::{
    ApprovalAuditObserver, FileGrantStore, GrantRecorder, GrantStore, MemoryGrantStore,
    OverlayPermissionPolicy, PermissionOverlayFn, RuntimeConfig, RuntimeHooks, RuntimeSession,
    SessionGrantCache, SessionGrantKey, SessionOptions, SessionPaths, catalog::fallback_model_info,
    scoped_always_allow_rules,
};
use loom_session::{DurabilityLevel, EntryKind};
use loom_testing::{MemorySessionStore, ScriptedProvider};
use serde_json::json;

struct RecordingAuditObserver {
    events: Arc<Mutex<Vec<ApprovalAuditEvent>>>,
}

impl RecordingAuditObserver {
    fn new() -> (Self, Arc<Mutex<Vec<ApprovalAuditEvent>>>) {
        let events = Arc::new(Mutex::new(Vec::new()));
        (
            Self {
                events: Arc::clone(&events),
            },
            events,
        )
    }
}

impl ApprovalAuditObserver for RecordingAuditObserver {
    fn on_approval_audit(&self, event: &ApprovalAuditEvent) {
        self.events.lock().unwrap().push(event.clone());
    }
}

struct DummyNativeExtension {
    id: String,
}

impl NativeExtension for DummyNativeExtension {
    fn id(&self) -> &str {
        &self.id
    }

    fn origin(&self) -> ExtensionOrigin {
        ExtensionOrigin::extension(&self.id)
    }

    fn manifest(&self) -> AbiManifest {
        AbiManifest {
            id: self.id.clone(),
            name: self.id.clone(),
            version: "1.0.0".to_string(),
            api_version: ABI_API_VERSION,
            runtime: Some("native".to_string()),
            ..AbiManifest::default()
        }
    }

    fn build_contributions(
        &self,
        _router: Arc<dyn HostServiceRouter>,
    ) -> Result<ExtensionContribution, LoomError> {
        Ok(ExtensionContribution::new(&self.id, self.origin()))
    }
}

fn resolved_stub() -> loom_runtime::ResolvedModel {
    loom_runtime::ResolvedModel {
        model: "stub".to_string(),
        provider: "stub".to_string(),
        base_url: None,
        params: loom_core::ModelParams::default(),
        info: fallback_model_info("stub", "stub"),
    }
}

#[test]
fn atomic_grant_store_rollback_and_monotonic_validation() {
    let dir = tempfile::tempdir().unwrap();
    let grant_path = dir.path().join("grants.json");
    let file_store = FileGrantStore::new(&grant_path);

    let deny = PermissionRule::new("shell", PermissionDecision::deny("no destructive"))
        .with_command("rm *")
        .with_source(RuleSource::User);
    let allow = PermissionRule::new("shell", PermissionDecision::allow())
        .with_command("cargo test")
        .with_source(RuleSource::Grant);

    let saved = file_store
        .append_rules_atomic(&[deny.clone(), allow.clone()])
        .unwrap();
    assert_eq!(saved.len(), 2);

    // Weakening an existing deny rule or adding a tool-wide allow fails closed
    // without corrupting or rewriting the grant file.
    let before_bytes = fs::read_to_string(&grant_path).unwrap();
    let weaken = PermissionRule::new("shell", PermissionDecision::allow())
        .with_command("rm *")
        .with_source(RuleSource::Grant);
    assert_eq!(
        file_store.append_rules_atomic(&[weaken]).unwrap_err().kind,
        ErrorKind::Permission
    );
    let tool_wide = PermissionRule::new("shell", PermissionDecision::allow());
    assert_eq!(
        file_store
            .append_rules_atomic(&[tool_wide])
            .unwrap_err()
            .kind,
        ErrorKind::Permission
    );
    let wildcard = PermissionRule::new("*", PermissionDecision::allow()).with_command("echo hi");
    assert_eq!(
        file_store
            .append_rules_atomic(&[wildcard])
            .unwrap_err()
            .kind,
        ErrorKind::Permission
    );
    assert_eq!(fs::read_to_string(&grant_path).unwrap(), before_bytes);

    // Failing store leaves GrantRecorder in-memory rules completely unchanged.
    let failing = Arc::new(MemoryGrantStore::with_rules(vec![deny.clone()]));
    failing.set_failure(Some(LoomError::new(
        ErrorKind::Config,
        "injected write error",
    )));
    let recorder = GrantRecorder::new(failing, vec![deny.clone()]);
    let err = recorder.record(&[allow]).unwrap_err();
    assert_eq!(err.kind, ErrorKind::Config);
    assert_eq!(recorder.rules(), vec![deny]);

    // Unannotated tools never produce a fallback tool-wide always-allow rule.
    let unannotated = PermissionRequest::new(
        "c1",
        "opaque_tool",
        json!({"secret": "token-value"}),
        PermissionMode::new(PermissionMode::DEFAULT),
        false,
    );
    assert!(scoped_always_allow_rules(&unannotated, Some(dir.path()), &[]).is_empty());
}

#[test]
fn session_grant_cache_rejects_outside_workspace_workdir_and_deny() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    let etc = dir.path().join("etc");
    fs::create_dir_all(&ws).unwrap();
    fs::create_dir_all(&etc).unwrap();

    let shell = ToolAnnotations::default()
        .with_shell_command_arg("command")
        .with_workdir_arg("workdir");
    let ws_req = PermissionRequest::new(
        "c1",
        "shell",
        json!({"command": "cat foo"}),
        PermissionMode::new(PermissionMode::DEFAULT),
        false,
    )
    .with_annotations(shell.clone());

    let cache = SessionGrantCache::new();
    let key = SessionGrantKey::from_request(&ws_req, Some(&ws), "policy-v1").unwrap();
    cache.insert(key);

    let default_policy =
        PolicyEngine::new(PermissionMode::new(PermissionMode::DEFAULT)).with_workspace_root(&ws);
    assert!(cache.allows(&ws_req, &default_policy, Some(&ws), &[], "policy-v1"));

    // Outside-workspace workdir must not inherit workspace session grant.
    let escalated = PermissionRequest::new(
        "c2",
        "shell",
        json!({"command": "cat foo", "workdir": etc.to_string_lossy()}),
        PermissionMode::new(PermissionMode::DEFAULT),
        false,
    )
    .with_annotations(shell);
    assert!(!cache.allows(&escalated, &default_policy, Some(&ws), &[], "policy-v1"));

    // Policy fingerprint change invalidates the cached grant.
    assert!(!cache.allows(&ws_req, &default_policy, Some(&ws), &[], "policy-v2"));

    // Explicit Deny always overrides a cached session grant.
    let deny_policy = PolicyEngine::new(PermissionMode::new(PermissionMode::DEFAULT))
        .with_workspace_root(&ws)
        .with_rule(
            PermissionRule::new("shell", PermissionDecision::deny("denied by policy"))
                .with_command("cat foo"),
        );
    assert!(!cache.allows(&ws_req, &deny_policy, Some(&ws), &[], "policy-v1"));
}

#[tokio::test]
async fn prepare_suspension_resume_rechecks_policy_generation_and_emits_metadata_audit() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    fs::create_dir_all(&ws).unwrap();
    let _layout = WorkspaceLayout::new(&ws, ".app-state");

    let store = Arc::new(MemorySessionStore::new());
    let (observer, audit_events) = RecordingAuditObserver::new();
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let ext = Arc::new(DummyNativeExtension {
        id: "secondary-ext".to_string(),
    });
    let adapter = Arc::new(StaticRustAdapter::new().with_extension(ext));
    let caps = HostCapabilities::standard();
    let host = Arc::new(
        CompositeExtensionHost::builder()
            .with_adapter(adapter.clone())
            .with_capabilities(caps.tokens().iter().map(str::to_string))
            .build(),
    );
    let source = InMemoryExtensionSource::new(adapter.extension_specs());
    let scope = AbiExecutionScope::root("secondary-session").with_workspace(ws.clone());
    let report = host.load(&source, scope.clone()).await.unwrap();
    let gen1 = report.generation;

    let paths = SessionPaths::new(&ws, ".app-state");
    let options = SessionOptions::new()
        .with_session_store(store.clone())
        .with_approval_audit_observer(Arc::new(observer))
        .with_composite_host(host.clone());
    let session = RuntimeSession::new(
        paths.clone(),
        RuntimeConfig::default(),
        resolved_stub(),
        Some(provider.clone()),
        options.clone(),
        RuntimeHooks::new().with_default_permission_mode(PermissionMode::DEFAULT),
    )
    .unwrap();

    let secret_args = json!({"api_key": "SUPER-SECRET-VALUE", "target": "notes.txt"});
    let expected_digest = canonical_arguments_digest(&secret_args);
    let exec = ExecutionRef::new(session.session_id(), "secondary-host", "inv-1")
        .with_branch(Some(session.branch_id().to_string()))
        .for_operation("op-1");

    session
        .commit_entries(
            vec![
                EntryKind::Message {
                    message: Message::assistant(vec![ContentBlock::tool_call(
                        "call-1",
                        "write_note",
                        secret_args,
                    )]),
                },
                EntryKind::SuspensionRecord {
                    execution: exec,
                    request: SuspensionRequest::ConfirmationRequired {
                        header: loom_core::SuspensionHeader {
                            interaction_id: "ix-1".to_string(),
                            tool_call_id: "call-1".to_string(),
                            operation_id: "op-1".to_string(),
                            attempt: 1,
                            argument_digest: Some(expected_digest.clone()),
                            extension_id: Some("secondary-ext".to_string()),
                            extension_generation: Some(gen1),
                            ..loom_core::SuspensionHeader::default()
                        },
                        tool_name: "write_note".to_string(),
                        reason: "needs approval".to_string(),
                        suggestions: vec![],
                        scope_options: vec!["once".to_string()],
                    },
                },
            ],
            DurabilityLevel::PowerLoss,
        )
        .unwrap();

    let session_id = session.session_id().to_string();
    drop(session);

    // Case 1: Hardening policy to Deny blocks resume and emits metadata-only audit.
    let mut deny_cfg = RuntimeConfig::default();
    deny_cfg
        .permissions
        .rules
        .push(loom_runtime::PermissionRuleConfig {
            action: "deny".to_string(),
            tool: "write_note".to_string(),
            reason: Some("blocked after restart".to_string()),
            ..Default::default()
        });
    let hardened = RuntimeSession::resume(
        paths.clone(),
        deny_cfg,
        resolved_stub(),
        &session_id,
        Some(provider.clone()),
        options.clone(),
        RuntimeHooks::new().with_default_permission_mode(PermissionMode::DEFAULT),
    )
    .unwrap();
    let deny_err = hardened
        .prepare_suspension_resume("ix-1", InteractionResolution::approved())
        .unwrap_err();
    assert_eq!(deny_err.kind, ErrorKind::Permission);
    drop(hardened);

    {
        let events = audit_events.lock().unwrap();
        assert_eq!(events.len(), 1);
        let event_json = serde_json::to_string(&events[0]).unwrap();
        assert_eq!(events[0].argument_digest, expected_digest);
        assert!(!event_json.contains("SUPER-SECRET-VALUE"));
    }

    // Case 2: Extension reload advances generation -> resume fails closed with Conflict.
    let report2 = host.load(&source, scope).await.unwrap();
    assert_ne!(report2.generation, gen1);
    let reloaded = RuntimeSession::resume(
        paths,
        RuntimeConfig::default(),
        resolved_stub(),
        &session_id,
        Some(provider),
        options,
        RuntimeHooks::new().with_default_permission_mode(PermissionMode::DEFAULT),
    )
    .unwrap();
    let stale_err = reloaded
        .prepare_suspension_resume("ix-1", InteractionResolution::approved())
        .unwrap_err();
    assert_eq!(stale_err.kind, ErrorKind::Conflict);
    assert_eq!(
        stale_err
            .details
            .as_ref()
            .and_then(|d| d.get("code"))
            .and_then(|v| v.as_str()),
        Some("stale_extension_generation")
    );
}

#[test]
fn secondary_host_replaces_and_disables_policy_grants_and_audit() {
    let store = Arc::new(MemoryGrantStore::new());
    let (observer, events) = RecordingAuditObserver::new();
    let (paths, _dir) = {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        fs::create_dir_all(&ws).unwrap();
        (SessionPaths::new(&ws, ".custom-state"), dir)
    };

    // Enable with custom grant store & audit observer.
    let opts = SessionOptions::new()
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_grant_store(store)
        .with_approval_audit_observer(Arc::new(observer));
    let services = loom_runtime::SessionServices::new(paths.clone(), opts.clone());
    assert!(services.grant_store().is_some());
    assert!(services.approval_audit_observer().is_some());

    // Disable cleanly without touching any coding-agent crate.
    let disabled_opts = opts.without_grant_store().without_approval_audit_observer();
    let disabled_services = loom_runtime::SessionServices::new(paths, disabled_opts);
    assert!(disabled_services.grant_store().is_none());
    assert!(disabled_services.approval_audit_observer().is_none());

    // Replace policy via OverlayPermissionPolicy without coding-agent.
    let base = PolicyEngine::new(PermissionMode::new(PermissionMode::DEFAULT));
    let allow_all = OverlayPermissionPolicy::with_overlay(
        base,
        Arc::new(PermissionOverlayFn::new(
            |_: &PermissionRequest, _: PermissionDecision, _: bool| PermissionDecision::allow(),
        )),
    );
    let req = PermissionRequest::new(
        "c",
        "custom_action",
        json!({"k": "v"}),
        PermissionMode::new(PermissionMode::DEFAULT),
        false,
    );
    assert_eq!(allow_all.evaluate(&req), PermissionDecision::allow());
    assert!(events.lock().unwrap().is_empty());
}
