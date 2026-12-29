mod session_support;

use std::sync::Arc;

use loom_core::{AgentEndReason, AgentEvent, ContentBlock, ModelEvent, Role, Usage};
use loom_runtime::{PromptParts, RuntimeHooks};
use loom_session::EntryKind;
use loom_testing::ScriptedProvider;
use serde_json::json;
use session_support::{
    RecordingSink, TestEnv, TestTool, bypass_config, custom_provider_config, default_mode_config,
};

fn text_response(text: &str, input_tokens: u64) -> Vec<ModelEvent> {
    let mut message = loom_core::Message::assistant_text(text);
    message.usage = Some(Usage {
        input_tokens,
        output_tokens: 7,
        ..Default::default()
    });
    vec![ModelEvent::Message(message)]
}

#[tokio::test]
async fn text_turn_persists_messages_usage_snapshot_and_forwards_sink() {
    let env = TestEnv::new();
    let sink = Arc::new(RecordingSink::new());
    let mut options = env.options();
    options.event_sink = Some(sink.clone());
    let provider = Arc::new(ScriptedProvider::new(vec![text_response(
        "hello back",
        321,
    )]));
    let mut config = bypass_config("gpt-4o-mini");
    config.model = Some("gpt-4o-mini".into());
    let resolved = env.resolved(&config, "gpt-4o-mini");
    let hooks = RuntimeHooks::new().with_prompt_parts(PromptParts::new().with_role(
        loom_core::PromptSection::new("role", "Role", "you are a test host"),
    ));
    let mut session = loom_runtime::RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(provider.clone()),
        options,
        hooks,
    )
    .unwrap();

    let mut events: Vec<AgentEvent> = Vec::new();
    let reason = session
        .run_turn("hi", loom_core::CancellationToken::new(), &mut |event| {
            events.push(event.clone());
        })
        .await
        .unwrap();

    assert_eq!(reason, AgentEndReason::Completed);
    assert!(matches!(events.first(), Some(AgentEvent::AgentStart)));
    assert!(matches!(events.last(), Some(AgentEvent::AgentEnd { .. })));
    let sink_events = sink.events();
    assert_eq!(events.len(), sink_events.len());
    assert_eq!(format!("{events:?}"), format!("{sink_events:?}"));

    let requests = provider.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].model, "gpt-4o-mini");
    let system = requests[0].system.as_deref().unwrap_or_default();
    assert!(system.contains("you are a test host"));

    let projected = session.project().unwrap();
    assert_eq!(projected.len(), 2);
    assert_eq!(projected[0].role, Role::User);
    assert_eq!(projected[1].role, Role::Assistant);
    let text = projected[1]
        .content
        .iter()
        .find_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .unwrap();
    assert_eq!(text, "hello back");

    let entries = env.store.entries(session.session_id()).unwrap();
    assert!(matches!(entries[0].kind, EntryKind::ModelChange { .. }));
    assert!(matches!(
        entries[1].kind,
        EntryKind::InvocationStarted { .. }
    ));
    assert!(matches!(entries[2].kind, EntryKind::Message { .. }));
    assert!(matches!(entries[3].kind, EntryKind::Message { .. }));
    assert!(matches!(entries[4].kind, EntryKind::Usage { .. }));
    assert!(
        entries
            .iter()
            .any(|e| matches!(e.kind, EntryKind::PromptSnapshot { .. }))
    );
    assert!(matches!(
        entries.last().unwrap().kind,
        EntryKind::InvocationEnded { .. }
    ));

    let usage = session.latest_usage().unwrap().unwrap();
    assert_eq!(usage.prompt_tokens(), 321);
    let context = session.context_usage().unwrap().unwrap();
    assert_eq!(context.prompt_tokens, 321);
    assert_eq!(
        context.context_window,
        session.model_info().effective.context_window as u64
    );
    let status = session.status().unwrap();
    assert_eq!(status.session_id, session.session_id());
    assert_eq!(status.model, "gpt-4o-mini");
    assert_eq!(status.context_usage, Some(context));
    let snapshot = session.latest_prompt_snapshot().unwrap().unwrap();
    assert!(snapshot.prompt.contains("you are a test host"));
    assert_eq!(session.workspace(), env.workspace.as_path());
    assert_eq!(
        session.store().load(session.session_id()).unwrap().id,
        session.session_id()
    );
}

#[tokio::test]
async fn tool_turn_executes_host_tool_and_persists_tool_result() {
    let env = TestEnv::new();
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(loom_core::Message::assistant(vec![
            ContentBlock::tool_call("call-1", "echo", json!({"value": 42})),
        ]))],
        vec![ModelEvent::Message(loom_core::Message::assistant_text(
            "done",
        ))],
    ]));
    let hooks = RuntimeHooks::new().with_tool(Arc::new(TestTool::new("echo")));
    let mut session = env.start(
        bypass_config("gpt-4o-mini"),
        "gpt-4o-mini",
        Some(provider.clone()),
        hooks,
    );

    let mut events: Vec<AgentEvent> = Vec::new();
    let reason = session
        .run_turn(
            "run echo",
            loom_core::CancellationToken::new(),
            &mut |event| {
                events.push(event.clone());
            },
        )
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::ToolExecutionEnd {
            tool_name,
            result,
            is_error: false,
            ..
        } if tool_name == "echo" && result.content.iter().any(|block| matches!(block, ContentBlock::Text { text } if text == "echo:ok"))
    )));

    assert_eq!(provider.requests().len(), 2);
    let projected = session.project().unwrap();
    let roles: Vec<Role> = projected.iter().map(|message| message.role).collect();
    assert_eq!(
        roles,
        vec![Role::User, Role::Assistant, Role::Tool, Role::Assistant]
    );
    let tool_message = projected
        .iter()
        .find(|message| message.role == Role::Tool)
        .unwrap();
    assert!(tool_message.content.iter().any(|block| matches!(
        block,
        ContentBlock::ToolResult {
            tool_call_id,
            content,
            is_error: false,
            ..
        } if tool_call_id == "call-1" && content.iter().any(|inner| matches!(inner, ContentBlock::Text { text } if text == "echo:ok"))
    )));
    assert_eq!(session.provider().name(), "scripted");
    assert_eq!(session.provider_name(), "openai");
    assert!(session.tools().iter().any(|tool| tool.name() == "echo"));
    assert_eq!(
        session.tool_origins().get("echo"),
        Some(&loom_core::ToolOrigin::Builtin)
    );

    // The next turn receives the persisted transcript as context.
    let context = projected.clone();
    assert_eq!(context.len(), 4);
}

#[tokio::test]
async fn provider_built_from_config_when_not_injected() {
    let env = TestEnv::new();
    env.api_keys.insert("CUSTOM_API_KEY", "test-key");
    let mut config = custom_provider_config("custom", "anthropic", &["model-a", "model-b"]);
    config.model = Some("model-a".into());
    config.permission_mode = Some("bypass".into());
    let resolved = env.resolved(&config, "model-a");
    let session = loom_runtime::RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        None,
        env.options(),
        RuntimeHooks::new(),
    )
    .unwrap();
    assert_eq!(session.provider_name(), "custom");
    assert_eq!(session.provider().name(), "custom");
    assert_eq!(session.model(), "model-a");
    assert_eq!(session.config().model.as_deref(), Some("model-a"));
}

#[test]
fn missing_api_key_surfaces_provider_error_and_deletes_orphan_session() {
    let env = TestEnv::new();
    let mut config = custom_provider_config("custom", "anthropic", &["model-a"]);
    config.model = Some("model-a".into());
    let resolved = env.resolved(&config, "model-a");
    let error = loom_runtime::RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        None,
        env.options(),
        RuntimeHooks::new(),
    )
    .err()
    .expect("provider build should fail without a key");
    assert!(error.to_string().contains("CUSTOM_API_KEY"));
    assert!(env.store.sessions().is_empty());
}

#[tokio::test]
async fn default_mode_read_only_tool_runs_without_broker() {
    let env = TestEnv::new();
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(loom_core::Message::assistant(vec![
            ContentBlock::tool_call("call-1", "lookup", json!({})),
        ]))],
        vec![ModelEvent::Message(loom_core::Message::assistant_text(
            "ok",
        ))],
    ]));
    let hooks = RuntimeHooks::new().with_tool(Arc::new(TestTool::new("lookup").read_only()));
    let mut session = env.start(
        default_mode_config("gpt-4o-mini"),
        "gpt-4o-mini",
        Some(provider),
        hooks,
    );
    let reason = session
        .run_turn("look up", loom_core::CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);
    let tool_message = session
        .project()
        .unwrap()
        .into_iter()
        .find(|message| message.role == Role::Tool)
        .unwrap();
    assert!(matches!(
        &tool_message.content[0],
        ContentBlock::ToolResult {
            is_error: false,
            ..
        }
    ));
}
