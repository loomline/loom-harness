use crate::subagent_support;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use loom_coding_agent::config::{Config, ModelOverride};
use loom_coding_agent::permission::PlanModeState;
use loom_coding_agent::session::CodingSession;
use loom_coding_agent::tools::DelegateTool;
use loom_coding_agent::{
    CodingPermissionSnapshot, SubagentContext, SubagentHost, SubagentNotifications,
};
use loom_core::{
    AgentEndReason, CancellationToken, HookRegistry, LoomError, Message, ModelEvent, ModelParams,
    ModelProvider, PermissionMode, Role, Tool, ToolContext, Toolkit,
};
use loom_resources::ResourceSet;
use loom_session::{
    EntryId, EntryKind, FileSessionStore, Session, SessionEntry, SessionStore, SessionSummary,
    SubagentNotificationKind,
};
use loom_subagent::{ChildSessionMode, ChildSessionSpec};
use loom_testing::ScriptedProvider;
use serde_json::{Value, json};
use tempfile::tempdir;

const TIMEOUT: Duration = Duration::from_secs(5);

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

fn cleanup_config(cleanup: &str) -> Config {
    let mut config = test_config();
    let parsed: Config = toml::from_str(&format!(
        "[subagent]\nchild_session_cleanup = \"{cleanup}\"\n"
    ))
    .unwrap();
    config.subagent = parsed.subagent;
    config
}

fn worker_config(cleanup: &str) -> Config {
    let mut config = cleanup_config(cleanup);
    subagent_support::add_child_model_definition(
        &mut config,
        "worker",
        "child-model",
        subagent_support::worker_definition("child-model"),
    );
    config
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

fn child_ids_from_parent(store: &Arc<dyn SessionStore>, parent_id: &str) -> Vec<String> {
    subagent_support::load_entries(store, parent_id)
        .into_iter()
        .filter_map(|kind| match kind {
            EntryKind::Custom {
                namespace: Some(namespace),
                data,
            } if namespace == "subagent" && data.get("record").is_none() => data
                .get("child_session_id")
                .and_then(Value::as_str)
                .map(str::to_string),
            _ => None,
        })
        .collect()
}

fn parent_records_for(store: &Arc<dyn SessionStore>, parent_id: &str, child_id: &str) -> usize {
    subagent_support::load_entries(store, parent_id)
        .iter()
        .filter(|kind| {
            matches!(
                kind,
                EntryKind::Custom {
                    namespace: Some(namespace),
                    data,
                } if namespace == "subagent"
                    && data.get("child_session_id").and_then(Value::as_str) == Some(child_id)
                    && data.get("record").is_none()
            )
        })
        .count()
}

#[test]
fn child_session_cleanup_config_parses_defaults_merges_and_fails_closed() {
    let default: Config = toml::from_str("").unwrap();
    assert!(
        !default
            .subagent
            .resolved_child_session_cleanup()
            .deletes_on_failure()
    );
    let keep: Config = toml::from_str("[subagent]\nchild_session_cleanup = \"keep\"\n").unwrap();
    assert!(
        !keep
            .subagent
            .resolved_child_session_cleanup()
            .deletes_on_failure()
    );
    let delete: Config =
        toml::from_str("[subagent]\nchild_session_cleanup = \"delete_on_failure\"\n").unwrap();
    assert!(
        delete
            .subagent
            .resolved_child_session_cleanup()
            .deletes_on_failure()
    );
    assert!(toml::from_str::<Config>("[subagent]\nchild_session_cleanup = \"nope\"\n").is_err());

    let base = Config {
        trust_project: true,
        subagent: delete.subagent.clone(),
        ..Config::default()
    };
    let empty = Config {
        trust_project: true,
        ..Config::default()
    };
    assert!(
        base.merged_with(&empty)
            .subagent
            .resolved_child_session_cleanup()
            .deletes_on_failure()
    );
    let overlay = Config {
        subagent: keep.subagent.clone(),
        ..Config::default()
    };
    assert!(
        !base
            .merged_with(&overlay)
            .subagent
            .resolved_child_session_cleanup()
            .deletes_on_failure()
    );
}

#[test]
fn child_session_cleanup_project_layer_requires_trust_project() {
    let dir = tempdir().unwrap();
    let project = dir.path().join("project.toml");
    let user = dir.path().join("user.toml");
    std::fs::write(
        &project,
        "[subagent]\nchild_session_cleanup = \"delete_on_failure\"\n",
    )
    .unwrap();
    std::fs::write(&user, "trust_project = false\n").unwrap();
    let untrusted = Config::load_paths(Some(&project), Some(&user)).unwrap();
    assert!(
        !untrusted
            .subagent
            .resolved_child_session_cleanup()
            .deletes_on_failure()
    );

    std::fs::write(&user, "trust_project = true\n").unwrap();
    let trusted = Config::load_paths(Some(&project), Some(&user)).unwrap();
    assert!(
        trusted
            .subagent
            .resolved_child_session_cleanup()
            .deletes_on_failure()
    );

    let invalid = dir.path().join("invalid.toml");
    std::fs::write(&invalid, "[subagent]\nchild_session_cleanup = \"bogus\"\n").unwrap();
    assert!(Config::load_paths(Some(&invalid), None).is_err());
}

struct OrderingStore {
    inner: FileSessionStore,
    log: Arc<Mutex<Vec<String>>>,
}

impl SessionStore for OrderingStore {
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
        let entry = self.inner.append(id, kind)?;
        if let EntryKind::Message { message } = &entry.kind {
            self.log
                .lock()
                .unwrap()
                .push(format!("append:{}", role_name(&message.role)));
        }
        Ok(entry)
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

fn role_name(role: &Role) -> &'static str {
    match role {
        Role::User => "user",
        Role::Assistant => "assistant",
        Role::Tool => "tool",
        Role::System => "system",
    }
}

fn event_name(event: &loom_core::AgentEvent) -> &'static str {
    match event {
        loom_core::AgentEvent::AgentStart => "agent_start",
        loom_core::AgentEvent::AgentEnd { .. } => "agent_end",
        loom_core::AgentEvent::MessageStart { .. } => "message_start",
        loom_core::AgentEvent::MessageEnd { .. } => "message_end",
        loom_core::AgentEvent::ToolExecutionStart { .. } => "tool_start",
        loom_core::AgentEvent::ToolExecutionUpdate { .. } => "tool_update",
        loom_core::AgentEvent::ToolExecutionEnd { .. } => "tool_end",
        loom_core::AgentEvent::TurnEnd { .. } => "turn_end",
        loom_core::AgentEvent::Error { .. } => "error",
        _ => "other",
    }
}

struct LoggingChildEventSerializer {
    log: Arc<Mutex<Vec<String>>>,
}

impl loom_app_server::ChildEventSerializer for LoggingChildEventSerializer {
    fn serialize(&self, run: &mut dyn FnMut()) {
        self.log.lock().unwrap().push("serialize:start".to_string());
        run();
        self.log.lock().unwrap().push("serialize:end".to_string());
    }
}

#[tokio::test]
async fn child_events_are_forwarded_after_persistence_exactly_once() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let log = Arc::new(Mutex::new(Vec::<String>::new()));
    let inner = FileSessionStore::new(dir.path().join("sessions"));
    let store: Arc<dyn SessionStore> = Arc::new(OrderingStore {
        inner,
        log: log.clone(),
    });
    let parent = store.create().unwrap();
    let notifications = SubagentNotifications::new(store.clone());
    notifications
        .set_child_event_serializer(Arc::new(LoggingChildEventSerializer { log: log.clone() }));
    let sink_log = log.clone();
    notifications.set_child_event_sink(Arc::new(move |_child_id, event| {
        if let loom_core::AgentEvent::MessageEnd { message } = &event {
            sink_log
                .lock()
                .unwrap()
                .push(format!("forward:{}", role_name(&message.role)));
        } else {
            sink_log
                .lock()
                .unwrap()
                .push(format!("forward:{}", event_name(&event)));
        }
    }));
    let tool_message = Message {
        provenance: None,
        provider: None,
        model: None,
        role: Role::Assistant,
        content: vec![loom_core::ContentBlock::tool_call(
            "call_read",
            "read",
            json!({"path": "missing.txt"}),
        )],
        stop_reason: Some(loom_core::StopReason::ToolUse),
        usage: Some(loom_core::Usage::default()),
    };
    let provider: Arc<dyn ModelProvider> = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(tool_message)],
        vec![ModelEvent::Message(Message::assistant_text("child done"))],
    ]));
    let context = SubagentContext {
        workspace: workspace.clone(),
        store: store.clone(),
        services: None,
        provider,
        provider_name: "openai".to_string(),
        model: "test-model".to_string(),
        params: ModelParams::default(),
        config: test_config(),
        session_id: parent.id.clone(),
        permission_snapshot: CodingPermissionSnapshot::new(
            PermissionMode::new("bypass"),
            Vec::new(),
            PlanModeState::new(&workspace, &parent.id),
        ),
        resources_snapshot: loom_resources::ResourceSnapshotHandle::from_resource_set(Arc::new(
            ResourceSet::default(),
        )),
        skills_config: loom_runtime::SkillsRuntimeConfig::enabled(),
        skill_allowlist: None,
        skill_tool_excluded: false,
        toolkit: Toolkit::new(
            vec![
                Arc::new(loom_coding_agent::tools::ReadTool::new(workspace.clone()))
                    as Arc<dyn loom_core::Tool>,
            ],
            Vec::new(),
        ),
        hooks: HookRegistry::new(),
        middlewares: Vec::new(),
        context_hook: None,
        provider_resolver: None,
        notifications: Some(notifications),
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
    };
    let host = SubagentHost::new(context).unwrap();
    let definition = host.resolve_definition("general-purpose").unwrap();
    let handle = host
        .spawn_child_with_worktree(
            ChildSessionSpec::new(parent.id.clone(), ChildSessionMode::Fresh)
                .with_definition(definition.clone())
                .with_depth(1),
            false,
        )
        .await
        .unwrap();
    let spec = loom_subagent::ChildRunSpec {
        child_session_id: handle.child_session_id,
        definition,
        depth: 1,
        prompt: "task".to_string(),
        max_turns: 3,
        timeout_ms: None,
        context_manifest: None,
        extra_content: Vec::new(),
    };
    let result = host
        .run_child_with_worktree(&spec, false, CancellationToken::new(), None)
        .await;
    assert!(result.is_ok(), "{result:?}");

    let entries = log.lock().unwrap().clone();
    let mut appends = std::collections::HashMap::new();
    let mut forwards = std::collections::HashMap::new();
    let mut in_serializer = false;
    for entry in &entries {
        if entry == "serialize:start" {
            assert!(!in_serializer, "serializer must not nest: {entries:?}");
            in_serializer = true;
        } else if entry == "serialize:end" {
            assert!(in_serializer, "serializer ended without start: {entries:?}");
            in_serializer = false;
        } else if let Some(role) = entry.strip_prefix("append:") {
            if role == "assistant" || role == "tool" {
                assert!(
                    in_serializer,
                    "child message persistence must run inside the serializer: {entries:?}"
                );
            }
            *appends.entry(role).or_insert(0usize) += 1;
        } else if entry == "forward:user" || entry == "forward:assistant" || entry == "forward:tool"
        {
            assert!(
                in_serializer,
                "child event forwarding must run inside the serializer: {entries:?}"
            );
            let role = entry.strip_prefix("forward:").unwrap();
            let seen = forwards.entry(role).or_insert(0usize);
            assert!(
                appends.get(role).copied().unwrap_or(0) > *seen,
                "forwarded {role} MessageEnd before its persistence: {entries:?}"
            );
            *seen += 1;
        } else if entry.starts_with("forward:") {
            assert!(
                in_serializer,
                "child event forwarding must run inside the serializer: {entries:?}"
            );
        }
    }
    assert!(!in_serializer, "unbalanced serializer log: {entries:?}");
    assert_eq!(forwards.get("assistant").copied(), Some(2), "{entries:?}");
    assert_eq!(forwards.get("user").copied(), Some(1), "{entries:?}");
    // Every event is forwarded at most once at the boundaries.
    assert_eq!(
        entries
            .iter()
            .filter(|e| *e == "forward:agent_start")
            .count(),
        1,
        "{entries:?}"
    );
    assert_eq!(
        entries.iter().filter(|e| *e == "forward:agent_end").count(),
        1,
        "{entries:?}"
    );
}

fn background_timeout_setup(
    cleanup: &str,
    worktree_cleanup: Option<&str>,
) -> (
    tempfile::TempDir,
    PathBuf,
    Arc<subagent_support::RoutingProvider>,
    Arc<std::sync::atomic::AtomicBool>,
    CodingSession,
) {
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
    let mut config = worker_config(cleanup);
    config.subagent.timeout_ms = Some(250);
    if let Some(cleanup) = worktree_cleanup {
        let parsed: Config =
            toml::from_str(&format!("[subagent]\nworktree_cleanup = \"{cleanup}\"\n")).unwrap();
        config.subagent.worktree_cleanup = parsed.subagent.worktree_cleanup;
    }
    let session = CodingSession::builder(&workspace)
        .config(config)
        .provider(provider.clone() as Arc<dyn ModelProvider>)
        .build()
        .unwrap();
    (dir, workspace, provider, dropped, session)
}

#[tokio::test]
async fn background_timeout_finalizer_deletes_failed_child_session() {
    let (_dir, workspace, _provider, dropped, mut session) =
        background_timeout_setup("delete_on_failure", Some("clean"));
    assert_eq!(
        subagent_support::run(&mut session, "start").await,
        AgentEndReason::Completed
    );
    let child_id = subagent_support::child_session_id(&subagent_support::tool_result_text(
        &session, "delegate",
    ));
    let notification = subagent_support::wait_for_notification(
        &session.store(),
        session.session_id(),
        SubagentNotificationKind::Failed,
        TIMEOUT,
    )
    .await;
    assert!(matches!(
        notification,
        EntryKind::SubagentNotification { .. }
    ));
    let store = session.store();
    // Slice 2: timed-out children stay resumable with session & worktree intact until Kill.
    assert!(
        store.load(&child_id).is_ok(),
        "timed-out child session must stay resumable until killed"
    );
    assert_eq!(
        parent_records_for(&store, session.session_id(), &child_id),
        1,
        "append-only parent record remains"
    );
    let worktree = loom_coding_agent::config::workspace_layout(&workspace)
        .state_dir()
        .join("worktrees")
        .join(&child_id);
    assert!(
        worktree.is_dir(),
        "timed-out worktree must survive until Kill"
    );
    session
        .subagent_host()
        .runtime()
        .stop_subtree_with_mode(&child_id, loom_subagent::StopMode::Kill)
        .unwrap();
    assert!(!worktree.exists(), "worktree must be cleaned on Kill");
    let dropped = subagent_support::wait_until(TIMEOUT, || dropped.load(Ordering::SeqCst)).await;
    assert!(dropped, "timed-out child stream was not dropped");
}

#[tokio::test]
async fn foreground_timeout_finalizer_deletes_failed_child_session() {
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
    let mut config = worker_config("delete_on_failure");
    config.subagent.timeout_ms = Some(250);
    let parsed: Config = toml::from_str("[subagent]\nworktree_cleanup = \"clean\"\n").unwrap();
    config.subagent.worktree_cleanup = parsed.subagent.worktree_cleanup;
    let mut session = CodingSession::builder(&workspace)
        .config(config)
        .provider(provider.clone() as Arc<dyn ModelProvider>)
        .build()
        .unwrap();
    assert_eq!(
        subagent_support::run(&mut session, "start").await,
        AgentEndReason::Completed
    );
    let result = subagent_support::tool_result_text(&session, "delegate");
    assert!(result.contains("timed out"), "{result}");
    let store = session.store();
    let child_ids = child_ids_from_parent(&store, session.session_id());
    assert_eq!(child_ids.len(), 1, "{child_ids:?}");
    let child_id = child_ids[0].clone();
    // Slice 2: foreground timed-out child stays resumable with worktree until Kill.
    assert!(store.load(&child_id).is_ok());
    assert_eq!(
        parent_records_for(&store, session.session_id(), &child_id),
        1
    );
    let worktree = loom_coding_agent::config::workspace_layout(&workspace)
        .state_dir()
        .join("worktrees")
        .join(&child_id);
    assert!(worktree.is_dir());
    session
        .subagent_host()
        .runtime()
        .stop_subtree_with_mode(&child_id, loom_subagent::StopMode::Kill)
        .unwrap();
    assert!(!worktree.exists());
    let dropped = subagent_support::wait_until(TIMEOUT, || dropped.load(Ordering::SeqCst)).await;
    assert!(dropped);
}

#[tokio::test]
async fn delete_on_failure_removes_failed_foreground_child_but_keeps_completed() {
    for cleanup in ["delete_on_failure", "keep"] {
        let (_dir, workspace) = git_repo();
        let provider = Arc::new(subagent_support::RoutingProvider::new());
        let first_error = cleanup == "delete_on_failure";
        if first_error {
            provider.push(
                "test-model",
                subagent_support::tool_call(
                    "call_fail",
                    "delegate",
                    json!({"prompt": "fail", "subagent": "worker"}),
                ),
            );
            provider.push(
                "child-model",
                subagent_support::provider_error("child boom"),
            );
            provider.push_text("test-model", "recovered");
        } else {
            provider.push(
                "test-model",
                subagent_support::tool_call(
                    "call_ok",
                    "delegate",
                    json!({"prompt": "ok", "subagent": "worker"}),
                ),
            );
            provider.push_text("child-model", "child done");
            provider.push_text("test-model", "done");
        }
        let mut session = CodingSession::builder(&workspace)
            .config(worker_config(cleanup))
            .provider(provider.clone() as Arc<dyn ModelProvider>)
            .build()
            .unwrap();
        assert_eq!(
            subagent_support::run(&mut session, "start").await,
            AgentEndReason::Completed
        );
        let text = subagent_support::tool_result_text(&session, "delegate");
        let store = session.store();
        let child_ids = child_ids_from_parent(&store, session.session_id());
        assert_eq!(child_ids.len(), 1, "{child_ids:?}");
        let child_id = child_ids[0].clone();
        // Slice 2: failed and completed children stay resumable until killed.
        assert!(
            store.load(&child_id).is_ok(),
            "cleanup={cleanup} text={text} child={child_id}"
        );
        if first_error {
            assert!(text.contains("child boom"), "{text}");
        } else {
            assert!(!text.contains("child boom"), "{text}");
        }
    }
}

#[tokio::test]
async fn delete_on_failure_keeps_stopped_background_child_session() {
    let (_dir, _workspace) = git_repo();
    let provider = Arc::new(subagent_support::RoutingProvider::new());
    provider.push(
        "test-model",
        subagent_support::tool_call(
            "call_bg",
            "delegate",
            json!({"prompt": "long", "subagent": "worker", "run_in_background": true}),
        ),
    );
    provider.push_text("test-model", "parent done");
    let dropped = provider.pending_forever("child-model");
    let mut session = CodingSession::builder(&_workspace)
        .config(worker_config("delete_on_failure"))
        .provider(provider.clone() as Arc<dyn ModelProvider>)
        .build()
        .unwrap();
    assert_eq!(
        subagent_support::run(&mut session, "start").await,
        AgentEndReason::Completed
    );
    let child_id = subagent_support::child_session_id(&subagent_support::tool_result_text(
        &session, "delegate",
    ));
    let started =
        subagent_support::wait_until(TIMEOUT, || provider.request_count("child-model") == 1).await;
    assert!(started, "background child did not start");
    provider.push(
        "test-model",
        subagent_support::tool_call(
            "call_stop",
            "stop_subagent",
            json!({"child_session_id": child_id}),
        ),
    );
    provider.push_text("test-model", "stopped");
    assert_eq!(
        subagent_support::run(&mut session, "stop").await,
        AgentEndReason::Completed
    );
    let dropped = subagent_support::wait_until(TIMEOUT, || dropped.load(Ordering::SeqCst)).await;
    assert!(dropped, "stopped child stream was not dropped");
    assert!(
        session.store().load(&child_id).is_ok(),
        "cancelled/stopped child session must be kept"
    );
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

fn fail_store_host(
    workspace: &Path,
    cleanup: &str,
) -> (
    tempfile::TempDir,
    Arc<dyn SessionStore>,
    String,
    SubagentHost,
) {
    let dir = tempdir().unwrap();
    let inner = FileSessionStore::new(dir.path().join("sessions"));
    let parent = inner.create().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FailChildRunAppendStore { inner });
    let mut config = cleanup_config(cleanup);
    let parsed: Config = toml::from_str("[subagent]\nworktree_cleanup = \"clean\"\n").unwrap();
    config.subagent.worktree_cleanup = parsed.subagent.worktree_cleanup;
    let provider: Arc<dyn ModelProvider> = Arc::new(ScriptedProvider::new(vec![]));
    let context = SubagentContext {
        workspace: workspace.to_path_buf(),
        store: store.clone(),
        services: None,
        provider,
        provider_name: "openai".to_string(),
        model: "test-model".to_string(),
        params: ModelParams::default(),
        config,
        session_id: parent.id.clone(),
        permission_snapshot: CodingPermissionSnapshot::new(
            PermissionMode::new("bypass"),
            Vec::new(),
            PlanModeState::new(workspace, &parent.id),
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
    };
    let host = SubagentHost::new(context).unwrap();
    (dir, store, parent.id, host)
}

#[tokio::test]
async fn foreground_store_error_finalizer_cleans_worktree_and_deletes_failed_child() {
    let (_dir, workspace) = git_repo();
    let (_sessions, store, parent_id, host) = fail_store_host(&workspace, "delete_on_failure");
    let tool = DelegateTool::new(host);
    let result = tool
        .execute(
            json!({"prompt": "task", "worktree": true, "subagent": "general-purpose"}),
            ToolContext {
                call_id: "call".to_string(),
                tool_name: "delegate".to_string(),
                cancel: CancellationToken::new(),
                updates: None,
                nested_depth: 0,
                ..Default::default()
            },
        )
        .await;
    assert!(result.is_error, "{result:?}");
    let text: String = result
        .content
        .iter()
        .filter_map(|block| match block {
            loom_core::ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(text.contains("injected child run append failure"), "{text}");
    let child_ids = child_ids_from_parent(&store, &parent_id);
    assert_eq!(child_ids.len(), 1, "{child_ids:?}");
    assert!(
        !worktree_entries(&workspace).is_empty(),
        "failed child worktree survives until Kill"
    );
    assert!(store.load(&child_ids[0]).is_ok());
    assert_eq!(
        parent_records_for(&store, &parent_id, &child_ids[0]),
        1,
        "append-only parent-child record remains"
    );
}

#[tokio::test]
async fn background_store_error_finalizer_deletes_failed_child_and_cleans_worktree() {
    let (_dir, workspace) = git_repo();
    let (_sessions, store, parent_id, host) = fail_store_host(&workspace, "delete_on_failure");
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
        TIMEOUT,
    )
    .await;
    let text = match notification {
        EntryKind::SubagentNotification { text, .. } => text,
        other => panic!("expected notification, got {other:?}"),
    };
    assert!(text.contains("injected child run append failure"), "{text}");
    assert!(text.contains("injected child run append failure"), "{text}");
    assert!(
        store.load(&child_id).is_ok(),
        "failed background child session stays resumable until Kill"
    );
    assert!(
        !worktree_entries(&workspace).is_empty(),
        "worktree survives until Kill"
    );
    assert_eq!(parent_records_for(&store, &parent_id, &child_id), 1);
    host.runtime()
        .stop_subtree_with_mode(&child_id, loom_subagent::StopMode::Kill)
        .unwrap();
    assert!(
        worktree_entries(&workspace).is_empty(),
        "worktree must be cleaned on Kill"
    );
}
