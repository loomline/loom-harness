use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use loom_core::{AgentEndReason, ContentBlock, ErrorKind, LoomError, Message};
use loom_ext::abi::{
    AbiExecutionScope, AbiResourceDiscoveryHook, AbiSessionMutationHandler, BackgroundWorkSummary,
    ExtensionContribution, ExtensionContributionSet, ExtensionOrigin, HostCapabilities,
    InputDelivery, InputOutcome, LifecycleEvent, ResourceContribution, ResourceKind,
    STANDARD_CAPABILITIES, SessionMutation, SessionMutationDecision, SessionShutdownReason,
    SessionStartReason, THEME_REGISTER, check_session_mutation,
};
use serde_json::{Value, json};

#[test]
fn scope_metadata_and_background_work_round_trip_and_child_resets() {
    let scope = AbiExecutionScope::root("sess-1")
        .with_agent_id("agent-1")
        .with_model("provider/model-x")
        .with_trigger("timer")
        .with_background_work(BackgroundWorkSummary {
            active: 2,
            queued: 3,
        });

    assert_eq!(scope.agent_id.as_deref(), Some("agent-1"));
    assert_eq!(scope.model.as_deref(), Some("provider/model-x"));
    assert_eq!(scope.trigger.as_deref(), Some("timer"));
    assert_eq!(
        scope.background_work,
        BackgroundWorkSummary {
            active: 2,
            queued: 3,
        }
    );

    let encoded = serde_json::to_string(&scope).unwrap();
    let decoded: AbiExecutionScope = serde_json::from_str(&encoded).unwrap();
    assert_eq!(decoded, scope);

    // Older serialized scopes omit the new optional fields.
    let minimal: AbiExecutionScope = serde_json::from_value(json!({
        "session_id": "legacy-sess"
    }))
    .unwrap();
    assert_eq!(minimal.agent_id, None);
    assert_eq!(minimal.model, None);
    assert_eq!(minimal.trigger, None);
    assert_eq!(minimal.background_work, BackgroundWorkSummary::default());

    let child = AbiExecutionScope::child(&scope, "sess-child");
    assert_eq!(child.parent_session_id.as_deref(), Some("sess-1"));
    assert_eq!(child.agent_id, None);
    assert_eq!(child.model, None);
    assert_eq!(child.trigger, None);
    assert_eq!(child.background_work, BackgroundWorkSummary::default());
}

#[test]
fn lifecycle_event_variants_round_trip_serde() {
    let sample_msg = Message::assistant(vec![ContentBlock::text("done")]);
    let sample_err = LoomError::new(ErrorKind::Timeout, "timed out");

    let events = vec![
        LifecycleEvent::SessionStart {
            reason: SessionStartReason::Reload,
            session_id: Some("sess-1".into()),
        },
        LifecycleEvent::SessionStart {
            reason: SessionStartReason::Initial,
            session_id: None,
        },
        LifecycleEvent::SessionShutdown {
            reason: SessionShutdownReason::Shutdown,
        },
        LifecycleEvent::SessionShutdown {
            reason: SessionShutdownReason::Reload,
        },
        LifecycleEvent::SessionShutdown {
            reason: SessionShutdownReason::Error,
        },
        LifecycleEvent::SessionForked {
            new_session_id: "fork-2".into(),
        },
        LifecycleEvent::SessionTreeNavigated {
            leaf_id: "leaf-9".into(),
        },
        LifecycleEvent::AgentStart,
        LifecycleEvent::AgentEnd {
            reason: AgentEndReason::Completed,
        },
        LifecycleEvent::TurnStart { turn: 1 },
        LifecycleEvent::TurnEnd { turn: 2 },
        LifecycleEvent::ModelCallStart {
            model: "test/m".into(),
        },
        LifecycleEvent::ModelCallEnd {
            message: sample_msg.clone(),
        },
        LifecycleEvent::ToolCallStart {
            tool_call_id: "tc-1".into(),
            tool_name: "read".into(),
            arguments: json!({ "path": "README.md" }),
        },
        LifecycleEvent::ToolCallEnd {
            tool_call_id: "tc-1".into(),
            tool_name: "read".into(),
            is_error: false,
        },
        LifecycleEvent::SystemPromptAssembled {
            prompt: "system text".into(),
        },
        LifecycleEvent::AgentSettled {
            branch: Some("leaf-1".into()),
            reason: Some(AgentEndReason::Completed),
            error: None,
        },
        LifecycleEvent::AgentSettled {
            branch: None,
            reason: Some(AgentEndReason::Error),
            error: Some(sample_err.clone()),
        },
        LifecycleEvent::ExtensionInputResult {
            request_id: "req-1".into(),
            outcome: InputOutcome::Admitted {
                delivery: InputDelivery::Queue,
            },
            detail: Some(json!({ "pos": 0 })),
        },
        LifecycleEvent::ModelComplete {
            job_id: "job-1".into(),
            purpose: "summary".into(),
            status: "completed".into(),
            result: Some(sample_msg),
            error: None,
        },
        LifecycleEvent::TaskSpawned {
            task_id: "task-1".into(),
        },
        LifecycleEvent::TaskProgress {
            task_id: "task-1".into(),
            detail: json!({ "bytes_delta": 12, "total_bytes": 24 }),
        },
        LifecycleEvent::TaskEnded {
            task_id: "task-1".into(),
            status: "exited".into(),
        },
        LifecycleEvent::Custom {
            name: "ext.custom".into(),
            payload: json!({ "ok": true }),
        },
    ];

    for event in events {
        let encoded = serde_json::to_string(&event).unwrap();
        let decoded: LifecycleEvent = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, event, "failed round-trip for {encoded}");
    }

    // Default shutdown reason when omitted.
    let shutdown: LifecycleEvent = serde_json::from_value(json!({
        "event": "session_shutdown"
    }))
    .unwrap();
    assert_eq!(
        shutdown,
        LifecycleEvent::SessionShutdown {
            reason: SessionShutdownReason::Shutdown
        }
    );
}

struct StubMutationHandler {
    decision: Result<SessionMutationDecision, LoomError>,
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl AbiSessionMutationHandler for StubMutationHandler {
    async fn before_mutation(
        &self,
        _mutation: &SessionMutation,
        _scope: &AbiExecutionScope,
    ) -> Result<SessionMutationDecision, LoomError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.decision.clone()
    }
}

struct StubDiscoveryHook;

#[async_trait]
impl AbiResourceDiscoveryHook for StubDiscoveryHook {
    async fn discover(
        &self,
        context: Value,
        _scope: &AbiExecutionScope,
    ) -> Result<Value, LoomError> {
        Ok(json!({ "seen": context }))
    }
}

#[tokio::test]
async fn check_session_mutation_stops_on_first_veto_and_fails_closed() {
    let scope = AbiExecutionScope::root("sess-mut");
    let mutation = SessionMutation::Tree {
        target_entry_id: "entry-42".into(),
    };

    let c1 = Arc::new(AtomicUsize::new(0));
    let c2 = Arc::new(AtomicUsize::new(0));
    let c3 = Arc::new(AtomicUsize::new(0));

    let mut ext1 = ExtensionContribution::new("ext-1", ExtensionOrigin::extension("ext-1"));
    ext1.session_mutations.push((
        "ext-1".into(),
        Arc::new(StubMutationHandler {
            decision: Ok(SessionMutationDecision::Continue),
            calls: c1.clone(),
        }),
    ));
    ext1.resource_discovery_hooks
        .push(Arc::new(StubDiscoveryHook));

    let mut ext2 = ExtensionContribution::new("ext-2", ExtensionOrigin::extension("ext-2"));
    ext2.session_mutations.push((
        "ext-2".into(),
        Arc::new(StubMutationHandler {
            decision: Ok(SessionMutationDecision::Veto("busy work".into())),
            calls: c2.clone(),
        }),
    ));

    let mut ext3 = ExtensionContribution::new("ext-3", ExtensionOrigin::extension("ext-3"));
    ext3.session_mutations.push((
        "ext-3".into(),
        Arc::new(StubMutationHandler {
            decision: Ok(SessionMutationDecision::Continue),
            calls: c3.clone(),
        }),
    ));

    let mut set = ExtensionContributionSet::new();
    set.push(ext1.clone());
    assert_eq!(set.resource_discovery_hooks().count(), 1);
    check_session_mutation(&set, &mutation, &scope)
        .await
        .unwrap();
    assert_eq!(c1.load(Ordering::SeqCst), 1);

    set.push(ext2);
    set.push(ext3);
    let err = check_session_mutation(&set, &mutation, &scope)
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::InvalidRequest);
    assert!(err.message.contains("ext-2"), "{}", err.message);
    assert!(err.message.contains("busy work"), "{}", err.message);
    assert_eq!(c2.load(Ordering::SeqCst), 1);
    assert_eq!(c3.load(Ordering::SeqCst), 0, "must stop on first veto");

    let mut err_set = ExtensionContributionSet::new();
    let mut failing = ExtensionContribution::new("ext-err", ExtensionOrigin::extension("ext-err"));
    failing.session_mutations.push((
        "ext-err".into(),
        Arc::new(StubMutationHandler {
            decision: Err(LoomError::new(ErrorKind::Internal, "boom")),
            calls: Arc::new(AtomicUsize::new(0)),
        }),
    ));
    err_set.push(failing);
    let err = check_session_mutation(&err_set, &mutation, &scope)
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::InvalidRequest);
    assert!(err.message.contains("ext-err"), "{}", err.message);
    assert!(err.message.contains("boom"), "{}", err.message);
}

#[test]
fn theme_register_is_a_standard_capability_and_origins_track_project_trust() {
    assert_eq!(THEME_REGISTER, "theme:register");
    assert!(STANDARD_CAPABILITIES.contains(&THEME_REGISTER));
    assert!(HostCapabilities::standard().supports(THEME_REGISTER));

    let user_ext = ExtensionOrigin::extension("user-ext");
    assert!(!user_ext.is_project_scoped());
    assert!(!user_ext.is_untrusted_project(false));
    assert!(!user_ext.is_untrusted_project(true));

    let proj_ext = ExtensionOrigin::project_extension("proj-ext");
    assert!(proj_ext.is_project_scoped());
    assert!(proj_ext.is_untrusted_project(false));
    assert!(!proj_ext.is_untrusted_project(true));
    assert_eq!(proj_ext.id(), Some("proj-ext"));
    assert_eq!(
        proj_ext.to_tool_origin(),
        loom_core::ToolOrigin::Extension("proj-ext".into())
    );

    let proj_pkg = ExtensionOrigin::package("pkg-a").in_project_scope();
    assert_eq!(proj_pkg, ExtensionOrigin::project_package("pkg-a"));
    assert!(proj_pkg.is_untrusted_project(false));
    assert!(!proj_pkg.is_untrusted_project(true));
    assert_eq!(
        proj_pkg.to_tool_origin(),
        loom_core::ToolOrigin::Package("pkg-a".into())
    );

    let proj_custom = ExtensionOrigin::custom("custom-a").in_project_scope();
    assert_eq!(proj_custom, ExtensionOrigin::project_custom("custom-a"));
    assert!(proj_custom.is_untrusted_project(false));
    assert!(!proj_custom.is_untrusted_project(true));
    assert_eq!(
        proj_custom.to_tool_origin(),
        loom_core::ToolOrigin::Custom("custom-a".into())
    );

    // Built-in origin stays built-in even after in_project_scope().
    assert_eq!(
        ExtensionOrigin::builtin().in_project_scope(),
        ExtensionOrigin::Builtin
    );

    // Serde round-trip for project-scoped origins.
    let encoded = serde_json::to_string(&proj_ext).unwrap();
    let decoded: ExtensionOrigin = serde_json::from_str(&encoded).unwrap();
    assert_eq!(decoded, proj_ext);
}

#[test]
fn contribution_validate_rejects_empty_resource_names_and_preserves_aligned_skill_metadata() {
    let mut bad = ExtensionContribution::new("ext-bad", ExtensionOrigin::extension("ext-bad"));
    bad.resources.push(ResourceContribution {
        kind: ResourceKind::Skill,
        name: "   ".to_string(),
        path: None,
        content: Some("body".to_string()),
        metadata: json!({ "description": "desc" }),
    });
    let err = bad.validate().unwrap_err();
    assert!(err.message.contains("empty name"), "{}", err.message);

    let mut good = ExtensionContribution::new("ext-ok", ExtensionOrigin::extension("ext-ok"));
    good.resources.push(ResourceContribution {
        kind: ResourceKind::Skill,
        name: "deploy".to_string(),
        path: None,
        content: Some("Run deploy steps.".to_string()),
        metadata: json!({
            "description": "Deploy service",
            "license": "Apache-2.0",
            "compatibility": "Linux/macOS",
            "metadata": { "version": "1.0" },
            "allowed-tools": ["read", "bash"],
            "disable-model-invocation": false,
            "disable-slash-command": true,
            "virtual_resources": { "references/guide.md": "Guide text" }
        }),
    });
    good.validate().unwrap();
}
