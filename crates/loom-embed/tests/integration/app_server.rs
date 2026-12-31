use std::sync::{Arc, Mutex};
use std::time::Duration;

use loom_app_client::{
    AppClient, ClientConfig, ClientEvent, EventStream, PromptContent, SessionEvent,
    StreamingBehavior, connect_stream,
};
use loom_core::{AgentEndReason, AgentEvent, ContentBlock, LoomError, Message, ModelEvent, Role};
use loom_embed::{
    BlobStore, EmbeddingBuilder, ModelCapabilities, ModelCatalog, ModelInfo, RuntimeConfig,
    SessionEventSink, WorkspaceInfo,
};
use loom_providers::Modality;
use loom_testing::{MemoryBlobStore, MemorySessionStore, ScriptedProvider};
use tempfile::tempdir;
use tokio::task::JoinHandle;
use tokio::time::timeout;

const STATE_DIR_NAME: &str = ".embed-state";

#[derive(Default)]
struct RecordingSink {
    events: Mutex<Vec<AgentEvent>>,
}

impl RecordingSink {
    fn events(&self) -> Vec<AgentEvent> {
        self.events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

impl SessionEventSink for RecordingSink {
    fn on_event(&self, event: &AgentEvent) {
        self.events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(event.clone());
    }
}

struct Harness {
    client: AppClient,
    events: EventStream,
    server: JoinHandle<Result<(), LoomError>>,
}

impl Harness {
    async fn stop(self) {
        let Harness {
            client,
            events,
            server,
        } = self;
        drop(client);
        drop(events);
        let joined = timeout(Duration::from_secs(5), server)
            .await
            .expect("server shutdown timeout")
            .expect("server join");
        assert!(joined.is_ok(), "serve result: {joined:?}");
    }
}

async fn spawn(builder: &EmbeddingBuilder) -> Harness {
    let (server_io, client_io) = tokio::io::duplex(256 * 1024);
    let (reader, writer) = tokio::io::split(server_io);
    let builder = builder.clone();
    let server = tokio::spawn(async move { builder.serve_app_server(reader, writer).await });
    let (client, events) = connect_stream(client_io, ClientConfig::new("embed-client", "0.1.0"))
        .await
        .expect("connect");
    Harness {
        client,
        events,
        server,
    }
}

fn capabilities() -> ModelCapabilities {
    ModelCapabilities {
        context_window: 32_000,
        max_output_tokens: 2_048,
        input_modalities: vec![Modality::Text],
        output_modalities: vec![Modality::Text],
        tool_call: true,
        reasoning: false,
        prompt_caching: false,
        structured_output: Default::default(),
        pricing: None,
        ..Default::default()
    }
}

fn catalog_with(model: &str) -> ModelCatalog {
    let mut catalog = ModelCatalog::new();
    catalog.insert(ModelInfo::new(model, "openai", capabilities()));
    catalog
}

fn config_for(model: &str) -> RuntimeConfig {
    RuntimeConfig {
        model: Some(model.to_string()),
        provider: Some("openai".to_string()),
        ..RuntimeConfig::default()
    }
}

fn response(text: &str) -> Vec<ModelEvent> {
    vec![
        ModelEvent::TextDelta {
            index: 0,
            delta: text.to_string(),
        },
        ModelEvent::Message(Message::assistant_text(text)),
    ]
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
        .join("")
}

async fn next_event(events: &mut EventStream) -> loom_app_client::SessionEventParams {
    let event = timeout(Duration::from_secs(5), events.recv())
        .await
        .expect("event timeout")
        .expect("event stream closed");
    match event {
        ClientEvent::Session(params) => params,
        other => panic!("unexpected client event: {other:?}"),
    }
}

#[tokio::test]
async fn serve_app_server_uses_injected_stores_catalog_and_event_sink() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config_dir = dir.path().join("config");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&config_dir).unwrap();

    let store = Arc::new(MemorySessionStore::new());
    let blobs = Arc::new(MemoryBlobStore::new());
    let sink = Arc::new(RecordingSink::default());
    let provider = Arc::new(ScriptedProvider::new(vec![response("hello from embed")]));
    let journal = dir.path().join("journal");

    let builder = EmbeddingBuilder::new(&workspace)
        .with_config(config_for("embed-model"))
        .with_state_dir_name(STATE_DIR_NAME)
        .with_config_dir(&config_dir)
        .with_provider(provider.clone())
        .with_model_catalog(catalog_with("embed-model"))
        .with_resource_loader(Arc::new(loom_resources::DefaultResourceLoader::new()))
        .with_session_store(store.clone())
        .with_blob_store(blobs.clone())
        .with_event_sink(sink.clone())
        .with_journal_dir(&journal)
        .with_server_info("embed-server", "1.2.3")
        .with_workspace_info(WorkspaceInfo {
            root: workspace.display().to_string(),
            name: Some("embed-ws".to_string()),
        });

    let server_config = builder.try_server_config().expect("server config");
    let artifact = server_config
        .blob_store
        .put(b"server-config-blob".to_vec())
        .await
        .unwrap();
    assert_eq!(
        blobs.read(&artifact, 0, 64).await.unwrap(),
        b"server-config-blob"
    );

    let mut harness = spawn(&builder).await;
    let initialized = harness.client.initialize().await.expect("initialize");
    assert_eq!(initialized.server_info.name, "embed-server");
    assert_eq!(initialized.server_info.version, "1.2.3");
    let workspace_info = initialized.workspace.expect("workspace info");
    assert_eq!(workspace_info.root, workspace.display().to_string());
    assert_eq!(workspace_info.name.as_deref(), Some("embed-ws"));

    let models = harness.client.model_list(None).await.expect("model list");
    assert_eq!(models.models.len(), 1);
    assert_eq!(models.models[0].id, "embed-model");
    assert_eq!(models.models[0].provider, "openai");
    assert_eq!(models.models[0].context_window, 32_000);
    assert_eq!(models.models[0].max_output_tokens, 2_048);

    let created = harness.client.session_create(None).await.expect("create");
    let session_id = created.session_id;
    assert_eq!(session_id, "session-1");
    assert_eq!(store.sessions().len(), 1);
    let loaded = harness
        .client
        .session_load(&session_id)
        .await
        .expect("load");
    assert_eq!(loaded.snapshot.info.model.as_deref(), Some("embed-model"));

    harness
        .client
        .session_prompt(
            &session_id,
            vec![PromptContent::Text {
                text: "hello".to_string(),
            }],
            StreamingBehavior::FollowUp,
        )
        .await
        .expect("prompt");

    let mut assistant_text = None;
    loop {
        let params = next_event(&mut harness.events).await;
        match params.event {
            SessionEvent::MessageEnd { message, .. } if message.role == Role::Assistant => {
                assistant_text = Some(text_of(&message));
            }
            SessionEvent::AgentEnd { reason } => {
                assert_eq!(reason, AgentEndReason::Completed);
                break;
            }
            _ => {}
        }
    }
    assert_eq!(assistant_text.as_deref(), Some("hello from embed"));

    let loaded = harness
        .client
        .session_load(&session_id)
        .await
        .expect("load after turn");
    assert!(loaded.snapshot.messages.iter().any(|message| {
        message.message.role == Role::Assistant && text_of(&message.message) == "hello from embed"
    }));
    assert!(!store.entries("session-1").unwrap().is_empty());
    assert_eq!(provider.requests().len(), 1);
    assert_eq!(provider.requests()[0].model, "embed-model");
    for _ in 0..100 {
        if sink
            .events()
            .iter()
            .any(|event| matches!(event, AgentEvent::AgentEnd { .. }))
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    assert!(
        sink.events()
            .iter()
            .any(|event| matches!(event, AgentEvent::AgentEnd { .. })),
        "factory sessions use the injected event sink"
    );
    assert!(!workspace.join(".loom").join("sessions").exists());
    assert!(!workspace.join(".loom").join("blobs").exists());
    assert!(!workspace.join(".loom").exists());

    harness.stop().await;
}

#[tokio::test]
async fn two_embedded_servers_stay_isolated() {
    let dir = tempdir().unwrap();
    let workspace_a = dir.path().join("ws-a");
    let workspace_b = dir.path().join("ws-b");
    let config_dir_a = dir.path().join("config-a");
    let config_dir_b = dir.path().join("config-b");
    for path in [&workspace_a, &workspace_b, &config_dir_a, &config_dir_b] {
        std::fs::create_dir_all(path).unwrap();
    }

    let store_a = Arc::new(MemorySessionStore::new());
    let store_b = Arc::new(MemorySessionStore::new());
    let blobs_a = Arc::new(MemoryBlobStore::new());
    let blobs_b = Arc::new(MemoryBlobStore::new());
    let provider_a = Arc::new(ScriptedProvider::new(vec![response("reply-a")]));
    let provider_b = Arc::new(ScriptedProvider::new(vec![response("reply-b")]));

    let builder_a = EmbeddingBuilder::new(&workspace_a)
        .with_config(config_for("model-a"))
        .with_state_dir_name(STATE_DIR_NAME)
        .with_config_dir(&config_dir_a)
        .with_provider(provider_a)
        .with_model_catalog(catalog_with("model-a"))
        .with_session_store(store_a.clone())
        .with_blob_store(blobs_a)
        .with_server_info("server-a", "1.0.0");
    let builder_b = EmbeddingBuilder::new(&workspace_b)
        .with_config(config_for("model-b"))
        .with_state_dir_name(STATE_DIR_NAME)
        .with_config_dir(&config_dir_b)
        .with_provider(provider_b)
        .with_model_catalog(catalog_with("model-b"))
        .with_session_store(store_b.clone())
        .with_blob_store(blobs_b)
        .with_server_info("server-b", "1.0.0");

    let mut harness_a = spawn(&builder_a).await;
    let mut harness_b = spawn(&builder_b).await;
    let init_a = harness_a.client.initialize().await.unwrap();
    let init_b = harness_b.client.initialize().await.unwrap();
    assert_eq!(init_a.server_info.name, "server-a");
    assert_eq!(init_b.server_info.name, "server-b");

    let models_a = harness_a.client.model_list(None).await.unwrap();
    let models_b = harness_b.client.model_list(None).await.unwrap();
    assert_eq!(models_a.models.len(), 1);
    assert_eq!(models_a.models[0].id, "model-a");
    assert_eq!(models_b.models.len(), 1);
    assert_eq!(models_b.models[0].id, "model-b");

    let session_a = harness_a
        .client
        .session_create(None)
        .await
        .unwrap()
        .session_id;
    let session_b = harness_b
        .client
        .session_create(None)
        .await
        .unwrap()
        .session_id;
    assert_eq!(store_a.sessions().len(), 1);
    assert_eq!(store_b.sessions().len(), 1);

    harness_a
        .client
        .session_prompt(
            &session_a,
            vec![PromptContent::Text {
                text: "to-a".to_string(),
            }],
            StreamingBehavior::FollowUp,
        )
        .await
        .unwrap();
    harness_b
        .client
        .session_prompt(
            &session_b,
            vec![PromptContent::Text {
                text: "to-b".to_string(),
            }],
            StreamingBehavior::FollowUp,
        )
        .await
        .unwrap();

    let mut reply_a = None;
    loop {
        let params = next_event(&mut harness_a.events).await;
        match params.event {
            SessionEvent::MessageEnd { message, .. } if message.role == Role::Assistant => {
                reply_a = Some(text_of(&message));
            }
            SessionEvent::AgentEnd { .. } => break,
            _ => {}
        }
    }
    let mut reply_b = None;
    loop {
        let params = next_event(&mut harness_b.events).await;
        match params.event {
            SessionEvent::MessageEnd { message, .. } if message.role == Role::Assistant => {
                reply_b = Some(text_of(&message));
            }
            SessionEvent::AgentEnd { .. } => break,
            _ => {}
        }
    }
    assert_eq!(reply_a.as_deref(), Some("reply-a"));
    assert_eq!(reply_b.as_deref(), Some("reply-b"));
    assert!(!store_a.entries(&session_a).unwrap().is_empty());
    assert!(!store_b.entries(&session_b).unwrap().is_empty());
    assert_eq!(store_a.sessions().len(), 1);
    assert_eq!(store_b.sessions().len(), 1);

    harness_a.stop().await;
    harness_b.stop().await;
}
