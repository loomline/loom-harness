use super::*;
use loom_core::{
    Agent, AgentInput, CancellationToken, Hook, HookPoint, HookRegistration, HookRegistry, Message,
    ModelEvent, PermissionMode, RequestProjector, Toolkit,
};
use loom_runtime::context::{AnchorState, EpochUsageAnchor};
use loom_session::{EntryKind, SessionStore};
use loom_testing::{MemoryBlobStore, MemorySessionStore, ScriptedProvider};

struct AuditClaimHook;

#[async_trait::async_trait]
impl Hook for AuditClaimHook {
    async fn compact_summary(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        _messages: &[Message],
    ) -> Result<Option<String>, LoomError> {
        Ok(Some("shared-child-summary".to_string()))
    }
}

#[tokio::test]
async fn child_runtime_middlewares_shares_hook_registry_audit_with_child_agent() {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(MemorySessionStore::new());
    let created = store.create().unwrap();
    let child_id = created.id.clone();
    for msg in [
        Message::user("old child turn prompt ".repeat(20)),
        Message::assistant_text("old child turn reply ".repeat(20)),
        Message::user("recent child turn prompt"),
        Message::assistant_text("recent child turn reply"),
    ] {
        store
            .append(&child_id, EntryKind::Message { message: msg })
            .unwrap();
    }
    let provider: Arc<dyn ModelProvider> =
        Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
            Message::assistant_text("child done"),
        )]]));
    let mut config = crate::config::Config {
        model: Some("test-model".to_string()),
        provider: Some("openai".to_string()),
        compaction: Some(crate::config::CompactionSettings {
            reserve_ratio: Some(0.0),
            keep_turns: Some(1),
            keep_recent_tokens: None,
        }),
        ..crate::config::Config::default()
    };
    config.models.insert(
        "test-model".to_string(),
        crate::config::ModelOverride {
            provider: Some("openai".to_string()),
            context_window: Some(64),
            max_output_tokens: Some(32),
            ..Default::default()
        },
    );
    let context = SubagentContext {
        workspace: dir.path().to_path_buf(),
        services: None,
        store: Arc::clone(&store),
        provider: Arc::clone(&provider),
        provider_name: "openai".to_string(),
        model: "test-model".to_string(),
        params: ModelParams::default(),
        config,
        session_id: child_id.clone(),
        permission_snapshot: crate::permission::CodingPermissionSnapshot::new(
            PermissionMode::BYPASS.into(),
            Vec::new(),
            crate::permission::PlanModeState::new(dir.path(), &child_id),
        ),
        resources_snapshot: loom_resources::ResourceSnapshotHandle::from_resource_set(Arc::new(
            loom_resources::ResourceSet::default(),
        )),
        skills_config: loom_runtime::SkillsRuntimeConfig::default(),
        skill_allowlist: None,
        skill_tool_excluded: false,
        toolkit: Toolkit::new(Vec::new(), Vec::new()),
        hooks: HookRegistry::new(),
        middlewares: Vec::new(),
        context_hook: None,
        provider_resolver: None,
        notifications: None,
        budget: None,
        extension_definitions: Vec::new(),
        model_info: None,
        builtin_tool_names: std::collections::HashSet::new(),
        extension_hooks: HookRegistry::new(),
        extension_set: None,
        scoped_contributions: None,
        mcp_servers_snapshot: None,
        user_mcp_servers: None,
        parent_prompt_sections: None,
        resolved_rules: Vec::new(),
    };

    let child_hooks = HookRegistry::new();
    let _sub = child_hooks.register(
        Arc::new(AuditClaimHook),
        HookRegistration::new("shared-child-hook"),
    );
    let (middlewares, _handles) = child_runtime_middlewares(
        &context,
        &child_id,
        None,
        Arc::new(MemoryBlobStore::new()),
        None,
        None,
        child_hooks.clone(),
    );
    let mut builder = Agent::builder(provider, "test-model".to_string())
        .hooks(child_hooks.clone())
        .permission_mode(PermissionMode::BYPASS.into());
    for mw in middlewares {
        builder = builder.middleware(mw);
    }
    let agent = builder.build();
    let initial = store.load(&child_id).unwrap().project().unwrap();
    let (mut stream, _steer) = agent
        .start(
            initial,
            AgentInput::text("trigger child compact"),
            CancellationToken::new(),
        )
        .unwrap();
    while futures::StreamExt::next(&mut stream).await.is_some() {}

    let summary = child_hooks.dispatch_summary();
    assert!(
        summary
            .dispatches_by_point
            .get(HookPoint::TurnStart.as_str())
            .copied()
            .unwrap_or(0)
            >= 1,
        "shared child HookRegistry must observe Agent turn.start: {summary:?}"
    );
    assert!(
        summary
            .dispatches_by_point
            .get(HookPoint::CompactBefore.as_str())
            .copied()
            .unwrap_or(0)
            >= 1,
        "shared child HookRegistry must observe CompactionMiddleware compact.before: {summary:?}"
    );
    assert!(
        summary
            .dispatches_by_point
            .get(HookPoint::CompactSummary.as_str())
            .copied()
            .unwrap_or(0)
            >= 1,
        "shared child HookRegistry must observe CodingCompactionHandler compact.summary: {summary:?}"
    );
    assert!(
        summary
            .dispatches_by_point
            .get(HookPoint::CompactAfter.as_str())
            .copied()
            .unwrap_or(0)
            >= 1,
        "shared child HookRegistry must observe CompactionMiddleware compact.after: {summary:?}"
    );
}

#[tokio::test]
async fn child_model_change_clears_anchor_updates_limits_and_preserves_cache_prefix() {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(MemorySessionStore::new());
    let child_id = store.create().unwrap().id;
    let mut config = crate::config::Config {
        model: Some("big-model".to_string()),
        provider: Some("openai".to_string()),
        prompt_cache: Some(true),
        ..crate::config::Config::default()
    };
    config.models.insert(
        "big-model".to_string(),
        crate::config::ModelOverride {
            provider: Some("openai".to_string()),
            context_window: Some(200_000),
            max_output_tokens: Some(10_000),
            ..Default::default()
        },
    );
    config.models.insert(
        "small-model".to_string(),
        crate::config::ModelOverride {
            provider: Some("openai".to_string()),
            context_window: Some(40_000),
            max_output_tokens: Some(4_000),
            ..Default::default()
        },
    );
    let init_provider: Arc<dyn ModelProvider> = Arc::new(ScriptedProvider::new(vec![]));
    let switch_provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("summary"),
    )]]));
    let context = SubagentContext {
        workspace: dir.path().to_path_buf(),
        services: None,
        store: Arc::clone(&store),
        provider: init_provider,
        provider_name: "openai".to_string(),
        model: "big-model".to_string(),
        params: ModelParams {
            max_tokens: Some(10_000),
            ..Default::default()
        },
        config,
        session_id: "parent-session".to_string(),
        permission_snapshot: crate::permission::CodingPermissionSnapshot::new(
            PermissionMode::BYPASS.into(),
            Vec::new(),
            crate::permission::PlanModeState::new(dir.path(), &child_id),
        ),
        resources_snapshot: loom_resources::ResourceSnapshotHandle::from_resource_set(Arc::new(
            loom_resources::ResourceSet::default(),
        )),
        skills_config: loom_runtime::SkillsRuntimeConfig::default(),
        skill_allowlist: None,
        skill_tool_excluded: false,
        toolkit: Toolkit::new(Vec::new(), Vec::new()),
        hooks: HookRegistry::new(),
        middlewares: Vec::new(),
        context_hook: None,
        provider_resolver: None,
        notifications: None,
        budget: None,
        extension_definitions: Vec::new(),
        model_info: None,
        builtin_tool_names: std::collections::HashSet::new(),
        extension_hooks: HookRegistry::new(),
        extension_set: None,
        scoped_contributions: None,
        mcp_servers_snapshot: None,
        user_mcp_servers: None,
        parent_prompt_sections: None,
        resolved_rules: Vec::new(),
    };

    let (_, handles) = child_runtime_middlewares(
        &context,
        &child_id,
        Some("CHILD_SYSTEM_PREFIX_SENTINEL".to_string()),
        Arc::new(MemoryBlobStore::new()),
        None,
        None,
        HookRegistry::new(),
    );
    let init_compaction = handles.compaction_config.read().unwrap().clone();
    let wiring = child_request_wiring(
        &context,
        &child_id,
        "openai",
        "big-model",
        &context.params,
        &init_compaction,
    );
    let projector = Arc::clone(&wiring.projector);
    projector.set_staged_commit(false);
    handles.set_projector(Arc::clone(&projector));

    let _ = projector
        .project(
            &loom_core::ReadonlyContext::default(),
            &loom_core::ProjectionInput {
                messages: &[Message::user("hi")],
                system_prompt: &loom_core::SystemPrompt::default(),
                tools: &[],
                tool_specs: &[],
                params: &context.params,
                compaction_attempt: 0,
            },
        )
        .unwrap();
    projector.record_epoch_usage_anchor(EpochUsageAnchor {
        epoch_id: projector.context_epoch(),
        prompt_tokens: 15_000,
        anchor_s0_tokens: 0,
        anchor_message_count: 1,
        anchor_s3_tokens: 0,
    });
    assert!(matches!(
        projector.anchor_state_for_pressure(),
        AnchorState::Anchored(_)
    ));

    handles.apply_model_change(
        &child_id,
        "small-model",
        Some("openai"),
        Some((
            switch_provider.clone(),
            ModelParams {
                max_tokens: Some(4_000),
                ..Default::default()
            },
        )),
    );
    // 40_000 - (4_000 + 512) = 35_488; floor(35_488 * 0.85) = 30_164.
    assert_eq!(projector.anchor_state_for_pressure(), AnchorState::Cleared);
    let updated_compaction = handles.compaction_config.read().unwrap().clone();
    assert_eq!(updated_compaction.context_window, 40_000);
    assert_eq!(projector.input_limit_tokens(), Some(35_488));
    assert_eq!(projector.soft_limit_tokens(), Some(30_164));

    let small_params = ModelParams {
        max_tokens: Some(4_000),
        ..Default::default()
    };
    let _ = projector
        .project(
            &loom_core::ReadonlyContext::default(),
            &loom_core::ProjectionInput {
                messages: &[Message::user("after switch")],
                system_prompt: &loom_core::SystemPrompt::default(),
                tools: &[],
                tool_specs: &[],
                params: &small_params,
                compaction_attempt: 0,
            },
        )
        .unwrap();
    let report = projector.last_report().expect("projection report present");
    assert_eq!(report.input_limit, Some(35_488));
    assert_eq!(report.soft_limit, Some(30_164));

    let expected_key = loom_runtime::deterministic_session_cache_key(&child_id);
    let summarizer = handles.summarizer.read().unwrap().clone();
    let _ = summarizer
        .summarize(&[Message::user("summarize me")])
        .await
        .unwrap();
    let reqs = switch_provider.requests();
    assert_eq!(reqs.len(), 1);
    assert_eq!(
        reqs[0].system.as_deref(),
        Some("CHILD_SYSTEM_PREFIX_SENTINEL")
    );
    assert_eq!(
        reqs[0].prompt_cache_key.as_deref(),
        Some(expected_key.as_str())
    );
}

#[test]
fn child_request_wiring_seeds_cache_tracker_from_persisted_child_session() {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(MemorySessionStore::new());
    let child_id = store.create().unwrap().id;
    store
        .append(
            &child_id,
            EntryKind::Message {
                message: Message::user("first child turn"),
            },
        )
        .unwrap();
    loom_session::record_usage(
        store.as_ref(),
        &child_id,
        &loom_core::Usage {
            input_tokens: 10_000,
            output_tokens: 20,
            cache_read_input_tokens: Some(50_000),
            cache_creation_input_tokens: Some(0),
            ..Default::default()
        },
        Some("test-model"),
    )
    .unwrap();

    let context = SubagentContext {
        workspace: dir.path().to_path_buf(),
        services: None,
        store,
        provider: Arc::new(ScriptedProvider::new(vec![])),
        provider_name: "openai".to_string(),
        model: "test-model".to_string(),
        params: ModelParams::default(),
        config: crate::config::Config::default(),
        session_id: "parent-session".to_string(),
        permission_snapshot: crate::permission::CodingPermissionSnapshot::new(
            PermissionMode::BYPASS.into(),
            Vec::new(),
            crate::permission::PlanModeState::new(dir.path(), &child_id),
        ),
        resources_snapshot: loom_resources::ResourceSnapshotHandle::from_resource_set(Arc::new(
            loom_resources::ResourceSet::default(),
        )),
        skills_config: loom_runtime::SkillsRuntimeConfig::default(),
        skill_allowlist: None,
        skill_tool_excluded: false,
        toolkit: Toolkit::new(Vec::new(), Vec::new()),
        hooks: HookRegistry::new(),
        middlewares: Vec::new(),
        context_hook: None,
        provider_resolver: None,
        notifications: None,
        budget: None,
        extension_definitions: Vec::new(),
        model_info: None,
        builtin_tool_names: std::collections::HashSet::new(),
        extension_hooks: HookRegistry::new(),
        extension_set: None,
        scoped_contributions: None,
        mcp_servers_snapshot: None,
        user_mcp_servers: None,
        parent_prompt_sections: None,
        resolved_rules: Vec::new(),
    };

    let wiring = child_request_wiring(
        &context,
        &child_id,
        "openai",
        "test-model",
        &ModelParams::default(),
        &CompactionConfig::new(200_000),
    );
    let tel = wiring.projector.cache_telemetry();
    assert_eq!(tel.prev_prompt_tokens, None);
    assert_eq!(tel.session_cache_read_tokens, 50_000);
    assert_eq!(tel.session_prompt_tokens, 60_000);
}
