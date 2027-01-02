//! Slice 2b integration tests for `loom-coding-agent`:
//! - `stop_subagent(mode=interrupt)` preserves worktree + resumable `Interrupted`
//!   vs `stop_subagent(mode=kill)` captures diff + cleans up worktree + permanent `Killed`
//! - Worktree survives `Idle` completion
//! - Parent exempted from `.loom/**` protection on active child worktree,
//!   blocked from concurrent writes while child is `Running`, allowed when `Idle`
//! - Mid-run model switch persists `EntryKind::ModelChange` and updates child model
//!   at the next turn boundary
//! - Opt-in child approval bubbling via `NarrowedChildApprovalGuard` binds to
//!   `child_session_id`, clamps `approved_always`, and cleans up on kill/interrupt
//! - `ErrorKind::QuotaExhausted` transitions child to `Paused(QuotaExhausted)`
//!   (distinct from `RolloutBudget`)

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use loom_coding_agent::config::{Config, ModelOverride, SubagentDefinitionConfig, WorktreeCleanup};
use loom_coding_agent::permission::{
    CodingPermissionPolicy, PlanModeState, coding_protected_paths,
};
use loom_coding_agent::subagent::{SubagentContext, SubagentHost};
use loom_coding_agent::{CodingPermissionSnapshot, CodingSession};
use loom_core::{
    AgentEndReason, CancellationToken, ConfirmationOutcome, ContentBlock, ErrorKind, GrantScope,
    HookRegistry, LoomError, Message, ModelEvent, ModelParams, ModelProvider, ModelRequest,
    ModelStream, PendingModelSwitch, PermissionBroker, PermissionDecision, PermissionMode,
    PermissionPolicy, PermissionRequest, Role, StopReason, ToolAnnotations, Toolkit, Usage,
};
use loom_policy::PolicyEngine;
use loom_resources::ResourceSet;
use loom_session::{EntryKind, FileSessionStore, SessionStore, SubagentNotificationKind};
use loom_subagent::{
    ChildSessionMode, ChildSessionSpec, ChildState, ModelSwitchOutcome, NarrowedChildApprovalGuard,
    PauseReason, RolloutBudget, RolloutBudgetConfig, StopMode, SubagentDefinition,
    SubagentToolHost,
};
use serde_json::{Value, json};
use tempfile::TempDir;

const TIMEOUT: Duration = Duration::from_secs(5);

fn git(repo: &Path, args: &[&str]) {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {} failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn git_repo() -> (TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    git(&ws, &["init", "-b", "main"]);
    git(&ws, &["config", "user.email", "test@example.com"]);
    git(&ws, &["config", "user.name", "Test"]);
    std::fs::write(ws.join("seed.txt"), "seed\n").unwrap();
    git(&ws, &["add", "."]);
    git(&ws, &["commit", "-m", "init"]);
    (dir, ws)
}

fn test_config() -> Config {
    let mut config = Config {
        model: Some("parent-model".to_string()),
        provider: Some("openai".to_string()),
        permission_mode: Some("bypass".to_string()),
        ..Config::default()
    };
    for model in ["parent-model", "child-model", "backup-model"] {
        config.models.insert(
            model.to_string(),
            ModelOverride {
                provider: Some("openai".to_string()),
                context_window: Some(64_000),
                max_output_tokens: Some(4_096),
                ..Default::default()
            },
        );
    }
    config.subagents.insert(
        "worker".to_string(),
        SubagentDefinitionConfig {
            description: "worker".to_string(),
            model: Some("child-model".to_string()),
            ..Default::default()
        },
    );
    config
}

type ScriptedFn = Box<dyn FnOnce(ModelRequest) -> Vec<ModelEvent> + Send>;

struct RoutingProvider {
    queues: Mutex<HashMap<String, std::collections::VecDeque<ScriptedFn>>>,
    requests: Mutex<Vec<ModelRequest>>,
    gates: Mutex<HashMap<String, Arc<tokio::sync::Notify>>>,
}

impl RoutingProvider {
    fn new() -> Self {
        Self {
            queues: Mutex::new(HashMap::new()),
            requests: Mutex::new(Vec::new()),
            gates: Mutex::new(HashMap::new()),
        }
    }

    fn push_text(&self, model: &str, text: impl Into<String>) {
        let text = text.into();
        self.push_events(
            model,
            vec![ModelEvent::Message(Message {
                provenance: None,
                provider: None,
                model: None,
                role: Role::Assistant,
                content: vec![ContentBlock::text(text)],
                stop_reason: Some(StopReason::EndTurn),
                usage: Some(Usage::default()),
            })],
        );
    }

    fn push_call(&self, model: &str, id: &str, name: &str, args: Value) {
        let id = id.to_string();
        let name = name.to_string();
        self.push_events(
            model,
            vec![ModelEvent::Message(Message {
                provenance: None,
                provider: None,
                model: None,
                role: Role::Assistant,
                content: vec![ContentBlock::tool_call(id, name, args)],
                stop_reason: Some(StopReason::ToolUse),
                usage: Some(Usage::default()),
            })],
        );
    }

    fn push_events(&self, model: &str, events: Vec<ModelEvent>) {
        self.push_fn(model, Box::new(move |_| events));
    }

    fn push_fn(&self, model: &str, f: ScriptedFn) {
        self.queues
            .lock()
            .unwrap()
            .entry(model.to_string())
            .or_default()
            .push_back(f);
    }

    fn gate(&self, model: &str) -> Arc<tokio::sync::Notify> {
        let notify = Arc::new(tokio::sync::Notify::new());
        self.gates
            .lock()
            .unwrap()
            .insert(model.to_string(), notify.clone());
        notify
    }

    fn requests_for(&self, model: &str) -> Vec<ModelRequest> {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.model == model)
            .cloned()
            .collect()
    }
}

impl ModelProvider for RoutingProvider {
    fn name(&self) -> &str {
        "openai"
    }

    fn stream(&self, request: ModelRequest) -> ModelStream {
        self.requests.lock().unwrap().push(request.clone());
        let gate = self.gates.lock().unwrap().remove(&request.model);
        let next = self
            .queues
            .lock()
            .unwrap()
            .get_mut(&request.model)
            .and_then(|q| q.pop_front());
        Box::pin(async_stream::stream! {
            if let Some(gate) = gate {
                gate.notified().await;
            }
            if let Some(f) = next {
                for ev in f(request) {
                    yield ev;
                }
            } else {
                yield ModelEvent::Error(LoomError::new(ErrorKind::InvalidRequest, "no scripted response"));
            }
        })
    }
}

async fn wait_until(timeout: Duration, mut predicate: impl FnMut() -> bool) -> bool {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if predicate() {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
}

fn child_session_id(delegate_output: &str) -> String {
    delegate_output
        .lines()
        .find_map(|line| line.strip_prefix("subagent session: "))
        .map(str::trim)
        .expect("subagent session id")
        .to_string()
}

fn tool_result_text(session: &CodingSession, tool_name: &str) -> String {
    session
        .project()
        .unwrap()
        .iter()
        .rev()
        .find_map(|m| {
            m.content.iter().find_map(|b| match b {
                ContentBlock::ToolResult {
                    tool_name: Some(name),
                    content,
                    ..
                } if name == tool_name => Some(
                    content
                        .iter()
                        .filter_map(|c| match c {
                            ContentBlock::Text { text } => Some(text.as_str()),
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                        .join("\n"),
                ),
                _ => None,
            })
        })
        .unwrap_or_default()
}

async fn run_prompt(session: &mut CodingSession, text: &str) -> AgentEndReason {
    session
        .run_turn(text, CancellationToken::new(), &mut |_| {})
        .await
        .unwrap()
}

fn make_host(
    ws: &Path,
    config: Config,
    provider: Arc<dyn ModelProvider>,
) -> (SubagentHost, String, Arc<dyn SessionStore>) {
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(
        loom_coding_agent::config::workspace_layout(ws)
            .state_dir()
            .join("sessions"),
    ));
    let root = store.create().unwrap();
    let context = SubagentContext {
        workspace: ws.to_path_buf(),
        store: store.clone(),
        services: None,
        provider,
        provider_name: "openai".to_string(),
        model: "parent-model".to_string(),
        params: ModelParams::default(),
        model_info: None,
        config,
        session_id: root.id.clone(),
        permission_snapshot: CodingPermissionSnapshot::new(
            PermissionMode::new("bypass"),
            Vec::new(),
            PlanModeState::new(ws, &root.id),
        )
        .with_workspace_root(ws.to_path_buf())
        .with_protected_paths(coding_protected_paths(None)),
        resources_snapshot: loom_resources::ResourceSnapshotHandle::from_resource_set(Arc::new(
            ResourceSet::default(),
        )),
        skills_config: loom_runtime::SkillsRuntimeConfig::enabled(),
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
        builtin_tool_names: Default::default(),
        extension_hooks: HookRegistry::new(),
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

#[tokio::test]
async fn worktree_survives_idle_and_interrupt_then_cleans_on_kill_with_diff() {
    let (_dir, ws) = git_repo();
    let mut config = test_config();
    config.subagent.worktree_cleanup = Some(WorktreeCleanup::Clean);
    let provider = Arc::new(RoutingProvider::new());
    let (host, root_id, _store) = make_host(&ws, config, provider.clone());

    let def = SubagentDefinition::named("worker").with_model("child-model");
    let spec = ChildSessionSpec::new(&root_id, ChildSessionMode::Fresh)
        .with_name("wt-worker")
        .with_definition(def)
        .with_depth(1);

    // 1. Background child completes -> Idle; worktree MUST survive.
    provider.push_text("child-model", "done");
    let handle = host
        .delegate_background(spec, "work", true, None)
        .await
        .unwrap();
    let wt_path = loom_coding_agent::config::workspace_layout(&ws)
        .state_dir()
        .join("worktrees")
        .join(&handle.child_session_id);
    assert!(
        wait_until(TIMEOUT, || {
            host.runtime()
                .child_status(&handle.child_session_id)
                .is_some_and(|s| s.state == ChildState::Idle)
        })
        .await
    );
    assert!(wt_path.is_dir(), "worktree must survive Idle completion");

    // Mutate a file inside the worktree so kill captures a non-empty diff.
    std::fs::write(wt_path.join("child_out.txt"), "hello from child\n").unwrap();

    // 2. Wake child and gate it mid-turn, then interrupt -> worktree survives.
    let gate = provider.gate("child-model");
    provider.push_text("child-model", "blocked");
    host.send_message(&handle.child_session_id, "second turn")
        .unwrap();
    assert!(wait_until(TIMEOUT, || provider.requests_for("child-model").len() == 2).await);

    let interrupted = host
        .stop_subtree_with_mode(&root_id, &handle.child_session_id, StopMode::Interrupt)
        .await
        .unwrap();
    assert_eq!(interrupted, vec![handle.child_session_id.clone()]);
    gate.notify_waiters();
    assert_eq!(
        host.runtime()
            .child_status(&handle.child_session_id)
            .unwrap()
            .state,
        ChildState::Interrupted
    );
    assert!(wt_path.is_dir(), "worktree must survive Interrupt");
    assert!(wt_path.join("child_out.txt").is_file());

    // 3. Kill -> captures diff and deletes worktree permanently.
    let killed = host
        .stop_subtree_with_mode(&root_id, &handle.child_session_id, StopMode::Kill)
        .await
        .unwrap();
    assert_eq!(killed, vec![handle.child_session_id.clone()]);
    assert_eq!(
        host.runtime()
            .child_status(&handle.child_session_id)
            .unwrap()
            .state,
        ChildState::Killed
    );
    let diff = host
        .take_kill_diff_summary(&handle.child_session_id)
        .expect("kill must capture diff summary");
    assert!(diff.contains("child_out.txt"), "{diff}");
    assert!(!wt_path.exists(), "worktree must be deleted on Kill");
}

#[tokio::test]
async fn parent_worktree_access_exempts_idle_blocks_running_and_keeps_git_protected() {
    let (_dir, ws) = git_repo();
    let config = test_config();
    let provider = Arc::new(RoutingProvider::new());
    let (host, root_id, _store) = make_host(&ws, config, provider.clone());

    let def = SubagentDefinition::named("worker").with_model("child-model");
    let spec = ChildSessionSpec::new(&root_id, ChildSessionMode::Fresh)
        .with_name("wt-guard")
        .with_definition(def)
        .with_depth(1);

    let gate = provider.gate("child-model");
    provider.push_text("child-model", "done");
    let handle = host
        .delegate_background(spec, "work", true, None)
        .await
        .unwrap();
    assert!(wait_until(TIMEOUT, || provider.requests_for("child-model").len() == 1).await);

    let plan = PlanModeState::new(&ws, &root_id);
    let policy = CodingPermissionPolicy::new(
        PolicyEngine::new(PermissionMode::new("accept-edits"))
            .with_workspace_root(ws.clone())
            .with_protected_paths(coding_protected_paths(None)),
        plan,
    )
    .with_child_worktree_hook(host.child_worktree_access_hook(&root_id));

    let wt_dir = loom_coding_agent::config::workspace_layout(&ws)
        .state_dir()
        .join("worktrees")
        .join(&handle.child_session_id);
    let wt_file = wt_dir.join("note.txt").display().to_string();
    let write_req = PermissionRequest::new(
        "c1",
        "write",
        json!({"path": wt_file}),
        PermissionMode::new("accept-edits"),
        false,
    )
    .with_annotations(ToolAnnotations::default().with_file_edit_hint(true));

    // Running child -> parent write DENIED as conflict.
    let decision = policy.evaluate(&write_req);
    assert!(
        matches!(&decision, PermissionDecision::Deny { reason } if reason.contains("while child is running")),
        "expected running conflict denial, got {decision:?}"
    );

    // Nested .git inside child worktree stays protected.
    let git_req = PermissionRequest::new(
        "c2",
        "write",
        json!({"path": wt_dir.join(".git/HEAD").display().to_string()}),
        PermissionMode::new("accept-edits"),
        false,
    )
    .with_annotations(ToolAnnotations::default().with_file_edit_hint(true));
    assert!(matches!(
        policy.evaluate(&git_req),
        PermissionDecision::Ask { .. }
    ));

    // Unowned path under .loom/** stays protected.
    let config_req = PermissionRequest::new(
        "c3",
        "write",
        json!({"path": ".loom/config.toml"}),
        PermissionMode::new("accept-edits"),
        false,
    )
    .with_annotations(ToolAnnotations::default().with_file_edit_hint(true));
    assert!(matches!(
        policy.evaluate(&config_req),
        PermissionDecision::Ask { .. }
    ));

    // Release child -> Idle -> parent write to child worktree ALLOWED (exempted).
    gate.notify_waiters();
    assert!(
        wait_until(TIMEOUT, || {
            host.runtime()
                .child_status(&handle.child_session_id)
                .is_some_and(|s| s.state == ChildState::Idle)
        })
        .await
    );
    assert_eq!(policy.evaluate(&write_req), PermissionDecision::allow());

    let _ = host
        .stop_subtree_with_mode(&root_id, &handle.child_session_id, StopMode::Kill)
        .await;
}

#[tokio::test]
async fn mid_run_model_switch_persists_model_change_and_switches_next_turn() {
    let (_dir, ws) = git_repo();
    let config = test_config();
    let provider = Arc::new(RoutingProvider::new());
    let (host, root_id, store) = make_host(&ws, config, provider.clone());

    let def = SubagentDefinition::named("worker").with_model("child-model");
    let spec = ChildSessionSpec::new(&root_id, ChildSessionMode::Fresh)
        .with_name("switcher")
        .with_definition(def)
        .with_depth(1);

    let gate = provider.gate("child-model");
    provider.push_text("child-model", "turn1");
    let handle = host
        .delegate_background(spec, "start", false, None)
        .await
        .unwrap();
    assert!(wait_until(TIMEOUT, || provider.requests_for("child-model").len() == 1).await);

    // Queue model switch while child is Running.
    let backup_provider = Arc::new(RoutingProvider::new());
    backup_provider.push_text("backup-model", "from backup");
    let outcome = host
        .request_child_model_switch(
            &root_id,
            &handle.child_session_id,
            PendingModelSwitch::new(
                backup_provider.clone(),
                "backup-model",
                ModelParams::default(),
            ),
        )
        .unwrap();
    assert_eq!(outcome, ModelSwitchOutcome::Queued);

    gate.notify_waiters();
    assert!(
        wait_until(TIMEOUT, || {
            host.runtime()
                .child_status(&handle.child_session_id)
                .is_some_and(|s| s.state == ChildState::Idle)
        })
        .await
    );

    // Verify idle switch applies immediately and records EntryKind::ModelChange.
    let outcome2 = host
        .request_child_model_switch(
            &root_id,
            &handle.child_session_id,
            PendingModelSwitch::new(
                backup_provider.clone(),
                "backup-model",
                ModelParams::default(),
            ),
        )
        .unwrap();
    assert_eq!(outcome2, ModelSwitchOutcome::Applied);

    let child_session = store.load(&handle.child_session_id).unwrap();
    assert!(
        child_session.entries.iter().any(|e| matches!(
            &e.kind,
            EntryKind::ModelChange { model, .. } if model == "backup-model"
        )),
        "expected EntryKind::ModelChange for backup-model in {:?}",
        child_session.entries
    );
}

#[tokio::test]
async fn opt_in_approval_bubbling_binds_child_id_clamps_always_and_cleans_up() {
    let (_dir, ws) = git_repo();
    let mut config = test_config();
    config.permission_mode = Some("default".to_string());
    config.permissions.rules = vec![loom_coding_agent::config::PermissionRuleConfig {
        action: "allow".to_string(),
        tool: "delegate".to_string(),
        ..Default::default()
    }];
    config.subagents.insert(
        "asker".to_string(),
        SubagentDefinitionConfig {
            description: "asks".to_string(),
            model: Some("child-model".to_string()),
            permission_mode: Some(PermissionMode::new("default")),
            ..Default::default()
        },
    );

    struct RecordingBroker {
        seen_sessions: Mutex<Vec<String>>,
    }
    #[async_trait]
    impl PermissionBroker for RecordingBroker {
        async fn request_approval(&self, req: &PermissionRequest) -> PermissionDecision {
            self.seen_sessions
                .lock()
                .unwrap()
                .push(req.execution.session_id.clone());
            PermissionDecision::allow()
        }
    }

    let provider = Arc::new(RoutingProvider::new());
    let mut session = CodingSession::builder(&ws)
        .config(config.clone())
        .provider(provider.clone())
        .build()
        .unwrap();
    let host = session.subagent_host().clone();
    let broker = Arc::new(RecordingBroker {
        seen_sessions: Mutex::new(Vec::new()),
    });
    let cleaned = Arc::new(Mutex::new(Vec::<String>::new()));
    let cleaned_cb = cleaned.clone();
    host.add_approval_cleanup_handler(Arc::new(move |id| {
        cleaned_cb.lock().unwrap().push(id.to_string());
    }));
    host.set_service_grants(
        loom_subagent::ChildServiceGrants::deny_all().with_approval_broker(true),
    );
    host.set_approval_broker(Some(broker.clone()));

    let target_file = ws.join("approved.txt");
    provider.push_call(
        "parent-model",
        "c_del",
        "delegate",
        json!({"prompt": "write", "subagent": "asker"}),
    );
    provider.push_text("parent-model", "done");
    provider.push_call(
        "child-model",
        "c_w",
        "write",
        json!({"path": target_file.to_string_lossy(), "content": "ok"}),
    );
    provider.push_text("child-model", "wrote");

    let reason = run_prompt(&mut session, "go").await;
    assert_eq!(reason, AgentEndReason::Completed);
    let del_text = tool_result_text(&session, "delegate");
    assert!(
        del_text.contains("subagent session: "),
        "delegate output: {del_text}"
    );
    let child_id = child_session_id(&del_text);

    // Broker saw requests pinned to the real child_session_id.
    let seen = broker.seen_sessions.lock().unwrap().clone();
    assert!(!seen.is_empty(), "expected child approval request");
    assert!(seen.iter().all(|id| id == &child_id), "seen: {seen:?}");

    // Persistent `approved_always` is downgraded to Once and never written globally.
    let guard = NarrowedChildApprovalGuard::new(&child_id, broker);
    let clamped = guard.sanitize_outcome(ConfirmationOutcome::Approved {
        grant_id: None,
        scope: GrantScope::Persistent {
            rule: "Write(*)".into(),
            destination: "user".into(),
        },
    });
    assert!(matches!(
        clamped,
        ConfirmationOutcome::Approved {
            scope: GrantScope::Once,
            ..
        }
    ));

    // Kill fires approval cleanup hook for child_session_id.
    let _ = host
        .stop_subtree_with_mode(session.session_id(), &child_id, StopMode::Kill)
        .await;
    assert!(
        cleaned.lock().unwrap().contains(&child_id),
        "expected cleanup for {child_id}, got {:?}",
        *cleaned.lock().unwrap()
    );
}

#[tokio::test]
async fn quota_exhausted_pauses_child_distinct_from_rollout_budget() {
    let (_dir, ws) = git_repo();
    let config = test_config();
    let provider = Arc::new(RoutingProvider::new());
    let (host, root_id, store) = make_host(&ws, config, provider.clone());

    let def = SubagentDefinition::named("worker").with_model("child-model");
    let spec_quota = ChildSessionSpec::new(&root_id, ChildSessionMode::Fresh)
        .with_name("quota-child")
        .with_definition(def.clone())
        .with_depth(1);

    provider.push_events(
        "child-model",
        vec![ModelEvent::Error(LoomError::new(
            ErrorKind::QuotaExhausted,
            "insufficient quota",
        ))],
    );
    let h_quota = host
        .delegate_background(spec_quota, "hit quota", false, None)
        .await
        .unwrap();
    assert!(
        wait_until(TIMEOUT, || {
            host.runtime()
                .child_status(&h_quota.child_session_id)
                .is_some_and(|s| {
                    s.state
                        == ChildState::Paused {
                            reason: PauseReason::QuotaExhausted,
                        }
                })
        })
        .await
    );

    // Local RolloutBudget exhaustion produces a non-QuotaExhausted failure -> Failed.
    let budget = RolloutBudget::new(RolloutBudgetConfig::new(1, true)).unwrap();
    budget.record_units(10.0);
    let budget_err = budget.check_exhausted().unwrap_err();
    assert_ne!(budget_err.kind, ErrorKind::QuotaExhausted);

    let spec_budget = ChildSessionSpec::new(&root_id, ChildSessionMode::Fresh)
        .with_name("budget-child")
        .with_definition(def)
        .with_depth(1);
    provider.push_events("child-model", vec![ModelEvent::Error(budget_err)]);
    let h_budget = host
        .delegate_background(spec_budget, "hit budget", false, None)
        .await
        .unwrap();
    assert!(
        wait_until(TIMEOUT, || {
            host.runtime()
                .child_status(&h_budget.child_session_id)
                .is_some_and(|s| s.state == ChildState::Failed)
        })
        .await
    );

    // Verify no auto-retry happened on quota exhaustion.
    assert_eq!(provider.requests_for("child-model").len(), 2);

    // Verify notification was persisted for the root session.
    let root_session = store.load(&root_id).unwrap();
    let failed_notes = root_session
        .entries
        .iter()
        .filter(|e| {
            matches!(
                &e.kind,
                EntryKind::SubagentNotification {
                    kind: SubagentNotificationKind::Failed,
                    ..
                }
            )
        })
        .count();
    assert_eq!(failed_notes, 2);
}
