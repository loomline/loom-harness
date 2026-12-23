use loom_testing::ScriptedProvider;
use std::cell::RefCell;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::stream;
use loom_coding_agent::config::{Config, ModelOverride, resolved_permission_mode};
use loom_coding_agent::repl::{CommandAction, handle_command, run_repl_with_lines_mode, usage};
use loom_coding_agent::session::{CodingSession, sessions_dir};
use loom_core::{
    AgentEndReason, AgentEvent, CancellationToken, ContentBlock, InteractionKind,
    InteractionResolution, Message, ModelEvent, ModelProvider, PermissionBroker,
    PermissionDecision, PermissionMode, PermissionRequest, Role, StopReason,
};
use loom_session::{
    EntryKind, FileSessionStore, SessionEntry, SessionStore, latest_prompt_snapshot,
};
use serde_json::{Value, json};
use tempfile::tempdir;

fn test_config_with_mode(mode: Option<&str>) -> Config {
    let mut config = Config {
        model: Some("test-model".to_string()),
        provider: Some("openai".to_string()),
        permission_mode: mode.map(str::to_string),
        resources: loom_coding_agent::config::ResourcesSettings {
            include_agents_skills: Some(false),
            ..Default::default()
        },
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

fn test_config() -> Config {
    test_config_with_mode(None)
}

fn config_with_mode(mode: &str) -> Config {
    test_config_with_mode(Some(mode))
}

fn assistant_text(text: &str) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(Message::assistant_text(text))]
}

fn assistant_call(id: &str, name: &str, arguments: Value) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(Message {
        provenance: None,
        provider: None,
        model: None,
        role: Role::Assistant,
        content: vec![ContentBlock::tool_call(id, name, arguments)],
        stop_reason: Some(StopReason::ToolUse),
        usage: None,
    })]
}

fn make_workspace() -> (tempfile::TempDir, PathBuf) {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    (dir, workspace)
}

async fn run_turn(session: &mut CodingSession, input: &str) -> AgentEndReason {
    let cancel = CancellationToken::new();
    session
        .run_turn(input, cancel, &mut |_: &AgentEvent| {})
        .await
        .unwrap()
}

fn results_from_messages(messages: &[Message]) -> Vec<(String, bool, String)> {
    let mut results = Vec::new();
    for message in messages {
        if message.role != Role::Tool {
            continue;
        }
        for block in &message.content {
            if let ContentBlock::ToolResult {
                tool_name,
                content,
                is_error,
                ..
            } = block
            {
                let text = content
                    .iter()
                    .filter_map(|inner| match inner {
                        ContentBlock::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                results.push((tool_name.clone().unwrap_or_default(), *is_error, text));
            }
        }
    }
    results
}

fn tool_results(session: &CodingSession) -> Vec<(String, bool, String)> {
    results_from_messages(&session.project().unwrap())
}

struct RecordingBroker {
    decision: PermissionDecision,
    requests: Mutex<Vec<PermissionRequest>>,
}

impl RecordingBroker {
    fn new(decision: PermissionDecision) -> Arc<Self> {
        Arc::new(Self {
            decision,
            requests: Mutex::new(Vec::new()),
        })
    }

    fn requests(&self) -> Vec<PermissionRequest> {
        self.requests
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

#[async_trait]
impl PermissionBroker for RecordingBroker {
    async fn request_approval(&self, request: &PermissionRequest) -> PermissionDecision {
        self.requests
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(request.clone());
        self.decision.clone()
    }
}

fn install_broker(session: &mut CodingSession, broker: &Arc<RecordingBroker>) {
    let dynamic: Arc<dyn PermissionBroker> = broker.clone();
    session.set_permission_broker(Some(dynamic));
}

fn assert_plan_context(request: &loom_core::ModelRequest, contents: &str) {
    let system = request.system.as_deref().unwrap_or_default();
    assert!(
        !system.contains("# Plan\n"),
        "mutable plan must stay out of S0:\n{system}"
    );
    assert!(
        !system.contains(contents),
        "plan contents must stay out of S0:\n{system}"
    );
    assert!(
        !request.messages.iter().any(|message| {
            message
                .provenance
                .as_ref()
                .is_some_and(|prov| prov.source == "coding_agent:plan")
        }),
        "plan context must live in ephemeral_tail, not S1+S2 messages:\n{:?}",
        request.messages
    );
    let plan_messages: Vec<&Message> = request
        .ephemeral_tail
        .iter()
        .filter(|message| {
            message.provenance.as_ref().is_some_and(|prov| {
                prov.source == "coding_agent:plan"
                    && prov.trust == loom_core::ContextTrust::Trusted
                    && prov.kind == "plan_context"
            })
        })
        .collect();
    assert_eq!(
        plan_messages.len(),
        1,
        "expected one plan request_context item in ephemeral_tail:\n{:?}",
        request.ephemeral_tail
    );
    let text = plan_messages[0]
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        text.contains("Current plan ("),
        "unexpected plan context:\n{text}"
    );
    assert!(text.contains(contents), "missing plan contents:\n{text}");
}

#[derive(Clone)]
struct SharedBuf(Rc<RefCell<Vec<u8>>>);

impl SharedBuf {
    fn new() -> Self {
        Self(Rc::new(RefCell::new(Vec::new())))
    }

    fn contents(&self) -> String {
        String::from_utf8(self.0.borrow().clone()).unwrap()
    }
}

impl Write for SharedBuf {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.borrow_mut().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

async fn run_repl_lines(
    workspace: &Path,
    config: Config,
    provider: Arc<dyn ModelProvider>,
    lines: &[&str],
) -> (String, String) {
    let session =
        CodingSession::new_with_provider(workspace.to_path_buf(), config, provider).unwrap();
    let session_id = session.session_id().to_string();
    let out = SharedBuf::new();
    let commands = stream::iter(
        lines
            .iter()
            .map(|line| line.to_string())
            .collect::<Vec<_>>(),
    );
    run_repl_with_lines_mode(session, commands, out.clone(), false)
        .await
        .unwrap();
    (session_id, out.contents())
}

fn load_entries(workspace: &Path, session_id: &str) -> (loom_session::Session, Vec<SessionEntry>) {
    let loaded = FileSessionStore::new(sessions_dir(workspace))
        .load(session_id)
        .unwrap();
    let entries = loaded.entries.clone();
    (loaded, entries)
}

fn interaction_entries(
    entries: &[SessionEntry],
) -> (
    (usize, loom_core::PendingInteraction),
    (usize, InteractionResolution),
) {
    let (pending_index, pending) = entries
        .iter()
        .enumerate()
        .find_map(|(index, entry)| match &entry.kind {
            EntryKind::PendingInteraction { interaction } => Some((index, interaction.clone())),
            _ => None,
        })
        .expect("pending interaction entry");
    let (resolved_index, resolution) = entries
        .iter()
        .enumerate()
        .find_map(|(index, entry)| match &entry.kind {
            EntryKind::InteractionResolved {
                interaction_id,
                resolution,
            } if *interaction_id == pending.id => Some((index, resolution.clone())),
            _ => None,
        })
        .expect("resolved interaction entry");
    ((pending_index, pending), (resolved_index, resolution))
}

// ---------------------------------------------------------------------------
// Config
// ---------------------------------------------------------------------------

#[test]
fn config_permission_mode_parse_merge_default_and_invalid() {
    let default = Config::default();
    assert!(default.permission_mode.is_none());
    assert_eq!(
        resolved_permission_mode(&default).unwrap(),
        PermissionMode::new("bypass")
    );

    let parsed: Config = toml::from_str("permission_mode = \"default\"\n").unwrap();
    assert_eq!(parsed.permission_mode.as_deref(), Some("default"));
    let trimmed: Config = toml::from_str("permission_mode = \" accept-edits \"\n").unwrap();
    assert_eq!(
        resolved_permission_mode(&trimmed).unwrap(),
        PermissionMode::new("accept-edits")
    );
    for mode in PermissionMode::BUILTIN_MODES {
        let config = Config {
            permission_mode: Some(mode.to_string()),
            ..Config::default()
        };
        assert_eq!(
            resolved_permission_mode(&config).unwrap(),
            PermissionMode::new(mode)
        );
    }

    let dir = tempdir().unwrap();
    let user_path = dir.path().join("user.toml");
    let project_path = dir.path().join("project.toml");
    std::fs::write(&user_path, "permission_mode = \"default\"\n").unwrap();
    std::fs::write(&project_path, "model = \"m\"\n").unwrap();
    let inherited = Config::load_paths(Some(&project_path), Some(&user_path)).unwrap();
    assert_eq!(inherited.permission_mode.as_deref(), Some("default"));
    // Project config is repository-controlled and cannot override the user's
    // permission mode.
    std::fs::write(&project_path, "permission_mode = \"dont-ask\"\n").unwrap();
    let overridden = Config::load_paths(Some(&project_path), Some(&user_path)).unwrap();
    assert_eq!(overridden.permission_mode.as_deref(), Some("default"));

    let invalid = Config {
        permission_mode: Some("bogus".to_string()),
        ..Config::default()
    };
    let error = resolved_permission_mode(&invalid).unwrap_err();
    assert!(error.kind == loom_core::ErrorKind::Config, "{error:?}");
    assert!(error.to_string().contains("unknown permission mode: bogus"));
}

#[tokio::test]
async fn session_rejects_invalid_permission_mode() {
    let (_dir, workspace) = make_workspace();
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let error =
        match CodingSession::new_with_provider(&workspace, config_with_mode("bogus"), provider) {
            Ok(_) => panic!("invalid permission mode must be rejected"),
            Err(error) => error,
        };
    assert!(error.kind == loom_core::ErrorKind::Config, "{error:?}");
    assert!(error.to_string().contains("unknown permission mode: bogus"));
}

// ---------------------------------------------------------------------------
// Permission enforcement
// ---------------------------------------------------------------------------

#[tokio::test]
async fn default_mode_asks_for_bash_and_write_and_broker_allow_executes() {
    let (_dir, workspace) = make_workspace();
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_call(
            "call_write",
            "write",
            json!({"path": "notes.txt", "content": "hello"}),
        ),
        assistant_call("call_bash", "bash", json!({"command": "echo hi-from-bash"})),
        assistant_text("done"),
    ]));
    let mut session =
        CodingSession::new_with_provider(&workspace, config_with_mode("default"), provider)
            .unwrap();
    let broker = RecordingBroker::new(PermissionDecision::allow());
    install_broker(&mut session, &broker);

    assert_eq!(
        run_turn(&mut session, "do work").await,
        AgentEndReason::Completed
    );

    assert_eq!(
        std::fs::read_to_string(workspace.join("notes.txt")).unwrap(),
        "hello"
    );
    let results = tool_results(&session);
    assert_eq!(results.len(), 2);
    assert!(!results[0].1, "{}", results[0].2);
    assert!(
        results[0].2.contains("wrote 5 bytes to notes.txt"),
        "{}",
        results[0].2
    );
    assert!(!results[1].1, "{}", results[1].2);
    assert!(results[1].2.contains("hi-from-bash"), "{}", results[1].2);

    let requests = broker.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].tool_name, "write");
    assert_eq!(requests[1].tool_name, "bash");
    for request in &requests {
        assert_eq!(request.mode, PermissionMode::new("default"));
        assert!(!request.is_read_only);
    }
}

#[tokio::test]
async fn default_mode_broker_deny_returns_denied_tool_result() {
    let (_dir, workspace) = make_workspace();
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_call(
            "call_write",
            "write",
            json!({"path": "notes.txt", "content": "hello"}),
        ),
        assistant_text("done"),
    ]));
    let mut session =
        CodingSession::new_with_provider(&workspace, config_with_mode("default"), provider)
            .unwrap();
    let broker = RecordingBroker::new(PermissionDecision::deny("not allowed by broker"));
    install_broker(&mut session, &broker);

    assert_eq!(
        run_turn(&mut session, "do work").await,
        AgentEndReason::Completed
    );

    assert!(!workspace.join("notes.txt").exists());
    let results = tool_results(&session);
    assert_eq!(results.len(), 1);
    assert!(results[0].1);
    assert!(
        results[0]
            .2
            .contains("tool call denied: not allowed by broker"),
        "{}",
        results[0].2
    );
    let requests = broker.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].tool_name, "write");
}

#[tokio::test]
async fn default_mode_without_broker_fails_closed_with_approval_required() {
    let (_dir, workspace) = make_workspace();
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_call(
            "call_write",
            "write",
            json!({"path": "notes.txt", "content": "hello"}),
        ),
        assistant_call("call_bash", "bash", json!({"command": "echo nope"})),
        assistant_text("done"),
    ]));
    let mut session =
        CodingSession::new_with_provider(&workspace, config_with_mode("default"), provider)
            .unwrap();

    assert_eq!(
        run_turn(&mut session, "do work").await,
        AgentEndReason::Completed
    );

    assert!(!workspace.join("notes.txt").exists());
    let results = tool_results(&session);
    assert_eq!(results.len(), 2);
    for (tool, is_error, text) in &results {
        assert!(*is_error, "{tool} unexpectedly executed: {text}");
        assert!(
            text.contains("tool call denied: approval required:"),
            "{text}"
        );
    }
    assert!(
        results[0].2.contains("tool `write` requires approval"),
        "{}",
        results[0].2
    );
    assert!(
        results[1].2.contains("tool `bash` requires approval"),
        "{}",
        results[1].2
    );
}

#[tokio::test]
async fn bypass_mode_allows_tools_without_broker() {
    let (_dir, workspace) = make_workspace();
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_call(
            "call_write",
            "write",
            json!({"path": "notes.txt", "content": "hello"}),
        ),
        assistant_call("call_bash", "bash", json!({"command": "echo hi-bypass"})),
        assistant_text("done"),
    ]));
    let mut session =
        CodingSession::new_with_provider(&workspace, test_config(), provider).unwrap();
    assert_eq!(session.permission_mode(), &PermissionMode::new("bypass"));

    assert_eq!(
        run_turn(&mut session, "do work").await,
        AgentEndReason::Completed
    );

    assert_eq!(
        std::fs::read_to_string(workspace.join("notes.txt")).unwrap(),
        "hello"
    );
    let results = tool_results(&session);
    assert_eq!(results.len(), 2);
    for (tool, is_error, text) in &results {
        assert!(!*is_error, "{tool} failed: {text}");
    }
    assert!(results[1].2.contains("hi-bypass"), "{}", results[1].2);
}

#[tokio::test]
async fn accept_edits_allows_write_without_broker_but_asks_bash() {
    let (_dir, workspace) = make_workspace();
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_call(
            "call_write",
            "write",
            json!({"path": "notes.txt", "content": "hello"}),
        ),
        assistant_call("call_bash", "bash", json!({"command": "echo nope"})),
        assistant_text("done"),
    ]));
    let mut session =
        CodingSession::new_with_provider(&workspace, config_with_mode("accept-edits"), provider)
            .unwrap();

    assert_eq!(
        run_turn(&mut session, "do work").await,
        AgentEndReason::Completed
    );

    assert_eq!(
        std::fs::read_to_string(workspace.join("notes.txt")).unwrap(),
        "hello"
    );
    let results = tool_results(&session);
    assert_eq!(results.len(), 2);
    assert!(!results[0].1, "write should be allowed: {}", results[0].2);
    assert!(results[1].1, "bash should require approval");
    assert!(
        results[1]
            .2
            .contains("tool call denied: approval required: tool `bash` requires approval"),
        "{}",
        results[1].2
    );
}

#[tokio::test]
async fn dont_ask_denies_bash_without_broker() {
    let (_dir, workspace) = make_workspace();
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_call("call_bash", "bash", json!({"command": "touch marker.txt"})),
        assistant_text("done"),
    ]));
    let mut session =
        CodingSession::new_with_provider(&workspace, config_with_mode("dont-ask"), provider)
            .unwrap();

    assert_eq!(
        run_turn(&mut session, "do work").await,
        AgentEndReason::Completed
    );

    assert!(!workspace.join("marker.txt").exists());
    let results = tool_results(&session);
    assert_eq!(results.len(), 1);
    assert!(results[0].1);
    assert!(
        results[0]
            .2
            .contains("tool call denied: tool `bash` requires approval (dont-ask mode)"),
        "{}",
        results[0].2
    );
}

// ---------------------------------------------------------------------------
// Plan mode integration
// ---------------------------------------------------------------------------

#[tokio::test]
async fn enter_plan_mode_restricts_tools_and_adds_plan_prompt() {
    let (_dir, workspace) = make_workspace();
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_call("call_enter", "enter_plan_mode", json!({})),
        assistant_call("call_bash", "bash", json!({"command": "echo nope"})),
        assistant_call(
            "call_write_outside",
            "write",
            json!({"path": "notes.txt", "content": "bad"}),
        ),
        assistant_call(
            "call_write_draft",
            "write",
            json!({"path": ".loom/plans/draft.md", "content": "draft"}),
        ),
        assistant_text("entered"),
        assistant_text("continued"),
    ]));
    let mut session =
        CodingSession::new_with_provider(&workspace, config_with_mode("default"), provider.clone())
            .unwrap();

    assert_eq!(
        run_turn(&mut session, "plan the feature").await,
        AgentEndReason::Completed
    );
    assert!(session.is_plan_mode());
    assert!(!workspace.join("notes.txt").exists());
    assert_eq!(
        std::fs::read_to_string(workspace.join(".loom/plans/draft.md")).unwrap(),
        "draft"
    );
    let results = tool_results(&session);
    assert_eq!(results.len(), 4);
    assert!(!results[0].1, "{}", results[0].2);
    assert!(
        results[0]
            .2
            .contains("plan mode enabled; write your plan to")
            && results[0].2.contains("then call exit_plan_mode"),
        "{}",
        results[0].2
    );
    assert!(results[1].1);
    assert!(
        results[1].2.contains(
            "tool call denied: plan mode is read-only; tool `bash` is unavailable until the plan is approved"
        ),
        "{}",
        results[1].2
    );
    assert!(results[2].1);
    assert!(
        results[2].2.contains(
            "tool call denied: plan mode is read-only; only files under .loom/plans may be modified"
        ),
        "{}",
        results[2].2
    );
    assert!(!results[3].1, "{}", results[3].2);

    // Writing the plan file makes it visible in the next request's S3
    // `request_context` without mutating S0 or appending a new prompt snapshot.
    let plan_path = session.plan_path().to_path_buf();
    std::fs::create_dir_all(plan_path.parent().unwrap()).unwrap();
    std::fs::write(&plan_path, "# Planned\n- step one").unwrap();
    assert_eq!(
        session.plan_contents().as_deref(),
        Some("# Planned\n- step one")
    );

    assert_eq!(
        run_turn(&mut session, "continue").await,
        AgentEndReason::Completed
    );
    let requests = provider.requests();
    assert_eq!(requests.len(), 6);
    assert_plan_context(&requests[5], "# Planned\n- step one");
    let plan_msg = requests[5].ephemeral_tail.last().unwrap();
    let plan_text = plan_msg
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(plan_text.contains(&plan_path.display().to_string()));
    assert!(
        plan_text.contains("Plan mode is active"),
        "active plan mode constraint must be present: {plan_text}"
    );

    let loaded = session.load_session().unwrap();
    let snapshot = latest_prompt_snapshot(&loaded).unwrap().unwrap();
    let ids: Vec<&str> = snapshot.sections.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(ids, vec!["role", "workspace", "guidelines"]);
    assert!(!snapshot.prompt.contains("# Planned\n- step one"));
}

#[tokio::test]
async fn exit_plan_mode_asks_broker_and_writes_plan() {
    let (_dir, workspace) = make_workspace();
    let plan_text = "# Final\n1. ship";
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_call("call_enter", "enter_plan_mode", json!({})),
        assistant_call("call_exit", "exit_plan_mode", json!({"plan": plan_text})),
        assistant_text("submitted"),
        assistant_text("next turn"),
    ]));
    let mut session =
        CodingSession::new_with_provider(&workspace, config_with_mode("default"), provider.clone())
            .unwrap();
    let broker = RecordingBroker::new(PermissionDecision::allow());
    install_broker(&mut session, &broker);

    assert_eq!(
        run_turn(&mut session, "finish plan").await,
        AgentEndReason::Completed
    );

    assert!(!session.is_plan_mode());
    assert_eq!(session.plan_contents().as_deref(), Some(plan_text));
    let plan_path = session.plan_path().to_path_buf();
    assert_eq!(std::fs::read_to_string(&plan_path).unwrap(), plan_text);

    let requests = broker.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].tool_name, "exit_plan_mode");
    assert_eq!(requests[0].call_id, "call_exit");
    assert_eq!(requests[0].arguments, json!({"plan": plan_text}));
    assert_eq!(requests[0].mode, PermissionMode::new("default"));

    let results = tool_results(&session);
    assert_eq!(results.len(), 2);
    assert!(!results[1].1, "{}", results[1].2);
    assert!(
        results[1].2.contains(&format!(
            "plan saved to {}; plan mode disabled",
            plan_path.display()
        )),
        "{}",
        results[1].2
    );

    assert_eq!(
        run_turn(&mut session, "next").await,
        AgentEndReason::Completed
    );
    let modeled = provider.requests();
    assert_eq!(modeled.len(), 4);
    assert_plan_context(&modeled[3], plan_text);
    let loaded = session.load_session().unwrap();
    let snapshot = latest_prompt_snapshot(&loaded).unwrap().unwrap();
    assert!(!snapshot.prompt.contains(plan_text));
}

#[tokio::test]
async fn plan_persists_across_compaction_and_resume() {
    let (_dir, workspace) = make_workspace();
    let plan_text = "# Persisted\nbody";
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_text("one"),
        assistant_text("two"),
        assistant_call("call_enter", "enter_plan_mode", json!({})),
        assistant_call("call_exit", "exit_plan_mode", json!({"plan": plan_text})),
        assistant_text("done"),
        assistant_text("summary text"),
        assistant_text("after compact"),
    ]));
    let mut session =
        CodingSession::new_with_provider(&workspace, test_config(), provider.clone()).unwrap();
    let broker = RecordingBroker::new(PermissionDecision::allow());
    install_broker(&mut session, &broker);

    // Two older turns give forced compaction something to summarize while the
    // newest keep-turns window stays intact.
    assert_eq!(
        run_turn(&mut session, "first").await,
        AgentEndReason::Completed
    );
    assert_eq!(
        run_turn(&mut session, "second").await,
        AgentEndReason::Completed
    );
    assert_eq!(
        run_turn(&mut session, "do plan").await,
        AgentEndReason::Completed
    );
    assert_eq!(session.plan_contents().as_deref(), Some(plan_text));
    assert!(!session.is_plan_mode());

    let compacted = session.compact(true).await.unwrap();
    assert!(
        compacted.is_some(),
        "forced compaction should produce an entry"
    );
    assert_eq!(session.plan_contents().as_deref(), Some(plan_text));
    assert!(!session.is_plan_mode());

    assert_eq!(
        run_turn(&mut session, "after compact").await,
        AgentEndReason::Completed
    );
    let requests = provider.requests();
    assert_eq!(requests.len(), 7);
    assert_plan_context(&requests[6], plan_text);
    let loaded = session.load_session().unwrap();
    let snapshot = latest_prompt_snapshot(&loaded).unwrap().unwrap();
    assert!(
        !snapshot.sections.iter().any(|section| section.id == "plan"),
        "plan must stay out of S0 snapshot after compaction"
    );

    let session_id = session.session_id().to_string();
    let resumed_provider = Arc::new(ScriptedProvider::new(vec![assistant_text("resumed")]));
    let mut resumed = CodingSession::resume_with_provider(
        &workspace,
        test_config(),
        &session_id,
        resumed_provider.clone(),
    )
    .unwrap();
    assert!(!resumed.is_plan_mode());
    assert_eq!(resumed.plan_contents().as_deref(), Some(plan_text));

    assert_eq!(
        run_turn(&mut resumed, "resume").await,
        AgentEndReason::Completed
    );
    let resumed_requests = resumed_provider.requests();
    assert_eq!(resumed_requests.len(), 1);
    assert_plan_context(&resumed_requests[0], plan_text);
    let resumed_loaded = resumed.load_session().unwrap();
    let resumed_snapshot = latest_prompt_snapshot(&resumed_loaded).unwrap().unwrap();
    assert!(
        !resumed_snapshot
            .sections
            .iter()
            .any(|section| section.id == "plan")
    );
}

// ---------------------------------------------------------------------------
// REPL slash commands and approval flow
// ---------------------------------------------------------------------------

#[tokio::test]
async fn repl_mode_and_plan_commands() {
    let (_dir, workspace) = make_workspace();
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_call("call_enter", "enter_plan_mode", json!({})),
        assistant_text("entered"),
    ]));
    let mut session =
        CodingSession::new_with_provider(&workspace, test_config(), provider).unwrap();

    assert_eq!(
        handle_command(&mut session, "/mode").await.unwrap(),
        CommandAction::Output("permission mode: bypass".to_string())
    );
    let invalid_mode = handle_command(&mut session, "/mode bogus")
        .await
        .unwrap_err();
    assert!(
        invalid_mode
            .to_string()
            .contains("unknown permission mode: bogus"),
        "{invalid_mode}"
    );
    assert_eq!(session.permission_mode(), &PermissionMode::new("bypass"));
    assert_eq!(
        handle_command(&mut session, "/mode accept-edits")
            .await
            .unwrap(),
        CommandAction::Output("permission mode set to accept-edits".to_string())
    );
    assert_eq!(
        session.permission_mode(),
        &PermissionMode::new("accept-edits")
    );
    assert_eq!(
        handle_command(&mut session, "/mode").await.unwrap(),
        CommandAction::Output("permission mode: accept-edits".to_string())
    );

    let plan_path = session.plan_path().display().to_string();
    assert_eq!(
        handle_command(&mut session, "/plan").await.unwrap(),
        CommandAction::Output(format!("no plan yet ({plan_path})"))
    );

    assert_eq!(
        run_turn(&mut session, "plan it").await,
        AgentEndReason::Completed
    );
    assert!(session.is_plan_mode());
    assert_eq!(
        handle_command(&mut session, "/mode").await.unwrap(),
        CommandAction::Output("permission mode: accept-edits (plan mode active)".to_string())
    );

    let session_plan_path = session.plan_path().to_path_buf();
    std::fs::create_dir_all(session_plan_path.parent().unwrap()).unwrap();
    std::fs::write(&session_plan_path, "# My plan\n- step").unwrap();
    assert_eq!(
        handle_command(&mut session, "/plan").await.unwrap(),
        CommandAction::Output(format!("plan ({plan_path}):\n# My plan\n- step"))
    );

    let usage_text = usage();
    for needle in [
        "/mode [name]",
        "/plan",
        "/thinking [level]",
        "/cost",
        "/ext",
    ] {
        assert!(
            usage_text.contains(needle),
            "usage missing `{needle}`: {usage_text}"
        );
    }
    assert_eq!(
        handle_command(&mut session, "/bogus").await.unwrap(),
        CommandAction::Output(
            "unknown command: /bogus; commands: /model /new /sessions /fork /compact /mode /thinking /cost /plan /mcp /init /ext /quit; prompt templates are also available as /<name> [args]"
                .to_string()
        )
    );
}

#[tokio::test]
async fn repl_approval_allow_persists_pending_and_resolved_entries() {
    let (_dir, workspace) = make_workspace();
    let provider: Arc<dyn ModelProvider> = Arc::new(ScriptedProvider::new(vec![
        assistant_call("call_bash", "bash", json!({"command": "echo hi"})),
        assistant_text("done"),
    ]));
    let (session_id, output) = run_repl_lines(
        &workspace,
        config_with_mode("default"),
        provider,
        &["run bash", "y", "/quit"],
    )
    .await;

    assert!(
        output.contains("approve tool bash {\"command\":\"echo hi\"}? [y/N/a]"),
        "missing approval prompt:\n{output}"
    );
    assert!(
        output.contains("(approved)"),
        "missing approval confirmation:\n{output}"
    );
    assert!(output.contains("hi"), "bash output missing:\n{output}");

    let (loaded, entries) = load_entries(&workspace, &session_id);
    let ((pending_index, pending), (resolved_index, resolution)) = interaction_entries(&entries);
    assert!(pending_index < resolved_index);
    match &pending.kind {
        InteractionKind::ToolApproval {
            call_id,
            tool_name,
            arguments,
            ..
        } => {
            assert_eq!(call_id, "call_bash");
            assert_eq!(tool_name, "bash");
            assert_eq!(arguments, &json!({"command": "echo hi"}));
        }
        other => panic!("unexpected interaction kind: {other:?}"),
    }
    assert_eq!(resolution, InteractionResolution::Approved);
    assert!(
        loom_session::pending_interactions(&loaded)
            .unwrap()
            .is_empty()
    );
    let results = results_from_messages(&loaded.project().unwrap());
    assert_eq!(results.len(), 1);
    assert!(!results[0].1, "{}", results[0].2);
    assert!(results[0].2.contains("hi"), "{}", results[0].2);
}

#[tokio::test]
async fn repl_approval_deny_resolves_interaction_and_blocks_tool() {
    let (_dir, workspace) = make_workspace();
    let provider: Arc<dyn ModelProvider> = Arc::new(ScriptedProvider::new(vec![
        assistant_call("call_bash", "bash", json!({"command": "touch marker.txt"})),
        assistant_text("done"),
    ]));
    let (session_id, output) = run_repl_lines(
        &workspace,
        config_with_mode("default"),
        provider,
        &["run bash", "n", "/quit"],
    )
    .await;

    assert!(
        output.contains("approve tool bash {\"command\":\"touch marker.txt\"}? [y/N/a]"),
        "missing approval prompt:\n{output}"
    );
    assert!(
        output.contains("(denied)"),
        "missing denial confirmation:\n{output}"
    );
    assert!(!workspace.join("marker.txt").exists());

    let (loaded, entries) = load_entries(&workspace, &session_id);
    let ((_, _), (_, resolution)) = interaction_entries(&entries);
    assert_eq!(
        resolution,
        InteractionResolution::denied(Some("denied by user".to_string()))
    );
    assert!(
        loom_session::pending_interactions(&loaded)
            .unwrap()
            .is_empty()
    );
    let results = results_from_messages(&loaded.project().unwrap());
    assert_eq!(results.len(), 1);
    assert!(results[0].1);
    assert!(
        results[0].2.contains("tool call denied: denied by user"),
        "{}",
        results[0].2
    );
}

#[tokio::test]
async fn repl_approval_eof_denies_with_no_input_available() {
    let (_dir, workspace) = make_workspace();
    let provider: Arc<dyn ModelProvider> = Arc::new(ScriptedProvider::new(vec![
        assistant_call("call_bash", "bash", json!({"command": "echo hi"})),
        assistant_text("done"),
    ]));
    let (session_id, output) = run_repl_lines(
        &workspace,
        config_with_mode("default"),
        provider,
        &["run bash"],
    )
    .await;

    assert!(
        output.contains("approve tool bash {\"command\":\"echo hi\"}? [y/N/a]"),
        "missing approval prompt:\n{output}"
    );

    let (loaded, entries) = load_entries(&workspace, &session_id);
    let ((_, _), (_, resolution)) = interaction_entries(&entries);
    assert_eq!(
        resolution,
        InteractionResolution::denied(Some("no input available for approval".to_string()))
    );
    assert!(
        loom_session::pending_interactions(&loaded)
            .unwrap()
            .is_empty()
    );
    let results = results_from_messages(&loaded.project().unwrap());
    assert_eq!(results.len(), 1);
    assert!(results[0].1);
    assert!(
        results[0]
            .2
            .contains("tool call denied: no input available for approval"),
        "{}",
        results[0].2
    );
}
