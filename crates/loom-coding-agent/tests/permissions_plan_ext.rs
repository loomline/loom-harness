use loom_testing::ScriptedProvider;
use std::sync::{Arc, Mutex};
use std::task::Context;

use loom_coding_agent::approval::ChannelPermissionBroker;
use loom_coding_agent::config::{Config, ModelOverride};
use loom_coding_agent::session::{CodingSession, sessions_dir};
use loom_core::{
    AgentEndReason, AgentEvent, CancellationToken, ContentBlock, InteractionResolution, Message,
    ModelEvent, PermissionBroker, PermissionMode, PermissionRequest, Role, StopReason,
};
use loom_session::{EntryKind, FileSessionStore, SessionStore, pending_interactions};
use serde_json::{Value, json};
use tempfile::tempdir;

fn test_config_with_mode(mode: Option<&str>) -> Config {
    let mut config = Config {
        model: Some("test-model".to_string()),
        provider: Some("openai".to_string()),
        permission_mode: mode.map(str::to_string),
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

fn make_workspace() -> (tempfile::TempDir, std::path::PathBuf) {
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

#[cfg(unix)]
#[tokio::test]
async fn plan_prompt_ignores_symlinked_plan_file() {
    use std::os::unix::fs::symlink;

    let (dir, workspace) = make_workspace();
    let provider = Arc::new(ScriptedProvider::new(vec![assistant_text("ok")]));
    let mut session = CodingSession::builder(&workspace)
        .config(test_config())
        .provider(provider.clone())
        .build()
        .unwrap();
    let plan_path = session.plan_path().to_path_buf();
    std::fs::create_dir_all(plan_path.parent().unwrap()).unwrap();
    let secret = dir.path().join("secret.txt");
    std::fs::write(&secret, "TOP SECRET").unwrap();
    symlink(&secret, &plan_path).unwrap();

    assert_eq!(session.plan_contents(), None);
    assert_eq!(
        run_turn(&mut session, "hi").await,
        AgentEndReason::Completed
    );
    let requests = provider.requests();
    let system = requests[0].system.as_deref().unwrap();
    assert!(!system.contains("TOP SECRET"), "{system}");
    assert!(!system.contains("# Plan\n"), "{system}");
    assert!(
        !requests[0].messages.iter().any(|message| {
            message.content.iter().any(
                |block| matches!(block, ContentBlock::Text { text } if text.contains("TOP SECRET")),
            )
        }),
        "{:?}",
        requests[0].messages
    );
}

#[tokio::test]
async fn inactive_exit_plan_mode_asks_under_default_policy_without_writing() {
    let (_dir, workspace) = make_workspace();
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_call(
            "call_exit",
            "exit_plan_mode",
            json!({"plan": "# Should not write"}),
        ),
        assistant_text("done"),
    ]));
    let mut session = CodingSession::builder(&workspace)
        .config(config_with_mode("default"))
        .provider(provider)
        .build()
        .unwrap();

    assert_eq!(
        run_turn(&mut session, "submit plan").await,
        AgentEndReason::Completed
    );

    assert!(!session.is_plan_mode());
    assert!(!session.plan_path().exists());
    let results = tool_results(&session);
    assert_eq!(results.len(), 1);
    assert!(results[0].1, "{}", results[0].2);
    assert!(
        results[0].2.contains(
            "tool call denied: approval required: tool `exit_plan_mode` requires approval"
        ),
        "{}",
        results[0].2
    );
}

#[tokio::test]
async fn inactive_exit_plan_mode_denied_under_dont_ask_policy_without_writing() {
    let (_dir, workspace) = make_workspace();
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_call(
            "call_exit",
            "exit_plan_mode",
            json!({"plan": "# Should not write"}),
        ),
        assistant_text("done"),
    ]));
    let mut session = CodingSession::builder(&workspace)
        .config(config_with_mode("dont-ask"))
        .provider(provider)
        .build()
        .unwrap();

    assert_eq!(
        run_turn(&mut session, "submit plan").await,
        AgentEndReason::Completed
    );

    assert!(!session.is_plan_mode());
    assert!(!session.plan_path().exists());
    let results = tool_results(&session);
    assert_eq!(results.len(), 1);
    assert!(results[0].1, "{}", results[0].2);
    assert!(
        results[0]
            .2
            .contains("tool call denied: tool `exit_plan_mode` requires approval (dont-ask mode)"),
        "{}",
        results[0].2
    );
}

#[tokio::test]
async fn inactive_exit_plan_mode_under_bypass_returns_tool_error_without_writing() {
    let (_dir, workspace) = make_workspace();
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_call(
            "call_exit",
            "exit_plan_mode",
            json!({"plan": "# Should not write"}),
        ),
        assistant_text("done"),
    ]));
    let mut session = CodingSession::builder(&workspace)
        .config(config_with_mode("bypass"))
        .provider(provider)
        .build()
        .unwrap();
    assert_eq!(session.permission_mode(), &PermissionMode::new("bypass"));

    assert_eq!(
        run_turn(&mut session, "submit plan").await,
        AgentEndReason::Completed
    );

    assert!(!session.is_plan_mode());
    assert!(!session.plan_path().exists());
    let results = tool_results(&session);
    assert_eq!(results.len(), 1);
    assert!(results[0].1, "{}", results[0].2);
    assert!(
        results[0]
            .2
            .contains("only available while plan mode is active"),
        "{}",
        results[0].2
    );
}

#[tokio::test]
async fn cancelled_approval_request_resolves_pending_interaction_as_denied() {
    let (_dir, workspace) = make_workspace();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(sessions_dir(&workspace)));
    let created = store.create().unwrap();
    let session_id = Arc::new(Mutex::new(created.id.clone()));
    let (broker, mut rx) = ChannelPermissionBroker::new(store.clone(), session_id);
    let request = PermissionRequest::new(
        "call_bash",
        "bash",
        json!({"command": "echo hi"}),
        PermissionMode::new("default"),
        false,
    );
    let mut approval_fut = broker.request_approval(&request);
    let waker = futures::task::noop_waker();
    let mut cx = Context::from_waker(&waker);
    assert!(approval_fut.as_mut().poll(&mut cx).is_pending());

    let approval = rx.try_recv().expect("approval forwarded to client");
    let interaction_id = approval.interaction_id.clone();
    let loaded = store.load(&created.id).unwrap();
    assert_eq!(pending_interactions(&loaded).unwrap().len(), 1);

    drop(approval_fut);

    let loaded = store.load(&created.id).unwrap();
    assert!(pending_interactions(&loaded).unwrap().is_empty());
    assert_eq!(
        loaded.entries.iter().find_map(|entry| match &entry.kind {
            EntryKind::InteractionResolved {
                interaction_id: id,
                resolution,
            } if *id == interaction_id => Some(resolution.clone()),
            _ => None,
        }),
        Some(InteractionResolution::denied(Some("cancelled".to_string())))
    );
}
