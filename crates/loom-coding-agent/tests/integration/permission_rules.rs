use loom_testing::ScriptedProvider;
use std::cell::RefCell;
use std::io::Write;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use futures::stream;
use loom_coding_agent::config::{Config, ModelOverride, PermissionRuleConfig, permission_rules};
use loom_coding_agent::repl::run_repl_with_lines_mode;
use loom_coding_agent::session::{CodingSession, sessions_dir};
use loom_core::{
    AgentEndReason, AgentEvent, CancellationToken, ContentBlock, Message, ModelEvent,
    PermissionDecision, Role, StopReason,
};
use loom_policy::PermissionRule;
use loom_session::{EntryKind, FileSessionStore, SessionStore};
use serde_json::{Value, json};
use tempfile::tempdir;

fn config_with_mode(mode: &str) -> Config {
    let mut config = Config {
        model: Some("test-model".to_string()),
        provider: Some("openai".to_string()),
        permission_mode: Some(mode.to_string()),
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

fn tool_results(session: &CodingSession) -> Vec<(String, bool, String)> {
    let mut results = Vec::new();
    for message in session.project().unwrap() {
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

async fn run_repl_commands(session: CodingSession, lines: &[&str]) -> String {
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
    out.contents()
}

#[tokio::test]
async fn configured_allow_rule_executes_matching_bash_without_broker() {
    let (_dir, workspace) = make_workspace();
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_call("call_mkdir", "bash", json!({"command": "mkdir -p ok_dir"})),
        assistant_call("call_touch", "bash", json!({"command": "touch other.txt"})),
        assistant_text("done"),
    ]));
    let mut config = config_with_mode("default");
    config.permissions.rules = vec![PermissionRuleConfig {
        action: "allow".to_string(),
        tool: "bash".to_string(),
        command: Some("mkdir *".to_string()),
        ..PermissionRuleConfig::default()
    }];
    let mut session = CodingSession::builder(&workspace)
        .config(config)
        .provider(provider)
        .build()
        .unwrap();
    assert_eq!(
        run_turn(&mut session, "run commands").await,
        AgentEndReason::Completed
    );

    let results = tool_results(&session);
    assert_eq!(results.len(), 2);
    assert!(!results[0].1, "{}", results[0].2);
    assert!(workspace.join("ok_dir").is_dir());
    assert!(results[1].1, "{}", results[1].2);
    assert!(
        results[1].2.contains("tool `bash` requires approval"),
        "{}",
        results[1].2
    );
    assert!(!workspace.join("other.txt").exists());
}

#[tokio::test]
async fn configured_deny_rule_blocks_even_in_bypass_mode() {
    let (_dir, workspace) = make_workspace();
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_call(
            "call_rm",
            "bash",
            json!({"command": "rm -f should-not-exist.txt"}),
        ),
        assistant_text("done"),
    ]));
    let mut config = config_with_mode("bypass");
    config.permissions.rules = vec![PermissionRuleConfig {
        action: "deny".to_string(),
        tool: "bash".to_string(),
        command: Some("rm *".to_string()),
        ..PermissionRuleConfig::default()
    }];
    let mut session = CodingSession::builder(&workspace)
        .config(config)
        .provider(provider)
        .build()
        .unwrap();
    assert_eq!(
        run_turn(&mut session, "remove").await,
        AgentEndReason::Completed
    );

    let results = tool_results(&session);
    assert_eq!(results.len(), 1);
    assert!(results[0].1);
    assert!(
        results[0].2.contains("denied by rule: bash"),
        "{}",
        results[0].2
    );
}

#[tokio::test]
async fn configured_path_rule_allows_matching_write_and_denies_others() {
    let (_dir, workspace) = make_workspace();
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_call(
            "call_allowed",
            "write",
            json!({"path": "notes/a.txt", "content": "hello"}),
        ),
        assistant_call(
            "call_denied",
            "write",
            json!({"path": "other.txt", "content": "nope"}),
        ),
        assistant_text("done"),
    ]));
    let mut config = config_with_mode("default");
    config.permissions.rules = vec![PermissionRuleConfig {
        action: "allow".to_string(),
        tool: "write".to_string(),
        path: Some("notes/*.txt".to_string()),
        ..PermissionRuleConfig::default()
    }];
    let mut session = CodingSession::builder(&workspace)
        .config(config)
        .provider(provider)
        .build()
        .unwrap();
    assert_eq!(
        run_turn(&mut session, "write files").await,
        AgentEndReason::Completed
    );

    let results = tool_results(&session);
    assert_eq!(results.len(), 2);
    assert!(!results[0].1, "{}", results[0].2);
    assert_eq!(
        std::fs::read_to_string(workspace.join("notes/a.txt")).unwrap(),
        "hello"
    );
    assert!(results[1].1, "{}", results[1].2);
    assert!(
        results[1].2.contains("tool `write` requires approval"),
        "{}",
        results[1].2
    );
    assert!(!workspace.join("other.txt").exists());
}

#[tokio::test]
async fn session_validates_permission_rules_on_create_and_resume() {
    let (_dir, workspace) = make_workspace();
    let provider: Arc<dyn loom_core::ModelProvider> = Arc::new(ScriptedProvider::new(vec![]));
    let session = CodingSession::builder(&workspace)
        .config(config_with_mode("default"))
        .provider(provider.clone())
        .build()
        .unwrap();
    let session_id = session.session_id().to_string();
    drop(session);

    let mut invalid = config_with_mode("default");
    invalid.permissions.rules = vec![PermissionRuleConfig {
        action: "block".to_string(),
        tool: "bash".to_string(),
        ..PermissionRuleConfig::default()
    }];
    let create_error = match CodingSession::builder(&workspace)
        .config(invalid.clone())
        .provider(provider.clone())
        .build()
    {
        Ok(_) => panic!("invalid rule action must be rejected"),
        Err(error) => error,
    };
    assert_eq!(create_error.kind, loom_core::ErrorKind::Config);
    assert!(
        create_error
            .message
            .contains("unknown permission rule action: block"),
        "{create_error}"
    );
    let resume_error = match CodingSession::builder(&workspace)
        .config(invalid)
        .provider(provider)
        .resume(&session_id)
        .build()
    {
        Ok(_) => panic!("invalid rule action must be rejected on resume"),
        Err(error) => error,
    };
    assert_eq!(resume_error.kind, loom_core::ErrorKind::Config);
}

#[tokio::test]
async fn repl_always_allow_persists_rule_and_skips_second_prompt() {
    let (dir, workspace) = make_workspace();
    let user_config = dir.path().join("nested").join("loom").join("config.toml");
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_call("call_one", "bash", json!({"command": "touch marker.txt"})),
        assistant_text("first done"),
        assistant_call("call_two", "bash", json!({"command": "touch marker.txt"})),
        assistant_text("second done"),
    ]));
    let mut session = CodingSession::builder(&workspace)
        .config(config_with_mode("default"))
        .provider(provider.clone())
        .build()
        .unwrap();
    let session_id = session.session_id().to_string();
    session.set_user_config_path(user_config.clone());
    let output = run_repl_commands(session, &["run one", "a", "run two", "/quit"]).await;

    assert_eq!(
        output.matches("approve tool bash").count(),
        1,
        "second identical call must not prompt:\n{output}"
    );
    assert!(output.contains("[y/N/a]"), "{output}");
    assert!(output.contains("(approved"), "{output}");
    assert!(workspace.join("marker.txt").exists());
    assert!(
        !output.contains("(failed to persist permission rule:"),
        "{output}"
    );

    let contents = std::fs::read_to_string(&user_config).unwrap();
    assert!(contents.contains("[[permissions.rules]]"), "{contents}");
    let persisted = Config::load_file(&user_config).unwrap().unwrap();
    assert_eq!(persisted.permissions.rules.len(), 1);
    assert_eq!(persisted.permissions.rules[0].action, "allow");
    assert_eq!(persisted.permissions.rules[0].tool, "bash");
    assert_eq!(
        persisted.permissions.rules[0].command.as_deref(),
        Some("touch marker.txt")
    );
    assert_eq!(
        permission_rules(&persisted).unwrap(),
        vec![
            PermissionRule::new("bash", PermissionDecision::allow())
                .with_command("touch marker.txt")
        ]
    );
    assert_eq!(provider.requests().len(), 4);

    let loaded = FileSessionStore::new(sessions_dir(&workspace))
        .load(&session_id)
        .unwrap();
    let pending_count = loaded
        .entries
        .iter()
        .filter(|entry| matches!(entry.kind, EntryKind::PendingInteraction { .. }))
        .count();
    assert_eq!(pending_count, 1, "only the first call prompts for approval");
}

#[tokio::test]
async fn repl_always_allow_persist_failure_keeps_call_approved() {
    let (dir, workspace) = make_workspace();
    let blocker = dir.path().join("blocked-parent");
    std::fs::write(&blocker, "not a directory").unwrap();
    let user_config = blocker.join("config.toml");
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_call("call_one", "bash", json!({"command": "touch marker.txt"})),
        assistant_text("done"),
    ]));
    let mut session = CodingSession::builder(&workspace)
        .config(config_with_mode("default"))
        .provider(provider)
        .build()
        .unwrap();
    session.set_user_config_path(user_config);
    let output = run_repl_commands(session, &["run one", "a", "/quit"]).await;

    assert!(
        output.contains("(failed to persist permission rule:"),
        "{output}"
    );
    assert!(output.contains("(approved"), "{output}");
    assert!(
        workspace.join("marker.txt").exists(),
        "current call stays approved:\n{output}"
    );
    assert!(!output.contains("(denied)"), "{output}");
}

#[tokio::test]
async fn repl_always_allow_skips_prompt_for_matching_call_in_same_turn() {
    let (dir, workspace) = make_workspace();
    let user_config = dir.path().join("loom").join("config.toml");
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_call("call_one", "bash", json!({"command": "touch marker.txt"})),
        assistant_call("call_two", "bash", json!({"command": "touch marker.txt"})),
        assistant_text("done"),
    ]));
    let mut session = CodingSession::builder(&workspace)
        .config(config_with_mode("default"))
        .provider(provider.clone())
        .build()
        .unwrap();
    session.set_user_config_path(user_config.clone());
    let output = run_repl_commands(session, &["run both", "a", "/quit"]).await;

    assert_eq!(
        output.matches("approve tool bash").count(),
        1,
        "same-turn identical call must not prompt:\n{output}"
    );
    assert_eq!(provider.requests().len(), 3);
    let persisted = Config::load_file(&user_config).unwrap().unwrap();
    assert_eq!(persisted.permissions.rules.len(), 1);
    assert_eq!(persisted.permissions.rules[0].tool, "bash");
    assert_eq!(
        persisted.permissions.rules[0].command.as_deref(),
        Some("touch marker.txt")
    );
}
