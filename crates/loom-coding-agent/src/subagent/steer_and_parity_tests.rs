use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};

use loom_artifacts::ContextHandleRef;
use loom_core::{
    AgentInput, ArtifactRef, ContentBlock, ErrorKind, MediaKind, MediaSource, ModelAttemptContext,
    ModelParams, ModelRequest, PermissionMode, ProjectionInput, ReadonlyContext, RequestProjector,
    SystemPrompt, Toolkit,
};
use loom_providers::ModelCapabilities;
use loom_resources::ResourceSet;
use loom_runtime::RuntimeRequestProjector;
use loom_runtime::session::SteerRouter;
use loom_session::{CompactionConfig, FileSessionStore, SessionStore};
use loom_subagent::{ScopedHandlePolicy, SubagentDefinition, SubagentToolHost};
use loom_testing::ScriptedProvider;

use super::child_lifecycle::ChildModelHandles;
use super::{SubagentContext, SubagentHost};
use crate::config::{Config, ModelOverride};
use crate::permission::{CodingPermissionSnapshot, PlanModeState};
use crate::session_build::sessions_dir;

fn test_config() -> Config {
    let mut config = Config {
        model: Some("test-model".to_string()),
        provider: Some("openai".to_string()),
        ..Config::default()
    };
    config.models.insert(
        "test-model".to_string(),
        ModelOverride {
            provider: Some("openai".to_string()),
            context_window: Some(8192),
            max_output_tokens: Some(512),
            ..Default::default()
        },
    );
    config.models.insert(
        "other-model".to_string(),
        ModelOverride {
            provider: Some("openai".to_string()),
            context_window: Some(16384),
            max_output_tokens: Some(1024),
            ..Default::default()
        },
    );
    config
}

fn empty_host(workspace: &std::path::Path) -> (SubagentHost, String, Arc<dyn SessionStore>) {
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(sessions_dir(workspace)));
    let root = store.create().unwrap();
    let provider: Arc<dyn loom_core::ModelProvider> = Arc::new(ScriptedProvider::new(vec![]));
    let context = SubagentContext {
        workspace: workspace.to_path_buf(),
        store: store.clone(),
        services: None,
        provider,
        provider_name: "openai".to_string(),
        model: "test-model".to_string(),
        params: loom_core::ModelParams::default(),
        model_info: None,
        config: test_config(),
        session_id: root.id.clone(),
        permission_snapshot: CodingPermissionSnapshot::new(
            PermissionMode::new("bypass"),
            Vec::new(),
            PlanModeState::new(workspace, &root.id),
        ),
        resources_snapshot: loom_resources::ResourceSnapshotHandle::from_resource_set(Arc::new(
            ResourceSet::default(),
        )),
        skills_config: loom_runtime::SkillsRuntimeConfig::enabled(),
        skill_allowlist: None,
        skill_tool_excluded: false,
        toolkit: Toolkit::new(Vec::new(), Vec::new()),
        hooks: loom_core::HookRegistry::new(),
        middlewares: Vec::new(),
        context_hook: None,
        provider_resolver: None,
        notifications: None,
        budget: None,
        extension_definitions: Vec::new(),
        builtin_tool_names: Default::default(),
        extension_hooks: loom_core::HookRegistry::new(),
        extension_set: None,
        scoped_contributions: None,
        mcp_servers_snapshot: None,
        user_mcp_servers: None,
        parent_prompt_sections: None,
        resolved_rules: Vec::new(),
    };
    let host = SubagentHost::new(context).unwrap();
    (host, root.id, store)
}

fn artifact_input(blob_id: &str) -> AgentInput {
    AgentInput::new(vec![
        ContentBlock::text("look at this"),
        ContentBlock::media(
            MediaKind::Image,
            "image/png",
            MediaSource::Artifact(ArtifactRef {
                id: blob_id.to_string(),
                location: format!("blob:{blob_id}"),
                bytes: 12,
                sha256: Some(blob_id.to_string()),
            }),
        ),
    ])
}

#[test]
fn steer_child_input_authorizes_artifact_handles_fail_closed() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let (host, root_id, store) = empty_host(&workspace);

    let child_id = store.create().unwrap().id;
    let unauth_caller = store.create().unwrap().id;
    let auth_caller = store.create().unwrap().id;
    let blob_a = "a".repeat(64);
    let blob_b = "b".repeat(64);

    let child_policy = ScopedHandlePolicy::new();
    let unauth_policy = ScopedHandlePolicy::new();
    let auth_policy = ScopedHandlePolicy::new();
    auth_policy.allow_handle(ContextHandleRef::Blob(blob_a.clone()));

    {
        let mut contexts = host.inner.contexts.lock().unwrap();
        contexts
            .child_handle_policies
            .insert(child_id.clone(), (1, child_policy.clone()));
        contexts
            .child_handle_policies
            .insert(unauth_caller.clone(), (2, unauth_policy));
        contexts
            .child_handle_policies
            .insert(auth_caller.clone(), (3, auth_policy));
    }

    let router = SteerRouter::new(None);
    router.begin_turn();
    host.inner
        .steers
        .lock()
        .unwrap()
        .insert(child_id.clone(), router.handle());

    // Unauthorized non-root caller fails closed without granting or steering.
    let err = host
        .steer_child_input(&unauth_caller, &child_id, artifact_input(&blob_a))
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Permission);
    assert!(
        !child_policy.is_allowed(&ContextHandleRef::Blob(blob_a.clone())),
        "unauthorized steer must not grant artifact handle to child"
    );
    assert!(
        router.queued_user_seqs().is_empty(),
        "unauthorized steer must not enqueue input"
    );

    // Authorized non-root caller succeeds and grants only its authorized handle.
    assert!(
        host.steer_child_input(&auth_caller, &child_id, artifact_input(&blob_a))
            .unwrap()
    );
    assert!(child_policy.is_allowed(&ContextHandleRef::Blob(blob_a)));
    assert_eq!(router.queued_user_seqs().len(), 1);

    // Root retains ambient authority when no explicit root policy is set.
    assert!(
        host.steer_child_input(&root_id, &child_id, artifact_input(&blob_b))
            .unwrap()
    );
    assert!(child_policy.is_allowed(&ContextHandleRef::Blob(blob_b)));
    assert_eq!(router.queued_user_seqs().len(), 2);
}

#[test]
fn child_model_handles_apply_model_change_discards_staged_and_clears_s3_estimate() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(sessions_dir(&workspace)));
    let child_id = store.create().unwrap().id;
    let config = test_config();
    let runtime = config.runtime_config();
    let catalog = crate::config::build_catalog(&config);
    let model_info = catalog
        .get("test-model")
        .cloned()
        .unwrap_or_else(|| crate::config::fallback_model_info("test-model", "openai"));
    let resolved = crate::config::ResolvedModel {
        model: "test-model".to_string(),
        provider: "openai".to_string(),
        base_url: None,
        params: loom_core::ModelParams::default(),
        info: model_info.clone(),
    };
    let provider: Arc<dyn loom_core::ModelProvider> = Arc::new(ScriptedProvider::new(vec![]));
    let summarizer: Arc<dyn loom_session::Summarizer> =
        Arc::new(crate::compaction::ProviderSummarizer::new(
            provider,
            "test-model".to_string(),
            loom_core::ModelParams::default(),
        ));

    let projector = Arc::new(RuntimeRequestProjector::standalone(4));
    let sys_prompt = SystemPrompt::new();
    let params = ModelParams::default();
    let cancel = loom_core::CancellationToken::new();
    let readonly_ctx = ReadonlyContext::from_cancel(cancel);
    let initial_messages = vec![loom_core::Message::user("hello")];
    let input = ProjectionInput {
        messages: &initial_messages,
        system_prompt: &sys_prompt,
        tools: &[],
        tool_specs: &[],
        params: &params,
        compaction_attempt: 0,
    };
    // Produce an initial committed report with non-zero s3_estimated_tokens.
    projector.set_staged_commit(false);
    let _ = projector.project(&readonly_ctx, &input).unwrap();
    let stats = loom_runtime::S3GateStats {
        estimated_tokens: 321,
        ..Default::default()
    };
    projector.record_s3_stats(stats);
    assert_eq!(projector.last_report().unwrap().s3_estimated_tokens, 321);

    // Park a staged candidate before switching models.
    projector.set_staged_commit(true);
    let staged_messages = vec![loom_core::Message::user("staged")];
    let staged_input = ProjectionInput {
        messages: &staged_messages,
        system_prompt: &sys_prompt,
        tools: &[],
        tool_specs: &[],
        params: &params,
        compaction_attempt: 0,
    };
    let _ = projector.project(&readonly_ctx, &staged_input).unwrap();

    struct CountingObserver(Arc<AtomicUsize>);
    impl loom_runtime::ContextReportObserver for CountingObserver {
        fn on_report(&self, _report: &loom_runtime::ContextReport) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }
    let observed = Arc::new(AtomicUsize::new(0));
    projector.set_observer(Some(Arc::new(CountingObserver(Arc::clone(&observed)))));

    let handles = ChildModelHandles {
        media_capabilities: Arc::new(RwLock::new(ModelCapabilities::default())),
        compaction_config: Arc::new(RwLock::new(CompactionConfig::new(8192))),
        summarizer: Arc::new(RwLock::new(summarizer)),
        store,
        config,
        services: None,
        extension_set: None,
        provider_name: Arc::new(RwLock::new("openai".to_string())),
        rewrite_state: Arc::new(RwLock::new(loom_runtime::LiveModelRewriteState {
            config: runtime,
            catalog,
            resolved,
        })),
        context_budget: None,
        projector: Arc::new(RwLock::new(Some(Arc::clone(&projector)))),
        system_prompt: None,
        toolkit: Toolkit::new(Vec::new(), Vec::new()),
        budget: None,
    };

    handles.apply_model_change(&child_id, "other-model", None, None);

    assert_eq!(
        projector.last_report().unwrap().s3_estimated_tokens,
        0,
        "apply_model_change must clear stale s3_estimated_tokens"
    );

    // Verify staged projection was discarded by confirming commit_middleware
    // does not emit a report for the pre-switch staged candidate.
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let mut mw_registry = loom_core::MiddlewareRegistry::new();
        mw_registry.add(projector.commit_middleware());
        let req = ModelRequest {
            model: "other-model".to_string(),
            system: None,
            messages: vec![loom_core::Message::user("post-switch")],
            ephemeral_tail: Vec::new(),
            ephemeral_tail_meta: Vec::new(),
            prompt_cache_key: None,
            skip_cache_write: false,
            tools: Vec::new(),
            params: ModelParams::default(),
            attempt: ModelAttemptContext::new(
                loom_core::ExecutionRef::new(child_id.clone(), "test", "child"),
                "call-1",
                0,
                loom_core::CancellationToken::new(),
            ),
            reprojection_attempt: 0,
            overflow_compaction_attempt: 0,
            retry_attempt: 0,
        };
        let _ = mw_registry
            .run_model_call(req, |_| {
                Box::pin(async { Box::pin(futures::stream::empty()) as loom_core::ModelStream })
            })
            .await;
    });
    assert_eq!(
        observed.load(Ordering::SeqCst),
        0,
        "discarded staged projection must not emit a stale report after model switch"
    );
}

#[tokio::test]
async fn define_subagent_rejects_tools_when_parent_toolset_is_empty() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let (host, root_id, _store) = empty_host(&workspace);

    let mut with_tool = SubagentDefinition::named("helper");
    with_tool.description = "helps with tasks".to_string();
    with_tool.prompt = Some("be helpful".to_string());
    with_tool.tools = Some(vec!["bash".to_string()]);
    let err = host.define_subagent(&root_id, with_tool).await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::Permission);
    assert!(err.message.contains("bash"), "{}", err.message);

    let mut without_tools = SubagentDefinition::named("empty-helper");
    without_tools.description = "helps with no tools".to_string();
    without_tools.prompt = Some("be helpful".to_string());
    let registered = host
        .define_subagent(&root_id, without_tools)
        .await
        .expect("empty toolset inherits Some(vec![])");
    assert_eq!(registered.tools, Some(Vec::new()));
}

#[test]
fn approval_cleanup_continues_after_panicking_handler() {
    use loom_subagent::SubagentLifecycleObserver;

    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let (host, _root_id, _store) = empty_host(&workspace);

    let hits = Arc::new(AtomicUsize::new(0));
    let h1 = Arc::clone(&hits);
    let h3 = Arc::clone(&hits);
    host.add_approval_cleanup_handler(Arc::new(move |_| {
        h1.fetch_add(1, Ordering::SeqCst);
    }));
    host.add_approval_cleanup_handler(Arc::new(|_| {
        panic!("boom in sibling approval cleanup handler");
    }));
    host.add_approval_cleanup_handler(Arc::new(move |_| {
        h3.fetch_add(1, Ordering::SeqCst);
    }));

    let observer = super::CodingSubagentObserver {
        host: {
            let slot = Arc::new(std::sync::OnceLock::new());
            let _ = slot.set(Arc::downgrade(&host.inner));
            slot
        },
    };
    observer.on_approval_cleanup("child-123");
    assert_eq!(hits.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn shutdown_cancels_running_task_owned_by_pruned_child_with_waker() {
    use loom_tasks::{LaunchAuthorityDescriptor, TaskNotifications, TaskRegistry, TaskSpec};
    use std::time::Duration;

    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let (host, _root_id, store) = empty_host(&workspace);

    let backend = Arc::new(crate::tasks::ShellTaskBackend::new(workspace.clone()));
    let notifications = TaskNotifications::new(store);
    let registry = Arc::new(TaskRegistry::new(backend).with_notifications(notifications));
    host.set_task_registry(Some(Arc::clone(&registry)));

    let pruned_child_id = "pruned-child-with-task";
    assert!(host.runtime().child_status(pruned_child_id).is_none());
    host.ensure_child_task_waker(pruned_child_id);

    let spec = TaskSpec::new(
        pruned_child_id.to_string(),
        "shell",
        "sleep 30",
        crate::tasks::shell_task_payload("sleep 30", Some(workspace), false),
        LaunchAuthorityDescriptor::new(pruned_child_id.to_string(), "bash", "d1", 1),
    );
    let snap = registry.spawn(spec).await.unwrap();
    assert!(!snap.record.state.is_terminal());
    assert_eq!(registry.active_count(pruned_child_id), 1);

    // Shutdown must union child_task_wakers keys with runtime.list_children
    // so the pruned child's background task is cancelled.
    host.shutdown();

    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline {
        if registry.active_count(pruned_child_id) == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        registry.active_count(pruned_child_id),
        0,
        "shutdown must cancel running task owned by pruned child"
    );
    assert!(
        !host
            .inner
            .child_task_wakers
            .lock()
            .unwrap()
            .contains_key(pruned_child_id),
        "shutdown must clear child_task_wakers"
    );
}

#[test]
fn idle_child_task_waker_is_dropped_when_no_active_tasks_remain() {
    use loom_tasks::{TaskNotifications, TaskRegistry};

    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let (host, _root_id, store) = empty_host(&workspace);

    let backend = Arc::new(crate::tasks::ShellTaskBackend::new(workspace));
    let notifications = TaskNotifications::new(store);
    let registry = Arc::new(TaskRegistry::new(backend).with_notifications(notifications));
    host.set_task_registry(Some(registry));

    host.ensure_child_task_waker("idle-child-no-tasks");
    assert!(
        host.inner
            .child_task_wakers
            .lock()
            .unwrap()
            .contains_key("idle-child-no-tasks")
    );
    host.prune_idle_child_task_waker("idle-child-no-tasks");
    assert!(
        !host
            .inner
            .child_task_wakers
            .lock()
            .unwrap()
            .contains_key("idle-child-no-tasks"),
        "idle child with zero active tasks must not leak its task waker"
    );
}

#[tokio::test]
async fn foreground_delegation_completion_drops_idle_child_task_waker() {
    use loom_core::{Message, ModelEvent};
    use loom_subagent::{ChildSessionMode, ChildSessionSpec};
    use loom_tasks::{TaskNotifications, TaskRegistry};

    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(sessions_dir(&workspace)));
    let root = store.create().unwrap();
    let reply = ModelEvent::Message(Message::assistant_text("foreground done"));
    let provider: Arc<dyn loom_core::ModelProvider> =
        Arc::new(ScriptedProvider::new(vec![vec![reply]]));
    let context = SubagentContext {
        workspace: workspace.clone(),
        store: store.clone(),
        services: None,
        provider,
        provider_name: "openai".to_string(),
        model: "test-model".to_string(),
        params: ModelParams::default(),
        model_info: None,
        config: test_config(),
        session_id: root.id.clone(),
        permission_snapshot: CodingPermissionSnapshot::new(
            PermissionMode::new("bypass"),
            Vec::new(),
            PlanModeState::new(&workspace, &root.id),
        ),
        resources_snapshot: loom_resources::ResourceSnapshotHandle::from_resource_set(Arc::new(
            ResourceSet::default(),
        )),
        skills_config: loom_runtime::SkillsRuntimeConfig::enabled(),
        skill_allowlist: None,
        skill_tool_excluded: false,
        toolkit: Toolkit::new(Vec::new(), Vec::new()),
        hooks: loom_core::HookRegistry::new(),
        middlewares: Vec::new(),
        context_hook: None,
        provider_resolver: None,
        notifications: None,
        budget: None,
        extension_definitions: Vec::new(),
        builtin_tool_names: Default::default(),
        extension_hooks: loom_core::HookRegistry::new(),
        extension_set: None,
        scoped_contributions: None,
        mcp_servers_snapshot: None,
        user_mcp_servers: None,
        parent_prompt_sections: None,
        resolved_rules: Vec::new(),
    };
    let host = SubagentHost::new(context).unwrap();
    let backend = Arc::new(crate::tasks::ShellTaskBackend::new(workspace));
    let notifications = TaskNotifications::new(store);
    let registry = Arc::new(TaskRegistry::new(backend).with_notifications(notifications));
    host.set_task_registry(Some(registry));

    let observer_host = host.clone();
    let installed_for = Arc::new(std::sync::Mutex::new(None::<String>));
    let installed_slot = Arc::clone(&installed_for);
    host.set_child_lifecycle_observer(Some(Arc::new(move |_parent_id, child_id| {
        let mut slot = installed_slot.lock().unwrap();
        if slot.is_none() {
            observer_host.ensure_child_task_waker(child_id);
            *slot = Some(child_id.to_string());
        }
    })));

    let mut def = SubagentDefinition::named("fg-helper");
    def.description = "foreground helper".to_string();
    def.prompt = Some("respond concisely".to_string());
    let spec = ChildSessionSpec::new(root.id.clone(), ChildSessionMode::Fresh)
        .with_name("fg-helper")
        .with_definition(def)
        .with_depth(1);

    let outcome = host
        .delegate_foreground_with_worktree(
            spec,
            "say done",
            false,
            loom_core::CancellationToken::new(),
            None,
        )
        .await
        .expect("foreground delegation should succeed");
    assert_eq!(
        installed_for.lock().unwrap().as_deref(),
        Some(outcome.child_session_id.as_str())
    );
    assert!(
        !host
            .inner
            .child_task_wakers
            .lock()
            .unwrap()
            .contains_key(&outcome.child_session_id),
        "foreground delegation finishing with 0 active tasks must drop its child_task_wakers entry"
    );
}

#[tokio::test]
async fn cold_resume_tracks_wake_eligibility_and_drops_idle_child_task_waker() {
    use loom_core::{Message, ModelEvent};
    use loom_session::EntryKind;
    use loom_subagent::{ChildSessionMode, ParentChildRecord};
    use loom_tasks::{TaskNotifications, TaskRegistry};
    use std::time::Duration;

    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(sessions_dir(&workspace)));
    let root = store.create().unwrap();
    let child = store.create().unwrap();

    let mut def = SubagentDefinition::named("cold-helper");
    def.description = "cold resumed helper".to_string();
    def.prompt = Some("respond concisely".to_string());

    store
        .append(
            &child.id,
            EntryKind::Custom {
                namespace: Some("subagent".to_string()),
                data: serde_json::json!({
                    "record": "child_metadata",
                    "parent_session_id": root.id,
                    "depth": 1,
                    "worktree": false,
                    "definition_spec": def,
                }),
            },
        )
        .unwrap();

    let link = ParentChildRecord {
        parent_session_id: root.id.clone(),
        child_session_id: child.id.clone(),
        parent_entry_id: None,
        mode: ChildSessionMode::Fresh,
        name: Some("cold-helper".to_string()),
        definition: Some("cold-helper".to_string()),
    };
    store
        .append(
            &root.id,
            EntryKind::Custom {
                namespace: Some("subagent".to_string()),
                data: serde_json::to_value(&link).unwrap(),
            },
        )
        .unwrap();

    let reply = ModelEvent::Message(Message::assistant_text("cold resume done"));
    let provider: Arc<dyn loom_core::ModelProvider> =
        Arc::new(ScriptedProvider::new(vec![vec![reply]]));
    let context = SubagentContext {
        workspace: workspace.clone(),
        store: store.clone(),
        services: None,
        provider,
        provider_name: "openai".to_string(),
        model: "test-model".to_string(),
        params: ModelParams::default(),
        model_info: None,
        config: test_config(),
        session_id: root.id.clone(),
        permission_snapshot: CodingPermissionSnapshot::new(
            PermissionMode::new("bypass"),
            Vec::new(),
            PlanModeState::new(&workspace, &root.id),
        ),
        resources_snapshot: loom_resources::ResourceSnapshotHandle::from_resource_set(Arc::new(
            ResourceSet::default(),
        )),
        skills_config: loom_runtime::SkillsRuntimeConfig::enabled(),
        skill_allowlist: None,
        skill_tool_excluded: false,
        toolkit: Toolkit::new(Vec::new(), Vec::new()),
        hooks: loom_core::HookRegistry::new(),
        middlewares: Vec::new(),
        context_hook: None,
        provider_resolver: None,
        notifications: None,
        budget: None,
        extension_definitions: Vec::new(),
        builtin_tool_names: Default::default(),
        extension_hooks: loom_core::HookRegistry::new(),
        extension_set: None,
        scoped_contributions: None,
        mcp_servers_snapshot: None,
        user_mcp_servers: None,
        parent_prompt_sections: None,
        resolved_rules: Vec::new(),
    };
    let host = SubagentHost::new(context).unwrap();
    let backend = Arc::new(crate::tasks::ShellTaskBackend::new(workspace));
    let notifications = TaskNotifications::new(store);
    let registry = Arc::new(TaskRegistry::new(backend).with_notifications(notifications));
    host.set_task_registry(Some(registry));

    let saw_wake_eligible_on_start = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let saw_clone = Arc::clone(&saw_wake_eligible_on_start);
    let observer_host = host.clone();
    let installed_once = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let installed_clone = Arc::clone(&installed_once);
    host.set_child_lifecycle_observer(Some(Arc::new(move |_parent_id, child_id| {
        if !installed_clone.swap(true, Ordering::SeqCst) {
            if observer_host.is_background_wake_eligible(child_id) {
                saw_clone.store(true, Ordering::SeqCst);
            }
            observer_host.ensure_child_task_waker(child_id);
        }
    })));

    host.cold_resume_child_for_wake(&child.id)
        .expect("cold_resume should register child");
    host.send_message_with_steer(&root.id, &child.id, "continue", false)
        .expect("sending input to cold-resumed child should start it");

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let done = host
            .runtime()
            .child_status(&child.id)
            .is_some_and(|status| status.state != loom_subagent::ChildState::Running);
        if done && host.background_active_count() == 0 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "cold-resumed child did not complete in time"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    assert!(
        saw_wake_eligible_on_start.load(Ordering::SeqCst),
        "cold_resume must mark child wake_eligible on Started"
    );
    assert!(
        !host
            .inner
            .child_task_wakers
            .lock()
            .unwrap()
            .contains_key(&child.id),
        "cold_resume completion with 0 active tasks must drop child_task_wakers entry"
    );
    assert!(
        !host.is_background_wake_eligible(&child.id),
        "dropping idle child_task_waker must clear wake_eligible"
    );
}

#[test]
fn in_flight_task_wake_guards_waker_and_wake_eligibility_until_dropped() {
    use loom_tasks::{TaskNotifications, TaskRegistry};

    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let (host, _root_id, store) = empty_host(&workspace);

    let backend = Arc::new(crate::tasks::ShellTaskBackend::new(workspace));
    let notifications = TaskNotifications::new(store);
    let registry = Arc::new(TaskRegistry::new(backend).with_notifications(notifications));
    host.set_task_registry(Some(registry.clone()));

    let child_id = "child-in-flight-wake";
    host.track_background(child_id);
    host.ensure_child_task_waker(child_id);
    assert!(!registry.has_pending_activity(child_id));

    let guard = host.begin_in_flight_task_wake(child_id);
    assert!(host.has_in_flight_task_wakes(child_id));

    // Concurrent Completed callback must not drop the waker or clear
    // wake_eligible while the wake closure is between take_wake_inputs and
    // queue_agent_input_with_outcome.
    host.remove_child_task_waker_if_no_active_tasks(child_id);
    assert!(
        host.inner
            .child_task_wakers
            .lock()
            .unwrap()
            .contains_key(child_id),
        "waker must stay registered while wake execution is in flight"
    );
    assert!(
        host.is_background_wake_eligible(child_id),
        "wake_eligible must stay set while wake execution is in flight"
    );

    // clear_background must not lose active in-flight wake tracking or panic.
    host.clear_background();
    host.track_background(child_id);
    assert!(host.has_in_flight_task_wakes(child_id));

    drop(guard);
    assert!(!host.has_in_flight_task_wakes(child_id));
    // Still tracked in `background`, so pruning must keep both waker and wake_eligible.
    host.remove_child_task_waker_if_no_active_tasks(child_id);
    assert!(
        host.inner
            .child_task_wakers
            .lock()
            .unwrap()
            .contains_key(child_id),
        "waker must stay registered while child is tracked in background"
    );
    assert!(
        host.is_background_wake_eligible(child_id),
        "wake_eligible must stay set while child is tracked in background"
    );

    host.untrack_background(child_id);
    host.remove_child_task_waker_if_no_active_tasks(child_id);
    assert!(
        !host
            .inner
            .child_task_wakers
            .lock()
            .unwrap()
            .contains_key(child_id),
        "waker must be removed once in-flight wake finishes, child is untracked, and no activity remains"
    );
    assert!(
        !host.is_background_wake_eligible(child_id),
        "wake_eligible must be cleared once waker is removed"
    );
}

#[tokio::test]
async fn prune_idle_child_task_waker_preserves_tracked_and_running_children() {
    use loom_core::{Message, ModelEvent, ModelProvider, ModelRequest, ModelStream};
    use loom_subagent::{ChildSessionMode, ChildSessionSpec};
    use loom_tasks::{TaskNotifications, TaskRegistry};
    use std::time::Duration;

    struct HoldingProvider {
        entered: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
        release: std::sync::Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
    }

    impl ModelProvider for HoldingProvider {
        fn name(&self) -> &str {
            "openai"
        }

        fn stream(&self, _request: ModelRequest) -> ModelStream {
            let entered = self.entered.lock().unwrap().take();
            let release = self.release.lock().unwrap().take();
            Box::pin(futures::stream::once(async move {
                if let Some(tx) = entered {
                    let _ = tx.send(());
                }
                if let Some(rx) = release {
                    let _ = rx.await;
                }
                ModelEvent::Message(Message::assistant_text("done"))
            }))
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(sessions_dir(&workspace)));
    let root = store.create().unwrap();
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    let provider: Arc<dyn ModelProvider> = Arc::new(HoldingProvider {
        entered: std::sync::Mutex::new(Some(entered_tx)),
        release: std::sync::Mutex::new(Some(release_rx)),
    });
    let context = SubagentContext {
        workspace: workspace.clone(),
        store: store.clone(),
        services: None,
        provider,
        provider_name: "openai".to_string(),
        model: "test-model".to_string(),
        params: ModelParams::default(),
        model_info: None,
        config: test_config(),
        session_id: root.id.clone(),
        permission_snapshot: CodingPermissionSnapshot::new(
            PermissionMode::new("bypass"),
            Vec::new(),
            PlanModeState::new(&workspace, &root.id),
        ),
        resources_snapshot: loom_resources::ResourceSnapshotHandle::from_resource_set(Arc::new(
            ResourceSet::default(),
        )),
        skills_config: loom_runtime::SkillsRuntimeConfig::enabled(),
        skill_allowlist: None,
        skill_tool_excluded: false,
        toolkit: Toolkit::new(Vec::new(), Vec::new()),
        hooks: loom_core::HookRegistry::new(),
        middlewares: Vec::new(),
        context_hook: None,
        provider_resolver: None,
        notifications: None,
        budget: None,
        extension_definitions: Vec::new(),
        builtin_tool_names: Default::default(),
        extension_hooks: loom_core::HookRegistry::new(),
        extension_set: None,
        scoped_contributions: None,
        mcp_servers_snapshot: None,
        user_mcp_servers: None,
        parent_prompt_sections: None,
        resolved_rules: Vec::new(),
    };
    let host = SubagentHost::new(context).unwrap();
    let backend = Arc::new(crate::tasks::ShellTaskBackend::new(workspace));
    let notifications = TaskNotifications::new(store);
    let registry = Arc::new(TaskRegistry::new(backend).with_notifications(notifications));
    host.set_task_registry(Some(registry));

    // Part 1: tracked child with no running runtime entry.
    let tracked_id = "tracked-child-no-runtime";
    host.track_background(tracked_id);
    host.ensure_child_task_waker(tracked_id);
    assert!(!host.clear_background_wake_eligible_if_untracked(tracked_id));
    assert!(host.is_background_wake_eligible(tracked_id));
    host.prune_idle_child_task_waker(tracked_id);
    assert!(
        host.inner
            .child_task_wakers
            .lock()
            .unwrap()
            .contains_key(tracked_id),
        "prune_idle_child_task_waker must keep waker while child is tracked"
    );
    assert!(host.is_background_wake_eligible(tracked_id));
    host.untrack_background(tracked_id);
    assert!(host.clear_background_wake_eligible_if_untracked(tracked_id));
    assert!(!host.is_background_wake_eligible(tracked_id));
    host.prune_idle_child_task_waker(tracked_id);
    assert!(
        !host
            .inner
            .child_task_wakers
            .lock()
            .unwrap()
            .contains_key(tracked_id),
        "prune_idle_child_task_waker must drop waker once untracked and idle"
    );

    // Part 2: Running child even if untracked from background tracker.
    let mut def = SubagentDefinition::named("running-helper");
    def.description = "stays running until released".to_string();
    def.prompt = Some("respond concisely".to_string());
    let spec = ChildSessionSpec::new(root.id.clone(), ChildSessionMode::Fresh)
        .with_name("running-helper")
        .with_definition(def)
        .with_depth(1);
    let handle = host
        .delegate_background(spec, "hold", false, None)
        .await
        .unwrap();
    let child_id = handle.child_session_id;
    tokio::time::timeout(Duration::from_secs(5), entered_rx)
        .await
        .expect("child turn should start")
        .unwrap();
    assert_eq!(
        host.runtime().child_status(&child_id).unwrap().state,
        loom_subagent::ChildState::Running
    );

    host.untrack_background(&child_id);
    host.prune_idle_child_task_waker(&child_id);
    assert!(
        host.inner
            .child_task_wakers
            .lock()
            .unwrap()
            .contains_key(&child_id),
        "prune_idle_child_task_waker must keep waker while child state is Running"
    );
    assert!(
        host.is_background_wake_eligible(&child_id),
        "prune_idle_child_task_waker must keep wake_eligible while child state is Running"
    );

    host.track_background(&child_id);
    let _ = release_tx.send(());
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        if host
            .runtime()
            .child_status(&child_id)
            .is_some_and(|s| s.state == loom_subagent::ChildState::Idle)
            && host.background_active_count() == 0
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        !host
            .inner
            .child_task_wakers
            .lock()
            .unwrap()
            .contains_key(&child_id),
        "completed idle child with zero active tasks must have waker removed"
    );
    assert!(!host.is_background_wake_eligible(&child_id));
}
