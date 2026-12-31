use loom_testing::ScriptedProvider;
use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use loom_app_server::{BackendRequest, SessionBackend};
use loom_coding_agent::app_server::app_server_factory;
use loom_coding_agent::config::{Config, ModelOverride};
use loom_coding_agent::session::CodingSession;
use loom_core::{
    AgentEndReason, AgentEvent, AgentInput, CancellationToken, ContentBlock, ErrorKind, LoomError,
    Message, ModelEvent, Role, StopReason, Usage, UserInputBroker,
};
use loom_packages::{InstallOptions, PackageConfig, PackageManager, PackageScope};
use loom_protocol::results::CommandKind;
use loom_session::EntryKind;
use serde_json::{Value, json};
use tempfile::tempdir;

fn test_config(context_window: Option<usize>, max_output_tokens: Option<usize>) -> Config {
    let mut config = Config {
        model: Some("test-model".to_string()),
        provider: Some("openai".to_string()),
        permission_mode: Some("default".to_string()),
        ..Config::default()
    };
    config.models.insert(
        "test-model".to_string(),
        ModelOverride {
            provider: Some("openai".to_string()),
            context_window,
            max_output_tokens,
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

async fn run_backend_turn(backend: &mut Box<dyn SessionBackend>, input: &str) -> AgentEndReason {
    let cancel = CancellationToken::new();
    let mut on_event = |_: &AgentEvent| {};
    backend
        .run_turn(AgentInput::from(input), cancel, &mut on_event)
        .await
        .unwrap()
}

fn tool_result_blocks(messages: &[Message]) -> Vec<(bool, String)> {
    messages
        .iter()
        .flat_map(|message| message.content.iter())
        .filter_map(|block| match block {
            ContentBlock::ToolResult {
                content, is_error, ..
            } => {
                let text = content
                    .iter()
                    .filter_map(|inner| match inner {
                        ContentBlock::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                Some((*is_error, text))
            }
            _ => None,
        })
        .collect()
}

fn make_backend(
    workspace: &std::path::Path,
    provider: Arc<ScriptedProvider>,
    context_window: Option<usize>,
    max_output_tokens: Option<usize>,
) -> Box<dyn SessionBackend> {
    let factory = app_server_factory(
        workspace.to_path_buf(),
        test_config(context_window, max_output_tokens),
        Some(provider),
    );
    factory(BackendRequest::default()).unwrap()
}

#[tokio::test]
async fn backend_lists_models_switches_models_and_validates_permission_modes() {
    let (_dir, workspace) = make_workspace();
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let mut backend = make_backend(&workspace, provider, Some(64_000), Some(2048));

    let models = backend.control_facet().expect("control facet").models();
    let info = models
        .iter()
        .find(|model| model.id == "test-model")
        .expect("custom model in catalog");
    assert_eq!(info.provider, "openai");
    assert_eq!(info.context_window, 64_000);
    assert_eq!(info.max_output_tokens, 2048);

    backend
        .control_facet_mut()
        .expect("control facet")
        .set_model("gpt-4o")
        .await
        .unwrap();
    assert_eq!(backend.model().as_deref(), Some("gpt-4o"));

    let error = backend
        .control_facet_mut()
        .expect("control facet")
        .set_model("not-in-catalog")
        .await
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(
        error.message.contains("unknown model: not-in-catalog"),
        "{error}"
    );
    assert_eq!(backend.model().as_deref(), Some("gpt-4o"));

    let error = backend
        .control_facet_mut()
        .expect("control facet")
        .set_permission_mode("bogus")
        .await
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(
        error.message.contains("unknown permission mode: bogus"),
        "{error}"
    );
    backend
        .control_facet_mut()
        .expect("control facet")
        .set_permission_mode("accept-edits")
        .await
        .unwrap();
}

#[tokio::test]
async fn backend_set_permission_mode_changes_tool_enforcement() {
    let (_dir, workspace) = make_workspace();
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_call("call_denied", "bash", json!({"command": "echo hi"})),
        assistant_text("denied done"),
        assistant_call("call_allowed", "bash", json!({"command": "echo hi"})),
        assistant_text("allowed done"),
    ]));
    let mut backend = make_backend(&workspace, provider, None, None);

    backend
        .control_facet_mut()
        .expect("control facet")
        .set_permission_mode("dont-ask")
        .await
        .unwrap();
    assert_eq!(
        run_backend_turn(&mut backend, "first").await,
        AgentEndReason::Completed
    );
    backend
        .control_facet_mut()
        .expect("control facet")
        .set_permission_mode("bypass")
        .await
        .unwrap();
    assert_eq!(
        run_backend_turn(&mut backend, "second").await,
        AgentEndReason::Completed
    );

    let session_id = backend.session_id();
    let loaded = backend.store().load(&session_id).unwrap();
    let results = tool_result_blocks(&loaded.project().unwrap());
    assert_eq!(results.len(), 2);
    assert!(results[0].0, "{}", results[0].1);
    assert!(results[0].1.contains("dont-ask"), "{}", results[0].1);
    assert!(!results[1].0, "{}", results[1].1);
    assert!(results[1].1.contains("hi"), "{}", results[1].1);
}

#[tokio::test]
async fn backend_fork_summarizes_abandoned_tail_and_handles_current_leaf() {
    let (_dir, workspace) = make_workspace();
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_text("one"),
        assistant_text("two"),
        assistant_text("branch summary"),
    ]));
    let mut backend = make_backend(&workspace, provider.clone(), None, None);

    assert_eq!(
        run_backend_turn(&mut backend, "first").await,
        AgentEndReason::Completed
    );
    assert_eq!(
        run_backend_turn(&mut backend, "second").await,
        AgentEndReason::Completed
    );

    let session_id = backend.session_id();
    let loaded = backend.store().load(&session_id).unwrap();
    let first_user_id = loaded
        .entries
        .iter()
        .find_map(|entry| match &entry.kind {
            EntryKind::Message { message } if message.role == Role::User => Some(entry.id.clone()),
            _ => None,
        })
        .expect("first user entry");
    let before_leaf = loaded.leaf.clone().unwrap();
    let session_path =
        loom_coding_agent::sessions_dir(&workspace).join(format!("{session_id}.jsonl"));
    let lines_before = std::fs::read_to_string(&session_path)
        .unwrap()
        .lines()
        .count();

    backend
        .control_facet_mut()
        .expect("control facet")
        .fork(None)
        .await
        .unwrap();
    assert_eq!(
        backend.store().load(&session_id).unwrap().leaf,
        Some(before_leaf)
    );
    let lines_after = std::fs::read_to_string(&session_path)
        .unwrap()
        .lines()
        .count();
    assert_eq!(
        lines_after,
        lines_before + 1,
        "fork(None) must fork at the current leaf instead of being a no-op"
    );

    backend
        .control_facet_mut()
        .expect("control facet")
        .fork(Some(first_user_id.clone()))
        .await
        .unwrap();
    let after_fork = backend.store().load(&session_id).unwrap();
    let summary_leaf = after_fork.leaf.clone().unwrap();
    assert_ne!(summary_leaf, first_user_id);
    assert!(matches!(
        after_fork.get(&summary_leaf).unwrap().kind,
        EntryKind::BranchSummary { .. }
    ));
    assert_eq!(provider.requests().len(), 3);

    // Forking at the current leaf must not invoke the summarizer again.
    backend
        .control_facet_mut()
        .expect("control facet")
        .fork(Some(summary_leaf.clone()))
        .await
        .unwrap();
    assert_eq!(
        backend.store().load(&session_id).unwrap().leaf,
        Some(summary_leaf)
    );
    assert_eq!(provider.requests().len(), 3);
}

#[tokio::test]
async fn coding_session_toggles_plan_mode_with_contents() {
    let (_dir, workspace) = make_workspace();
    let mut session = CodingSession::builder(&workspace)
        .config(test_config(None, None))
        .provider(Arc::new(ScriptedProvider::new(vec![])))
        .build()
        .unwrap();
    assert!(!session.is_plan_mode());
    session.set_plan_mode(true);
    assert!(session.is_plan_mode());
    let direct_plan = session.plan_path().to_path_buf();
    std::fs::create_dir_all(direct_plan.parent().unwrap()).unwrap();
    std::fs::write(&direct_plan, "plan body").unwrap();
    assert_eq!(session.plan_contents().as_deref(), Some("plan body"));
    session.set_plan_mode(false);
    assert!(!session.is_plan_mode());
}

#[tokio::test]
async fn backend_session_info_thinking_and_context_usage() {
    let (_dir, workspace) = make_workspace();
    let mut message = Message::assistant_text("done");
    message.stop_reason = Some(StopReason::EndTurn);
    message.usage = Some(Usage {
        input_tokens: 100,
        output_tokens: 10,
        cache_read_input_tokens: Some(20),
        cache_creation_input_tokens: Some(5),
        cache_creation_5m_input_tokens: None,
        cache_creation_1h_input_tokens: None,
        budget_units: None,
        reasoning_tokens: None,
    });
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        message,
    )]]));
    let mut backend = make_backend(&workspace, provider, Some(64_000), Some(2048));

    assert_eq!(backend.context_window(), Some(64_000));
    assert_eq!(backend.context_usage(), None);
    let info = backend.session_info();
    assert_eq!(info.model.as_deref(), Some("test-model"));
    assert_eq!(info.permission_mode.as_deref(), Some("default"));
    assert_eq!(info.thinking_level, None);
    assert_eq!(info.context, None);

    backend
        .control_facet_mut()
        .expect("control facet")
        .set_thinking_level("high")
        .await
        .unwrap();
    assert_eq!(
        backend.session_info().thinking_level.as_deref(),
        Some("high")
    );
    let error = backend
        .control_facet_mut()
        .expect("control facet")
        .set_thinking_level("bogus")
        .await
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Config);
    assert_eq!(
        backend.session_info().thinking_level.as_deref(),
        Some("high")
    );

    assert_eq!(
        run_backend_turn(&mut backend, "hello").await,
        AgentEndReason::Completed
    );
    let usage = backend.context_usage().expect("context usage after turn");
    assert_eq!(usage.prompt_tokens, 125);
    assert_eq!(usage.context_window, 64_000);
    assert_eq!(
        backend.session_info().thinking_level.as_deref(),
        Some("high")
    );
}

struct StaticBroker {
    answer: String,
}

#[async_trait]
impl UserInputBroker for StaticBroker {
    async fn request_user_input(&self, _prompt: &str) -> Result<String, LoomError> {
        Ok(self.answer.clone())
    }
}

#[tokio::test]
async fn backend_forwards_user_input_broker_to_ask_user_tool() {
    let (_dir, workspace) = make_workspace();
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_call("call_ask", "ask_user", json!({"question": "Ready?"})),
        assistant_text("done"),
    ]));
    let mut backend = make_backend(&workspace, provider, None, None);
    backend.set_user_input_broker(Some(Arc::new(StaticBroker {
        answer: "yes".to_string(),
    })));

    assert_eq!(
        run_backend_turn(&mut backend, "ask").await,
        AgentEndReason::Completed
    );
    let session_id = backend.session_id();
    let loaded = backend.store().load(&session_id).unwrap();
    let results = tool_result_blocks(&loaded.project().unwrap());
    assert_eq!(results.len(), 1);
    assert!(!results[0].0, "{}", results[0].1);
    assert_eq!(results[0].1, "yes");
}

fn write_backend_file(path: &std::path::Path, content: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, content).unwrap();
}

#[tokio::test]
async fn backend_reload_extensions_refreshes_resources_and_installed_packages() {
    let (_dir, workspace) = make_workspace();
    let prompt_path = workspace.join(".loom/prompts/live.md");
    write_backend_file(&prompt_path, "---\ndescription: Live\n---\nLive $1 v1.\n");

    let mut config = test_config(None, None);
    config.trust_project = true;
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let factory = app_server_factory(workspace.clone(), config, Some(provider));
    let mut backend = factory(BackendRequest::default()).unwrap();
    let session_id = backend.session_id();

    assert_eq!(
        backend
            .command_facet_mut()
            .expect("command facet")
            .run_command(&session_id, "live", "x")
            .await
            .unwrap()
            .output,
        "Live x v1."
    );
    assert!(
        !backend
            .extension_facet_mut()
            .expect("extension facet")
            .reload_extensions(),
        "unchanged resources are idempotent"
    );

    write_backend_file(&prompt_path, "---\ndescription: Live\n---\nLive $1 v2.\n");
    assert!(
        backend
            .extension_facet_mut()
            .expect("extension facet")
            .reload_extensions()
    );
    assert!(
        !backend
            .extension_facet_mut()
            .expect("extension facet")
            .reload_extensions()
    );
    assert_eq!(
        backend
            .command_facet_mut()
            .expect("command facet")
            .run_command(&session_id, "live", "x")
            .await
            .unwrap()
            .output,
        "Live x v2."
    );

    // command/run refreshes extensions and resources before resolving the
    // command, so edits are visible without an explicit extension/reload.
    write_backend_file(&prompt_path, "---\ndescription: Live\n---\nLive $1 v3.\n");
    assert_eq!(
        backend
            .command_facet_mut()
            .expect("command facet")
            .run_command(&session_id, "live", "x")
            .await
            .unwrap()
            .output,
        "Live x v3."
    );

    // Installing a package makes its bundled resources visible after reload and
    // in command listings.
    let source = workspace.join("pkg-src");
    write_backend_file(
        &source.join("manifest.toml"),
        "name = \"backend-pkg\"\nversion = \"1.0.0\"\nprompts = [\"prompts/packed.md\"]\n",
    );
    write_backend_file(&source.join("main.lua"), "");
    write_backend_file(
        &source.join("prompts/packed.md"),
        "---\ndescription: Packed\n---\nPacked $1.\n",
    );
    let layout = loom_layout::WorkspaceLayout::new(&workspace, ".loom")
        .with_config_dir(workspace.join("config"));
    let manager = PackageManager::new(
        PackageConfig::from_layout(&layout)
            .unwrap()
            .with_project_trusted(true),
    );
    manager
        .install(
            PackageScope::Project,
            &format!("local:{}", source.display()),
            &InstallOptions::new(),
        )
        .await
        .unwrap();

    let commands_before = backend
        .command_facet_mut()
        .expect("command facet")
        .list_commands(&session_id)
        .await
        .unwrap();
    assert!(
        !commands_before.iter().any(|info| info.name == "packed"),
        "{commands_before:?}"
    );
    assert!(
        backend
            .extension_facet_mut()
            .expect("extension facet")
            .reload_extensions()
    );
    assert_eq!(
        backend
            .command_facet_mut()
            .expect("command facet")
            .run_command(&session_id, "packed", "a")
            .await
            .unwrap()
            .output,
        "Packed a."
    );
    let commands = backend
        .command_facet_mut()
        .expect("command facet")
        .list_commands(&session_id)
        .await
        .unwrap();
    assert!(
        commands
            .iter()
            .any(|info| info.name == "packed" && info.kind == CommandKind::Template),
        "{commands:?}"
    );
    assert!(
        !backend
            .extension_facet_mut()
            .expect("extension facet")
            .reload_extensions()
    );

    manager
        .remove(PackageScope::Project, "backend-pkg")
        .unwrap();
    assert!(
        backend
            .extension_facet_mut()
            .expect("extension facet")
            .reload_extensions()
    );
    let error = backend
        .command_facet_mut()
        .expect("command facet")
        .run_command(&session_id, "packed", "a")
        .await
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::NotFound);
}

#[tokio::test]
async fn backend_forwards_discovered_themes() {
    let (_dir, workspace) = make_workspace();
    write_backend_file(
        &workspace.join(".loom/themes/ocean.json"),
        r##"{"description":"Ocean palette","base":"dark","accent":"#38bdf8"}"##,
    );
    let mut config = test_config(None, None);
    config.trust_project = true;
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let factory = app_server_factory(workspace, config, Some(provider));
    let backend = factory(BackendRequest::default()).unwrap();

    let themes = backend.themes();
    assert_eq!(themes.len(), 1);
    assert_eq!(themes[0].name, "ocean");
    assert_eq!(themes[0].description.as_deref(), Some("Ocean palette"));
    assert_eq!(themes[0].data["accent"], "#38bdf8");
}
