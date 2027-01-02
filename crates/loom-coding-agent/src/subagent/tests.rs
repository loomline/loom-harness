use super::*;
use std::path::Path;
use std::process::Command;

use loom_core::{CancellationToken, Message, ModelEvent, PermissionMode};
use loom_resources::ResourceSet;
use loom_session::{EntryKind, FileSessionStore};
use loom_subagent::{
    ChildFinalizeContext, ChildRunEndKind, ChildRunResult, ChildRunSpec, ChildSessionMode,
    ChildSessionSpec, SubagentDefinition,
};
use loom_testing::ScriptedProvider;
use serde_json::json;

use crate::config::{Config, ModelOverride};
use crate::permission::PlanModeState;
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
            context_window: None,
            max_output_tokens: None,
            ..Default::default()
        },
    );
    config
}

fn host_for(
    workspace: &Path,
    provider: Arc<dyn ModelProvider>,
) -> (SubagentHost, String, Arc<dyn SessionStore>) {
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(sessions_dir(workspace)));
    let root = store.create().unwrap();
    let context = SubagentContext {
        workspace: workspace.to_path_buf(),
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
            PlanModeState::new(workspace, &root.id),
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

fn derived_len(host: &SubagentHost) -> usize {
    host.inner
        .contexts
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .derived
        .len()
}

fn custom_entry(data: serde_json::Value) -> EntryKind {
    EntryKind::Custom {
        namespace: Some("subagent".to_string()),
        data,
    }
}

#[test]
fn context_registry_guard_and_root_session_change_cleanup() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let provider: Arc<dyn ModelProvider> = Arc::new(ScriptedProvider::new(vec![]));
    let (host, root_id, _store) = host_for(&workspace, provider);
    assert_eq!(derived_len(&host), 0);

    let root = host.context().unwrap();
    let mut child = root.clone();
    child.session_id = "child-x".to_string();
    let guard = host.register_child_context_with_scope(
        "child-x",
        child,
        loom_subagent::ScopedHandlePolicy::new(),
        None,
    );
    assert_eq!(derived_len(&host), 1);
    assert_eq!(host.context_for("child-x").unwrap().session_id, "child-x");
    drop(guard);
    assert_eq!(derived_len(&host), 0);

    assert_eq!(host.context_for(&root_id).unwrap().session_id, root_id);
    let mut child = root.clone();
    child.session_id = "child-y".to_string();
    let guard = host.register_child_context_with_scope(
        "child-y",
        child,
        loom_subagent::ScopedHandlePolicy::new(),
        None,
    );
    assert_eq!(derived_len(&host), 1);
    let mut new_root = root.clone();
    new_root.session_id = "new-root".to_string();
    host.update_context(new_root).unwrap();
    assert_eq!(derived_len(&host), 0);
    assert_eq!(host.snapshot().unwrap().session_id, "new-root");
    drop(guard);
    assert_eq!(host.snapshot().unwrap().session_id, "new-root");
}

#[test]
fn context_for_reports_missing_metadata_definition_and_cycle_errors() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let provider: Arc<dyn ModelProvider> = Arc::new(ScriptedProvider::new(vec![]));
    let (host, root_id, store) = host_for(&workspace, provider);

    let orphan = store.create().unwrap();
    let error = host.context_for(&orphan.id).err().expect("orphan error");
    assert!(
        error.message.contains("has no subagent metadata"),
        "{error}"
    );

    let child = store.create().unwrap();
    store
        .append(
            &child.id,
            custom_entry(json!({
                "record": "child_metadata",
                "parent_session_id": root_id,
                "depth": 1,
                "worktree": false,
            })),
        )
        .unwrap();
    let error = host.context_for(&child.id).err().expect("definition error");
    assert!(
        error.message.contains("missing pinned definition"),
        "{error}"
    );

    let a = store.create().unwrap();
    let b = store.create().unwrap();
    store
        .append(
            &a.id,
            custom_entry(json!({
                "parent_session_id": b.id,
                "depth": 1,
                "worktree": false,
            })),
        )
        .unwrap();
    store
        .append(
            &b.id,
            custom_entry(json!({
                "parent_session_id": a.id,
                "depth": 1,
                "worktree": false,
            })),
        )
        .unwrap();
    let error = host.context_for(&a.id).err().expect("cycle error");
    assert!(error.message.contains("cycle"), "{error}");
}

fn run_spec(child_session_id: &str, definition: &SubagentDefinition) -> ChildRunSpec {
    ChildRunSpec {
        child_session_id: child_session_id.to_string(),
        definition: definition.clone(),
        depth: 1,
        prompt: "task".to_string(),
        max_turns: 3,
        timeout_ms: None,
        context_manifest: None,
        extra_content: Vec::new(),
    }
}

#[tokio::test]
async fn failed_spawn_and_child_run_exits_leave_no_derived_context() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();

    // Worktree creation fails in a non-git workspace before any run starts.
    let provider: Arc<dyn ModelProvider> = Arc::new(ScriptedProvider::new(vec![]));
    let (host, root_id, store) = host_for(&workspace, provider);
    let definition = host.resolve_definition("general-purpose").unwrap();
    let spawn_spec = ChildSessionSpec::new(root_id, ChildSessionMode::Fresh)
        .with_definition(definition.clone())
        .with_depth(1);
    let error = host
        .spawn_child_with_worktree(spawn_spec, true)
        .await
        .unwrap_err();
    assert!(error.message.contains("failed"), "{error}");
    assert_eq!(derived_len(&host), 0);
    assert_eq!(store.list().unwrap().len(), 1);

    for events in [
        vec![vec![ModelEvent::Message(Message::assistant_text(
            "child ok",
        ))]],
        vec![vec![ModelEvent::Error(LoomError::new(
            ErrorKind::InvalidRequest,
            "provider exploded",
        ))]],
    ] {
        let provider: Arc<dyn ModelProvider> = Arc::new(ScriptedProvider::new(events));
        let (host, root_id, _store) = host_for(&workspace, provider);
        let definition = host.resolve_definition("general-purpose").unwrap();
        let handle = host
            .spawn_child_with_worktree(
                ChildSessionSpec::new(root_id, ChildSessionMode::Fresh)
                    .with_definition(definition.clone())
                    .with_depth(1),
                false,
            )
            .await
            .unwrap();
        let spec = run_spec(&handle.child_session_id, &definition);
        let _ = host
            .run_child_with_worktree(&spec, false, CancellationToken::new(), None)
            .await;
        assert_eq!(
            derived_len(&host),
            0,
            "success or error exit must unregister child context"
        );
    }

    let provider: Arc<dyn ModelProvider> = Arc::new(ScriptedProvider::new(vec![]));
    let (host, root_id, _store) = host_for(&workspace, provider);
    let definition = host.resolve_definition("general-purpose").unwrap();
    let handle = host
        .spawn_child_with_worktree(
            ChildSessionSpec::new(root_id, ChildSessionMode::Fresh)
                .with_definition(definition.clone())
                .with_depth(1),
            false,
        )
        .await
        .unwrap();
    let spec = run_spec(&handle.child_session_id, &definition);
    let cancel = CancellationToken::new();
    cancel.cancel();
    let _ = host
        .run_child_with_worktree(&spec, false, cancel, None)
        .await;
    assert_eq!(
        derived_len(&host),
        0,
        "cancelled exit must unregister child context"
    );
}

fn git_command(workspace: &Path, args: &[&str]) -> String {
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

fn git_repo_workspace() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("repo");
    std::fs::create_dir_all(&workspace).unwrap();
    git_command(&workspace, &["init", "-q"]);
    git_command(&workspace, &["config", "user.email", "test@example.com"]);
    git_command(&workspace, &["config", "user.name", "Test User"]);
    std::fs::write(workspace.join("README.txt"), "seed").unwrap();
    git_command(&workspace, &["add", "README.txt"]);
    git_command(&workspace, &["commit", "-q", "-m", "init"]);
    (dir, workspace)
}

#[tokio::test]
async fn background_launcher_abort_removes_worktree_and_child_session() {
    let (_dir, workspace) = git_repo_workspace();
    let provider: Arc<dyn ModelProvider> = Arc::new(ScriptedProvider::new(vec![]));
    let (host, root_id, store) = host_for(&workspace, provider);
    let definition = host.resolve_definition("general-purpose").unwrap();
    let spec = ChildSessionSpec::new(root_id.clone(), ChildSessionMode::Fresh)
        .with_definition(definition)
        .with_depth(1);
    let launcher = host.background_launcher(true);
    let handle = launcher.spawn_child(spec).await.unwrap();
    let child_id = handle.child_session_id;
    let worktree = crate::config::workspace_layout(&workspace)
        .state_dir()
        .join("worktrees")
        .join(&child_id);
    assert!(worktree.is_dir(), "{}", worktree.display());
    assert!(git_command(&workspace, &["worktree", "list", "--porcelain"]).contains(&child_id));
    assert!(store.load(&child_id).is_ok());

    launcher.abort_child(&child_id).await.unwrap();
    assert!(!worktree.exists(), "{}", worktree.display());
    assert!(!git_command(&workspace, &["worktree", "list", "--porcelain"]).contains(&child_id));
    assert!(store.load(&child_id).is_err());
    assert_eq!(store.list().unwrap().len(), 1);
    assert!(
        store.load(&root_id).unwrap().entries.is_empty(),
        "aborted background spawn must not leave a parent-child link"
    );

    // Aborting an already-cleaned child is a no-op.
    launcher.abort_child(&child_id).await.unwrap();
}

#[tokio::test]
async fn background_launcher_abort_nested_worktree_uses_parent_workspace() {
    let (_dir, workspace) = git_repo_workspace();
    let provider: Arc<dyn ModelProvider> = Arc::new(ScriptedProvider::new(vec![]));
    let (host, root_id, store) = host_for(&workspace, provider);
    let mut root_context = host.context().unwrap();
    root_context.toolkit = Toolkit::new(
        vec![Arc::new(crate::tools::ReadTool::new(workspace.clone())) as Arc<dyn loom_core::Tool>],
        Vec::new(),
    );
    host.update_context(root_context).unwrap();
    let definition = host.resolve_definition("general-purpose").unwrap();
    let launcher = host.background_launcher(true);
    let parent_handle = launcher
        .spawn_child(
            ChildSessionSpec::new(root_id.clone(), ChildSessionMode::Fresh)
                .with_definition(definition.clone())
                .with_depth(1),
        )
        .await
        .unwrap();
    let parent_id = parent_handle.child_session_id;
    let parent_worktree = crate::config::workspace_layout(&workspace)
        .state_dir()
        .join("worktrees")
        .join(&parent_id);
    assert!(parent_worktree.is_dir(), "{}", parent_worktree.display());

    let grandchild_handle = launcher
        .spawn_child(
            ChildSessionSpec::new(parent_id.clone(), ChildSessionMode::Fresh)
                .with_definition(definition)
                .with_depth(2),
        )
        .await
        .unwrap();
    let grandchild_id = grandchild_handle.child_session_id;
    let grandchild_worktree = crate::config::workspace_layout(&parent_worktree)
        .state_dir()
        .join("worktrees")
        .join(&grandchild_id);
    assert!(
        grandchild_worktree.is_dir(),
        "{}",
        grandchild_worktree.display()
    );
    assert!(
        !crate::config::workspace_layout(&workspace)
            .state_dir()
            .join("worktrees")
            .join(&grandchild_id)
            .exists(),
        "nested child worktree must live under the parent worktree"
    );

    launcher.abort_child(&grandchild_id).await.unwrap();
    assert!(
        !grandchild_worktree.exists(),
        "nested worktree must be removed using the parent workspace"
    );
    assert!(parent_worktree.is_dir(), "parent worktree must remain");
    assert!(store.load(&grandchild_id).is_err());
    let parent_entries: Vec<_> = store
        .load(&parent_id)
        .unwrap()
        .entries
        .into_iter()
        .map(|entry| entry.kind)
        .collect();
    assert_eq!(parent_entries.len(), 1, "{parent_entries:?}");
    assert!(store.load(&root_id).unwrap().entries.is_empty());
}

fn set_subagent_config(host: &SubagentHost, toml_text: &str) {
    let parsed: Config = toml::from_str(toml_text).unwrap();
    let mut context = host.context().unwrap();
    context.config.subagent = parsed.subagent;
    host.update_context(context).unwrap();
}

async fn spawn_worktree_child(
    host: &SubagentHost,
    root_id: &str,
    definition: &SubagentDefinition,
) -> (String, std::path::PathBuf) {
    let handle = host
        .spawn_child_with_worktree(
            ChildSessionSpec::new(root_id.to_string(), ChildSessionMode::Fresh)
                .with_definition(definition.clone())
                .with_depth(1),
            true,
        )
        .await
        .unwrap();
    let child_id = handle.child_session_id;
    let workspace = host.context().unwrap().workspace;
    let worktree = crate::config::workspace_layout(&workspace)
        .state_dir()
        .join("worktrees")
        .join(&child_id);
    std::fs::write(worktree.join("new.txt"), "changed").unwrap();
    (child_id, worktree)
}

#[tokio::test]
async fn host_finalizer_reports_diff_cleans_up_and_deletes_failed_or_timed_out_children() {
    let (_dir, workspace) = git_repo_workspace();
    let provider: Arc<dyn ModelProvider> = Arc::new(ScriptedProvider::new(vec![]));
    let (host, root_id, store) = host_for(&workspace, provider);
    set_subagent_config(
        &host,
        "[subagent]\nworktree_cleanup = \"clean\"\nchild_session_cleanup = \"delete_on_failure\"\n",
    );
    let definition = host.resolve_definition("general-purpose").unwrap();
    let runner = host.background_runner(true);

    for kind in [
        ChildRunEndKind::Failed,
        ChildRunEndKind::TimedOut,
        ChildRunEndKind::Completed,
        ChildRunEndKind::Cancelled,
        ChildRunEndKind::Abandoned,
    ] {
        let (child_id, worktree) = spawn_worktree_child(&host, &root_id, &definition).await;
        let result = ChildRunResult::default();
        let summary = runner.finalize_child(ChildFinalizeContext {
            child_session_id: &child_id,
            definition: &definition,
            depth: 1,
            kind,
            result: (kind == ChildRunEndKind::Completed).then_some(&result),
        });
        assert_eq!(
            summary, None,
            "{kind:?}: per-run finalizer must not capture diff or remove worktree"
        );
        assert!(
            worktree.is_dir(),
            "{kind:?}: worktree must survive until explicit Kill"
        );
        assert!(
            store.load(&child_id).is_ok(),
            "{kind:?}: child session must remain resumable until killed"
        );

        host.cleanup_killed_child(&child_id);
        let kill_diff = host
            .take_kill_diff_summary(&child_id)
            .expect("kill cleanup must capture diff summary");
        assert!(kill_diff.contains("worktree:"), "{kind:?}: {kill_diff}");
        assert!(kill_diff.contains("new.txt"), "{kind:?}: {kill_diff}");
        assert!(
            !worktree.exists(),
            "{kind:?}: worktree must be removed on Kill"
        );
    }
}

#[tokio::test]
async fn host_finalizer_second_call_has_no_double_cleanup_warning() {
    let (_dir, workspace) = git_repo_workspace();
    let provider: Arc<dyn ModelProvider> = Arc::new(ScriptedProvider::new(vec![]));
    let (host, root_id, store) = host_for(&workspace, provider);
    set_subagent_config(&host, "[subagent]\nworktree_cleanup = \"clean\"\n");
    let definition = host.resolve_definition("general-purpose").unwrap();
    let (child_id, worktree) = spawn_worktree_child(&host, &root_id, &definition).await;
    let runner = host.background_runner(true);
    let result = ChildRunResult::default();
    let context = ChildFinalizeContext {
        child_session_id: &child_id,
        definition: &definition,
        depth: 1,
        kind: ChildRunEndKind::Completed,
        result: Some(&result),
    };
    assert_eq!(runner.finalize_child(context), None);
    assert!(worktree.is_dir(), "worktree stays alive after Idle");
    host.cleanup_killed_child(&child_id);
    assert!(
        host.take_kill_diff_summary(&child_id)
            .is_some_and(|summary| summary.contains("new.txt"))
    );
    assert!(!worktree.exists());
    assert!(
        store.load(&child_id).is_ok(),
        "killed child stays inspectable"
    );
    host.cleanup_killed_child(&child_id);
    assert_eq!(
        host.take_kill_diff_summary(&child_id),
        None,
        "repeated kill cleanup must not emit a cleanup warning"
    );
}

struct PendingProvider;

impl ModelProvider for PendingProvider {
    fn name(&self) -> &str {
        "pending"
    }

    fn stream(&self, _request: loom_core::ModelRequest) -> loom_core::ModelStream {
        Box::pin(futures::stream::pending())
    }
}

#[tokio::test]
async fn dropped_foreground_future_finalizes_as_abandoned_and_cleans_worktree() {
    let (_dir, workspace) = git_repo_workspace();
    let provider: Arc<dyn ModelProvider> = Arc::new(PendingProvider);
    let (host, root_id, store) = host_for(&workspace, provider);
    let mut context = host.context().unwrap();
    context.toolkit = Toolkit::new(
        vec![Arc::new(crate::tools::ReadTool::new(workspace.clone())) as Arc<dyn loom_core::Tool>],
        Vec::new(),
    );
    host.update_context(context).unwrap();
    set_subagent_config(
        &host,
        "[subagent]\nworktree_cleanup = \"clean\"\nchild_session_cleanup = \"delete_on_failure\"\n",
    );
    let definition = host.resolve_definition("general-purpose").unwrap();
    let runtime = host.runtime();
    let launcher = host.background_launcher(true);
    let runner = host.background_runner(true);
    let spec = ChildSessionSpec::new(root_id.clone(), ChildSessionMode::Fresh)
        .with_definition(definition.clone())
        .with_depth(1);
    let mut fut = Box::pin(runtime.delegate_with_definition(
        loom_subagent::ChildExecution::new(launcher.as_ref(), runner.as_ref()),
        spec,
        "task",
        loom_subagent::ChildTarget::new(&definition, 1),
        CancellationToken::new(),
        loom_subagent::ForegroundCallbacks::default(),
    ));
    let timed_out = tokio::time::timeout(std::time::Duration::from_millis(50), &mut fut).await;
    assert!(
        timed_out.is_err(),
        "delegation did not stay pending: {timed_out:?}"
    );
    let sessions = store.list().unwrap();
    let child = sessions
        .iter()
        .find(|summary| summary.id != root_id)
        .unwrap_or_else(|| panic!("child session spawned: {sessions:?}"));
    let worktree = crate::config::workspace_layout(&workspace)
        .state_dir()
        .join("worktrees")
        .join(&child.id);
    assert!(worktree.is_dir(), "{}", worktree.display());
    drop(fut);
    assert!(
        worktree.is_dir(),
        "abandoned foreground future leaves worktree alive until killed"
    );
    assert!(
        store.load(&child.id).is_ok(),
        "abandoned/cancelled child session must not be deleted"
    );
    host.cleanup_killed_child(&child.id);
    assert!(!worktree.exists(), "explicit kill cleanup removes worktree");
}

struct FailAfterResponse;

#[async_trait::async_trait]
impl loom_core::Hook for FailAfterResponse {
    async fn after_provider_response(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        _message: &mut Message,
    ) -> Result<(), LoomError> {
        Err(LoomError::new(
            ErrorKind::Internal,
            "fail after provider response",
        ))
    }
}

struct BlockingToolAppendStore {
    inner: FileSessionStore,
    target: std::sync::Mutex<Option<String>>,
    entered: std::sync::atomic::AtomicBool,
    released: (std::sync::Mutex<bool>, std::sync::Condvar),
}

impl BlockingToolAppendStore {
    fn release(&self) {
        let (lock, ready) = &self.released;
        *lock.lock().unwrap() = true;
        ready.notify_all();
    }
}

impl SessionStore for BlockingToolAppendStore {
    fn create(&self) -> Result<loom_session::Session, LoomError> {
        self.inner.create()
    }

    fn load(&self, id: &str) -> Result<loom_session::Session, LoomError> {
        self.inner.load(id)
    }

    fn list(&self) -> Result<Vec<loom_session::SessionSummary>, LoomError> {
        self.inner.list()
    }

    fn append(&self, id: &str, kind: EntryKind) -> Result<loom_session::SessionEntry, LoomError> {
        let targeted = self.target.lock().unwrap().as_deref() == Some(id);
        let is_tool_message = matches!(
            &kind,
            EntryKind::Message { message } if message.role == loom_core::Role::Tool
        );
        if targeted && is_tool_message {
            self.entered
                .store(true, std::sync::atomic::Ordering::SeqCst);
            let (lock, ready) = &self.released;
            let mut released = lock.lock().unwrap();
            while !*released {
                released = ready.wait(released).unwrap();
            }
        }
        self.inner.append(id, kind)
    }

    fn append_from(
        &self,
        id: &str,
        parent_id: &loom_session::EntryId,
        kind: EntryKind,
    ) -> Result<loom_session::SessionEntry, LoomError> {
        self.inner.append_from(id, parent_id, kind)
    }

    fn set_leaf(&self, id: &str, leaf: &loom_session::EntryId) -> Result<(), LoomError> {
        self.inner.set_leaf(id, leaf)
    }

    fn fork(
        &self,
        id: &str,
        entry_id: &loom_session::EntryId,
    ) -> Result<loom_session::Session, LoomError> {
        self.inner.fork(id, entry_id)
    }

    fn delete(&self, id: &str) -> Result<(), LoomError> {
        self.inner.delete(id)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn steer_child_rejects_input_after_loop_before_tail_persistence() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let config = test_config();
    let message = Message {
        provenance: None,
        provider: None,
        model: None,
        role: loom_core::Role::Assistant,
        content: vec![loom_core::ContentBlock::tool_call(
            "call_read",
            "read",
            json!({"path": "missing.txt"}),
        )],
        stop_reason: Some(loom_core::StopReason::ToolUse),
        usage: Some(loom_core::Usage::default()),
    };
    let provider: Arc<dyn ModelProvider> =
        Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
            message,
        )]]));
    let blocking = Arc::new(BlockingToolAppendStore {
        inner: FileSessionStore::new(sessions_dir(&workspace)),
        target: std::sync::Mutex::new(None),
        entered: std::sync::atomic::AtomicBool::new(false),
        released: (std::sync::Mutex::new(false), std::sync::Condvar::new()),
    });
    let store: Arc<dyn SessionStore> = blocking.clone();
    let parent = store.create().unwrap();
    let context = SubagentContext {
        workspace: workspace.clone(),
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
            PlanModeState::new(&workspace, &parent.id),
        ),
        resources_snapshot: loom_resources::ResourceSnapshotHandle::from_resource_set(Arc::new(
            ResourceSet::default(),
        )),
        skills_config: loom_runtime::SkillsRuntimeConfig::enabled(),
        skill_allowlist: None,
        skill_tool_excluded: false,
        toolkit: Toolkit::new(
            vec![Arc::new(crate::tools::ReadTool::new(workspace.clone()))
                as Arc<dyn loom_core::Tool>],
            Vec::new(),
        ),
        hooks: HookRegistry::new().with(Arc::new(FailAfterResponse)),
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
    let child_id = handle.child_session_id;
    *blocking.target.lock().unwrap() = Some(child_id.clone());
    let spec = run_spec(&child_id, &definition);
    let run_host = host.clone();
    let join = tokio::spawn(async move {
        run_host
            .run_child_with_worktree(&spec, false, CancellationToken::new(), None)
            .await
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !blocking.entered.load(std::sync::atomic::Ordering::SeqCst) {
        assert!(
            std::time::Instant::now() < deadline,
            "tail tool-result append did not block"
        );
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    let steered = host.steer_child(&child_id, "late").unwrap();
    blocking.release();
    assert!(
        !steered,
        "steer must be rejected once the child loop stopped consuming input"
    );
    let result = join.await.unwrap();
    assert!(result.is_err(), "hook rejection must fail the child run");
}

#[tokio::test]
async fn report_to_parent_fires_parent_spill_observer_and_grants_blob() {
    use loom_artifacts::ContextHandleRef;
    use loom_core::ArtifactRef;
    use loom_subagent::SubagentLifecycleObserver;

    struct SpillRecorder(Arc<StdMutex<Vec<(String, String)>>>);
    impl SubagentLifecycleObserver for SpillRecorder {
        fn on_parent_spill(&self, parent_session_id: &str, artifact: &ArtifactRef) {
            self.0
                .lock()
                .unwrap()
                .push((parent_session_id.to_string(), artifact.id.clone()));
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let (host, root_id, _store) = host_for(&workspace, Arc::new(ScriptedProvider::new(vec![])));

    let spills = Arc::new(StdMutex::new(Vec::new()));
    host.runtime()
        .add_observer(Arc::new(SpillRecorder(Arc::clone(&spills))));
    host.runtime()
        .set_return_budget(loom_subagent::ReturnBudget {
            max_chars: 200,
            ..host.runtime().return_budget()
        });

    let parent_def = host
        .resolve_definition("general-purpose")
        .unwrap()
        .with_return_budget(200);
    let parent_child = host
        .spawn_child_with_worktree(
            ChildSessionSpec::new(root_id, ChildSessionMode::Fresh)
                .with_definition(parent_def.clone())
                .with_depth(1),
            false,
        )
        .await
        .unwrap();
    let grandchild = host
        .spawn_child_with_worktree(
            ChildSessionSpec::new(
                parent_child.child_session_id.clone(),
                ChildSessionMode::Fresh,
            )
            .with_definition(parent_def)
            .with_depth(2),
            false,
        )
        .await
        .unwrap();

    host.report_to_parent(&grandchild.child_session_id, &"m".repeat(1200))
        .expect("report_to_parent succeeds");

    let recorded = spills.lock().unwrap();
    assert_eq!(recorded.len(), 1, "spills: {recorded:?}");
    assert_eq!(recorded[0].0, parent_child.child_session_id);
    let spilled_blob_id = recorded[0].1.clone();
    drop(recorded);

    // Non-root parent can authorize the spilled blob after reconstruction.
    host.authorize_context_refs_for(
        &parent_child.child_session_id,
        &[ContextHandleRef::Blob(spilled_blob_id)],
    )
    .expect("spilled blob granted to non-root parent");
}

#[tokio::test]
async fn authorize_context_refs_enforces_explicit_policy_for_root_and_rejects_untracked_child() {
    use loom_artifacts::ContextHandleRef;

    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let (host, root_id, _store) = host_for(&workspace, Arc::new(ScriptedProvider::new(vec![])));
    let blob_a = ContextHandleRef::Blob("a".repeat(64));
    let blob_b = ContextHandleRef::Blob("b".repeat(64));

    // Root with no explicit policy retains ambient authority.
    assert!(
        host.authorize_context_refs_for(&root_id, std::slice::from_ref(&blob_a))
            .is_ok()
    );

    // Untracked non-root session fails closed with Permission.
    let err = host
        .authorize_context_refs_for("unknown-child", std::slice::from_ref(&blob_a))
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Permission);

    // An explicit policy installed for root is honored (never bypassed).
    let root_policy = loom_subagent::ScopedHandlePolicy::new();
    root_policy.allow_handle(blob_a.clone());
    host.inner
        .contexts
        .lock()
        .unwrap()
        .child_handle_policies
        .insert(root_id.clone(), (1, root_policy));
    assert!(host.authorize_context_refs_for(&root_id, &[blob_a]).is_ok());
    let err = host
        .authorize_context_refs_for(&root_id, &[blob_b])
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Permission);
}
