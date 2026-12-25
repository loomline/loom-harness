mod subagent_support;

use std::sync::Arc;
use std::time::Duration;

use loom_coding_agent::config::Config;
use loom_coding_agent::permission::PlanModeState;
use loom_coding_agent::session::sessions_dir;
use loom_coding_agent::{
    CodingPermissionSnapshot, SendMessageOutcome, SubagentContext, SubagentHost,
};
use loom_core::{HookRegistry, ModelParams, ModelProvider, PermissionMode, Tool, Toolkit};
use loom_resources::ResourceSet;
use loom_session::{FileSessionStore, SessionStore};
use loom_subagent::{ChildSessionMode, ChildSessionSpec, ChildState};

use subagent_support::{
    RoutingProvider, add_child_model_definition, load_entries, status_records, test_config,
    wait_until, worker_definition, workspace,
};

const TIMEOUT: Duration = Duration::from_secs(5);

fn make_host_context(
    workspace: &std::path::Path,
    store: Arc<dyn SessionStore>,
    provider: Arc<dyn ModelProvider>,
    session_id: String,
    config: Config,
    hooks: HookRegistry,
) -> SubagentContext {
    SubagentContext {
        workspace: workspace.to_path_buf(),
        store,
        services: None,
        provider,
        provider_name: "openai".to_string(),
        model: "test-model".to_string(),
        params: ModelParams::default(),
        config,
        session_id,
        permission_snapshot: CodingPermissionSnapshot::new(
            PermissionMode::new("bypass"),
            Vec::new(),
            PlanModeState::new(workspace, "parent"),
        ),
        resources_snapshot: loom_resources::ResourceSnapshotHandle::from_resource_set(Arc::new(
            ResourceSet::default(),
        )),
        skills_config: loom_runtime::SkillsRuntimeConfig::enabled(),
        skill_allowlist: None,
        skill_tool_excluded: false,
        toolkit: Toolkit::new(
            vec![Arc::new(loom_coding_agent::tools::ReadTool::new(
                workspace.to_path_buf(),
            )) as Arc<dyn Tool>],
            Vec::new(),
        ),
        hooks,
        middlewares: Vec::new(),
        context_hook: None,
        provider_resolver: None,
        notifications: None,
        budget: None,
        extension_definitions: Vec::new(),
        model_info: None,
        builtin_tool_names: Default::default(),
        extension_hooks: loom_core::HookRegistry::new(),
        extension_set: None,
        mcp_servers_snapshot: None,
        user_mcp_servers: None,
        parent_prompt_sections: None,
        resolved_rules: Vec::new(),
    }
}

#[tokio::test]
async fn send_message_reports_runtime_steer_and_resume_outcomes() {
    let (_dir, ws) = workspace();
    let mut config = test_config();
    config.subagent.max_depth = Some(3);
    add_child_model_definition(
        &mut config,
        "worker",
        "child-model",
        worker_definition("child-model"),
    );
    let provider = Arc::new(RoutingProvider::new());
    provider.gate_next("child-model");
    provider.push_text("child-model", "first answer");
    provider.push_text("child-model", "steered answer");
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(sessions_dir(&ws)));
    let parent = store.create().unwrap();
    let context = make_host_context(
        &ws,
        store.clone(),
        provider.clone() as Arc<dyn ModelProvider>,
        parent.id.clone(),
        config,
        HookRegistry::new(),
    );
    let host = SubagentHost::new(context).unwrap();
    let definition = host.resolve_definition("worker").unwrap();
    let handle = host
        .delegate_background(
            ChildSessionSpec::new(parent.id.clone(), ChildSessionMode::Fresh)
                .with_definition(definition)
                .with_depth(1),
            "task",
            false,
            None,
        )
        .await
        .unwrap();
    let child_id = handle.child_session_id;
    assert!(
        wait_until(TIMEOUT, || provider.request_count("child-model") == 1).await,
        "background child did not start"
    );
    assert_eq!(
        host.runtime().child_status(&child_id).unwrap().state,
        ChildState::Running
    );

    let outcome = host.send_message(&child_id, "steer").unwrap();
    assert_eq!(outcome, SendMessageOutcome::Sent);

    provider.release_gate("child-model");
    let completed = wait_until(TIMEOUT, || {
        status_records(&load_entries(&store, &parent.id))
            .iter()
            .any(|record| {
                record["status"] == "completed"
                    && record["child_session_id"].as_str() == Some(child_id.as_str())
            })
    })
    .await;
    assert!(completed, "steered child run did not complete");

    provider.push_text("child-model", "resumed answer");
    let outcome = host.send_message(&child_id, "resume").unwrap();
    assert_eq!(outcome, SendMessageOutcome::Resumed);
    let completed_twice = wait_until(TIMEOUT, || {
        status_records(&load_entries(&store, &parent.id))
            .iter()
            .filter(|record| {
                record["status"] == "completed"
                    && record["child_session_id"].as_str() == Some(child_id.as_str())
            })
            .count()
            >= 2
    })
    .await;
    assert!(completed_twice, "resumed child run did not complete");
    assert_eq!(provider.request_count("child-model"), 3);
}
