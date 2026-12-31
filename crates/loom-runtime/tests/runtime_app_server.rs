mod session_support;

use std::sync::Arc;

use async_trait::async_trait;
use loom_app_server::{BackendRequest, SessionBackend};
use loom_core::{
    AgentEvent, CancellationToken, ErrorKind, LoomError, Message, ModelEvent, ModelProvider,
    ModelRequest, ModelStream,
};
use loom_runtime::{
    AppServerFactoryBuilder, CommandHandler, RuntimeConfig, RuntimeHooks, RuntimeSessionBackend,
    model_list_summaries,
};
use loom_testing::ScriptedProvider;
use serde_json::json;
use session_support::TestEnv;

struct EchoProvider;

impl ModelProvider for EchoProvider {
    fn name(&self) -> &str {
        "echo"
    }

    fn stream(&self, _request: ModelRequest) -> ModelStream {
        Box::pin(futures::stream::iter(vec![
            ModelEvent::TextDelta {
                index: 0,
                delta: "hello".to_string(),
            },
            ModelEvent::Message(Message::assistant_text("hello")),
        ]))
    }
}

struct EchoCommand;

#[async_trait]
impl CommandHandler for EchoCommand {
    fn description(&self) -> &str {
        "echo arguments"
    }

    async fn handle(&self, args: &str) -> Result<String, LoomError> {
        Ok(format!("host:{args}"))
    }
}

fn config_for(model: &str) -> RuntimeConfig {
    RuntimeConfig {
        model: Some(model.to_string()),
        provider: Some("openai".to_string()),
        permission_mode: Some("bypass".to_string()),
        ..RuntimeConfig::default()
    }
}

fn factory_for(
    env: &TestEnv,
    config: RuntimeConfig,
    provider: Option<Arc<dyn ModelProvider>>,
) -> loom_app_server::BackendFactory {
    AppServerFactoryBuilder::new(env.paths(), config)
        .with_options(env.options())
        .with_hooks(RuntimeHooks::default().with_command_handler("echo", Arc::new(EchoCommand)))
        .with_provider_override(provider)
        .build_sync()
}

fn request(session_id: Option<&str>, model: Option<&str>) -> BackendRequest {
    BackendRequest {
        session_id: session_id.map(str::to_string),
        model: model.map(str::to_string),
        cwd: None,
        profile: None,
        capabilities: loom_app_server::BackendCapabilities::default(),
    }
}

#[tokio::test]
async fn backend_forwards_session_controls_and_events() {
    let env = TestEnv::new();
    let provider = Arc::new(ScriptedProvider::new(vec![vec![
        ModelEvent::TextDelta {
            index: 0,
            delta: "reply".to_string(),
        },
        ModelEvent::Message(Message::assistant_text("reply")),
    ]]));
    let factory = factory_for(&env, config_for("embed-model"), Some(provider.clone()));
    let mut backend = factory(request(None, None)).expect("create backend");

    assert_eq!(backend.session_id(), "session-1");
    assert_eq!(backend.model().as_deref(), Some("embed-model"));
    assert_eq!(
        backend.session_info().permission_mode.as_deref(),
        Some("bypass")
    );
    assert!(
        !backend
            .control_facet()
            .expect("control facet")
            .models()
            .is_empty()
    );
    assert_eq!(backend.context_window(), Some(128_000));

    let commands = backend
        .command_facet_mut()
        .expect("command facet")
        .list_commands("session-1")
        .await
        .unwrap();
    assert_eq!(commands.len(), 1);
    assert_eq!(commands[0].name, "echo");
    let run = backend
        .command_facet_mut()
        .expect("command facet")
        .run_command("session-1", "echo", "hi")
        .await
        .unwrap();
    assert_eq!(run.output, "host:hi");
    assert_eq!(
        run.output_action,
        loom_protocol::results::CommandOutputAction::Display
    );
    assert_eq!(run.command.as_ref().map(|c| c.name.as_str()), Some("echo"));
    let unknown = backend
        .command_facet_mut()
        .expect("command facet")
        .run_command("session-1", "missing", "")
        .await
        .unwrap_err();
    assert_eq!(unknown.kind, ErrorKind::NotFound);

    let mut events = Vec::new();
    let reason = backend
        .run_turn(
            loom_core::AgentInput::text("hello"),
            CancellationToken::new(),
            &mut |event| events.push(event.clone()),
        )
        .await
        .unwrap();
    assert_eq!(reason, loom_core::AgentEndReason::Completed);
    assert!(
        events
            .iter()
            .any(|event| matches!(event, AgentEvent::AgentEnd { .. }))
    );
    assert_eq!(provider.requests()[0].model, "embed-model");

    let usage = backend.usage_summary().expect("usage");
    assert_eq!(usage.cost_usd, None);

    let error = backend
        .control_facet_mut()
        .expect("control facet")
        .set_model("missing")
        .await
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    let error = backend
        .control_facet_mut()
        .expect("control facet")
        .set_permission_mode("bogus")
        .await
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(
        backend
            .control_facet_mut()
            .expect("control facet")
            .set_permission_mode("default")
            .await
            .is_ok()
    );

    let error = backend
        .control_facet_mut()
        .expect("control facet")
        .fork(Some("missing-entry".to_string()))
        .await
        .unwrap_err();
    assert!(matches!(
        error.kind,
        ErrorKind::Session | ErrorKind::NotFound | ErrorKind::InvalidRequest
    ));
}

#[tokio::test]
async fn factory_resolves_requested_model_resumes_and_maps_missing_session() {
    let env = TestEnv::new();
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("one"),
    )]]));
    let mut config = config_for("embed-model");
    config.providers.insert(
        "openai".to_string(),
        loom_runtime::ProviderSettings {
            kind: "openai".to_string(),
            base_url: None,
            api_key_env: None,
            prompt_cache: None,
            cache_retention: None,
            api: None,
            request_flavor: None,
            compat: None,
            models: vec![loom_runtime::ProviderModelConfig {
                id: "requested-model".to_string(),
                context_window: Some(16_000),
                max_output_tokens: Some(2_000),
                supports_images: None,
                prompt_caching: None,
                reasoning: None,
                supports_tool_call: None,
                pricing: None,
                ..Default::default()
            }],
            ..Default::default()
        },
    );
    let factory = factory_for(&env, config, Some(provider));
    let created = factory(request(None, Some("requested-model")))
        .expect("requested model resolves from catalog");
    assert_eq!(created.model().as_deref(), Some("requested-model"));
    let session_id = created.session_id();
    assert!(
        created
            .control_facet()
            .expect("control facet")
            .models()
            .iter()
            .any(|model| model.id == "requested-model")
    );
    drop(created);

    let resumed = factory(request(Some(&session_id), None)).expect("resume");
    assert_eq!(resumed.session_id(), session_id);
    assert_eq!(resumed.model().as_deref(), Some("requested-model"));

    let error = factory(request(None, Some("unknown"))).err().unwrap();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);

    let error = factory(request(Some("missing-session"), None))
        .err()
        .unwrap();
    assert_eq!(error.kind, ErrorKind::NotFound);
}

#[tokio::test]
async fn backend_run_wake_turn_delegates_to_session_wake_semantics() {
    let env = TestEnv::new();
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant_text("first"))],
        vec![ModelEvent::Message(Message::assistant_text("wake reply"))],
    ]));
    let session = env.start(
        config_for("embed-model"),
        "embed-model",
        Some(provider.clone()),
        RuntimeHooks::default(),
    );
    let mut backend = RuntimeSessionBackend::new(session);
    let mut events = Vec::new();
    let reason = backend
        .run_turn(
            loom_core::AgentInput::text("start"),
            CancellationToken::new(),
            &mut |event| events.push(event.clone()),
        )
        .await
        .unwrap();
    assert_eq!(reason, loom_core::AgentEndReason::Completed);

    events.clear();
    let reason = backend
        .run_wake_turn(
            loom_core::AgentInput::text("wake input"),
            CancellationToken::new(),
            &mut |event| events.push(event.clone()),
        )
        .await
        .unwrap();
    assert_eq!(reason, loom_core::AgentEndReason::Completed);
    assert!(matches!(events.first(), Some(AgentEvent::AgentStart)));
    assert!(matches!(events.last(), Some(AgentEvent::AgentEnd { .. })));

    let entries = backend.session().load_session().unwrap().entries;
    let plain_user_messages: Vec<String> = entries
        .iter()
        .filter_map(|entry| match &entry.kind {
            loom_session::EntryKind::Message { message }
                if message.role == loom_core::Role::User =>
            {
                message.content.iter().find_map(|block| match block {
                    loom_core::ContentBlock::Text { text } => Some(text.clone()),
                    _ => None,
                })
            }
            _ => None,
        })
        .collect();
    assert_eq!(plain_user_messages, vec!["start".to_string()]);
    assert_eq!(backend.session().last_trigger(), "background");
}

#[tokio::test]
async fn backend_wrapper_exposes_session_and_model_summaries() {
    let env = TestEnv::new();
    let provider: Arc<dyn ModelProvider> = Arc::new(EchoProvider);
    let config = config_for("embed-model");
    let resolved = env.resolved(&config, "embed-model");
    let session = env.start(
        config,
        "embed-model",
        Some(provider),
        RuntimeHooks::default(),
    );
    let backend = RuntimeSessionBackend::new(session);
    assert_eq!(backend.session().model(), "embed-model");
    assert!(!model_list_summaries(backend.session().model_catalog()).is_empty());

    let mut events = Vec::new();
    let mut backend = backend;
    let _ = backend
        .run_turn(
            loom_core::AgentInput::text("hi"),
            CancellationToken::new(),
            &mut |event| {
                events.push(json!(format!("{event:?}")));
            },
        )
        .await
        .unwrap();
    assert!(!events.is_empty());
    let _ = (env, resolved);
}

#[test]
fn active_subagents_counter_reports_work_and_blocks_idle() {
    let env = TestEnv::new();
    let provider: Arc<dyn ModelProvider> = Arc::new(EchoProvider);
    let config = config_for("embed-model");
    let session = env.start(
        config.clone(),
        "embed-model",
        Some(provider.clone()),
        RuntimeHooks::default(),
    );
    let default_backend = RuntimeSessionBackend::new(session);
    assert_eq!(default_backend.active_work(), (0, 0));
    assert!(default_backend.is_session_idle());

    let active_count = Arc::new(std::sync::atomic::AtomicUsize::new(2));
    let counter_ref = active_count.clone();
    let session2 = env.start(
        config,
        "embed-model",
        Some(provider),
        RuntimeHooks::default(),
    );
    let wired_backend =
        RuntimeSessionBackend::new(session2).with_active_subagents_counter(Arc::new(move |_sid| {
            counter_ref.load(std::sync::atomic::Ordering::SeqCst)
        }));
    assert_eq!(wired_backend.active_work(), (0, 2));
    assert!(!wired_backend.is_session_idle());

    active_count.store(0, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(wired_backend.active_work(), (0, 0));
    assert!(wired_backend.is_session_idle());
}
