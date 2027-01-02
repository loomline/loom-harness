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

use crate::subagent_support::{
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
        scoped_contributions: None,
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

#[tokio::test]
async fn subagent_turn_end_and_before_settle_injected_user_messages_persist_without_stealing_steers()
 {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use async_trait::async_trait;
    use loom_core::{
        ContentBlock, ContextItem, ContextTrust, Hook, LoomError, MessageProvenance, Role,
        TurnControl, TurnEndAction,
    };

    struct ChildBoundaryInjectHook {
        turn_end_calls: AtomicUsize,
        before_settle_calls: AtomicUsize,
    }

    #[async_trait]
    impl Hook for ChildBoundaryInjectHook {
        async fn on_turn_end(
            &self,
            _ctx: &loom_core::ReadonlyContext,
            turn: usize,
            _continuation_active: bool,
        ) -> Result<TurnEndAction, LoomError> {
            if turn == 1 && self.turn_end_calls.fetch_add(1, Ordering::SeqCst) == 0 {
                return Ok(TurnEndAction {
                    items: vec![ContextItem::new(
                        vec![ContentBlock::text("child turn-end note")],
                        MessageProvenance {
                            source: "hook:child_turn_end".to_string(),
                            trust: ContextTrust::Trusted,
                            kind: "turn_end_injection".to_string(),
                        },
                    )],
                    control: TurnControl::Continue,
                    reason: None,
                    entries: Vec::new(),
                });
            }
            Ok(TurnEndAction::default())
        }

        async fn before_settle(
            &self,
            _ctx: &loom_core::ReadonlyContext,
            continuation_active: bool,
        ) -> Result<Option<TurnEndAction>, LoomError> {
            if !continuation_active && self.before_settle_calls.fetch_add(1, Ordering::SeqCst) == 0
            {
                return Ok(Some(TurnEndAction {
                    items: vec![ContextItem::new(
                        vec![ContentBlock::text("child before-settle note")],
                        MessageProvenance {
                            source: "hook:child_before_settle".to_string(),
                            trust: ContextTrust::Trusted,
                            kind: "settle_injection".to_string(),
                        },
                    )],
                    control: TurnControl::ForceContinue,
                    reason: Some("verify child output".to_string()),
                    entries: Vec::new(),
                }));
            }
            Ok(None)
        }
    }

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
    provider.push_text("child-model", "turn 1 reply");
    provider.push_text("child-model", "turn 2 steered reply");
    provider.push_text("child-model", "turn 3 settled reply");
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(sessions_dir(&ws)));
    let parent = store.create().unwrap();
    let mut hooks = HookRegistry::new();
    hooks.add(Arc::new(ChildBoundaryInjectHook {
        turn_end_calls: AtomicUsize::new(0),
        before_settle_calls: AtomicUsize::new(0),
    }));
    let context = make_host_context(
        &ws,
        store.clone(),
        provider.clone() as Arc<dyn ModelProvider>,
        parent.id.clone(),
        config,
        hooks,
    );
    let host = SubagentHost::new(context).unwrap();
    let definition = host.resolve_definition("worker").unwrap();
    let handle = host
        .delegate_background(
            ChildSessionSpec::new(parent.id.clone(), ChildSessionMode::Fresh)
                .with_definition(definition)
                .with_depth(1),
            "child task",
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
    // Queue a steer while turn 1 is active; on_turn_end injects a User message
    // before turn 2 delivers the steer, and before_settle injects after turn 2.
    assert_eq!(
        host.send_message(&child_id, "child queued steer").unwrap(),
        SendMessageOutcome::Sent
    );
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
    assert!(completed, "child run did not complete");

    let child_session = store.load(&child_id).unwrap();
    let user_texts: Vec<String> = child_session
        .project()
        .unwrap()
        .into_iter()
        .filter(|m| m.role == Role::User)
        .map(|m| {
            m.content
                .into_iter()
                .filter_map(|b| match b {
                    ContentBlock::Text { text } => Some(text),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("")
        })
        .collect();
    assert!(
        user_texts.iter().any(|t| t == "child turn-end note"),
        "child on_turn_end injected User message must be persisted: {user_texts:?}"
    );
    assert!(
        user_texts.iter().any(|t| t == "child queued steer"),
        "child queued steer must not be stolen by on_turn_end injection: {user_texts:?}"
    );
    assert!(
        user_texts.iter().any(|t| t == "child before-settle note"),
        "child before_settle injected User message must be persisted: {user_texts:?}"
    );
}
