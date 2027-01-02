use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use loom_coding_agent::config::{Config, ModelOverride};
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
};
use loom_subagent::{ChildSessionMode, ChildSessionSpec, SubagentDefinition};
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

async fn run(session: &mut CodingSession, input: &str) -> AgentEndReason {
    session
        .run_turn(input, CancellationToken::new(), &mut |_| {})
        .await
        .unwrap()
}

fn subagent_records(session: &loom_session::Session) -> Vec<Value> {
    session
        .entries
        .iter()
        .filter_map(|entry| match &entry.kind {
            EntryKind::Custom {
                namespace: Some(namespace),
                data,
            } if namespace == "subagent" => Some(data.clone()),
            _ => None,
        })
        .collect()
}

fn child_id_from_result(session: &CodingSession) -> String {
    let projected = session.project().unwrap();
    for message in projected
        .iter()
        .filter(|message| message.role == Role::Tool)
    {
        for block in &message.content {
            if let ContentBlock::ToolResult {
                tool_name, content, ..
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
                if let Some(id) = text
                    .lines()
                    .find_map(|line| line.strip_prefix("subagent session: "))
                {
                    return id.trim().to_string();
                }
            }
        }
    }
    panic!("delegate result did not name the child session");
}

fn make_workspace() -> (tempfile::TempDir, PathBuf) {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    (dir, workspace)
}

#[tokio::test]
async fn delegate_records_parent_child_link_and_status_entries() {
    let (_dir, workspace) = make_workspace();
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_calls(vec![(
            "call_delegate",
            "delegate",
            json!({"prompt": "do X", "subagent": "general-purpose"}),
        )]),
        assistant_text("child done"),
        assistant_text("parent done"),
    ]));
    let mut session = CodingSession::builder(&workspace)
        .config(test_config())
        .provider(provider.clone())
        .build()
        .unwrap();
    let parent_id = session.session_id().to_string();
    assert_eq!(
        run(&mut session, "please delegate").await,
        AgentEndReason::Completed
    );
    let child_id = child_id_from_result(&session);
    let child = session.store().load(&child_id).unwrap();
    let metadata = child
        .entries
        .iter()
        .find_map(|entry| match &entry.kind {
            EntryKind::Custom {
                namespace: Some(namespace),
                data,
            } if namespace == "subagent" => Some(data.clone()),
            _ => None,
        })
        .expect("child metadata entry");
    assert_eq!(metadata["record"], json!("child_metadata"));
    let parent = session.store().load(&parent_id).unwrap();
    let records = subagent_records(&parent);
    assert_eq!(records.len(), 3, "{records:?}");
    assert_eq!(
        records[0],
        json!({
            "parent_session_id": parent_id,
            "child_session_id": child_id,
            "mode": "fresh",
            "name": "do X",
            "definition": "general-purpose"
        })
    );
    assert_eq!(records[1]["record"], "status");
    assert_eq!(records[1]["child_session_id"], child_id);
    assert_eq!(records[1]["status"], "running");
    assert!(records[1]["started_at_ms"].is_u64());
    assert_eq!(records[2]["record"], "status");
    assert_eq!(records[2]["child_session_id"], child_id);
    assert_eq!(records[2]["status"], "completed");
    assert_eq!(records[2]["text"], "child done");
    assert!(records[2]["started_at_ms"].is_u64());
    assert!(records[2]["ended_at_ms"].is_u64());
    assert!(records[2]["duration_ms"].is_u64());
}

#[tokio::test]
async fn delegate_records_failed_status_when_child_errors() {
    let (_dir, workspace) = make_workspace();
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_calls(vec![(
            "call_delegate",
            "delegate",
            json!({"prompt": "fail", "subagent": "general-purpose"}),
        )]),
        vec![ModelEvent::Error(LoomError::new(
            ErrorKind::InvalidRequest,
            "child boom",
        ))],
        assistant_text("recovered"),
    ]));
    let mut session = CodingSession::builder(&workspace)
        .config(test_config())
        .provider(provider.clone())
        .build()
        .unwrap();
    let parent_id = session.session_id().to_string();
    assert_eq!(
        run(&mut session, "delegate failing work").await,
        AgentEndReason::Completed
    );
    let parent = session.store().load(&parent_id).unwrap();
    let records = subagent_records(&parent);
    assert_eq!(records.len(), 3, "{records:?}");
    assert_eq!(records[0]["parent_session_id"], parent_id);
    assert_eq!(records[0]["name"], "fail");
    assert_eq!(records[0]["definition"], "general-purpose");
    let child_id = records[0]["child_session_id"].as_str().unwrap().to_string();
    assert_eq!(records[1]["record"], "status");
    assert_eq!(records[1]["child_session_id"], child_id);
    assert_eq!(records[1]["status"], "running");
    assert!(records[1]["started_at_ms"].is_u64());
    assert_eq!(records[2]["record"], "status");
    assert_eq!(records[2]["child_session_id"], child_id);
    assert_eq!(records[2]["status"], "failed");
    let error = records[2]["error"].as_str().unwrap();
    assert!(error.contains("child boom"), "{error}");
}

struct FailParentAppendStore {
    inner: FileSessionStore,
    fail_id: String,
}

impl SessionStore for FailParentAppendStore {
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
        if id == self.fail_id {
            return Err(LoomError::session("injected parent append failure"));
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
    let root = workspace.join(".loom").join("worktrees");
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

fn worktree_registration_count(workspace: &Path) -> usize {
    let output = git(workspace, &["worktree", "list", "--porcelain"]);
    output
        .lines()
        .filter(|line| line.starts_with("worktree "))
        .count()
}

fn host_context(
    workspace: &Path,
    store: Arc<dyn SessionStore>,
    session_id: String,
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
        config: test_config(),
        session_id: session_id.clone(),
        permission_snapshot: CodingPermissionSnapshot::new(
            PermissionMode::new("bypass"),
            Vec::new(),
            PlanModeState::new(workspace, &session_id),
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

#[tokio::test]
async fn parent_record_append_failure_rolls_back_child_and_worktree() {
    let (dir, workspace) = git_repo();
    let sessions_root = dir.path().join("sessions");
    let parent = FileSessionStore::new(sessions_root.clone())
        .create()
        .unwrap();
    let fail_store = Arc::new(FailParentAppendStore {
        inner: FileSessionStore::new(sessions_root),
        fail_id: parent.id.clone(),
    });
    let store: Arc<dyn SessionStore> = fail_store.clone();
    let host = SubagentHost::new(host_context(&workspace, store, parent.id.clone())).unwrap();
    let spec = ChildSessionSpec::new(parent.id.clone(), ChildSessionMode::Fresh)
        .with_name("task")
        .with_definition(SubagentDefinition::named("reviewer"));

    let error = host
        .spawn_child_with_worktree(spec, true)
        .await
        .expect_err("parent append failure must fail spawn");
    assert!(
        error.message.contains("injected parent append failure"),
        "{error}"
    );
    let sessions = fail_store.list().unwrap();
    assert_eq!(sessions.len(), 1, "child session must be cleaned up");
    assert_eq!(sessions[0].id, parent.id);
    assert!(fail_store.load(&parent.id).unwrap().entries.is_empty());
    assert!(
        worktree_entries(&workspace).is_empty(),
        "worktree directory must be removed"
    );
    assert_eq!(
        worktree_registration_count(&workspace),
        1,
        "worktree registration must be removed"
    );
}
