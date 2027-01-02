use std::collections::HashSet;

use super::context::weak_middlewares_from;
use super::*;
use crate::permission::CodingPermissionSnapshot;
use crate::subagent::SubagentContext;

struct StateHoldingMiddleware {
    _state: CodingHostState,
}

impl Middleware for StateHoldingMiddleware {}

#[test]
fn weak_middlewares_do_not_form_arc_cycle_with_coding_host_state() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let config = Config::default();
    let runtime_config = config.runtime_config();
    let catalog = crate::config::build_catalog(&config);
    let resolved = ResolvedModel {
        model: "test-model".to_string(),
        provider: "openai".to_string(),
        base_url: None,
        params: loom_core::ModelParams::default(),
        info: crate::config::fallback_model_info("test-model", "openai"),
    };
    let services = SessionServices::new(&workspace, crate::session::SessionOptions::default());
    let store = services.session_store();
    let session_id = store.create().unwrap().id;
    let plan = PlanModeState::new(&workspace, &session_id);
    let notifications = SubagentNotifications::new(store.clone());
    let subagent = SubagentHost::new(SubagentContext {
        workspace: workspace.clone(),
        services: None,
        store: store.clone(),
        provider: deferred_provider(),
        provider_name: "openai".to_string(),
        model: "test-model".to_string(),
        params: loom_core::ModelParams::default(),
        config: config.clone(),
        session_id: session_id.clone(),
        permission_snapshot: CodingPermissionSnapshot::new(
            PermissionMode::new(PermissionMode::DEFAULT),
            Vec::new(),
            plan.clone(),
        )
        .with_workspace_root(workspace.clone()),
        resources_snapshot: loom_resources::ResourceSnapshotHandle::from_resource_set(Arc::new(
            loom_resources::ResourceSet::default(),
        )),
        skills_config: loom_runtime::SkillsRuntimeConfig::enabled(),
        skill_allowlist: None,
        skill_tool_excluded: false,
        toolkit: loom_core::Toolkit::new(Vec::new(), Vec::new()),
        hooks: HookRegistry::new(),
        middlewares: Vec::new(),
        context_hook: None,
        provider_resolver: None,
        notifications: Some(notifications.clone()),
        budget: None,
        extension_definitions: Vec::new(),
        model_info: Some(resolved.info.clone()),
        builtin_tool_names: HashSet::new(),
        extension_hooks: HookRegistry::new(),
        extension_set: None,
        scoped_contributions: None,
        mcp_servers_snapshot: None,
        user_mcp_servers: None,
        parent_prompt_sections: None,
        resolved_rules: Vec::new(),
    })
    .unwrap();
    let state = CodingHostState::new(CodingHostStateInit {
        workspace: workspace.clone(),
        config,
        runtime_config,
        catalog,
        resolved: resolved.clone(),
        provider: None,
        provider_override: None,
        services,
        store,
        session_id,
        plan,
        budget: None,
        notifications,
        subagent,
        task_registry: Arc::new(loom_tasks::TaskRegistry::new(Arc::new(
            crate::tasks::ShellTaskBackend::new(&workspace),
        ))),
        execution_backends: Arc::new(Mutex::new(
            crate::host::contributors::ExecutionBackends::default(),
        )),
        pending_approval_rules: Arc::new(Mutex::new(Vec::new())),
        user_input_slot: UserInputSlot::default(),
        user_config_path: workspace.join("config.toml"),
        bundled_goal: false,
        package_subagents: Vec::new(),
        package_diagnostics: Vec::new(),
        permission_mode: PermissionMode::new(PermissionMode::DEFAULT),
        permission_rules: Vec::new(),
        media_capabilities: resolved.info.effective_capabilities().clone(),
    });
    let state_weak = Arc::downgrade(&state.inner);
    let middleware: Arc<dyn Middleware> = Arc::new(StateHoldingMiddleware {
        _state: state.clone(),
    });
    let mw_weak = Arc::downgrade(&middleware);
    let middlewares = vec![middleware];
    *state.inner.middlewares.lock().unwrap() = weak_middlewares_from(&middlewares);

    assert_eq!(state.middleware_registry().len(), 1);
    drop(middlewares);
    assert!(mw_weak.upgrade().is_none());
    assert!(state.middleware_registry().is_empty());
    drop(state);
    assert!(state_weak.upgrade().is_none());
}
