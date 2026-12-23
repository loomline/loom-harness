use loom_testing::ScriptedProvider;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;

use loom_coding_agent::config::{Config, ModelOverride, PermissionRuleConfig, SubagentSettings};
use loom_coding_agent::session::CodingSession;
use loom_core::{
    AgentEndReason, CancellationToken, ContentBlock, ErrorKind, LoomError, Message, ModelEvent,
    Role, StopReason, Usage,
};
use loom_session::EntryKind;
use loom_subagent::SubagentLimits;
use serde_json::{Value, json};
use tempfile::tempdir;

fn test_config() -> Config {
    let mut config = Config {
        model: Some("test-model".to_string()),
        provider: Some("openai".to_string()),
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

fn text_of(message: &Message) -> String {
    message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn tool_result_text(content: &[ContentBlock]) -> String {
    content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

struct ToolOutcome {
    tool_name: Option<String>,
    text: String,
    is_error: bool,
}

fn projected_tool_results(session: &CodingSession) -> Vec<ToolOutcome> {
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
            {
                results.push(ToolOutcome {
                    tool_name: tool_name.clone(),
                    text: tool_result_text(content),
                    is_error: *is_error,
                });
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

async fn run(session: &mut CodingSession, input: &str) -> AgentEndReason {
    session
        .run_turn(input, CancellationToken::new(), &mut |_| {})
        .await
        .unwrap()
}

fn make_workspace() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    (dir, workspace)
}

fn git(workspace: &Path, args: &[&str]) {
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
}

#[test]
fn subagent_settings_parse_merge_and_resolve() {
    let parsed: Config = toml::from_str(
        r#"
[subagent]
max_concurrent = 2
"#,
    )
    .unwrap();
    assert_eq!(
        parsed.subagent,
        SubagentSettings {
            max_concurrent: Some(2),
            max_turns: None,
            max_depth: None,
            timeout_ms: None,
            worktree_cleanup: None,
            child_session_cleanup: None,
            default_background: None,
            max_background_children: None,
            budget: None,
        }
    );
    assert_eq!(
        parsed.subagent.resolved(),
        SubagentLimits {
            max_concurrent: 2,
            max_turns: 20,
            max_depth: 1,
        }
    );
    assert_eq!(
        SubagentSettings::default().resolved(),
        SubagentLimits {
            max_concurrent: 4,
            max_turns: 20,
            max_depth: 1,
        }
    );

    let base = Config {
        trust_project: true,
        subagent: SubagentSettings {
            max_concurrent: Some(2),
            max_turns: Some(5),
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
    let overlay = Config {
        trust_project: true,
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
    assert_eq!(
        merged.subagent,
        SubagentSettings {
            max_concurrent: Some(1),
            max_turns: Some(5),
            max_depth: None,
            timeout_ms: None,
            worktree_cleanup: None,
            child_session_cleanup: None,
            default_background: None,
            max_background_children: None,
            budget: None,
        }
    );
    let reverse = overlay.merged_with(&base);
    assert_eq!(
        reverse.subagent,
        SubagentSettings {
            max_concurrent: Some(2),
            max_turns: Some(5),
            max_depth: None,
            timeout_ms: None,
            worktree_cleanup: None,
            child_session_cleanup: None,
            default_background: None,
            max_background_children: None,
            budget: None,
        }
    );
}

#[tokio::test]
async fn delegate_runs_fresh_child_with_restricted_tools_and_persists_session() {
    let (_dir, workspace) = make_workspace();
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_calls(vec![(
            "call_delegate",
            "delegate",
            json!({"prompt": "do X"}),
        )]),
        assistant_text("child done"),
        assistant_text("parent done"),
    ]));
    let mut session =
        CodingSession::new_with_provider(&workspace, test_config(), provider.clone()).unwrap();
    let parent_id = session.session_id().to_string();

    assert_eq!(
        run(&mut session, "please delegate").await,
        AgentEndReason::Completed
    );
    let results = projected_tool_results(&session);
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].tool_name.as_deref(), Some("delegate"));
    assert!(!results[0].is_error, "{}", results[0].text);
    assert!(
        results[0].text.contains("child done"),
        "{}",
        results[0].text
    );
    assert!(results[0].text.contains("subagent session: "));

    let child_id = child_session_id(&results[0].text);
    assert_ne!(child_id, parent_id);
    let projected = session.project().unwrap();
    let last_assistant = projected
        .iter()
        .rev()
        .find(|message| message.role == Role::Assistant)
        .expect("parent final assistant message");
    assert!(text_of(last_assistant).contains("parent done"));

    let child = session.store().load(&child_id).unwrap();
    let metadata = child
        .entries
        .iter()
        .find_map(|entry| match &entry.kind {
            EntryKind::Custom {
                namespace: Some(namespace),
                data,
            } if namespace == "subagent" => Some(data),
            _ => None,
        })
        .expect("child session has subagent metadata");
    assert_eq!(metadata["parent_session_id"], json!(parent_id));
    assert_eq!(metadata["mode"], json!("fresh"));
    assert_eq!(metadata["worktree"], json!(false));
    assert!(
        child
            .entries
            .iter()
            .any(|entry| matches!(&entry.kind, EntryKind::ModelChange { .. }))
    );
    assert!(
        child
            .entries
            .iter()
            .any(|entry| matches!(&entry.kind, EntryKind::PromptSnapshot { .. }))
    );
    let child_messages: Vec<&Message> = child
        .entries
        .iter()
        .filter_map(|entry| match &entry.kind {
            EntryKind::Message { message } => Some(message),
            _ => None,
        })
        .collect();
    assert!(
        child_messages
            .iter()
            .any(|message| message.role == Role::User && text_of(message) == "do X")
    );
    assert!(child_messages.iter().any(|message| {
        message.role == Role::Assistant && text_of(message).contains("child done")
    }));

    let requests = provider.requests();
    assert_eq!(requests.len(), 3);
    let child_tools: Vec<String> = requests[1]
        .tools
        .iter()
        .map(|tool| tool.name.clone())
        .collect();
    assert_eq!(
        child_tools,
        vec![
            "read",
            "write",
            "edit",
            "bash",
            "glob",
            "grep",
            "context_read",
            "tool_search",
            "respond_to_coordinator"
        ]
    );
    assert!(!child_tools.contains(&"delegate".to_string()));
    assert!(!child_tools.contains(&"ask_user".to_string()));
    assert!(!child_tools.iter().any(|name| name.contains("plan")));
    let child_system = requests[1].system.as_deref().unwrap_or_default();
    assert!(
        child_system.to_lowercase().contains("subagent"),
        "{child_system}"
    );
    assert_eq!(requests[1].model, "test-model");
}

#[tokio::test]
async fn delegate_worktree_isolates_writes_and_reports_diff() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("repo");
    std::fs::create_dir_all(&workspace).unwrap();
    git(&workspace, &["init", "-q"]);
    git(&workspace, &["config", "user.email", "test@example.com"]);
    git(&workspace, &["config", "user.name", "Test User"]);
    std::fs::write(workspace.join("README.txt"), "seed").unwrap();
    git(&workspace, &["add", "README.txt"]);
    git(&workspace, &["commit", "-q", "-m", "init"]);

    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_calls(vec![(
            "call_delegate",
            "delegate",
            json!({"prompt": "write", "worktree": true}),
        )]),
        assistant_calls(vec![(
            "call_write",
            "write",
            json!({"path": "new.txt", "content": "hi"}),
        )]),
        assistant_text("wrote"),
        assistant_text("done"),
    ]));
    let mut session =
        CodingSession::new_with_provider(&workspace, test_config(), provider.clone()).unwrap();

    assert_eq!(
        run(&mut session, "delegate in worktree").await,
        AgentEndReason::Completed
    );
    let results = projected_tool_results(&session);
    assert_eq!(results.len(), 1);
    assert!(!results[0].is_error, "{}", results[0].text);
    assert!(results[0].text.contains("wrote"), "{}", results[0].text);
    assert!(results[0].text.contains("worktree:"), "{}", results[0].text);
    assert!(results[0].text.contains("new.txt"), "{}", results[0].text);
    assert!(results[0].text.contains("--- subagent diff ---"));
    assert!(!workspace.join("new.txt").exists());

    let child_id = child_session_id(&results[0].text);
    let worktree_file = workspace
        .join(".loom")
        .join("worktrees")
        .join(&child_id)
        .join("new.txt");
    assert!(worktree_file.exists(), "{}", worktree_file.display());
    assert_eq!(std::fs::read_to_string(&worktree_file).unwrap(), "hi");
    assert!(runtime_worktree_registered(&workspace, &child_id));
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

#[tokio::test]
async fn delegate_child_error_becomes_tool_error_and_parent_continues() {
    let (_dir, workspace) = make_workspace();
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_calls(vec![(
            "call_delegate",
            "delegate",
            json!({"prompt": "fail"}),
        )]),
        vec![ModelEvent::Error(LoomError::new(
            ErrorKind::InvalidRequest,
            "child boom",
        ))],
        assistant_text("recovered"),
    ]));
    let mut session =
        CodingSession::new_with_provider(&workspace, test_config(), provider.clone()).unwrap();

    assert_eq!(
        run(&mut session, "delegate failing work").await,
        AgentEndReason::Completed
    );
    let results = projected_tool_results(&session);
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].tool_name.as_deref(), Some("delegate"));
    assert!(results[0].is_error);
    assert!(
        results[0].text.contains("delegation failed:"),
        "{}",
        results[0].text
    );
    assert!(
        results[0].text.contains("child boom"),
        "{}",
        results[0].text
    );
    let projected = session.project().unwrap();
    let last_assistant = projected
        .iter()
        .rev()
        .find(|message| message.role == Role::Assistant)
        .expect("parent final assistant message");
    assert!(text_of(last_assistant).contains("recovered"));
}

#[tokio::test]
async fn concurrent_delegations_are_bounded_by_config_limits() {
    let (_dir, workspace) = make_workspace();
    let mut config: Config = toml::from_str(
        r#"
model = "test-model"
provider = "openai"

[subagent]
max_concurrent = 1
max_turns = 2
"#,
    )
    .unwrap();
    config.models.insert(
        "test-model".to_string(),
        ModelOverride {
            provider: Some("openai".to_string()),
            context_window: None,
            max_output_tokens: None,
            ..Default::default()
        },
    );
    assert_eq!(
        config.subagent.resolved(),
        SubagentLimits {
            max_concurrent: 1,
            max_turns: 2,
            max_depth: 1,
        }
    );

    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_calls(vec![
            ("call_one", "delegate", json!({"prompt": "one"})),
            ("call_two", "delegate", json!({"prompt": "two"})),
        ]),
        assistant_text("child one"),
        assistant_text("child two"),
        assistant_text("parent done"),
    ]));
    let mut session =
        CodingSession::new_with_provider(&workspace, config, provider.clone()).unwrap();

    assert_eq!(
        run(&mut session, "delegate twice").await,
        AgentEndReason::Completed
    );
    let results: Vec<ToolOutcome> = projected_tool_results(&session)
        .into_iter()
        .filter(|result| result.tool_name.as_deref() == Some("delegate"))
        .collect();
    assert_eq!(results.len(), 2);
    for result in &results {
        assert!(!result.is_error, "{}", result.text);
        assert!(
            result.text.contains("subagent session: "),
            "{}",
            result.text
        );
    }
    assert_eq!(provider.requests().len(), 4);
    assert_eq!(session.sessions().unwrap().len(), 3);
}

#[tokio::test]
async fn delegate_worktree_handles_relative_workspace_path() {
    let cwd = std::env::current_dir().unwrap();
    let base = cwd.join("target");
    std::fs::create_dir_all(&base).unwrap();
    let dir = tempfile::Builder::new()
        .prefix("subagent-relative-")
        .tempdir_in(&base)
        .unwrap();
    let workspace = dir.path().join("repo");
    std::fs::create_dir_all(&workspace).unwrap();
    git(&workspace, &["init", "-q"]);
    git(&workspace, &["config", "user.email", "test@example.com"]);
    git(&workspace, &["config", "user.name", "Test User"]);
    std::fs::write(workspace.join("README.txt"), "seed").unwrap();
    git(&workspace, &["add", "README.txt"]);
    git(&workspace, &["commit", "-q", "-m", "init"]);

    let relative = workspace.strip_prefix(&cwd).unwrap().to_path_buf();
    assert!(relative.is_relative());
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_calls(vec![(
            "call_delegate",
            "delegate",
            json!({"prompt": "write", "worktree": true}),
        )]),
        assistant_calls(vec![(
            "call_write",
            "write",
            json!({"path": "new.txt", "content": "hi"}),
        )]),
        assistant_text("wrote"),
        assistant_text("done"),
    ]));
    let mut session =
        CodingSession::new_with_provider(&relative, test_config(), provider.clone()).unwrap();

    assert_eq!(
        run(&mut session, "delegate in worktree").await,
        AgentEndReason::Completed
    );
    let results = projected_tool_results(&session);
    assert_eq!(results.len(), 1);
    assert!(!results[0].is_error, "{}", results[0].text);
    assert!(results[0].text.contains("wrote"), "{}", results[0].text);
    assert!(results[0].text.contains("new.txt"), "{}", results[0].text);
    let child_id = child_session_id(&results[0].text);
    let worktree_file = workspace
        .join(".loom")
        .join("worktrees")
        .join(&child_id)
        .join("new.txt");
    assert!(worktree_file.exists(), "{}", worktree_file.display());
    assert_eq!(std::fs::read_to_string(&worktree_file).unwrap(), "hi");
    assert!(runtime_worktree_registered(&workspace, &child_id));
    let expected_worktree = workspace.join(".loom").join("worktrees").join(&child_id);
    let expected_canonical = std::fs::canonicalize(&expected_worktree).unwrap();
    let registered = worktree_list_paths(&workspace);
    assert!(
        registered
            .iter()
            .any(|path| std::fs::canonicalize(path).ok() == Some(expected_canonical.clone())),
        "expected registered worktree {} in {registered:?}",
        expected_worktree.display()
    );
    let nested = workspace
        .join(&relative)
        .join(".loom")
        .join("worktrees")
        .join(&child_id);
    assert!(!nested.exists(), "nested worktree at {}", nested.display());
}

fn worktree_list_paths(workspace: &Path) -> Vec<std::path::PathBuf> {
    let output = Command::new("git")
        .arg("-C")
        .arg(workspace)
        .args(["worktree", "list", "--porcelain"])
        .output()
        .expect("git runs");
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| line.strip_prefix("worktree ").map(std::path::PathBuf::from))
        .collect()
}

#[tokio::test]
async fn delegate_worktree_reports_staging_failure_warning() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("repo");
    std::fs::create_dir_all(&workspace).unwrap();
    git(&workspace, &["init", "-q"]);
    git(&workspace, &["config", "user.email", "test@example.com"]);
    git(&workspace, &["config", "user.name", "Test User"]);
    std::fs::write(workspace.join("README.txt"), "seed").unwrap();
    git(&workspace, &["add", "README.txt"]);
    git(&workspace, &["commit", "-q", "-m", "init"]);

    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_calls(vec![(
            "call_delegate",
            "delegate",
            json!({"prompt": "lock", "worktree": true}),
        )]),
        assistant_calls(vec![(
            "call_lock",
            "bash",
            json!({"command": r#"touch "$(git rev-parse --absolute-git-dir)/loom-diff-index.lock""#}),
        )]),
        assistant_text("locked"),
        assistant_text("done"),
    ]));
    let mut session =
        CodingSession::new_with_provider(&workspace, test_config(), provider.clone()).unwrap();

    assert_eq!(
        run(&mut session, "delegate in worktree").await,
        AgentEndReason::Completed
    );
    let results = projected_tool_results(&session);
    assert_eq!(results.len(), 1);
    assert!(!results[0].is_error, "{}", results[0].text);
    assert!(results[0].text.contains("locked"), "{}", results[0].text);
    assert!(
        results[0].text.contains("warning: git add -A failed"),
        "{}",
        results[0].text
    );
    assert!(
        results[0].text.contains("--- subagent diff ---"),
        "{}",
        results[0].text
    );
}

#[tokio::test]
async fn delegate_keeps_last_non_empty_assistant_text() {
    let (_dir, workspace) = make_workspace();
    std::fs::write(workspace.join("README.txt"), "seed").unwrap();
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_calls(vec![(
            "call_delegate",
            "delegate",
            json!({"prompt": "work"}),
        )]),
        vec![ModelEvent::Message(Message {
            provenance: None,
            provider: None,
            model: None,
            role: Role::Assistant,
            content: vec![
                ContentBlock::text("useful answer"),
                ContentBlock::tool_call("call_read", "read", json!({"path": "README.txt"})),
            ],
            stop_reason: Some(StopReason::ToolUse),
            usage: Some(Usage::default()),
        })],
        assistant_text(""),
        assistant_text("parent done"),
    ]));
    let mut session =
        CodingSession::new_with_provider(&workspace, test_config(), provider.clone()).unwrap();

    assert_eq!(
        run(&mut session, "delegate work").await,
        AgentEndReason::Completed
    );
    let results = projected_tool_results(&session);
    assert_eq!(results.len(), 1);
    assert!(!results[0].is_error, "{}", results[0].text);
    assert!(
        results[0].text.contains("useful answer"),
        "{}",
        results[0].text
    );
}

#[tokio::test]
async fn delegate_model_change_records_logical_provider() {
    let (_dir, workspace) = make_workspace();
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_calls(vec![(
            "call_delegate",
            "delegate",
            json!({"prompt": "check"}),
        )]),
        assistant_text("child done"),
        assistant_text("parent done"),
    ]));
    let mut session =
        CodingSession::new_with_provider(&workspace, test_config(), provider.clone()).unwrap();

    assert_eq!(
        run(&mut session, "delegate").await,
        AgentEndReason::Completed
    );
    let results = projected_tool_results(&session);
    assert_eq!(results.len(), 1);
    assert!(!results[0].is_error, "{}", results[0].text);
    let child_id = child_session_id(&results[0].text);
    let child = session.store().load(&child_id).unwrap();
    let provider_name = child
        .entries
        .iter()
        .find_map(|entry| match &entry.kind {
            EntryKind::ModelChange { provider, .. } => provider.clone(),
            _ => None,
        })
        .expect("child session has a model change entry");
    assert_eq!(provider_name, "openai");
}

#[tokio::test]
async fn empty_delegate_prompt_returns_tool_error_without_child_session() {
    let (_dir, workspace) = make_workspace();
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_calls(vec![("call_delegate", "delegate", json!({"prompt": "  "}))]),
        assistant_text("parent done"),
    ]));
    let mut session =
        CodingSession::new_with_provider(&workspace, test_config(), provider.clone()).unwrap();

    assert_eq!(
        run(&mut session, "empty delegation").await,
        AgentEndReason::Completed
    );
    let results = projected_tool_results(&session);
    assert_eq!(results.len(), 1);
    assert!(results[0].is_error);
    assert!(
        results[0]
            .text
            .contains("delegation prompt must not be empty"),
        "{}",
        results[0].text
    );
    assert_eq!(session.sessions().unwrap().len(), 1);
    assert_eq!(provider.requests().len(), 2);
}

#[tokio::test]
async fn delegate_child_prompt_respects_parent_session_workspace_trust() {
    let (_dir, workspace) = make_workspace();
    std::fs::write(
        workspace.join("SYSTEM.md"),
        "Workspace system marker TRUSTED-SYSTEM-MARKER.\n",
    )
    .unwrap();
    std::fs::write(
        workspace.join("AGENTS.md"),
        "Workspace agents marker TRUSTED-AGENTS-MARKER.\n",
    )
    .unwrap();

    let script = || {
        Arc::new(ScriptedProvider::new(vec![
            assistant_calls(vec![(
                "call_delegate",
                "delegate",
                json!({"prompt": "child task"}),
            )]),
            assistant_text("child done"),
            assistant_text("parent done"),
        ]))
    };
    let trusted_provider = script();
    let untrusted_provider = script();
    let mut trusted_config = test_config();
    trusted_config.trust_project = true;
    let untrusted_config = test_config();
    assert!(!untrusted_config.trust_project);

    // Create the untrusted session first, then the trusted one so the
    // process-global trust record is overwritten with `true`; the untrusted
    // session must still produce an untrusted request and child prompt.
    let mut untrusted =
        CodingSession::new_with_provider(&workspace, untrusted_config, untrusted_provider.clone())
            .unwrap();
    let mut trusted =
        CodingSession::new_with_provider(&workspace, trusted_config, trusted_provider.clone())
            .unwrap();

    assert_eq!(
        run(&mut untrusted, "delegate").await,
        AgentEndReason::Completed
    );
    let untrusted_requests = untrusted_provider.requests();
    assert_eq!(untrusted_requests.len(), 3);
    let untrusted_parent = untrusted_requests[0].system.as_deref().unwrap_or_default();
    let untrusted_child = untrusted_requests[1].system.as_deref().unwrap_or_default();
    assert!(
        !untrusted_child.contains("TRUSTED-SYSTEM-MARKER"),
        "{untrusted_child}"
    );
    assert!(
        untrusted_child.contains("TRUSTED-AGENTS-MARKER"),
        "{untrusted_child}"
    );
    assert!(
        !untrusted_parent.contains("TRUSTED-SYSTEM-MARKER"),
        "{untrusted_parent}"
    );

    assert_eq!(
        run(&mut trusted, "delegate").await,
        AgentEndReason::Completed
    );
    let trusted_requests = trusted_provider.requests();
    assert_eq!(trusted_requests.len(), 3);
    let trusted_parent = trusted_requests[0].system.as_deref().unwrap_or_default();
    let trusted_child = trusted_requests[1].system.as_deref().unwrap_or_default();
    assert!(
        trusted_child.contains("TRUSTED-SYSTEM-MARKER"),
        "{trusted_child}"
    );
    assert!(
        trusted_child.contains("TRUSTED-AGENTS-MARKER"),
        "{trusted_child}"
    );
    assert!(
        trusted_parent.contains("TRUSTED-SYSTEM-MARKER"),
        "{trusted_parent}"
    );
}

fn child_tool_result_text(session: &CodingSession, child_id: &str) -> String {
    let child = session.store().load(child_id).unwrap();
    let projected = child.project().unwrap();
    projected
        .iter()
        .filter(|message| message.role == Role::Tool)
        .flat_map(|message| message.content.iter())
        .filter_map(|block| match block {
            ContentBlock::ToolResult { content, .. } => Some(tool_result_text(content)),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[tokio::test]
async fn delegate_child_keeps_parent_ask_rule_and_fails_closed_without_broker() {
    let (_dir, workspace) = make_workspace();
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_calls(vec![(
            "call_delegate",
            "delegate",
            json!({"prompt": "run shell"}),
        )]),
        assistant_calls(vec![(
            "call_bash",
            "bash",
            json!({"command": "touch blocked-by-ask.txt"}),
        )]),
        assistant_text("child done"),
        assistant_text("parent done"),
    ]));
    let mut config = test_config();
    // Default config resolves to bypass mode; the explicit ask rule must still
    // stay ask for the child instead of being widened by bypass.
    assert!(config.permission_mode.is_none());
    config.permissions.rules = vec![PermissionRuleConfig {
        action: "ask".to_string(),
        tool: "bash".to_string(),
        command: Some("touch *".to_string()),
        reason: Some("confirm shell".to_string()),
        ..PermissionRuleConfig::default()
    }];
    let mut session =
        CodingSession::new_with_provider(&workspace, config, provider.clone()).unwrap();

    assert_eq!(
        run(&mut session, "delegate shell").await,
        AgentEndReason::Completed
    );
    let results = projected_tool_results(&session);
    assert_eq!(results.len(), 1);
    assert!(!results[0].is_error, "{}", results[0].text);
    assert!(
        results[0].text.contains("child done"),
        "{}",
        results[0].text
    );
    assert!(
        !workspace.join("blocked-by-ask.txt").exists(),
        "child executed a tool matching the parent ask rule without approval"
    );
    let child_id = child_session_id(&results[0].text);
    let child_results = child_tool_result_text(&session, &child_id);
    assert!(
        child_results.contains("tool call denied: approval required: confirm shell"),
        "{child_results}"
    );
}

#[tokio::test]
async fn delegate_child_inherits_parent_plan_mode_restrictions() {
    let (_dir, workspace) = make_workspace();
    std::fs::write(workspace.join("README.txt"), "seed").unwrap();
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_calls(vec![
            ("call_enter", "enter_plan_mode", json!({})),
            ("call_delegate", "delegate", json!({"prompt": "mutate"})),
        ]),
        assistant_calls(vec![
            (
                "call_write",
                "write",
                json!({"path": "notes.txt", "content": "nope"}),
            ),
            (
                "call_edit",
                "edit",
                json!({"path": "README.txt", "old_string": "seed", "new_string": "changed"}),
            ),
            ("call_bash", "bash", json!({"command": "touch marker.txt"})),
        ]),
        assistant_text("child done"),
        assistant_text("parent done"),
    ]));
    let mut session =
        CodingSession::new_with_provider(&workspace, test_config(), provider.clone()).unwrap();

    assert_eq!(
        run(&mut session, "enter plan and delegate").await,
        AgentEndReason::Completed
    );
    assert!(session.is_plan_mode(), "parent should be in plan mode");
    let results = projected_tool_results(&session);
    let delegate = results
        .iter()
        .find(|result| result.tool_name.as_deref() == Some("delegate"))
        .expect("delegate result");
    assert!(!delegate.is_error, "{}", delegate.text);
    assert!(delegate.text.contains("child done"), "{}", delegate.text);
    assert!(!workspace.join("notes.txt").exists());
    assert!(!workspace.join("marker.txt").exists());
    assert_eq!(
        std::fs::read_to_string(workspace.join("README.txt")).unwrap(),
        "seed"
    );
    let child_id = child_session_id(&delegate.text);
    let child_results = child_tool_result_text(&session, &child_id);
    assert!(
        child_results.contains("plan mode is read-only"),
        "{child_results}"
    );
}

#[tokio::test]
async fn delegate_child_keeps_parent_deny_rule() {
    let (_dir, workspace) = make_workspace();
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_calls(vec![(
            "call_delegate",
            "delegate",
            json!({"prompt": "run shell"}),
        )]),
        assistant_calls(vec![(
            "call_bash",
            "bash",
            json!({"command": "touch blocked-by-deny.txt"}),
        )]),
        assistant_text("child done"),
        assistant_text("parent done"),
    ]));
    let mut config = test_config();
    config.permissions.rules = vec![PermissionRuleConfig {
        action: "deny".to_string(),
        tool: "bash".to_string(),
        command: Some("touch *".to_string()),
        reason: Some("no touch".to_string()),
        ..PermissionRuleConfig::default()
    }];
    let mut session =
        CodingSession::new_with_provider(&workspace, config, provider.clone()).unwrap();

    assert_eq!(
        run(&mut session, "delegate shell").await,
        AgentEndReason::Completed
    );
    let results = projected_tool_results(&session);
    assert_eq!(results.len(), 1);
    assert!(!results[0].is_error, "{}", results[0].text);
    assert!(
        !workspace.join("blocked-by-deny.txt").exists(),
        "child executed a tool matching the parent deny rule"
    );
    let child_id = child_session_id(&results[0].text);
    let child_results = child_tool_result_text(&session, &child_id);
    assert!(
        child_results.contains("tool call denied: no touch"),
        "{child_results}"
    );
}

#[tokio::test]
async fn delegate_tool_declares_parallel_mutating_metadata() {
    use loom_core::ExecutionMode;

    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let session = CodingSession::new_with_provider(&workspace, test_config(), provider).unwrap();
    let delegate = session
        .toolkit()
        .all_tools()
        .into_iter()
        .find(|tool| tool.name() == "delegate")
        .expect("delegate tool");
    assert!(!delegate.is_read_only());
    assert_eq!(delegate.execution_mode(), ExecutionMode::Parallel);
    assert!(delegate.is_concurrency_safe());
}
