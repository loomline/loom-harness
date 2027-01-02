use crate::subagent_support;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use async_trait::async_trait;
use loom_coding_agent::config::{Config, ModelOverride, SubagentSettings, WorktreeCleanup};
use loom_coding_agent::permission::PlanModeState;
use loom_coding_agent::session::CodingSession;
use loom_coding_agent::{CodingPermissionSnapshot, SubagentContext, SubagentHost};
use loom_core::{
    AgentEndReason, CancellationToken, ContentBlock, ErrorKind, HookRegistry, LoomError, Message,
    ModelEvent, ModelParams, ModelProvider, PermissionMode, Role, StopReason, Toolkit, Usage,
};
use loom_resources::ResourceSet;
use loom_session::{
    EntryId, EntryKind, FileSessionStore, Session, SessionEntry, SessionStore, SessionSummary,
    SubagentNotificationKind,
};
use loom_subagent::{
    ChildAgentRunner, ChildRunResult, ChildRunSpec, ChildSessionHandle, ChildSessionLauncher,
    ChildSessionMode, ChildSessionSpec, SubagentProgress,
};
use loom_testing::ScriptedProvider;
use serde_json::{Value, json};
use tempfile::tempdir;

fn test_config() -> Config {
    let mut config = Config {
        model: Some("test-model".to_string()),
        provider: Some("openai".to_string()),
        permission_mode: Some("bypass".to_string()),
        ..Config::default()
    };
    config.models.insert(
        "test-model".to_string(),
        ModelOverride {
            provider: Some("openai".to_string()),
            context_window: None,
            max_output_tokens: None,
            ..Default::default()
        },
    );
    config
}

fn assistant_text(text: &str) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(Message::assistant_text(text))]
}

fn assistant_calls(calls: Vec<(&str, &str, Value)>) -> Vec<ModelEvent> {
    let content = calls
        .into_iter()
        .map(|(id, name, arguments)| ContentBlock::tool_call(id, name, arguments))
        .collect();
    vec![ModelEvent::Message(Message {
        provenance: None,
        provider: None,
        model: None,
        role: Role::Assistant,
        content,
        stop_reason: Some(StopReason::ToolUse),
        usage: Some(Usage::default()),
    })]
}

fn delegate_results(session: &CodingSession) -> Vec<(String, bool)> {
    let projected = session.project().unwrap();
    let mut results = Vec::new();
    for message in projected
        .iter()
        .filter(|message| message.role == Role::Tool)
    {
        for block in &message.content {
            if let ContentBlock::ToolResult {
                tool_name,
                content,
                is_error,
                ..
            } = block
                && tool_name.as_deref() == Some("delegate")
            {
                let text = content
                    .iter()
                    .filter_map(|block| match block {
                        ContentBlock::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                results.push((text, *is_error));
            }
        }
    }
    results
}

fn child_session_id(result_text: &str) -> String {
    result_text
        .lines()
        .find_map(|line| line.strip_prefix("subagent session: "))
        .expect("delegate result names the child session")
        .trim()
        .to_string()
}

fn git(workspace: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(workspace)
        .args(args)
        .output()
        .expect("git runs");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn git_repo() -> (tempfile::TempDir, PathBuf) {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("repo");
    std::fs::create_dir_all(&workspace).unwrap();
    git(&workspace, &["init", "-q"]);
    git(&workspace, &["config", "user.email", "test@example.com"]);
    git(&workspace, &["config", "user.name", "Test User"]);
    std::fs::write(workspace.join("README.txt"), "seed").unwrap();
    git(&workspace, &["add", "README.txt"]);
    git(&workspace, &["commit", "-q", "-m", "init"]);
    (dir, workspace)
}

fn worktree_entries(workspace: &Path) -> Vec<PathBuf> {
    let root = loom_coding_agent::config::workspace_layout(workspace)
        .state_dir()
        .join("worktrees");
    let mut paths = Vec::new();
    if let Ok(entries) = std::fs::read_dir(root) {
        for entry in entries.flatten() {
            if entry.file_type().unwrap().is_dir() {
                paths.push(entry.path());
            }
        }
    }
    paths
}

fn runtime_worktree_registered(workspace: &Path, child_id: &str) -> bool {
    let output = Command::new("git")
        .arg("-C")
        .arg(workspace)
        .args(["worktree", "list", "--porcelain"])
        .output()
        .expect("git runs");
    String::from_utf8_lossy(&output.stdout).contains(child_id)
}

async fn run(session: &mut CodingSession, input: &str) -> AgentEndReason {
    session
        .run_turn(input, CancellationToken::new(), &mut |_| {})
        .await
        .unwrap()
}

#[test]
fn worktree_cleanup_config_parses_merges_and_resolves() {
    let parsed: Config = toml::from_str(
        r#"
[subagent]
worktree_cleanup = "clean_on_success"
"#,
    )
    .unwrap();
    assert_eq!(
        parsed.subagent.worktree_cleanup,
        Some(WorktreeCleanup::CleanOnSuccess)
    );
    assert_eq!(
        parsed.subagent.resolved_worktree_cleanup(),
        WorktreeCleanup::CleanOnSuccess
    );
    assert_eq!(
        SubagentSettings::default().resolved_worktree_cleanup(),
        WorktreeCleanup::Keep
    );
    let clean: Config = toml::from_str(
        r#"
[subagent]
worktree_cleanup = "clean"
"#,
    )
    .unwrap();
    assert_eq!(
        clean.subagent.resolved_worktree_cleanup(),
        WorktreeCleanup::Clean
    );
    let keep: Config = toml::from_str(
        r#"
[subagent]
worktree_cleanup = "keep"
"#,
    )
    .unwrap();
    assert_eq!(
        keep.subagent.resolved_worktree_cleanup(),
        WorktreeCleanup::Keep
    );
    assert!(toml::from_str::<Config>("[subagent]\nworktree_cleanup = \"nope\"\n").is_err());

    let base = Config {
        trust_project: true,
        subagent: SubagentSettings {
            max_concurrent: Some(2),
            max_turns: Some(5),
            max_depth: None,
            timeout_ms: None,
            worktree_cleanup: Some(WorktreeCleanup::Clean),
            child_session_cleanup: None,
            default_background: None,
            max_background_children: None,
            budget: None,
        },
        ..Config::default()
    };
    let overlay = Config {
        subagent: SubagentSettings {
            max_concurrent: Some(1),
            max_turns: None,
            max_depth: None,
            timeout_ms: None,
            worktree_cleanup: None,
            child_session_cleanup: None,
            default_background: None,
            max_background_children: None,
            budget: None,
        },
        ..Config::default()
    };
    let merged = base.merged_with(&overlay);
    assert_eq!(merged.subagent.max_concurrent, Some(1));
    assert_eq!(merged.subagent.max_turns, Some(5));
    assert_eq!(
        merged.subagent.worktree_cleanup,
        Some(WorktreeCleanup::Clean)
    );
    let override_cleanup = Config {
        subagent: SubagentSettings {
            worktree_cleanup: Some(WorktreeCleanup::CleanOnSuccess),
            default_background: None,
            ..SubagentSettings::default()
        },
        ..Config::default()
    };
    assert_eq!(
        base.merged_with(&override_cleanup)
            .subagent
            .worktree_cleanup,
        Some(WorktreeCleanup::CleanOnSuccess)
    );
}

#[tokio::test]
async fn failed_worktree_creation_leaves_no_child_session_or_metadata() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("not-a-repo");
    std::fs::create_dir_all(&workspace).unwrap();
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_calls(vec![(
            "call_delegate",
            "delegate",
            json!({"prompt": "write", "worktree": true, "subagent": "general-purpose"}),
        )]),
        assistant_text("parent done"),
    ]));
    let mut session = CodingSession::builder(&workspace)
        .config(test_config())
        .provider(provider)
        .build()
        .unwrap();

    assert_eq!(
        run(&mut session, "delegate in worktree").await,
        AgentEndReason::Completed
    );
    let results = delegate_results(&session);
    assert_eq!(results.len(), 1);
    assert!(results[0].1, "{}", results[0].0);
    assert!(
        results[0].0.contains("delegation failed:"),
        "{}",
        results[0].0
    );
    assert_eq!(
        session.sessions().unwrap().len(),
        1,
        "failed worktree creation must not leave an orphan child session"
    );
    assert!(
        worktree_entries(&workspace).is_empty(),
        "no worktree should exist after failed creation"
    );
}

#[tokio::test]
async fn worktree_diff_summary_does_not_mutate_real_index() {
    let (_dir, workspace) = git_repo();
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_calls(vec![(
            "call_delegate",
            "delegate",
            json!({"prompt": "write", "worktree": true, "subagent": "general-purpose"}),
        )]),
        assistant_calls(vec![(
            "call_write",
            "write",
            json!({"path": "new.txt", "content": "hi"}),
        )]),
        assistant_text("wrote"),
        assistant_text("done"),
    ]));
    let mut session = CodingSession::builder(&workspace)
        .config(test_config())
        .provider(provider)
        .build()
        .unwrap();

    assert_eq!(
        run(&mut session, "delegate in worktree").await,
        AgentEndReason::Completed
    );
    let results = delegate_results(&session);
    assert_eq!(results.len(), 1);
    assert!(!results[0].1, "{}", results[0].0);
    let child_id = child_session_id(&results[0].0);
    let worktree = loom_coding_agent::config::workspace_layout(&workspace)
        .state_dir()
        .join("worktrees")
        .join(&child_id);
    assert!(worktree.exists(), "worktree must survive Idle");
    let status = git(&worktree, &["status", "--porcelain"]);
    assert_eq!(status, "?? new.txt\n", "{status}");
    let staged = git(&worktree, &["diff", "--cached", "--name-only"]);
    assert!(staged.trim().is_empty(), "real index was mutated: {staged}");
    session
        .subagent_host()
        .runtime()
        .stop_subtree_with_mode(&child_id, loom_subagent::StopMode::Kill)
        .unwrap();
    let diff = session
        .subagent_host()
        .take_kill_diff_summary(&child_id)
        .expect("kill captures diff summary");
    assert!(diff.contains("new.txt"), "{diff}");
    assert!(!worktree.exists());
}

#[tokio::test]
async fn clean_on_success_removes_worktree_and_keeps_diff_summary() {
    let (_dir, workspace) = git_repo();
    let mut config = test_config();
    config.subagent.worktree_cleanup = Some(WorktreeCleanup::CleanOnSuccess);
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_calls(vec![(
            "call_delegate",
            "delegate",
            json!({"prompt": "write", "worktree": true, "subagent": "general-purpose"}),
        )]),
        assistant_calls(vec![(
            "call_write",
            "write",
            json!({"path": "new.txt", "content": "hi"}),
        )]),
        assistant_text("wrote"),
        assistant_text("done"),
    ]));
    let mut session = CodingSession::builder(&workspace)
        .config(config)
        .provider(provider)
        .build()
        .unwrap();

    assert_eq!(
        run(&mut session, "delegate in worktree").await,
        AgentEndReason::Completed
    );
    let results = delegate_results(&session);
    assert_eq!(results.len(), 1);
    assert!(!results[0].1, "{}", results[0].0);
    assert!(results[0].0.contains("wrote"), "{}", results[0].0);
    let child_id = child_session_id(&results[0].0);
    let worktree = loom_coding_agent::config::workspace_layout(&workspace)
        .state_dir()
        .join("worktrees")
        .join(&child_id);
    assert!(worktree.is_dir(), "worktree survives Idle");
    assert!(runtime_worktree_registered(&workspace, &child_id));
    session
        .subagent_host()
        .runtime()
        .stop_subtree_with_mode(&child_id, loom_subagent::StopMode::Kill)
        .unwrap();
    let diff = session
        .subagent_host()
        .take_kill_diff_summary(&child_id)
        .expect("kill captures diff summary");
    assert!(diff.contains("new.txt"), "{diff}");
    assert!(!worktree.exists(), "{}", worktree.display());
    assert!(!runtime_worktree_registered(&workspace, &child_id));
}

#[tokio::test]
async fn clean_on_success_keeps_worktree_on_child_failure() {
    let (_dir, workspace) = git_repo();
    let mut config = test_config();
    config.subagent.worktree_cleanup = Some(WorktreeCleanup::CleanOnSuccess);
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_calls(vec![(
            "call_delegate",
            "delegate",
            json!({"prompt": "fail", "worktree": true, "subagent": "general-purpose"}),
        )]),
        vec![ModelEvent::Error(LoomError::new(
            ErrorKind::InvalidRequest,
            "child boom",
        ))],
        assistant_text("recovered"),
    ]));
    let mut session = CodingSession::builder(&workspace)
        .config(config)
        .provider(provider)
        .build()
        .unwrap();

    assert_eq!(
        run(&mut session, "delegate failing work").await,
        AgentEndReason::Completed
    );
    let results = delegate_results(&session);
    assert_eq!(results.len(), 1);
    assert!(results[0].1, "{}", results[0].0);
    // Slice 2: worktrees survive resumable error states until Kill.
    let kept = worktree_entries(&workspace);
    assert_eq!(kept.len(), 1, "{kept:?}");
    let child_id = kept[0].file_name().unwrap().to_str().unwrap().to_string();
    session
        .subagent_host()
        .runtime()
        .stop_subtree_with_mode(&child_id, loom_subagent::StopMode::Kill)
        .unwrap();
    assert!(
        worktree_entries(&workspace).is_empty(),
        "{:?}",
        worktree_entries(&workspace)
    );
}

fn background_timeout_config(cleanup: WorktreeCleanup) -> Config {
    let mut config = test_config();
    subagent_support::add_child_model_definition(
        &mut config,
        "worker",
        "child-model",
        subagent_support::worker_definition("child-model"),
    );
    config.subagent.timeout_ms = Some(250);
    config.subagent.worktree_cleanup = Some(cleanup);
    config
}

async fn background_timeout_outcome(
    cleanup: WorktreeCleanup,
) -> (tempfile::TempDir, PathBuf, String, String, CodingSession) {
    let (dir, workspace) = git_repo();
    let provider = Arc::new(subagent_support::RoutingProvider::new());
    provider.push(
        "test-model",
        subagent_support::tool_call(
            "call_bg",
            "delegate",
            json!({
                "prompt": "slow",
                "subagent": "worker",
                "worktree": true,
                "run_in_background": true
            }),
        ),
    );
    provider.push_text("test-model", "parent done");
    let dropped = provider.pending_forever("child-model");
    let mut session = CodingSession::builder(&workspace)
        .config(background_timeout_config(cleanup))
        .provider(provider.clone() as Arc<dyn ModelProvider>)
        .build()
        .unwrap();
    assert_eq!(run(&mut session, "start").await, AgentEndReason::Completed);
    let results = delegate_results(&session);
    assert_eq!(results.len(), 1, "{results:?}");
    let child_id = child_session_id(&results[0].0);
    let notification = subagent_support::wait_for_notification(
        &session.store(),
        session.session_id(),
        SubagentNotificationKind::Failed,
        Duration::from_secs(5),
    )
    .await;
    let text = match notification {
        EntryKind::SubagentNotification { text, .. } => text,
        other => panic!("expected notification, got {other:?}"),
    };
    let dropped =
        subagent_support::wait_until(Duration::from_secs(5), || dropped.load(Ordering::SeqCst))
            .await;
    assert!(dropped, "timed-out child stream was not dropped");
    (dir, workspace, child_id, text, session)
}

#[tokio::test]
async fn background_timeout_removes_worktree_when_cleanup_is_clean() {
    let (_dir, workspace, child_id, text, session) =
        background_timeout_outcome(WorktreeCleanup::Clean).await;
    assert!(text.contains("timed out"), "{text}");
    let worktree = loom_coding_agent::config::workspace_layout(&workspace)
        .state_dir()
        .join("worktrees")
        .join(&child_id);
    assert!(worktree.is_dir(), "worktree survives TimedOut until Kill");
    session
        .subagent_host()
        .runtime()
        .stop_subtree_with_mode(&child_id, loom_subagent::StopMode::Kill)
        .unwrap();
    let diff = session
        .subagent_host()
        .take_kill_diff_summary(&child_id)
        .expect("kill captures diff");
    assert!(diff.contains("worktree:"), "{diff}");
    assert!(!worktree.exists(), "{}", worktree.display());
    assert!(!runtime_worktree_registered(&workspace, &child_id));
}

#[tokio::test]
async fn background_timeout_keeps_worktree_when_cleanup_is_clean_on_success() {
    let (_dir, workspace, child_id, text, _session) =
        background_timeout_outcome(WorktreeCleanup::CleanOnSuccess).await;
    assert!(text.contains("timed out"), "{text}");
    let worktree = loom_coding_agent::config::workspace_layout(&workspace)
        .state_dir()
        .join("worktrees")
        .join(&child_id);
    assert!(worktree.is_dir(), "{}", worktree.display());
    assert!(runtime_worktree_registered(&workspace, &child_id));
}

#[tokio::test]
async fn foreground_timeout_removes_worktree_when_cleanup_is_clean() {
    let (_dir, workspace) = git_repo();
    let provider = Arc::new(subagent_support::RoutingProvider::new());
    provider.push(
        "test-model",
        subagent_support::tool_call(
            "call_fg",
            "delegate",
            json!({"prompt": "slow", "subagent": "worker", "worktree": true}),
        ),
    );
    provider.push_text("test-model", "parent done");
    let dropped = provider.pending_forever("child-model");
    let mut session = CodingSession::builder(&workspace)
        .config(background_timeout_config(WorktreeCleanup::Clean))
        .provider(provider.clone() as Arc<dyn ModelProvider>)
        .build()
        .unwrap();
    assert_eq!(run(&mut session, "start").await, AgentEndReason::Completed);
    let results = delegate_results(&session);
    assert_eq!(results.len(), 1, "{results:?}");
    assert!(results[0].1, "{}", results[0].0);
    assert!(results[0].0.contains("timed out"), "{}", results[0].0);
    let dropped =
        subagent_support::wait_until(Duration::from_secs(5), || dropped.load(Ordering::SeqCst))
            .await;
    assert!(dropped, "timed-out child stream was not dropped");
    let entries = worktree_entries(&workspace);
    assert_eq!(entries.len(), 1, "worktree survives TimedOut until Kill");
    let child_id = entries[0]
        .file_name()
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    session
        .subagent_host()
        .runtime()
        .stop_subtree_with_mode(&child_id, loom_subagent::StopMode::Kill)
        .unwrap();
    assert!(worktree_entries(&workspace).is_empty());
    let registrations = git(&workspace, &["worktree", "list", "--porcelain"])
        .lines()
        .filter(|line| line.starts_with("worktree "))
        .count();
    assert_eq!(registrations, 1, "child worktree registration must be gone");
}

struct FailChildRunAppendStore {
    inner: FileSessionStore,
}

impl SessionStore for FailChildRunAppendStore {
    fn create(&self) -> Result<Session, LoomError> {
        self.inner.create()
    }

    fn load(&self, id: &str) -> Result<Session, LoomError> {
        self.inner.load(id)
    }

    fn list(&self) -> Result<Vec<SessionSummary>, LoomError> {
        self.inner.list()
    }

    fn append(&self, id: &str, kind: EntryKind) -> Result<SessionEntry, LoomError> {
        if matches!(kind, EntryKind::ModelChange { .. }) {
            return Err(LoomError::session("injected child run append failure"));
        }
        self.inner.append(id, kind)
    }

    fn append_from(
        &self,
        id: &str,
        parent_id: &EntryId,
        kind: EntryKind,
    ) -> Result<SessionEntry, LoomError> {
        self.inner.append_from(id, parent_id, kind)
    }

    fn set_leaf(&self, id: &str, leaf: &EntryId) -> Result<(), LoomError> {
        self.inner.set_leaf(id, leaf)
    }

    fn fork(&self, id: &str, entry_id: &EntryId) -> Result<Session, LoomError> {
        self.inner.fork(id, entry_id)
    }

    fn delete(&self, id: &str) -> Result<(), LoomError> {
        self.inner.delete(id)
    }
}

fn fail_child_run_store(dir: &Path) -> (Arc<dyn SessionStore>, String) {
    let inner = FileSessionStore::new(dir.join("sessions"));
    let root = inner.create().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FailChildRunAppendStore { inner });
    (store, root.id)
}

fn host_context(
    workspace: &Path,
    store: Arc<dyn SessionStore>,
    parent_id: &str,
    config: Config,
) -> SubagentContext {
    let provider: Arc<dyn ModelProvider> = Arc::new(ScriptedProvider::new(vec![]));
    SubagentContext {
        workspace: workspace.to_path_buf(),
        store,
        services: None,
        provider,
        provider_name: "openai".to_string(),
        model: "test-model".to_string(),
        params: ModelParams::default(),
        config,
        session_id: parent_id.to_string(),
        permission_snapshot: CodingPermissionSnapshot::new(
            PermissionMode::new("bypass"),
            Vec::new(),
            PlanModeState::new(workspace, parent_id),
        ),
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

struct HostWorktreeLauncher {
    host: SubagentHost,
}

#[async_trait]
impl ChildSessionLauncher for HostWorktreeLauncher {
    async fn spawn_child(&self, spec: ChildSessionSpec) -> Result<ChildSessionHandle, LoomError> {
        self.host.spawn_child_with_worktree(spec, true).await
    }
}

struct HostWorktreeRunner {
    host: SubagentHost,
}

#[async_trait]
impl ChildAgentRunner for HostWorktreeRunner {
    async fn run_child(
        &self,
        spec: ChildRunSpec,
        cancel: CancellationToken,
        progress: Option<SubagentProgress>,
    ) -> Result<ChildRunResult, LoomError> {
        self.host
            .run_child_with_worktree(&spec, true, cancel, progress)
            .await
    }
}

#[tokio::test]
async fn background_store_error_finalizes_worktree_and_notifies() {
    for (cleanup, keep) in [
        (WorktreeCleanup::Clean, false),
        (WorktreeCleanup::CleanOnSuccess, true),
    ] {
        let (dir, workspace) = git_repo();
        let (store, parent_id) = fail_child_run_store(dir.path());
        let mut config = test_config();
        config.subagent.worktree_cleanup = Some(cleanup);
        config.subagent.max_depth = Some(2);
        let host =
            SubagentHost::new(host_context(&workspace, store.clone(), &parent_id, config)).unwrap();
        let definition = host.resolve_definition("general-purpose").unwrap();
        let spec = ChildSessionSpec::new(parent_id.clone(), ChildSessionMode::Fresh)
            .with_definition(definition)
            .with_depth(1);
        let handle = host
            .delegate_background(spec, "task", true, None)
            .await
            .unwrap();
        let child_id = handle.child_session_id;
        let notification = subagent_support::wait_for_notification(
            &store,
            &parent_id,
            SubagentNotificationKind::Failed,
            Duration::from_secs(5),
        )
        .await;
        let text = match notification {
            EntryKind::SubagentNotification { text, .. } => text,
            other => panic!("expected notification, got {other:?}"),
        };
        assert!(text.contains("injected child run append failure"), "{text}");
        let worktree = loom_coding_agent::config::workspace_layout(&workspace)
            .state_dir()
            .join("worktrees")
            .join(&child_id);
        assert!(worktree.is_dir(), "worktree survives Failed until Kill");
        assert!(runtime_worktree_registered(&workspace, &child_id));
        if !keep {
            host.runtime()
                .stop_subtree_with_mode(&child_id, loom_subagent::StopMode::Kill)
                .unwrap();
            assert!(!worktree.exists(), "{}", worktree.display());
            assert!(!runtime_worktree_registered(&workspace, &child_id));
        }
    }
}

#[tokio::test]
async fn foreground_store_error_propagates_and_applies_cleanup_policy() {
    for (cleanup, keep) in [
        (WorktreeCleanup::Clean, false),
        (WorktreeCleanup::CleanOnSuccess, true),
    ] {
        let (dir, workspace) = git_repo();
        let (store, parent_id) = fail_child_run_store(dir.path());
        let mut config = test_config();
        config.subagent.worktree_cleanup = Some(cleanup);
        config.subagent.max_depth = Some(2);
        let host =
            SubagentHost::new(host_context(&workspace, store.clone(), &parent_id, config)).unwrap();
        let definition = host.resolve_definition("general-purpose").unwrap();
        let spec = ChildSessionSpec::new(parent_id.clone(), ChildSessionMode::Fresh)
            .with_definition(definition.clone())
            .with_depth(1);
        let launcher = HostWorktreeLauncher { host: host.clone() };
        let runner = HostWorktreeRunner { host: host.clone() };
        let error = host
            .runtime()
            .delegate_with_definition(
                loom_subagent::ChildExecution::new(&launcher, &runner),
                spec,
                "task",
                loom_subagent::ChildTarget::new(&definition, 1),
                CancellationToken::new(),
                loom_subagent::ForegroundCallbacks::default(),
            )
            .await
            .expect_err("store error must fail delegate");
        assert!(
            error.message.contains("injected child run append failure"),
            "{error}"
        );
        let worktrees = worktree_entries(&workspace);
        assert_eq!(worktrees.len(), 1, "worktree survives Failed until Kill");
        if !keep {
            let child_id = worktrees[0].file_name().unwrap().to_str().unwrap();
            host.runtime()
                .stop_subtree_with_mode(child_id, loom_subagent::StopMode::Kill)
                .unwrap();
            assert!(worktree_entries(&workspace).is_empty());
        }
        assert_eq!(
            store.list().unwrap().len(),
            2,
            "failed child session stays inspectable"
        );
    }
}

#[tokio::test]
async fn cleanup_failure_warning_is_attached_to_run_error() {
    let (dir, workspace) = git_repo();
    let (store, parent_id) = fail_child_run_store(dir.path());
    let mut config = test_config();
    config.subagent.worktree_cleanup = Some(WorktreeCleanup::Clean);
    config.subagent.max_depth = Some(2);
    let host =
        SubagentHost::new(host_context(&workspace, store.clone(), &parent_id, config)).unwrap();
    let definition = host.resolve_definition("general-purpose").unwrap();
    let spec = ChildSessionSpec::new(parent_id.clone(), ChildSessionMode::Fresh)
        .with_definition(definition.clone())
        .with_depth(1);
    let handle = host.spawn_child_with_worktree(spec, true).await.unwrap();
    let child_id = handle.child_session_id;
    let worktree = loom_coding_agent::config::workspace_layout(&workspace)
        .state_dir()
        .join("worktrees")
        .join(&child_id);
    assert!(worktree.is_dir(), "{}", worktree.display());
    let lock = Command::new("git")
        .arg("-C")
        .arg(&workspace)
        .arg("worktree")
        .arg("lock")
        .arg(&worktree)
        .output()
        .expect("git runs");
    assert!(
        lock.status.success(),
        "git worktree lock failed: {}",
        String::from_utf8_lossy(&lock.stderr)
    );
    let run_spec = ChildRunSpec {
        child_session_id: child_id.clone(),
        definition,
        depth: 1,
        prompt: "task".to_string(),
        max_turns: 2,
        timeout_ms: None,
        context_manifest: None,
        extra_content: Vec::new(),
    };
    let error = host
        .run_child_with_worktree(&run_spec, true, CancellationToken::new(), None)
        .await
        .expect_err("store error must fail child run");
    assert!(
        error.message.contains("injected child run append failure"),
        "{error}"
    );
    assert!(worktree.is_dir(), "locked worktree must remain");
    let spec_kill = ChildSessionSpec::new(parent_id.clone(), ChildSessionMode::Fresh)
        .with_definition(run_spec.definition.clone())
        .with_depth(1);
    host.runtime()
        .register_resumable_child(
            &child_id,
            spec_kill,
            Arc::new(HostWorktreeLauncher { host: host.clone() }),
            Arc::new(HostWorktreeRunner { host: host.clone() }),
            loom_subagent::BackgroundCallbacks::new(Arc::new(|_| {})),
        )
        .unwrap();
    host.runtime()
        .stop_subtree_with_mode(&child_id, loom_subagent::StopMode::Kill)
        .unwrap();
    let summary = host
        .take_kill_diff_summary(&child_id)
        .expect("kill cleanup records warning");
    assert!(summary.contains("warning: "), "{summary}");
    assert!(worktree.is_dir(), "locked worktree must remain");
}
